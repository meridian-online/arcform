//! Secrets in the published record and in a step's hash.

use super::*;

#[cfg(feature = "http-fetch")]
#[test]
fn record_secrets_with_resolver_refuses_stdin_secret_in_public_record() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"name: pub_secret_test
db: p.duckdb
secrets:
  api:
    type: bearer
    env:
      token: ARC_TEST_PUB_STDIN_TOKEN
steps:
  - name: q
    sql: models/q.sql
    secrets: [api]
"#;
    setup_project(dir.path(), yaml, &[("models/q.sql", "SELECT 1;\n")]);
    let manifest = Manifest::load(dir.path()).unwrap();
    let dotenv = HashMap::new();
    let input = crate::secrets::SecretInput::from_stdin_reader(
        br#"{"ARC_TEST_PUB_STDIN_TOKEN": "stdin-only-secret-token-7777"}"#.as_slice(),
    )
    .unwrap();
    let resolver = crate::secrets::SecretResolver::new(Some(input), dotenv.clone());
    let scrubber = crate::secrets::SecretScrubber::from_run(&manifest, &dotenv, &resolver).unwrap();
    let secrets = scrubber.values();
    assert!(
        secrets.iter().any(|s| s == "stdin-only-secret-token-7777"),
        "stdin sensitive secret must enter SecretScrubber::from_run: {secrets:?}"
    );
    let leaked = serde_json::json!({
        "run": { "note": "leaked stdin-only-secret-token-7777 here" }
    });
    assert!(
        public_record(leaked.to_string().as_bytes(), dir.path(), secrets, false).is_err(),
        "public_record must refuse a record containing a stdin-supplied secret"
    );
}

#[cfg(feature = "http-fetch")]
#[test]
fn record_secrets_with_resolver_refuses_stdin_ambient_connection_secret_in_public_record() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"name: pg_ambient_stdin_test
engine: postgres
db: p.duckdb
steps:
  - name: q
    sql: models/q.sql
"#;
    setup_project(dir.path(), yaml, &[("models/q.sql", "SELECT 1;\n")]);
    let manifest = Manifest::load(dir.path()).unwrap();
    let dotenv = HashMap::new();
    let input = crate::secrets::SecretInput::from_stdin_reader(
        br#"{"PGPASSWORD": "stdin-ambient-pg-password-9999"}"#.as_slice(),
    )
    .unwrap();
    let resolver = crate::secrets::SecretResolver::new(Some(input), dotenv.clone());
    let scrubber = crate::secrets::SecretScrubber::from_run(&manifest, &dotenv, &resolver).unwrap();
    let secrets = scrubber.values();
    assert!(
        secrets
            .iter()
            .any(|s| s == "stdin-ambient-pg-password-9999"),
        "stdin-supplied ambient PGPASSWORD must enter SecretScrubber::from_run: {secrets:?}"
    );
    let leaked = serde_json::json!({
        "run": { "note": "leaked stdin-ambient-pg-password-9999 here" }
    });
    assert!(
        public_record(leaked.to_string().as_bytes(), dir.path(), secrets, false).is_err(),
        "public_record must refuse a record containing a stdin-supplied ambient connection secret"
    );
}

#[cfg(feature = "http-fetch")]
#[test]
fn the_public_record_allows_non_secret_env_slots_and_refuses_sensitive_and_notify_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"name: pub_non_secret_slot_test
db: p.duckdb
notify:
  webhook: NOTIFY_WEBHOOK_URL
  secret: NOTIFY_SIGN_SECRET
  on: [fail]
secrets:
  lake:
    type: s3
    env:
      key_id: AWS_KEY_ID
      secret: AWS_SECRET_KEY
      region: AWS_REGION
      endpoint: LAKE_ENDPOINT
steps:
  - name: q
    sql: models/q.sql
    secrets: [lake]
"#;
    setup_project(dir.path(), yaml, &[("models/q.sql", "SELECT 1;\n")]);
    let manifest = Manifest::load(dir.path()).unwrap();
    let dotenv = HashMap::new();
    let input = crate::secrets::SecretInput::from_stdin_reader(
        br#"{
                "AWS_KEY_ID": "AKIAEXAMPLEKEY8888",
                "AWS_SECRET_KEY": "wJalrXUtnFEMI-secret-8888",
                "AWS_REGION": "us-west-2",
                "LAKE_ENDPOINT": "https://lake.example/",
                "NOTIFY_WEBHOOK_URL": "https://hooks.example.test/services/secret-hook",
                "NOTIFY_SIGN_SECRET": "whsec_notify_secret_7777"
            }"#
        .as_slice(),
    )
    .unwrap();
    let resolver = crate::secrets::SecretResolver::new(Some(input), dotenv.clone());
    let scrubber = crate::secrets::SecretScrubber::from_run(&manifest, &dotenv, &resolver).unwrap();
    let secrets = scrubber.values();

    // Non-secret env slots pass public_record cleanly.
    let clean = serde_json::json!({
        "run": { "note": "region us-west-2 at https://lake.example/" }
    });
    public_record(clean.to_string().as_bytes(), dir.path(), secrets, false)
        .expect("non-secret region and endpoint must pass public_record");

    // Surviving sensitive secrets (including notify webhook and signing secret) fail closed.
    for leaked_val in [
        "AKIAEXAMPLEKEY8888",
        "wJalrXUtnFEMI-secret-8888",
        "https://hooks.example.test/services/secret-hook",
        "whsec_notify_secret_7777",
    ] {
        let leaked = serde_json::json!({ "run": { "note": format!("leak {leaked_val}") } });
        assert!(
            public_record(leaked.to_string().as_bytes(), dir.path(), secrets, false).is_err(),
            "public_record must fail closed on surviving sensitive secret {leaked_val}"
        );
    }
}

#[cfg(feature = "http-fetch")]
#[test]
fn forwarded_secret_names_scrub_undeclared_stdin_secrets_across_contract_stream_and_public_record()
{
    let dir = tempfile::tempdir().unwrap();
    let secret = "non-secret-named-forwarded-val-1234";
    setup_project(
        dir.path(),
        "\
name: fwd_child
db: build/c.duckdb
params:
  note:
    type: string
    default: none
steps:
  - name: cmd_step
    command: echo ok
",
        &[],
    );
    let input = crate::secrets::SecretInput::from_stdin_reader(
        format!(r#"{{"CUSTOM_FWD_SETTING": "{secret}"}}"#).as_bytes(),
    )
    .unwrap();
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let mut scrubber_slot = None;
    run_with_request(
        dir.path(),
        &engine,
        &state,
        RunRequest {
            force: true,
            cli_params: &[("note".to_string(), format!("carries-{secret}-inline"))],
            overrides: RunOverrides {
                forwarded_secret_names: vec!["CUSTOM_FWD_SETTING".to_string()],
                ..Default::default()
            },
            secrets_input: Some(input),
            scrubber_out: Some(&mut scrubber_slot),
            ..Default::default()
        },
    )
    .unwrap();

    let scrubber = scrubber_slot.expect("scrubber populated");
    assert!(
        scrubber.values().iter().any(|v| v == secret),
        "forwarded secret must enter child scrubber even when undeclared: {:?}",
        scrubber.values()
    );

    let calls = engine.calls.borrow();
    let cmd_env = match &calls[0] {
        MockCall::Command { env, .. } => env,
        other => panic!("expected command call, got {other:?}"),
    };
    assert!(
        !cmd_env.contains_key("CUSTOM_FWD_SETTING"),
        "unrelated command step must not receive forwarded secret in env"
    );

    let run_log = fs::read_to_string(dir.path().join("build/.arcform/runs/run-1.json")).unwrap();
    assert!(
        !run_log.contains(secret),
        "run log leaked secret:\n{run_log}"
    );
    assert!(
        run_log.contains("carries-***REDACTED***-inline"),
        "run log should redact forwarded secret:\n{run_log}"
    );

    let stream_log =
        fs::read_to_string(dir.path().join("build/.arcform/runs/run-1.jsonl")).unwrap();
    assert!(
        !stream_log.contains(secret),
        "jsonl stream leaked secret:\n{stream_log}"
    );

    let leaked = serde_json::json!({ "run": { "note": format!("leak {secret}") } });
    assert!(
        public_record(
            leaked.to_string().as_bytes(),
            dir.path(),
            scrubber.values(),
            false
        )
        .is_err(),
        "public_record must fail closed on undeclared forwarded secret"
    );
}

#[test]
fn connection_lookup_and_secret_resolver_agree_on_process_env_over_dotenv() {
    // Both `connection_lookup` (used by `inspect` / `arc connection test`) and
    // `SecretResolver::connection_env_map` (used by `arc run`) share Process env > dotenv.
    let var = "ARC_TEST_CONFLICTING_PRECEDENCE_VAR";
    struct EnvGuard(&'static str);
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: test-unique variable name not read by other tests.
            unsafe { std::env::remove_var(self.0) };
        }
    }
    // SAFETY: test-unique variable name not read by other tests.
    unsafe { std::env::set_var(var, "from-process-env") };
    let _guard = EnvGuard(var);

    let dotenv = HashMap::from([(var.to_string(), "from-dotenv".to_string())]);
    let inspect_lookup = connection_lookup(&dotenv);
    let run_lookup = crate::secrets::SecretResolver::new(None, dotenv).connection_env_map();
    assert_eq!(
        inspect_lookup.get(var).map(String::as_str),
        Some("from-process-env")
    );
    assert_eq!(
        run_lookup.get(var).map(String::as_str),
        Some("from-process-env")
    );
}

#[test]
fn config_hashes_change_when_declared_secret_names_change() {
    let cmd_plain =
        Manifest::from_yaml_str("name: h\nsteps:\n  - name: s\n    command: echo hi\n").unwrap();
    let cmd_secret_a = Manifest::from_yaml_str(
        "name: h\nsteps:\n  - name: s\n    command: echo hi\n    secrets: [TOK_A]\n",
    )
    .unwrap();
    let cmd_secret_b = Manifest::from_yaml_str(
        "name: h\nsteps:\n  - name: s\n    command: echo hi\n    secrets: [TOK_B]\n",
    )
    .unwrap();
    assert_ne!(
        command_config_hash(&cmd_plain.top_level_steps()[0]),
        command_config_hash(&cmd_secret_a.top_level_steps()[0])
    );
    assert_ne!(
        command_config_hash(&cmd_secret_a.top_level_steps()[0]),
        command_config_hash(&cmd_secret_b.top_level_steps()[0])
    );

    let sha = "0".repeat(64);
    let uv_plain = Manifest::from_yaml_str(&format!(
        "name: h\nsteps:\n  - name: s\n    op: uv@1\n    with:\n      script: run.py\n      sha256: {sha}\n      reads: [in.csv]\n      produces: [out.csv]\n"
    ))
    .unwrap();
    let uv_secret = Manifest::from_yaml_str(&format!(
        "name: h\nsteps:\n  - name: s\n    op: uv@1\n    secrets: [TOK_A]\n    with:\n      script: run.py\n      sha256: {sha}\n      reads: [in.csv]\n      produces: [out.csv]\n"
    ))
    .unwrap();
    assert_ne!(
        op_config_hash(&uv_plain.top_level_steps()[0], Path::new(".")),
        op_config_hash(&uv_secret.top_level_steps()[0], Path::new("."))
    );

    let sql_plain =
        Manifest::from_yaml_str("name: h\nsteps:\n  - name: s\n    sql: models/s.sql\n").unwrap();
    let sql_secret_a = Manifest::from_yaml_str(
        "name: h\nsecrets:\n  api:\n    type: bearer\n    env:\n      token: TOK_A\nsteps:\n  - name: s\n    sql: models/s.sql\n    secrets: [api]\n",
    )
    .unwrap();
    let sql_secret_b = Manifest::from_yaml_str(
        "name: h\nsecrets:\n  api:\n    type: bearer\n    env:\n      token: TOK_B\nsteps:\n  - name: s\n    sql: models/s.sql\n    secrets: [api]\n",
    )
    .unwrap();
    assert_ne!(
        sql_config_hash(
            &sql_plain,
            &sql_plain.top_level_steps()[0],
            b"SELECT 1;",
            None,
            &[]
        ),
        sql_config_hash(
            &sql_secret_a,
            &sql_secret_a.top_level_steps()[0],
            b"SELECT 1;",
            None,
            &[]
        )
    );
    assert_ne!(
        sql_config_hash(
            &sql_secret_a,
            &sql_secret_a.top_level_steps()[0],
            b"SELECT 1;",
            None,
            &[]
        ),
        sql_config_hash(
            &sql_secret_b,
            &sql_secret_b.top_level_steps()[0],
            b"SELECT 1;",
            None,
            &[]
        )
    );
}

#[cfg(feature = "http-fetch")]
#[test]
fn public_record_rejects_path_safe_encoded_secret_from_scrubber() {
    let secret = "super-secret/token+998877";
    let encoded = crate::block::path_safe(secret);
    assert_eq!(encoded, "super-secret%2Ftoken+998877");
    let scrubber = crate::secrets::SecretScrubber::new(vec![secret.to_string()]);
    let dir = tempfile::tempdir().unwrap();
    let leaked = serde_json::json!({
        "run": { "note": format!("could not remove build/{encoded}.csv") }
    });
    assert!(
        public_record(
            leaked.to_string().as_bytes(),
            dir.path(),
            scrubber.values(),
            false,
        )
        .is_err(),
        "public_record must fail closed on unredacted path_safe-encoded secret"
    );
}
