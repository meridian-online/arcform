//! End-to-end: how `arc run` tells the analyst about its checks. The end of a run lists
//! every warning and failure; `--fail-on-warn` turns warnings into a failed exit; `on_exit`
//! reads the record and the checks' status; `arc runs show` prints a run's checks; and the
//! `notify:` webhook posts a signed v1 payload, which a receiver verifies with the Standard
//! Webhooks library, without its delivery ever changing the run or its URL ever being
//! printed. Needs a DuckDB 2 `duckdb` CLI on PATH, as any `arc run` with a SQL step does.

#[allow(dead_code)]
use crate::common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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

/// A receiver that answers 200 to every request until [`OpenReceiver::finish`] stops it,
/// handing back every request it actually read. Unlike `receiver`, it neither blocks when
/// nothing is posted nor drops the socket before `arc` runs, so a test asserting nothing
/// was sent catches a stray post by reading its body.
struct OpenReceiver {
    url: String,
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<Vec<Received>>,
}

impl OpenReceiver {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/hooks/never-print-this-path");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let handle = std::thread::spawn(move || {
            let mut received = Vec::new();
            loop {
                let (stream, _) = listener.accept().unwrap();
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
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
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                )
                .unwrap();
            }
            received
        });
        OpenReceiver {
            url,
            addr,
            stop,
            handle,
        }
    }

    fn finish(self) -> Vec<Received> {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        self.handle.join().unwrap()
    }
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
    // The whole payload, so a data row in it would fail this too.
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

#[test]
fn a_webhook_never_carries_the_home_directory_path() {
    let home = std::env::var("HOME")
        .unwrap()
        .trim_end_matches('/')
        .to_string();
    let home_risk = format!("broken rows from {home}/elsewhere/source.csv");
    let home_risk_yaml = serde_json::to_string(&home_risk).unwrap();

    // 1. A failing check whose risk names a path under the home directory: nothing is
    //    posted, the local record keeps the check's risk and records the undelivered
    //    webhook, stderr warns, and the run keeps the check's exit code.
    let dir = tempfile::tempdir().unwrap();
    let manifest = format!(
        "name: hierarchy\ndb: build/h.duckdb\nnotify:\n  webhook: ARC_NOTIFY_URL\nsteps:\n  - name: load\n    sql: models/load.sql\n  - name: parents\n    check: checks/parents.sql\n    risk: {home_risk_yaml}\n    severity: error\n"
    );
    std::fs::write(dir.path().join("arcform.yaml"), manifest).unwrap();
    for (path, sql) in [
        (
            "models/load.sql",
            "CREATE OR REPLACE TABLE codes AS SELECT '11-1' AS code;\n",
        ),
        ("checks/parents.sql", "SELECT code FROM codes;\n"),
    ] {
        let full = dir.path().join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, sql).unwrap();
    }

    let recv = OpenReceiver::start();
    let url = recv.url.clone();
    let (code, stdout, stderr) = arc(dir.path(), &["run"], &[("ARC_NOTIFY_URL", &url)]);
    let received = recv.finish();

    assert!(
        received.is_empty(),
        "the webhook posted a body carrying the home path: {:?}",
        received
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect::<Vec<_>>()
    );
    assert_eq!(code, Some(2), "{stdout}\n{stderr}");
    let (record, text) = read_record(dir.path());
    assert_eq!(
        record["steps"][1]["check"]["risk"], home_risk,
        "local record must keep the check's risk:\n{text}"
    );
    let notify = &record["run"]["notify"];
    assert_eq!(notify["delivered"], false, "{notify}");
    assert_eq!(notify["attempts"], 0, "{notify}");
    assert!(notify.get("status").is_none(), "{notify}");
    let err = notify["error"].as_str().expect("undelivered notify error");
    assert!(err.contains("home directory"), "{err}");
    assert!(
        !err.contains(&home),
        "notify error must not quote HOME: {err}"
    );
    assert!(
        stderr.contains(&format!(
            "warning: the notify webhook was not delivered: {err}"
        )),
        "{stderr}"
    );
    assert_never_names(&url, &[&stdout, &stderr, &text]);

    // 2. A warning check with the same risk leaves the run green (exit 0) while still
    //    refusing the webhook with a warning and keeping the local record.
    let warn_dir = tempfile::tempdir().unwrap();
    let warn_manifest = format!(
        "name: hierarchy\ndb: build/h.duckdb\nnotify:\n  webhook: ARC_NOTIFY_URL\nsteps:\n  - name: load\n    sql: models/load.sql\n  - name: parents\n    check: checks/parents.sql\n    risk: {home_risk_yaml}\n    severity: warn\n"
    );
    std::fs::write(warn_dir.path().join("arcform.yaml"), warn_manifest).unwrap();
    for (path, sql) in [
        (
            "models/load.sql",
            "CREATE OR REPLACE TABLE codes AS SELECT '11-1' AS code;\n",
        ),
        ("checks/parents.sql", "SELECT code FROM codes;\n"),
    ] {
        let full = warn_dir.path().join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, sql).unwrap();
    }

    let recv = OpenReceiver::start();
    let url = recv.url.clone();
    let (code, stdout, stderr) = arc(warn_dir.path(), &["run"], &[("ARC_NOTIFY_URL", &url)]);
    let received = recv.finish();

    assert!(
        received.is_empty(),
        "the webhook posted a body carrying the home path: {:?}",
        received
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect::<Vec<_>>()
    );
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    let (record, text) = read_record(warn_dir.path());
    assert_eq!(record["run"]["outcome"], "success");
    assert_eq!(record["steps"][1]["check"]["risk"], home_risk);
    assert_eq!(record["run"]["notify"]["delivered"], false);
    assert_eq!(record["run"]["notify"]["attempts"], 0);
    let err = record["run"]["notify"]["error"].as_str().unwrap();
    assert!(err.contains("home directory"), "{err}");
    assert!(!err.contains(&home), "{err}");
    assert!(
        stderr.contains(&format!(
            "warning: the notify webhook was not delivered: {err}"
        )),
        "{stderr}"
    );
    assert_never_names(&url, &[&stdout, &stderr, &text]);

    // 3. A sensitive secret that survives into an identifier field (such as the Protocol's
    //    name) also refuses the webhook without echoing the secret, leaving the run green.
    let lowercase_secret = "whsec_mfkq9r8gkyqrtwjupd8ilpzio2lalasw";
    let secret_dir = tempfile::tempdir().unwrap();
    let secret_manifest = format!(
        "name: proto_{lowercase_secret}\ndb: build/h.duckdb\nnotify:\n  webhook: ARC_NOTIFY_URL\n  secret: ARC_NOTIFY_SECRET\nsteps:\n  - name: load\n    sql: models/load.sql\n  - name: parents\n    check: checks/parents.sql\n    risk: {RISK}\n    severity: warn\n"
    );
    std::fs::write(secret_dir.path().join("arcform.yaml"), secret_manifest).unwrap();
    for (path, sql) in [
        (
            "models/load.sql",
            "CREATE OR REPLACE TABLE codes AS SELECT '11-1' AS code;\n",
        ),
        ("checks/parents.sql", "SELECT code FROM codes;\n"),
    ] {
        let full = secret_dir.path().join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, sql).unwrap();
    }

    let recv = OpenReceiver::start();
    let url = recv.url.clone();
    let (code, stdout, stderr) = arc(
        secret_dir.path(),
        &["run"],
        &[
            ("ARC_NOTIFY_URL", &url),
            ("ARC_NOTIFY_SECRET", lowercase_secret),
        ],
    );
    let received = recv.finish();

    assert!(
        received.is_empty(),
        "the webhook posted a body carrying a surviving secret: {:?}",
        received
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect::<Vec<_>>()
    );
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    let (record, text) = read_record(secret_dir.path());
    assert_eq!(record["run"]["outcome"], "success");
    assert_eq!(record["run"]["notify"]["delivered"], false);
    assert_eq!(record["run"]["notify"]["attempts"], 0);
    let err = record["run"]["notify"]["error"].as_str().unwrap();
    assert!(err.contains("credential"), "{err}");
    assert!(!err.contains(lowercase_secret), "{err}");
    assert!(
        stderr.contains(&format!(
            "warning: the notify webhook was not delivered: {err}"
        )),
        "{stderr}"
    );
    assert_never_names(&url, &[&stdout, &stderr, &text]);
}

/// When the state database stops being writable part-way through a run:
/// - if the step itself failed, `arc run` keeps the step's exit code (2) and warns on
///   stderr that the state could not be recorded;
/// - if the step succeeded, `arc run` fails with exit code 1 (state backend error), warns
///   that `finish_run` could not record the outcome, and writes a failed run log and stream.
#[test]
fn a_run_whose_state_database_cannot_be_written_warns_and_keeps_the_runs_error() {
    // 1. Failing step replaces the state database file with a directory and exits 1.
    let failing = tempfile::tempdir().unwrap();
    std::fs::write(
        failing.path().join("arcform.yaml"),
        "\
name: broken_state
db: build/state.duckdb
steps:
  - name: break_and_fail
    command: \"rm -f build/state.duckdb && mkdir build/state.duckdb && exit 1\"
",
    )
    .unwrap();
    let (code, stdout, stderr) = arc(failing.path(), &["run"], &[]);
    assert_eq!(
        code,
        Some(2),
        "step's own exit code must stand\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("could not record step 'break_and_fail' failure in run state:"),
        "stderr must warn when record_step fails:\n{stderr}"
    );
    assert!(
        stderr.contains("could not record outcome 'failed' for run "),
        "stderr must warn when finish_run fails:\n{stderr}"
    );
    let (record, _) = read_record(failing.path());
    assert_eq!(record["run"]["outcome"], "error");
    assert_eq!(record["steps"][0]["status"]["state"], "failed");

    // 2. Succeeding step replaces the state database file with a directory and exits 0.
    let succeeding = tempfile::tempdir().unwrap();
    std::fs::write(
        succeeding.path().join("arcform.yaml"),
        "\
name: broken_state_ok
db: build/state.duckdb
steps:
  - name: break_state
    command: \"rm -f build/state.duckdb && mkdir build/state.duckdb\"
",
    )
    .unwrap();
    let (code, stdout, stderr) = arc(succeeding.path(), &["run"], &[]);
    assert_eq!(
        code,
        Some(1),
        "failed state write on a succeeding step must exit 1\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("could not record outcome 'error' for run "),
        "stderr must warn when finish_run also fails:\n{stderr}"
    );
    let (record, _) = read_record(succeeding.path());
    assert_eq!(record["run"]["outcome"], "error");
    assert_eq!(record["steps"][0]["status"]["state"], "failed");
    let run_id = record["run"]["run_id"].as_str().unwrap();
    let stream = std::fs::read_to_string(
        succeeding
            .path()
            .join(format!("build/.arcform/runs/{run_id}.jsonl")),
    )
    .unwrap();
    let last: serde_json::Value = serde_json::from_str(stream.lines().last().unwrap()).unwrap();
    assert_eq!(last["event"], "run_complete");
    assert_eq!(last["outcome"], "error");
}
