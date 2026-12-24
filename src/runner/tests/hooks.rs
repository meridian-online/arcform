//! Lifecycle hooks.

use super::*;

// ---- Lifecycle Hook Tests ----

// Hooks struct deserialises from YAML.
#[test]
fn test_hook_hooks_deserialise() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
  on_success:
    name: notify
    command: "echo ok"
  on_failure:
    name: alert
    command: "echo fail"
  on_exit:
    name: teardown
    command: "echo exit"
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
    assert!(manifest.hooks.on_init.is_some());
    assert!(manifest.hooks.on_success.is_some());
    assert!(manifest.hooks.on_failure.is_some());
    assert!(manifest.hooks.on_exit.is_some());
    assert_eq!(manifest.hooks.on_init.unwrap().name, "setup");
}

// No hooks section is backwards compatible.
#[test]
fn test_hook_no_hooks_is_none() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: greet\n    command: echo hello\n";
    setup_project(dir.path(), yaml, &[]);
    let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
    assert!(manifest.hooks.on_init.is_none());
    assert!(manifest.hooks.on_success.is_none());
    assert!(manifest.hooks.on_failure.is_none());
    assert!(manifest.hooks.on_exit.is_none());
}

// on_init runs before steps.
#[test]
fn test_hook_init_runs_before_steps() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    // on_init command, then load command.
    let cmd_calls: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            MockCall::Command { command, .. } => Some(command.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(cmd_calls, vec!["echo init", "echo loading"]);
}

// on_init failure prevents steps, but on_exit still runs.
#[test]
fn test_hook_init_failure_aborts_but_exit_runs() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
  on_exit:
    name: teardown
    command: "echo exit"
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    // Fail the first command call (on_init).
    engine.set_fail_on_call(0, 1, "init boom");
    let state = MockStateBackend::new();
    let result = run(dir.path(), &engine, &state, false);
    assert!(result.is_err(), "should fail when on_init fails");

    let calls = engine.calls.borrow();
    let cmd_calls: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            MockCall::Command { command, .. } => Some(command.as_str()),
            _ => None,
        })
        .collect();
    // on_init (failed) + on_exit (runs), but NOT the load step.
    assert_eq!(cmd_calls, vec!["echo init", "echo exit"]);
}

// on_success runs after all steps succeed.
#[test]
fn test_hook_success_hook_runs() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_success:
    name: notify
    command: "echo ok"
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    let cmd_calls: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            MockCall::Command { command, .. } => Some(command.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(cmd_calls, vec!["echo loading", "echo ok"]);
}

// on_success does NOT run when a step fails.
#[test]
fn test_hook_success_not_called_on_failure() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_success:
    name: notify
    command: "echo ok"
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    engine.set_failure(1, "boom");
    let state = MockStateBackend::new();
    let result = run(dir.path(), &engine, &state, false);
    assert!(result.is_err());

    let calls = engine.calls.borrow();
    let cmd_calls: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            MockCall::Command { command, .. } => Some(command.as_str()),
            _ => None,
        })
        .collect();
    // Only the failing step — no on_success.
    assert_eq!(cmd_calls, vec!["echo loading"]);
}

// on_failure runs with ARC_FAILED_STEP and ARC_EXIT_CODE.
#[test]
fn test_hook_failure_hook_with_env() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_failure:
    name: alert
    command: "echo fail"
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    engine.set_failure(1, "step error");
    let state = MockStateBackend::new();
    let result = run(dir.path(), &engine, &state, false);
    assert!(result.is_err());

    let calls = engine.calls.borrow();
    // Find the on_failure hook call and check env.
    let failure_call = calls.iter().find(|c| match c {
        MockCall::Command { command, .. } => command == "echo fail",
        _ => false,
    });
    assert!(
        failure_call.is_some(),
        "on_failure hook should have been called"
    );
    if let MockCall::Command { env, .. } = failure_call.unwrap() {
        assert_eq!(env.get("ARC_FAILED_STEP"), Some(&"load".to_string()));
        assert_eq!(env.get("ARC_EXIT_CODE"), Some(&"1".to_string()));
    }
}

// on_failure does NOT run when all steps succeed.
#[test]
fn test_hook_failure_not_called_on_success() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_failure:
    name: alert
    command: "echo fail"
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    let cmd_calls: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            MockCall::Command { command, .. } => Some(command.as_str()),
            _ => None,
        })
        .collect();
    // Only the pipeline step — no on_failure.
    assert_eq!(cmd_calls, vec!["echo loading"]);
}

// on_exit runs on success with ARC_PIPELINE_STATUS=success.
#[test]
fn test_hook_exit_on_success() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_exit:
    name: teardown
    command: "echo exit"
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    let exit_call = calls.iter().find(|c| match c {
        MockCall::Command { command, .. } => command == "echo exit",
        _ => false,
    });
    assert!(exit_call.is_some(), "on_exit should run on success");
    if let MockCall::Command { env, .. } = exit_call.unwrap() {
        assert_eq!(env.get("ARC_PIPELINE_STATUS"), Some(&"success".to_string()));
        assert!(
            env.get("ARC_FAILED_STEP").is_none(),
            "no ARC_FAILED_STEP on success"
        );
    }
}

// on_exit runs on failure with ARC_PIPELINE_STATUS=failed.
#[test]
fn test_hook_exit_on_failure() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_exit:
    name: teardown
    command: "echo exit"
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    engine.set_failure(1, "step error");
    let state = MockStateBackend::new();
    let result = run(dir.path(), &engine, &state, false);
    assert!(result.is_err());

    let calls = engine.calls.borrow();
    let exit_call = calls.iter().find(|c| match c {
        MockCall::Command { command, .. } => command == "echo exit",
        _ => false,
    });
    assert!(exit_call.is_some(), "on_exit should run on failure");
    if let MockCall::Command { env, .. } = exit_call.unwrap() {
        assert_eq!(env.get("ARC_PIPELINE_STATUS"), Some(&"failed".to_string()));
        assert_eq!(env.get("ARC_FAILED_STEP"), Some(&"load".to_string()));
    }
}

// on_exit runs on init failure with ARC_PIPELINE_STATUS=init_failed.
#[test]
fn test_hook_exit_on_init_failure() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
  on_exit:
    name: teardown
    command: "echo exit"
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    engine.set_fail_on_call(0, 1, "init error");
    let state = MockStateBackend::new();
    let result = run(dir.path(), &engine, &state, false);
    assert!(result.is_err());

    let calls = engine.calls.borrow();
    let exit_call = calls.iter().find(|c| match c {
        MockCall::Command { command, .. } => command == "echo exit",
        _ => false,
    });
    assert!(
        exit_call.is_some(),
        "on_exit should run even when on_init fails"
    );
    if let MockCall::Command { env, .. } = exit_call.unwrap() {
        assert_eq!(
            env.get("ARC_PIPELINE_STATUS"),
            Some(&"init_failed".to_string())
        );
        assert_eq!(env.get(CHECKS_STATUS_ENV), Some(&"failed".to_string()));
        assert!(
            env.get(RUN_LOG_ENV).is_some(),
            "on_exit should receive ARC_RUN_LOG on init failure"
        );
        assert!(
            env.get("ARC_FAILED_STEP").is_none(),
            "no ARC_FAILED_STEP on init failure"
        );
        assert!(
            env.get("ARC_EXIT_CODE").is_none(),
            "no ARC_EXIT_CODE on init failure"
        );
    }
}

// on_init failure skips steps and on_failure, writes an error run log, passes
// ARC_RUN_LOG and ARC_CHECKS_STATUS=failed to on_exit, and completes the status stream.
#[test]
fn test_hook_init_failure_writes_record_and_completes_stream() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
  on_failure:
    name: alert
    command: "echo fail"
  on_exit:
    name: teardown
    command: "echo exit"
steps:
  - name: load
    command: "echo loading"
  - name: transform
    command: "echo transforming"
"#;
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    engine.set_fail_on_call(0, 3, "init boom");
    let state = MockStateBackend::new();
    let result = run(dir.path(), &engine, &state, false);
    assert!(result.is_err(), "should fail when on_init fails");

    let calls = engine.calls.borrow();
    let cmd_calls: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            MockCall::Command { command, .. } => Some(command.as_str()),
            _ => None,
        })
        .collect();
    // on_init fails -> no steps, no on_failure, on_exit still runs.
    assert_eq!(cmd_calls, vec!["echo init", "echo exit"]);

    let exit_env = calls
        .iter()
        .find_map(|c| match c {
            MockCall::Command { command, env, .. } if command == "echo exit" => Some(env),
            _ => None,
        })
        .expect("on_exit call");
    assert_eq!(
        exit_env.get("ARC_PIPELINE_STATUS"),
        Some(&"init_failed".to_string())
    );
    assert_eq!(exit_env.get(CHECKS_STATUS_ENV), Some(&"failed".to_string()));
    assert!(exit_env.get("ARC_FAILED_STEP").is_none());
    assert!(exit_env.get("ARC_EXIT_CODE").is_none());

    let record_path = PathBuf::from(exit_env.get(RUN_LOG_ENV).expect("ARC_RUN_LOG"));
    assert!(record_path.is_file(), "run log written at {record_path:?}");
    let record: contract::Contract =
        serde_json::from_str(&std::fs::read_to_string(&record_path).unwrap()).unwrap();
    assert_eq!(record.run.outcome, "error");
    assert_eq!(record.run.checks, contract::ChecksSummary::default());
    assert!(record.outputs.is_empty());
    assert_eq!(record.steps.len(), 2);
    for step in &record.steps {
        assert_eq!(step.status.state, "skipped");
        assert_eq!(step.status.skip_reason, None);
        assert_eq!(step.attempts, 0);
        assert_eq!(step.start_sec, None);
        assert_eq!(step.duration_sec, None);
    }

    // The .jsonl stream must hold only the terminal run_complete line with the same outcome.
    let stream_path = record_path.with_extension("jsonl");
    let stream_text = std::fs::read_to_string(&stream_path).unwrap();
    let lines: Vec<&str> = stream_text.lines().collect();
    assert_eq!(lines.len(), 1, "no step lines on init failure: {lines:?}");
    let last: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(last["event"], "run_complete");
    assert_eq!(last["outcome"], "error");
    assert!(last["ts"].is_string());

    // State backend records init_failed with 0 steps executed.
    let runs = state.runs.borrow();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].1, Some((0, "init_failed".to_string())));
}

// Non-fatal — on_success failure doesn't change pipeline result.
#[test]
fn test_hook_success_hook_failure_nonfatal() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_success:
    name: notify
    command: "echo notify"
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    // Fail the second call (on_success hook). First call is the step.
    engine.set_fail_on_call(1, 1, "hook error");
    let state = MockStateBackend::new();
    // Pipeline should still succeed — hook failure is non-fatal.
    let result = run(dir.path(), &engine, &state, false);
    assert!(
        result.is_ok(),
        "pipeline should succeed despite on_success hook failure"
    );
}

// Non-fatal — on_failure failure doesn't change pipeline error.
#[test]
fn test_hook_failure_hook_failure_returns_original() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_failure:
    name: alert
    command: "echo alert"
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    // All calls fail (step + hook).
    engine.set_failure(1, "original error");
    let state = MockStateBackend::new();
    let result = run(dir.path(), &engine, &state, false);
    assert!(result.is_err());
    // Verify the error is from the step, not the hook.
    let msg = result.unwrap_err().to_string();
    assert!(
        msg.contains("load"),
        "error should name the failed step: {msg}"
    );
}

// Hooks with preconditions are rejected.
#[test]
fn test_hook_reject_preconditions() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
    preconditions:
      - command: "true"
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("preconditions"),
        "should reject preconditions on hooks: {msg}"
    );
}

// Hooks with retry are rejected.
#[test]
fn test_hook_reject_retry() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
    retry:
      max_attempts: 3
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("retry"), "should reject retry on hooks: {msg}");
}

// Hooks with timeout_sec are rejected.
#[test]
fn test_hook_reject_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
    timeout_sec: 30.0
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("timeout_sec"),
        "should reject timeout_sec on hooks: {msg}"
    );
}

// Hooks with produces are rejected.
#[test]
fn test_hook_reject_produces() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
    produces:
      - some_asset
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("produces"),
        "should reject produces on hooks: {msg}"
    );
}

// Hooks with depends_on are rejected.
#[test]
fn test_hook_reject_depends_on() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
    depends_on:
      - some_asset
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("depends_on"),
        "should reject depends_on on hooks: {msg}"
    );
}

// Hooks with output are rejected.
#[test]
fn test_hook_reject_output() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_success:
    name: notify
    command: "echo ok"
    output: captured_value
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("output"),
        "should reject output on hooks: {msg}"
    );
}

// Hook name collision with step name is rejected.
#[test]
fn test_hook_reject_name_collision() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_init:
    name: load
    command: "echo init"
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("collides"),
        "should reject name collision: {msg}"
    );
}

// Backwards compatibility — no hooks in manifest.
#[test]
fn test_hook_backwards_compat() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: greet\n    command: echo hello\n";
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    let cmd_calls: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            MockCall::Command { command, .. } => Some(command.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        cmd_calls,
        vec!["echo hello"],
        "should work identically without hooks"
    );
}

// SQL hook step calls engine.execute_sql.
#[test]
fn test_hook_sql_hook() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    sql: hooks/setup.sql
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(
        dir.path(),
        yaml,
        &[("hooks/setup.sql", "CREATE TABLE staging (id INT);")],
    );
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    // First call should be Preflight (since we have a SQL hook), then SQL, then Command.
    let sql_calls: Vec<_> = calls
        .iter()
        .filter(|c| matches!(c, MockCall::Sql { .. }))
        .collect();
    assert_eq!(
        sql_calls.len(),
        1,
        "SQL hook should produce one execute_sql call"
    );
}

// Command hook step calls engine.execute_command.
#[test]
fn test_hook_command_hook() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_exit:
    name: teardown
    command: "echo cleanup"
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    let cmd_calls: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            MockCall::Command { command, .. } => Some(command.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        cmd_calls.contains(&"echo cleanup"),
        "on_exit command hook should run"
    );
}

// hook: Full lifecycle — success path (init → steps → success → exit).
#[test]
fn test_hook_full_lifecycle_success() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
  on_success:
    name: notify
    command: "echo ok"
  on_failure:
    name: alert
    command: "echo fail"
  on_exit:
    name: teardown
    command: "echo exit"
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    let cmd_calls: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            MockCall::Command { command, .. } => Some(command.as_str()),
            _ => None,
        })
        .collect();
    // init → load → success → exit (no failure).
    assert_eq!(
        cmd_calls,
        vec!["echo init", "echo loading", "echo ok", "echo exit"]
    );
}

// hook: Full lifecycle — failure path (init → steps → failure → exit).
#[test]
fn test_hook_full_lifecycle_failure() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
  on_success:
    name: notify
    command: "echo ok"
  on_failure:
    name: alert
    command: "echo fail"
  on_exit:
    name: teardown
    command: "echo exit"
steps:
  - name: load
    command: "echo loading"
"#;
    setup_project(dir.path(), yaml, &[]);
    let engine = MockEngine::new();
    // Fail the step (call index 1 — after on_init at index 0).
    engine.set_fail_on_call(1, 1, "step error");
    let state = MockStateBackend::new();
    let result = run(dir.path(), &engine, &state, false);
    assert!(result.is_err());

    let calls = engine.calls.borrow();
    let cmd_calls: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            MockCall::Command { command, .. } => Some(command.as_str()),
            _ => None,
        })
        .collect();
    // init → load (fail) → failure → exit (no success).
    assert_eq!(
        cmd_calls,
        vec!["echo init", "echo loading", "echo fail", "echo exit"]
    );
}
