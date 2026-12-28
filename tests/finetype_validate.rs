//! End-to-end tests for `finetype_validate@1` extension resolution through the real
//! `arc` binary:
//!
//! 1. With `FINETYPE_DUCKDB_EXT` unset and no `extension:` field, the step obtains the
//!    vetted community `finetype` extension itself — both passing a clean Parquet and
//!    failing closed on drift.
//! 2. A relative `extension:` resolves against the Protocol folder even when the process
//!    working directory lies outside that folder (as in `arc test --dir`).
//! 3. Missing relative `extension:` errors name the Protocol folder and say what to do.
//! 4. When DuckDB cannot install or load the community extension, the error says what to
//!    do (`INSTALL finetype FROM community`, `FINETYPE_DUCKDB_EXT`, `extension:`).

#[allow(dead_code)]
use crate::common;

use std::path::{Path, PathBuf};
use std::process::Command;

const PASS_SCHEMA: &str = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","properties":{"code":{"type":"string","minLength":2,"maxLength":2,"enum":["US","GB"]}}}"#;
const DRIFT_SCHEMA: &str = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","properties":{"code":{"type":"string","enum":["US"]}}}"#;

/// Write a tiny Parquet fixture with two rows (`US`, `GB`) under `path`.
fn write_codes_parquet(path: &Path) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let conn = duckdb::Connection::open_in_memory().unwrap();
    conn.execute_batch(&format!(
        "COPY (SELECT 'US' AS code UNION ALL SELECT 'GB') TO '{}' (FORMAT parquet);",
        path.display().to_string().replace('\'', "''")
    ))
    .unwrap();
}

/// Whether DuckDB's local extension cache holds the community `finetype` extension,
/// so tests that unset `FINETYPE_DUCKDB_EXT` can run offline without needing network.
fn community_finetype_cached_or_skip() -> bool {
    if let Ok(conn) = duckdb::Connection::open_in_memory()
        && conn.execute_batch("LOAD finetype;").is_ok()
    {
        return true;
    }
    assert!(
        std::env::var_os("ARCFORM_REQUIRE_FINETYPE_EXT").is_none(),
        "ARCFORM_REQUIRE_FINETYPE_EXT is set, so this run promised the community finetype \
         extension in DuckDB's local cache, but `LOAD finetype` failed"
    );
    eprintln!("skipping community finetype_validate test: finetype is not in DuckDB's cache");
    false
}

/// Locate a built `finetype.duckdb_extension` file on this machine for tests that need
/// to copy a real extension binary into a Protocol folder, or return `None` to skip
/// when offline without one (unless `ARCFORM_REQUIRE_FINETYPE_EXT` promised it).
fn local_finetype_ext_or_skip() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("FINETYPE_DUCKDB_EXT") {
        let path = PathBuf::from(&p);
        if path.exists() {
            return Some(path);
        }
    }
    // Check DuckDB's local extension cache (no network required when already installed).
    if let Ok(conn) = duckdb::Connection::open_in_memory()
        && conn.execute_batch("LOAD finetype;").is_ok()
        && let Ok(install_path) = conn.query_row(
            "SELECT install_path FROM duckdb_extensions() WHERE extension_name = 'finetype'",
            [],
            |row| row.get::<_, String>(0),
        )
    {
        let path = PathBuf::from(install_path);
        if path.exists() {
            return Some(path);
        }
    }
    assert!(
        std::env::var_os("ARCFORM_REQUIRE_FINETYPE_EXT").is_none(),
        "ARCFORM_REQUIRE_FINETYPE_EXT is set, so this run promised a finetype DuckDB extension, \
         but neither FINETYPE_DUCKDB_EXT nor DuckDB's local extension cache holds one"
    );
    eprintln!("skipping finetype_validate test: no local finetype DuckDB extension installed");
    None
}

/// A Protocol with `finetype_validate@1` and no `extension:` runs when
/// `FINETYPE_DUCKDB_EXT` is unset: clean data passes, drifted data fails closed.
#[test]
#[ignore = "reads the community finetype build from DuckDB's cache; release.yml runs it against the live registry"]
fn finetype_validate_runs_with_env_var_unset() {
    if !community_finetype_cached_or_skip() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let proto = root.path().join("proto");
    std::fs::create_dir_all(&proto).unwrap();
    write_codes_parquet(&proto.join("build/data.parquet"));
    std::fs::write(proto.join("schema.json"), PASS_SCHEMA).unwrap();
    std::fs::write(
        proto.join("arcform.yaml"),
        r#"name: unset_env
db: data.duckdb
steps:
  - name: validate
    op: finetype_validate@1
    with:
      parquet: build/data.parquet
      schema: schema.json
"#,
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(&proto)
        .env("ARCFORM_DB_DIR", root.path().join("arc-db"))
        .env_remove("FINETYPE_DUCKDB_EXT")
        .arg("run")
        .output()
        .expect("spawn arc run");
    assert!(
        out.status.success(),
        "clean finetype_validate should pass with FINETYPE_DUCKDB_EXT unset:\nstdout:\n{}\nstderr:\n{}",
        common::strip_ansi(&String::from_utf8_lossy(&out.stdout)),
        common::strip_ansi(&String::from_utf8_lossy(&out.stderr)),
    );

    // Pair with a drifting schema so the test cannot be satisfied by a no-op validator.
    std::fs::write(proto.join("schema.json"), DRIFT_SCHEMA).unwrap();
    let drift = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(&proto)
        .env("ARCFORM_DB_DIR", root.path().join("arc-db"))
        .env_remove("FINETYPE_DUCKDB_EXT")
        .args(["run", "--force"])
        .output()
        .expect("spawn arc run --force");
    assert!(
        !drift.status.success(),
        "drifted finetype_validate must fail with FINETYPE_DUCKDB_EXT unset"
    );
    let combined = format!(
        "{}\n{}",
        common::strip_ansi(&String::from_utf8_lossy(&drift.stdout)),
        common::strip_ansi(&String::from_utf8_lossy(&drift.stderr)),
    );
    assert!(
        combined.contains("'GB' ×1 [enum]"),
        "drift refusal should name the offending value and clause; got:\n{combined}"
    );
}

/// A relative `extension:` resolves against the Protocol folder when the step runs
/// from a working directory outside the Protocol (`arc test --dir`).
///
/// `FINETYPE_DUCKDB_EXT` is unset AND `HOME` points at a regular file so DuckDB cannot
/// fall back to its community cache — proving the relative file inside the Protocol
/// folder is what was loaded.
#[test]
fn finetype_validate_relative_extension_runs_from_outside_cwd() {
    let Some(ext_src) = local_finetype_ext_or_skip() else {
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let proto = root.path().join("proto");
    let elsewhere = root.path().join("elsewhere");
    std::fs::create_dir_all(proto.join("ext")).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();
    let bad_home = root.path().join("not-a-dir");
    std::fs::write(&bad_home, b"not a directory").unwrap();

    // Place the extension inside the Protocol folder under its canonical DuckDB name;
    // nothing exists under `elsewhere/ext/`.
    std::fs::copy(&ext_src, proto.join("ext/finetype.duckdb_extension")).unwrap();
    write_codes_parquet(&proto.join("testdata/data.parquet"));
    {
        let drifted = proto.join("testdata/drifted.parquet");
        let conn = duckdb::Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "COPY (SELECT 'US' AS code UNION ALL SELECT 'ZZ') TO '{}' (FORMAT parquet);",
            drifted.display().to_string().replace('\'', "''")
        ))
        .unwrap();
    }
    std::fs::write(proto.join("schema.json"), PASS_SCHEMA).unwrap();
    std::fs::write(
        proto.join("arcform.yaml"),
        r#"name: rel_ext
db: data.duckdb
steps:
  - name: fetch_data
    op: http_fetch@1
    with:
      url: http://127.0.0.1:9/never
      out: build/data.parquet
  - name: validate
    op: finetype_validate@1
    with:
      parquet: build/data.parquet
      schema: schema.json
      extension: ext/finetype.duckdb_extension
"#,
    )
    .unwrap();
    std::fs::write(
        proto.join("tests.yaml"),
        r#"- name: relative extension passes clean data
  risk: bad codes publish
  fixtures:
    fetch_data: testdata/data.parquet
- name: relative extension refuses drifted data
  risk: an unknown code passes the gate
  fixtures:
    fetch_data: testdata/drifted.parquet
  expect:
    fails_with: "'ZZ' ×1 [enum]"
"#,
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(&elsewhere)
        .env("ARCFORM_DB_DIR", root.path().join("arc-db"))
        .env("HOME", &bad_home)
        .env_remove("FINETYPE_DUCKDB_EXT")
        .arg("test")
        .arg("--dir")
        .arg(&proto)
        .output()
        .expect("spawn arc test --dir");
    let stdout = common::strip_ansi(&String::from_utf8_lossy(&out.stdout));
    let stderr = common::strip_ansi(&String::from_utf8_lossy(&out.stderr));
    assert!(
        out.status.success(),
        "arc test --dir with relative extension should pass from outside cwd:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("2 passed, 0 failed"), "{stdout}");
}

/// A missing relative `extension:` fails from an outside working directory with an error
/// that names the Protocol folder and says what to do.
#[test]
fn finetype_validate_missing_relative_extension_names_protocol_folder_from_outside_cwd() {
    let root = tempfile::tempdir().unwrap();
    let proto = root.path().join("proto");
    let elsewhere = root.path().join("elsewhere");
    std::fs::create_dir_all(&proto).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();

    write_codes_parquet(&proto.join("testdata/data.parquet"));
    std::fs::write(proto.join("schema.json"), PASS_SCHEMA).unwrap();
    std::fs::write(
        proto.join("arcform.yaml"),
        r#"name: missing_rel_ext
db: data.duckdb
steps:
  - name: fetch_data
    op: http_fetch@1
    with:
      url: http://127.0.0.1:9/never
      out: build/data.parquet
  - name: validate
    op: finetype_validate@1
    with:
      parquet: build/data.parquet
      schema: schema.json
      extension: ext/missing.duckdb_extension
"#,
    )
    .unwrap();
    std::fs::write(
        proto.join("tests.yaml"),
        r#"- name: missing relative extension
  risk: bad config
  fixtures:
    fetch_data: testdata/data.parquet
"#,
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(&elsewhere)
        .env("ARCFORM_DB_DIR", root.path().join("arc-db"))
        .env_remove("FINETYPE_DUCKDB_EXT")
        .arg("test")
        .arg("--dir")
        .arg(&proto)
        .output()
        .expect("spawn arc test --dir");
    assert!(
        !out.status.success(),
        "missing relative extension must fail"
    );
    let combined = format!(
        "{}\n{}",
        common::strip_ansi(&String::from_utf8_lossy(&out.stdout)),
        common::strip_ansi(&String::from_utf8_lossy(&out.stderr)),
    );
    assert!(
        combined.contains("ext/missing.duckdb_extension"),
        "error should name the missing relative path; got:\n{combined}"
    );
    assert!(
        combined.contains("resolved relative to Protocol folder"),
        "error should explain the path was resolved against the Protocol folder; got:\n{combined}"
    );
    assert!(
        combined.contains("FINETYPE_DUCKDB_EXT"),
        "error should name FINETYPE_DUCKDB_EXT as an alternative; got:\n{combined}"
    );
}

/// When neither `extension:` nor `FINETYPE_DUCKDB_EXT` is set and DuckDB cannot load or
/// install the community extension, the error tells the user what to do.
#[test]
fn finetype_validate_community_failure_says_what_to_do() {
    let root = tempfile::tempdir().unwrap();
    let proto = root.path().join("proto");
    std::fs::create_dir_all(&proto).unwrap();
    let bad_home = root.path().join("not-a-dir");
    std::fs::write(&bad_home, b"not a directory").unwrap();

    write_codes_parquet(&proto.join("build/data.parquet"));
    std::fs::write(proto.join("schema.json"), PASS_SCHEMA).unwrap();
    std::fs::write(
        proto.join("arcform.yaml"),
        r#"name: community_fail
db: data.duckdb
steps:
  - name: validate
    op: finetype_validate@1
    with:
      parquet: build/data.parquet
      schema: schema.json
"#,
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(&proto)
        .env("ARCFORM_DB_DIR", root.path().join("arc-db"))
        .env("HOME", &bad_home)
        .env_remove("FINETYPE_DUCKDB_EXT")
        .arg("run")
        .output()
        .expect("spawn arc run");
    assert!(
        !out.status.success(),
        "run must fail when community extension cannot be loaded or installed"
    );
    let combined = format!(
        "{}\n{}",
        common::strip_ansi(&String::from_utf8_lossy(&out.stdout)),
        common::strip_ansi(&String::from_utf8_lossy(&out.stderr)),
    );
    assert!(
        combined.contains("INSTALL finetype FROM community"),
        "error must name the DuckDB install command; got:\n{combined}"
    );
    assert!(
        combined.contains("FINETYPE_DUCKDB_EXT"),
        "error must name FINETYPE_DUCKDB_EXT; got:\n{combined}"
    );
    assert!(
        combined.contains("extension:"),
        "error must name `extension:`; got:\n{combined}"
    );
}
