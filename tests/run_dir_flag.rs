//! `arc run --dir <dir>` runs the Protocol in `<dir>` from any working directory, and its
//! outputs land under that folder, as the other Protocol verbs behave.
//!
//! Needs a `duckdb` CLI on PATH, the same requirement as any `arc run`.

use std::process::Command;

#[test]
fn run_dir_runs_a_protocol_from_outside_its_folder() {
    let project = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("arcform.yaml"),
        "name: run_dir\nengine: duckdb\ndb: run_dir.duckdb\nsteps:\n  - name: made\n    sql: made.sql\n  - name: shelled\n    command: echo hi > from_command.txt\n",
    )
    .unwrap();
    std::fs::write(
        project.path().join("made.sql"),
        "CREATE TABLE made AS SELECT 1 AS x;\nCOPY made TO 'made.csv';\n",
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(elsewhere.path())
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .arg("run")
        .arg("--dir")
        .arg(project.path())
        .output()
        .expect("spawn arc run");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let runs = project.path().join("build/.arcform/runs");
    assert!(runs.is_dir(), "the run log goes under the Protocol folder");
    assert!(project.path().join("run_dir.duckdb").exists());
    assert!(
        project.path().join("made.csv").exists(),
        "a SQL step's relative path resolves inside the Protocol folder"
    );
    assert!(
        project.path().join("from_command.txt").exists(),
        "a command step runs in the Protocol folder"
    );
    assert!(
        std::fs::read_dir(elsewhere.path())
            .unwrap()
            .next()
            .is_none(),
        "nothing is written in the working directory"
    );
}

#[test]
fn run_dir_names_a_folder_with_no_protocol() {
    let empty = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .args(["run", "--dir"])
        .arg(empty.path())
        .output()
        .expect("spawn arc run");
    assert_ne!(out.status.code(), Some(0));
}

#[test]
fn run_dir_keeps_a_relative_db_dir_relative_to_where_arc_started() {
    let project = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("arcform.yaml"),
        "name: run_dir_rel\nengine: duckdb\nsteps:\n  - name: made\n    sql: made.sql\n",
    )
    .unwrap();
    std::fs::write(
        project.path().join("made.sql"),
        "CREATE TABLE made AS SELECT 1 AS x;\n",
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(elsewhere.path())
        .env("ARCFORM_DB_DIR", "dbs")
        .args(["run", "--dir"])
        .arg(project.path())
        .output()
        .expect("spawn arc run");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        elsewhere.path().join("dbs").is_dir(),
        "the database folder is where arc started"
    );
    assert!(
        !project.path().join("dbs").exists(),
        "and not in the Protocol folder"
    );
}

#[test]
fn preflight_assets_dir_reads_the_protocol_from_outside_its_folder() {
    let project = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("arcform.yaml"),
        "name: run_dir_pf\nengine: duckdb\nsteps:\n  - name: made\n    sql: made.sql\n",
    )
    .unwrap();
    std::fs::write(
        project.path().join("made.sql"),
        "CREATE TABLE made AS SELECT 1 AS x;\n",
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(elsewhere.path())
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .args(["run", "--preflight-assets", "--json", "--dir"])
        .arg(project.path())
        .output()
        .expect("spawn arc run");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice::<serde_json::Value>(&out.stdout).expect("the report is JSON");
}

#[test]
fn a_folder_that_does_not_exist_is_refused_by_name() {
    let elsewhere = tempfile::tempdir().unwrap();
    let missing = elsewhere.path().join("no-such-folder");
    for extra in [&[][..], &["--preflight-assets"][..]] {
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(elsewhere.path())
            .arg("run")
            .args(extra)
            .arg("--dir")
            .arg(&missing)
            .output()
            .expect("spawn arc run");
        assert_ne!(out.status.code(), Some(0));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("cannot enter") && stderr.contains("no-such-folder"),
            "stderr: {stderr}"
        );
    }
}
