//! Operators found by name and version, and the programs they start: output, timeouts and exit codes.

use super::*;

#[test]
fn default_operator_requires_no_packs_and_op_context_resolves_packs() {
    let reqs = required_packs_for("parquet_export@1", None).unwrap();
    assert!(reqs.is_empty());

    let dir = Path::new(".");
    let env = HashMap::new();
    let mut ctx = test_ctx(dir, &env);
    let missing = ctx
        .pack("clip-vit-b32")
        .expect_err("absent pack must fail")
        .to_string();
    assert!(missing.contains("clip-vit-b32"), "{missing}");
    assert!(missing.contains("not available"), "{missing}");

    let resolved = ResolvedPack {
        pack_id: "clip-vit-b32".to_string(),
        revision: "2026-01".to_string(),
        pack_sha256: "a".repeat(64),
        policy: crate::local_assets::PackPolicy::Pinned,
        data_dir: PathBuf::from("/tmp/packs/clip-vit-b32/data"),
    };
    ctx.packs
        .insert("clip-vit-b32".to_string(), resolved.clone());
    assert_eq!(ctx.pack("clip-vit-b32").unwrap(), &resolved);
}

#[test]
fn uv_run_args_arg_order_is_stable() {
    assert_eq!(
        uv_run_args(
            "scripts/x.py",
            &["--out".to_string(), "o.parquet".to_string()]
        ),
        vec!["run", "--script", "scripts/x.py", "--out", "o.parquet"]
    );
}

#[test]
fn run_process_success_and_capture() {
    let dir = std::env::temp_dir();
    let env = HashMap::new();
    let ctx = test_ctx(&dir, &env);
    // Inherit: `true` exits 0 → Ok.
    assert!(run_process("true", &[], &ctx, OutputMode::Inherit, "t").is_ok());
    // Capture: stdout is returned.
    let out = run_process("echo", &["hi".to_string()], &ctx, OutputMode::Capture, "t").unwrap();
    assert!(out.stdout.unwrap().contains("hi"));
}

#[test]
fn run_process_with_env_overrides_ctx_env() {
    let dir = std::env::temp_dir();
    let mut env = HashMap::new();
    env.insert("ARC_TEST_OVERRIDE".to_string(), "from_ctx".to_string());
    let ctx = test_ctx(&dir, &env);
    let args = [
        "-c".to_string(),
        "printf '%s|%s' \"$ARC_TEST_OVERRIDE\" \"$ARC_TEST_EXTRA\"".to_string(),
    ];
    let extra = [
        ("ARC_TEST_OVERRIDE", "from_extra"),
        ("ARC_TEST_EXTRA", "only_extra"),
    ];
    let out = run_process_with_env("sh", &args, &ctx, &extra, OutputMode::Capture, "t").unwrap();
    assert_eq!(out.stdout.as_deref(), Some("from_extra|only_extra"));
}

fn capture_sh(script: &str, timeout: Option<Duration>) -> Result<StepOutput> {
    let dir = std::env::temp_dir();
    let env = HashMap::new();
    let ctx = OpContext {
        timeout,
        ..test_ctx(&dir, &env)
    };
    let args = ["-c".to_string(), script.to_string()];
    run_process("sh", &args, &ctx, OutputMode::Capture, "t")
}

#[test]
fn a_captured_process_past_its_timeout_is_stopped_and_reported_as_timed_out() {
    let dir = tempfile::tempdir().unwrap();
    let finished = dir.path().join("finished");
    let script = format!("echo started; sleep 6; echo x > '{}'", finished.display());
    let started = std::time::Instant::now();
    match capture_sh(&script, Some(Duration::from_secs(1))) {
        Err(Error::StepTimeout { step }) => assert_eq!(step, "t"),
        other => panic!("expected StepTimeout, got {:?}", other.map(|_| ())),
    }
    assert!(started.elapsed() < Duration::from_secs(5));
    // Past when the script would have finished, had it been left running.
    std::thread::sleep(Duration::from_secs(8).saturating_sub(started.elapsed()));
    assert!(
        !finished.exists(),
        "the process ran on after its step's timeout"
    );
}

#[test]
fn a_captured_process_within_its_timeout_hands_on_its_whole_output_and_stderr() {
    // Each is more than a pipe holds, so the process cannot exit unless both are read
    // while it runs.
    let numbers: String = (1..=50_000).map(|n| format!("{n}\n")).collect();
    for timeout in [None, Some(Duration::from_secs(60))] {
        let out = capture_sh("seq 1 50000 >&2; seq 1 50000", timeout).unwrap();
        assert!(out.stdout.as_deref() == Some(numbers.as_str()));
        assert!(out.stderr == numbers);
    }
}

// Output still open at the limit is not whole, so the step does not pass with part of it.
#[test]
fn captured_output_or_stderr_held_open_past_the_timeout_is_a_timeout() {
    for script in [
        "sleep 8 2>/dev/null & echo x",
        "sleep 8 >/dev/null & echo x",
    ] {
        let started = std::time::Instant::now();
        match capture_sh(script, Some(Duration::from_secs(1))) {
            Err(Error::StepTimeout { .. }) => {}
            other => panic!(
                "{script}: expected StepTimeout, got {:?}",
                other.map(|_| ())
            ),
        }
        assert!(started.elapsed() < Duration::from_secs(6), "{script}");
    }
}

// The step allows a minute, so only the shorter timeout passed in can stop these early:
// the first while the process runs, the second while its output is held open.
#[test]
fn a_captured_process_is_stopped_at_a_timeout_shorter_than_its_steps() {
    let dir = std::env::temp_dir();
    let env = HashMap::new();
    let ctx = OpContext {
        timeout: Some(Duration::from_secs(60)),
        ..test_ctx(&dir, &env)
    };
    for script in ["exec sleep 8", "sleep 8 & echo x"] {
        let args = ["-c".to_string(), script.to_string()];
        let limit = Some(Duration::from_secs(1));
        let started = std::time::Instant::now();
        match run_process_within("sh", &args, &ctx, limit, OutputMode::Capture, "t") {
            Err(Error::StepTimeout { step }) => assert_eq!(step, "t"),
            other => panic!(
                "{script}: expected StepTimeout, got {:?}",
                other.map(|_| ())
            ),
        }
        assert!(started.elapsed() < Duration::from_secs(6), "{script}");
    }
}

// What is left of the timeout once the process exits is still allowed for its output.
#[test]
fn captured_output_that_ends_after_the_process_but_within_the_timeout_is_kept() {
    let script = "(sleep 2; echo late) & echo early";
    let out = capture_sh(script, Some(Duration::from_secs(60))).unwrap();
    assert_eq!(out.stdout.as_deref(), Some("early\nlate\n"));
}

// The process and its output share one timeout: 3 of the 4 seconds go on the process, so
// output held open for 3 more is too late, though it would fit in a timeout of its own.
#[test]
fn time_a_captured_process_took_is_not_given_again_to_its_output() {
    let script = "sleep 3; sleep 3 & echo x";
    match capture_sh(script, Some(Duration::from_secs(4))) {
        Err(Error::StepTimeout { step }) => assert_eq!(step, "t"),
        other => panic!("expected StepTimeout, got {:?}", other.map(|_| ())),
    }
}

// A process that failed says so, even when one it left running holds its output open.
#[test]
fn a_captured_process_that_fails_keeps_its_exit_code_and_stderr() {
    let started = std::time::Instant::now();
    let script = "sleep 12 & echo 'refused: bad codes' >&2; exit 3";
    match capture_sh(script, Some(Duration::from_secs(1))) {
        Err(Error::StepFailed { code, stderr, .. }) => {
            assert_eq!(code, 3);
            assert_eq!(stderr, "refused: bad codes\n");
        }
        other => panic!("expected StepFailed, got {:?}", other.map(|_| ())),
    }
    assert!(started.elapsed() < Duration::from_secs(9));
}

#[test]
fn run_process_capture_and_inherit_scrub_secrets() {
    let dir = std::env::temp_dir();
    let secret = "op-secret-value-887766";
    let env = HashMap::from([("OP_SECRET".to_string(), secret.to_string())]);
    let scrubber = crate::secrets::SecretScrubber::new(vec![secret.to_string()]);
    let step_secrets = ResolvedStepSecrets::new(std::collections::BTreeMap::from([(
        "OP_SECRET".to_string(),
        secret.to_string(),
    )]));
    let ctx = OpContext {
        dir: &dir,
        db_path: &dir,
        env: &env,
        dotenv: no_dotenv(),
        timeout: None,
        cache: None,
        packs: HashMap::new(),
        step_name: "t",
        workspace_key: None,
        source_dir: &dir,
        force: false,
        publish: false,
        no_publish: false,
        offline: false,
        assets: crate::local_assets::run_plan::AssetRunOptions::default(),
        forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
        rotated_secrets: None,
        secrets: &step_secrets,
        strip_env: no_strip_env(),
        scrubber: &scrubber,
        parent_inputs: no_parent_inputs(),
        connection: None,
    };

    // Capture success: stderr is scrubbed while structured stdout stays intact for the operator.
    let ok = run_process(
        "sh",
        &[
            "-c".to_string(),
            "printf 'out=ok'; printf 'err=%s' \"$OP_SECRET\" >&2".to_string(),
        ],
        &ctx,
        OutputMode::Capture,
        "t",
    )
    .unwrap();
    assert_eq!(ok.stdout.as_deref(), Some("out=ok"));
    assert_eq!(ok.stderr, "err=***REDACTED***");

    // Capture failure: StepFailed.stderr is scrubbed.
    match run_process(
        "sh",
        &[
            "-c".to_string(),
            "printf 'boom=%s' \"$OP_SECRET\" >&2; exit 3".to_string(),
        ],
        &ctx,
        OutputMode::Capture,
        "t",
    ) {
        Err(Error::StepFailed { code, stderr, .. }) => {
            assert_eq!(code, 3);
            assert_eq!(stderr, "boom=***REDACTED***");
        }
        other => panic!("expected StepFailed, got {:?}", other.map(|_| ())),
    }

    // Inherit failure: StepFailed.stderr is scrubbed.
    match run_process(
        "sh",
        &[
            "-c".to_string(),
            "printf 'inh=%s\\n' \"$OP_SECRET\" >&2; exit 4".to_string(),
        ],
        &ctx,
        OutputMode::Inherit,
        "t",
    ) {
        Err(Error::StepFailed { code, stderr, .. }) => {
            assert_eq!(code, 4);
            assert_eq!(stderr, "inh=***REDACTED***");
        }
        other => panic!("expected StepFailed, got {:?}", other.map(|_| ())),
    }
}

#[test]
fn a_failed_process_keeps_the_end_of_its_stderr_in_its_error() {
    let dir = std::env::temp_dir();
    let env = HashMap::new();
    let ctx = test_ctx(&dir, &env);
    let script = "for n in $(seq 1 30); do echo \"line $n\" >&2; done; echo 'refused: bad codes' >&2; exit 2";
    match run_process(
        "sh",
        &["-c".to_string(), script.to_string()],
        &ctx,
        OutputMode::Inherit,
        "t",
    ) {
        Err(Error::StepFailed { code, stderr, .. }) => {
            assert_eq!(code, 2);
            let lines: Vec<&str> = stderr.lines().collect();
            assert_eq!(
                lines.len(),
                crate::engine::FAILED_STEP_STDERR_LINES,
                "{stderr}"
            );
            assert_eq!(lines.first(), Some(&"line 12"), "{stderr}");
            assert_eq!(lines.last(), Some(&"refused: bad codes"), "{stderr}");
        }
        other => panic!("expected StepFailed, got {:?}", other.map(|_| ())),
    }
}

#[test]
fn run_process_nonzero_exit_is_retryable_stepfailed() {
    let dir = std::env::temp_dir();
    let env = HashMap::new();
    let ctx = test_ctx(&dir, &env);
    // `false` exits 1 → retryable StepFailed (the engine step-retry re-attempts).
    match run_process("false", &[], &ctx, OutputMode::Inherit, "t") {
        Err(Error::StepFailed { code, .. }) => assert_eq!(code, 1),
        other => panic!("expected StepFailed, got {:?}", other.map(|_| ())),
    }
}

#[test]
fn run_process_missing_binary_is_nonretryable_stepexecution() {
    let dir = std::env::temp_dir();
    let env = HashMap::new();
    let ctx = test_ctx(&dir, &env);
    // A missing binary is deterministic → NON-retryable StepExecution, so a 4 h
    // job is never re-attempted 3× for a typo. This is the load-bearing choice.
    match run_process(
        "arc-no-such-binary-xyz",
        &[],
        &ctx,
        OutputMode::Inherit,
        "t",
    ) {
        Err(Error::StepExecution { .. }) => {}
        other => panic!("expected StepExecution, got {:?}", other.map(|_| ())),
    }
}

#[test]
fn resolves_by_name_and_semver() {
    assert!(resolve("parquet_export").is_ok());
    assert!(resolve("parquet_export@1").is_ok());
    assert!(resolve("parquet_export@^1.0").is_ok());
    assert!(resolve("parquet_export@2").is_err()); // version not satisfied
    assert!(resolve("no_such_op").is_err()); // unknown
}
