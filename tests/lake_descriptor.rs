//! End to end, through the real `arc` binary: a Protocol reads a table's finished
//! descriptor from a lake with `op: lake_descriptor@1` and hands it to
//! `parquet_export`'s `carry_created_from`, with no `command:` step.
//!
//! The lake is laid out as a live one is, in a folder the test writes and serves over
//! http on 127.0.0.1: the catalogue, each run's record and each readable copy. No
//! test here reaches beyond this machine.
//!
//! Needs the `ducklake` DuckDB extension, which the step installs on first use.

use std::path::Path;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

mod common;
use common::{arc_run, arc_run_raw, step_outcome};

#[path = "../src/lake/test_server.rs"]
#[allow(dead_code)]
mod test_server;
use test_server::TestServer;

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

fn descriptor(path: &str) -> Value {
    json!({
        "name": "fips",
        "created": "2026-12-05T00:00:00Z",
        "resources": [{
            "name": "fips",
            "path": path,
            "format": "parquet",
            "schema": {"fields": [
                {"name": "code", "type": "string"},
                {"name": "name", "type": "string"},
            ]},
        }],
    })
}

/// A lake under `root`, served at `server`.
struct Lake {
    root: std::path::PathBuf,
    server: TestServer,
}

impl Lake {
    fn new(root: &Path) -> Self {
        std::fs::create_dir_all(root.join("catalog")).unwrap();
        let lake = Lake {
            root: root.to_path_buf(),
            server: TestServer::serve(root),
        };
        lake.sql(
            "CREATE SCHEMA l.meta; \
             CREATE TABLE l.meta.descriptors (table_name VARCHAR, descriptor JSON); \
             CREATE TABLE l.meta.runs (n INTEGER);",
        );
        lake
    }

    fn url(&self, key: &str) -> String {
        self.server.url(key)
    }

    fn sql(&self, sql: &str) {
        let conn = duckdb::Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "INSTALL ducklake; LOAD ducklake; \
             ATTACH 'ducklake:{r}/catalog/open.ducklake' AS l (DATA_PATH '{r}/data/'); \
             {sql} DETACH l;",
            r = self.root.display()
        ))
        .unwrap();
    }

    fn store(&self, table: &str, descriptor: &Value) {
        self.sql(&format!(
            "DELETE FROM l.meta.descriptors WHERE table_name = '{table}'; \
             INSERT INTO l.meta.descriptors VALUES ('{table}', '{}');",
            descriptor.to_string().replace('\'', "''")
        ));
    }

    /// A run committed at `at` (UTC) naming `tables`, uploading `uploaded` and
    /// listing `unchanged` keys as already published.
    fn run(
        &self,
        id: &str,
        at: &str,
        tables: &[&str],
        uploaded: &[(&str, &[u8])],
        unchanged: &[&str],
    ) {
        let record_key = format!("runs/{id}.json");
        let info = json!({
            "op": "ducklake_write",
            "run_id": id,
            "run_record": self.url(&record_key),
            "tables": tables.iter().map(|t| json!({"table": t, "rows": 2})).collect::<Vec<_>>(),
        });
        self.sql(&format!(
            "BEGIN; CALL l.set_commit_message('arcform', 'publish', extra_info => '{}'); \
             INSERT INTO l.meta.runs VALUES (1); COMMIT; \
             UPDATE __ducklake_metadata_l.ducklake_snapshot SET snapshot_time = \
             TIMESTAMPTZ '{at}+00' WHERE snapshot_id = \
             (SELECT max(snapshot_id) FROM __ducklake_metadata_l.ducklake_snapshot);",
            info.to_string().replace('\'', "''")
        ));
        let mut objects = Vec::new();
        for (key, bytes) in uploaded {
            let path = self.root.join(key);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
            objects.push(json!({
                "key": key,
                "bytes": bytes.len(),
                "sha256": format!("{:x}", Sha256::digest(bytes)),
            }));
        }
        let record = json!({"run_id": id, "steps": [{"name": "publish", "report": {
            "uploaded": objects, "unchanged": unchanged, "run_record": record_key,
        }}]});
        std::fs::create_dir_all(self.root.join("runs")).unwrap();
        std::fs::write(self.root.join(&record_key), record.to_string()).unwrap();
    }
}

/// A Protocol in a temporary folder whose lake, at `lake/`, holds `bls.soc` only.
fn project() -> (tempfile::TempDir, Lake) {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    std::fs::create_dir_all(p.join("models")).unwrap();
    std::fs::write(
        p.join("arcform.yaml"),
        manifest_yaml("lake/catalog/open.ducklake"),
    )
    .unwrap();
    std::fs::write(
        p.join("models/fips.sql"),
        "CREATE OR REPLACE TABLE fips AS \
         SELECT * FROM (VALUES ('01', 'Alabama'), ('02', 'Alaska')) t(code, name);\n",
    )
    .unwrap();
    let lake = Lake::new(&p.join("lake"));
    std::fs::write(
        p.join("described.json"),
        descriptor(&lake.url("census/fips.parquet")).to_string(),
    )
    .unwrap();
    let soc =
        json!({"name": "soc", "resources": [{"name": "soc", "path": lake.url("bls/soc.parquet")}]});
    lake.store("bls.soc", &soc);
    lake.run(
        "run-1",
        "2026-01-01 00:00:00",
        &["bls.soc"],
        &[("bls/soc.parquet", b"soc")],
        &[],
    );
    (dir, lake)
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn a_first_publish_succeeds_and_a_republish_carries_created_from_the_lake() {
    let (dir, lake) = project();
    let p = dir.path();

    // The lake holds another table, but not this one: a first publish.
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
    let mut stored = read(&p.join("described.json"));
    stored.as_object_mut().unwrap().remove("created");
    lake.store("census.fips", &stored);
    lake.run(
        "run-2",
        "2025-06-30 12:00:00",
        &["census.fips"],
        &[("census/fips.parquet", &bytes)],
        &[],
    );

    let stdout = arc_run(p);
    assert_eq!(step_outcome(&stdout, "lake"), "ran");
    let carried = read(&p.join("build/lake/fips.json"));
    assert_eq!(carried["resources"][0]["hash"], format!("sha256:{sha}"));
    assert_eq!(carried["resources"][0]["bytes"], bytes.len());
    let finished = read(&p.join("build/datapackage.json"));
    assert_eq!(
        finished["created"], "2025-06-30T12:00:00Z",
        "an unchanged republish keeps the lake's `created`"
    );
    assert_eq!(finished["resources"][0]["hash"], format!("sha256:{sha}"));

    // A later run that found the copy unchanged leaves `created` where it was.
    lake.run(
        "run-3",
        "2026-03-01 00:00:00",
        &["census.fips", "bls.soc"],
        &[],
        &["census/fips.parquet", "bls/soc.parquet"],
    );
    arc_run(p);
    assert_eq!(read(&p.join("build/lake/fips.json")), carried);
    assert_eq!(
        read(&p.join("build/datapackage.json"))["created"],
        "2025-06-30T12:00:00Z"
    );

    // Republished with other bytes, the lake's copy no longer matches the build, so
    // the build takes its own `created`.
    lake.run(
        "run-4",
        "2026-04-01 00:00:00",
        &["census.fips"],
        &[("census/fips.parquet", b"other bytes")],
        &[],
    );
    arc_run(p);
    let replaced = read(&p.join("build/lake/fips.json"));
    assert_eq!(replaced["created"], "2026-04-01T00:00:00Z");
    assert_eq!(replaced["resources"][0]["bytes"], 11);
    assert_eq!(
        read(&p.join("build/datapackage.json"))["created"],
        "2026-12-05T00:00:00Z"
    );
}

#[test]
fn an_unreachable_lake_fails_the_step() {
    let (dir, _lake) = project();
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
