//! End-to-end tests for the `frictionless_validate@1` operator through the real
//! `arc` binary.
//!
//! Two layers:
//!   - Unix stub-`uv` tests (always run): verify `FrictionlessValidate::run`
//!     spawns `uv` with the frozen script, passes `--descriptor` and optional
//!     `--rejections`, forwards stderr on success, and fails the run with stderr
//!     on a non-zero exit.
//!   - Real `uv` + `frictionless==5.19.0` tests (`#[ignore]`d): run a real
//!     `arc run` against valid, known-bad, accounted-bad, stale-entry, and
//!     version-mismatched inputs. CI runs these with `--run-ignored all` in the
//!     `test-uv-operators` job.

use std::path::Path;
use std::process::{Command, Output};

/// `uv` on PATH, or a hard failure. Only called from `#[ignore]`d tests.
fn require_uv() {
    let found = Command::new("uv")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    assert!(
        found,
        "`uv` must be on PATH: this test is #[ignore]d so an ordinary machine skips it, \
         and running it with --include-ignored claims `uv` is installed"
    );
}

const CLEAN_DESCRIPTOR: &str = r#"{
  "name": "breweries",
  "resources": [
    {
      "name": "breweries",
      "path": "breweries.parquet",
      "schema": {
        "fields": [
          { "name": "id", "type": "string", "constraints": { "minLength": 1 } },
          { "name": "opened", "type": "date" }
        ]
      }
    }
  ]
}
"#;

const BAD_DESCRIPTOR: &str = r#"{
  "name": "breweries",
  "resources": [
    {
      "name": "breweries",
      "path": "breweries.parquet",
      "schema": {
        "fields": [
          { "name": "id", "type": "string" },
          {
            "name": "opened",
            "type": "date",
            "constraints": { "pattern": "^[0-9]{4}-[0-9]{2}-[0-9]{2}$" }
          }
        ]
      }
    }
  ]
}
"#;

fn manifest(with_rejections: bool) -> String {
    let rejections_line = if with_rejections {
        "      rejections: frictionless-rejections.json\n"
    } else {
        ""
    };
    format!(
        "\
name: frictionless_fixture
engine: duckdb
db: build/fixture.duckdb
defaults:
  retry:
    max_attempts: 1
    backoff_sec: 0

steps:
  - name: validate_descriptor
    op: frictionless_validate@1
    with:
      descriptor: datapackage.json
{rejections_line}"
    )
}

fn arc_run(dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir)
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .arg("run")
        .output()
        .expect("spawn arc run")
}

#[cfg(unix)]
mod stub_uv {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn write_stub_uv(bin: &Path, exit: i32, line: &str) {
        let script =
            format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >&2\necho '{line}' >&2\nexit {exit}\n");
        let uv = bin.join("uv");
        std::fs::write(&uv, script).unwrap();
        std::fs::set_permissions(&uv, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn arc_run_with_stub(dir: &Path, bin: &Path) -> Output {
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(dir)
            .env("PATH", path)
            .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
            .arg("run")
            .output()
            .expect("spawn arc run")
    }

    #[test]
    fn arc_run_invokes_uv_with_descriptor_and_rejections_and_surfaces_stderr() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(dir.join("arcform.yaml"), manifest(true)).unwrap();
        std::fs::write(dir.join("datapackage.json"), CLEAN_DESCRIPTOR).unwrap();
        std::fs::write(
            dir.join("frictionless-rejections.json"),
            r#"{"frictionless_version": "5.19.0", "rejections": []}"#,
        )
        .unwrap();

        write_stub_uv(&bin, 0, "ACCEPTED  breweries");
        let ok = arc_run_with_stub(dir, &bin);
        let ok_stderr = String::from_utf8_lossy(&ok.stderr);
        assert!(ok.status.success(), "expected success:\n{ok_stderr}");
        assert!(
            ok_stderr.contains("frictionless_validate.py"),
            "{ok_stderr}"
        );
        assert!(ok_stderr.contains("--descriptor"), "{ok_stderr}");
        assert!(ok_stderr.contains("--rejections"), "{ok_stderr}");
        assert!(ok_stderr.contains("ACCEPTED  breweries"), "{ok_stderr}");

        // Failing exit carries stderr into the run's failure error.
        write_stub_uv(&bin, 1, "REFUSED   breweries");
        // Modify the descriptor so staleness re-triggers the step.
        std::fs::write(dir.join("datapackage.json"), BAD_DESCRIPTOR).unwrap();
        let fail = arc_run_with_stub(dir, &bin);
        let fail_stderr = String::from_utf8_lossy(&fail.stderr);
        assert!(!fail.status.success(), "expected failure:\n{fail_stderr}");
        assert!(fail_stderr.contains("REFUSED   breweries"), "{fail_stderr}");
    }
}

#[test]
#[ignore = "needs `uv` and resolves frictionless from the network: run under \
            ci.yml's test-uv-operators job, which passes --run-ignored all"]
fn valid_descriptor_passes_protocol_step() {
    require_uv();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(dir.join("arcform.yaml"), manifest(false)).unwrap();
    std::fs::write(dir.join("datapackage.json"), CLEAN_DESCRIPTOR).unwrap();

    let out = arc_run(dir);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "valid descriptor must pass:\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&out.stdout),
    );
    assert!(stderr.contains("ACCEPTED  breweries"), "{stderr}");
}

#[test]
#[ignore = "needs `uv` and resolves frictionless from the network: run under \
            ci.yml's test-uv-operators job, which passes --run-ignored all"]
fn known_bad_descriptor_fails_naming_field_pointer_and_note() {
    require_uv();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(dir.join("arcform.yaml"), manifest(false)).unwrap();
    std::fs::write(dir.join("datapackage.json"), BAD_DESCRIPTOR).unwrap();

    let out = arc_run(dir);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "known-bad descriptor must fail:\n{stderr}"
    );
    assert!(
        stderr.contains("resources[name=breweries].schema.fields[name=opened]"),
        "failure must attribute refusal to the offending field:\n{stderr}"
    );
    assert!(
        stderr.contains(r#"constraint "pattern" is not supported by type "date""#),
        "failure must carry Frictionless's refusal note:\n{stderr}"
    );
}

#[test]
#[ignore = "needs `uv` and resolves frictionless from the network: run under \
            ci.yml's test-uv-operators job, which passes --run-ignored all"]
fn rejections_list_measured_against_another_version_is_refused() {
    require_uv();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(dir.join("arcform.yaml"), manifest(true)).unwrap();
    std::fs::write(dir.join("datapackage.json"), CLEAN_DESCRIPTOR).unwrap();
    std::fs::write(
        dir.join("frictionless-rejections.json"),
        r#"{"frictionless_version": "5.18.0", "rejections": []}"#,
    )
    .unwrap();

    let out = arc_run(dir);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "rejections measured against another version must be refused:\n{stderr}"
    );
    assert!(stderr.contains("5.18.0"), "{stderr}");
    assert!(stderr.contains("5.19.0"), "{stderr}");
}

#[test]
#[ignore = "needs `uv` and resolves frictionless from the network: run under \
            ci.yml's test-uv-operators job, which passes --run-ignored all"]
fn accounted_rejection_passes_and_stale_entry_fails_when_fixed() {
    require_uv();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(dir.join("arcform.yaml"), manifest(true)).unwrap();
    std::fs::write(dir.join("datapackage.json"), BAD_DESCRIPTOR).unwrap();
    std::fs::write(
        dir.join("frictionless-rejections.json"),
        r#"{
  "frictionless_version": "5.19.0",
  "rejections": [
    {
      "package": "breweries",
      "pointer": "resources[name=breweries].schema.fields[name=opened]",
      "notes": ["constraint \"pattern\" is not supported by type \"date\""],
      "blocked_on": "Re-emit descriptor without pattern on date.",
      "reason": "Known refusal waiting on republish."
    }
  ]
}"#,
    )
    .unwrap();

    let accounted = arc_run(dir);
    let accounted_stderr = String::from_utf8_lossy(&accounted.stderr);
    assert!(
        accounted.status.success(),
        "accounted refusal must pass:\n{accounted_stderr}"
    );
    assert!(
        accounted_stderr.contains("REFUSED   breweries"),
        "accounted refusal must still be reported:\n{accounted_stderr}"
    );

    // Fix the descriptor without deleting the entry: the stale entry must now fail.
    std::fs::write(dir.join("datapackage.json"), CLEAN_DESCRIPTOR).unwrap();
    let stale = arc_run(dir);
    let stale_stderr = String::from_utf8_lossy(&stale.stderr);
    assert!(
        !stale.status.success(),
        "stale rejection entry must fail once the descriptor is accepted:\n{stale_stderr}"
    );
    assert!(
        stale_stderr.contains("ACCEPTS breweries now"),
        "{stale_stderr}"
    );
}
