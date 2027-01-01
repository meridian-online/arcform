//! What a run refuses or reports before its first step.

use super::*;

fn write_record(runs: &Path, name: &str, duckdb_cli: Option<&str>) {
    let record = serde_json::json!({
        "contract_version": "b4/1",
        "run": {
            "run_id": name, "attempt_id": name,
            "protocol": {"name": "t", "manifest_sha256": null, "dir": "."},
            "engine": {"arc": "0", "duckdb": null, "duckdb_cli": duckdb_cli,
                       "platform": null, "extensions": null},
            "params": [], "started_at": null, "finished_at": null, "outcome": "success"
        },
        "assets": [], "steps": []
    });
    fs::create_dir_all(runs).unwrap();
    fs::write(runs.join(format!("{name}.json")), record.to_string()).unwrap();
}

fn set_mtime(path: &Path, secs: u64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

fn ver(s: &str) -> semver::Version {
    semver::Version::parse(s).unwrap()
}

// A command line arc's shell cannot parse is refused before the first step, wherever
// it sits: a step, a hook or a precondition. Each is named with the parser's reason.
#[test]
fn a_command_line_the_shell_cannot_parse_is_refused_before_anything_runs() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\n\
             hooks:\n  on_exit:\n    name: bye\n    command: echo done\n\
             \x20 on_failure:\n    name: alert\n    command: \"if true; then echo x\"\n\
             steps:\n\
             \x20 - name: first\n    command: echo fine\n\
             \x20 - name: second\n    command: \"echo 'unterminated\"\n\
             \x20   preconditions:\n      - command: \"test -f x &&\"\n",
        &[],
    );
    let engine = MockEngine::new();
    let refused = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
    let message = refused.to_string();
    assert_eq!(refused.exit_code(), 2, "{message}");
    assert!(
        message.starts_with("arc's shell cannot parse these command lines"),
        "{message}"
    );
    for place in [
        "step 'second', command: ",
        "step 'second', precondition command: ",
        "hook on_failure, command: ",
    ] {
        assert!(message.contains(place), "{place} not in {message}");
    }
    assert!(
        !message.contains("'first'") && !message.contains("on_exit"),
        "{message}"
    );
    assert!(engine.calls.borrow().is_empty(), "a step ran: {message}");
}

#[test]
fn refuses_disallowed_commands_across_steps_hooks_and_preconditions_before_anything_runs() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\n\
             hooks:\n\
             \x20 on_exit:\n    name: bye\n    command: echo done\n\
             \x20 on_failure:\n    name: alert\n    command: \"curl https://hooks.example.com\"\n\
             steps:\n\
             \x20 - name: first\n    command: echo fine\n\
             \x20 - name: second\n    command: \"curl https://example.com\"\n\
             \x20   preconditions:\n\
             \x20     - command: \"python3 -c 1\"\n\
             \x20     - tool:\n\
             \x20         name: faketool\n\
             \x20         version: \"jq --version\"\n",
        &[],
    );
    let engine = MockEngine::new();
    let refused = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
    let message = refused.to_string();
    assert_eq!(refused.exit_code(), 2, "{message}");
    assert!(
        matches!(refused, Error::CommandNotAllowed { .. }),
        "expected CommandNotAllowed, got {refused:?}"
    );
    for place in [
        "step 'second', command: ",
        "step 'second', precondition command: ",
        "step 'second', tool version: ",
        "hook on_failure, command: ",
    ] {
        assert!(message.contains(place), "{place} not in {message}");
    }
    assert!(
        !message.contains("'first'") && !message.contains("on_exit"),
        "{message}"
    );
    assert!(engine.calls.borrow().is_empty(), "a step ran: {message}");
}

#[test]
fn allows_declared_tool_in_step_command_precondition_and_arc_tool_in_version() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\n\
             steps:\n\
             \x20 - name: run_tools\n\
             \x20   command: \"faketool --go && bin/localtool && \\\"$CUSTOM_BIN\\\" --ok\"\n\
             \x20   preconditions:\n\
             \x20     - command: \"faketool --check\"\n\
             \x20     - tool:\n\
             \x20         name: faketool\n\
             \x20         version: \"\\\"$ARC_TOOL\\\" --version\"\n\
             \x20     - tool:\n\
             \x20         path: ./bin/localtool\n\
             \x20         contents: true\n\
             \x20     - tool:\n\
             \x20         env: CUSTOM_BIN\n\
             \x20         contents: true\n",
        &[],
    );
    let manifest = Manifest::load(dir.path()).unwrap();
    assert!(refuse_disallowed_commands(&manifest).is_ok());
}

#[test]
fn tool_version_does_not_inherit_other_tools_on_the_step() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\n\
             steps:\n\
             \x20 - name: s\n\
             \x20   command: \"alpha && beta\"\n\
             \x20   preconditions:\n\
             \x20     - tool:\n\
             \x20         name: alpha\n\
             \x20         version: \"\\\"$ARC_TOOL\\\" --version\"\n\
             \x20     - tool:\n\
             \x20         name: beta\n\
             \x20         version: \"alpha --version\"\n",
        &[],
    );
    let manifest = Manifest::load(dir.path()).unwrap();
    let err = refuse_disallowed_commands(&manifest).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("step 's', tool version: "), "{msg}");
    assert!(msg.contains("alpha"), "{msg}");
}

// arc reads the SQL of an engine it cannot run in that engine's dialect and does not run
// it: DuckDB is not asked, and the refusal names the engines arc runs. An engine a
// connection type stands for, in any case, is not refused.
#[test]
fn unsupported_engine_with_sql_is_refused_before_step_one() {
    for (engine_line, named) in [
        ("engine: custom\n", "custom"),
        ("engine: ' Oracle '\n", "Oracle"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            &ONE_SQL_STEP.replacen("steps:", &format!("{engine_line}steps:"), 1),
            &[("s.sql", "SELECT 1;")],
        );
        let engine = MockEngine::new();
        let refused = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
        assert_eq!(refused.exit_code(), 1);
        assert_eq!(
            refused.to_string(),
            format!(
                "invalid manifest: engine '{named}': arc cannot run SQL on this engine, only \
                     read it. Set engine: to one arc runs (duckdb, postgres, mysql, mssql, sqlite, \
                     ducklake, motherduck, bigquery, databricks, snowflake, athena, redshift), or reach the \
                     database through connections:"
            )
        );
        assert!(engine.calls.borrow().is_empty(), "DuckDB was asked");
    }
    for engine_line in ["engine: postgres\n", "engine: ' PostgreSQL '\n"] {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            &ONE_SQL_STEP.replacen("steps:", &format!("{engine_line}steps:"), 1),
            &[("s.sql", "SELECT 1;")],
        );
        let engine = MockEngine::new();
        run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap();
        assert!(
            engine.calls.borrow().iter().any(|c| matches!(
                c,
                MockCall::Sql { prelude: Some(p), .. } if p.contains("AS \"_engine\"")
            )),
            "{:?}",
            engine.calls.borrow()
        );
    }
}

// A Protocol with no SQL runs whatever its engine line says, and DuckDB named in another
// case is DuckDB.
#[test]
fn a_protocol_with_no_sql_or_naming_duckdb_in_another_case_still_runs() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: postgres\nsteps:\n  - name: s\n    command: \"true\"\n",
        &[],
    );
    run(
        dir.path(),
        &MockEngine::new(),
        &MockStateBackend::new(),
        false,
    )
    .unwrap();

    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        &ONE_SQL_STEP.replacen("steps:", "engine: DuckDB\nsteps:", 1),
        &[("s.sql", "SELECT 1;")],
    );
    run(
        dir.path(),
        &MockEngine::new(),
        &MockStateBackend::new(),
        false,
    )
    .unwrap();
}

#[test]
fn a_duckdb_whose_tokenizer_does_not_answer_is_refused_before_a_step_runs() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(dir.path(), ONE_SQL_STEP, &[("s.sql", "SELECT 1;")]);
    let engine = MockEngine::new();
    *engine.tokens_failure.borrow_mut() = Some("it exited with 1".into());
    *engine.tokenizer_failure.borrow_mut() =
        Some("Extension Autoloading Error: the extension 'autocomplete'".into());
    let refused = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
    assert!(matches!(refused, Error::NoTokenizer { .. }), "{refused:?}");
    assert_eq!(refused.exit_code(), 2);
    assert!(
        !engine
            .calls
            .borrow()
            .iter()
            .any(|c| matches!(c, MockCall::Sql { .. })),
        "a step ran"
    );
    let message = refused.to_string();
    assert!(
        message.starts_with("the mock DuckDB cannot read SQL into tokens"),
        "{message}"
    );
    assert!(!message.contains("could not read the tokens"), "{message}");
}

#[test]
fn a_tokenizer_failing_for_another_reason_is_refused_quoting_duckdb() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(dir.path(), ONE_SQL_STEP, &[("s.sql", "SELECT 1;")]);
    let engine = MockEngine::new();
    *engine.tokens_failure.borrow_mut() = Some("it exited with 1".into());
    *engine.tokenizer_failure.borrow_mut() = Some("Out of Memory Error: no room".into());
    let refused = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
    assert!(matches!(refused, Error::NoTokenizer { .. }), "{refused:?}");
    let message = refused.to_string();
    assert!(
        message.contains("said \"Out of Memory Error: no room\""),
        "{message}"
    );
    assert!(!message.contains("built without"), "{message}");
    assert!(message.contains("DUCKDB_VERSION=2.0.1"), "{message}");
}

#[test]
fn a_duckdb_whose_tokenizer_answers_keeps_the_refusal_of_the_file() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(dir.path(), ONE_SQL_STEP, &[("s.sql", "SELECT 1;")]);
    let engine = MockEngine::new();
    *engine.tokens_failure.borrow_mut() = Some("it printed nothing".into());
    let refused = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
    assert!(matches!(refused, Error::SqlNotRead { .. }), "{refused:?}");
    assert_eq!(*engine.probed.borrow(), 1);
}

#[test]
fn a_run_with_no_sql_to_ask_about_probes_the_tokenizer_once() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(dir.path(), ONE_SQL_STEP, &[("s.sql", "")]);
    let engine = MockEngine::new();
    *engine.tokenizer_failure.borrow_mut() =
        Some("Extension Autoloading Error: the extension 'autocomplete'".into());
    let refused = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
    assert!(matches!(refused, Error::NoTokenizer { .. }), "{refused:?}");
    assert_eq!(*engine.probed.borrow(), 1);
}

#[test]
fn no_record_no_notice() {
    assert_eq!(engine_change_notice(None, &ver("2.0.0")), None);
}

#[test]
fn same_minor_no_notice() {
    assert_eq!(engine_change_notice(Some("v2.0.1"), &ver("2.0.3")), None);
}

#[test]
fn one_five_to_two_names_the_four_changes() {
    let n = engine_change_notice(Some("v1.5.6"), &ver("2.0.0")).unwrap();
    assert!(
        n.contains("1.5.6") && n.contains("2.0.0") && n.contains("ORDER BY"),
        "{n}"
    );
    assert!(n.starts_with(
        "this Protocol last ran on DuckDB 1.5.6, and this run uses DuckDB 2.0.0; results can differ between them\n"
    ));
}

#[test]
fn two_zero_to_two_one_has_no_four_changes_line() {
    let n = engine_change_notice(Some("v2.0.0"), &ver("2.1.0")).unwrap();
    assert!(!n.contains("four results") && !n.contains('\n'), "{n}");
}

#[test]
fn an_unparseable_previous_version_draws_no_notice() {
    assert_eq!(
        engine_change_notice(Some("not a version"), &ver("2.0.0")),
        None
    );
}

#[test]
fn a_dev_build_of_a_release_compares_as_that_release() {
    let dev = "v2.0.0-dev88614 (Development Version) d54cbbe3df";
    let parsed = crate::engine::parse_engine_version(dev).unwrap().version;
    assert_eq!(engine_change_notice(Some("v2.0.0"), &parsed), None);
    assert_eq!(engine_change_notice(Some(dev), &ver("2.0.0")), None);
}

#[test]
fn a_truncated_newest_record_falls_back_to_an_older_1_x_record_and_notices() {
    let dir = tempfile::tempdir().unwrap();
    let runs = contract::runs_dir(dir.path());
    write_record(&runs, "old", Some("v1.5.6"));
    fs::write(
        runs.join("new.json"),
        "{\"contract_version\": \"b4/1\", \"run\": {",
    )
    .unwrap();
    set_mtime(&runs.join("old.json"), 1_000);
    set_mtime(&runs.join("new.json"), 2_000);
    let previous = contract::newest_contract_with_engine(&runs).unwrap();
    let n = engine_change_notice(previous.run.engine.duckdb_cli.as_deref(), &ver("2.0.0"));
    assert!(n.unwrap().contains("1.5.6"));
}
