//! `arc run --protocol-ref` records the published Protocol a run ran, and nothing else does.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const REFERENCE: &str = "gleif/lei@0123456789abcdef0123456789abcdef01234567";

/// `arc run <args>` in `dir`, with `PROTOCOL_REF` set as the runner image sets it.
fn arc_run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir)
        .env("ARCFORM_DB_DIR", dir.join("dbs"))
        .env("PROTOCOL_REF", REFERENCE)
        .arg("run")
        .args(args)
        .output()
        .expect("spawn arc run")
}

/// Every run log under `dir`, wherever a nested run wrote it.
fn run_logs(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(run_logs(&path));
        } else if path.parent().unwrap().ends_with(".arcform/runs")
            && path.extension().is_some_and(|e| e == "json")
        {
            found.push(path);
        }
    }
    found
}

/// Each run log's Protocol name and the reference it records.
fn references(dir: &Path) -> Vec<(String, Option<String>)> {
    let mut all: Vec<_> = run_logs(dir)
        .iter()
        .map(|path| {
            let log: serde_json::Value =
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            let protocol = &log["run"]["protocol"];
            (
                protocol["name"].as_str().unwrap().to_string(),
                protocol
                    .get("reference")
                    .map(|r| r.as_str().unwrap().to_string()),
            )
        })
        .collect();
    all.sort();
    all
}

fn protocol(dir: &Path, name: &str, step: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("arcform.yaml"),
        format!("name: {name}\nsteps:\n  - name: only\n{step}"),
    )
    .unwrap();
}

#[test]
fn a_run_records_the_reference_it_was_given_and_its_child_run_does_not() {
    let dir = tempfile::tempdir().unwrap();
    protocol(
        dir.path(),
        "parent",
        "    op: run_protocol@1\n    with:\n      protocol: ./child\n",
    );
    protocol(&dir.path().join("child"), "child", "    command: echo ok\n");
    let out = arc_run(dir.path(), &["--protocol-ref", REFERENCE]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let found = references(dir.path());
    assert!(found.contains(&("parent".into(), Some(REFERENCE.into()))));
    assert!(
        found.contains(&("child".into(), None)),
        "the child ran, and records no address: {found:?}"
    );
}

#[test]
fn a_run_that_fails_records_its_reference_too() {
    let dir = tempfile::tempdir().unwrap();
    protocol(dir.path(), "fails", "    command: \"false\"\n");
    let out = arc_run(dir.path(), &["--protocol-ref", REFERENCE]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        references(dir.path()),
        [("fails".to_string(), Some(REFERENCE.to_string()))]
    );
}

#[test]
fn a_run_given_no_reference_records_none_whatever_the_environment_holds() {
    let dir = tempfile::tempdir().unwrap();
    protocol(dir.path(), "local", "    command: echo ok\n");
    assert!(arc_run(dir.path(), &[]).status.success());
    assert_eq!(references(dir.path()), [("local".to_string(), None)]);
}

#[test]
fn a_malformed_reference_is_refused_before_anything_runs() {
    let dir = tempfile::tempdir().unwrap();
    protocol(dir.path(), "local", "    command: echo hi > ran.txt\n");
    let out = arc_run(dir.path(), &["--protocol-ref", "gleif/lei@main"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("<namespace>/<name>@<commit>"), "{err}");
    assert!(!dir.path().join("ran.txt").exists());
}
