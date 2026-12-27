//! Running SQL and command steps in order, and halting when one fails.

use super::*;

// Empty steps list exits successfully.
#[test]
fn test_run_empty_steps() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(dir.path(), "name: test\nsteps: []\n", &[]);
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();
    // No preflight called for empty steps.
    assert!(engine.calls.borrow().is_empty());
}

// A step DuckDB answered for with an answer arc cannot read is refused before it runs:
// the run does not read it with arc's own parser in its place. It is refused before the
// state backend is set up, as every other refusal before the run is, so it leaves no run
// row and no state tables behind.
#[test]
fn a_step_duckdbs_answer_cannot_be_read_for_refuses_the_run() {
    use crate::duckdb_lineage::Refusal;
    use crate::introspect::test_reading;
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n",
        &[("models/s1.sql", "CREATE TABLE t AS SELECT 1;")],
    );
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err = test_reading::with(
        |_| Err(Refusal::Unreadable("binder: m".to_string())),
        || run(dir.path(), &engine, &state, false),
    )
    .expect_err("the run is refused");
    let message = err.to_string();
    assert!(
        matches!(err, Error::SqlReader(_))
            && message.contains("step 's1' (models/s1.sql)")
            && message.contains("binder: m"),
        "{message}"
    );
    assert!(
        !engine
            .calls
            .borrow()
            .iter()
            .any(|call| matches!(call, crate::engine::mock::MockCall::Sql { .. })),
        "no step ran: {:?}",
        engine.calls.borrow()
    );
    assert!(!*state.init_called.borrow(), "the state backend was set up");
    assert!(state.runs.borrow().is_empty(), "a run was started");
}

// A step on a connection whose SQL is not one query arc can send there is refused by
// name before any step runs, as an unreadable step is: the graph holds it as touching
// nothing, and running it would write to the remote database.
#[test]
fn a_passthrough_step_holding_a_write_refuses_the_run() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: test\nconnections:\n  app_db:\n    type: postgres\n\
             steps:\n  - name: wipe\n    sql: wipe.sql\n    connection: app_db\n",
        // Text whose DuckDB tokens are recorded, for the pre-run token check.
        &[("wipe.sql", "DELETE FROM t;")],
    );
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err = run(dir.path(), &engine, &state, false).expect_err("the run is refused");
    let message = err.to_string();
    assert!(
        matches!(err, Error::SqlReader(_)) && message.starts_with("step 'wipe':"),
        "{message}"
    );
    assert!(
        !engine
            .calls
            .borrow()
            .iter()
            .any(|call| matches!(call, crate::engine::mock::MockCall::Sql { .. })),
        "no step ran: {:?}",
        engine.calls.borrow()
    );
    assert!(!*state.init_called.borrow(), "the state backend was set up");
}

// Steps execute in declared order against shared database.
#[test]
fn test_run_sql_steps_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n  - name: s2\n    sql: models/s2.sql\n  - name: s3\n    sql: models/s3.sql\n";
    setup_project(
        dir.path(),
        yaml,
        &[
            ("models/s1.sql", "CREATE TABLE t(v TEXT);"),
            ("models/s2.sql", "INSERT INTO t VALUES ('b');"),
            ("models/s3.sql", "INSERT INTO t VALUES ('c');"),
        ],
    );

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    assert_eq!(calls.len(), 4); // 1 preflight + 3 sql
    assert!(matches!(calls[0], MockCall::Preflight));

    // Verify execution order.
    let sql_calls: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            MockCall::Sql { sql_content, .. } => Some(sql_content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        sql_calls,
        vec![
            "CREATE TABLE t(v TEXT);",
            "INSERT INTO t VALUES ('b');",
            "INSERT INTO t VALUES ('c');",
        ]
    );
}

// Command steps run on arc's shell, preflight skipped for command-only.
#[test]
fn test_run_command_step() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: greet\n    command: echo hello\n";
    setup_project(dir.path(), yaml, &[]);

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    // No preflight (no sql steps), 1 command.
    assert_eq!(calls.len(), 1);
    assert!(matches!(&calls[0], MockCall::Command { command, .. } if command == "echo hello"));
}

// Halt on failure — steps after a failed step do not execute.
#[test]
fn test_run_halts_on_step2_failure_step3_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n  - name: s2\n    sql: models/s2.sql\n  - name: s3\n    sql: models/s3.sql\n";
    setup_project(
        dir.path(),
        yaml,
        &[
            ("models/s1.sql", "SELECT 1;"),
            ("models/s2.sql", "INVALID SQL;"),
            ("models/s3.sql", "SELECT 3;"),
        ],
    );

    let engine = MockEngine::new();
    engine.set_fail_on_call(1, 1, "syntax error");
    let state = MockStateBackend::new();

    let result = run(dir.path(), &engine, &state, false);
    assert!(result.is_err());

    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("s2"),
        "error should name step 's2': {err_msg}"
    );
}

// Missing SQL file produces a specific error.
#[test]
fn test_run_missing_sql_file() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/missing.sql\n";
    setup_project(dir.path(), yaml, &[]);

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err = run(dir.path(), &engine, &state, false).unwrap_err();
    assert!(err.to_string().contains("sql file not found"));
}

// SQL files passed to engine byte-identical.
#[test]
fn test_sql_content_passed_unmodified() {
    let dir = tempfile::tempdir().unwrap();
    let original_sql = "SELECT 1;\n-- comment with special chars: émojis 🎉\n";
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", original_sql)]);

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    let sql_content = match &calls[1] {
        MockCall::Sql { sql_content, .. } => sql_content.as_str(),
        _ => panic!("expected Sql call"),
    };
    assert_eq!(sql_content, original_sql);
}

// Preflight failure blocks execution — no steps run.
#[test]
fn test_preflight_failure_blocks_execution() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

    let engine = MockEngine::new();
    engine.set_preflight_failure();
    let state = MockStateBackend::new();

    let err = run(dir.path(), &engine, &state, false).unwrap_err();
    assert!(
        err.to_string().contains("not found"),
        "should report engine not found: {err}"
    );
}

// Failing command step exits non-zero and halts pipeline.
#[test]
fn test_command_step_failure_halts_pipeline() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: fetch\n    command: echo fetch\n  - name: transform\n    command: echo done\n";
    setup_project(dir.path(), yaml, &[]);

    let engine = MockEngine::new();
    engine.set_fail_on_call(0, 1, "connection refused");
    let state = MockStateBackend::new();

    let err = run(dir.path(), &engine, &state, false).unwrap_err();
    assert!(
        matches!(err, Error::StepFailed { .. }),
        "expected StepFailed, got {err:?}"
    );
    let err_msg = err.to_string();
    assert!(
        err_msg.contains("fetch"),
        "error should name step 'fetch': {err_msg}"
    );
}

// `arc run` halts with dependency order violation before executing.
#[test]
fn test_v02_dependency_order_blocks_execution() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: summary\n    sql: models/summary.sql\n  - name: load\n    sql: models/load.sql\n";
    setup_project(
        dir.path(),
        yaml,
        &[
            (
                "models/summary.sql",
                "CREATE TABLE summary AS SELECT count(*) FROM customers;",
            ),
            ("models/load.sql", "CREATE TABLE customers (id INT);"),
        ],
    );

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let result = run(dir.path(), &engine, &state, false);
    assert!(result.is_err());

    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("summary"),
        "error should name reader 'summary': {err_msg}"
    );
    assert!(
        err_msg.contains("customers"),
        "error should name asset 'customers': {err_msg}"
    );
    assert!(
        state.runs.borrow().is_empty(),
        "a refused step order left a run: {:?}",
        state.runs.borrow()
    );
    assert!(
        !*state.init_called.borrow(),
        "the refused run set up its state"
    );
}

// v0.1-style manifest (no assets) runs identically.
#[test]
fn test_v02_v1_manifest_runs_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: greet\n    command: echo hello\n  - name: done\n    command: echo done\n";
    setup_project(dir.path(), yaml, &[]);

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    assert_eq!(calls.len(), 2);
}

// Unparseable SQL warns but still executes.
#[test]
fn test_v02_unparseable_sql_still_runs() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: weird\n    sql: models/weird.sql\n";
    setup_project(
        dir.path(),
        yaml,
        &[("models/weird.sql", "THIS IS NOT VALID SQL %%%")],
    );

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    assert_eq!(calls.len(), 2); // preflight + 1 SQL
}

// Multi-step chain with valid ordering succeeds.
#[test]
fn test_v02_valid_chain_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: step-a\n    sql: models/a.sql\n  - name: step-b\n    sql: models/b.sql\n  - name: step-c\n    sql: models/c.sql\n";
    setup_project(
        dir.path(),
        yaml,
        &[
            ("models/a.sql", "CREATE TABLE x (id INT);"),
            ("models/b.sql", "CREATE TABLE y AS SELECT * FROM x;"),
            ("models/c.sql", "CREATE TABLE z AS SELECT * FROM y;"),
        ],
    );

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    assert_eq!(calls.len(), 4); // preflight + 3 SQL
}
