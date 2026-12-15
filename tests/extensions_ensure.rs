//! Integration tests for `arc extensions ensure [--dir ...] [--ext ...] [--offline] [--json]`.
//!
//! Exercises the NDJSON lifecycle event stream, exit codes (`0` ready, `1` offline/install/input
//! failure, `2` unvetted or SHA-256 pin mismatch), manifest pin checks without mutating
//! `arcform.yaml`, statically linked vetted extensions carrying a pin, Query.Farm repository
//! fingerprint healing, and plain human output mode, all deterministically without external
//! network access.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use sha2::{Digest, Sha256};

const PLATFORM: &str = "osx_arm64";
const VERSION: &str = "2.0.1";
const QF_PREFIX: &str = "https://duckdb-extensions.query.farm";
const QF_FP_1: &str = "sha256:b293ba6145db8f51f301618f59a720cb8c0c21e7efc6119aab43ea5c708947b5";
const QF_FP_2: &str = "sha256:6959de1c16b783b14d4c904f69361811f737017d79ea7078729a74ec2f7f7753";

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

fn parse_ndjson(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("invalid NDJSON line ({e}): {line:?}"))
        })
        .collect()
}

fn real_duckdb() -> PathBuf {
    if let Some(bin) = std::env::var_os("ARC_DUCKDB_RECORD_BIN") {
        return PathBuf::from(bin);
    }
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("duckdb"))
        .find(|bin| bin.is_file())
        .expect("a DuckDB 2.0 command line on PATH")
}

struct FakeEngine {
    root: tempfile::TempDir,
    script: PathBuf,
    log: PathBuf,
}

impl FakeEngine {
    fn new(body: &str) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let script = root.path().join("duckdb");
        let log = root.path().join("duckdb.log");
        let full = format!(
            "#!/bin/sh\n\
             echo \"$*\" >> '{}'\n\
             if [ \"$1\" = \"--version\" ]; then\n\
               echo 'v{VERSION} (fake) 0000000000'\n\
               exit 0\n\
             fi\n\
             SQL=\"$*\"\n\
             {body}\n\
             exit 0\n",
            log.display()
        );
        fs::write(&script, full).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        Self { root, script, log }
    }

    fn run_arc(&self, cwd: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
        cmd.current_dir(cwd)
            .args(args)
            .env("ARC_DUCKDB_BIN", &self.script)
            .env("HOME", self.root.path().join("home"))
            .env("ARCFORM_DB_DIR", self.root.path().join("db"))
            .env("ARCFORM_HISTORY_DIR", self.root.path().join("history"))
            .env_remove("ARC_ALLOW_UNTESTED_ENGINE")
            .env_remove("ARCFORM_OFFLINE");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("spawn arc")
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(&self.log)
            .map(|s| s.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }
}

/// Build the fake DuckDB shell body answering `extension_catalog_of`, `extension_platform`,
/// and `install_vetted_extension`.
fn fake_catalog_body(
    home: &Path,
    ext_rows: &[String],
    repo_rows: &[String],
    install_handler: &str,
) -> String {
    let mut catalog_prints = String::new();
    for row in ext_rows {
        catalog_prints.push_str(&format!("  printf 'arc-answer:ext\\t%s\\n' '{row}'\n"));
    }
    for row in repo_rows {
        catalog_prints.push_str(&format!("  printf 'arc-answer:repo\\t%s\\n' '{row}'\n"));
    }
    catalog_prints.push_str(&format!(
        "  printf 'arc-answer:version\\tv{VERSION}\\n'\n\
         printf 'arc-answer:platform\\t{PLATFORM}\\n'\n\
         printf 'arc-answer:ext_dir_legacy\\t\\n'\n\
         printf 'arc-answer:home_dir\\t%s\\n' '{home}'\n\
         printf 'arc-answer:env_home\\t%s\\n' '{home}'\n",
        home = home.display()
    ));

    format!(
        "case \"$SQL\" in\n\
           *\"duckdb_extension_repositories()\"*)\n\
             {catalog_prints}\
             exit 0\n\
             ;;\n\
           *\"INSTALL \"*)\n\
             {install_handler}\n\
             exit 0\n\
             ;;\n\
           *\"pragma_platform()\"*)\n\
             printf 'arc-answer:{PLATFORM}\\n'\n\
             exit 0\n\
             ;;\n\
         esac\n"
    )
}

#[test]
fn ensure_json_core_fts_already_installed_and_fresh_install() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let fts_file = home.join(format!(
        ".duckdb/extensions/v{VERSION}/{PLATFORM}/fts.duckdb_extension"
    ));
    fs::create_dir_all(fts_file.parent().unwrap()).unwrap();
    let fts_bytes = b"fake-fts-binary-bytes";
    let expected_sha = sha256_hex(fts_bytes);

    // Case 1: already installed locally -> checking, ready(already_installed), done(ok:true), exit 0.
    fs::write(&fts_file, fts_bytes).unwrap();
    let already_body = fake_catalog_body(
        &home,
        &[format!(
            "fts\ttrue\tREPOSITORY\tcore\t{}\t",
            fts_file.display()
        )],
        &[],
        "echo 'unexpected install' >&2; exit 1",
    );
    let engine = FakeEngine::new(&already_body);
    let out = engine.run_arc(
        tmp.path(),
        &["extensions", "ensure", "--ext", "fts", "--json"],
        &[],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let events = parse_ndjson(&stdout);
    assert_eq!(events.len(), 3, "events: {events:?}");
    assert_eq!(events[0]["event"], "checking");
    assert_eq!(events[0]["extension"], "fts");
    assert_eq!(events[0]["source"], "core");
    assert_eq!(events[1]["event"], "ready");
    assert_eq!(events[1]["extension"], "fts");
    assert_eq!(events[1]["source"], "core");
    assert_eq!(events[1]["status"], "already_installed");
    assert_eq!(events[1]["install_path"], fts_file.display().to_string());
    assert_eq!(events[1]["pinned"], false);
    assert_eq!(events[1]["sha256"], expected_sha);
    assert_eq!(events[2]["event"], "done");
    assert_eq!(events[2]["ok"], true);

    // Case 2: missing locally -> checking, installing, ready(installed), done(ok:true), exit 0.
    fs::remove_file(&fts_file).unwrap();
    let install_body = fake_catalog_body(
        &home,
        &["fts\tfalse\tNOT_INSTALLED\t\t\t".to_string()],
        &[],
        &format!(
            "printf 'fake-fts-binary-bytes' > '{}'\n\
             printf 'arc-answer:%s\\n' '{}'",
            fts_file.display(),
            fts_file.display()
        ),
    );
    let engine = FakeEngine::new(&install_body);
    let out = engine.run_arc(
        tmp.path(),
        &["extensions", "ensure", "--ext", "fts", "--json"],
        &[],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let events = parse_ndjson(&stdout);
    assert_eq!(events.len(), 4, "events: {events:?}");
    assert_eq!(events[0]["event"], "checking");
    assert_eq!(events[1]["event"], "installing");
    assert_eq!(events[1]["extension"], "fts");
    assert_eq!(events[1]["source"], "core");
    assert_eq!(events[2]["event"], "ready");
    assert_eq!(events[2]["status"], "installed");
    assert_eq!(events[2]["sha256"], expected_sha);
    assert_eq!(events[3]["event"], "done");
    assert_eq!(events[3]["ok"], true);
}

#[test]
fn ensure_json_unvetted_extension_exits_2_even_when_installed_locally() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let bad_file = home.join(format!(
        ".duckdb/extensions/v{VERSION}/{PLATFORM}/anofox_forecast.duckdb_extension"
    ));
    fs::create_dir_all(bad_file.parent().unwrap()).unwrap();
    fs::write(&bad_file, b"unvetted").unwrap();

    let body = fake_catalog_body(
        &home,
        &[format!(
            "anofox_forecast\ttrue\tREPOSITORY\tcommunity\t{}\t",
            bad_file.display()
        )],
        &[],
        "echo 'must never install unvetted' >&2; exit 1",
    );
    let engine = FakeEngine::new(&body);
    let out = engine.run_arc(
        tmp.path(),
        &["extensions", "ensure", "--ext", "anofox_forecast", "--json"],
        &[],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(2),
        "unvetted must exit 2:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let events = parse_ndjson(&stdout);
    assert_eq!(events.len(), 2, "events: {events:?}");
    assert_eq!(events[0]["event"], "refused");
    assert_eq!(events[0]["extension"], "anofox_forecast");
    assert_eq!(events[0]["code"], "unvetted");
    assert!(
        events[0]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("anofox_forecast"),
        "refusal message should name extension: {:?}",
        events[0]
    );
    assert_eq!(events[1]["event"], "done");
    assert_eq!(events[1]["ok"], false);
    assert!(
        !engine.calls().iter().any(|c| c.contains("INSTALL ")),
        "unvetted must never call INSTALL: {:?}",
        engine.calls()
    );
}

#[test]
fn ensure_json_pin_match_and_pin_mismatch_never_modifies_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let webbed_file = home.join(format!(
        ".duckdb/extensions/v{VERSION}/{PLATFORM}/webbed.duckdb_extension"
    ));
    fs::create_dir_all(webbed_file.parent().unwrap()).unwrap();
    let webbed_bytes = b"fake-webbed-binary";
    fs::write(&webbed_file, webbed_bytes).unwrap();
    let good_pin = sha256_hex(webbed_bytes);
    let bad_pin = "0".repeat(64);

    let body = fake_catalog_body(
        &home,
        &[format!(
            "webbed\ttrue\tREPOSITORY\tcommunity\t{}\t",
            webbed_file.display()
        )],
        &[],
        "echo 'already installed' >&2; exit 1",
    );

    // Matching pin -> exit 0, pinned: true, manifest unchanged.
    let good_dir = tmp.path().join("good_proto");
    fs::create_dir_all(&good_dir).unwrap();
    let good_yaml = format!(
        "name: pinned_good\nextensions:\n  webbed:\n    v{VERSION}:\n      {PLATFORM}: {good_pin}\nsteps:\n  - name: s\n    sql: models/s.sql\n"
    );
    fs::write(good_dir.join("arcform.yaml"), &good_yaml).unwrap();

    let engine = FakeEngine::new(&body);
    let out = engine.run_arc(
        tmp.path(),
        &[
            "extensions",
            "ensure",
            "--dir",
            good_dir.to_str().unwrap(),
            "--ext",
            "webbed",
            "--json",
        ],
        &[],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let events = parse_ndjson(&stdout);
    assert_eq!(events[1]["event"], "ready");
    assert_eq!(events[1]["source"], "community");
    assert_eq!(events[1]["status"], "already_installed");
    assert_eq!(events[1]["pinned"], true);
    assert_eq!(events[1]["sha256"], good_pin);
    assert_eq!(events[2]["event"], "done");
    assert_eq!(events[2]["ok"], true);
    assert_eq!(
        fs::read_to_string(good_dir.join("arcform.yaml")).unwrap(),
        good_yaml
    );

    // Mismatched pin -> exit 2, code: pin_mismatch naming `arc upgrade webbed`, manifest unchanged.
    let bad_dir = tmp.path().join("bad_proto");
    fs::create_dir_all(&bad_dir).unwrap();
    let bad_yaml = format!(
        "name: pinned_bad\nextensions:\n  webbed:\n    v{VERSION}:\n      {PLATFORM}: {bad_pin}\nsteps:\n  - name: s\n    sql: models/s.sql\n"
    );
    fs::write(bad_dir.join("arcform.yaml"), &bad_yaml).unwrap();

    let engine = FakeEngine::new(&body);
    let out = engine.run_arc(
        tmp.path(),
        &[
            "extensions",
            "ensure",
            "--dir",
            bad_dir.to_str().unwrap(),
            "--ext",
            "webbed",
            "--json",
        ],
        &[],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(2),
        "pin mismatch must exit 2:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let events = parse_ndjson(&stdout);
    assert_eq!(events[0]["event"], "checking");
    assert_eq!(events[1]["event"], "refused");
    assert_eq!(events[1]["extension"], "webbed");
    assert_eq!(events[1]["code"], "pin_mismatch");
    assert!(
        events[1]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("arc upgrade webbed"),
        "pin mismatch message must name arc upgrade webbed: {:?}",
        events[1]
    );
    assert_eq!(events[2]["event"], "done");
    assert_eq!(events[2]["ok"], false);
    assert_eq!(
        fs::read_to_string(bad_dir.join("arcform.yaml")).unwrap(),
        bad_yaml,
        "arc extensions ensure must never modify arcform.yaml"
    );
}

#[test]
fn ensure_json_offline_missing_and_install_failed_exit_1() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    let missing_body = fake_catalog_body(
        &home,
        &["fts\tfalse\tNOT_INSTALLED\t\t\t".to_string()],
        &[],
        "echo 'network unreachable' >&2; exit 1",
    );

    // --offline flag and ARCFORM_OFFLINE=1 both refuse with exit 1 and code offline_missing.
    for (args, env) in [
        (
            &[
                "extensions",
                "ensure",
                "--ext",
                "fts",
                "--offline",
                "--json",
            ][..],
            &[][..],
        ),
        (
            &["extensions", "ensure", "--ext", "fts", "--json"][..],
            &[("ARCFORM_OFFLINE", "1")][..],
        ),
    ] {
        let engine = FakeEngine::new(&missing_body);
        let out = engine.run_arc(tmp.path(), args, env);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(1),
            "offline missing must exit 1:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        let events = parse_ndjson(&stdout);
        assert_eq!(events[0]["event"], "checking");
        assert_eq!(events[1]["event"], "refused");
        assert_eq!(events[1]["extension"], "fts");
        assert_eq!(events[1]["code"], "offline_missing");
        assert_eq!(events[2]["event"], "done");
        assert_eq!(events[2]["ok"], false);
        assert!(
            !engine.calls().iter().any(|c| c.contains("INSTALL ")),
            "offline must not run INSTALL"
        );
    }

    // Online install failure -> exit 1, code install_failed.
    let engine = FakeEngine::new(&missing_body);
    let out = engine.run_arc(
        tmp.path(),
        &["extensions", "ensure", "--ext", "fts", "--json"],
        &[],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "install failure must exit 1:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let events = parse_ndjson(&stdout);
    assert_eq!(events[0]["event"], "checking");
    assert_eq!(events[1]["event"], "installing");
    assert_eq!(events[2]["event"], "refused");
    assert_eq!(events[2]["extension"], "fts");
    assert_eq!(events[2]["code"], "install_failed");
    assert_eq!(events[3]["event"], "done");
    assert_eq!(events[3]["ok"], false);
}

#[test]
fn ensure_json_statically_linked_pinned_finetype_skips_install_and_warns_once() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let proto_dir = tmp.path().join("store_proto");
    fs::create_dir_all(&proto_dir).unwrap();
    let pin = "a".repeat(64);
    fs::write(
        proto_dir.join("arcform.yaml"),
        format!(
            "name: store_finetype\nextensions:\n  finetype:\n    v{VERSION}:\n      {PLATFORM}: {pin}\nsteps:\n  - name: s\n    sql: models/s.sql\n    extensions:\n      - finetype\n"
        ),
    )
    .unwrap();

    let body = fake_catalog_body(
        &home,
        &["finetype\ttrue\tSTATICALLY_LINKED\t\t(BUILT-IN)\t".to_string()],
        &[],
        "echo 'must never install statically linked' >&2; exit 1",
    );
    let engine = FakeEngine::new(&body);
    let out = engine.run_arc(
        tmp.path(),
        &[
            "extensions",
            "ensure",
            "--dir",
            proto_dir.to_str().unwrap(),
            "--json",
        ],
        &[],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "statically linked pinned finetype must succeed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let events = parse_ndjson(&stdout);
    assert_eq!(events.len(), 3, "no installing event: {events:?}");
    assert_eq!(events[0]["event"], "checking");
    assert_eq!(events[1]["event"], "ready");
    assert_eq!(events[1]["extension"], "finetype");
    assert_eq!(events[1]["source"], "community");
    assert_eq!(events[1]["status"], "statically_linked");
    assert_eq!(events[1]["install_path"], "(BUILT-IN)");
    assert_eq!(events[1]["pinned"], false);
    assert!(events[1]["sha256"].is_null());
    assert_eq!(events[2]["event"], "done");
    assert_eq!(events[2]["ok"], true);
    assert!(
        stderr.contains("statically linked") && stderr.contains("finetype"),
        "expected static-link pin warning on stderr:\n{stderr}"
    );
}

#[test]
fn ensure_json_query_farm_heals_mismatched_repo_fingerprints() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let qf_file = home.join(format!(
        ".duckdb/extensions/v{VERSION}/{PLATFORM}/repositories/query_farm/textplot.duckdb_extension"
    ));
    fs::create_dir_all(qf_file.parent().unwrap()).unwrap();
    let qf_bytes = b"fake-textplot-binary";
    fs::write(&qf_file, qf_bytes).unwrap();
    let expected_sha = sha256_hex(qf_bytes);

    // Pre-existing TOFU repository with a single untrusted fingerprint -> must NOT treat as ready,
    // must trigger INSTALL (with CREATE OR REPLACE EXTENSION REPOSITORY query_farm ...).
    let tampered_repo_row = format!("query_farm\t{QF_PREFIX}\tsha256:0000000000000000");
    let install_handler = format!(
        "printf 'arc-answer:version\\tv{VERSION}\\n'\n\
         printf 'arc-answer:platform\\t{PLATFORM}\\n'\n\
         printf 'arc-answer:ext_dir_legacy\\t\\n'\n\
         printf 'arc-answer:home_dir\\t%s\\n' '{}'\n\
         printf 'arc-answer:env_home\\t%s\\n' '{}'",
        home.display(),
        home.display()
    );
    let body = fake_catalog_body(&home, &[], &[tampered_repo_row], &install_handler);
    let engine = FakeEngine::new(&body);
    let out = engine.run_arc(
        tmp.path(),
        &["extensions", "ensure", "--ext", "textplot", "--json"],
        &[],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let events = parse_ndjson(&stdout);
    assert_eq!(events.len(), 4, "must heal via installing: {events:?}");
    assert_eq!(events[0]["event"], "checking");
    assert_eq!(events[0]["source"], "query_farm");
    assert_eq!(events[1]["event"], "installing");
    assert_eq!(events[1]["source"], "query_farm");
    assert_eq!(events[2]["event"], "ready");
    assert_eq!(events[2]["status"], "installed");
    assert_eq!(events[2]["sha256"], expected_sha);
    assert_eq!(events[3]["event"], "done");
    assert_eq!(events[3]["ok"], true);
    assert!(
        engine
            .calls()
            .iter()
            .any(|c| c.contains("CREATE OR REPLACE EXTENSION REPOSITORY query_farm")),
        "expected pinned-key repo healing SQL: {:?}",
        engine.calls()
    );

    // When both pinned fingerprints match and file exists -> already_installed, no INSTALL.
    let valid_repo_row = format!("query_farm\t{QF_PREFIX}\t{QF_FP_1},{QF_FP_2}");
    let ready_body = fake_catalog_body(
        &home,
        &[],
        &[valid_repo_row],
        "echo 'should already be ready' >&2; exit 1",
    );
    let engine = FakeEngine::new(&ready_body);
    let out = engine.run_arc(
        tmp.path(),
        &["extensions", "ensure", "--ext", "textplot", "--json"],
        &[],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    let events = parse_ndjson(&stdout);
    assert_eq!(events.len(), 3, "already ready: {events:?}");
    assert_eq!(events[1]["status"], "already_installed");
    assert_eq!(events[1]["sha256"], expected_sha);
}

#[test]
fn ensure_reads_step_and_hook_extensions_from_dir_and_supports_plain_output() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let fts_file = home.join(format!(
        ".duckdb/extensions/v{VERSION}/{PLATFORM}/fts.duckdb_extension"
    ));
    fs::create_dir_all(fts_file.parent().unwrap()).unwrap();
    fs::write(&fts_file, b"fts-bytes").unwrap();

    let proto_dir = tmp.path().join("proto");
    fs::create_dir_all(&proto_dir).unwrap();
    fs::write(
        proto_dir.join("arcform.yaml"),
        "\
name: declared_proto
db: never_opened.duckdb
steps:
  - name: first
    sql: models/first.sql
    extensions:
      - json
  - name: second
    sql: models/second.sql
    extensions:
      - fts
hooks:
  on_init:
    name: init
    sql: models/init.sql
    extensions:
      - parquet
",
    )
    .unwrap();

    let body = fake_catalog_body(
        &home,
        &[
            "json\ttrue\tSTATICALLY_LINKED\t\t(BUILT-IN)\t".to_string(),
            format!("fts\ttrue\tREPOSITORY\tcore\t{}\t", fts_file.display()),
            "parquet\ttrue\tSTATICALLY_LINKED\t\t(BUILT-IN)\t".to_string(),
        ],
        &[],
        "echo 'no install expected' >&2; exit 1",
    );

    // JSON mode with --dir and no --ext ensures json, fts, parquet in first-seen order.
    let engine = FakeEngine::new(&body);
    let out = engine.run_arc(
        tmp.path(),
        &[
            "extensions",
            "ensure",
            "--dir",
            proto_dir.to_str().unwrap(),
            "--json",
        ],
        &[],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let events = parse_ndjson(&stdout);
    let ready_names: Vec<&str> = events
        .iter()
        .filter(|e| e["event"] == "ready")
        .map(|e| e["extension"].as_str().unwrap())
        .collect();
    assert_eq!(ready_names, vec!["json", "fts", "parquet"]);
    assert_eq!(events.last().unwrap()["event"], "done");
    assert_eq!(events.last().unwrap()["ok"], true);
    assert!(
        !proto_dir.join("never_opened.duckdb").exists(),
        "arc extensions ensure must never open or create a Protocol database"
    );

    // Plain mode (without --json) prints one readable status line per extension and exits 0.
    let out = engine.run_arc(
        tmp.path(),
        &["extensions", "ensure", "--dir", proto_dir.to_str().unwrap()],
        &[],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 3, "expected one line per extension:\n{stdout}");
    assert!(
        lines[0].contains("json") && lines[0].contains("statically linked"),
        "{}",
        lines[0]
    );
    assert!(
        lines[1].contains("fts") && lines[1].contains("already installed"),
        "{}",
        lines[1]
    );
    assert!(
        lines[2].contains("parquet") && lines[2].contains("statically linked"),
        "{}",
        lines[2]
    );

    // --dir pointing at a folder without arcform.yaml succeeds when --ext is explicit.
    let scratch_dir = tmp.path().join("scratch_without_manifest");
    fs::create_dir_all(&scratch_dir).unwrap();
    let out = engine.run_arc(
        tmp.path(),
        &[
            "extensions",
            "ensure",
            "--dir",
            scratch_dir.to_str().unwrap(),
            "--ext",
            "json",
            "--json",
        ],
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let events = parse_ndjson(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(events[1]["status"], "statically_linked");
    assert_eq!(events[2]["ok"], true);

    // Protocol with no declared extensions succeeds with done(ok:true) and starts no DuckDB.
    let empty_dir = tmp.path().join("empty_proto");
    fs::create_dir_all(&empty_dir).unwrap();
    fs::write(
        empty_dir.join("arcform.yaml"),
        "name: empty_proto\nsteps:\n  - name: s\n    sql: models/s.sql\n",
    )
    .unwrap();
    let engine = FakeEngine::new(&body);
    let out = engine.run_arc(
        tmp.path(),
        &[
            "extensions",
            "ensure",
            "--dir",
            empty_dir.to_str().unwrap(),
            "--json",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(0));
    let events = parse_ndjson(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["event"], "done");
    assert_eq!(events[0]["ok"], true);
    assert!(
        engine.calls().is_empty(),
        "empty declared list should not spawn DuckDB"
    );

    // Omitting both --dir and --ext defaults to the current directory.
    let engine = FakeEngine::new(&body);
    let out = engine.run_arc(&proto_dir, &["extensions", "ensure", "--json"], &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let events = parse_ndjson(&stdout);
    let ready_names: Vec<&str> = events
        .iter()
        .filter(|e| e["event"] == "ready")
        .map(|e| e["extension"].as_str().unwrap())
        .collect();
    assert_eq!(ready_names, vec!["json", "fts", "parquet"]);
    assert_eq!(events.last().unwrap()["ok"], true);

    // Nonexistent --dir with explicit --ext fails cleanly (exit 1, done ok:false) rather than
    // silently ignoring pins.
    let missing_dir = tmp.path().join("does_not_exist");
    let out = engine.run_arc(
        tmp.path(),
        &[
            "extensions",
            "ensure",
            "--dir",
            missing_dir.to_str().unwrap(),
            "--ext",
            "json",
            "--json",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(1));
    let events = parse_ndjson(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["event"], "done");
    assert_eq!(events[0]["ok"], false);
}

#[test]
fn real_duckdb_ensure_json_static_offline_and_unvetted() {
    let duckdb = real_duckdb();
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(tmp.path())
            .args(args)
            .env("ARC_DUCKDB_BIN", &duckdb)
            .env("HOME", &home)
            .env("ARCFORM_DB_DIR", tmp.path().join("db"))
            .env("ARCFORM_HISTORY_DIR", tmp.path().join("history"))
            .env_remove("ARC_ALLOW_UNTESTED_ENGINE")
            .env_remove("ARCFORM_OFFLINE")
            .output()
            .expect("spawn arc")
    };

    // 1. Statically linked `json` succeeds offline against real DuckDB v2.0.1.
    let out = run(&[
        "extensions",
        "ensure",
        "--ext",
        "json",
        "--offline",
        "--json",
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let events = parse_ndjson(&stdout);
    assert_eq!(events[0]["event"], "checking");
    assert_eq!(events[1]["event"], "ready");
    assert_eq!(events[1]["extension"], "json");
    assert_eq!(events[1]["status"], "statically_linked");
    assert_eq!(events[1]["install_path"], "(BUILT-IN)");
    assert_eq!(events[2]["event"], "done");
    assert_eq!(events[2]["ok"], true);

    // 2. Missing core extension `fts` under --offline exits 1 with code offline_missing.
    let out = run(&[
        "extensions",
        "ensure",
        "--ext",
        "fts",
        "--offline",
        "--json",
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let events = parse_ndjson(&stdout);
    assert_eq!(events[0]["event"], "checking");
    assert_eq!(events[1]["event"], "refused");
    assert_eq!(events[1]["extension"], "fts");
    assert_eq!(events[1]["code"], "offline_missing");
    assert_eq!(events[2]["event"], "done");
    assert_eq!(events[2]["ok"], false);

    // 3. Unvetted extension `anofox_forecast` exits 2 with code unvetted.
    let out = run(&["extensions", "ensure", "--ext", "anofox_forecast", "--json"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(2),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let events = parse_ndjson(&stdout);
    assert_eq!(events[0]["event"], "refused");
    assert_eq!(events[0]["extension"], "anofox_forecast");
    assert_eq!(events[0]["code"], "unvetted");
    assert_eq!(events[1]["event"], "done");
    assert_eq!(events[1]["ok"], false);
}
