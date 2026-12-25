//! Protocol parameters: where values come from and which steps a change makes stale.

use super::*;

// ---- Pipeline Parameterisation Tests ----

// Manifest with params and dotenv fields deserialises correctly.
#[test]
fn test_param_manifest_with_params_deserialises() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
params:
  start_date:
    default: "2026-01-01"
  end_date: {}
dotenv:
  - .env
  - .env.local
steps:
  - name: greet
    command: echo hello
"#;
    setup_project(dir.path(), yaml, &[]);
    let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
    assert_eq!(manifest.params.len(), 2);
    assert_eq!(
        manifest.params["start_date"].default,
        Some("2026-01-01".to_string())
    );
    assert!(manifest.params["end_date"].default.is_none());
    assert_eq!(manifest.dotenv, vec![".env", ".env.local"]);
}

// Manifest without params/dotenv deserialises to empty defaults.
#[test]
fn test_param_manifest_without_params_empty_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: greet\n    command: echo hello\n";
    setup_project(dir.path(), yaml, &[]);
    let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
    assert!(manifest.params.is_empty());
    assert!(manifest.dotenv.is_empty());
}

// parse_params with valid KEY=VALUE pairs.
#[test]
fn test_param_parse_valid_params() {
    let raw = vec![
        "start_date=2026-01-01".to_string(),
        "region=us-east-1".to_string(),
    ];
    let parsed = parse_params(&raw).unwrap();
    assert_eq!(parsed.len(), 2);
    assert_eq!(
        parsed[0],
        ("start_date".to_string(), "2026-01-01".to_string())
    );
    assert_eq!(parsed[1], ("region".to_string(), "us-east-1".to_string()));
}

// parse_params splits on first '=' only.
#[test]
fn test_param_parse_value_with_equals() {
    let raw = vec!["query=SELECT * FROM t WHERE x=1".to_string()];
    let parsed = parse_params(&raw).unwrap();
    assert_eq!(parsed[0].0, "query");
    assert_eq!(parsed[0].1, "SELECT * FROM t WHERE x=1");
}

// parse_params rejects missing '='.
#[test]
fn test_param_parse_invalid_no_equals() {
    let raw = vec!["no_equals_here".to_string()];
    let err = parse_params(&raw).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("KEY=VALUE"),
        "error should mention format: {msg}"
    );
}

// resolve_params merges sources with correct precedence.
#[test]
fn test_param_resolve_params_precedence() {
    use crate::manifest::Param;
    use indexmap::IndexMap;

    let mut params = IndexMap::new();
    params.insert(
        "a".to_string(),
        Param {
            default: Some("default_a".to_string()),
            target_value: None,
        },
    );
    params.insert(
        "b".to_string(),
        Param {
            default: Some("default_b".to_string()),
            target_value: None,
        },
    );
    params.insert(
        "c".to_string(),
        Param {
            default: Some("default_c".to_string()),
            target_value: None,
        },
    );

    let mut dotenv_vars = std::collections::HashMap::new();
    dotenv_vars.insert("a".to_string(), "dotenv_a".to_string());
    dotenv_vars.insert("b".to_string(), "dotenv_b".to_string());

    let cli_params = vec![("a".to_string(), "cli_a".to_string())];

    let resolved = resolve_params(&params, &dotenv_vars, &cli_params).unwrap();

    // CLI wins over dotenv and default.
    assert_eq!(resolved["ARC_PARAM_A"], "cli_a");
    // Dotenv wins over default.
    assert_eq!(resolved["ARC_PARAM_B"], "dotenv_b");
    // Default fills gap.
    assert_eq!(resolved["ARC_PARAM_C"], "default_c");
}

// resolve_params errors on missing required param.
#[test]
fn test_param_missing_required_param() {
    use crate::manifest::Param;
    use indexmap::IndexMap;

    let mut params = IndexMap::new();
    params.insert(
        "required_param".to_string(),
        Param {
            default: None,
            target_value: None,
        },
    );

    let dotenv_vars = std::collections::HashMap::new();
    let cli_params: Vec<(String, String)> = vec![];

    let err = resolve_params(&params, &dotenv_vars, &cli_params).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("required_param"),
        "error should name the param: {msg}"
    );
    assert!(msg.contains("missing"), "error should say missing: {msg}");
}

// ARC_PARAM_ prefix and uppercasing.
#[test]
fn test_param_arc_param_prefix_uppercasing() {
    use crate::manifest::Param;
    use indexmap::IndexMap;

    let mut params = IndexMap::new();
    params.insert(
        "start_date".to_string(),
        Param {
            default: None,
            target_value: None,
        },
    );

    let dotenv_vars = std::collections::HashMap::new();
    let cli_params = vec![("start_date".to_string(), "2026-01-01".to_string())];

    let resolved = resolve_params(&params, &dotenv_vars, &cli_params).unwrap();
    assert_eq!(resolved.get("ARC_PARAM_START_DATE").unwrap(), "2026-01-01");
}

// MockEngine records env map passed to it.
#[test]
fn test_param_mock_engine_records_env() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
params:
  region:
    default: "us-west-2"
steps:
  - name: s1
    sql: models/s1.sql
"#;
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    // Find the SQL call and check env.
    let sql_call = calls.iter().find(|c| matches!(c, MockCall::Sql { .. }));
    match sql_call {
        Some(MockCall::Sql { env, .. }) => {
            assert_eq!(env.get("ARC_PARAM_REGION").unwrap(), "us-west-2");
        }
        _ => panic!("expected SQL call with env"),
    }
}

// Dotenv file loading.
#[test]
fn test_param_dotenv_file_loading() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
params:
  db_host: {}
dotenv:
  - .env
steps:
  - name: greet
    command: echo hello
"#;
    setup_project(dir.path(), yaml, &[]);
    // Create the .env file.
    fs::write(dir.path().join(".env"), "db_host=localhost\n").unwrap();

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    let cmd_call = calls.iter().find(|c| matches!(c, MockCall::Command { .. }));
    match cmd_call {
        Some(MockCall::Command { env, .. }) => {
            assert_eq!(env.get("ARC_PARAM_DB_HOST").unwrap(), "localhost");
        }
        _ => panic!("expected Command call with env"),
    }
}

// Missing dotenv file is silently skipped.
#[test]
fn test_param_missing_dotenv_silently_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
params:
  x:
    default: "fallback"
dotenv:
  - .env.local
steps:
  - name: greet
    command: echo hello
"#;
    setup_project(dir.path(), yaml, &[]);
    // Do NOT create .env.local — should be silently skipped.

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    let cmd_call = calls.iter().find(|c| matches!(c, MockCall::Command { .. }));
    match cmd_call {
        Some(MockCall::Command { env, .. }) => {
            // Should use default since dotenv was missing.
            assert_eq!(env.get("ARC_PARAM_X").unwrap(), "fallback");
        }
        _ => panic!("expected Command call"),
    }
}

// Step output capture — captured value available downstream.
#[test]
fn test_param_output_capture_available_downstream() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
steps:
  - name: get_date
    command: "echo 2026-04-20"
    output: current_date
  - name: use_date
    command: "echo using date"
"#;
    setup_project(dir.path(), yaml, &[]);

    let engine = MockEngine::new();
    engine.set_simulated_stdout("2026-04-20");
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    // Second call should have ARC_PARAM_CURRENT_DATE in its env.
    let cmd_calls: Vec<_> = calls
        .iter()
        .filter(|c| matches!(c, MockCall::Command { .. }))
        .collect();
    assert_eq!(cmd_calls.len(), 2, "should have 2 command calls");

    match &cmd_calls[1] {
        MockCall::Command { env, .. } => {
            assert_eq!(
                env.get("ARC_PARAM_CURRENT_DATE").unwrap(),
                "2026-04-20",
                "downstream step should see captured output"
            );
        }
        _ => unreachable!(),
    }
}

// Empty captured stdout sets env var to empty string.
#[test]
fn test_param_empty_stdout_sets_empty_string() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
steps:
  - name: get_empty
    command: "true"
    output: result
  - name: use_result
    command: "echo done"
"#;
    setup_project(dir.path(), yaml, &[]);

    let engine = MockEngine::new();
    engine.set_simulated_stdout(""); // Empty stdout.
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    let cmd_calls: Vec<_> = calls
        .iter()
        .filter(|c| matches!(c, MockCall::Command { .. }))
        .collect();
    assert_eq!(cmd_calls.len(), 2);

    match &cmd_calls[1] {
        MockCall::Command { env, .. } => {
            // Empty stdout → env var set to empty string (not omitted).
            assert!(
                env.contains_key("ARC_PARAM_RESULT"),
                "env var should exist even for empty stdout"
            );
            assert_eq!(env["ARC_PARAM_RESULT"], "", "empty stdout → empty string");
        }
        _ => unreachable!(),
    }
}

// SQL step with output field is rejected.
#[test]
fn test_param_sql_step_output_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
steps:
  - name: bad
    sql: models/bad.sql
    output: result
"#;
    setup_project(dir.path(), yaml, &[("models/bad.sql", "SELECT 1;")]);
    let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("SQL steps cannot declare an output"),
        "should reject SQL + output: {msg}"
    );
}

// A `name:` that would leave its keyed directory in arc's data folder is refused by
// the Protocol name rule before the run resolves a database: it reaches no engine and
// records no run.
#[test]
fn a_name_that_would_leave_the_data_folder_refuses_the_run_before_any_step() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: a/b\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err = run(dir.path(), &engine, &state, false).unwrap_err();
    assert!(
        matches!(&err, Error::ManifestValidation(msg) if msg.contains("[a-z][a-z0-9_]*")),
        "{err:?}"
    );
    assert!(
        !engine
            .calls
            .borrow()
            .iter()
            .any(|c| matches!(c, MockCall::Sql { .. })),
        "no step reached the engine"
    );
    assert!(state.runs.borrow().is_empty(), "no run was recorded");
}

#[test]
fn publish_requires_the_live_publish_in_every_steps_environment() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
    let env_of = |publish: bool| {
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run_with_publish(dir.path(), &engine, &state, true, &[], publish).unwrap();
        let calls = engine.calls.borrow();
        match calls.iter().find(|c| matches!(c, MockCall::Sql { .. })) {
            Some(MockCall::Sql { env, .. }) => env.clone(),
            _ => panic!("expected SQL call"),
        }
    };
    let published = env_of(true);
    assert_eq!(published[PUBLISH_ENV], "required");
    // The id the state backend gave the run, which names its record.
    assert_eq!(published[RUN_ID_ENV], "run-1");
    let plain = env_of(false);
    assert!(!plain.contains_key(PUBLISH_ENV));
    assert_eq!(plain[RUN_ID_ENV], "run-1");
}

// Backwards compatibility — existing manifests work identically.
#[test]
fn test_param_backwards_compat_no_params() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    // Verify engine received empty env map.
    let sql_call = calls.iter().find(|c| matches!(c, MockCall::Sql { .. }));
    match sql_call {
        Some(MockCall::Sql { env, .. }) => {
            // No parameter reaches the step; the variables arc sets on every
            // run are where the database is and the run's id.
            let mut keys: Vec<&String> = env.keys().collect();
            keys.sort();
            assert_eq!(
                keys,
                vec!["ARC_DB_PATH", "ARC_RUN_ID"],
                "backwards-compat: no ARC_PARAM_ variable without params"
            );
        }
        _ => panic!("expected SQL call"),
    }
}

// Changing a param value that a SQL step does not read does not make that step stale.
#[test]
fn test_param_param_staleness_independence() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
params:
  region:
    default: "us-west-2"
steps:
  - name: transform
    sql: models/transform.sql
"#;
    setup_project(dir.path(), yaml, &[("models/transform.sql", "SELECT 1;")]);

    let engine = MockEngine::new();
    let state = MockStateBackend::new();

    // First run with default param.
    run(dir.path(), &engine, &state, false).unwrap();
    let first_calls = engine.calls.borrow().len();
    assert_eq!(first_calls, 2, "first run: preflight + 1 SQL");

    // Second run with different param value (via run_with_params).
    // SQL file does not reference ARC_PARAM_REGION → step should be skipped.
    let engine2 = MockEngine::new();
    let cli_params = vec![("region".to_string(), "eu-west-1".to_string())];
    run_with_params(dir.path(), &engine2, &state, false, &cli_params).unwrap();

    let calls = engine2.calls.borrow();
    let sql_calls: Vec<_> = calls
        .iter()
        .filter(|c| matches!(c, MockCall::Sql { .. }))
        .collect();
    assert_eq!(
        sql_calls.len(),
        0,
        "changing an unreferenced param value should not make SQL step stale"
    );
}

/// [`strip_sql_comments`] on text.
fn strip(sql: &str) -> String {
    String::from_utf8(strip_sql_comments(sql.as_bytes())).unwrap()
}

#[test]
fn test_param_strip_sql_comments_keeps_literals_and_removes_comments() {
    let sql = "\
-- ARC_PARAM_LINE_COMMENT
SELECT 'a''--ARC_PARAM_IN_SINGLE/*still*/',
       \"col\"\"--ARC_PARAM_IN_DOUBLE\",
       getenv('ARC_PARAM_REAL') /* ARC_PARAM_BLOCK /* nested */ ARC_PARAM_AFTER_NEST */
FROM t -- trailing comment without newline";
    let stripped = strip(sql);
    assert!(stripped.contains("ARC_PARAM_IN_SINGLE"));
    assert!(stripped.contains("ARC_PARAM_IN_DOUBLE"));
    assert!(stripped.contains("ARC_PARAM_REAL"));
    assert!(!stripped.contains("ARC_PARAM_LINE_COMMENT"));
    assert!(!stripped.contains("ARC_PARAM_BLOCK"));
    assert!(!stripped.contains("ARC_PARAM_AFTER_NEST"));
    assert!(!stripped.contains("trailing comment"));

    // Unclosed block comment and quote at EOF do not panic.
    let unclosed = strip("SELECT 1 /* ARC_PARAM_UNCLOSED");
    assert!(!unclosed.contains("ARC_PARAM_UNCLOSED"));
    let unclosed_str = strip("SELECT 'ARC_PARAM_UNCLOSED_STR");
    assert!(unclosed_str.contains("ARC_PARAM_UNCLOSED_STR"));
}

#[test]
fn test_param_strip_sql_comments_reads_strings_as_duckdb_does() {
    // Each comment marker is inside a string, so the parameter after it is read.
    for sql in [
        "SELECT $$--$$ AS l, getenv('ARC_PARAM_YEAR')",
        "SELECT $$/*$$ AS l, getenv('ARC_PARAM_YEAR')",
        "SELECT $$it's -- $$ AS l, getenv('ARC_PARAM_YEAR')",
        "SELECT $t1$ $$ /* $t1$ AS l, getenv('ARC_PARAM_YEAR')",
        "SELECT $t1$ -- $t1$ AS l, getenv('ARC_PARAM_YEAR')",
        "SELECT $_t$--$_t$ AS l, getenv('ARC_PARAM_YEAR')",
        "SELECT $é$--$é$ AS l, getenv('ARC_PARAM_YEAR')",
        "SELECT 1$$--$$, getenv('ARC_PARAM_YEAR')",
        "SELECT 1 AS `--`, getenv('ARC_PARAM_YEAR')",
        "SELECT 1 AS `a``--`, getenv('ARC_PARAM_YEAR')",
        "SELECT E'\\' --' AS l, getenv('ARC_PARAM_YEAR')",
        "SELECT e'\\' /*' AS l, getenv('ARC_PARAM_YEAR')",
        "SELECT E'it''s \\' --' AS l, getenv('ARC_PARAM_YEAR')",
        "SELECT E'a'' --' AS l, getenv('ARC_PARAM_YEAR')",
        "SELECT 2 - 1, 4 / 2, getenv('ARC_PARAM_YEAR')",
        "SELECT t.*, getenv('ARC_PARAM_YEAR') FROM t",
    ] {
        assert_eq!(strip(sql), sql);
    }

    // DuckDB reads a no-break space as a space, so the string after it is still a string.
    for sql in [
        "SELECT 1 AS a,\u{a0}$$--$$ AS l, getenv('ARC_PARAM_YEAR')",
        "SELECT 1 AS a,\u{a0}E'\\' --' AS l, getenv('ARC_PARAM_YEAR')",
        "SELECT 1 AS a\u{a0}, b\u{a0}$$--$$ AS l, getenv('ARC_PARAM_YEAR')",
    ] {
        assert_eq!(strip(sql), sql.replace('\u{a0}', " "));
    }
    // A `$` inside a name or a numbered parameter opens no string, and a backslash
    // escapes nothing in a plain string, so each of these comments is a comment.
    for sql in [
        "SELECT 1 AS a$$ -- $$ ARC_PARAM_YEAR",
        "SELECT 1 AS a1$b$ /* $b$ ARC_PARAM_YEAR */",
        "SELECT 1 AS aÀ$$ -- $$ ARC_PARAM_YEAR",
        "SELECT $1 -- $1 ARC_PARAM_YEAR",
        "SELECT $1$ -- ARC_PARAM_YEAR",
        "SELECT E'\\'' -- ARC_PARAM_YEAR",
        "SELECT 1 AS e\"\\\" -- \" ARC_PARAM_YEAR",
        "SELECT '\\' -- ' ARC_PARAM_YEAR",
        "'\\' -- ' ARC_PARAM_YEAR",
        "SELECT e, '\\' -- ' ARC_PARAM_YEAR",
        "SELECT 1 AS type'\\' -- ' ARC_PARAM_YEAR",
        "SELECT $$a$$ -- ARC_PARAM_YEAR",
        "SELECT 1 AS `a` -- ARC_PARAM_YEAR",
        "SELECT 1 -- ARC_PARAM_YEAR\r",
    ] {
        let stripped = strip(sql);
        assert!(!stripped.contains("ARC_PARAM_YEAR"), "{sql}: {stripped}");
    }

    // A string left open runs to the end, and a file may end in a name.
    for sql in [
        "SELECT $$ -- ARC_PARAM_YEAR",
        "SELECT E'\\",
        "SELECT 1 AS a",
        "SELECT 1 AS e",
        "SELECT $a",
    ] {
        assert_eq!(strip(sql), sql);
    }
}

#[test]
fn test_param_sql_file_is_read_as_the_command_line_cuts_it() {
    let reads = |file: &str| {
        contains_ident(
            &sql_file_outside_comments(file.as_bytes()),
            "ARC_PARAM_YEAR",
        )
    };
    // A quote on a line DuckDB does not read as SQL is closed by nothing after it.
    assert!(reads(
        ".print $$\nSELECT '$$--' AS l, getenv('ARC_PARAM_YEAR');\n"
    ));
    assert!(reads(
        "# don't\nSELECT '--' AS l, getenv('ARC_PARAM_YEAR');\n"
    ));
    // Nor is one in a comment before it, whether alone or after an earlier statement.
    for file in [
        "/* Don't edit */\nSELECT\u{a0}$$--$$ AS l, getenv('ARC_PARAM_YEAR');",
        "SELECT 1 /* don't */;\nSELECT\u{a0}$$--$$ AS l, getenv('ARC_PARAM_YEAR');",
        // In the same batch, DuckDB takes it for a quote and leaves the U+200B in the name.
        "SELECT /* don't */ 1 AS a\u{200b}$$, $$--$$ AS l, getenv('ARC_PARAM_YEAR');",
    ] {
        assert!(reads(file), "{file}");
    }
    // DuckDB ends a line comment at a carriage return.
    assert!(reads("SELECT 1, -- note\rgetenv('ARC_PARAM_YEAR');\n"));
    // A dot command reads the parameter it names, before the SQL and after it.
    assert!(reads(".shell echo $ARC_PARAM_YEAR\nSELECT 1;\n"));
    assert!(reads("SELECT 1;\n.shell echo $ARC_PARAM_YEAR"));
    // The same line inside a comment is no command, nor is a comment on its own.
    assert!(!reads(
        "SELECT 1 /*\n.shell echo $ARC_PARAM_YEAR\n*/ AS a;\n"
    ));
    assert!(!reads("-- ARC_PARAM_YEAR\nSELECT 1;\n"));
    assert!(!reads("# ARC_PARAM_YEAR\nSELECT 1;\n"));
    assert!(!reads("/*\n.shell echo $ARC_PARAM_YEAR\n*/\nSELECT 1;\n"));
    assert!(!reads("/*\n# ARC_PARAM_YEAR\n*/\nSELECT 1;\n"));
    assert!(!reads("SELECT 1;\n-- ARC_PARAM_YEAR\n"));
}

#[test]
fn test_param_after_a_dollar_quoted_comment_marker_makes_its_step_stale() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
params:
  year:
    default: "2026"
steps:
  - name: label
    sql: models/label.sql
"#;
    setup_project(
        dir.path(),
        yaml,
        &[(
            "models/label.sql",
            "CREATE TABLE labelled AS SELECT $$--$$ AS label, getenv('ARC_PARAM_YEAR') AS yr;\n",
        )],
    );
    let state = MockStateBackend::new();
    let sql_calls = |params: &[(String, String)]| {
        let engine = MockEngine::new();
        run_with_params(dir.path(), &engine, &state, false, params).unwrap();
        let calls = engine.calls.borrow();
        calls
            .iter()
            .filter(|c| matches!(c, MockCall::Sql { .. }))
            .count()
    };
    let cli_2028 = [("year".to_string(), "2028".to_string())];

    assert_eq!(sql_calls(&[]), 1);
    assert_eq!(sql_calls(&[]), 0);
    assert_eq!(
        sql_calls(&cli_2028),
        1,
        "a changed parameter reruns its step"
    );
    assert_eq!(sql_calls(&cli_2028), 0);
}

#[test]
fn test_param_contains_ident_respects_identifier_boundaries() {
    assert!(contains_ident("ARC_PARAM_YEAR", "ARC_PARAM_YEAR"));
    assert!(contains_ident("getenv('ARC_PARAM_YEAR')", "ARC_PARAM_YEAR"));
    assert!(contains_ident("echo $ARC_PARAM_YEAR", "ARC_PARAM_YEAR"));
    assert!(contains_ident("echo ${ARC_PARAM_YEAR}", "ARC_PARAM_YEAR"));
    assert!(!contains_ident(
        "getenv('ARC_PARAM_YEAR_END')",
        "ARC_PARAM_YEAR"
    ));
    assert!(!contains_ident(
        "getenv('MY_ARC_PARAM_YEAR')",
        "ARC_PARAM_YEAR"
    ));
    assert!(!contains_ident(
        "getenv('ARC_PARAM_YEAR2')",
        "ARC_PARAM_YEAR"
    ));
    assert!(!contains_ident("1ARC_PARAM_YEAR", "ARC_PARAM_YEAR"));
    // Earlier non-boundary match must not hide a later valid boundary match.
    assert!(contains_ident(
        "ARC_PARAM_YEAR_END, getenv('ARC_PARAM_YEAR')",
        "ARC_PARAM_YEAR"
    ));
    assert!(contains_ident(
        "ARC_PARAM_A_EXTRA 'ARC_PARAM_A'",
        "ARC_PARAM_A"
    ));
}

#[test]
fn test_param_sql_step_goes_stale_and_propagates_when_referenced_param_changes() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
params:
  year:
    default: "2026"
steps:
  - name: load
    sql: models/load.sql
  - name: filter
    sql: models/filter.sql
  - name: rank
    sql: models/rank.sql
"#;
    setup_project(
        dir.path(),
        yaml,
        &[
            (
                "models/load.sql",
                "-- ARC_PARAM_YEAR is applied in filter.sql, not here\n\
                     CREATE TABLE raw AS SELECT 1 AS id;\n",
            ),
            (
                "models/filter.sql",
                "CREATE TABLE filtered AS SELECT id, getenv('ARC_PARAM_YEAR') AS yr FROM raw;\n",
            ),
            (
                "models/rank.sql",
                "CREATE TABLE ranked AS SELECT * FROM filtered;\n",
            ),
        ],
    );

    let state = MockStateBackend::new();
    let sql_step_contents = |engine: &MockEngine| -> Vec<String> {
        engine
            .calls
            .borrow()
            .iter()
            .filter_map(|c| match c {
                MockCall::Sql { sql_content, .. } => Some(sql_content.clone()),
                _ => None,
            })
            .collect()
    };

    // Run 1 (default year=2026): all three steps run.
    let engine1 = MockEngine::new();
    run(dir.path(), &engine1, &state, false).unwrap();
    let ran1 = sql_step_contents(&engine1);
    assert_eq!(ran1.len(), 3);
    assert!(ran1[0].contains("CREATE TABLE raw"));
    assert!(ran1[1].contains("CREATE TABLE filtered"));
    assert!(ran1[2].contains("CREATE TABLE ranked"));

    // Recorded param_hash is empty for load/rank and hashed (never plaintext) for filter.
    assert_eq!(
        state.get_step_state("load").unwrap().unwrap().param_hash,
        ""
    );
    assert_eq!(
        state.get_step_state("rank").unwrap().unwrap().param_hash,
        ""
    );
    let filter_hash = state.get_step_state("filter").unwrap().unwrap().param_hash;
    assert!(filter_hash.contains("\"year\""), "{filter_hash}");
    assert!(
        !filter_hash.contains("2026"),
        "param_hash must not store raw values: {filter_hash}"
    );

    // Run 2 (same default year=2026): all three skip.
    let engine2 = MockEngine::new();
    run(dir.path(), &engine2, &state, false).unwrap();
    assert!(sql_step_contents(&engine2).is_empty());

    // Run 3 (--param year=2028): load stays skipped (comment only), filter + rank run.
    let engine3 = MockEngine::new();
    let cli_2028 = vec![("year".to_string(), "2028".to_string())];
    run_with_params(dir.path(), &engine3, &state, false, &cli_2028).unwrap();
    let ran3 = sql_step_contents(&engine3);
    assert_eq!(ran3.len(), 2);
    assert!(ran3[0].contains("CREATE TABLE filtered"));
    assert!(ran3[1].contains("CREATE TABLE ranked"));

    // Run 4 (--param year=2028 again): all three skip.
    let engine4 = MockEngine::new();
    run_with_params(dir.path(), &engine4, &state, false, &cli_2028).unwrap();
    assert!(sql_step_contents(&engine4).is_empty());

    // Run 5 (back to default year=2026): filter + rank run again, load stays skipped.
    let engine5 = MockEngine::new();
    run(dir.path(), &engine5, &state, false).unwrap();
    let ran5 = sql_step_contents(&engine5);
    assert_eq!(ran5.len(), 2);
    assert!(ran5[0].contains("CREATE TABLE filtered"));
    assert!(ran5[1].contains("CREATE TABLE ranked"));
}

#[test]
fn test_param_prefix_param_change_does_not_stale_longer_param_step() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
params:
  year:
    default: "2026"
  year_end:
    default: "2030"
steps:
  - name: step_a
    sql: models/a.sql
  - name: step_b
    sql: models/b.sql
"#;
    setup_project(
        dir.path(),
        yaml,
        &[
            ("models/a.sql", "SELECT getenv('ARC_PARAM_YEAR');\n"),
            ("models/b.sql", "SELECT getenv('ARC_PARAM_YEAR_END');\n"),
        ],
    );

    let state = MockStateBackend::new();
    let run_and_sqls = |cli: &[(String, String)]| -> Vec<String> {
        let engine = MockEngine::new();
        run_with_params(dir.path(), &engine, &state, false, cli).unwrap();
        engine
            .calls
            .borrow()
            .iter()
            .filter_map(|c| match c {
                MockCall::Sql { sql_content, .. } => Some(sql_content.trim().to_string()),
                _ => None,
            })
            .collect()
    };

    assert_eq!(
        run_and_sqls(&[]),
        vec![
            "SELECT getenv('ARC_PARAM_YEAR');",
            "SELECT getenv('ARC_PARAM_YEAR_END');"
        ]
    );
    assert_eq!(
        run_and_sqls(&[("year".to_string(), "2027".to_string())]),
        vec!["SELECT getenv('ARC_PARAM_YEAR');"]
    );
    assert_eq!(
        run_and_sqls(&[
            ("year".to_string(), "2027".to_string()),
            ("year_end".to_string(), "2031".to_string()),
        ]),
        vec!["SELECT getenv('ARC_PARAM_YEAR_END');"]
    );
}

#[test]
fn test_param_dotenv_change_makes_reading_step_stale() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
dotenv: [.env]
params:
  year: {}
steps:
  - name: static_step
    sql: models/static.sql
  - name: year_step
    sql: models/year.sql
"#;
    setup_project(
        dir.path(),
        yaml,
        &[
            ("models/static.sql", "SELECT 1;\n"),
            ("models/year.sql", "SELECT getenv('ARC_PARAM_YEAR');\n"),
        ],
    );
    fs::write(dir.path().join(".env"), "year=2026\n").unwrap();

    let state = MockStateBackend::new();
    let engine1 = MockEngine::new();
    run(dir.path(), &engine1, &state, false).unwrap();

    fs::write(dir.path().join(".env"), "year=2027\n").unwrap();
    let engine2 = MockEngine::new();
    run(dir.path(), &engine2, &state, false).unwrap();

    let sqls: Vec<String> = engine2
        .calls
        .borrow()
        .iter()
        .filter_map(|c| match c {
            MockCall::Sql { sql_content, .. } => Some(sql_content.trim().to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(sqls, vec!["SELECT getenv('ARC_PARAM_YEAR');"]);
}

#[test]
fn test_param_precondition_gated_command_step_goes_stale_on_param_change() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
params:
  year:
    default: "2026"
steps:
  - name: fetch_static
    command: "echo static > data/static.txt"
    produces: [static_token]
    preconditions:
      - modified_after: { path: data/fresh.txt, period: 24h }
  - name: fetch_year
    command: "echo $ARC_PARAM_YEAR > data/year.txt"
    produces: [year_token]
    preconditions:
      - modified_after: { path: data/fresh.txt, period: 24h }
"#;
    setup_project(dir.path(), yaml, &[]);
    fs::create_dir_all(dir.path().join("data")).unwrap();
    fs::write(dir.path().join("data/fresh.txt"), "ok").unwrap();

    let state = MockStateBackend::new();
    // Force initial run so both steps have recorded state.
    let engine1 = MockEngine::new();
    run(dir.path(), &engine1, &state, true).unwrap();

    let cmd_calls = |engine: &MockEngine| -> Vec<String> {
        engine
            .calls
            .borrow()
            .iter()
            .filter_map(|c| match c {
                MockCall::Command { command, .. } => Some(command.clone()),
                _ => None,
            })
            .collect()
    };

    // Same param: both skip on their fresh precondition.
    let engine2 = MockEngine::new();
    run(dir.path(), &engine2, &state, false).unwrap();
    assert!(cmd_calls(&engine2).is_empty());

    // Changed param: fetch_static stays skipped, fetch_year re-runs despite fresh precondition.
    let engine3 = MockEngine::new();
    run_with_params(
        dir.path(),
        &engine3,
        &state,
        false,
        &[("year".to_string(), "2028".to_string())],
    )
    .unwrap();
    let ran = cmd_calls(&engine3);
    assert_eq!(ran.len(), 1);
    assert!(ran[0].contains("ARC_PARAM_YEAR"), "{ran:?}");
}

#[test]
fn test_param_uv_script_and_op_with_staleness_and_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("scripts")).unwrap();
    let script_path = dir.path().join("scripts/stamp.py");
    let script_body = b"import os\nval = os.environ['ARC_PARAM_AS_OF']\n";
    fs::write(&script_path, script_body).unwrap();
    let script_sha = state::content_hash(script_body);

    let yaml = format!(
        r#"name: test
params:
  as_of:
    default: "2026-01-01"
  note:
    default: "v1"
steps:
  - name: uv_step
    op: uv@1
    with:
      script: scripts/stamp.py
      sha256: "{script_sha}"
      args: ["--flag", "ARC_PARAM_NOTE"]
      reads: [in.parquet]
      produces: [out.parquet]
  - name: http_step
    op: http_fetch@1
    with:
      url: https://example.com/data.csv
      out: data.csv
"#
    );
    setup_project(dir.path(), &yaml, &[]);
    let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
    let uv_step = &manifest.top_level_steps()[0];
    let http_step = &manifest.top_level_steps()[1];

    let mut resolved = HashMap::new();
    resolved.insert("ARC_PARAM_AS_OF".to_string(), "2026-01-01".to_string());
    resolved.insert("ARC_PARAM_NOTE".to_string(), "v1".to_string());

    let uv_fp = step_param_fingerprint(uv_step, dir.path(), &manifest.params, &resolved);
    assert!(
        uv_fp.contains("\"as_of\"") && uv_fp.contains("\"note\""),
        "{uv_fp}"
    );
    assert_eq!(
        step_param_fingerprint(http_step, dir.path(), &manifest.params, &resolved),
        ""
    );
    assert_eq!(
        param_staleness(uv_step, dir.path(), &manifest.params, &resolved, &uv_fp),
        ParamStaleness::Fresh
    );

    // Changing both params produces a sorted plural stale reason with no values.
    let mut both_changed = HashMap::new();
    both_changed.insert("ARC_PARAM_AS_OF".to_string(), "2026-02-02".to_string());
    both_changed.insert("ARC_PARAM_NOTE".to_string(), "v2".to_string());
    assert_eq!(
        param_staleness(uv_step, dir.path(), &manifest.params, &both_changed, &uv_fp),
        ParamStaleness::Stale("params 'as_of', 'note' changed".to_string())
    );

    // Changing only one param produces a singular stale reason.
    let mut one_changed = resolved.clone();
    one_changed.insert("ARC_PARAM_AS_OF".to_string(), "2026-02-02".to_string());
    assert_eq!(
        param_staleness(uv_step, dir.path(), &manifest.params, &one_changed, &uv_fp),
        ParamStaleness::Stale("param 'as_of' changed".to_string())
    );

    // Removing the script fails closed to stale (never treated as referencing no params).
    fs::remove_file(&script_path).unwrap();
    assert_eq!(
        step_param_fingerprint(uv_step, dir.path(), &manifest.params, &resolved),
        "UNREADABLE"
    );
    assert_eq!(
        param_staleness(uv_step, dir.path(), &manifest.params, &resolved, &uv_fp),
        ParamStaleness::Stale("step source could not be read for parameters".to_string())
    );
}

#[test]
fn test_param_staleness_migration_removal_and_corrupt_state() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
params:
  year:
    default: "2026"
steps:
  - name: uses_year
    sql: models/year.sql
  - name: plain
    sql: models/plain.sql
"#;
    setup_project(
        dir.path(),
        yaml,
        &[
            ("models/year.sql", "SELECT getenv('ARC_PARAM_YEAR');\n"),
            ("models/plain.sql", "SELECT 1;\n"),
        ],
    );
    let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
    let uses_year = &manifest.top_level_steps()[0];
    let plain = &manifest.top_level_steps()[1];

    let mut resolved = HashMap::new();
    resolved.insert("ARC_PARAM_YEAR".to_string(), "2026".to_string());

    // Pre-migration empty param_hash: plain stays fresh, uses_year re-runs once.
    assert_eq!(
        param_staleness(plain, dir.path(), &manifest.params, &resolved, ""),
        ParamStaleness::Fresh
    );
    assert_eq!(
        param_staleness(uses_year, dir.path(), &manifest.params, &resolved, ""),
        ParamStaleness::Stale("param 'year' not recorded at the step's last run".to_string())
    );

    // Param removed from manifest while SQL unchanged: fails stale.
    let empty_params = IndexMap::new();
    let prior_with_old = format!(r#"{{"year":"{}"}}"#, state::content_hash(b"2026"));
    assert_eq!(
        param_staleness(
            uses_year,
            dir.path(),
            &empty_params,
            &HashMap::new(),
            &prior_with_old
        ),
        ParamStaleness::Stale("param 'year' removed".to_string())
    );

    // Corrupt / unreadable sentinel in prior state fails closed to stale.
    assert_eq!(
        param_staleness(
            uses_year,
            dir.path(),
            &manifest.params,
            &resolved,
            "UNREADABLE"
        ),
        ParamStaleness::Stale("recorded parameter state could not be read".to_string())
    );

    // With no manifest params declared, step_referenced_params returns empty without
    // requiring source files on disk.
    fs::remove_file(dir.path().join("models/year.sql")).unwrap();
    assert_eq!(
        step_referenced_params(uses_year, dir.path(), &empty_params),
        Some(std::collections::BTreeSet::new())
    );
}

#[test]
fn test_param_would_run_respects_defaults_overrides_and_unresolved_required_params() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
db: build/state.duckdb
params:
  as_of: {}
  mode:
    default: "a"
steps:
  - name: plain
    sql: models/plain.sql
  - name: reads_opt
    sql: models/opt.sql
  - name: reads_req
    sql: models/req.sql
  - name: after_req
    sql: models/after_req.sql
"#;
    setup_project(
        dir.path(),
        yaml,
        &[
            (
                "models/plain.sql",
                "CREATE TABLE plain_t AS SELECT 1 AS x;\n",
            ),
            (
                "models/opt.sql",
                "CREATE TABLE opt_t AS SELECT getenv('ARC_PARAM_MODE') AS m;\n",
            ),
            (
                "models/req.sql",
                "CREATE TABLE req_t AS SELECT getenv('ARC_PARAM_AS_OF') AS d;\n",
            ),
            (
                "models/after_req.sql",
                "CREATE TABLE after_t AS SELECT * FROM req_t;\n",
            ),
        ],
    );

    let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
    let db = dir.path().join("build/state.duckdb");
    let backend = state::DuckDbStateBackend::new(&db);
    let engine = MockEngine::new();
    run_with_params(
        dir.path(),
        &engine,
        &backend,
        false,
        &[("as_of".to_string(), "2026-01-01".to_string())],
    )
    .unwrap();

    let graph = AssetGraph::build(&manifest, dir.path());
    let packs = PackPlan::default();
    let sorted = |set: &std::collections::HashSet<String>| {
        let mut v: Vec<String> = set.iter().cloned().collect();
        v.sort();
        v
    };

    // Bare would_run (no --param): plain and reads_opt are fresh; reads_req + after_req undecided.
    let bare = would_run(&manifest, dir.path(), &graph).unwrap();
    assert!(bare.stale.is_empty(), "stale={:?}", bare.stale);
    assert_eq!(sorted(&bare.undecided), vec!["after_req", "reads_req"]);

    // Matching --param as_of=2026-01-01: everything is fresh.
    let same = would_run_with(
        &manifest,
        dir.path(),
        &graph,
        &packs,
        &[("as_of".to_string(), "2026-01-01".to_string())],
        None,
    )
    .unwrap();
    assert!(same.stale.is_empty(), "stale={:?}", same.stale);
    assert!(same.undecided.is_empty(), "undecided={:?}", same.undecided);

    // Changed --param as_of=2026-01-02: reads_req + after_req are stale.
    let changed_req = would_run_with(
        &manifest,
        dir.path(),
        &graph,
        &packs,
        &[("as_of".to_string(), "2026-01-02".to_string())],
        None,
    )
    .unwrap();
    assert_eq!(sorted(&changed_req.stale), vec!["after_req", "reads_req"]);
    assert!(changed_req.undecided.is_empty());

    // Changed --param mode=b (as_of still unset): reads_opt is stale, reads_req + after_req undecided.
    let changed_opt = would_run_with(
        &manifest,
        dir.path(),
        &graph,
        &packs,
        &[("mode".to_string(), "b".to_string())],
        None,
    )
    .unwrap();
    assert_eq!(sorted(&changed_opt.stale), vec!["reads_opt"]);
    assert_eq!(
        sorted(&changed_opt.undecided),
        vec!["after_req", "reads_req"]
    );
}
