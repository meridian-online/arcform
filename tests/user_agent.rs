//! End to end: a program that runs arc and sets `ARC_USER_AGENT` is named first in the
//! User-Agent of `http_fetch`'s request and of the HTTP a SQL step's DuckDB sends, and a
//! value that cannot go in a header refuses the run before anything is sent.

#[allow(dead_code)]
use crate::common;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

/// Each request's path and User-Agent, as the server received them.
type Seen = Arc<Mutex<Vec<(String, String)>>>;

/// A server on a free local port that answers every request with a one-column CSV and
/// keeps each request's path and User-Agent. Returns its base URL and what it kept.
fn server() -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&seen);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                continue;
            }
            let raw = String::from_utf8_lossy(&buf[..n]).to_string();
            let mut lines = raw.lines();
            let request = lines.next().unwrap_or_default();
            let method = request.split(' ').next().unwrap_or_default().to_string();
            let path = request.split(' ').nth(1).unwrap_or_default().to_string();
            let agent = lines
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("user-agent")
                        .then(|| v.trim().to_string())
                })
                .unwrap_or_default();
            kept.lock().unwrap().push((path, agent));
            let body = "a\n1\n";
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/csv\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            if method != "HEAD" {
                let _ = stream.write_all(body.as_bytes());
            }
        }
    });
    (base, seen)
}

/// A Protocol that fetches `<base>/fetched.csv` with `http_fetch` and reads
/// `<base>/read.csv` in a SQL step.
fn project(base: &str) -> tempfile::TempDir {
    let workspace = tempfile::tempdir().unwrap();
    let manifest = format!(
        "name: user_agent\nengine: duckdb\ndb: ua.db\nsteps:\n  \
         - name: fetch\n    op: http_fetch@1\n    with:\n      url: {base}/fetched.csv\n      \
         out: build/fetched.csv\n  \
         - name: load\n    sql: load.sql\n"
    );
    std::fs::write(workspace.path().join("arcform.yaml"), manifest).unwrap();
    std::fs::write(
        workspace.path().join("load.sql"),
        format!("CREATE OR REPLACE TABLE t AS SELECT * FROM read_csv('{base}/read.csv');"),
    )
    .unwrap();
    workspace
}

fn arc_run(dir: &Path, caller: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_arc"));
    command
        .current_dir(dir)
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .env_remove("ARC_USER_AGENT")
        .arg("run");
    if let Some(caller) = caller {
        command.env("ARC_USER_AGENT", caller);
    }
    command.output().expect("spawn arc")
}

/// The User-Agents the server saw for `path`.
fn agents_for(seen: &Mutex<Vec<(String, String)>>, path: &str) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(p, _)| p == path)
        .map(|(_, agent)| agent.clone())
        .collect()
}

fn ran(run: &Output) {
    assert!(
        run.status.success(),
        "run failed:\n{}\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
}

#[test]
fn the_caller_is_named_first_in_fetch_and_duckdb_requests() {
    let (base, seen) = server();
    let workspace = project(&base);
    let run = arc_run(
        workspace.path(),
        Some("Brightfield/1.4 (+https://example.org)"),
    );
    ran(&run);

    let fetched = agents_for(&seen, "/fetched.csv");
    assert!(!fetched.is_empty(), "http_fetch reached the server");
    for agent in &fetched {
        assert_eq!(
            agent,
            "Brightfield/1.4 (+https://example.org) arcform-http_fetch/1 (+https://meridian.online)"
        );
    }

    // arc probes the URL a SQL step reads for freshness, and DuckDB then reads it: both
    // name the caller first.
    let read = agents_for(&seen, "/read.csv");
    assert!(
        read.iter()
            .any(|agent| agent.starts_with("Brightfield/1.4 (+https://example.org) duckdb/")),
        "DuckDB names the caller before itself: {read:?}"
    );
    for agent in &read {
        assert!(
            agent.starts_with("Brightfield/1.4 (+https://example.org) "),
            "{agent}"
        );
    }
}

#[test]
fn without_a_caller_arc_sends_its_own_user_agent() {
    let (base, seen) = server();
    let workspace = project(&base);
    ran(&arc_run(workspace.path(), None));

    let fetched = agents_for(&seen, "/fetched.csv");
    assert!(!fetched.is_empty(), "http_fetch reached the server");
    for agent in fetched {
        assert_eq!(agent, "arcform-http_fetch/1 (+https://meridian.online)");
    }
    let read = agents_for(&seen, "/read.csv");
    assert!(
        read.iter().any(|agent| agent.starts_with("duckdb/")),
        "DuckDB sends its own User-Agent: {read:?}"
    );
    for agent in &read {
        assert!(
            agent.starts_with("duckdb/") || agent.starts_with("arcform-http_fetch/1 "),
            "{agent}"
        );
    }
}

#[test]
fn a_caller_with_a_line_break_refuses_the_run_before_any_request() {
    let (base, seen) = server();
    let workspace = project(&base);
    let run = arc_run(workspace.path(), Some("Brightfield/1.4\r\nX-Injected: 1"));
    assert!(!run.status.success(), "the run is refused");
    let stderr = common::strip_ansi(&String::from_utf8_lossy(&run.stderr));
    assert!(stderr.contains("ARC_USER_AGENT"), "{stderr}");
    assert!(seen.lock().unwrap().is_empty(), "nothing was sent");
}

#[test]
fn a_step_reading_only_local_data_does_not_load_httpfs_for_the_caller() {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace.path().join("arcform.yaml"),
        "name: local_only\nengine: duckdb\ndb: local.db\nsteps:\n  - name: load\n    sql: load.sql\n",
    )
    .unwrap();
    std::fs::write(
        workspace.path().join("load.sql"),
        "CREATE OR REPLACE TABLE t AS SELECT 1 AS a;",
    )
    .unwrap();
    let run = arc_run(workspace.path(), Some("Brightfield/1.4"));
    ran(&run);
    let runs = workspace.path().join("build/.arcform/runs");
    for entry in std::fs::read_dir(&runs).unwrap().flatten() {
        let path = entry.path();
        if path.extension().and_then(|x| x.to_str()) == Some("json") {
            let record = std::fs::read_to_string(&path).unwrap();
            assert!(
                !record.contains("httpfs"),
                "a local step loaded httpfs: {}",
                path.display()
            );
        }
    }
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(!stderr.contains("httpfs"), "{stderr}");
}
