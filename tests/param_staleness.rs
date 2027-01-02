//! End-to-end parameter staleness through the real `arc` binary and a real DuckDB.
//!
//! Mirrors the `brewtrend` and code-list shape: an upstream `load` step that reads no
//! parameter, a middle `trending` step that reads `getenv('ARC_PARAM_THRESHOLD')`, and a
//! downstream `rank` step that depends on `trending`'s table. Changing `--param` must
//! re-run `trending` and `rank` (leaving `load` skipped) and update the built table;
//! re-running with the same value must skip everything; switching back to the default
//! must re-run `trending` and `rank` again.

use std::path::Path;
use std::process::Command;

use crate::common;
use common::{step_outcome, strip_ansi};

const MANIFEST: &str = r#"name: param_staleness
engine: duckdb
db: build/param_staleness.db
params:
  threshold:
    default: "10"
steps:
  - name: load
    sql: models/load.sql
  - name: trending
    sql: models/trending.sql
  - name: rank
    sql: models/rank.sql
"#;

const LOAD_SQL: &str = "\
-- ARC_PARAM_THRESHOLD is applied in trending.sql, not here.
CREATE OR REPLACE TABLE raw_items AS
SELECT * FROM (VALUES ('a', 5), ('b', 20), ('c', 60)) AS t(name, installs);
";

const TRENDING_SQL: &str = "\
SET VARIABLE threshold = CAST(getenv('ARC_PARAM_THRESHOLD') AS INTEGER);
CREATE OR REPLACE TABLE filtered AS
SELECT name, installs
FROM raw_items
WHERE installs >= getvariable('threshold');
";

const RANK_SQL: &str = "\
CREATE OR REPLACE TABLE ranking AS
SELECT name, installs FROM filtered ORDER BY installs DESC;
";

fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("models")).unwrap();
    std::fs::write(dir.path().join("arcform.yaml"), MANIFEST).unwrap();
    std::fs::write(dir.path().join("models/load.sql"), LOAD_SQL).unwrap();
    std::fs::write(dir.path().join("models/trending.sql"), TRENDING_SQL).unwrap();
    std::fs::write(dir.path().join("models/rank.sql"), RANK_SQL).unwrap();
    dir
}

fn arc_run_with(project: &Path, extra_args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(project)
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .arg("run")
        .args(extra_args)
        .output()
        .expect("spawn arc run");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "arc run {:?} failed (code {:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        extra_args,
        out.status.code()
    );
    stdout
}

fn ranked_names(project: &Path) -> Vec<String> {
    let out = Command::new("duckdb")
        .env("DUCKDB_AGENT_MODE", "0")
        .arg(project.join("build/param_staleness.db"))
        .args([
            "-noheader",
            "-list",
            "-readonly",
            "-c",
            "SELECT name FROM ranking ORDER BY installs DESC",
        ])
        .output()
        .expect("spawn duckdb");
    assert!(out.status.success(), "duckdb: {:?}", out);
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

#[test]
fn changing_param_reruns_reading_step_and_downstream_while_skipping_unrelated_upstream() {
    let dir = project();

    // Run 1 (default threshold=10): all three steps run; items >= 10 are c (60), b (20).
    let r1 = arc_run_with(dir.path(), &[]);
    assert_eq!(step_outcome(&r1, "load"), "ran");
    assert_eq!(step_outcome(&r1, "trending"), "ran");
    assert_eq!(step_outcome(&r1, "rank"), "ran");
    assert_eq!(ranked_names(dir.path()), vec!["c", "b"]);

    // Run 2 (default threshold=10 again): every step skips as hash_clean.
    let r2 = arc_run_with(dir.path(), &[]);
    assert_eq!(step_outcome(&r2, "load"), "skip: hash_clean");
    assert_eq!(step_outcome(&r2, "trending"), "skip: hash_clean");
    assert_eq!(step_outcome(&r2, "rank"), "skip: hash_clean");

    // Run 3 (--param threshold=50): load skips, trending + rank re-run, ranking updates to [c].
    let r3 = arc_run_with(dir.path(), &["--param", "threshold=50"]);
    let r3_plain = strip_ansi(&r3);
    assert!(
        r3_plain.contains("param 'threshold' changed"),
        "expected stale reason naming threshold, got:\n{r3_plain}"
    );
    assert!(
        !r3_plain.contains("=50"),
        "stale reason must not print parameter value:\n{r3_plain}"
    );
    assert_eq!(step_outcome(&r3, "load"), "skip: hash_clean");
    assert_eq!(step_outcome(&r3, "trending"), "ran");
    assert_eq!(step_outcome(&r3, "rank"), "ran");
    assert_eq!(ranked_names(dir.path()), vec!["c"]);

    // Run 4 (--param threshold=50 again): every step skips.
    let r4 = arc_run_with(dir.path(), &["--param", "threshold=50"]);
    assert_eq!(step_outcome(&r4, "load"), "skip: hash_clean");
    assert_eq!(step_outcome(&r4, "trending"), "skip: hash_clean");
    assert_eq!(step_outcome(&r4, "rank"), "skip: hash_clean");

    // Run 5 (back to default threshold=10): trending + rank re-run, ranking returns to [c, b].
    let r5 = arc_run_with(dir.path(), &[]);
    assert_eq!(step_outcome(&r5, "load"), "skip: hash_clean");
    assert_eq!(step_outcome(&r5, "trending"), "ran");
    assert_eq!(step_outcome(&r5, "rank"), "ran");
    assert_eq!(ranked_names(dir.path()), vec!["c", "b"]);
}

/// A value one command captures with `output:` is not a manifest parameter and is no file
/// or table, yet the table built from it follows it, as do the tables built from that one.
#[test]
fn changing_a_captured_value_reruns_the_step_that_reads_it() {
    let dir = project();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        MANIFEST
            .replace("params:\n  threshold:\n    default: \"10\"\n", "")
            .replace(
                "steps:\n",
                "steps:\n  - name: read_threshold\n    command: \"cat threshold.txt\"\n    output: threshold\n",
            ),
    )
    .unwrap();

    let threshold = dir.path().join("threshold.txt");
    std::fs::write(&threshold, "10").unwrap();
    arc_run_with(dir.path(), &[]);
    assert_eq!(ranked_names(dir.path()), vec!["c", "b"]);

    let same = arc_run_with(dir.path(), &[]);
    for step in ["load", "trending", "rank"] {
        assert_eq!(step_outcome(&same, step), "skip: hash_clean");
    }

    std::fs::write(&threshold, "50").unwrap();
    let changed = arc_run_with(dir.path(), &[]);
    assert_eq!(step_outcome(&changed, "load"), "skip: hash_clean");
    assert_eq!(step_outcome(&changed, "trending"), "ran");
    assert_eq!(step_outcome(&changed, "rank"), "ran");
    assert_eq!(ranked_names(dir.path()), vec!["c"]);
}

/// A step that runs on every run (a check and an ungated command) brings the
/// precondition-gated command whose `output:` value it names, so the value is set on
/// subsequent runs while skippable steps stay skipped until the captured value changes.
#[test]
fn an_always_running_step_runs_the_skipped_command_whose_captured_value_it_names() {
    let dir = project();
    std::fs::create_dir_all(dir.path().join("checks")).unwrap();
    std::fs::write(
        dir.path().join("checks/threshold_set.sql"),
        "SELECT 1 WHERE getenv('ARC_PARAM_THRESHOLD') = '';\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("fresh.txt"), "ok").unwrap();
    let base = MANIFEST
        .replace("params:\n  threshold:\n    default: \"10\"\n", "")
        .replace(
            "steps:\n",
            "steps:\n  - name: read_threshold\n    command: \"cat threshold.txt\"\n    output: threshold\n    preconditions:\n      - modified_after:\n          path: fresh.txt\n          period: 24h\n",
        );
    std::fs::write(
        dir.path().join("arcform.yaml"),
        format!(
            "{base}  - name: verify_threshold\n    check: checks/threshold_set.sql\n    risk: threshold captured output must be set\n  - name: record_threshold\n    command: \"printf '%s' \\\"$ARC_PARAM_THRESHOLD\\\" > build/seen.txt\"\n"
        ),
    )
    .unwrap();

    let threshold = dir.path().join("threshold.txt");
    let seen = dir.path().join("build/seen.txt");
    std::fs::write(&threshold, "10").unwrap();

    // Run 1: fresh.txt is already fresh, yet read_threshold runs so check and ungated command see "10".
    let r1 = arc_run_with(dir.path(), &[]);
    assert_eq!(step_outcome(&r1, "read_threshold"), "ran");
    assert_eq!(step_outcome(&r1, "verify_threshold"), "ran");
    assert_eq!(step_outcome(&r1, "record_threshold"), "ran");
    assert_eq!(std::fs::read_to_string(&seen).unwrap(), "10");
    assert_eq!(ranked_names(dir.path()), vec!["c", "b"]);

    // Run 2 (same value): read_threshold still runs for the check and ungated command,
    // while load, trending and rank stay skipped.
    let r2 = arc_run_with(dir.path(), &[]);
    assert_eq!(step_outcome(&r2, "read_threshold"), "ran");
    for step in ["load", "trending", "rank"] {
        assert_eq!(step_outcome(&r2, step), "skip: hash_clean");
    }
    assert_eq!(step_outcome(&r2, "verify_threshold"), "ran");
    assert_eq!(step_outcome(&r2, "record_threshold"), "ran");
    assert_eq!(std::fs::read_to_string(&seen).unwrap(), "10");

    // Run 3 (value changes while fresh.txt is still fresh): trending and rank rerun too.
    std::fs::write(&threshold, "50").unwrap();
    let r3 = arc_run_with(dir.path(), &[]);
    assert_eq!(step_outcome(&r3, "read_threshold"), "ran");
    assert_eq!(step_outcome(&r3, "load"), "skip: hash_clean");
    assert_eq!(step_outcome(&r3, "trending"), "ran");
    assert_eq!(step_outcome(&r3, "rank"), "ran");
    assert_eq!(step_outcome(&r3, "verify_threshold"), "ran");
    assert_eq!(step_outcome(&r3, "record_threshold"), "ran");
    assert_eq!(std::fs::read_to_string(&seen).unwrap(), "50");
    assert_eq!(ranked_names(dir.path()), vec!["c"]);
}

/// A precondition-gated capture feeding an ungated command that captures its own value for a
/// SQL step must still run on an unchanged re-run: otherwise the ungated command runs with
/// `ARC_PARAM_A` unset, captures a broken `b`, and the SQL step overwrites its table.
#[test]
fn an_ungated_capturing_command_preserves_an_upstream_capture_for_sql() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("models")).unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        r#"name: capture_chain
engine: duckdb
db: build/capture_chain.db
steps:
  - name: get_a
    command: "touch fresh.txt && cat a.txt"
    output: a
    preconditions:
      - modified_after:
          path: fresh.txt
          period: 24h
  - name: get_b
    command: "printf 'derived-%s' \"$ARC_PARAM_A\""
    output: b
  - name: label
    sql: models/label.sql
"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("models/label.sql"),
        "CREATE OR REPLACE TABLE labels AS SELECT getenv('ARC_PARAM_B') AS val;\n",
    )
    .unwrap();

    let read_labels = || -> Vec<String> {
        let out = Command::new("duckdb")
            .env("DUCKDB_AGENT_MODE", "0")
            .arg(dir.path().join("build/capture_chain.db"))
            .args([
                "-noheader",
                "-list",
                "-readonly",
                "-c",
                "SELECT val FROM labels",
            ])
            .output()
            .expect("spawn duckdb");
        assert!(out.status.success(), "duckdb: {:?}", out);
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()
    };

    let a_path = dir.path().join("a.txt");
    std::fs::write(&a_path, "alpha").unwrap();

    // Run 1: fresh.txt is absent, so get_a creates it and captures "alpha"; get_b derives
    // "derived-alpha" and label writes it to DuckDB.
    let r1 = arc_run_with(dir.path(), &[]);
    assert_eq!(step_outcome(&r1, "get_a"), "ran");
    assert_eq!(step_outcome(&r1, "get_b"), "ran");
    assert_eq!(step_outcome(&r1, "label"), "ran");
    assert_eq!(read_labels(), vec!["derived-alpha"]);

    // Run 2 (unchanged, fresh.txt is fresh): get_a still runs for get_b, get_b derives the
    // same "derived-alpha", and label stays skipped without overwriting its table.
    let r2 = arc_run_with(dir.path(), &[]);
    assert_eq!(step_outcome(&r2, "get_a"), "ran");
    assert_eq!(step_outcome(&r2, "get_b"), "ran");
    assert_eq!(step_outcome(&r2, "label"), "skip: hash_clean");
    assert_eq!(read_labels(), vec!["derived-alpha"]);

    // Run 3 (a.txt changes while fresh.txt is still fresh): get_a captures "beta", get_b
    // derives "derived-beta", and label reruns to update its table.
    std::fs::write(&a_path, "beta").unwrap();
    let r3 = arc_run_with(dir.path(), &[]);
    assert_eq!(step_outcome(&r3, "get_a"), "ran");
    assert_eq!(step_outcome(&r3, "get_b"), "ran");
    assert_eq!(step_outcome(&r3, "label"), "ran");
    assert_eq!(read_labels(), vec!["derived-beta"]);

    // Run 4 (unchanged again): label returns to skipped and keeps "derived-beta".
    let r4 = arc_run_with(dir.path(), &[]);
    assert_eq!(step_outcome(&r4, "get_a"), "ran");
    assert_eq!(step_outcome(&r4, "get_b"), "ran");
    assert_eq!(step_outcome(&r4, "label"), "skip: hash_clean");
    assert_eq!(read_labels(), vec!["derived-beta"]);
}
