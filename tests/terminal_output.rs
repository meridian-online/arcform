//! Integration tests for `arc`'s terminal output shape, structured errors, and
//! stream-aware colour gating (`stdout`/`stderr` TTY detection, `NO_COLOR`, and `--color`).

use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

fn write(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
}

fn arc_cmd(dir: &Path, db_dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
    cmd.current_dir(dir)
        .env("ARCFORM_DB_DIR", db_dir)
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR")
        .args(args);
    cmd
}

#[test]
fn arc_run_prints_finished_step_lines_outputs_summary_and_plus_list() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("proto");
    let db_dir = tmp.path().join("db");
    fs::create_dir_all(&dir).unwrap();

    write(
        &dir,
        "arcform.yaml",
        "\
name: terminal_demo
steps:
  - name: load
    sql: models/load.sql
  - name: export
    sql: models/export.sql
  - name: count_items
    measure: measures/count.sql
  - name: no_empty
    check: checks/no_empty.sql
    risk: items table has empty labels
  - name: warn_low
    check: checks/warn_low.sql
    severity: warn
    risk: fewer than five items loaded
hooks:
  on_init:
    name: setup
    command: \"mkdir -p build\"
",
    );
    write(
        &dir,
        "models/load.sql",
        "CREATE OR REPLACE TABLE items AS SELECT * FROM (VALUES (1, 'a'), (2, 'b'), (3, 'c')) t(id, label);\n",
    );
    write(
        &dir,
        "models/export.sql",
        "COPY items TO 'build/items.csv' (HEADER, DELIMITER ',');\n",
    );
    write(
        &dir,
        "measures/count.sql",
        "SELECT count(*) AS n FROM items;\n",
    );
    write(
        &dir,
        "checks/no_empty.sql",
        "SELECT * FROM items WHERE label = '';\n",
    );
    write(
        &dir,
        "checks/warn_low.sql",
        "SELECT count(*) AS n FROM items HAVING count(*) < 5;\n",
    );

    let first = arc_cmd(&dir, &db_dir, &["run"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&first.stdout);
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert!(
        first.status.success(),
        "arc run failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    // Piped stdout and stderr contain zero ANSI escape codes.
    assert!(
        !stdout.contains('\u{1b}'),
        "piped stdout must not contain ANSI escapes:\n{stdout:?}"
    );
    assert!(
        !stderr.contains('\u{1b}'),
        "piped stderr must not contain ANSI escapes:\n{stderr:?}"
    );

    // `database:` starts at column 0 so `grep '^database:'` matches on piped output.
    assert!(
        stdout.lines().any(|l| l.starts_with("database: ")),
        "expected plain `database:` line at column 0:\n{stdout}"
    );

    // Finished step and hook lines right-align verbs to column 11 (nouns start at column 12).
    assert!(
        stdout.contains("        Ran setup (on_init hook) in "),
        "hook line missing:\n{stdout}"
    );
    assert!(
        stdout.contains("        Ran load -> items (3 rows) in "),
        "load line missing table + row count:\n{stdout}"
    );
    let export_line = stdout
        .lines()
        .find(|l| l.starts_with("        Ran export -> build/items.csv ("))
        .unwrap_or_else(|| panic!("export line missing file + size:\n{stdout}"));
    assert!(export_line.contains(" B) in "), "{export_line}");
    assert!(
        stdout.contains("   Measured count_items (1 metric) in "),
        "measure line missing:\n{stdout}"
    );
    assert!(
        stdout.contains("    Checked no_empty in "),
        "check pass line missing:\n{stdout}"
    );
    assert!(
        stdout.contains("     Warned warn_low (1 row) in "),
        "warn check line missing:\n{stdout}"
    );

    // Closing summary line + `+` change list for written outputs.
    assert!(
        stdout.contains("\nFinished 5 steps in "),
        "closing summary missing:\n{stdout}"
    );
    assert!(
        stdout.contains("\n + table items (3 rows)\n"),
        "+ table line missing:\n{stdout}"
    );
    assert!(
        stdout
            .lines()
            .any(|l| l.starts_with(" + file build/items.csv (")),
        "+ file line missing:\n{stdout}"
    );

    // Second (unchanged) run skips SQL steps and omits them from the `+` list.
    let second = arc_cmd(&dir, &db_dir, &["run"]).output().unwrap();
    let stdout2 = String::from_utf8_lossy(&second.stdout);
    let stderr2 = String::from_utf8_lossy(&second.stderr);
    assert!(
        second.status.success(),
        "second run failed:\nstdout:\n{stdout2}\nstderr:\n{stderr2}"
    );
    assert!(
        stdout2.contains("    Skipped load (hash_clean)\n"),
        "expected skipped load:\n{stdout2}"
    );
    assert!(
        stdout2.contains("    Skipped export (hash_clean)\n"),
        "expected skipped export:\n{stdout2}"
    );
    assert!(
        stdout2.contains("\nFinished 3 steps (2 skipped) in "),
        "expected closing summary with skipped count:\n{stdout2}"
    );
    assert!(
        !stdout2.contains(" + table items"),
        "skipped steps must not appear in `+` list:\n{stdout2}"
    );
}

#[test]
fn unchanged_rerun_prints_zero_steps_and_no_plus_lines() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("proto");
    let db_dir = tmp.path().join("db");
    fs::create_dir_all(&dir).unwrap();

    write(
        &dir,
        "arcform.yaml",
        "\
name: clean_rerun
steps:
  - name: a
    sql: models/a.sql
  - name: b
    sql: models/b.sql
",
    );
    write(
        &dir,
        "models/a.sql",
        "CREATE OR REPLACE TABLE t1 AS SELECT 1 AS x;\n",
    );
    write(
        &dir,
        "models/b.sql",
        "CREATE OR REPLACE TABLE t2 AS SELECT x FROM t1;\n",
    );

    let first = arc_cmd(&dir, &db_dir, &["run"]).output().unwrap();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );

    let second = arc_cmd(&dir, &db_dir, &["run"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&second.stdout);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(stdout.contains("    Skipped a (hash_clean)\n"), "{stdout}");
    assert!(stdout.contains("    Skipped b (hash_clean)\n"), "{stdout}");
    assert!(
        stdout.contains("\nFinished 0 steps (2 skipped) in "),
        "{stdout}"
    );
    assert!(
        !stdout.contains("\n + "),
        "nothing changed so no `+` lines:\n{stdout}"
    );
}

#[test]
fn missing_declared_file_is_omitted_from_step_outputs_and_plus_list() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("proto");
    let db_dir = tmp.path().join("db");
    fs::create_dir_all(&dir).unwrap();

    write(
        &dir,
        "arcform.yaml",
        "\
name: missing_file_demo
steps:
  - name: ghost
    command: \"true\"
    produces: [build/ghost.csv]
",
    );

    let out = arc_cmd(&dir, &db_dir, &["run"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "step succeeded:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("does not appear to have produced: build/ghost.csv"),
        "expected missing-file warning on stderr:\n{stderr}"
    );
    assert!(
        stdout.contains("        Ran ghost in "),
        "missing file must not appear in step `->` detail:\n{stdout}"
    );
    assert!(
        !stdout.contains(" + file build/ghost.csv"),
        "missing file must not appear in `+` list:\n{stdout}"
    );
}

#[test]
fn structured_errors_print_indented_causes_and_hints_on_stderr() {
    let tmp = TempDir::new().unwrap();
    let empty = tmp.path().join("empty");
    let db_dir = tmp.path().join("db");
    fs::create_dir_all(&empty).unwrap();

    // 1. Missing manifest -> error + hint.
    let out = arc_cmd(&empty, &db_dir, &["run"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains('\u{1b}'),
        "piped stderr must be plain:\n{stderr:?}"
    );
    assert!(
        stderr.starts_with("error: arcform.yaml not found in current directory\n"),
        "{stderr}"
    );
    assert!(stderr.contains("\nhint: Run `arc init <name>`"), "{stderr}");

    // 2. Missing required parameter -> error + cause + hint.
    let param_dir = tmp.path().join("missing_param");
    fs::create_dir_all(&param_dir).unwrap();
    write(
        &param_dir,
        "arcform.yaml",
        "\
name: needs_param
params:
  release: {}
steps:
  - name: s
    command: \"echo ok\"
",
    );
    let out = arc_cmd(&param_dir, &db_dir, &["run"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("error: missing required parameter 'release'\n"),
        "{stderr}"
    );
    assert!(stderr.contains("  cause: "), "{stderr}");
    assert!(
        stderr.contains("\nhint: Pass `--param release=<value>`"),
        "{stderr}"
    );

    // 3. Failed SQL step -> stdout shows `Failed`, stderr shows `error:` + indented `cause:`.
    let fail_dir = tmp.path().join("sql_fail");
    fs::create_dir_all(&fail_dir).unwrap();
    write(
        &fail_dir,
        "arcform.yaml",
        "\
name: sql_fail
steps:
  - name: broken
    sql: models/broken.sql
",
    );
    write(
        &fail_dir,
        "models/broken.sql",
        "SELECT * FROM no_such_table;\n",
    );
    let out = arc_cmd(&fail_dir, &db_dir, &["run"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains("     Failed broken in "), "{stdout}");
    assert!(
        stderr.contains("error: step 'broken' failed (exit code 1)\n  cause: "),
        "{stderr}"
    );
    assert!(stderr.contains("no_such_table"), "{stderr}");
}

#[test]
fn colour_flags_and_env_vars_control_piped_output() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("proto");
    let db_dir = tmp.path().join("db");
    fs::create_dir_all(&dir).unwrap();
    write(
        &dir,
        "arcform.yaml",
        "\
name: colour_demo
steps:
  - name: build
    sql: models/build.sql
",
    );
    write(
        &dir,
        "models/build.sql",
        "CREATE OR REPLACE TABLE t AS SELECT 1 AS x;\n",
    );

    // Piped default (`--color auto`) emits no ANSI escapes.
    let piped = arc_cmd(&dir, &db_dir, &["run", "--force"])
        .output()
        .unwrap();
    assert!(piped.status.success());
    let piped_out = String::from_utf8_lossy(&piped.stdout);
    assert!(
        !piped_out.contains('\u{1b}'),
        "piped default:\n{piped_out:?}"
    );

    // `--color always` forces ANSI escapes even on a pipe.
    let always = arc_cmd(&dir, &db_dir, &["--color", "always", "run", "--force"])
        .output()
        .unwrap();
    assert!(always.status.success());
    let always_out = String::from_utf8_lossy(&always.stdout);
    assert!(
        always_out.contains('\u{1b}'),
        "--color always should emit ANSI escapes:\n{always_out:?}"
    );

    // `CLICOLOR_FORCE=1` enables colour on a pipe, and `NO_COLOR=1` overrides it.
    let forced = arc_cmd(&dir, &db_dir, &["run", "--force"])
        .env("CLICOLOR_FORCE", "1")
        .output()
        .unwrap();
    assert!(forced.status.success());
    assert!(
        String::from_utf8_lossy(&forced.stdout).contains('\u{1b}'),
        "CLICOLOR_FORCE=1 should emit ANSI escapes"
    );

    let suppressed = arc_cmd(&dir, &db_dir, &["run", "--force"])
        .env("CLICOLOR_FORCE", "1")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(suppressed.status.success());
    assert!(
        !String::from_utf8_lossy(&suppressed.stdout).contains('\u{1b}'),
        "NO_COLOR=1 must suppress colour even with CLICOLOR_FORCE=1"
    );
}

#[cfg(unix)]
fn run_in_pty(
    dir: &Path,
    db_dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> (i32, String) {
    use std::io::Read;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::process::Stdio;

    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty failed");

    // Duplicate the slave fd for stderr so stdout and stderr are both terminals.
    let slave_err = unsafe { libc::dup(slave) };
    assert!(slave_err >= 0, "dup(slave) failed");

    let mut master_file = unsafe { std::fs::File::from_raw_fd(master) };
    let slave_out_fd = unsafe { OwnedFd::from_raw_fd(slave) };
    let slave_err_fd = unsafe { OwnedFd::from_raw_fd(slave_err) };

    let mut cmd = arc_cmd(dir, db_dir, args);
    cmd.env("TERM", "xterm-256color")
        .stdin(Stdio::null())
        .stdout(Stdio::from(slave_out_fd))
        .stderr(Stdio::from(slave_err_fd));
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn arc on pty");
    // Drop the command (closing our copies of the slave fds) so reading master hits EOF
    // once the child exits.
    drop(cmd);

    let mut buf = Vec::new();
    let _ = master_file.read_to_end(&mut buf);
    let status = child.wait().expect("wait for child");
    (
        status.code().unwrap_or(-1),
        String::from_utf8_lossy(&buf).into_owned(),
    )
}

#[cfg(unix)]
#[test]
fn real_terminal_gets_colour_and_no_color_suppresses_it() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("proto");
    let db_dir = tmp.path().join("db");
    fs::create_dir_all(&dir).unwrap();
    write(
        &dir,
        "arcform.yaml",
        "\
name: pty_demo
steps:
  - name: build
    sql: models/build.sql
",
    );
    write(
        &dir,
        "models/build.sql",
        "CREATE OR REPLACE TABLE t AS SELECT 1 AS x;\n",
    );

    // 1. On a real PTY with NO_COLOR unset, `arc run` emits ANSI colour codes.
    let (code, tty_out) = run_in_pty(&dir, &db_dir, &["run", "--force"], &[]);
    assert_eq!(code, 0, "{tty_out}");
    assert!(
        tty_out.contains('\u{1b}'),
        "terminal stdout should contain ANSI colour codes:\n{tty_out:?}"
    );
    assert!(
        tty_out.contains("build") && tty_out.contains("Finished"),
        "{tty_out}"
    );

    // 2. On the same real PTY with NO_COLOR=1, `arc run` emits zero ANSI escapes.
    let (code, no_color_out) = run_in_pty(&dir, &db_dir, &["run", "--force"], &[("NO_COLOR", "1")]);
    assert_eq!(code, 0, "{no_color_out}");
    assert!(
        !no_color_out.contains('\u{1b}'),
        "NO_COLOR=1 on a terminal must suppress ANSI colour codes:\n{no_color_out:?}"
    );

    // 3. `--color never` suppresses colour on a real PTY even when NO_COLOR is unset.
    let (code, never_out) = run_in_pty(&dir, &db_dir, &["--color", "never", "run", "--force"], &[]);
    assert_eq!(code, 0, "{never_out}");
    assert!(
        !never_out.contains('\u{1b}'),
        "--color never on a terminal must suppress ANSI colour codes:\n{never_out:?}"
    );

    // 4. Errors on a real PTY get colour when NO_COLOR is unset and plain text under NO_COLOR=1.
    let empty = tmp.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    let (code, err_tty) = run_in_pty(&empty, &db_dir, &["run"], &[]);
    assert_eq!(code, 1, "{err_tty}");
    assert!(
        err_tty.contains('\u{1b}'),
        "terminal error output should contain ANSI colour codes:\n{err_tty:?}"
    );

    let (code, err_no_color) = run_in_pty(&empty, &db_dir, &["run"], &[("NO_COLOR", "1")]);
    assert_eq!(code, 1, "{err_no_color}");
    assert!(
        !err_no_color.contains('\u{1b}'),
        "NO_COLOR=1 on a terminal must suppress ANSI escapes on errors:\n{err_no_color:?}"
    );
}

#[test]
fn failed_on_init_hook_prints_failed_verb_line() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("proto");
    let db_dir = tmp.path().join("db");
    fs::create_dir_all(&dir).unwrap();
    write(
        &dir,
        "arcform.yaml",
        "\
name: hook_fail
hooks:
  on_init:
    name: setup
    command: \"exit 3\"
steps:
  - name: build
    command: \"true\"
",
    );

    let out = arc_cmd(&dir, &db_dir, &["run"]).output().unwrap();
    assert!(!out.status.success(), "expected non-zero exit");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("     Failed setup (on_init hook) in "),
        "expected Failed hook verb line:\n{stdout}"
    );
    assert!(
        stderr.contains("error: on_init hook 'setup' failed"),
        "expected hook error on stderr:\n{stderr}"
    );
}
