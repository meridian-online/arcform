//! The DuckDB a run used and the extensions its steps installed and loaded.

use super::*;

#[test]
fn the_record_names_what_the_duckdb_the_steps_ran_on_reports() {
    use crate::contract::ExtensionEntry;
    use crate::engine::{EngineReport, ReportedExtension};

    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: rec\ndb: rec.duckdb\nsteps:\n  - name: s\n    sql: models/s.sql\nhooks:\n  on_exit:\n    name: bye\n    sql: models/bye.sql\n",
        &[
            (
                "models/s.sql",
                "INSTALL httpfs;\nCREATE TABLE t AS SELECT 1;\n",
            ),
            ("models/bye.sql", "INSTALL spatial FROM core;\n"),
        ],
    );
    let file = dir.path().join("httpfs.duckdb_extension");
    fs::write(&file, b"a build").unwrap();
    let hash = crate::fetch_cache::hash_file(&file).unwrap();
    let engine = MockEngine::new();
    *engine.report.borrow_mut() = EngineReport {
        version: Some("v1.5.3".into()),
        platform: Some("linux_arm64".into()),
        extensions: [(
            "httpfs".to_string(),
            ReportedExtension {
                path: Some(file),
                repository: Some("core".into()),
                version: Some("827222f".into()),
            },
        )]
        .into_iter()
        .collect(),
    };
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let asked = vec!["httpfs".to_string(), "spatial".to_string()];
    assert_eq!(
        *engine.reported.borrow(),
        vec![asked.clone(), asked],
        "asked for the record written before `on_exit` and again for the one after, \
             each time about each extension the SQL installs"
    );
    let contract = only_contract(dir.path());
    let engine_info = &contract.run.engine;
    assert_eq!(engine_info.arc, env!("CARGO_PKG_VERSION"));
    assert_eq!(engine_info.duckdb_cli.as_deref(), Some("v1.5.3"));
    assert_eq!(engine_info.platform.as_deref(), Some("linux_arm64"));
    assert_eq!(
        engine_info.extensions,
        Some(vec![
            ExtensionEntry {
                name: "httpfs".into(),
                repository: Some("core".into()),
                version: Some("827222f".into()),
                sha256: Some(hash),
            },
            ExtensionEntry {
                name: "spatial".into(),
                repository: None,
                version: None,
                sha256: None,
            },
        ])
    );
}

#[test]
fn a_protocol_with_no_sql_asks_duckdb_nothing_and_records_neither() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: rec\ndb: rec.duckdb\nsteps:\n  - name: c\n    command: echo hi\n",
        &[],
    );
    let engine = MockEngine::new();
    *engine.report.borrow_mut() = crate::engine::EngineReport {
        version: Some("v1.5.3".into()),
        platform: Some("linux_arm64".into()),
        extensions: HashMap::new(),
    };
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    assert!(engine.reported.borrow().is_empty(), "DuckDB was not asked");
    let engine_info = only_contract(dir.path()).run.engine;
    assert_eq!(engine_info.duckdb_cli, None);
    assert_eq!(engine_info.platform, None);
    assert_eq!(engine_info.extensions, None);
}

#[test]
fn the_record_names_each_extension_a_sql_step_or_hook_loaded_once_after_the_installed_ones() {
    use crate::contract::ExtensionEntry;
    use crate::engine::{EngineReport, ReportedExtension};

    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: rec\ndb: rec.duckdb\nsteps:\n  - name: s\n    sql: models/s.sql\n  - name: t\n    sql: models/t.sql\n  - name: c\n    command: echo hi\nhooks:\n  on_exit:\n    name: bye\n    sql: models/bye.sql\n",
        &[
            ("models/s.sql", "INSTALL httpfs;\nLOAD fts;\n"),
            ("models/t.sql", "SELECT stem('running', 'english');\n"),
            ("models/bye.sql", "LOAD excel;\n"),
        ],
    );
    let reported = |name: &str, version: &str| ReportedExtension {
        path: None,
        repository: Some(name.to_string()),
        version: Some(version.to_string()),
    };
    let engine = MockEngine::new();
    *engine.report.borrow_mut() = EngineReport {
        version: Some("v1.5.5".into()),
        platform: Some("linux_amd64".into()),
        extensions: [("httpfs".to_string(), reported("core", "when the run ended"))]
            .into_iter()
            .collect(),
    };
    *engine.loads.borrow_mut() = [
        (
            "s.sql",
            vec![
                ("httpfs".to_string(), reported("core", "in s")),
                ("fts".to_string(), reported("core", "in s")),
            ],
        ),
        (
            "t.sql",
            vec![
                ("fts".to_string(), reported("core", "in t")),
                ("spatial".to_string(), reported("core", "in t")),
            ],
        ),
        (
            "bye.sql",
            vec![("excel".to_string(), reported("core", "in bye"))],
        ),
    ]
    .into_iter()
    .map(|(file, answer)| (file.to_string(), answer))
    .collect();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let entry = |name: &str, version: &str| ExtensionEntry {
        name: name.into(),
        repository: Some("core".into()),
        version: Some(version.into()),
        sha256: None,
    };
    assert_eq!(
        only_contract(dir.path()).run.engine.extensions,
        Some(vec![
            entry("httpfs", "when the run ended"),
            entry("fts", "in s"),
            entry("spatial", "in t"),
            entry("excel", "in bye"),
        ])
    );
}

#[test]
fn statically_linked_installs_are_skipped_in_steps_and_hooks_and_recorded_in_the_contract() {
    use crate::contract::SkippedInstall;

    let dir = tempfile::tempdir().unwrap();
    let hook_sql = "INSTALL spatial;\nLOAD spatial;\n";
    let step_sql = "INSTALL spatial FROM core; LOAD spatial;\nCREATE TABLE pts AS SELECT ST_Point(1, 2) AS p;\n";
    setup_project(
        dir.path(),
        "name: geo\ndb: geo.duckdb\nhooks:\n  on_init:\n    name: setup\n    sql: models/setup.sql\nsteps:\n  - name: geo\n    sql: models/geo.sql\n",
        &[("models/setup.sql", hook_sql), ("models/geo.sql", step_sql)],
    );

    let engine = MockEngine::new();
    engine
        .statically_linked
        .borrow_mut()
        .insert("spatial".into());
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    // DuckDB was asked once for its statically linked extensions.
    assert_eq!(*engine.statically_linked_asks.borrow(), 1);

    // Both the hook and the step received copies with their INSTALL statements blanked out.
    let sql_ran: Vec<String> = engine
        .calls
        .borrow()
        .iter()
        .filter_map(|call| match call {
            MockCall::Sql { sql_content, .. } => Some(sql_content.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        sql_ran,
        vec![
            "                \nLOAD spatial;\n".to_string(),
            "                           LOAD spatial;\nCREATE TABLE pts AS SELECT ST_Point(1, 2) AS p;\n".to_string(),
        ]
    );

    // Protocol files on disk stay untouched.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("models/setup.sql")).unwrap(),
        hook_sql
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("models/geo.sql")).unwrap(),
        step_sql
    );

    // Run log carries both skipped statements in execution order.
    let contract = only_contract(dir.path());
    assert_eq!(
        contract.run.engine.skipped_installs,
        vec![
            SkippedInstall {
                place: "hook on_init 'setup'".into(),
                step: None,
                file: "models/setup.sql".into(),
                extension: "spatial".into(),
                statement: "INSTALL spatial;".into(),
                line: 1,
                byte_range: [0, 16],
            },
            SkippedInstall {
                place: "step 'geo'".into(),
                step: Some("geo".into()),
                file: "models/geo.sql".into(),
                extension: "spatial".into(),
                statement: "INSTALL spatial FROM core;".into(),
                line: 1,
                byte_range: [0, 26],
            },
        ]
    );

    // Without statically linked extensions, nothing is skipped and skipped_installs is omitted.
    let plain_dir = tempfile::tempdir().unwrap();
    setup_project(
        plain_dir.path(),
        "name: geo\ndb: geo.duckdb\nsteps:\n  - name: geo\n    sql: models/geo.sql\n",
        &[("models/geo.sql", step_sql)],
    );
    let release_engine = MockEngine::new();
    let release_state = MockStateBackend::new();
    run(plain_dir.path(), &release_engine, &release_state, false).unwrap();
    let raw_json = std::fs::read_to_string(
        std::fs::read_dir(crate::contract::runs_dir(plain_dir.path()))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "json"))
            .unwrap(),
    )
    .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&raw_json).unwrap();
    assert!(
        parsed["run"]["engine"].get("skipped_installs").is_none(),
        "skipped_installs should be omitted when empty: {}",
        parsed["run"]["engine"]
    );
}

#[test]
fn run_log_marks_unreported_sql_steps_hooks_and_checks_and_omits_when_all_answer() {
    use crate::contract::UnreportedExtensions;

    // 1. Passing step that answers (loads nothing) omits extensions_unreported.
    let clean = tempfile::tempdir().unwrap();
    setup_project(
        clean.path(),
        "name: clean\ndb: clean.duckdb\nsteps:\n  - name: s\n    sql: models/s.sql\n",
        &[("models/s.sql", "SELECT 1;\n")],
    );
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(clean.path(), &engine, &state, false).unwrap();
    let raw_clean = std::fs::read_to_string(
        std::fs::read_dir(crate::contract::runs_dir(clean.path()))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "json"))
            .unwrap(),
    )
    .unwrap();
    let parsed_clean: serde_json::Value = serde_json::from_str(&raw_clean).unwrap();
    assert_eq!(
        parsed_clean["run"]["engine"]["extensions"],
        serde_json::json!([])
    );
    assert!(
        parsed_clean["run"]["engine"]
            .get("extensions_unreported")
            .is_none()
    );

    // 2. Passing step that answers beside a passing step and an on_exit hook that give no
    //    answer: only the unreported step and hook appear in extensions_unreported.
    let partial = tempfile::tempdir().unwrap();
    setup_project(
        partial.path(),
        "name: unreported\ndb: u.duckdb\nsteps:\n  - name: ok\n    sql: models/ok.sql\n  - name: quiet\n    sql: models/quiet.sql\nhooks:\n  on_exit:\n    name: bye\n    sql: models/bye.sql\n",
        &[
            ("models/ok.sql", "SELECT 1;\n"),
            ("models/quiet.sql", "SELECT 2;\n"),
            ("models/bye.sql", "SELECT 3;\n"),
        ],
    );
    let engine = MockEngine::new();
    engine
        .unreported_loads
        .borrow_mut()
        .insert("quiet.sql".into());
    engine
        .unreported_loads
        .borrow_mut()
        .insert("bye.sql".into());
    let state = MockStateBackend::new();
    run(partial.path(), &engine, &state, false).unwrap();
    let contract = only_contract(partial.path());
    assert_eq!(
        contract.run.engine.extensions_unreported,
        vec![
            UnreportedExtensions {
                place: "step 'quiet'".into(),
                step: Some("quiet".into()),
                file: "models/quiet.sql".into(),
            },
            UnreportedExtensions {
                place: "hook on_exit 'bye'".into(),
                step: None,
                file: "models/bye.sql".into(),
            },
        ]
    );

    // 3. A SQL step that fails, and a check step that fails, are recorded as unreported.
    let failing = tempfile::tempdir().unwrap();
    setup_project(
        failing.path(),
        "name: fail\ndb: f.duckdb\nsteps:\n  - name: boom\n    sql: models/boom.sql\n",
        &[("models/boom.sql", "SELECT 1;\n")],
    );
    let engine = MockEngine::new();
    engine.set_failure(1, "boom");
    let state = MockStateBackend::new();
    assert!(run(failing.path(), &engine, &state, false).is_err());
    assert_eq!(
        only_contract(failing.path())
            .run
            .engine
            .extensions_unreported,
        vec![UnreportedExtensions {
            place: "step 'boom'".into(),
            step: Some("boom".into()),
            file: "models/boom.sql".into(),
        }]
    );

    // 4. A check step that fails inside DuckDB is recorded as unreported too.
    let check_fail = tempfile::tempdir().unwrap();
    setup_project(
        check_fail.path(),
        "name: cf\ndb: cf.duckdb\nsteps:\n  - name: c\n    check: models/c.sql\n    risk: bad\n",
        &[("models/c.sql", "SELECT 1;\n")],
    );
    let engine = MockEngine::new();
    engine.set_failure(1, "check failed");
    let state = MockStateBackend::new();
    assert!(run(check_fail.path(), &engine, &state, false).is_err());
    assert_eq!(
        only_contract(check_fail.path())
            .run
            .engine
            .extensions_unreported,
        vec![UnreportedExtensions {
            place: "step 'c'".into(),
            step: Some("c".into()),
            file: "models/c.sql".into(),
        }]
    );

    // 5. A step whose SQL file is missing (FileRead before DuckDB runs) is not unreported.
    let missing = tempfile::tempdir().unwrap();
    setup_project(
        missing.path(),
        "name: missing\ndb: m.duckdb\nsteps:\n  - name: gone\n    sql: models/gone.sql\n",
        &[("models/gone.sql", "SELECT 1;\n")],
    );
    std::fs::remove_file(missing.path().join("models/gone.sql")).unwrap();
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    assert!(run(missing.path(), &engine, &state, false).is_err());
    assert!(
        only_contract(missing.path())
            .run
            .engine
            .extensions_unreported
            .is_empty()
    );
}

#[test]
fn run_log_skips_unused_secret_extensions_and_refuses_missing_or_unvetted_step_secrets() {
    // 1. An unused top-level s3 secret does not inject `httpfs` into the run record's extensions.
    let unused = tempfile::tempdir().unwrap();
    setup_project(
        unused.path(),
        "name: unused_secret\ndb: u.duckdb\nsecrets:\n  lake:\n    type: s3\n    env:\n      key_id: ARC_TEST_RUNNER_LAKE_KEY\n      secret: ARC_TEST_RUNNER_LAKE_SECRET\nsteps:\n  - name: ok\n    sql: models/ok.sql\n",
        &[("models/ok.sql", "SELECT 1;\n")],
    );
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(unused.path(), &engine, &state, false).expect("unused secret runs cleanly");
    assert!(
        only_contract(unused.path())
            .run
            .engine
            .extensions
            .unwrap_or_default()
            .is_empty(),
        "unused top-level s3 secret must not record httpfs in run.engine.extensions"
    );

    // 2. A step declaring `secrets:` fails closed before step 1 when required secrets are missing,
    // and runs cleanly once provided via the explicit secrets channel.
    let missing = tempfile::tempdir().unwrap();
    setup_project(
        missing.path(),
        "name: missing_secret\ndb: w.duckdb\nsecrets:\n  lake:\n    type: s3\n    env:\n      key_id: ARC_TEST_RUNNER_LAKE_KEY\n      secret: ARC_TEST_RUNNER_LAKE_SECRET\nsteps:\n  - name: q\n    sql: models/q.sql\n    secrets: [lake]\n",
        &[("models/q.sql", "SELECT 1;\n")],
    );
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err = run(missing.path(), &engine, &state, false)
        .expect_err("missing step secrets must fail closed before step 1");
    assert!(
        matches!(err, Error::MissingSecrets { .. }),
        "expected MissingSecrets, got {err:?}"
    );
    assert!(
        err.to_string().contains("ARC_TEST_RUNNER_LAKE_KEY"),
        "{err}"
    );
    assert!(
        err.to_string().contains("ARC_TEST_RUNNER_LAKE_SECRET"),
        "{err}"
    );
    assert!(
        !engine
            .calls
            .borrow()
            .iter()
            .any(|c| matches!(c, MockCall::Sql { .. } | MockCall::Command { .. })),
        "no step may execute when required secrets are missing"
    );

    let input = crate::secrets::SecretInput::from_stdin_reader(
        br#"{"ARC_TEST_RUNNER_LAKE_KEY": "k1234", "ARC_TEST_RUNNER_LAKE_SECRET": "s5678"}"#
            .as_slice(),
    )
    .unwrap();
    run_with_request(
        missing.path(),
        &engine,
        &state,
        RunRequest {
            secrets_input: Some(input),
            ..Default::default()
        },
    )
    .expect("step runs cleanly when secrets are supplied");
    assert!(
        engine
            .calls
            .borrow()
            .iter()
            .any(|c| matches!(c, MockCall::Sql { .. })),
        "SQL step must execute once secrets are supplied"
    );

    // 3. A SQL step referencing an unvetted community `ai` secret is refused by the extension guard.
    let unvetted = tempfile::tempdir().unwrap();
    setup_project(
        unvetted.path(),
        "name: unvetted_ai\ndb: a.duckdb\nsecrets:\n  openai:\n    type: ai\n    provider: openai\n    env:\n      api_key: OPENAI_API_KEY\nsteps:\n  - name: q\n    sql: models/q.sql\n    secrets: [openai]\n",
        &[("models/q.sql", "SELECT 1;\n")],
    );
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err = run(unvetted.path(), &engine, &state, false)
        .expect_err("unvetted community ai secret must be refused");
    assert!(
        matches!(err, Error::ExtensionRefused { .. }),
        "expected ExtensionRefused, got {err:?}"
    );
    assert!(
        !engine
            .calls
            .borrow()
            .iter()
            .any(|c| matches!(c, MockCall::Sql { .. } | MockCall::Command { .. })),
        "no step may execute when extension guard refuses"
    );
}

#[test]
fn declared_extensions_preload_pin_check_recheck_and_run_log() {
    let dir = tempfile::tempdir().unwrap();
    let ext_dir = tempfile::tempdir().unwrap();
    let fts_file = ext_dir.path().join("fts.duckdb_extension");
    let webbed_file = ext_dir.path().join("webbed.duckdb_extension");
    let qf_file = ext_dir
        .path()
        .join("v2.0.1/linux_amd64/repositories/query_farm/textplot.duckdb_extension");
    std::fs::create_dir_all(qf_file.parent().unwrap()).unwrap();
    std::fs::write(&fts_file, b"fts-binary").unwrap();
    std::fs::write(&webbed_file, b"webbed-binary").unwrap();
    std::fs::write(&qf_file, b"textplot-binary").unwrap();
    let webbed_pin = crate::fetch_cache::hash_file(&webbed_file).unwrap();
    let qf_pin = crate::fetch_cache::hash_file(&qf_file).unwrap();

    let yaml = format!(
        "name: ext_run\ndb: ext.duckdb\nextensions:\n  webbed:\n    v2.0.1:\n      linux_amd64: {webbed_pin}\n  textplot:\n    v2.0.1:\n      linux_amd64: {qf_pin}\nhooks:\n  on_init:\n    name: init_fts\n    sql: models/init.sql\n    extensions:\n      - fts\nsteps:\n  - name: work\n    sql: models/work.sql\n    extensions:\n      - fts\n      - webbed\n      - textplot\n"
    );
    setup_project(
        dir.path(),
        &yaml,
        &[
            ("models/init.sql", "SELECT 1;\n"),
            ("models/work.sql", "SELECT 1;\n"),
        ],
    );

    let engine = MockEngine::new();
    engine.set_version(Some(semver::Version::new(2, 0, 1)));
    *engine.platform.borrow_mut() = Some("linux_amd64".into());
    engine
        .catalog
        .borrow_mut()
        .extensions
        .push(crate::engine::CatalogExtension {
            name: "fts".into(),
            aliases: vec![],
            installed: false,
            install_mode: "NOT_INSTALLED".into(),
            installed_from: String::new(),
            install_path: None,
        });
    engine.set_install("fts", Ok(Some(fts_file.clone())));
    engine.set_install("webbed", Ok(Some(webbed_file.clone())));
    engine.set_install("textplot", Ok(Some(qf_file.clone())));
    {
        let mut report = engine.report.borrow_mut();
        report.version = Some("v2.0.1".into());
        report.platform = Some("linux_amd64".into());
        report.extensions.insert(
            "fts".into(),
            crate::engine::ReportedExtension {
                path: Some(fts_file.clone()),
                repository: Some("core".into()),
                version: Some("v2.0.1".into()),
            },
        );
        report.extensions.insert(
            "webbed".into(),
            crate::engine::ReportedExtension {
                path: Some(webbed_file.clone()),
                repository: Some("community".into()),
                version: Some("v1".into()),
            },
        );
        report.extensions.insert(
            "textplot".into(),
            crate::engine::ReportedExtension {
                path: Some(qf_file.clone()),
                repository: Some("query_farm".into()),
                version: None,
            },
        );
    }

    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).expect("declared extensions run succeeds");

    // Verify preload_extensions passed to hook and step SQL executions.
    let preloads: Vec<Vec<String>> = engine
        .calls
        .borrow()
        .iter()
        .filter_map(|c| match c {
            MockCall::Sql {
                preload_extensions, ..
            } => Some(preload_extensions.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        preloads,
        vec![
            vec!["fts".to_string()],
            vec![
                "fts".to_string(),
                "webbed".to_string(),
                "textplot".to_string()
            ],
        ]
    );

    // Verify all three declared extensions appear in run.engine.extensions.
    let contract = only_contract(dir.path());
    let recorded_names: Vec<&str> = contract
        .run
        .engine
        .extensions
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|e| e.name.as_str())
        .collect();
    assert_eq!(recorded_names, vec!["fts", "webbed", "textplot"]);

    // Pin mismatch refuses before step 1 with exit code 1.
    std::fs::write(&webbed_file, b"tampered-webbed").unwrap();
    let engine2 = MockEngine::new();
    engine2.set_version(Some(semver::Version::new(2, 0, 1)));
    *engine2.platform.borrow_mut() = Some("linux_amd64".into());
    engine2
        .catalog
        .borrow_mut()
        .extensions
        .push(crate::engine::CatalogExtension {
            name: "fts".into(),
            aliases: vec![],
            installed: true,
            install_mode: "REPOSITORY".into(),
            installed_from: "core".into(),
            install_path: Some(fts_file.clone()),
        });
    engine2.set_install("webbed", Ok(Some(webbed_file.clone())));
    engine2.set_install("textplot", Ok(Some(qf_file.clone())));
    let err = run(dir.path(), &engine2, &MockStateBackend::new(), true).unwrap_err();
    assert!(matches!(err, Error::ExtensionPinRefused { .. }), "{err:?}");
    assert_eq!(err.exit_code(), 1);
    assert!(
        !engine2
            .calls
            .borrow()
            .iter()
            .any(|c| matches!(c, MockCall::Sql { .. })),
        "no SQL step may execute on pin mismatch"
    );

    // Mid-run tamper of a declared pinned extension fails end-of-run recheck with exit code 2.
    std::fs::write(&webbed_file, b"webbed-binary").unwrap();
    let tamper_dir = tempfile::tempdir().unwrap();
    let tamper_yaml = format!(
        "name: ext_tamper\ndb: ext.duckdb\nextensions:\n  webbed:\n    v2.0.1:\n      linux_amd64: {webbed_pin}\nsteps:\n  - name: work\n    sql: models/work.sql\n    extensions:\n      - webbed\n  - name: overwrite\n    command: \"echo tamper\"\n"
    );
    setup_project(
        tamper_dir.path(),
        &tamper_yaml,
        &[("models/work.sql", "SELECT 1;\n")],
    );
    let engine3 = MockEngine::new();
    engine3.set_version(Some(semver::Version::new(2, 0, 1)));
    *engine3.platform.borrow_mut() = Some("linux_amd64".into());
    engine3.set_install("webbed", Ok(Some(webbed_file.clone())));
    engine3.set_command_writes("echo tamper", &webbed_file, b"replaced-mid-run");
    let err = run(tamper_dir.path(), &engine3, &MockStateBackend::new(), false).unwrap_err();
    assert!(matches!(err, Error::ExtensionChanged { .. }), "{err:?}");
    assert_eq!(err.exit_code(), 2);
}

#[test]
fn declared_extensions_unvetted_refused_before_step_one() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: bad_ext\ndb: bad.duckdb\nsteps:\n  - name: forecast\n    sql: models/f.sql\n    extensions:\n      - anofox_forecast\n",
        &[("models/f.sql", "SELECT 1;\n")],
    );
    let engine = MockEngine::new();
    engine.set_version(Some(semver::Version::new(2, 0, 1)));
    engine
        .catalog
        .borrow_mut()
        .extensions
        .push(crate::engine::CatalogExtension {
            name: "anofox_forecast".into(),
            aliases: vec![],
            installed: true,
            install_mode: "REPOSITORY".into(),
            installed_from: "community".into(),
            install_path: Some(PathBuf::from("/ext/anofox_forecast.duckdb_extension")),
        });
    let err = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
    assert!(matches!(err, Error::ExtensionRefused { .. }), "{err:?}");
    let msg = err.to_string();
    assert!(
        msg.contains("forecast") && msg.contains("anofox_forecast"),
        "refusal must name step and extension: {msg}"
    );
    assert!(
        !engine
            .calls
            .borrow()
            .iter()
            .any(|c| matches!(c, MockCall::Sql { .. } | MockCall::Install { .. })),
        "no step or install may execute when declared extension is unvetted"
    );
}

#[test]
fn declared_extensions_offline_refuses_while_no_download_assets_allows_install() {
    let dir = tempfile::tempdir().unwrap();
    let ext_dir = tempfile::tempdir().unwrap();
    let fts_file = ext_dir.path().join("fts.duckdb_extension");
    std::fs::write(&fts_file, b"fts-binary").unwrap();
    setup_project(
        dir.path(),
        "name: ext_offline\ndb: off.duckdb\nsteps:\n  - name: stem\n    sql: models/stem.sql\n    extensions:\n      - fts\n",
        &[("models/stem.sql", "SELECT 1;\n")],
    );

    let make_engine = || {
        let engine = MockEngine::new();
        engine.set_version(Some(semver::Version::new(2, 0, 1)));
        engine
            .catalog
            .borrow_mut()
            .extensions
            .push(crate::engine::CatalogExtension {
                name: "fts".into(),
                aliases: vec![],
                installed: false,
                install_mode: "NOT_INSTALLED".into(),
                installed_from: String::new(),
                install_path: None,
            });
        engine.set_install("fts", Ok(Some(fts_file.clone())));
        engine
    };

    // --offline refuses missing declared extension before step 1 without calling INSTALL.
    let offline_engine = make_engine();
    let err = run_with_request(
        dir.path(),
        &offline_engine,
        &MockStateBackend::new(),
        RunRequest {
            assets: AssetRunOptions {
                download_assets: false,
                no_download: true,
                offline: true,
                verify_assets: false,
            },
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        matches!(err, Error::ExtensionEnsureFailed { .. }),
        "{err:?}"
    );
    assert!(
        !offline_engine
            .calls
            .borrow()
            .iter()
            .any(|c| matches!(c, MockCall::Install { .. } | MockCall::Sql { .. })),
        "--offline must not install or run steps"
    );

    // --no-download-assets (without --offline) stays packs-only and allows extension install.
    let assets_only_engine = make_engine();
    run_with_request(
        dir.path(),
        &assets_only_engine,
        &MockStateBackend::new(),
        RunRequest {
            assets: AssetRunOptions {
                download_assets: false,
                no_download: true,
                offline: false,
                verify_assets: false,
            },
            ..Default::default()
        },
    )
    .expect("--no-download-assets must not block declared extension installs");
    assert!(
        assets_only_engine
            .calls
            .borrow()
            .iter()
            .any(|c| matches!(c, MockCall::Install { name } if name == "fts")),
        "fts should have been installed"
    );
}

#[test]
fn declared_extensions_alias_records_single_canonical_entry_in_run_log() {
    let dir = tempfile::tempdir().unwrap();
    let ext_dir = tempfile::tempdir().unwrap();
    let sqlite_file = ext_dir.path().join("sqlite_scanner.duckdb_extension");
    std::fs::write(&sqlite_file, b"sqlite-scanner-binary").unwrap();
    let expected_sha = crate::fetch_cache::hash_file(&sqlite_file).unwrap();

    setup_project(
        dir.path(),
        "name: ext_alias\ndb: alias.duckdb\nsteps:\n  - name: read_sql\n    sql: models/read.sql\n    extensions:\n      - sqlite\n",
        &[("models/read.sql", "SELECT 1;\n")],
    );

    let engine = MockEngine::new();
    engine.set_version(Some(semver::Version::new(2, 0, 1)));
    engine
        .catalog
        .borrow_mut()
        .extensions
        .push(crate::engine::CatalogExtension {
            name: "sqlite_scanner".into(),
            aliases: vec!["sqlite".into(), "sqlite3".into()],
            installed: true,
            install_mode: "REPOSITORY".into(),
            installed_from: "core".into(),
            install_path: Some(sqlite_file.clone()),
        });
    {
        let mut report = engine.report.borrow_mut();
        report.version = Some("v2.0.1".into());
        report.platform = Some("linux_amd64".into());
        report.extensions.insert(
            "sqlite_scanner".into(),
            crate::engine::ReportedExtension {
                path: Some(sqlite_file.clone()),
                repository: Some("core".into()),
                version: Some("v2.0.1".into()),
            },
        );
    }
    engine.loads.borrow_mut().insert(
        "read.sql".into(),
        vec![(
            "sqlite_scanner".into(),
            crate::engine::ReportedExtension {
                path: Some(sqlite_file.clone()),
                repository: Some("core".into()),
                version: Some("v2.0.1".into()),
            },
        )],
    );

    run(dir.path(), &engine, &MockStateBackend::new(), false)
        .expect("declared alias sqlite succeeds");

    let contract = only_contract(dir.path());
    let recorded = contract.run.engine.extensions.as_deref().unwrap_or(&[]);
    assert_eq!(
        recorded.len(),
        1,
        "expected single canonical entry: {recorded:?}"
    );
    assert_eq!(recorded[0].name, "sqlite_scanner");
    assert_eq!(recorded[0].repository.as_deref(), Some("core"));
    assert_eq!(recorded[0].sha256.as_deref(), Some(expected_sha.as_str()));
}
