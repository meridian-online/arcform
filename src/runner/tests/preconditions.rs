//! Step preconditions, and how they combine with staleness.

use super::*;

// ---- Step Preconditions Tests ----

// YAML with preconditions deserialises correctly.
#[test]
fn test_pre_preconditions_deserialise() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
steps:
  - name: fetch
    command: "curl http://example.com"
    preconditions:
      - modified_after:
          path: data/output.json
          period: 24h
      - command: "test -f /tmp/ready"
"#;
    setup_project(dir.path(), yaml, &[]);
    let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
    assert_eq!(manifest.top_level_steps()[0].preconditions.len(), 2);
}

// YAML without preconditions still works (backwards compat).
#[test]
fn test_pre_no_preconditions_backwards_compat() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: greet\n    command: echo hello\n";
    setup_project(dir.path(), yaml, &[]);
    let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
    assert!(manifest.top_level_steps()[0].preconditions.is_empty());
}

// Command step with passing precondition is skipped.
#[test]
fn test_pre_command_with_fresh_precondition_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
steps:
  - name: fetch
    command: "echo fetching"
    preconditions:
      - command: "true"
"#;
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    // Precondition "true" exits 0 → fresh → step skipped.
    let calls = engine.calls.borrow();
    assert!(
        calls.is_empty(),
        "command step with fresh precondition should be skipped, got {} calls",
        calls.len()
    );
}

// Command step with failing precondition runs.
#[test]
fn test_pre_command_with_stale_precondition_runs() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
steps:
  - name: fetch
    command: "echo fetching"
    preconditions:
      - command: "false"
"#;
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    // Precondition "false" exits non-zero → stale → step runs.
    let calls = engine.calls.borrow();
    assert_eq!(
        calls.len(),
        1,
        "command step with stale precondition should run"
    );
    assert!(matches!(&calls[0], MockCall::Command { command, .. } if command == "echo fetching"));
}

// Command steps without preconditions still always re-run.
// (Verified by existing test_v03_command_always_reruns — this is a confirmation.)
#[test]
fn test_pre_command_no_preconditions_always_runs() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: greet\n    command: echo hello\n";
    setup_project(dir.path(), yaml, &[]);

    let engine = MockEngine::new();
    let state = MockStateBackend::new();

    // First run.
    run(dir.path(), &engine, &state, false).unwrap();

    // Second run — command without preconditions should still execute.
    let engine2 = MockEngine::new();
    run(dir.path(), &engine2, &state, false).unwrap();
    let calls = engine2.calls.borrow();
    assert_eq!(
        calls.len(),
        1,
        "command step without preconditions should always re-run"
    );
}

// SQL + preconditions — fresh hash + stale precondition → runs.
#[test]
fn test_pre_sql_fresh_hash_stale_precondition_runs() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
steps:
  - name: transform
    sql: models/transform.sql
    preconditions:
      - command: "false"
"#;
    setup_project(dir.path(), yaml, &[("models/transform.sql", "SELECT 1;")]);
    let engine = MockEngine::new();
    let state = MockStateBackend::new();

    // First run — establishes hash state.
    run(dir.path(), &engine, &state, false).unwrap();

    // Second run — hash is fresh but precondition says stale → should run.
    let engine2 = MockEngine::new();
    run(dir.path(), &engine2, &state, false).unwrap();
    let calls = engine2.calls.borrow();
    let sql_calls: Vec<_> = calls
        .iter()
        .filter(|c| matches!(c, MockCall::Sql { .. }))
        .collect();
    assert_eq!(
        sql_calls.len(),
        1,
        "SQL step should run when precondition is stale"
    );
}

// SQL + preconditions — stale hash + fresh precondition → runs.
#[test]
fn test_pre_sql_stale_hash_fresh_precondition_runs() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
steps:
  - name: transform
    sql: models/transform.sql
    preconditions:
      - command: "true"
"#;
    setup_project(dir.path(), yaml, &[("models/transform.sql", "SELECT 1;")]);
    let engine = MockEngine::new();
    let state = MockStateBackend::new();

    // First run — establishes hash state.
    run(dir.path(), &engine, &state, false).unwrap();

    // Edit SQL to make hash stale.
    fs::write(dir.path().join("models/transform.sql"), "SELECT 2;").unwrap();

    // Second run — hash is stale even though precondition is fresh → should run (AND).
    let engine2 = MockEngine::new();
    run(dir.path(), &engine2, &state, false).unwrap();
    let calls = engine2.calls.borrow();
    let sql_calls: Vec<_> = calls
        .iter()
        .filter(|c| matches!(c, MockCall::Sql { .. }))
        .collect();
    assert_eq!(
        sql_calls.len(),
        1,
        "SQL step should run when hash is stale (AND semantics)"
    );
}

// SQL + preconditions — both fresh → skips.
#[test]
fn test_pre_sql_both_fresh_skips() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
steps:
  - name: transform
    sql: models/transform.sql
    preconditions:
      - command: "true"
"#;
    setup_project(dir.path(), yaml, &[("models/transform.sql", "SELECT 1;")]);
    let engine = MockEngine::new();
    let state = MockStateBackend::new();

    // First run — establishes hash state.
    run(dir.path(), &engine, &state, false).unwrap();

    // Second run — hash is fresh AND precondition is fresh → should skip.
    let engine2 = MockEngine::new();
    run(dir.path(), &engine2, &state, false).unwrap();
    let calls = engine2.calls.borrow();
    let sql_calls: Vec<_> = calls
        .iter()
        .filter(|c| matches!(c, MockCall::Sql { .. }))
        .collect();
    assert_eq!(
        sql_calls.len(),
        0,
        "SQL step should be skipped when both hash and precondition are fresh"
    );
}

// SQL + preconditions — both stale → runs.
#[test]
fn test_pre_sql_both_stale_runs() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
steps:
  - name: transform
    sql: models/transform.sql
    preconditions:
      - command: "false"
"#;
    setup_project(dir.path(), yaml, &[("models/transform.sql", "SELECT 1;")]);
    let engine = MockEngine::new();
    let state = MockStateBackend::new();

    // First run.
    run(dir.path(), &engine, &state, false).unwrap();

    // Edit SQL + precondition is false → both stale → runs.
    fs::write(dir.path().join("models/transform.sql"), "SELECT 2;").unwrap();
    let engine2 = MockEngine::new();
    run(dir.path(), &engine2, &state, false).unwrap();
    let calls = engine2.calls.borrow();
    let sql_calls: Vec<_> = calls
        .iter()
        .filter(|c| matches!(c, MockCall::Sql { .. }))
        .collect();
    assert_eq!(
        sql_calls.len(),
        1,
        "SQL step should run when both hash and precondition are stale"
    );
}

// SQL steps without preconditions use hash staleness unchanged.
// (Verified by the existing v0.3 asset-graph tests — this confirms no regression.)
#[test]
fn test_pre_sql_no_preconditions_uses_hash() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

    let engine = MockEngine::new();
    let state = MockStateBackend::new();

    // First run.
    run(dir.path(), &engine, &state, false).unwrap();

    // Second run — hash unchanged, no preconditions → skip.
    let engine2 = MockEngine::new();
    run(dir.path(), &engine2, &state, false).unwrap();
    let calls = engine2.calls.borrow();
    let sql_calls: Vec<_> = calls
        .iter()
        .filter(|c| matches!(c, MockCall::Sql { .. }))
        .collect();
    assert_eq!(
        sql_calls.len(),
        0,
        "SQL step without preconditions should use hash staleness"
    );
}

// --force overrides preconditions — step runs regardless.
#[test]
fn test_pre_force_overrides_preconditions() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
steps:
  - name: fetch
    command: "echo fetching"
    preconditions:
      - command: "true"
"#;
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    let state = MockStateBackend::new();

    // With force=true, preconditions should be ignored.
    run(dir.path(), &engine, &state, true).unwrap();
    let calls = engine.calls.borrow();
    assert_eq!(
        calls.len(),
        1,
        "--force should override fresh precondition and run the step"
    );
    assert!(matches!(&calls[0], MockCall::Command { command, .. } if command == "echo fetching"));
}

// Manifest validation rejects invalid precondition duration.
#[test]
fn test_pre_manifest_rejects_invalid_precondition() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
steps:
  - name: fetch
    command: "echo fetching"
    preconditions:
      - modified_after:
          path: data/file.json
          period: "banana"
"#;
    setup_project(dir.path(), yaml, &[]);
    let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("banana"),
        "error should mention the bad duration: {msg}"
    );
}

// A tool that cannot be identified stops the run while it decides which steps to run,
// after the run has started: the stored run finishes as `error` with no step executed.
#[test]
fn a_missing_tool_finishes_the_stored_run_as_error() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
steps:
  - name: describe
    command: "echo describing"
    preconditions:
      - tool:
          path: bin/not_installed
          contents: true
"#;
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    let db = dir.path().join("state.duckdb");
    let state = crate::state::DuckDbStateBackend::new(&db);
    let err = run(dir.path(), &engine, &state, false).unwrap_err();
    assert!(err.to_string().contains("not_installed"), "{err}");

    let conn = crate::scratch_duckdb::open(&db).unwrap();
    let runs: Vec<(Option<String>, Option<i64>, bool)> = conn
        .prepare("SELECT outcome, steps_executed, finished_at IS NOT NULL FROM _arcform_runs")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<std::result::Result<_, _>>()
        .unwrap();
    assert_eq!(runs, [(Some("error".to_string()), Some(0), true)]);
}
