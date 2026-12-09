//! End-to-end: `arc run` picks its target from `--target`, or from `ARC_TARGET` when the
//! flag is not given, through the real `arc` binary.

use std::path::Path;
use std::process::Command;

/// A Protocol with one command step and one target, `prod`, in `root/p`.
fn protocol(root: &Path) -> std::path::PathBuf {
    let p = root.join("p");
    std::fs::create_dir_all(&p).unwrap();
    std::fs::write(
        p.join("arcform.yaml"),
        "name: t\ntargets:\n  prod: {}\nsteps:\n  - name: s\n    command: \"true\"\n",
    )
    .unwrap();
    p
}

/// `arc run <args>` in `p` with `ARC_TARGET` set to `target`, or unset: (exit code, stderr).
fn arc_run(root: &Path, args: &[&str], target: Option<&str>) -> (Option<i32>, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
    cmd.arg("run")
        .args(args)
        .current_dir(root.join("p"))
        .env("ARCFORM_DB_DIR", root.join("arc-db"))
        .env_remove("ARC_PUBLISH")
        .env_remove("ARC_TARGET");
    if let Some(target) = target {
        cmd.env("ARC_TARGET", target);
    }
    let out = cmd.output().expect("spawn arc run");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The newest run log's `run.target`.
fn recorded_target(p: &Path) -> Option<String> {
    let runs = p.join("build/.arcform/runs");
    let mut logs: Vec<_> = std::fs::read_dir(runs)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|f| f.extension().is_some_and(|x| x == "json"))
        .collect();
    logs.sort_by_key(|f| std::fs::metadata(f).unwrap().modified().unwrap());
    let log: serde_json::Value =
        serde_json::from_slice(&std::fs::read(logs.last().unwrap()).unwrap()).unwrap();
    log["run"]["target"].as_str().map(str::to_string)
}

#[test]
fn arc_target_picks_the_target_when_no_flag_does() {
    let root = tempfile::tempdir().unwrap();
    let p = protocol(root.path());

    let (code, stderr) = arc_run(root.path(), &[], Some("prod"));
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(recorded_target(&p).as_deref(), Some("prod"));

    // A target ARC_TARGET names that the manifest does not declare is refused.
    let (code, stderr) = arc_run(root.path(), &[], Some("nope"));
    assert_ne!(code, Some(0), "an undeclared ARC_TARGET ran:\n{stderr}");
    assert!(stderr.contains("nope"), "{stderr}");

    // --preflight-assets selects the target too, so it refuses the same undeclared one.
    let (code, stderr) = arc_run(root.path(), &["--preflight-assets"], Some("nope"));
    assert_ne!(
        code,
        Some(0),
        "preflight took an undeclared ARC_TARGET:\n{stderr}"
    );
    assert!(stderr.contains("nope"), "{stderr}");
    let (code, stderr) = arc_run(root.path(), &["--preflight-assets"], Some("prod"));
    assert_eq!(code, Some(0), "{stderr}");

    // The flag outranks the variable, and an empty variable means no target.
    let (code, stderr) = arc_run(root.path(), &["--target", "prod"], Some("nope"));
    assert_eq!(code, Some(0), "{stderr}");
    let (code, stderr) = arc_run(root.path(), &["--force"], Some(""));
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(recorded_target(&p), None);
}
