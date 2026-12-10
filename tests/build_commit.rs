//! `arc --version` names the commit arc was built from, so two builds of one crate version
//! that behave differently are told apart. The commit is checked against git itself, run
//! now on this checkout: a build script that kept a stale commit after `HEAD` moved fails.

use std::path::Path;
use std::process::Command;

/// What git says about this checkout: the full `HEAD` commit, with `-dirty` when a path
/// that goes into the binary (`BUILT_FROM` in `build.rs`) differs from it. `None` when git cannot answer here, or the
/// crate is not the top of a git working tree (a packaged copy), so the commit is unknown.
fn checkout_commit() -> Option<String> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8(out.stdout).unwrap().trim().to_string())
    };
    let top = git(&["rev-parse", "--show-toplevel"])?;
    if std::fs::canonicalize(top).ok()? != std::fs::canonicalize(dir).ok()? {
        return None;
    }
    let sha = git(&["rev-parse", "HEAD"])?;
    let status = git(&[
        "status",
        "--porcelain",
        "--",
        "src",
        "skills",
        "operators",
        "Cargo.toml",
        "Cargo.lock",
        "build.rs",
    ])?;
    Some(if status.is_empty() {
        sha
    } else {
        format!("{sha}-dirty")
    })
}

#[test]
fn arc_version_names_the_commit_it_was_built_from() {
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success(), "arc --version failed: {out:?}");
    let line = String::from_utf8(out.stdout).unwrap();
    let version = env!("CARGO_PKG_VERSION");
    // CI and development both build from a git checkout, so the commit is known here.
    let commit = checkout_commit().expect("tests run from a git checkout of arcform");
    let dirty = if commit.ends_with("-dirty") {
        "-dirty"
    } else {
        ""
    };
    assert_eq!(
        line.trim_end(),
        format!("arc {version} ({}{dirty})", &commit[..12])
    );
}
