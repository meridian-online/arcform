//! End-to-end integration tests through the real `arc` binary for local secrets resolution,
//! `--secrets-stdin` / `--secrets-file`, per-step child-process isolation, `0600` DuckDB
//! secret prelude execution, and `arc secrets check`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[allow(dead_code)]
use crate::common;
use common::strip_ansi;

/// Environment variables used by tests here, cleared before every spawn so ambient shell
/// state cannot leak into assertions.
const TEST_ENV_VARS: &[&str] = &[
    "ARC_TEST_PREC_SECRET",
    "ARC_TEST_EMPTY_SECRET",
    "ARC_TEST_FILE_SECRET",
    "ARC_TEST_DOTENV_SECRET",
    "ARC_TEST_STEP1_SECRET",
    "ARC_TEST_STEP2_SECRET",
    "ARC_TEST_SECRET_A",
    "ARC_TEST_SECRET_B",
    "ARC_TEST_HTTP_TOKEN",
    "ARC_TEST_S3_KEY",
    "ARC_TEST_S3_SECRET",
    "ARC_TEST_HOOK_SECRET",
    "ARC_TARGET",
    "ARC_PUBLISH",
    "ARC_DUCKDB_BIN",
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

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .expect("set file permissions");
}

fn find_duckdb_cli() -> PathBuf {
    if let Ok(path) = std::env::var("ARC_DUCKDB_BIN") {
        return PathBuf::from(path);
    }
    let out = Command::new("which")
        .arg("duckdb")
        .output()
        .expect("locate duckdb");
    assert!(out.status.success(), "duckdb must be on PATH for CLI tests");
    PathBuf::from(String::from_utf8_lossy(&out.stdout).trim())
}

#[test]
fn precedence_process_env_beats_secrets_stdin_beats_dotenv() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    std::fs::write(
        p.join("arcform.yaml"),
        r#"name: prec_test
db: build/prec.duckdb
dotenv: [.env]
steps:
  - name: dump
    command: "printf '%s' \"$ARC_TEST_PREC_SECRET\" > build/out.txt"
    secrets: [ARC_TEST_PREC_SECRET]
    produces: [build/out.txt]
"#,
    )
    .unwrap();
    std::fs::create_dir_all(p.join("build")).unwrap();
    std::fs::write(p.join(".env"), "ARC_TEST_PREC_SECRET=from-dotenv-tier3\n").unwrap();

    // Tier 3: dotenv alone.
    let (code, stdout, stderr) = run_arc(p, &["run", "--force"], &[], None);
    assert_eq!(code, Some(0), "tier 3 failed:\n{stdout}\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(p.join("build/out.txt")).unwrap(),
        "from-dotenv-tier3"
    );

    // Tier 2: --secrets-stdin beats dotenv.
    let (code, stdout, stderr) = run_arc(
        p,
        &["run", "--force", "--secrets-stdin"],
        &[],
        Some(br#"{"ARC_TEST_PREC_SECRET": "from-stdin-tier2"}"#),
    );
    assert_eq!(code, Some(0), "tier 2 failed:\n{stdout}\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(p.join("build/out.txt")).unwrap(),
        "from-stdin-tier2"
    );

    // Tier 1: process env beats --secrets-stdin and dotenv.
    let (code, stdout, stderr) = run_arc(
        p,
        &["run", "--force", "--secrets-stdin"],
        &[("ARC_TEST_PREC_SECRET", "from-process-env-tier1")],
        Some(br#"{"ARC_TEST_PREC_SECRET": "from-stdin-tier2"}"#),
    );
    assert_eq!(code, Some(0), "tier 1 failed:\n{stdout}\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(p.join("build/out.txt")).unwrap(),
        "from-process-env-tier1"
    );

    // Empty string counts as unset across every tier for required secrets.
    std::fs::write(p.join(".env"), "ARC_TEST_PREC_SECRET=\n").unwrap();
    let (code, _stdout, stderr) = run_arc(
        p,
        &["run", "--force", "--secrets-stdin"],
        &[("ARC_TEST_PREC_SECRET", "")],
        Some(br#"{"ARC_TEST_PREC_SECRET": ""}"#),
    );
    assert_eq!(code, Some(1), "empty string must count as unset:\n{stderr}");
    assert!(
        stderr.contains("ARC_TEST_PREC_SECRET"),
        "missing error must name the variable:\n{stderr}"
    );
}

#[test]
fn secrets_file_rejects_world_or_group_readable_permissions_on_unix() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    std::fs::write(
        p.join("arcform.yaml"),
        r#"name: file_test
db: build/file.duckdb
steps:
  - name: dump
    command: "printf '%s' \"$ARC_TEST_FILE_SECRET\" > build/out.txt"
    secrets: [ARC_TEST_FILE_SECRET]
    produces: [build/out.txt]
"#,
    )
    .unwrap();
    std::fs::create_dir_all(p.join("build")).unwrap();

    // Mutually exclusive: --secrets-stdin + --secrets-file is refused.
    let json_path = p.join("secrets.json");
    std::fs::write(
        &json_path,
        r#"{"ARC_TEST_FILE_SECRET": "json-secret-value-1234"}"#,
    )
    .unwrap();
    #[cfg(unix)]
    set_mode(&json_path, 0o600);

    let (code, _stdout, stderr) = run_arc(
        p,
        &[
            "run",
            "--force",
            "--secrets-stdin",
            "--secrets-file",
            json_path.to_str().unwrap(),
        ],
        &[],
        Some(b"{}"),
    );
    assert_ne!(
        code,
        Some(0),
        "combining --secrets-stdin and --secrets-file must fail"
    );
    assert!(
        stderr.contains("cannot be used with") || stderr.contains("secrets-file"),
        "expected mutual exclusion message:\n{stderr}"
    );

    // Mode 0644 on Unix must fail with exit 1 (InvalidSecretsInput).
    #[cfg(unix)]
    {
        set_mode(&json_path, 0o644);
        let (code, _stdout, stderr) = run_arc(
            p,
            &[
                "run",
                "--force",
                "--secrets-file",
                json_path.to_str().unwrap(),
            ],
            &[],
            None,
        );
        assert_eq!(code, Some(1), "0644 secrets file must exit 1:\n{stderr}");
        assert!(
            !stderr.contains("json-secret-value-1234"),
            "error must never echo secret values:\n{stderr}"
        );

        // Mode 0600 JSON file loads cleanly.
        set_mode(&json_path, 0o600);
    }

    let (code, stdout, stderr) = run_arc(
        p,
        &[
            "run",
            "--force",
            "--secrets-file",
            json_path.to_str().unwrap(),
        ],
        &[],
        None,
    );
    assert_eq!(
        code,
        Some(0),
        "0600 JSON secrets file failed:\n{stdout}\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("build/out.txt")).unwrap(),
        "json-secret-value-1234"
    );

    // Mode 0600 dotenv file loads cleanly.
    let env_path = p.join("secrets.env");
    std::fs::write(&env_path, "ARC_TEST_FILE_SECRET=dotenv-secret-value-5678\n").unwrap();
    #[cfg(unix)]
    set_mode(&env_path, 0o600);

    let (code, stdout, stderr) = run_arc(
        p,
        &[
            "run",
            "--force",
            "--secrets-file",
            env_path.to_str().unwrap(),
        ],
        &[],
        None,
    );
    assert_eq!(
        code,
        Some(0),
        "0600 dotenv secrets file failed:\n{stdout}\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("build/out.txt")).unwrap(),
        "dotenv-secret-value-5678"
    );

    // Invalid JSON on --secrets-stdin never echoes the input.
    let (code, _stdout, stderr) = run_arc(
        p,
        &["run", "--force", "--secrets-stdin"],
        &[],
        Some(b"not-json-sk-super-secret-leak-9999"),
    );
    assert_eq!(code, Some(1), "invalid stdin JSON must exit 1:\n{stderr}");
    assert!(
        !stderr.contains("sk-super-secret-leak-9999"),
        "parse error must never echo stdin input:\n{stderr}"
    );
}

#[test]
fn pre_run_refusal_before_step_one_and_fresh_step_skip() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    std::fs::create_dir_all(p.join("models")).unwrap();
    std::fs::create_dir_all(p.join("build")).unwrap();
    std::fs::write(
        p.join("arcform.yaml"),
        r#"name: preflight_test
db: build/preflight.duckdb
secrets:
  step1_api:
    type: bearer
    env:
      token: ARC_TEST_STEP1_SECRET
steps:
  - name: step_one
    sql: models/step_one.sql
    secrets: [step1_api]
  - name: step_two
    sql: models/step_two.sql
"#,
    )
    .unwrap();
    std::fs::write(
        p.join("models/step_one.sql"),
        "CREATE OR REPLACE TABLE t_one AS SELECT 1 AS id;\n",
    )
    .unwrap();
    std::fs::write(
        p.join("models/step_two.sql"),
        "CREATE OR REPLACE TABLE t_two AS SELECT id, 10 AS v FROM t_one;\n",
    )
    .unwrap();

    // Missing required secret exits 1 before step 1 runs, naming the missing var and step.
    let (code, _stdout, stderr) = run_arc(p, &["run"], &[], None);
    assert_eq!(code, Some(1), "missing secret must exit 1:\n{stderr}");
    assert!(
        stderr.contains("ARC_TEST_STEP1_SECRET"),
        "error must name missing var:\n{stderr}"
    );
    assert!(
        stderr.contains("step_one"),
        "error must name step_one:\n{stderr}"
    );
    assert!(
        !p.join("build/.arcform/runs").exists(),
        "no run stream should have been started before step 1"
    );

    // `arc secrets check --runnable --json` agrees: missing ARC_TEST_STEP1_SECRET, exit 1.
    let (code, stdout, stderr) =
        run_arc(p, &["secrets", "check", "--runnable", "--json"], &[], None);
    assert_eq!(
        code,
        Some(1),
        "secrets check --runnable must exit 1 when step_one is stale:\n{stdout}\n{stderr}"
    );
    let report: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("invalid json: {e}\n{stdout}"));
    assert_eq!(report["protocol"], "preflight_test");
    assert_eq!(report["runnable_only"], true);
    assert_eq!(
        report["missing_required"],
        serde_json::json!(["ARC_TEST_STEP1_SECRET"])
    );

    // Now run once with ARC_TEST_STEP1_SECRET so step_one becomes fresh.
    let (code, stdout, stderr) = run_arc(
        p,
        &["run"],
        &[("ARC_TEST_STEP1_SECRET", "valid-step1-secret")],
        None,
    );
    assert_eq!(code, Some(0), "initial run failed:\n{stdout}\n{stderr}");

    // Edit downstream SQL step_two so only step_two is stale while step_one stays fresh.
    std::fs::write(
        p.join("models/step_two.sql"),
        "CREATE OR REPLACE TABLE t_two AS SELECT id, 20 AS v FROM t_one;\n",
    )
    .unwrap();

    // `arc secrets check --runnable --json` without ARC_TEST_STEP1_SECRET now exits 0!
    let (code, stdout, stderr) =
        run_arc(p, &["secrets", "check", "--runnable", "--json"], &[], None);
    assert_eq!(
        code,
        Some(0),
        "secrets check --runnable must exit 0 when step_one is fresh:\n{stdout}\n{stderr}"
    );
    let report: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("invalid json: {e}\n{stdout}"));
    assert_eq!(report["missing_required"], serde_json::json!([]));

    // Meanwhile `arc secrets check --json` (without --runnable) and `--runnable --force`
    // still report ARC_TEST_STEP1_SECRET as missing!
    let (code, stdout, _stderr) = run_arc(p, &["secrets", "check", "--json"], &[], None);
    assert_eq!(code, Some(1));
    let full_report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        full_report["missing_required"],
        serde_json::json!(["ARC_TEST_STEP1_SECRET"])
    );

    let (code, stdout, _stderr) = run_arc(
        p,
        &["secrets", "check", "--runnable", "--force", "--json"],
        &[],
        None,
    );
    assert_eq!(code, Some(1));
    let forced_report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        forced_report["missing_required"],
        serde_json::json!(["ARC_TEST_STEP1_SECRET"])
    );

    // And `arc run` (without ARC_TEST_STEP1_SECRET) skips fresh step_one and runs step_two!
    let (code, stdout, stderr) = run_arc(p, &["run"], &[], None);
    assert_eq!(
        code,
        Some(0),
        "downstream SQL step must run without demanding fresh step_one's secret:\n{stdout}\n{stderr}"
    );

    // Verify step_two actually ran with the updated SQL (v = 20).
    let conn = duckdb::Connection::open(p.join("build/preflight.duckdb")).unwrap();
    let v: i64 = conn
        .query_row("SELECT v FROM t_two", [], |r| r.get(0))
        .unwrap();
    assert_eq!(v, 20);
}

#[test]
fn per_step_isolation_strips_other_steps_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    std::fs::create_dir_all(p.join("build")).unwrap();
    std::fs::write(
        p.join("arcform.yaml"),
        r#"name: isolation_test
db: build/iso.duckdb
steps:
  - name: step_a
    command: "printf 'A=%s|B=%s' \"${ARC_TEST_SECRET_A:-}\" \"${ARC_TEST_SECRET_B:-}\" > build/a.txt"
    secrets: [ARC_TEST_SECRET_A]
    produces: [build/a.txt]
  - name: step_b
    command: "printf 'A=%s|B=%s' \"${ARC_TEST_SECRET_A:-}\" \"${ARC_TEST_SECRET_B:-}\" > build/b.txt"
    secrets: [ARC_TEST_SECRET_B]
    produces: [build/b.txt]
  - name: step_c
    command: "printf 'A=%s|B=%s' \"${ARC_TEST_SECRET_A:-}\" \"${ARC_TEST_SECRET_B:-}\" > build/c.txt"
    produces: [build/c.txt]
"#,
    )
    .unwrap();

    // Case 1: both secrets passed via process env.
    let (code, stdout, stderr) = run_arc(
        p,
        &["run", "--force"],
        &[
            ("ARC_TEST_SECRET_A", "alpha-secret-1111"),
            ("ARC_TEST_SECRET_B", "beta-secret-2222"),
        ],
        None,
    );
    assert_eq!(code, Some(0), "process env run failed:\n{stdout}\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(p.join("build/a.txt")).unwrap(),
        "A=alpha-secret-1111|B="
    );
    assert_eq!(
        std::fs::read_to_string(p.join("build/b.txt")).unwrap(),
        "A=|B=beta-secret-2222"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("build/c.txt")).unwrap(),
        "A=|B="
    );

    // Case 2: both secrets passed via --secrets-stdin.
    let (code, stdout, stderr) = run_arc(
        p,
        &["run", "--force", "--secrets-stdin"],
        &[],
        Some(
            br#"{"ARC_TEST_SECRET_A": "stdin-alpha-3333", "ARC_TEST_SECRET_B": "stdin-beta-4444"}"#,
        ),
    );
    assert_eq!(code, Some(0), "stdin run failed:\n{stdout}\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(p.join("build/a.txt")).unwrap(),
        "A=stdin-alpha-3333|B="
    );
    assert_eq!(
        std::fs::read_to_string(p.join("build/b.txt")).unwrap(),
        "A=|B=stdin-beta-4444"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("build/c.txt")).unwrap(),
        "A=|B="
    );
}

#[test]
fn duckdb_secret_prelude_runs_with_autoload_disabled_and_sanitises_errors() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    std::fs::create_dir_all(p.join("models")).unwrap();
    std::fs::create_dir_all(p.join("build")).unwrap();

    // Use reserved SQL keywords (`default`, `order`) as top-level secret names to prove
    // double-quoted identifiers execute cleanly against real DuckDB 2.0.1.
    std::fs::write(
        p.join("arcform.yaml"),
        r#"name: prelude_test
db: build/prelude.duckdb
secrets:
  default:
    type: http
    scope: https://api.example.com/
    env:
      bearer_token: ARC_TEST_HTTP_TOKEN
  order:
    type: s3
    scope: s3://example-bucket/
    region: us-west-2
    env:
      key_id: ARC_TEST_S3_KEY
      secret: ARC_TEST_S3_SECRET
steps:
  - name: verify_secrets
    sql: models/verify.sql
    secrets: [default, order]
"#,
    )
    .unwrap();
    std::fs::write(
        p.join("models/verify.sql"),
        "CREATE OR REPLACE TABLE seen_secrets AS \
         SELECT name, type FROM duckdb_secrets() \
         WHERE name IN ('default', 'order') ORDER BY name;\n",
    )
    .unwrap();

    // Wrapper around real DuckDB 2.0.1 that enforces `autoload_known_extensions = false`
    // and records the `-f` prelude file path and mode so we can verify `0600` + deletion.
    #[cfg(unix)]
    let (wrapper_path, observed_path) = {
        let real_duckdb = find_duckdb_cli();
        let wrapper = p.join("duckdb-no-autoload.sh");
        let observed = p.join("observed-prelude.txt");
        let script = format!(
            r#"#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = "--version" ]; then
    exec "{duckdb}" "$@"
  fi
done
prev=""
for arg in "$@"; do
  if [ "$prev" = "-f" ]; then
    case "$arg" in
      *arc-loaded-*/step.sql)
        mode=$(stat -c '%a' "$arg" 2>/dev/null || stat -f '%Lp' "$arg")
        printf '%s %s\n' "$mode" "$arg" > "{observed}"
        ;;
    esac
  fi
  prev="$arg"
done
exec "{duckdb}" -cmd "SET autoload_known_extensions = false;" "$@"
"#,
            duckdb = real_duckdb.display(),
            observed = observed.display(),
        );
        std::fs::write(&wrapper, script).unwrap();
        set_mode(&wrapper, 0o755);
        (wrapper, observed)
    };

    let secrets_payload = serde_json::json!({
        "ARC_TEST_HTTP_TOKEN": "http-bearer-secret-998877",
        "ARC_TEST_S3_KEY": "AKIAEXAMPLEKEY1234",
        "ARC_TEST_S3_SECRET": "s3-super-secret-value-554433",
    })
    .to_string();

    #[cfg(unix)]
    let extra_env = [("ARC_DUCKDB_BIN", wrapper_path.to_str().unwrap())];
    #[cfg(not(unix))]
    let extra_env: [(&str, &str); 0] = [];

    let (code, stdout, stderr) = run_arc(
        p,
        &["run", "--force", "--secrets-stdin"],
        &extra_env,
        Some(secrets_payload.as_bytes()),
    );
    assert_eq!(code, Some(0), "prelude run failed:\n{stdout}\n{stderr}");

    // Confirm DuckDB materialised both `default` and `order` temp secrets during the step.
    {
        let conn = duckdb::Connection::open(p.join("build/prelude.duckdb")).unwrap();
        let mut stmt = conn
            .prepare("SELECT name, type FROM seen_secrets ORDER BY name")
            .unwrap();
        let rows: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            rows,
            vec![
                ("default".to_string(), "http".to_string()),
                ("order".to_string(), "s3".to_string()),
            ]
        );
    }

    // Confirm the prelude file was mode 0600 while running and deleted after the step exited.
    #[cfg(unix)]
    {
        let line = std::fs::read_to_string(&observed_path).expect("observed prelude metadata");
        let mut parts = line.trim().splitn(2, ' ');
        let mode = parts.next().expect("mode");
        let prelude_file = parts.next().expect("prelude file path");
        assert_eq!(mode, "600", "prelude file must be mode 0600: {line}");
        assert!(
            !Path::new(prelude_file).exists(),
            "prelude AnswerDir file must be deleted after step exits: {prelude_file}"
        );
    }

    // Now test a deliberately broken prelude error: verify the error never quotes any secret literal.
    #[cfg(unix)]
    {
        let real_duckdb = find_duckdb_cli();
        let broken_wrapper = p.join("duckdb-broken-prelude.sh");
        let script = format!(
            r#"#!/bin/sh
prev=""
for arg in "$@"; do
  if [ "$prev" = "-f" ]; then
    case "$arg" in
      *arc-loaded-*/step.sql)
        echo "Binder Error: simulated broken prelude failure" >&2
        cat "$arg" >&2
        exit 1
        ;;
    esac
  fi
  prev="$arg"
done
exec "{duckdb}" "$@"
"#,
            duckdb = real_duckdb.display(),
        );
        std::fs::write(&broken_wrapper, script).unwrap();
        set_mode(&broken_wrapper, 0o755);

        let (code, stdout, stderr) = run_arc(
            p,
            &["run", "--force", "--secrets-stdin"],
            &[("ARC_DUCKDB_BIN", broken_wrapper.to_str().unwrap())],
            Some(secrets_payload.as_bytes()),
        );
        assert_ne!(code, Some(0), "broken prelude must fail");
        for sentinel in [
            "http-bearer-secret-998877",
            "AKIAEXAMPLEKEY1234",
            "s3-super-secret-value-554433",
        ] {
            assert!(
                !stdout.contains(sentinel),
                "stdout leaked {sentinel}:\n{stdout}"
            );
            assert!(
                !stderr.contains(sentinel),
                "stderr leaked {sentinel}:\n{stderr}"
            );
        }
        assert!(
            stderr.contains("[redacted]"),
            "broken prelude error should show redacted placeholder:\n{stderr}"
        );
    }
}

#[test]
fn hook_secrets_are_isolated_and_secrets_check_human_output_never_prints_values() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    std::fs::create_dir_all(p.join("build")).unwrap();
    std::fs::write(
        p.join("arcform.yaml"),
        r#"name: hook_iso_test
db: build/hook.duckdb
hooks:
  on_exit:
    name: exit_hook
    command: "printf 'STEP=%s|HOOK=%s' \"${ARC_TEST_SECRET_A:-}\" \"${ARC_TEST_HOOK_SECRET:-}\" > build/hook.txt"
    secrets: [ARC_TEST_HOOK_SECRET]
steps:
  - name: step_a
    command: "printf 'STEP=%s|HOOK=%s' \"${ARC_TEST_SECRET_A:-}\" \"${ARC_TEST_HOOK_SECRET:-}\" > build/step.txt"
    secrets: [ARC_TEST_SECRET_A]
    produces: [build/step.txt]
"#,
    )
    .unwrap();

    // Missing hook secret refuses before step 1 runs.
    let (code, _stdout, stderr) = run_arc(
        p,
        &["run", "--force"],
        &[("ARC_TEST_SECRET_A", "step-secret-val-1111")],
        None,
    );
    assert_eq!(code, Some(1), "missing hook secret must exit 1:\n{stderr}");
    assert!(stderr.contains("ARC_TEST_HOOK_SECRET"), "{stderr}");
    assert!(
        !p.join("build/step.txt").exists(),
        "step_a must not run when hook secret is missing"
    );

    // Human-readable `arc secrets check` reports status without ever printing secret values.
    let (code, stdout, stderr) = run_arc(
        p,
        &["secrets", "check"],
        &[
            ("ARC_TEST_SECRET_A", "step-secret-val-1111"),
            ("ARC_TEST_HOOK_SECRET", "hook-secret-val-2222"),
        ],
        None,
    );
    assert_eq!(code, Some(0), "secrets check failed:\n{stdout}\n{stderr}");
    assert!(stdout.contains("ARC_TEST_SECRET_A"), "{stdout}");
    assert!(stdout.contains("ARC_TEST_HOOK_SECRET"), "{stdout}");
    assert!(stdout.contains("process_env"), "{stdout}");
    assert!(!stdout.contains("step-secret-val-1111"), "{stdout}");
    assert!(!stdout.contains("hook-secret-val-2222"), "{stdout}");

    // Running with both secrets isolates step_a from hook and hook from step_a.
    let (code, stdout, stderr) = run_arc(
        p,
        &["run", "--force"],
        &[
            ("ARC_TEST_SECRET_A", "step-secret-val-1111"),
            ("ARC_TEST_HOOK_SECRET", "hook-secret-val-2222"),
        ],
        None,
    );
    assert_eq!(
        code,
        Some(0),
        "hook isolation run failed:\n{stdout}\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("build/step.txt")).unwrap(),
        "STEP=step-secret-val-1111|HOOK="
    );
    assert_eq!(
        std::fs::read_to_string(p.join("build/hook.txt")).unwrap(),
        "STEP=|HOOK=hook-secret-val-2222"
    );
}

#[test]
fn ducklake_write_receives_credentials_from_secrets_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    std::fs::create_dir_all(p.join("data")).unwrap();

    // Write a tiny valid parquet input and Frictionless descriptor.
    {
        let conn = duckdb::Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "COPY (SELECT 'c001' AS code, 'alpha' AS label) TO '{}' (FORMAT parquet);",
            p.join("data/codes.parquet").display()
        ))
        .unwrap();
    }
    std::fs::write(
        p.join("codes.datapackage.json"),
        r#"{
  "profile": "data-package",
  "name": "codes",
  "resources": [
    {
      "name": "codes",
      "path": "data/codes.parquet",
      "format": "parquet",
      "schema": {
        "fields": [
          { "name": "code", "type": "string" },
          { "name": "label", "type": "string" }
        ],
        "primaryKey": "code"
      }
    }
  ]
}
"#,
    )
    .unwrap();

    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);

    std::fs::write(
        p.join("arcform.yaml"),
        r#"name: stdin_publish_test
db: build/pipeline.duckdb
steps:
  - name: publish
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/test.ducklake
      data_path: lake/
      local_catalog: build/lake/test.ducklake
      tables:
        - table: demo.codes
          from: data/codes.parquet
          descriptor: codes.datapackage.json
      credential:
        type: s3
        bucket: test-bucket
        env:
          key_id: ARC_TEST_S3_KEY
          secret: ARC_TEST_S3_SECRET
          endpoint: ARC_TEST_STEP1_SECRET
          region: ARC_TEST_STEP2_SECRET
"#,
    )
    .unwrap();

    let payload = serde_json::json!({
        "ARC_TEST_S3_KEY": "stdin-lake-key-id-9a8b",
        "ARC_TEST_S3_SECRET": "stdin-lake-secret-3c4d",
        "ARC_TEST_STEP1_SECRET": format!("http://127.0.0.1:{port}"),
        "ARC_TEST_STEP2_SECRET": "us-east-1",
    })
    .to_string();

    let (code, stdout, stderr) = run_arc(
        p,
        &["run", "--publish", "--secrets-stdin"],
        &[],
        Some(payload.as_bytes()),
    );
    // Must pass pre-run secret check, pass stdin credentials into `ducklake_write@1`,
    // attempt the live publish (failing against the closed port naming the catalogue),
    // never fall back to the local lake, and never leak the stdin secret values.
    assert_ne!(code, Some(0), "live publish to closed port must fail");
    assert!(
        stderr.contains("catalog/test.ducklake"),
        "expected ducklake_write to attempt live publish using stdin credentials:\n{stdout}\n{stderr}"
    );
    assert!(
        !stderr.contains("missing required secret"),
        "pre-run check must accept stdin credentials:\n{stderr}"
    );
    assert!(
        !p.join("build/lake/test.ducklake").exists(),
        "live publish with stdin credentials must never fall back to local lake"
    );
    for sentinel in ["stdin-lake-key-id-9a8b", "stdin-lake-secret-3c4d"] {
        assert!(
            !stdout.contains(sentinel),
            "stdout leaked {sentinel}:\n{stdout}"
        );
        assert!(
            !stderr.contains(sentinel),
            "stderr leaked {sentinel}:\n{stderr}"
        );
    }
}
