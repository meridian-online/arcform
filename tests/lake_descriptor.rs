//! End to end, through the real `arc` binary: a Protocol reads a table's finished
//! descriptor from a lake with `op: lake_descriptor@1` and hands it to
//! `parquet_export`'s `carry_created_from`, with no `command:` step.
//!
//! The lake is a local catalogue file and manifest the test writes, so no test here
//! reaches the network except the one that points at a closed port.
//!
//! Needs the `ducklake` DuckDB extension, which the step installs on first use.

use std::path::Path;

use sha2::{Digest, Sha256};

mod common;
use common::{arc_run, arc_run_raw, step_outcome};

const PATH: &str = "https://example.test/census/fips.parquet";

fn manifest_yaml(catalog: &str) -> String {
    format!(
        "\
name: lake_descriptor_demo
engine: duckdb
steps:
  - name: lake
    op: lake_descriptor@1
    with:
      catalog: {catalog}
      manifest: lake/manifest.json
      table: census.fips
      out: build/lake/fips.json
      all: build/lake/all.json
  - name: build
    sql: models/fips.sql
  - name: export
    op: parquet_export@1
    with:
      input: fips
      dest: build/fips.parquet
      order_by: code
      descriptor: described.json
      descriptor_out: build/datapackage.json
      carry_created_from: build/lake/fips.json
"
    )
}

fn descriptor() -> serde_json::Value {
    serde_json::json!({
        "name": "fips",
        "created": "2026-12-05T00:00:00Z",
        "resources": [{
            "name": "fips",
            "path": PATH,
            "format": "parquet",
            "schema": {"fields": [
                {"name": "code", "type": "string"},
                {"name": "name", "type": "string"},
            ]},
        }],
    })
}

/// A Protocol whose lake, at `lake/`, holds `rows` (table name, stored descriptor) in
/// `meta.descriptors` and `manifest` beside it.
fn project(rows: &[(&str, serde_json::Value)], manifest: &serde_json::Value) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    std::fs::create_dir_all(p.join("models")).unwrap();
    std::fs::write(p.join("arcform.yaml"), manifest_yaml("lake/open.ducklake")).unwrap();
    std::fs::write(
        p.join("models/fips.sql"),
        "CREATE OR REPLACE TABLE fips AS \
         SELECT * FROM (VALUES ('01', 'Alabama'), ('02', 'Alaska')) t(code, name);\n",
    )
    .unwrap();
    std::fs::write(p.join("described.json"), descriptor().to_string()).unwrap();
    write_lake(p, rows, manifest);
    dir
}

fn write_lake(p: &Path, rows: &[(&str, serde_json::Value)], manifest: &serde_json::Value) {
    let lake = p.join("lake");
    let _ = std::fs::remove_dir_all(&lake);
    std::fs::create_dir_all(&lake).unwrap();
    let conn = duckdb::Connection::open_in_memory().unwrap();
    conn.execute_batch(&format!(
        "INSTALL ducklake; LOAD ducklake; \
         ATTACH 'ducklake:{d}/open.ducklake' AS l (DATA_PATH '{d}/data/'); \
         CREATE SCHEMA l.meta; \
         CREATE TABLE l.meta.descriptors (table_name VARCHAR, descriptor JSON);",
        d = lake.display()
    ))
    .unwrap();
    for (table, d) in rows {
        conn.execute(
            "INSERT INTO l.meta.descriptors VALUES (?, ?)",
            [table.to_string(), d.to_string()],
        )
        .unwrap();
    }
    conn.execute_batch("DETACH l").unwrap();
    std::fs::write(lake.join("manifest.json"), manifest.to_string()).unwrap();
}

fn read(path: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn a_first_publish_succeeds_and_a_republish_carries_created_from_the_lake() {
    // The lake holds another table, but not this one: a first publish.
    let other = serde_json::json!({"name": "soc", "resources": [{"name": "soc", "path": "https://example.test/bls/soc.parquet"}]});
    let manifest = serde_json::json!({"datasets": {
        "bls/soc": {"url": "https://example.test/bls/soc.parquet", "bytes": 1, "published": "2026-01-01T00:00:00Z", "sha256": "00".repeat(32)},
    }});
    let dir = project(&[("bls.soc", other.clone())], &manifest);
    let p = dir.path();

    let (code, stdout, stderr) = arc_run_raw(p);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(step_outcome(&stdout, "lake"), "ran");
    assert!(!p.join("build/lake/fips.json").exists());
    assert!(
        stderr.contains("first publish") && !stderr.contains("does not appear to have produced"),
        "a first publish is said once, as itself, not as a missing output:\n{stderr}"
    );
    assert_eq!(
        read(&p.join("build/datapackage.json"))["created"],
        "2026-12-05T00:00:00Z",
        "a first publish keeps the descriptor's own `created`"
    );
    let all = read(&p.join("build/lake/all.json"));
    assert_eq!(
        all.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["bls.soc"]
    );

    // Publish that very file to the lake, earlier, and run again.
    let bytes = std::fs::read(p.join("build/fips.parquet")).unwrap();
    let sha = format!("{:x}", Sha256::digest(&bytes));
    let mut stored = descriptor();
    stored.as_object_mut().unwrap().remove("created");
    let manifest = serde_json::json!({"datasets": {
        "bls/soc": manifest["datasets"]["bls/soc"],
        "census/fips": {"url": PATH, "bytes": bytes.len(), "published": "2025-06-30T12:00:00Z", "sha256": sha},
    }});
    write_lake(p, &[("bls.soc", other), ("census.fips", stored)], &manifest);

    let stdout = arc_run(p);
    assert_eq!(step_outcome(&stdout, "lake"), "ran");
    assert_eq!(
        read(&p.join("build/lake/fips.json"))["resources"][0]["hash"],
        format!("sha256:{sha}")
    );
    let finished = read(&p.join("build/datapackage.json"));
    assert_eq!(
        finished["created"], "2025-06-30T12:00:00Z",
        "an unchanged republish keeps the lake's `created`"
    );
    assert_eq!(finished["resources"][0]["hash"], format!("sha256:{sha}"));
}

#[test]
fn an_unreachable_lake_fails_the_step() {
    let dir = project(&[], &serde_json::json!({"datasets": {}}));
    let p = dir.path();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    std::fs::write(
        p.join("arcform.yaml"),
        manifest_yaml(&format!("http://127.0.0.1:{port}/open.ducklake")),
    )
    .unwrap();
    let (code, stdout, stderr) = arc_run_raw(p);
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("lake_descriptor") || stdout.contains("lake_descriptor"),
        "the failure names the step's operator:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(!p.join("build/datapackage.json").exists());
}
