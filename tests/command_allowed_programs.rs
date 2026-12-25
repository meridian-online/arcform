//! End-to-end CLI tests for the `command:` allowed-programs guardrail:
//! `arc run` and `arc test` refuse disallowed calls before step 1 runs (exit 2),
//! accept core utilities and declared `tool:` preconditions without altering
//! `tool:` staleness skipping, and leave standalone `arc shell -c` unrestricted.

#[allow(dead_code)]
use crate::common;

use std::path::Path;
use std::process::Command;

fn arc_cmd(dir: &Path, db_dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
    cmd.current_dir(dir)
        .env("ARCFORM_DB_DIR", db_dir)
        .env_remove("ARC_PUBLISH")
        .env_remove("ARC_TARGET");
    cmd
}

#[test]
fn arc_run_refuses_disallowed_program_before_step_1_with_exit_2() {
    let dir = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        r#"name: refused
hooks:
  on_exit:
    name: bye
    command: "python3 --version"
steps:
  - name: first
    command: "touch ran"
  - name: second
    command: "curl https://example.com"
"#,
    )
    .unwrap();

    let out = arc_cmd(dir.path(), db_dir.path())
        .arg("run")
        .output()
        .expect("spawn arc run");
    let stderr = common::strip_ansi(&String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.status.code(), Some(2), "stderr:\n{stderr}");
    assert!(
        stderr.contains("step 'second', command: program 'curl' is not in the allowed set"),
        "stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("hook on_exit, command: program 'python3' is not in the allowed set"),
        "stderr:\n{stderr}"
    );
    assert!(stderr.contains("tool:"), "missing tool: hint:\n{stderr}");
    assert!(
        !dir.path().join("ran").exists(),
        "step 1 must not execute when a later step or hook is refused"
    );
}

#[test]
fn arc_run_allows_core_utilities_and_declared_tool_and_preserves_staleness() {
    let dir = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir().unwrap();

    let bin_dir = dir.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let stamp = bin_dir.join("stamp");
    std::fs::write(&stamp, "#!/bin/sh\necho stamped >> build/stamps.txt\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stamp, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    std::fs::write(
        dir.path().join("arcform.yaml"),
        r#"name: allowed
steps:
  - name: prepare
    command: "mkdir -p build && printf 'hello\n' > build/a.txt && cp build/a.txt build/b.txt && cat build/b.txt > build/c.txt"
    preconditions:
      - command: "test -f build/c.txt"
  - name: stamp
    command: "./bin/stamp"
    produces: [build/stamps.txt]
    preconditions:
      - tool:
          path: ./bin/stamp
          contents: true
"#,
    )
    .unwrap();

    // First run executes both steps.
    let first = arc_cmd(dir.path(), db_dir.path())
        .arg("run")
        .output()
        .expect("spawn arc run 1");
    let first_stdout = common::strip_ansi(&String::from_utf8_lossy(&first.stdout));
    let first_stderr = common::strip_ansi(&String::from_utf8_lossy(&first.stderr));
    assert!(
        first.status.success(),
        "first run failed:\nstdout:\n{first_stdout}\nstderr:\n{first_stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/stamps.txt")).unwrap(),
        "stamped\n"
    );

    // Second run with unchanged tool and output skips `stamp` as fresh (staleness unchanged).
    let second = arc_cmd(dir.path(), db_dir.path())
        .arg("run")
        .output()
        .expect("spawn arc run 2");
    let second_stdout = common::strip_ansi(&String::from_utf8_lossy(&second.stdout));
    let second_stderr = common::strip_ansi(&String::from_utf8_lossy(&second.stderr));
    assert!(
        second.status.success(),
        "second run failed:\nstdout:\n{second_stdout}\nstderr:\n{second_stderr}"
    );
    assert!(
        second_stdout.contains("precondition_tool"),
        "expected stamp step to skip with precondition_tool:\n{second_stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/stamps.txt")).unwrap(),
        "stamped\n",
        "skipped stamp step must not have run a second time"
    );
}

#[test]
fn arc_test_refuses_disallowed_program() {
    let dir = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir().unwrap();

    std::fs::write(
        dir.path().join("arcform.yaml"),
        r#"name: test_refused
steps:
  - name: first
    command: "touch ran"
  - name: bad
    command: "curl https://example.com"
"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("tests.yaml"),
        "- name: smoke\n  risk: disallowed command runs during arc test\n",
    )
    .unwrap();

    let out = arc_cmd(dir.path(), db_dir.path())
        .arg("test")
        .output()
        .expect("spawn arc test");
    let stdout = common::strip_ansi(&String::from_utf8_lossy(&out.stdout));
    let stderr = common::strip_ansi(&String::from_utf8_lossy(&out.stderr));
    assert!(
        !out.status.success(),
        "arc test must fail on disallowed command:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("program 'curl' is not in the allowed set"),
        "expected allowed-programs refusal in arc test output:\n{combined}"
    );
}

#[test]
fn arc_shell_standalone_stays_unrestricted() {
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .args(["shell", "-c", "sh -c 'echo standalone-ok'"])
        .output()
        .expect("spawn arc shell");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "standalone-ok\n");
}

#[test]
fn manifest_command_cannot_overwrite_protected_vars_via_arithmetic_dereference() {
    let dir = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        r#"name: readonly_protected_vars
steps:
  - name: try_path_deref
    command: "x='PATH=5'; ((x)); printf '%s' \"$PATH\" > path.txt"
"#,
    )
    .unwrap();

    let out = arc_cmd(dir.path(), db_dir.path())
        .arg("run")
        .output()
        .expect("spawn arc run");
    let stderr = common::strip_ansi(&String::from_utf8_lossy(&out.stderr));
    assert!(
        !out.status.success(),
        "step modifying readonly PATH via arithmetic dereference must fail; stderr:\n{stderr}"
    );
    if let Ok(contents) = std::fs::read_to_string(dir.path().join("path.txt")) {
        assert_ne!(
            contents.trim(),
            "5",
            "PATH must never be overwritten to '5'"
        );
    }

    // Standalone `arc shell -c` remains unrestricted and can still modify PATH.
    let standalone = Command::new(env!("CARGO_BIN_EXE_arc"))
        .args(["shell", "-c", "x='PATH=5'; ((x)); echo \"$PATH\""])
        .output()
        .expect("spawn arc shell");
    assert_eq!(standalone.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&standalone.stdout), "5\n");
}
