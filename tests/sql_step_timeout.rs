//! End-to-end: a SQL step past its time limit is stopped, reported as timed out and leaves
//! its table as it was, through the real `arc` binary. Needs a DuckDB 2 `duckdb` CLI on
//! PATH, as any `arc run` with a SQL step does.

#[allow(dead_code)]
use crate::common;

use std::path::Path;
use std::time::{Duration, Instant};

/// Replaces `t` with a count that takes far longer than [`STOPPED_WITHIN`] and prints nothing
/// until it is done.
const SLOW: &str = "CREATE OR REPLACE TABLE t AS \
     SELECT count(*) AS n FROM range(400000) a, range(1000000) b \
     WHERE hash(a.range, b.range) % 7 = 3;\n";

/// Well over the two-second limits below on a loaded machine, well under what [`SLOW`] takes.
const STOPPED_WITHIN: Duration = Duration::from_secs(30);

/// Build `t` holding 1, then run a manifest whose `slow` step runs `sql` over it. `top` goes at the
/// manifest's top level and `on_step` on the step. Returns the folder.
fn run_slow(top: &str, on_step: &str, sql: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let write = |path: &str, text: &str| std::fs::write(dir.path().join(path), text).unwrap();
    for folder in ["models", "build"] {
        std::fs::create_dir(dir.path().join(folder)).unwrap();
    }
    let head = "name: slow_sql\ndb: build/s.duckdb\n";
    let step = "steps:\n  - name: slow\n    sql: models/t.sql\n";
    write("arcform.yaml", &format!("{head}{step}"));
    write(
        "models/t.sql",
        "CREATE OR REPLACE TABLE t AS SELECT 1 AS n;\n",
    );
    common::arc_run(dir.path());

    write("arcform.yaml", &format!("{head}{top}{step}{on_step}"));
    write("models/t.sql", sql);
    let started = Instant::now();
    let (code, stdout, stderr) = common::arc_run_raw(dir.path());
    let took = started.elapsed();
    assert!(took < STOPPED_WITHIN, "ran for {took:?}:\n{stdout}{stderr}");
    assert_eq!(code, Some(2), "{stdout}{stderr}");
    assert!(stderr.contains("step 'slow' timed out"), "{stderr}");
    assert!(!stdout.contains("Ran slow"), "{stdout}");
    dir
}

/// What `t` holds, read by a new process, so the stopped one left the file readable.
fn t(dir: &Path) -> String {
    let duckdb = std::env::var_os("ARC_DUCKDB_BIN").unwrap_or_else(|| "duckdb".into());
    let out = std::process::Command::new(duckdb)
        // DuckDB prints Markdown to a coding agent otherwise.
        .env("DUCKDB_AGENT_MODE", "0")
        .args(["-noheader", "-list", "build/s.duckdb", "SELECT n FROM t"])
        .current_dir(dir)
        .output()
        .expect("spawn duckdb");
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// The newest run log.
fn newest_record(dir: &Path) -> serde_json::Value {
    let newest = std::fs::read_dir(dir.join("build/.arcform/runs"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .max()
        .unwrap();
    serde_json::from_str(&std::fs::read_to_string(newest).unwrap()).unwrap()
}

#[test]
fn a_sql_step_past_its_own_limit_is_stopped_and_its_table_kept() {
    let dir = run_slow(
        "hooks:\n  on_failure:\n    name: tell\n    command: echo \"$ARC_FAILED_STEP $ARC_EXIT_CODE\" > told\n",
        "    timeout_sec: 2\n",
        SLOW,
    );
    assert_eq!(t(dir.path()), "1");
    let told = std::fs::read_to_string(dir.path().join("told")).unwrap();
    assert_eq!(told.trim(), "slow timeout");
    let record = newest_record(dir.path());
    let status = &record["steps"][0]["status"];
    assert_eq!(status["state"], "failed", "{record}");
    let error = status["error"].as_str().unwrap_or_default();
    assert!(error.contains("step 'slow' timed out"), "{record}");
}

#[test]
fn a_sql_step_past_the_runs_limit_is_stopped_and_its_table_kept() {
    let dir = run_slow("timeout_sec: 2\n", "", SLOW);
    assert_eq!(t(dir.path()), "1");
}

// docs/PRODUCTION.md tells an author to do this to keep all of a file's statements or none.
#[test]
fn a_stopped_step_that_opened_a_transaction_keeps_none_of_its_statements() {
    let sql = format!("BEGIN;\nUPDATE t SET n = 2;\n{SLOW}COMMIT;\n");
    let dir = run_slow("", "    timeout_sec: 2\n", &sql);
    assert_eq!(t(dir.path()), "1");
}
