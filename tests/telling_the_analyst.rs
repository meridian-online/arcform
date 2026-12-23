//! End-to-end: how `arc run` tells the analyst about its checks. The end of a run lists
//! every warning and failure; `--fail-on-warn` turns warnings into a failed exit; `on_exit`
//! reads the record and the checks' status; `arc runs show` prints a run's checks; and the
//! `notify:` webhook posts a signed v1 payload, which a receiver verifies with the Standard
//! Webhooks library, without its delivery ever changing the run or its URL ever being
//! printed. Needs a DuckDB 2 `duckdb` CLI on PATH, as any `arc run` with a SQL step does.

#[allow(dead_code)]
mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

const RISK: &str = "an orphaned code publishes a broken hierarchy";
const SECRET: &str = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";

/// A Protocol whose check `parents` warns on three rows, with `extra` appended to the
/// manifest.
fn project(extra: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let manifest = format!(
        "name: hierarchy\ndb: build/h.duckdb\nsteps:\n  - name: load\n    sql: models/load.sql\n  - name: parents\n    check: checks/parents.sql\n    risk: {RISK}\n    severity: warn\n{extra}"
    );
    std::fs::write(dir.path().join("arcform.yaml"), manifest).unwrap();
    for (path, sql) in [
        (
            "models/load.sql",
            "CREATE OR REPLACE TABLE codes AS SELECT * FROM (VALUES ('11-1', '11-0'), ('11-2', '11-0'), ('11-3', NULL)) v(code, parent);\n",
        ),
        ("checks/parents.sql", "SELECT code, parent FROM codes;\n"),
    ] {
        let full = dir.path().join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, sql).unwrap();
    }
    dir
}

/// `arc <args>` in `dir` with `env` set, returning (exit code, stdout, stderr).
fn arc(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_arc"));
    command
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .env_remove("ARC_NOTIFY_URL")
        .env_remove("ARC_NOTIFY_SECRET")
        .args(args);
    for (key, value) in env {
        command.env(key, value);
    }
    let out = command.output().expect("spawn arc");
    (
        out.status.code(),
        common::strip_ansi(&String::from_utf8_lossy(&out.stdout)),
        common::strip_ansi(&String::from_utf8_lossy(&out.stderr)),
    )
}

/// The one run log in `dir`, as JSON, and its raw text.
fn read_record(dir: &Path) -> (serde_json::Value, String) {
    let runs = dir.join("build/.arcform/runs");
    let path = std::fs::read_dir(&runs)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "json"))
        .expect("a run log");
    let text = std::fs::read_to_string(path).unwrap();
    (serde_json::from_str(&text).unwrap(), text)
}

/// A request the receiver took: its headers, lower-cased, and its body.
struct Received {
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// A receiver on a free local port answering each request with the next of `codes`
/// (`None` reads the request and never answers), and handing back what it received. Its
/// URL carries a path that must never be printed.
fn receiver(codes: Vec<Option<u16>>) -> (String, std::thread::JoinHandle<Vec<Received>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://{}/hooks/never-print-this-path",
        listener.local_addr().unwrap()
    );
    let handle = std::thread::spawn(move || {
        let mut received = Vec::new();
        let mut held = Vec::new();
        for code in codes {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut headers = Vec::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    let (name, value) = (name.trim().to_lowercase(), value.trim().to_string());
                    if name == "content-length" {
                        length = value.parse().unwrap();
                    }
                    headers.push((name, value));
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            received.push(Received { headers, body });
            let mut stream = reader.into_inner();
            match code {
                Some(code) => {
                    write!(
                        stream,
                        "HTTP/1.1 {code} X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    )
                    .unwrap();
                }
                None => held.push(stream),
            }
        }
        if !held.is_empty() {
            // Hold each connection open, unanswered, past arc's timeout.
            std::thread::sleep(Duration::from_secs(20));
        }
        drop(held);
        received
    });
    (url, handle)
}

fn assert_never_names(url: &str, texts: &[&str]) {
    for text in texts {
        assert!(
            !text.contains(url),
            "the URL was printed or recorded:\n{text}"
        );
        assert!(
            !text.contains("never-print-this-path"),
            "the URL's path was printed or recorded:\n{text}"
        );
    }
}

#[test]
fn the_end_of_a_run_lists_each_warning_with_its_risk_and_rows() {
    let dir = project("");
    let (code, stdout, stderr) = arc(dir.path(), &["run"], &[]);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    let list = &stdout[stdout
        .find("Checks: 0 passed, 1 warned, 0 failed")
        .unwrap_or_else(|| panic!("no list of checks in:\n{stdout}"))..];
    assert!(list.contains("parents (warn): warned, 3 rows"), "{list}");
    assert!(list.contains(&format!("risk: {RISK}")), "{list}");
    assert!(list.contains("code | parent"), "{list}");
    assert!(list.contains("11-1 | 11-0"), "{list}");
    assert!(list.contains("11-3 | NULL"), "{list}");
}

#[test]
fn fail_on_warn_exits_2_and_leaves_the_record_a_success() {
    let dir = project("");
    let (code, stdout, stderr) = arc(dir.path(), &["run", "--fail-on-warn"], &[]);
    assert_eq!(code, Some(2), "{stdout}\n{stderr}");
    assert!(
        stderr.contains("1 check warned, and --fail-on-warn makes a warning fail the run"),
        "{stderr}"
    );
    let (record, _) = read_record(dir.path());
    assert_eq!(record["run"]["outcome"], "success");
}

#[test]
fn fail_on_warn_leaves_a_run_without_warnings_at_0() {
    let dir = project("");
    std::fs::write(
        dir.path().join("checks/parents.sql"),
        "SELECT code FROM codes WHERE code IS NULL;\n",
    )
    .unwrap();
    let (code, stdout, stderr) = arc(dir.path(), &["run", "--fail-on-warn"], &[]);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    assert!(!stdout.contains("Checks:"), "nothing to list:\n{stdout}");
}

#[test]
fn on_exit_reads_the_record_and_the_checks_status_before_the_webhook_is_sent() {
    let (url, handle) = receiver(vec![Some(204)]);
    let dir = project(
        "notify:\n  webhook: ARC_NOTIFY_URL\nhooks:\n  on_exit:\n    name: tell\n    command: echo \"$ARC_CHECKS_STATUS\" > build/status && cp \"$ARC_RUN_LOG\" build/seen.json\n",
    );
    let (code, stdout, stderr) = arc(dir.path(), &["run"], &[("ARC_NOTIFY_URL", &url)]);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    handle.join().unwrap();
    let status = std::fs::read_to_string(dir.path().join("build/status")).unwrap();
    assert_eq!(status.trim(), "warned");
    let seen: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("build/seen.json")).unwrap())
            .unwrap();
    let (record, _) = read_record(dir.path());
    assert_eq!(seen["run"]["run_id"], record["run"]["run_id"]);
    assert_eq!(seen["run"]["outcome"], "success");
    assert_eq!(seen["run"]["checks"]["warned"], 1);
    assert!(
        seen["run"].get("notify").is_none(),
        "on_exit ran before the webhook: {}",
        seen["run"]
    );
    assert_eq!(
        record["run"]["notify"]["delivered"], true,
        "{}",
        record["run"]
    );
}

#[test]
fn a_warned_run_posts_one_signed_v1_payload_the_receiver_verifies() {
    let (url, handle) = receiver(vec![Some(200)]);
    let dir = project("notify:\n  webhook: ARC_NOTIFY_URL\n  secret: ARC_NOTIFY_SECRET\n");
    let (code, stdout, stderr) = arc(
        dir.path(),
        &["run"],
        &[("ARC_NOTIFY_URL", &url), ("ARC_NOTIFY_SECRET", SECRET)],
    );
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    // What arc recorded of the delivery, checked before the receiver is joined: a post
    // that never arrived would leave the receiver waiting, and a failure says how the
    // post went as arc saw it, beside arc's own stderr.
    let (record, text) = read_record(dir.path());
    let seen = format!("arc recorded {}\n{stderr}", record["run"]["notify"]);
    assert_eq!(
        record["run"]["notify"],
        serde_json::json!({ "delivered": true, "attempts": 1, "status": 200 }),
        "{seen}"
    );
    let received = handle
        .join()
        .unwrap_or_else(|e| panic!("the receiver failed ({e:?})\n{seen}"));
    assert_eq!(received.len(), 1, "{seen}");
    let request = &received[0];

    let mut headers = http::HeaderMap::new();
    for (name, value) in &request.headers {
        headers.insert(
            http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            http::HeaderValue::from_str(value)
                .unwrap_or_else(|e| panic!("header {name}: {e}: {value:?}")),
        );
    }
    if let Err(e) = standardwebhooks::Webhook::new(SECRET)
        .unwrap()
        .verify(&request.body, &headers)
    {
        panic!(
            "the receiver could not verify the signature ({e:?}): headers {:?}\n{seen}",
            request.headers
        );
    }

    let payload: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(
        payload,
        serde_json::json!({
            "version": "v1",
            "run_id": record["run"]["run_id"],
            "protocol": "hierarchy",
            "outcome": "success",
            "checks": { "passed": 0, "warned": 1, "failed": 0 },
            "failed_checks": [
                { "name": "parents", "severity": "warn", "risk": RISK, "rows_returned": 3 }
            ],
            "log": null,
        })
    );
    // Without its run id, whose time and random part can spell `11-1` by chance, as
    // `20261223-142611-1a588001` does.
    let run_id = record["run"]["run_id"].as_str().unwrap();
    let body = String::from_utf8_lossy(&request.body).replace(run_id, "");
    assert!(
        !body.contains("11-1"),
        "the payload carries a data row: {body}"
    );
    assert_never_names(&url, &[&stdout, &stderr, &text]);
}

#[test]
fn a_receiver_answering_500_leaves_the_run_green_and_the_failure_recorded() {
    let (url, handle) = receiver(vec![Some(500), Some(500), Some(500)]);
    let dir = project("notify:\n  webhook: ARC_NOTIFY_URL\n");
    let (code, stdout, stderr) = arc(dir.path(), &["run"], &[("ARC_NOTIFY_URL", &url)]);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    assert_eq!(handle.join().unwrap().len(), 3, "a 500 is retried");
    let (record, text) = read_record(dir.path());
    assert_eq!(record["run"]["outcome"], "success");
    assert_eq!(
        record["run"]["notify"],
        serde_json::json!({
            "delivered": false, "attempts": 3, "status": 500,
            "error": "the receiver answered 500"
        })
    );
    assert!(
        stderr.contains("warning: the notify webhook was not delivered: the receiver answered 500"),
        "{stderr}"
    );
    assert_never_names(&url, &[&stdout, &stderr, &text]);
}

#[test]
fn a_receiver_that_times_out_leaves_the_run_green_and_the_failure_recorded() {
    let (url, _handle) = receiver(vec![None]);
    let dir = project("notify:\n  webhook: ARC_NOTIFY_URL\n");
    let started = Instant::now();
    let (code, stdout, stderr) = arc(dir.path(), &["run"], &[("ARC_NOTIFY_URL", &url)]);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the timeout is bounded"
    );
    let (record, text) = read_record(dir.path());
    assert_eq!(record["run"]["outcome"], "success");
    let notify = &record["run"]["notify"];
    assert_eq!(notify["delivered"], false, "{notify}");
    assert_eq!(notify["attempts"], 1, "a timeout is not retried: {notify}");
    assert!(notify.get("status").is_none(), "{notify}");
    assert_eq!(notify["error"], "the receiver did not answer within 10 s");
    assert_never_names(&url, &[&stdout, &stderr, &text]);
}

#[test]
fn a_run_told_to_post_only_to_public_addresses_refuses_a_private_receiver() {
    // The hosted runner sets ARC_NOTIFY_PUBLIC_ONLY=1; the receiver here is on loopback.
    let (url, handle) = receiver(vec![]);
    let dir = project("notify:\n  webhook: ARC_NOTIFY_URL\n");
    let (code, stdout, stderr) = arc(
        dir.path(),
        &["run"],
        &[("ARC_NOTIFY_URL", &url), ("ARC_NOTIFY_PUBLIC_ONLY", "1")],
    );
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    let (record, text) = read_record(dir.path());
    assert_eq!(record["run"]["outcome"], "success");
    assert_eq!(
        record["run"]["notify"],
        serde_json::json!({
            "delivered": false, "attempts": 0,
            "error": "the receiver's address is private, loopback, link-local or a cloud metadata address, which this run may not post to"
        })
    );
    assert!(
        stderr.contains(
            "warning: the notify webhook was not delivered: the receiver's address is private"
        ),
        "{stderr}"
    );
    assert!(handle.join().unwrap().is_empty(), "nothing was posted");
    assert_never_names(&url, &[&stdout, &stderr, &text]);
}

#[test]
fn a_webhook_only_for_failures_is_not_sent_for_a_warning() {
    let dir = project("notify:\n  webhook: ARC_NOTIFY_URL\n  on: [fail]\n");
    // Nothing listens here: a post would be recorded as undelivered.
    let (code, stdout, stderr) = arc(
        dir.path(),
        &["run"],
        &[(
            "ARC_NOTIFY_URL",
            "http://127.0.0.1:9/hooks/never-print-this-path",
        )],
    );
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    let (record, _) = read_record(dir.path());
    assert!(record["run"].get("notify").is_none(), "{}", record["run"]);
}

#[test]
fn a_webhook_whose_url_or_secret_is_not_set_is_not_sent_and_says_why() {
    let dir = project("notify:\n  webhook: ARC_NOTIFY_URL\n");
    let (code, _, stderr) = arc(dir.path(), &["run"], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    let (record, _) = read_record(dir.path());
    assert_eq!(
        record["run"]["notify"],
        serde_json::json!({
            "delivered": false, "attempts": 0,
            "error": "ARC_NOTIFY_URL is not set, so the webhook was not sent"
        })
    );

    let (url, handle) = receiver(vec![]);
    let dir = project("notify:\n  webhook: ARC_NOTIFY_URL\n  secret: ARC_NOTIFY_SECRET\n");
    let (code, _, stderr) = arc(dir.path(), &["run"], &[("ARC_NOTIFY_URL", &url)]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        handle.join().unwrap().is_empty(),
        "nothing was posted unsigned"
    );
    let (record, _) = read_record(dir.path());
    assert_eq!(
        record["run"]["notify"]["error"],
        "ARC_NOTIFY_SECRET is not set, so the webhook was not sent unsigned"
    );
}

#[test]
fn a_webhook_written_inline_is_refused_without_repeating_it() {
    let dir = project("notify:\n  webhook: https://hooks.example/never-print-this-path\n");
    let (code, stdout, stderr) = arc(dir.path(), &["run"], &[]);
    assert_eq!(code, Some(1), "{stdout}\n{stderr}");
    assert!(
        stderr.contains("notify.webhook must name the environment variable"),
        "{stderr}"
    );
    assert_never_names("https://hooks.example", &[&stdout, &stderr]);
}

#[test]
fn runs_show_prints_a_runs_checks_and_measures() {
    let dir = project("");
    let (code, _, stderr) = arc(dir.path(), &["run"], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    let (record, _) = read_record(dir.path());
    let run_id = record["run"]["run_id"].as_str().unwrap();

    let (code, brief, stderr) = arc(dir.path(), &["runs", "show"], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(brief.contains(&format!("run       {run_id}")), "{brief}");
    assert!(brief.contains("outcome   success (warned)"), "{brief}");
    assert!(
        brief.contains("checks    0 passed, 1 warned, 0 failed"),
        "{brief}"
    );
    assert!(!brief.contains("risk:"), "{brief}");

    let (code, full, stderr) = arc(dir.path(), &["runs", "show", run_id, "--checks"], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(full.contains("parents (warn): warned, 3 rows"), "{full}");
    assert!(full.contains(&format!("risk: {RISK}")), "{full}");
    assert!(full.contains("11-3 | NULL"), "{full}");
    assert!(full.contains("Measures:"), "{full}");
    assert!(full.contains("table:codes.row_count = 3"), "{full}");

    let (code, json, stderr) = arc(dir.path(), &["runs", "show", "--json"], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json["run_id"], run_id);
    assert_eq!(json["status"], "warned");
    assert_eq!(json["checks"][0]["name"], "parents");
    assert_eq!(
        json["checks"][0]["sample"][2],
        serde_json::json!(["11-3", null])
    );
    assert_eq!(json["measures"]["load"]["table:codes.row_count"], 3.0);

    let (code, _, stderr) = arc(dir.path(), &["runs", "show", "no-such-run"], &[]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("there is no run no-such-run"), "{stderr}");
}

#[cfg(feature = "mcp")]
#[test]
fn run_checks_returns_what_runs_show_json_prints() {
    let dir = project("");
    let (code, _, stderr) = arc(dir.path(), &["run"], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    let (_, printed, _) = arc(dir.path(), &["runs", "show", "--json"], &[]);
    let printed: serde_json::Value = serde_json::from_str(&printed).unwrap();
    let lines = common::mcp_session(
        dir.path(),
        &[
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}}),
            serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "run_checks", "arguments": {"dir": dir.path()}}}),
        ],
    );
    let reply: serde_json::Value = lines
        .iter()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .find(|m| m["id"] == 2)
        .expect("a reply to the call");
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(reply["result"]["structuredContent"], printed);
}

#[test]
fn a_failed_on_init_writes_a_record_runs_on_exit_and_sends_a_signed_fail_webhook() {
    let (url, handle) = receiver(vec![Some(200)]);
    let dir = project(
        "targets:\n  prod:\n    db: build/prod.duckdb\nnotify:\n  webhook: ARC_NOTIFY_URL\n  secret: ARC_NOTIFY_SECRET\nhooks:\n  on_init:\n    name: setup\n    command: \"exit 3\"\n  on_failure:\n    name: nope\n    command: \"touch build/failure_ran\"\n  on_exit:\n    name: tell\n    command: \"printf '%s|%s|%s|%s' \\\"$ARC_PIPELINE_STATUS\\\" \\\"$ARC_CHECKS_STATUS\\\" \\\"${ARC_FAILED_STEP:-}\\\" \\\"${ARC_EXIT_CODE:-}\\\" > build/exit_env && cp \\\"$ARC_RUN_LOG\\\" build/seen.json\"\n",
    );
    let (code, stdout, stderr) = arc(
        dir.path(),
        &["run", "--target", "prod"],
        &[("ARC_NOTIFY_URL", &url), ("ARC_NOTIFY_SECRET", SECRET)],
    );
    assert_eq!(code, Some(2), "{stdout}\n{stderr}");
    assert!(
        stderr.contains("on_init hook 'setup' failed"),
        "expected on_init failure on stderr:\n{stderr}"
    );
    assert!(
        !dir.path().join("build/failure_ran").exists(),
        "on_failure must not run when on_init fails"
    );

    let exit_env = std::fs::read_to_string(dir.path().join("build/exit_env")).unwrap();
    assert_eq!(exit_env, "init_failed|failed||");

    let seen: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("build/seen.json")).unwrap())
            .unwrap();
    let (record, text) = read_record(dir.path());
    assert_eq!(seen["run"]["run_id"], record["run"]["run_id"]);
    assert_eq!(seen["run"]["outcome"], "error");
    assert_eq!(seen["run"]["target"], "prod");
    assert!(
        seen["run"].get("notify").is_none(),
        "on_exit ran before the webhook: {}",
        seen["run"]
    );

    assert_eq!(record["run"]["outcome"], "error");
    assert_eq!(record["run"]["target"], "prod");
    assert_eq!(
        record["run"]["checks"],
        serde_json::json!({ "passed": 0, "warned": 0, "failed": 0 })
    );
    for step in record["steps"].as_array().unwrap() {
        assert_eq!(step["status"]["state"], "skipped", "{step}");
        assert!(step["status"]["skip_reason"].is_null(), "{step}");
        assert_eq!(step["attempts"], 0, "{step}");
    }

    let received = handle.join().unwrap();
    assert_eq!(received.len(), 1);
    let request = &received[0];
    let mut headers = http::HeaderMap::new();
    for (name, value) in &request.headers {
        headers.insert(
            http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            http::HeaderValue::from_str(value).unwrap(),
        );
    }
    standardwebhooks::Webhook::new(SECRET)
        .unwrap()
        .verify(&request.body, &headers)
        .expect("the receiver verifies the signature");

    let payload: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(
        payload,
        serde_json::json!({
            "version": "v1",
            "run_id": record["run"]["run_id"],
            "protocol": "hierarchy",
            "outcome": "error",
            "checks": { "passed": 0, "warned": 0, "failed": 0 },
            "failed_checks": [],
            "log": null,
            "target": "prod",
        })
    );
    assert_eq!(
        record["run"]["notify"],
        serde_json::json!({ "delivered": true, "attempts": 1, "status": 200 })
    );

    let run_id = record["run"]["run_id"].as_str().unwrap();
    let stream_path = dir
        .path()
        .join(format!("build/.arcform/runs/{run_id}.jsonl"));
    let stream_text = std::fs::read_to_string(&stream_path).unwrap();
    let last: serde_json::Value =
        serde_json::from_str(stream_text.lines().last().expect("stream line")).unwrap();
    assert_eq!(last["event"], "run_complete");
    assert_eq!(last["outcome"], "error");
    assert_eq!(last["target"], "prod");

    let (show_code, brief, show_stderr) =
        arc(dir.path(), &["runs", "show", "--target", "prod"], &[]);
    assert_eq!(show_code, Some(0), "{show_stderr}");
    assert!(brief.contains("outcome   error (failed)"), "{brief}");
    assert!(
        brief.contains("notify    delivered (1 attempt, answered 200)"),
        "{brief}"
    );

    let (json_code, json_out, json_stderr) = arc(
        dir.path(),
        &["runs", "show", "--target", "prod", "--json"],
        &[],
    );
    assert_eq!(json_code, Some(0), "{json_stderr}");
    let json: serde_json::Value = serde_json::from_str(&json_out).unwrap();
    assert_eq!(json["run_id"], run_id);
    assert_eq!(json["outcome"], "error");
    assert_eq!(json["status"], "failed");
    assert_eq!(json["target"], "prod");
    assert_eq!(json["notify"]["delivered"], true);

    assert_never_names(&url, &[&stdout, &stderr, &text]);
}

#[test]
fn a_failed_on_init_respects_notify_on_and_records_undelivered_webhook() {
    // notify.on without `fail` sends nothing and leaves run.notify absent.
    let dir = project(
        "notify:\n  webhook: ARC_NOTIFY_URL\n  on: [warn]\nhooks:\n  on_init:\n    name: setup\n    command: \"exit 3\"\n",
    );
    let (code, stdout, stderr) = arc(
        dir.path(),
        &["run"],
        &[(
            "ARC_NOTIFY_URL",
            "http://127.0.0.1:9/hooks/never-print-this-path",
        )],
    );
    assert_eq!(code, Some(2), "{stdout}\n{stderr}");
    let (record, _) = read_record(dir.path());
    assert_eq!(record["run"]["outcome"], "error");
    assert!(record["run"].get("notify").is_none(), "{}", record["run"]);

    // A receiver returning 500 still exits with on_init's failure, records the failed
    // delivery, warns on stderr, and never leaks the URL.
    let (url, handle) = receiver(vec![Some(500), Some(500), Some(500)]);
    let dir = project(
        "notify:\n  webhook: ARC_NOTIFY_URL\nhooks:\n  on_init:\n    name: setup\n    command: \"exit 3\"\n",
    );
    let (code, stdout, stderr) = arc(dir.path(), &["run"], &[("ARC_NOTIFY_URL", &url)]);
    assert_eq!(code, Some(2), "{stdout}\n{stderr}");
    assert_eq!(handle.join().unwrap().len(), 3, "a 500 is retried");
    let (record, text) = read_record(dir.path());
    assert_eq!(record["run"]["outcome"], "error");
    assert_eq!(
        record["run"]["notify"],
        serde_json::json!({
            "delivered": false, "attempts": 3, "status": 500,
            "error": "the receiver answered 500"
        })
    );
    assert!(
        stderr.contains("warning: the notify webhook was not delivered: the receiver answered 500"),
        "{stderr}"
    );
    assert_never_names(&url, &[&stdout, &stderr, &text]);
}
