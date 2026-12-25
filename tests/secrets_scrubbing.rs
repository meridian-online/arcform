//! End-to-end integration tests through the real `arc` binary for central secret
//! scrubbing across command stdout/stderr, local `build/.arcform/runs/<run_id>.json`,
//! CLI diagnostics, non-secret env slots, `notify:` secrets, and secret-bearing
//! step preconditions.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

#[allow(dead_code)]
use crate::common;
use common::strip_ansi;

/// Environment variables used by tests here, cleared before every spawn so ambient shell
/// state cannot leak into assertions.
const TEST_ENV_VARS: &[&str] = &[
    "MY_TOKEN",
    "SECRET_LONG",
    "SECRET_SHORT",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_REGION",
    "LAKE_ENDPOINT",
    "NOTIFY_HOOK_URL",
    "NOTIFY_SIGN_KEY",
    "STEP_A_TOKEN",
    "STEP_B_TOKEN",
    "ARC_TEST_ERROR_FILE",
    "ARC_TARGET",
    "ARC_PUBLISH",
    "ARC_DUCKDB_BIN",
    "PGPASSWORD",
    "CHILD_API_TOKEN",
    "CHILD_FORWARDED_VALUE",
];

fn run_arc(
    dir: &Path,
    args: &[&str],
    env: &[(&str, &str)],
    stdin_bytes: Option<&[u8]>,
) -> (Option<i32>, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
    cmd.current_dir(dir)
        .env("ARCFORM_DB_DIR", dir.join(".arc-db"))
        .args(args);
    for var in TEST_ENV_VARS {
        cmd.env_remove(var);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("spawn arc");
    if let Some(bytes) = stdin_bytes {
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin.write_all(bytes).expect("write secrets stdin");
        drop(stdin);
    }
    let out = child.wait_with_output().expect("wait arc");
    (
        out.status.code(),
        strip_ansi(&String::from_utf8_lossy(&out.stdout)),
        strip_ansi(&String::from_utf8_lossy(&out.stderr)),
    )
}

fn read_all_run_logs(dir: &Path) -> Vec<(String, String)> {
    let runs_dir = dir.join("build/.arcform/runs");
    let Ok(entries) = std::fs::read_dir(&runs_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "json") {
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let text = std::fs::read_to_string(&path).expect("read run log");
            out.push((name, text));
        }
    }
    out
}

#[test]
fn scrubs_command_stdout_stderr_and_local_run_json() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    let secret = "super-secret-token-value-987654";

    std::fs::create_dir_all(p.join("build")).unwrap();
    std::fs::write(
        p.join("arcform.yaml"),
        r#"name: scrub_cmd_test
db: build/scrub.duckdb
params:
  note:
    type: string
    default: "placeholder"
steps:
  - name: leak_and_fail
    command: |
      printf 'STDOUT_LEAK=%s\n' "$MY_TOKEN"
      printf 'STDERR_LEAK=%s\n' "$MY_TOKEN" >&2
      exit 1
    secrets: [MY_TOKEN]
"#,
    )
    .unwrap();

    let error_file = p.join("build/arc-error.txt");
    let (code, stdout, stderr) = run_arc(
        p,
        &[
            "run",
            "--force",
            "--secrets-stdin",
            "--param",
            &format!("note=carries-{secret}-inline"),
        ],
        &[("ARC_TEST_ERROR_FILE", error_file.to_str().unwrap())],
        Some(format!(r#"{{"MY_TOKEN": "{secret}"}}"#).as_bytes()),
    );

    assert_eq!(
        code,
        Some(2),
        "failing command step should exit 2:\n{stderr}"
    );
    assert!(!stdout.contains(secret), "stdout leaked secret:\n{stdout}");
    assert!(!stderr.contains(secret), "stderr leaked secret:\n{stderr}");
    assert!(
        stdout.contains("STDOUT_LEAK=***REDACTED***"),
        "stdout should contain redacted placeholder:\n{stdout}"
    );
    assert!(
        stderr.contains("STDERR_LEAK=***REDACTED***"),
        "stderr and StepFailed diagnostic should contain redacted placeholder:\n{stderr}"
    );

    let err_file_text = std::fs::read_to_string(&error_file).expect("read error file");
    assert!(
        !err_file_text.contains(secret),
        "ARC_ERROR_FILE leaked secret:\n{err_file_text}"
    );
    assert!(
        err_file_text.contains("***REDACTED***"),
        "ARC_ERROR_FILE should hold redacted stderr:\n{err_file_text}"
    );

    let run_logs = read_all_run_logs(p);
    assert!(
        !run_logs.is_empty(),
        "expected a local run log in build/.arcform/runs/"
    );
    for (name, text) in &run_logs {
        assert!(
            !text.contains(secret),
            "local run log {name} leaked secret:\n{text}"
        );
        assert!(
            text.contains("***REDACTED***"),
            "local run log {name} should replace secret with ***REDACTED***:\n{text}"
        );
    }
}

#[test]
fn scrubs_overlapping_secrets_longest_first() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    let secret_long = "abc123456789";
    let secret_short = "abc12345";

    std::fs::create_dir_all(p.join("build")).unwrap();
    std::fs::write(
        p.join("arcform.yaml"),
        r#"name: overlap_scrub_test
db: build/overlap.duckdb
steps:
  - name: emit_both
    command: |
      printf 'LONG=[%s] SHORT=[%s]\n' "$SECRET_LONG" "$SECRET_SHORT"
      printf 'ERR_LONG=[%s] ERR_SHORT=[%s]\n' "$SECRET_LONG" "$SECRET_SHORT" >&2
    secrets: [SECRET_LONG, SECRET_SHORT]
"#,
    )
    .unwrap();

    let payload =
        format!(r#"{{"SECRET_LONG": "{secret_long}", "SECRET_SHORT": "{secret_short}"}}"#);
    let (code, stdout, stderr) = run_arc(
        p,
        &["run", "--force", "--secrets-stdin"],
        &[],
        Some(payload.as_bytes()),
    );

    assert_eq!(code, Some(0), "command failed:\n{stdout}\n{stderr}");
    assert!(
        stdout.contains("LONG=[***REDACTED***] SHORT=[***REDACTED***]"),
        "stdout must scrub longest secret whole without trailing '6789':\n{stdout}"
    );
    assert!(
        stderr.contains("ERR_LONG=[***REDACTED***] ERR_SHORT=[***REDACTED***]"),
        "stderr must scrub longest secret whole without trailing '6789':\n{stderr}"
    );
    assert!(
        !stdout.contains("6789") && !stderr.contains("6789"),
        "trailing suffix '6789' from partial short-secret match leaked:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[test]
fn non_secret_env_slots_are_not_scrubbed_and_pass_public_record() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();

    std::fs::create_dir_all(p.join("build")).unwrap();
    std::fs::create_dir_all(p.join("models")).unwrap();
    std::fs::write(p.join("models/q.sql"), "SELECT 1 AS ok;\n").unwrap();
    std::fs::write(
        p.join("arcform.yaml"),
        r#"name: non_secret_slot_test
db: build/non_secret.duckdb
dotenv: [.env]
params:
  region_echo:
    type: string
    default: "us-west-2"
  endpoint_echo:
    type: string
    default: "https://lake.example/"
secrets:
  bucket:
    type: s3
    env:
      key_id: AWS_ACCESS_KEY_ID
      secret: AWS_SECRET_ACCESS_KEY
      region: AWS_REGION
      endpoint: LAKE_ENDPOINT
steps:
  - name: report_values
    command: |
      printf 'REGION=us-west-2 ENDPOINT=https://lake.example/ KEY=%s\n' "$AWS_SECRET_ACCESS_KEY"
      printf 'ERR_REGION=us-west-2 ERR_ENDPOINT=https://lake.example/ ERR_KEY=%s\n' "$AWS_SECRET_ACCESS_KEY" >&2
    secrets: [AWS_SECRET_ACCESS_KEY]
"#,
    )
    .unwrap();
    std::fs::write(
        p.join(".env"),
        "AWS_ACCESS_KEY_ID=AKIAEXAMPLEKEY9999\n\
         AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI-secret-key-9999\n\
         AWS_REGION=us-west-2\n\
         LAKE_ENDPOINT=https://lake.example/\n",
    )
    .unwrap();

    let (code, stdout, stderr) = run_arc(p, &["run", "--force"], &[], None);
    assert_eq!(code, Some(0), "run failed:\n{stdout}\n{stderr}");

    // Non-secret env slots stay intact in stdout, stderr, and local run.json.
    assert!(
        stdout.contains("REGION=us-west-2 ENDPOINT=https://lake.example/ KEY=***REDACTED***"),
        "non-secret region/endpoint must remain intact while secret key is redacted:\n{stdout}"
    );
    assert!(
        stderr.contains(
            "ERR_REGION=us-west-2 ERR_ENDPOINT=https://lake.example/ ERR_KEY=***REDACTED***"
        ),
        "non-secret region/endpoint must remain intact on stderr:\n{stderr}"
    );
    assert!(!stdout.contains("wJalrXUtnFEMI-secret-key-9999"));
    assert!(!stderr.contains("wJalrXUtnFEMI-secret-key-9999"));

    let run_logs = read_all_run_logs(p);
    assert!(!run_logs.is_empty());
    for (name, text) in &run_logs {
        assert!(
            text.contains("us-west-2") && text.contains("https://lake.example/"),
            "local run log {name} must keep non-secret region/endpoint intact:\n{text}"
        );
        assert!(
            !text.contains("wJalrXUtnFEMI-secret-key-9999") && !text.contains("AKIAEXAMPLEKEY9999"),
            "local run log {name} must not leak sensitive keys:\n{text}"
        );
    }
}

#[test]
fn notify_webhook_and_secret_enter_central_scrubber() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    let webhook = "https://hooks.example.test/services/T0000/B0000/secret-path-xyz";
    let signing_secret = "whsec_super_signing_secret_4242";

    std::fs::create_dir_all(p.join("build")).unwrap();
    // Neither notify variable is declared in `step.secrets`: they enter SecretScrubber
    // purely from top-level `notify:`.
    std::fs::write(
        p.join("arcform.yaml"),
        r#"name: notify_scrub_test
db: build/notify.duckdb
notify:
  webhook: NOTIFY_HOOK_URL
  secret: NOTIFY_SIGN_KEY
  on: [pass]
params:
  leaked_param:
    type: string
    default: "none"
steps:
  - name: emit_leaked_param
    command: |
      printf 'OUT=%s\n' "$ARC_PARAM_LEAKED_PARAM"
      printf 'ERR=%s\n' "$ARC_PARAM_LEAKED_PARAM" >&2
      exit 1
"#,
    )
    .unwrap();

    let payload =
        format!(r#"{{"NOTIFY_HOOK_URL": "{webhook}", "NOTIFY_SIGN_KEY": "{signing_secret}"}}"#);
    let (code, stdout, stderr) = run_arc(
        p,
        &[
            "run",
            "--force",
            "--secrets-stdin",
            "--param",
            &format!("leaked_param={webhook}|{signing_secret}"),
        ],
        &[],
        Some(payload.as_bytes()),
    );

    assert_eq!(
        code,
        Some(2),
        "failing step should exit 2:\n{stdout}\n{stderr}"
    );
    assert!(
        stdout.contains("OUT=***REDACTED***|***REDACTED***"),
        "notify webhook and secret must be scrubbed in stdout even when absent from step.secrets:\n{stdout}"
    );
    assert!(
        stderr.contains("ERR=***REDACTED***|***REDACTED***"),
        "notify webhook and secret must be scrubbed in stderr even when absent from step.secrets:\n{stderr}"
    );
    assert!(!stdout.contains(webhook) && !stdout.contains(signing_secret));
    assert!(!stderr.contains(webhook) && !stderr.contains(signing_secret));

    let run_logs = read_all_run_logs(p);
    assert!(!run_logs.is_empty());
    for (name, text) in &run_logs {
        assert!(
            !text.contains(webhook) && !text.contains(signing_secret),
            "local run log {name} leaked notify webhook or signing secret:\n{text}"
        );
        assert!(
            text.contains("***REDACTED***"),
            "local run log {name} should replace notify secrets with ***REDACTED***:\n{text}"
        );
    }
}

#[test]
fn command_precondition_and_tool_stamp_receive_own_secrets_and_strip_others() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();

    std::fs::create_dir_all(p.join("build")).unwrap();
    // Create a small executable tool whose version probe checks env isolation:
    // it requires STEP_A_TOKEN to be set and STEP_B_TOKEN to be absent.
    let probe = p.join("probe-tool.sh");
    std::fs::write(
        &probe,
        "#!/bin/sh\n\
         if [ -z \"$STEP_A_TOKEN\" ]; then echo 'missing STEP_A_TOKEN' >&2; exit 1; fi\n\
         if [ -n \"$STEP_B_TOKEN\" ]; then echo 'leaked STEP_B_TOKEN' >&2; exit 1; fi\n\
         echo 'probe-v1'\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    std::fs::write(
        p.join("arcform.yaml"),
        r#"name: precondition_secret_test
db: build/prec_sec.duckdb
steps:
  - name: step_a
    command: |
      printf 'ran\n' >> build/runs.log
      printf 'ok' > build/a.txt
    secrets: [STEP_A_TOKEN]
    produces: [build/a.txt]
    preconditions:
      - command: 'test "$STEP_A_TOKEN" = "token-for-step-a-only" && test -z "$STEP_B_TOKEN"'
      - tool:
          path: probe-tool.sh
          version: '"$ARC_TOOL"'
  - name: step_b
    command: 'printf "b" > build/b.txt'
    secrets: [STEP_B_TOKEN]
    produces: [build/b.txt]
"#,
    )
    .unwrap();

    let env = [
        ("STEP_A_TOKEN", "token-for-step-a-only"),
        ("STEP_B_TOKEN", "token-for-step-b-only"),
    ];

    // Run 1: cold — step_a runs and records tool stamp with STEP_A_TOKEN present and STEP_B_TOKEN stripped.
    let (code, stdout, stderr) = run_arc(p, &["run"], &env, None);
    assert_eq!(code, Some(0), "run 1 failed:\n{stdout}\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(p.join("build/runs.log"))
            .unwrap()
            .lines()
            .count(),
        1,
        "step_a must run once on cold run"
    );

    // Run 2: warm — both preconditions evaluate with STEP_A_TOKEN present and STEP_B_TOKEN stripped,
    // so step_a skips cleanly instead of re-running.
    let (code, stdout, stderr) = run_arc(p, &["run"], &env, None);
    assert_eq!(code, Some(0), "run 2 failed:\n{stdout}\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(p.join("build/runs.log"))
            .unwrap()
            .lines()
            .count(),
        1,
        "step_a should skip on run 2 when its secret-bearing preconditions pass:\n{stdout}\n{stderr}"
    );
}

#[test]
fn scrubs_check_error_and_sample_in_local_run_json() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    let secret = "check-secret-value-556677";

    std::fs::create_dir_all(p.join("build")).unwrap();
    std::fs::create_dir_all(p.join("checks")).unwrap();
    // Query fails with a cast error quoting the secret value read from the parameter.
    std::fs::write(
        p.join("checks/broken_check.sql"),
        "SELECT CAST(getenv('ARC_PARAM_LEAK') AS INTEGER) AS bad;\n",
    )
    .unwrap();
    std::fs::write(
        p.join("arcform.yaml"),
        r#"name: check_scrub_test
db: build/check_scrub.duckdb
params:
  leak:
    type: string
    default: "none"
secrets:
  api:
    type: bearer
    env:
      token: MY_TOKEN
steps:
  - name: broken_check
    check: checks/broken_check.sql
    risk: "check failure must not leak secret"
    secrets: [api]
"#,
    )
    .unwrap();

    let (code, stdout, stderr) = run_arc(
        p,
        &[
            "run",
            "--force",
            "--secrets-stdin",
            "--param",
            &format!("leak={secret}"),
        ],
        &[],
        Some(format!(r#"{{"MY_TOKEN": "{secret}"}}"#).as_bytes()),
    );

    assert_eq!(code, Some(2), "failing check should exit 2:\n{stderr}");
    assert!(!stdout.contains(secret), "stdout leaked secret:\n{stdout}");
    assert!(!stderr.contains(secret), "stderr leaked secret:\n{stderr}");

    let run_logs = read_all_run_logs(p);
    assert!(!run_logs.is_empty(), "expected local run log");
    for (name, text) in &run_logs {
        assert!(
            !text.contains(secret),
            "local run log {name} leaked secret in check error:\n{text}"
        );
        let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
        let check_err = parsed["steps"][0]["check"]["error"]
            .as_str()
            .unwrap_or_default();
        assert!(
            !check_err.contains(secret),
            "check.error leaked secret: {check_err}"
        );
    }
}

#[test]
fn captured_step_output_passes_verbatim_to_downstream_param() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    let auth_url = "https://auth.example.com/oauth";

    std::fs::create_dir_all(p.join("build")).unwrap();
    // `AUTH_URL` in `.env` matches `is_secret_key` ("auth"), so it enters SecretScrubber.
    // Capturing a step's stdout for `output: endpoint` must hand the raw value to downstream
    // `$ARC_PARAM_ENDPOINT` without substituting `***REDACTED***`, while printing it to
    // stdout/stderr is still scrubbed.
    std::fs::write(p.join(".env"), format!("AUTH_URL={auth_url}\n")).unwrap();
    std::fs::write(
        p.join("arcform.yaml"),
        format!(
            r#"name: capture_output_verbatim_test
db: build/capture.duckdb
dotenv: [.env]
steps:
  - name: produce_param
    command: "printf '%s' '{auth_url}'"
    output: endpoint
  - name: consume_param
    command: |
      printf '%s' "$ARC_PARAM_ENDPOINT" > build/received.txt
      printf 'PRINTED=%s\n' "$ARC_PARAM_ENDPOINT"
    produces: [build/received.txt]
"#
        ),
    )
    .unwrap();

    let (code, stdout, stderr) = run_arc(p, &["run", "--force"], &[], None);
    assert_eq!(code, Some(0), "run failed:\n{stdout}\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(p.join("build/received.txt")).unwrap(),
        auth_url,
        "captured step output must reach downstream ARC_PARAM_ verbatim"
    );
    assert!(
        stdout.contains("PRINTED=***REDACTED***"),
        "terminal stdout from downstream step must still be scrubbed:\n{stdout}"
    );
    assert!(!stdout.contains(auth_url));
}

#[test]
fn scrubs_sql_step_stdout_carrying_secret() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    let secret = "sql-stdout-secret-value-445566";

    std::fs::create_dir_all(p.join("build")).unwrap();
    std::fs::create_dir_all(p.join("models")).unwrap();
    std::fs::write(
        p.join("models/echo_param.sql"),
        "SELECT getenv('ARC_PARAM_LEAK') AS leaked;\n",
    )
    .unwrap();
    std::fs::write(
        p.join("arcform.yaml"),
        r#"name: sql_stdout_scrub_test
db: build/sql_scrub.duckdb
params:
  leak:
    type: string
    default: "none"
notify:
  webhook: NOTIFY_HOOK_URL
  on: [fail]
steps:
  - name: echo_param
    sql: models/echo_param.sql
"#,
    )
    .unwrap();

    let (code, stdout, stderr) = run_arc(
        p,
        &[
            "run",
            "--force",
            "--secrets-stdin",
            "--param",
            &format!("leak={secret}"),
        ],
        &[],
        Some(format!(r#"{{"NOTIFY_HOOK_URL": "{secret}"}}"#).as_bytes()),
    );

    assert_eq!(code, Some(0), "SQL step failed:\n{stdout}\n{stderr}");
    assert!(
        !stdout.contains(secret),
        "SQL step stdout leaked secret:\n{stdout}"
    );
    assert!(
        !stderr.contains(secret),
        "SQL step stderr leaked secret:\n{stderr}"
    );
    assert!(
        stdout.contains("***REDACTED***"),
        "SQL step stdout should contain redacted placeholder:\n{stdout}"
    );
}

#[test]
fn postgres_connection_with_pgpassword_postgres_keeps_run_log_readable() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();

    std::fs::create_dir_all(p.join("build")).unwrap();
    std::fs::write(p.join(".env"), "PGPASSWORD=postgres\n").unwrap();
    std::fs::write(
        p.join("arcform.yaml"),
        r#"name: postgres_protocol
db: build/postgres.duckdb
dotenv: [.env]
params:
  note:
    type: string
    default: "none"
connections:
  pg:
    type: postgres
    host: 127.0.0.1
    port: 5432
    database: postgres
steps:
  - name: postgres_step
    command: printf 'ok\n'
"#,
    )
    .unwrap();

    let (code, stdout, stderr) = run_arc(
        p,
        &["run", "--force", "--param", "note=leaked-postgres-secret"],
        &[],
        None,
    );
    assert_eq!(code, Some(0), "run failed:\n{stdout}\n{stderr}");

    let run_logs = read_all_run_logs(p);
    assert_eq!(run_logs.len(), 1, "expected one local run log");
    let (_, text) = &run_logs[0];
    let parsed: serde_json::Value = serde_json::from_str(text).expect("run log must be valid JSON");
    assert_eq!(
        parsed["run"]["engine"]["connections"][0]["type"], "postgres",
        "ConnectionType enum must stay intact:\n{text}"
    );
    assert_eq!(
        parsed["run"]["engine"]["connections"][0]["database"], "postgres",
        "connection database identifier must stay intact:\n{text}"
    );
    assert_eq!(parsed["run"]["protocol"]["name"], "postgres_protocol");
    assert_eq!(parsed["steps"][0]["name"], "postgres_step");
    assert_eq!(
        parsed["run"]["params"][0]["value"], "leaked-***REDACTED***-secret",
        "free-text param value must still scrub the secret:\n{text}"
    );

    // `arc runs show` deserialises the local run log through `load_contract` -> `Contract`.
    let (show_code, show_stdout, show_stderr) = run_arc(p, &["runs", "show"], &[], None);
    assert_eq!(
        show_code,
        Some(0),
        "arc runs show must deserialise the scrubbed run log cleanly:\n{show_stdout}\n{show_stderr}"
    );
}

#[test]
fn run_protocol_forwards_stdin_secrets_reports_secrets_check_and_scrubs_child_checks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let child = root.join("child");
    let parent = root.join("parent");
    let secret = "subflow-forwarded-secret-778899";

    std::fs::create_dir_all(child.join("checks")).unwrap();
    std::fs::create_dir_all(parent.join("build")).unwrap();

    // Child does not declare CHILD_API_TOKEN in its own manifest; an unrelated command step
    // must not inherit it in its process environment, and child's own run log / .jsonl stream
    // must still scrub the forwarded value via --forwarded-secret.
    std::fs::write(
        child.join("arcform.yaml"),
        r#"name: child_secret_check
params:
  leak:
    type: string
    default: none
steps:
  - name: check_clean_env
    command: |
      printf '%s' "${CHILD_API_TOKEN:-unset}" > build/env_seen.txt
    produces: [build/env_seen.txt]
  - name: warn_with_secret
    check: checks/warn_secret.sql
    risk: "warn row leaked secret"
    severity: warn
  - name: fail_with_secret
    check: checks/fail_secret.sql
    risk: "cast failure leaked secret"
"#,
    )
    .unwrap();
    std::fs::write(
        child.join("checks/warn_secret.sql"),
        "SELECT getenv('ARC_PARAM_LEAK') AS tok;\n",
    )
    .unwrap();
    std::fs::write(
        child.join("checks/fail_secret.sql"),
        "SELECT CAST(getenv('ARC_PARAM_LEAK') AS INTEGER) AS bad;\n",
    )
    .unwrap();

    std::fs::write(
        parent.join("arcform.yaml"),
        format!(
            r#"name: parent_subflow_scrub
db: build/parent.duckdb
steps:
  - name: call_child
    op: run_protocol@1
    with:
      protocol: ../child
      params:
        leak: {secret}
      secrets: [CHILD_API_TOKEN]
"#
        ),
    )
    .unwrap();

    // 1. `arc secrets check --json` reports `with.secrets` as required + sensitive on call_child.
    let (check_code, check_stdout, check_stderr) =
        run_arc(&parent, &["secrets", "check", "--json"], &[], None);
    assert_eq!(
        check_code,
        Some(1),
        "missing CHILD_API_TOKEN should exit 1 in secrets check:\n{check_stdout}\n{check_stderr}"
    );
    let check_json: serde_json::Value =
        serde_json::from_str(&check_stdout).expect("secrets check JSON");
    assert_eq!(
        check_json["missing_required"],
        serde_json::json!(["CHILD_API_TOKEN"])
    );
    let entry = check_json["secrets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["env_var"] == "CHILD_API_TOKEN")
        .expect("CHILD_API_TOKEN listed by secrets check");
    assert_eq!(entry["required"], true);
    assert_eq!(entry["sensitive"], true);
    assert_eq!(entry["consumers"][0]["where"], "step:call_child");
    assert_eq!(entry["consumers"][0]["slot"], "CHILD_API_TOKEN");

    // 2. Supply CHILD_API_TOKEN only via --secrets-stdin; child fails check and leaks value in
    //    both warn sample and error check message, which must be scrubbed everywhere on BOTH child and parent.
    let (code, stdout, stderr) = run_arc(
        &parent,
        &["run", "--secrets-stdin"],
        &[],
        Some(format!(r#"{{"CHILD_API_TOKEN": "{secret}"}}"#).as_bytes()),
    );
    assert_eq!(
        code,
        Some(2),
        "failing child check should exit 2:\n{stdout}\n{stderr}"
    );
    assert!(!stdout.contains(secret), "stdout leaked secret:\n{stdout}");
    assert!(!stderr.contains(secret), "stderr leaked secret:\n{stderr}");
    assert!(
        stdout.contains("***REDACTED***"),
        "Checks output should show ***REDACTED*** in bubbled warn sample / error:\n{stdout}"
    );
    assert!(
        stderr.contains("***REDACTED***"),
        "ChildRunFailed diagnostic stderr should hold ***REDACTED***:\n{stderr}"
    );

    let run_logs = read_all_run_logs(&parent);
    assert_eq!(run_logs.len(), 1, "expected one parent run log");
    let (_, log_text) = &run_logs[0];
    assert!(
        !log_text.contains(secret),
        "parent local run log leaked secret:\n{log_text}"
    );
    assert!(
        log_text.contains("***REDACTED***"),
        "parent local run log should hold ***REDACTED*** in child_run.flagged_checks:\n{log_text}"
    );
    let parsed: serde_json::Value = serde_json::from_str(log_text).unwrap();
    let flagged = parsed["steps"][0]["child_run"]["flagged_checks"]
        .as_array()
        .expect("flagged_checks array");
    assert_eq!(flagged.len(), 2, "{parsed}");
    assert_eq!(flagged[0]["sample"][0][0], "***REDACTED***");
    assert!(
        flagged[1]["error"]
            .as_str()
            .is_some_and(|e| e.contains("***REDACTED***") && !e.contains(secret)),
        "flagged_checks[1].error must scrub secret:\n{}",
        flagged[1]
    );

    // 3. Inspect child's isolated work/ directory: unrelated command step saw unset,
    //    and child's own run log and .jsonl stream hold ZERO occurrences of secret.
    let child_rel_log = parsed["steps"][0]["child_run"]["log_path"]
        .as_str()
        .expect("child_run.log_path");
    let child_log_path = parent.join(child_rel_log);
    let child_work = child_log_path
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .expect("work dir ancestor");
    assert_eq!(
        std::fs::read_to_string(child_work.join("build/env_seen.txt")).unwrap(),
        "unset",
        "unrelated command step in child must not inherit forwarded secret in env"
    );
    let child_log_text = std::fs::read_to_string(&child_log_path).unwrap();
    assert!(
        !child_log_text.contains(secret),
        "child run log leaked forwarded secret:\n{child_log_text}"
    );
    assert!(
        child_log_text.contains("***REDACTED***"),
        "child run log should redact undeclared forwarded secret:\n{child_log_text}"
    );
    let child_parsed: serde_json::Value = serde_json::from_str(&child_log_text).unwrap();
    assert_eq!(child_parsed["run"]["params"][0]["value"], "***REDACTED***");
    assert_eq!(
        child_parsed["steps"][1]["check"]["sample"][0][0],
        "***REDACTED***"
    );
    assert!(
        child_parsed["steps"][2]["check"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("***REDACTED***") && !e.contains(secret)),
        "child check error must redact forwarded secret:\n{child_parsed}"
    );
    let child_jsonl_text = std::fs::read_to_string(child_log_path.with_extension("jsonl")).unwrap();
    assert!(
        !child_jsonl_text.contains(secret),
        "child .jsonl stream leaked forwarded secret:\n{child_jsonl_text}"
    );
}

#[test]
fn run_protocol_scrubs_non_secret_named_forwarded_secret_in_child_and_parent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let child = root.join("child_non_secret_name");
    let parent = root.join("parent_non_secret_name");
    let secret = "undeclared-non-secret-key-val-334455";

    std::fs::create_dir_all(child.join("checks")).unwrap();
    std::fs::create_dir_all(parent.join("build")).unwrap();

    std::fs::write(
        child.join("arcform.yaml"),
        r#"name: child_non_secret_name
params:
  note:
    type: string
    default: none
steps:
  - name: check_env
    command: "printf '%s' \"${CHILD_FORWARDED_VALUE:-unset}\" > build/env_seen.txt"
    produces: [build/env_seen.txt]
  - name: warn_note
    check: checks/warn_note.sql
    risk: "warn leaked forwarded value"
    severity: warn
"#,
    )
    .unwrap();
    std::fs::write(
        child.join("checks/warn_note.sql"),
        "SELECT getenv('ARC_PARAM_NOTE') AS note;\n",
    )
    .unwrap();

    std::fs::write(
        parent.join("arcform.yaml"),
        format!(
            r#"name: parent_non_secret_name
db: build/parent.duckdb
steps:
  - name: call_child
    op: run_protocol@1
    with:
      protocol: ../child_non_secret_name
      params:
        note: {secret}
      secrets: [CHILD_FORWARDED_VALUE]
"#
        ),
    )
    .unwrap();

    let (code, stdout, stderr) = run_arc(
        &parent,
        &["run", "--secrets-stdin"],
        &[],
        Some(format!(r#"{{"CHILD_FORWARDED_VALUE": "{secret}"}}"#).as_bytes()),
    );
    assert_eq!(code, Some(0), "run failed:\n{stdout}\n{stderr}");
    assert!(!stdout.contains(secret), "stdout leaked:\n{stdout}");
    assert!(!stderr.contains(secret), "stderr leaked:\n{stderr}");

    let parent_logs = read_all_run_logs(&parent);
    assert_eq!(parent_logs.len(), 1);
    let (_, parent_log_text) = &parent_logs[0];
    assert!(!parent_log_text.contains(secret), "{parent_log_text}");
    let parsed: serde_json::Value = serde_json::from_str(parent_log_text).unwrap();
    let child_log_path = parent.join(
        parsed["steps"][0]["child_run"]["log_path"]
            .as_str()
            .unwrap(),
    );
    let child_work = child_log_path
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(child_work.join("build/env_seen.txt")).unwrap(),
        "unset"
    );
    let child_log_text = std::fs::read_to_string(&child_log_path).unwrap();
    assert!(
        !child_log_text.contains(secret),
        "child run log leaked non-secret-named forwarded secret:\n{child_log_text}"
    );
    assert!(
        child_log_text.contains("***REDACTED***"),
        "child run log must redact non-secret-named forwarded secret:\n{child_log_text}"
    );
    let child_jsonl_text = std::fs::read_to_string(child_log_path.with_extension("jsonl")).unwrap();
    assert!(!child_jsonl_text.contains(secret), "{child_jsonl_text}");
}

#[test]
fn early_cli_failure_scrubs_forwarded_stdin_secret_in_stderr() {
    let tmp = tempfile::tempdir().unwrap();
    let secret = "early_forwarded_val_55443322";
    let missing_dir = tmp.path().join(format!("missing_{secret}"));
    let missing_dir_str = missing_dir.to_string_lossy().into_owned();
    let (code, _stdout, stderr) = run_arc(
        tmp.path(),
        &[
            "run",
            "--dir",
            &missing_dir_str,
            "--secrets-stdin",
            "--forwarded-secret",
            "CUSTOM_HANDLE",
        ],
        &[],
        Some(format!(r#"{{"CUSTOM_HANDLE": "{secret}"}}"#).as_bytes()),
    );
    assert_ne!(code, Some(0), "expected failure on missing dir");
    assert!(
        !stderr.contains(secret),
        "early CLI error leaked forwarded stdin secret:\n{stderr}"
    );
    assert!(
        stderr.contains("***REDACTED***"),
        "early CLI error must redact forwarded stdin secret:\n{stderr}"
    );
}
