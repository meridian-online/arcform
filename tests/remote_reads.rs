//! End to end: a URL a step reads or writes is a `remote` asset in the recorded
//! contract, is never reported as a missing file, keeps rerunning when no validator can
//! be checked, and skips while its remote validator (`ETag` / `Last-Modified` over HTTP,
//! or S3 `ETag` through OpenDAL) holds unchanged.

use crate::common;
#[cfg(feature = "opendal")]
use crate::common::site;

use std::path::Path;
use std::process::{Command, Output};

const SQL_URL: &str = "https://example.invalid/a.csv";
const DEPENDS_URL: &str = "https://example.invalid/b.csv";
const PRODUCES_URL: &str = "s3://example-bucket/out.parquet";

/// The command step both tests are about: it reads and produces a URL, and is gated by
/// a precondition that is never fresh (its file is old), so only the URLs can decide
/// whether it runs. `preface` adds steps before it.
fn project(preface: &str, tail: &str) -> tempfile::TempDir {
    let workspace = tempfile::tempdir().unwrap();
    let gate = workspace.path().join("gate.txt");
    std::fs::write(&gate, "old").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&gate)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 3600))
        .unwrap();
    let manifest = format!(
        "name: remote_probe\nengine: duckdb\ndb: probe.db\nsteps:\n{preface}  \
         - name: touch\n    command: \"true\"\n    depends_on: [{DEPENDS_URL}]\n    \
         produces: [{PRODUCES_URL}]\n    preconditions:\n      \
         - modified_after: {{ path: gate.txt, period: 24h }}\n{tail}"
    );
    std::fs::write(workspace.path().join("arcform.yaml"), manifest).unwrap();
    std::fs::write(
        workspace.path().join("load.sql"),
        format!("CREATE OR REPLACE TABLE t AS SELECT * FROM '{SQL_URL}';"),
    )
    .unwrap();
    workspace
}

fn arc(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir)
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .args(args)
        .output()
        .expect("spawn arc")
}

#[test]
fn a_url_is_a_remote_node_in_the_recorded_contract() {
    // `halt` fails first, so the run stops before `touch` and `load`; the contract is
    // written either way, and the graph is a property of the parsed manifest and SQL.
    let workspace = project(
        "  - name: halt\n    command: \"false\"\n",
        "  - name: load\n    sql: load.sql\n",
    );
    let run = arc(workspace.path(), &["run"]);
    assert!(!run.status.success(), "halt must fail so load never runs");

    let runs = workspace.path().join("build/.arcform/runs");
    let json = std::fs::read_dir(&runs)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.extension().and_then(|x| x.to_str()) == Some("json"))
        .expect("one contract");
    let contract: serde_json::Value =
        serde_json::from_slice(&std::fs::read(json).unwrap()).unwrap();
    let assets = contract["assets"].as_array().unwrap();
    for url in [SQL_URL, DEPENDS_URL, PRODUCES_URL] {
        let asset = assets
            .iter()
            .find(|a| a["name"] == url)
            .unwrap_or_else(|| panic!("{url} is a node of the graph: {assets:?}"));
        assert_eq!(asset["kind"], "remote", "{url}");
        assert!(asset["path"].is_null(), "{url} has no path on disk");
        assert!(asset["content_hash"].is_null(), "{url} is never hashed");
    }
}

#[test]
fn a_step_reading_an_uncheckable_url_runs_every_time_without_a_missing_file_warning() {
    let workspace = project("", "");
    let gate = workspace.path().join("gate.txt");
    for round in 1..=3 {
        let run = arc(workspace.path(), &["run"]);
        let stdout = String::from_utf8_lossy(&run.stdout);
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(run.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_eq!(
            common::step_outcome(&stdout, "touch"),
            "ran",
            "run {round}: the step reads a URL, so it must run and not skip:\n{stdout}"
        );
        assert!(
            !stdout.contains("Skipped "),
            "run {round}: the step's remote URLs yield no validator, so it must not skip:\n{stdout}"
        );
        assert!(
            !stderr.contains("example.invalid") && !stderr.contains("example-bucket"),
            "run {round}: no missing-file warning for a URL:\n{stderr}"
        );
        // After the first run has recorded a baseline, make the precondition fresh, so
        // that only the URLs can send the next run back to work.
        std::fs::File::options()
            .write(true)
            .open(&gate)
            .unwrap()
            .set_modified(std::time::SystemTime::now())
            .unwrap();
    }
}

#[test]
fn a_step_reading_an_http_url_skips_while_unchanged_and_reruns_when_etag_moves() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let etag = Arc::new(Mutex::new("\"v1\"".to_string()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/data.csv", listener.local_addr().unwrap());
    let etag_bg = Arc::clone(&etag);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                continue;
            }
            let raw = String::from_utf8_lossy(&buf[..n]);
            let if_none_match = raw.lines().skip(1).find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case("if-none-match")
                    .then(|| v.trim().to_string())
            });
            let current = etag_bg.lock().unwrap().clone();
            let reply = if if_none_match.as_deref() == Some(current.as_str()) {
                "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".to_string()
            } else {
                format!("HTTP/1.1 200 OK\r\nETag: {current}\r\nConnection: close\r\n\r\n")
            };
            let _ = stream.write_all(reply.as_bytes());
        }
    });

    let workspace = tempfile::tempdir().unwrap();
    let gate = workspace.path().join("gate.txt");
    std::fs::write(&gate, "old").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&gate)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 3600))
        .unwrap();
    let manifest = format!(
        "name: http_freshness\nengine: duckdb\ndb: probe.db\nsteps:\n  \
         - name: pull\n    command: \"true\"\n    depends_on: [{url}]\n    \
         preconditions:\n      - modified_after: {{ path: gate.txt, period: 24h }}\n"
    );
    std::fs::write(workspace.path().join("arcform.yaml"), manifest).unwrap();

    // Run 1: runs because gate is old; captures ETag "v1".
    let r1 = arc(workspace.path(), &["run"]);
    let out1 = String::from_utf8_lossy(&r1.stdout);
    assert!(r1.status.success(), "run 1 failed: {out1}");
    assert_eq!(
        common::step_outcome(&out1, "pull"),
        "ran",
        "run 1 must execute:\n{out1}"
    );

    // Freshen the local gate so only the remote URL decides freshness.
    std::fs::File::options()
        .write(true)
        .open(&gate)
        .unwrap()
        .set_modified(std::time::SystemTime::now())
        .unwrap();

    // Run 2: remote returns 304 -> skips!
    let r2 = arc(workspace.path(), &["run"]);
    let out2 = String::from_utf8_lossy(&r2.stdout);
    assert!(r2.status.success(), "run 2 failed: {out2}");
    assert!(
        common::step_outcome(&out2, "pull").starts_with("skip"),
        "run 2 must skip while remote ETag holds:\n{out2}"
    );

    // Move remote ETag -> Run 3 reruns!
    *etag.lock().unwrap() = "\"v2\"".to_string();
    let r3 = arc(workspace.path(), &["run"]);
    let out3 = String::from_utf8_lossy(&r3.stdout);
    assert!(r3.status.success(), "run 3 failed: {out3}");
    assert_eq!(
        common::step_outcome(&out3, "pull"),
        "ran",
        "run 3 must rerun after remote ETag changed:\n{out3}"
    );

    // Run 4: unchanged at "v2" -> skips again!
    let r4 = arc(workspace.path(), &["run"]);
    let out4 = String::from_utf8_lossy(&r4.stdout);
    assert!(r4.status.success(), "run 4 failed: {out4}");
    assert!(
        common::step_outcome(&out4, "pull").starts_with("skip"),
        "run 4 must skip once settled on new ETag:\n{out4}"
    );
}

#[cfg(feature = "opendal")]
#[test]
fn a_step_reading_and_producing_s3_urls_tracks_etag_via_opendal() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let in_etag = Arc::new(Mutex::new(Some("\"in-v1\"".to_string())));
    let out_etag = Arc::new(Mutex::new(Some("\"out-v1\"".to_string())));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());

    let in_bg = Arc::clone(&in_etag);
    let out_bg = Arc::clone(&out_etag);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                continue;
            }
            let raw = String::from_utf8_lossy(&buf[..n]);
            let path = raw
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            let etag = match path {
                "/test-bucket/in.parquet" => in_bg.lock().unwrap().clone(),
                "/test-bucket/out.parquet" => out_bg.lock().unwrap().clone(),
                _ => None,
            };
            let reply = match etag {
                Some(e) => format!(
                    "HTTP/1.1 200 OK\r\nETag: {e}\r\nContent-Length: 16\r\nConnection: close\r\n\r\n"
                ),
                None => "HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n".to_string(),
            };
            let _ = stream.write_all(reply.as_bytes());
        }
    });

    let workspace = tempfile::tempdir().unwrap();
    let gate = workspace.path().join("gate.txt");
    std::fs::write(&gate, "old").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&gate)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 3600))
        .unwrap();
    let manifest = "name: s3_freshness\nengine: duckdb\ndb: probe.db\nsteps:\n  \
         - name: sync\n    command: \"true\"\n    \
         depends_on: [s3://test-bucket/in.parquet]\n    \
         produces: [s3://test-bucket/out.parquet]\n    \
         preconditions:\n      - modified_after: { path: gate.txt, period: 24h }\n";
    std::fs::write(workspace.path().join("arcform.yaml"), manifest).unwrap();

    let run_arc = || {
        Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(workspace.path())
            .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
            .env("AWS_ENDPOINT_URL", &endpoint)
            .env("AWS_REGION", "us-east-1")
            .env("AWS_ACCESS_KEY_ID", "test")
            .env("AWS_SECRET_ACCESS_KEY", "test")
            .args(["run"])
            .output()
            .expect("spawn arc")
    };

    // Run 1: runs and records both S3 ETags via OpenDAL stat.
    let r1 = run_arc();
    let out1 = String::from_utf8_lossy(&r1.stdout);
    assert!(r1.status.success(), "run 1 failed: {out1}");
    assert_eq!(
        common::step_outcome(&out1, "sync"),
        "ran",
        "run 1 must execute:\n{out1}"
    );

    std::fs::File::options()
        .write(true)
        .open(&gate)
        .unwrap()
        .set_modified(std::time::SystemTime::now())
        .unwrap();

    // Run 2: both S3 ETags match -> skips!
    let r2 = run_arc();
    let out2 = String::from_utf8_lossy(&r2.stdout);
    assert!(r2.status.success(), "run 2 failed: {out2}");
    assert!(
        common::step_outcome(&out2, "sync").starts_with("skip"),
        "run 2 must skip while S3 ETags hold:\n{out2}"
    );

    // Move input ETag -> Run 3 reruns.
    *in_etag.lock().unwrap() = Some("\"in-v2\"".to_string());
    let r3 = run_arc();
    let out3 = String::from_utf8_lossy(&r3.stdout);
    assert!(r3.status.success(), "run 3 failed: {out3}");
    assert_eq!(
        common::step_outcome(&out3, "sync"),
        "ran",
        "run 3 must rerun when S3 input ETag changes:\n{out3}"
    );

    // Run 4: settled again -> skips.
    let r4 = run_arc();
    assert!(common::step_outcome(&String::from_utf8_lossy(&r4.stdout), "sync").starts_with("skip"));

    // Move output ETag externally -> Run 5 reruns.
    *out_etag.lock().unwrap() = Some("\"out-v2\"".to_string());
    let r5 = run_arc();
    let out5 = String::from_utf8_lossy(&r5.stdout);
    assert!(r5.status.success(), "run 5 failed: {out5}");
    assert_eq!(
        common::step_outcome(&out5, "sync"),
        "ran",
        "run 5 must rerun when S3 output ETag changes:\n{out5}"
    );

    // Delete output object (404) -> Run 6 reruns.
    *out_etag.lock().unwrap() = None;
    let r6 = run_arc();
    let out6 = String::from_utf8_lossy(&r6.stdout);
    assert!(r6.status.success(), "run 6 failed: {out6}");
    assert_eq!(
        common::step_outcome(&out6, "sync"),
        "ran",
        "run 6 must rerun when S3 output is missing:\n{out6}"
    );
}

/// A stand-in for S3 holding `/test-bucket/a.csv` while its body is `Some`, tagged by its
/// length. Returns its address, the body, and a count of the bodies sent.
#[cfg(feature = "opendal")]
fn bucket(
    body: &str,
) -> (
    String,
    std::sync::Arc<std::sync::Mutex<Option<String>>>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let held = Arc::new(Mutex::new(Some(body.to_string())));
    let sent = Arc::new(AtomicUsize::new(0));
    let (body, count) = (Arc::clone(&held), Arc::clone(&sent));
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                continue;
            }
            let is_get = buf.starts_with(b"GET ");
            let asked = String::from_utf8_lossy(&buf[..n]).into_owned();
            let held = body.lock().unwrap();
            let reply = match held.as_deref().filter(|_| asked.contains("/a.csv")) {
                Some(body) => {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nETag: \"v{0}\"\r\nContent-Length: {0}\r\n\
                         Connection: close\r\n\r\n",
                        body.len()
                    );
                    if is_get {
                        count.fetch_add(1, Ordering::SeqCst);
                        head + body
                    } else {
                        head
                    }
                }
                None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string(),
            };
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    (endpoint, held, sent)
}

/// `arc run --force` on a Protocol that copies `s3://test-bucket/a.csv` to `a.csv`.
#[cfg(feature = "opendal")]
fn fetch_from(dir: &Path, endpoint: &str, settings: &str) -> Output {
    std::fs::write(
        dir.join("arcform.yaml"),
        format!(
            "name: p\ndb: p.duckdb\nsteps:\n  - name: get\n    op: opendal_fetch@1\n    \
             with: {{ from: s3://test-bucket/a.csv, to: a.csv }}\n{settings}"
        ),
    )
    .unwrap();
    Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir)
        .env("ARCFORM_DB_DIR", dir.join("db"))
        .env("AWS_ENDPOINT_URL", endpoint)
        .env("AWS_REGION", "us-east-1")
        .env("AWS_ACCESS_KEY_ID", "test")
        .env("AWS_SECRET_ACCESS_KEY", "test")
        .args(["run", "--force"])
        .output()
        .expect("spawn arc")
}

#[cfg(feature = "opendal")]
#[test]
fn an_unchanged_object_isnt_downloaded_again() {
    use std::sync::atomic::Ordering;

    let (endpoint, held, sent) = bucket("id\n1\n");
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("a.csv");
    let fetch = |expected: &str, bodies: usize, why: &str| {
        let run = fetch_from(dir.path(), &endpoint, "");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(run.status.success(), "{why}: {stderr}");
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), expected, "{why}");
        assert_eq!(sent.load(Ordering::SeqCst), bodies, "{why}");
    };
    fetch("id\n1\n", 1, "the first run");
    fetch("id\n1\n", 1, "nothing had changed");
    *held.lock().unwrap() = Some("id\n1\n2\n".to_string());
    fetch("id\n1\n2\n", 2, "the object changed");
    std::fs::write(&copy, "edited").unwrap();
    fetch("id\n1\n2\n", 3, "the copy is not what was fetched");
}

#[cfg(feature = "opendal")]
#[test]
fn a_missing_object_is_reported_missing() {
    let (endpoint, held, _) = bucket("id\n1\n");
    *held.lock().unwrap() = None;
    let dir = tempfile::tempdir().unwrap();
    // `on: [http]` retries what a source answered and nothing else a fetch fails with, so
    // the second attempt shows arc knew the store had answered.
    let run = fetch_from(
        dir.path(),
        &endpoint,
        "    retry: { max_attempts: 2, backoff_sec: 0.01, on: [http] }\n",
    );
    let stderr = common::strip_ansi(&String::from_utf8_lossy(&run.stderr));
    assert_eq!(run.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("attempt 2/2"), "{stderr}");
    assert!(
        stderr.contains("opendal_fetch: read s3://test-bucket/a.csv: NotFound"),
        "{stderr}"
    );
    assert!(!dir.path().join("a.csv").exists());
}

#[cfg(feature = "opendal")]
#[test]
fn a_list_passes_over_an_object_the_store_doesnt_have() {
    use std::sync::atomic::Ordering;

    let (endpoint, _, sent) = bucket("id\n1\n");
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        r#"name: p
db: p.duckdb
steps:
  - name: objects
    for_each: { values: [a, b], key: k, not_found: [missing] }
    steps:
      - name: get
        op: opendal_fetch@1
        with: { from: "s3://test-bucket/{{k}}.csv", to: "got/{{k}}.csv" }
      - name: note
        command: echo "$ARC_ITEM_K" >> log.txt
        depends_on: ["got/{{k}}.csv"]
"#,
    )
    .unwrap();
    for _ in 0..2 {
        let run = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(dir.path())
            .env("ARCFORM_DB_DIR", dir.path().join("db"))
            .env("AWS_ENDPOINT_URL", &endpoint)
            .env("AWS_REGION", "us-east-1")
            .env("AWS_ACCESS_KEY_ID", "test")
            .env("AWS_SECRET_ACCESS_KEY", "test")
            .arg("run")
            .output()
            .expect("spawn arc");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(run.status.success(), "{stderr}");
        assert!(dir.path().join("got/a.csv").exists());
        assert!(!dir.path().join("got/b.csv").exists());
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("log.txt")).unwrap(),
            "a\n"
        );
    }
}

#[cfg(feature = "opendal")]
#[test]
fn an_object_that_cannot_be_put_in_place_fails_the_step() {
    let (endpoint, _, _) = bucket("id\n1\n");
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("a.csv")).unwrap();
    std::fs::write(dir.path().join("a.csv/kept"), "").unwrap();
    let run = fetch_from(dir.path(), &endpoint, "");
    let stderr = common::strip_ansi(&String::from_utf8_lossy(&run.stderr));
    assert!(!run.status.success(), "{stderr}");
    assert!(dir.path().join("a.csv/kept").exists());
    assert!(!dir.path().join("a.csv.part").exists(), "{stderr}");
}

// The `fresh` precondition asks again with the address and headers this record holds.
#[cfg(feature = "opendal")]
#[test]
fn an_object_fetched_over_http_is_kept_with_its_headers() {
    let site = site::Site::start();
    site.page("/a.csv", 200, "id\n1\n");
    let dir = tempfile::tempdir().unwrap();
    let fetch = |reader: &str| {
        std::fs::write(
            dir.path().join("arcform.yaml"),
            format!(
                "name: p\ndb: p.duckdb\nsteps:\n  - name: get\n    op: opendal_fetch@1\n    \
                 with:\n      from: {}/a.csv\n      to: a.csv\n      \
                 headers: {{ X-Reader: {reader} }}\n",
                site.url
            ),
        )
        .unwrap();
        let run = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(dir.path())
            .env("ARCFORM_DB_DIR", dir.path().join("db"))
            .args(["run", "--force"])
            .output()
            .expect("spawn arc");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(run.status.success(), "{stderr}");
        site.sent().len()
    };
    assert_eq!(fetch("other"), 1);
    assert_eq!(fetch("other"), 0, "nothing had changed");
    assert_eq!(fetch("arc"), 1, "other headers may get another file");
    let record = std::fs::read_to_string(dir.path().join("a.csv.arcmeta")).unwrap();
    for held in [
        format!("url: {}/a.csv", site.url),
        "X-Reader: arc".to_string(),
        "asked_unix: ".to_string(),
    ] {
        assert!(record.contains(&held), "no `{held}` in:\n{record}");
    }
}
