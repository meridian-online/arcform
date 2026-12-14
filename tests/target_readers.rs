//! End-to-end: the verbs that read a Protocol's database or its run logs take a target
//! as `arc run` does, from `--target`, else `ARC_TARGET`, through the real `arc` binary.
//!
//!   1. **database** — `arc sql query`, `arc table describe` and `arc chart check` read
//!      the database a run on the chosen target uses, and refuse a target the manifest
//!      does not declare;
//!   2. **run logs** — `arc runs show`, `arc report write` and `arc report check` take the newest run on the
//!      chosen target, and `arc runs show` refuses a run id of another target's run.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// A Protocol with one command step, a top-level database `run.duckdb`, and two targets:
/// `prod` on `prod.duckdb` and `staging` on `staging.duckdb`.
const MANIFEST: &str = "name: t\ndb: run.duckdb\ntargets:\n  prod:\n    db: prod.duckdb\n  staging:\n    db: staging.duckdb\nsteps:\n  - name: s\n    command: \"true\"\n";

fn protocol() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("arcform.yaml"), MANIFEST).unwrap();
    dir
}

/// `arc <args>` in `dir`, with `ARC_TARGET` set to `target` or unset, and `stdin` on its
/// standard input.
fn arc(dir: &Path, args: &[&str], target: Option<&str>, stdin: &str) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
    cmd.args(args)
        .current_dir(dir)
        .env("ARCFORM_HISTORY_DIR", dir.join(".history"))
        .env("ARCFORM_DB_DIR", dir.join(".db"))
        .env_remove("ARC_PUBLISH")
        .env_remove("ARC_TARGET")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(target) = target {
        cmd.env("ARC_TARGET", target);
    }
    let mut child = cmd.spawn().expect("spawn arc");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().expect("wait for arc")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The `label` `SELECT label FROM t` returns, read by `arc sql query <args>`.
fn label(dir: &Path, args: &[&str], target: Option<&str>) -> String {
    let mut all = vec!["sql", "query", "SELECT label FROM t"];
    all.extend_from_slice(args);
    let out = arc(dir, &all, target, "");
    assert!(out.status.success(), "{}", text(&out.stderr));
    let answer: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    answer["results"][0]["rows"][0][0]
        .as_str()
        .unwrap_or_else(|| panic!("no label in {answer}"))
        .to_string()
}

#[test]
fn the_database_readers_read_the_chosen_targets_database() {
    let dir = protocol();
    let p = dir.path();
    duckdb::Connection::open(p.join("run.duckdb"))
        .unwrap()
        .execute_batch("CREATE TABLE t AS SELECT 'none' AS label")
        .unwrap();
    duckdb::Connection::open(p.join("prod.duckdb"))
        .unwrap()
        .execute_batch("CREATE TABLE t AS SELECT 'prod' AS label, 1 AS prod_only")
        .unwrap();

    // `arc sql query`: no target, the flag, the variable, and the flag over the variable.
    assert_eq!(label(p, &[], None), "none");
    assert_eq!(label(p, &["--target", "prod"], None), "prod");
    assert_eq!(label(p, &[], Some("prod")), "prod");
    assert_eq!(label(p, &["--target", "prod"], Some("staging")), "prod");
    assert_eq!(
        label(p, &[], Some("")),
        "none",
        "an empty ARC_TARGET is no target"
    );

    // A target the manifest does not declare is refused, and one whose database has not
    // been made yet is told how to make it.
    let out = arc(
        p,
        &["sql", "query", "SELECT 1", "--target", "nope"],
        None,
        "",
    );
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("'nope' is not declared"),
        "{}",
        text(&out.stderr)
    );
    let out = arc(p, &["sql", "query", "SELECT 1"], Some("staging"), "");
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("arc run --target staging"),
        "{}",
        text(&out.stderr)
    );

    // `arc table describe` describes the target's table.
    let out = arc(p, &["table", "describe", "t", "--target", "prod"], None, "");
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).contains("prod_only"),
        "{}",
        text(&out.stdout)
    );
    let out = arc(p, &["table", "describe", "t"], None, "");
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        !text(&out.stdout).contains("prod_only"),
        "{}",
        text(&out.stdout)
    );

    // `arc chart check` holds a chart to the target's columns.
    std::fs::create_dir_all(p.join("charts")).unwrap();
    std::fs::write(
        p.join("charts/c.yaml"),
        "plot:\n  - mark: barY\n    data: { from: t }\n    x: label\n    y: prod_only\n",
    )
    .unwrap();
    let out = arc(p, &["chart", "check"], None, "");
    assert!(!out.status.success(), "the untargeted t has no prod_only");
    assert!(
        text(&out.stdout).contains("prod_only"),
        "{}",
        text(&out.stdout)
    );
    let out = arc(p, &["chart", "check"], Some("prod"), "");
    assert!(
        out.status.success(),
        "{}{}",
        text(&out.stdout),
        text(&out.stderr)
    );

    // `arc step describe` loads the manifest on the target, so it refuses an undeclared one.
    let out = arc(p, &["step", "describe", "s", "--target", "nope"], None, "");
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("nope"), "{}", text(&out.stderr));
}

/// The id `arc runs show <args>` prints on its `run` line.
fn shown_run(dir: &Path, args: &[&str], target: Option<&str>) -> Output {
    let mut all = vec!["runs", "show"];
    all.extend_from_slice(args);
    arc(dir, &all, target, "")
}

fn run_line(out: &Output) -> String {
    assert!(out.status.success(), "{}", text(&out.stderr));
    text(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("run").map(|r| r.trim().to_string()))
        .unwrap_or_else(|| panic!("no run line in {}", text(&out.stdout)))
}

/// Run the Protocol (on `target`, when given) and return the run's id.
fn run_on(dir: &Path, target: Option<&str>) -> String {
    let mut args = vec!["run", "--force"];
    if let Some(name) = target {
        args.extend(["--target", name]);
    }
    let out = arc(dir, &args, None, "");
    assert!(out.status.success(), "{}", text(&out.stderr));
    run_line(&shown_run(dir, &[], None))
}

#[test]
fn the_run_log_readers_take_the_newest_run_on_the_chosen_target() {
    let dir = protocol();
    let p = dir.path();
    let prod = run_on(p, Some("prod"));
    // Run ids sort by the second they start in, so the next run starts in a later one.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let untargeted = run_on(p, None);
    assert_ne!(prod, untargeted);

    // With no target, the newest run of any target; with one, the newest run on it.
    assert_eq!(run_line(&shown_run(p, &[], None)), untargeted);
    assert_eq!(run_line(&shown_run(p, &["--target", "prod"], None)), prod);
    assert_eq!(run_line(&shown_run(p, &[], Some("prod"))), prod);
    assert_eq!(run_line(&shown_run(p, &[&prod], Some("prod"))), prod);

    // A target with no run, and a run id of another target's run, are refused.
    let out = shown_run(p, &["--target", "staging"], None);
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("has not run on target staging"),
        "{}",
        text(&out.stderr)
    );
    let out = shown_run(p, &[&untargeted, "--target", "prod"], None);
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("ran on no target, not on target prod"),
        "{}",
        text(&out.stderr)
    );

    // `arc report write` and `arc report check` validate against the newest run on the
    // chosen target and its database: here `charts/c.yaml` reads a column only prod's `t`
    // has, and the untargeted run is newer than prod's.
    duckdb::Connection::open(p.join("run.duckdb"))
        .unwrap()
        .execute_batch("CREATE TABLE t AS SELECT 'none' AS label")
        .unwrap();
    duckdb::Connection::open(p.join("prod.duckdb"))
        .unwrap()
        .execute_batch("CREATE TABLE t AS SELECT 'prod' AS label, 1 AS prod_only")
        .unwrap();
    std::fs::create_dir_all(p.join("charts")).unwrap();
    std::fs::write(
        p.join("charts/c.yaml"),
        "plot:\n  - mark: barY\n    data: { from: t }\n    x: label\n    y: prod_only\n",
    )
    .unwrap();

    let bound_md = "The answer.\n\n![Chart](charts/c.yaml)\n";
    let report = |args: &[&str], env_target: Option<&str>, markdown: &str| {
        let mut all = vec!["report", "write"];
        all.extend_from_slice(args);
        arc(p, &all, env_target, markdown)
    };
    for (args, env_target) in [(&["--target", "prod"][..], None), (&[][..], Some("prod"))] {
        let out = report(args, env_target, bound_md);
        assert!(
            out.status.success(),
            "{args:?} {env_target:?}: {}",
            text(&out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(p.join("report.md")).unwrap(),
            bound_md
        );

        let mut check_args = vec!["report", "check"];
        check_args.extend_from_slice(args);
        let checked = arc(p, &check_args, env_target, "");
        assert!(
            checked.status.success(),
            "report check {args:?} {env_target:?}: {}{}",
            text(&checked.stdout),
            text(&checked.stderr)
        );
    }

    let untargeted_md = "# Untargeted attempt\n\n![Chart](charts/c.yaml)\n";
    let untargeted_write = report(&[], None, untargeted_md);
    assert!(
        !untargeted_write.status.success(),
        "the untargeted run's t has no prod_only"
    );
    assert!(
        text(&untargeted_write.stderr).contains("prod_only"),
        "{}",
        text(&untargeted_write.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(p.join("report.md")).unwrap(),
        bound_md
    );

    let untargeted_check = arc(p, &["report", "check"], None, "");
    assert!(
        !untargeted_check.status.success(),
        "untargeted report check must fail when prod_only is missing"
    );
    assert!(
        text(&untargeted_check.stdout).contains("prod_only"),
        "{}",
        text(&untargeted_check.stdout)
    );
}
