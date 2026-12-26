//! Integration tests for:
//! - repeatable `--secret` on `arc operation record` (CLI + MCP),
//! - comment-preserving in-place `arc operation update` (CLI + MCP),
//! - `arcform::spec::ensure_manifest_secret`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Command, Output};

use arcform::spec::{
    LocalHistory, Manifest, OperationRequest, ServiceSecret, ServiceSecretType,
    ensure_manifest_secret, operation_model,
};
use serde_json::{Map, Value, json};

const MANIFEST_WITH_SECRETS: &str = "\
# Protocol header comment (must survive edits).
name: shop
engine: duckdb
db: shop.duckdb

# Service credentials declared at top level.
secrets:
  prod_s3:
    type: s3
    region: ap-southeast-2
    env:
      key_id: PROD_S3_KEY_ID
      secret: PROD_S3_SECRET
  backup_gcs:
    type: gcs
    env:
      key_id: BACKUP_GCS_KEY_ID
      secret: BACKUP_GCS_SECRET

steps:
  # First step comment.
  - name: load_orders
    sql: models/01_orders.sql
";

const ORDERS_SQL: &str = "\
CREATE OR REPLACE TABLE orders AS
SELECT * FROM (VALUES (1, 50), (2, 150), (3, 300)) AS t(id, amount);
";

const LATER_SQL: &str = "\
CREATE OR REPLACE TABLE downstream AS
SELECT * FROM orders;
";

struct Protocol {
    _root: tempfile::TempDir,
    dir: PathBuf,
    history: PathBuf,
}

impl Protocol {
    fn new(manifest: &str) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("shop");
        let history = root.path().join("history");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(dir.join("arcform.yaml"), manifest).unwrap();
        std::fs::write(dir.join("models/01_orders.sql"), ORDERS_SQL).unwrap();
        Protocol {
            _root: root,
            dir,
            history,
        }
    }

    fn arc(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(&self.dir)
            .env("ARCFORM_HISTORY_DIR", &self.history)
            .args(args)
            .output()
            .expect("spawn arc")
    }

    fn manifest_text(&self) -> String {
        std::fs::read_to_string(self.dir.join("arcform.yaml")).unwrap()
    }

    fn manifest(&self) -> Manifest {
        Manifest::load(&self.dir).expect("manifest loads")
    }

    fn model_text(&self, step: &str) -> String {
        let manifest = self.manifest();
        let entry = manifest
            .top_level_steps()
            .iter()
            .find(|s| s.name == step)
            .unwrap();
        std::fs::read_to_string(self.dir.join(entry.sql.as_deref().unwrap())).unwrap()
    }

    #[cfg(feature = "mcp")]
    fn mcp_call(&self, tool: &str, arguments: Value) -> Value {
        use std::io::Write;
        use std::process::Stdio;

        let init = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "0.1.0" }
            }
        });
        let call = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        });
        let mut child = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(&self.dir)
            .env("ARCFORM_HISTORY_DIR", &self.history)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn arc mcp");
        {
            let stdin = child.stdin.as_mut().unwrap();
            writeln!(stdin, "{init}").unwrap();
            writeln!(stdin, "{call}").unwrap();
        }
        let output = child.wait_with_output().expect("arc mcp output");
        assert!(
            output.status.success(),
            "arc mcp exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let second = stdout
            .lines()
            .nth(1)
            .unwrap_or_else(|| panic!("expected two MCP responses, got:\n{stdout}"));
        let parsed: Value = serde_json::from_str(second).expect("valid JSON-RPC response");
        parsed["result"].clone()
    }
}

fn s3_secret(region: &str, key_env: &str, secret_env: &str) -> ServiceSecret {
    ServiceSecret {
        r#type: ServiceSecretType::S3,
        scope: Some("s3://my-bucket".to_string()),
        provider: None,
        region: Some(region.to_string()),
        endpoint: None,
        account_id: None,
        options: BTreeMap::new(),
        env: BTreeMap::from([
            ("key_id".to_string(), key_env.to_string()),
            ("secret".to_string(), secret_env.to_string()),
        ]),
    }
}

// -----------------------------------------------------------------------------
// 1. Step secrets on `arc operation record` (CLI + MCP)
// -----------------------------------------------------------------------------

#[test]
fn record_operation_with_secret_validates_manifest_and_writes_step_secrets() {
    let proto = Protocol::new(MANIFEST_WITH_SECRETS);
    let before_manifest = proto.manifest_text();

    // Undeclared secret is refused before touching disk.
    let bad = proto.arc(&[
        "operation",
        "record",
        "filter-rows",
        "--on",
        "orders",
        "--name",
        "big_orders",
        "--arg",
        "where=amount > 100",
        "--secret",
        "missing",
    ]);
    assert!(!bad.status.success(), "undeclared secret must be refused");
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(
        stderr.contains("missing"),
        "refusal should name missing secret, got:\n{stderr}"
    );
    assert_eq!(proto.manifest_text(), before_manifest);
    assert!(!proto.dir.join("models/02_big_orders.sql").exists());

    // Duplicate secret is refused before touching disk.
    let dup = proto.arc(&[
        "operation",
        "record",
        "filter-rows",
        "--on",
        "orders",
        "--name",
        "big_orders",
        "--arg",
        "where=amount > 100",
        "--secret",
        "prod_s3",
        "--secret",
        "prod_s3",
    ]);
    assert!(!dup.status.success(), "duplicate secret must be refused");
    assert_eq!(proto.manifest_text(), before_manifest);

    // Invalid secret name (looks like a pasted literal) is refused without echoing it.
    let literal = proto.arc(&[
        "operation",
        "record",
        "filter-rows",
        "--on",
        "orders",
        "--name",
        "big_orders",
        "--arg",
        "where=amount > 100",
        "--secret",
        "AKIA_SUPER_SECRET_VALUE",
    ]);
    assert!(
        !literal.status.success(),
        "invalid secret name must be refused"
    );
    let lit_stderr = String::from_utf8_lossy(&literal.stderr);
    assert!(
        !lit_stderr.contains("AKIA_SUPER_SECRET_VALUE"),
        "refusal must never echo rejected secret entry, got:\n{lit_stderr}"
    );
    assert_eq!(proto.manifest_text(), before_manifest);

    // Declared secrets succeed and splice into arcform.yaml and JSON output.
    let ok = proto.arc(&[
        "operation",
        "record",
        "filter-rows",
        "--on",
        "orders",
        "--name",
        "big_orders",
        "--arg",
        "where=amount > 100",
        "--secret",
        "prod_s3",
        "--secret",
        "backup_gcs",
        "--json",
    ]);
    assert!(
        ok.status.success(),
        "recording with declared secrets failed:\n{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let payload: Value =
        serde_json::from_slice(&ok.stdout).expect("valid JSON from operation record --json");
    assert_eq!(payload["step"], "big_orders");
    assert_eq!(payload["secrets"], json!(["prod_s3", "backup_gcs"]));

    let manifest = proto.manifest();
    let step = manifest
        .top_level_steps()
        .iter()
        .find(|s| s.name == "big_orders")
        .unwrap();
    assert_eq!(step.secrets, vec!["prod_s3", "backup_gcs"]);
    assert!(
        proto
            .manifest_text()
            .contains("# Protocol header comment (must survive edits)."),
        "comments must survive"
    );

    // operation_model validates secret-name syntax/uniqueness even without a Protocol.
    let mut args = Map::new();
    args.insert("where".to_string(), json!("amount > 100"));
    let empty_reads = Map::new();
    let ok_model = operation_model(&OperationRequest {
        long_name: "filter-rows",
        on: Some("orders"),
        reads: &empty_reads,
        name: "preview_step",
        arguments: &args,
        description: None,
        stage: None,
        group: None,
        tags: &[],
        secrets: &["prod_s3".to_string()],
        connection: None,
    });
    assert!(ok_model.is_ok(), "{ok_model:?}");

    let bad_model = operation_model(&OperationRequest {
        long_name: "filter-rows",
        on: Some("orders"),
        reads: &empty_reads,
        name: "preview_step",
        arguments: &args,
        description: None,
        stage: None,
        group: None,
        tags: &[],
        secrets: &["BAD_LITERAL".to_string()],
        connection: None,
    });
    assert!(bad_model.is_err());
    assert!(!bad_model.unwrap_err().to_string().contains("BAD_LITERAL"));
}

#[cfg(feature = "mcp")]
#[test]
fn mcp_operation_record_with_secrets_validates_and_splices() {
    let proto = Protocol::new(MANIFEST_WITH_SECRETS);

    let missing = proto.mcp_call(
        "operation_record",
        json!({
            "dir": proto.dir.to_str().unwrap(),
            "operation": "filter-rows",
            "on": "orders",
            "name": "mcp_big",
            "arguments": { "where": "amount > 100" },
            "secrets": ["undeclared"]
        }),
    );
    assert_eq!(missing["isError"], true, "{missing}");

    let ok = proto.mcp_call(
        "operation_record",
        json!({
            "dir": proto.dir.to_str().unwrap(),
            "operation": "filter-rows",
            "on": "orders",
            "name": "mcp_big",
            "arguments": { "where": "amount > 100" },
            "secrets": ["prod_s3"]
        }),
    );
    assert_eq!(ok["isError"], false, "{ok}");
    assert_eq!(ok["structuredContent"]["secrets"], json!(["prod_s3"]));
    let step = proto
        .manifest()
        .top_level_steps()
        .iter()
        .find(|s| s.name == "mcp_big")
        .cloned()
        .unwrap();
    assert_eq!(step.secrets, vec!["prod_s3"]);
}

// -----------------------------------------------------------------------------
// 2. Comment-preserving in-place `arc operation update` (CLI + MCP)
// -----------------------------------------------------------------------------

#[test]
fn operation_update_rewrites_generated_model_and_metadata_preserving_comments() {
    let proto = Protocol::new(MANIFEST_WITH_SECRETS);

    // Record a middle step with `read-columnar` (initially parquet: no extension),
    // then add a trailing hand-authored step with comments around both.
    let rec = proto.arc(&[
        "operation",
        "record",
        "read-columnar",
        "--name",
        "ingest_data",
        "--arg",
        "path=data/orders.parquet",
        "--arg",
        "format=parquet",
        "--secret",
        "prod_s3",
        "--description",
        "Initial parquet ingest",
    ]);
    assert!(
        rec.status.success(),
        "record failed:\n{}",
        String::from_utf8_lossy(&rec.stderr)
    );

    // Add a trailing sibling step with its own comment so we prove in-place
    // updates neither move `ingest_data` nor disturb surrounding comments.
    std::fs::write(proto.dir.join("models/03_downstream.sql"), LATER_SQL).unwrap();
    let with_sibling = format!(
        "{}\n  # Trailing step comment (must stay put).\n  - name: downstream\n    sql: models/03_downstream.sql\n",
        proto.manifest_text().trim_end()
    );
    std::fs::write(proto.dir.join("arcform.yaml"), with_sibling).unwrap();

    let history = LocalHistory::at_root(&proto.history);
    let spec_entries_before = history.entries(&proto.dir).unwrap().len();
    let model_path = proto.dir.join("models/02_ingest_data.sql");
    let model_entries_before = history.entries_for_file(&model_path).unwrap().len();

    // Update to delta format (`delta` extension added), switch secret, update description.
    let upd = proto.arc(&[
        "operation",
        "update",
        "--step",
        "ingest_data",
        "--operation",
        "read-columnar",
        "--arg",
        "path=data/orders_delta",
        "--arg",
        "format=delta",
        "--secret",
        "backup_gcs",
        "--description",
        "Delta ingest",
        "--json",
    ]);
    assert!(
        upd.status.success(),
        "operation update failed:\n{}",
        String::from_utf8_lossy(&upd.stderr)
    );
    let upd_json: Value = serde_json::from_slice(&upd.stdout).expect("JSON output");
    assert_eq!(upd_json["step"], "ingest_data");
    assert_eq!(upd_json["operation"], "read-columnar");
    assert_eq!(upd_json["changed"], true);
    assert_eq!(upd_json["extensions"], json!(["delta"]));
    assert_eq!(upd_json["secrets"], json!(["backup_gcs"]));

    // Verify step order, metadata, SQL, comments, and local history snapshots.
    let manifest = proto.manifest();
    let step_names: Vec<&str> = manifest
        .top_level_steps()
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(step_names, vec!["load_orders", "ingest_data", "downstream"]);
    let updated_step = &manifest.top_level_steps()[1];
    assert_eq!(
        updated_step.sql.as_deref(),
        Some("models/02_ingest_data.sql")
    );
    assert_eq!(updated_step.extensions, vec!["delta"]);
    assert_eq!(updated_step.secrets, vec!["backup_gcs"]);
    assert_eq!(updated_step.description.as_deref(), Some("Delta ingest"));

    let sql = proto.model_text("ingest_data");
    assert!(sql.contains("delta_scan('data/orders_delta')"), "{sql}");
    assert!(sql.contains("LOAD delta;"), "{sql}");

    let yaml = proto.manifest_text();
    assert!(yaml.contains("# Protocol header comment (must survive edits)."));
    assert!(yaml.contains("# First step comment."));
    assert!(yaml.contains("# Trailing step comment (must stay put)."));

    assert!(
        history.entries(&proto.dir).unwrap().len() > spec_entries_before,
        "manifest update must snapshot local history"
    );
    assert!(
        history.entries_for_file(&model_path).unwrap().len() > model_entries_before,
        "model rewrite must snapshot file local history"
    );

    // Update omitting `--secret` and `--description` preserves them, and switches extension
    // from `delta` to `avro`.
    let upd2 = proto.arc(&[
        "operation",
        "update",
        "--step",
        "ingest_data",
        "--arg",
        "path=data/orders.avro",
        "--arg",
        "format=avro",
        "--json",
    ]);
    assert!(
        upd2.status.success(),
        "second update failed:\n{}",
        String::from_utf8_lossy(&upd2.stderr)
    );
    let step2_manifest = proto.manifest();
    let step2 = &step2_manifest.top_level_steps()[1];
    assert_eq!(step2.extensions, vec!["avro"]);
    assert_eq!(step2.secrets, vec!["backup_gcs"]);
    assert_eq!(step2.description.as_deref(), Some("Delta ingest"));

    // Switch back to local parquet (clears `extensions:`) + `--clear-secrets` + `--clear-description`.
    let upd3 = proto.arc(&[
        "operation",
        "update",
        "--step",
        "ingest_data",
        "--operation",
        "read-columnar",
        "--arg",
        "path=data/local.parquet",
        "--arg",
        "format=parquet",
        "--clear-secrets",
        "--clear-description",
        "--json",
    ]);
    assert!(
        upd3.status.success(),
        "third update failed:\n{}",
        String::from_utf8_lossy(&upd3.stderr)
    );
    let m3 = proto.manifest();
    let step3 = &m3.top_level_steps()[1];
    assert!(step3.extensions.is_empty());
    assert!(step3.secrets.is_empty());
    assert_eq!(step3.description, None);
    // Shared top-level manifest.secrets entries must remain untouched.
    assert!(m3.secrets.contains_key("prod_s3"));
    assert!(m3.secrets.contains_key("backup_gcs"));

    // Updating the middle step to read a table made by a LATER step (`downstream`) is refused.
    let before_bad_read_yaml = proto.manifest_text();
    let before_bad_read_sql = proto.model_text("ingest_data");
    let bad_read = proto.arc(&[
        "operation",
        "update",
        "--step",
        "ingest_data",
        "--operation",
        "filter-rows",
        "--on",
        "downstream",
        "--arg",
        "where=amount > 10",
    ]);
    assert!(
        !bad_read.status.success(),
        "reading a table produced by a later step must be refused"
    );
    assert_eq!(proto.manifest_text(), before_bad_read_yaml);
    assert_eq!(proto.model_text("ingest_data"), before_bad_read_sql);
}

#[cfg(feature = "mcp")]
#[test]
fn mcp_operation_update_updates_in_place_and_handles_noop() {
    let proto = Protocol::new(MANIFEST_WITH_SECRETS);

    let rec = proto.mcp_call(
        "operation_record",
        json!({
            "dir": proto.dir.to_str().unwrap(),
            "operation": "filter-rows",
            "on": "orders",
            "name": "big_orders",
            "arguments": { "where": "amount > 100" },
            "secrets": ["prod_s3"],
            "description": "Original filter"
        }),
    );
    assert_eq!(rec["isError"], false, "{rec}");

    // Update arguments, clear secrets via null, replace description.
    let upd = proto.mcp_call(
        "operation_update",
        json!({
            "dir": proto.dir.to_str().unwrap(),
            "step": "big_orders",
            "operation": "filter-rows",
            "on": "orders",
            "arguments": { "where": "amount >= 200" },
            "secrets": null,
            "description": "Tighter filter"
        }),
    );
    assert_eq!(upd["isError"], false, "{upd}");
    assert_eq!(upd["structuredContent"]["changed"], true);
    assert!(upd["structuredContent"].get("secrets").is_none());

    let step = proto
        .manifest()
        .top_level_steps()
        .iter()
        .find(|s| s.name == "big_orders")
        .cloned()
        .unwrap();
    assert!(step.secrets.is_empty());
    assert_eq!(step.description.as_deref(), Some("Tighter filter"));
    assert!(
        proto
            .model_text("big_orders")
            .contains("WHERE amount >= 200;")
    );

    // Repeating the exact same update is a clean no-op (`changed: false`).
    let noop = proto.mcp_call(
        "operation_update",
        json!({
            "dir": proto.dir.to_str().unwrap(),
            "step": "big_orders",
            "operation": "filter-rows",
            "on": "orders",
            "arguments": { "where": "amount >= 200" },
            "description": "Tighter filter"
        }),
    );
    assert_eq!(noop["isError"], false, "{noop}");
    assert_eq!(noop["structuredContent"]["changed"], false);
}

// -----------------------------------------------------------------------------
// 3. Refusing hand-edited models (`as_recorded == false`) and invalid targets
// -----------------------------------------------------------------------------

#[test]
fn operation_update_refuses_hand_edited_model() {
    let proto = Protocol::new(MANIFEST_WITH_SECRETS);

    let rec = proto.arc(&[
        "operation",
        "record",
        "filter-rows",
        "--on",
        "orders",
        "--name",
        "big_orders",
        "--arg",
        "where=amount > 100",
        "--description",
        "Recorded filter",
    ]);
    assert!(rec.status.success());

    // Hand-edit the generated model away from its `-- operation:` record.
    let model_path = proto.dir.join("models/02_big_orders.sql");
    let edited_sql = format!(
        "{}-- hand edit\n",
        std::fs::read_to_string(&model_path).unwrap()
    );
    std::fs::write(&model_path, &edited_sql).unwrap();
    let manifest_before = proto.manifest_text();

    // Confirm `arc operation read` reports `as_recorded: false`.
    let read_out = proto.arc(&["operation", "read", "big_orders"]);
    assert!(read_out.status.success());
    let read_json: Value = serde_json::from_slice(&read_out.stdout).unwrap();
    assert_eq!(read_json["as_recorded"], false);

    // CLI `arc operation update` must refuse naming the step and leave both files untouched.
    let refused = proto.arc(&[
        "operation",
        "update",
        "--step",
        "big_orders",
        "--operation",
        "filter-rows",
        "--on",
        "orders",
        "--arg",
        "where=amount > 200",
        "--description",
        "Overwrite attempt",
    ]);
    assert!(
        !refused.status.success(),
        "hand-edited model must be refused"
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("big_orders"),
        "refusal must name the step, got:\n{stderr}"
    );
    assert_eq!(std::fs::read_to_string(&model_path).unwrap(), edited_sql);
    assert_eq!(proto.manifest_text(), manifest_before);

    // Also refuse a hand-authored step with no `-- generated:` / `-- operation:` header.
    let hand_authored = proto.arc(&[
        "operation",
        "update",
        "--step",
        "load_orders",
        "--operation",
        "filter-rows",
        "--on",
        "orders",
        "--arg",
        "where=amount > 1",
    ]);
    assert!(
        !hand_authored.status.success(),
        "hand-authored step must be refused"
    );
    assert!(String::from_utf8_lossy(&hand_authored.stderr).contains("load_orders"));

    // Conflicting `--secret` and `--clear-secrets` is refused.
    let conflict = proto.arc(&[
        "operation",
        "update",
        "--step",
        "big_orders",
        "--secret",
        "prod_s3",
        "--clear-secrets",
    ]);
    assert!(!conflict.status.success());

    #[cfg(feature = "mcp")]
    {
        let mcp_refused = proto.mcp_call(
            "operation_update",
            json!({
                "dir": proto.dir.to_str().unwrap(),
                "step": "big_orders",
                "operation": "filter-rows",
                "on": "orders",
                "arguments": { "where": "amount > 200" }
            }),
        );
        assert_eq!(mcp_refused["isError"], true, "{mcp_refused}");
        let msg = mcp_refused["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            msg.contains("big_orders"),
            "MCP refusal must name the step, got: {msg}"
        );
        assert_eq!(std::fs::read_to_string(&model_path).unwrap(), edited_sql);
        assert_eq!(proto.manifest_text(), manifest_before);
    }
}

// -----------------------------------------------------------------------------
// 4. `arcform::spec::ensure_manifest_secret`
// -----------------------------------------------------------------------------

#[test]
fn ensure_manifest_secret_inserts_reuses_identical_and_refuses_conflict() {
    let base_manifest = "\
# Top comment must stay verbatim.
name: shop
engine: duckdb
db: shop.duckdb

steps:
  # Keep step comment too.
  - name: load_orders
    sql: models/01_orders.sql
";
    let proto = Protocol::new(base_manifest);
    let prod = s3_secret("ap-southeast-2", "PROD_S3_KEY_ID", "PROD_S3_SECRET");

    // 1. Insert when top-level `secrets:` does not yet exist -> Ok(true).
    let inserted = ensure_manifest_secret(&proto.dir, "prod_s3", &prod).expect("insert prod_s3");
    assert!(inserted, "first insert should return Ok(true)");
    let after_first = proto.manifest_text();
    assert!(after_first.contains("# Top comment must stay verbatim."));
    assert!(after_first.contains("# Keep step comment too."));
    assert_eq!(proto.manifest().secrets.get("prod_s3"), Some(&prod));

    // 2. Re-calling with identical fields -> Ok(false), file unchanged byte-for-byte.
    let reused = ensure_manifest_secret(&proto.dir, "prod_s3", &prod).expect("reuse prod_s3");
    assert!(!reused, "identical secret should return Ok(false)");
    assert_eq!(proto.manifest_text(), after_first);

    // 3. Re-calling with conflicting fields -> Err, file unchanged byte-for-byte.
    let conflicting = s3_secret("us-east-1", "PROD_S3_KEY_ID", "PROD_S3_SECRET");
    let err = ensure_manifest_secret(&proto.dir, "prod_s3", &conflicting)
        .expect_err("conflicting secret must be refused");
    assert!(
        err.to_string().contains("prod_s3"),
        "conflict error should name the secret, got: {err}"
    );
    assert_eq!(proto.manifest_text(), after_first);

    // 4. Inserting a second secret into an existing `secrets:` block preserves comments.
    let gcs = ServiceSecret {
        r#type: ServiceSecretType::Gcs,
        scope: None,
        provider: None,
        region: None,
        endpoint: None,
        account_id: None,
        options: BTreeMap::new(),
        env: BTreeMap::from([
            ("key_id".to_string(), "GCS_KEY_ID".to_string()),
            ("secret".to_string(), "GCS_SECRET".to_string()),
        ]),
    };
    let inserted2 = ensure_manifest_secret(&proto.dir, "archive_gcs", &gcs).expect("insert gcs");
    assert!(inserted2);
    let m = proto.manifest();
    assert_eq!(m.secrets.get("prod_s3"), Some(&prod));
    assert_eq!(m.secrets.get("archive_gcs"), Some(&gcs));
    assert!(
        proto
            .manifest_text()
            .contains("# Top comment must stay verbatim.")
    );

    // 5. Invalid secret name is refused without touching disk.
    let before_invalid = proto.manifest_text();
    assert!(ensure_manifest_secret(&proto.dir, "__arc_reserved", &gcs).is_err());
    assert!(ensure_manifest_secret(&proto.dir, "BadName", &gcs).is_err());
    assert_eq!(proto.manifest_text(), before_invalid);

    // 6. Works cleanly on a manifest with `secrets: {}` flow mapping and bare `secrets:`.
    let flow_proto = Protocol::new(
        "name: shop\nengine: duckdb\nsecrets: {}\nsteps:\n  - name: load_orders\n    sql: models/01_orders.sql\n",
    );
    assert!(ensure_manifest_secret(&flow_proto.dir, "prod_s3", &prod).unwrap());
    assert_eq!(flow_proto.manifest().secrets.get("prod_s3"), Some(&prod));

    let bare_proto = Protocol::new(
        "name: shop\nengine: duckdb\nsecrets:\nsteps:\n  - name: load_orders\n    sql: models/01_orders.sql\n",
    );
    assert!(ensure_manifest_secret(&bare_proto.dir, "prod_s3", &prod).unwrap());
    assert_eq!(bare_proto.manifest().secrets.get("prod_s3"), Some(&prod));

    // 7. Refuses invalid manifests (`secrets: null`), connection name collisions,
    // and missing `arcform.yaml` without touching disk.
    let null_proto = Protocol::new(
        "name: shop\nengine: duckdb\nsecrets: null\nsteps:\n  - name: load_orders\n    sql: models/01_orders.sql\n",
    );
    let null_before = null_proto.manifest_text();
    assert!(
        ensure_manifest_secret(&null_proto.dir, "prod_s3", &prod).is_err(),
        "invalid manifest (`secrets: null`) must be refused"
    );
    assert_eq!(null_proto.manifest_text(), null_before);

    let conn_proto = Protocol::new(
        "name: shop\nengine: duckdb\nconnections:\n  prod_s3:\n    type: sqlite\n    path: local.db\nsteps:\n  - name: load_orders\n    sql: models/01_orders.sql\n",
    );
    let conn_before = conn_proto.manifest_text();
    assert!(
        ensure_manifest_secret(&conn_proto.dir, "prod_s3", &prod).is_err(),
        "collision with connections.<name> must be refused"
    );
    assert_eq!(conn_proto.manifest_text(), conn_before);

    let missing_dir = tempfile::tempdir().unwrap();
    assert!(ensure_manifest_secret(missing_dir.path(), "prod_s3", &prod).is_err());
}

#[test]
fn operation_update_handles_flow_mapping_dash_line_metadata_only_and_user_extensions() {
    // 1. User-declared extension survives when an operation's own extension is removed.
    let proto = Protocol::new(MANIFEST_WITH_SECRETS);
    let rec = proto.arc(&[
        "operation",
        "record",
        "read-columnar",
        "--name",
        "ingest_data",
        "--arg",
        "path=data/orders_delta",
        "--arg",
        "format=delta",
        "--secret",
        "prod_s3",
    ]);
    assert!(rec.status.success());

    // Add a user-declared extension (`httpfs`) AFTER the operation's `delta`
    // (`[delta, httpfs]`) so we also verify no-op / metadata updates preserve order.
    let with_user_ext = proto.manifest_text().replace(
        "    extensions:\n      - delta\n",
        "    extensions:\n      - delta\n      - httpfs\n",
    );
    std::fs::write(proto.dir.join("arcform.yaml"), with_user_ext).unwrap();
    let yaml_before_noop = proto.manifest_text();

    // A no-op update must preserve `[delta, httpfs]` order and report `changed: false`.
    let noop_ext = proto.arc(&["operation", "update", "--step", "ingest_data", "--json"]);
    assert!(
        noop_ext.status.success(),
        "no-op update failed:\n{}",
        String::from_utf8_lossy(&noop_ext.stderr)
    );
    let noop_json: Value = serde_json::from_slice(&noop_ext.stdout).unwrap();
    assert_eq!(noop_json["changed"], false);
    assert_eq!(noop_json["extensions"], json!(["delta", "httpfs"]));
    assert_eq!(proto.manifest_text(), yaml_before_noop);

    // Update to `format=parquet`: removes operation-owned `delta` but preserves `httpfs`.
    let upd = proto.arc(&[
        "operation",
        "update",
        "--step",
        "ingest_data",
        "--operation",
        "read-columnar",
        "--arg",
        "path=data/orders.parquet",
        "--arg",
        "format=parquet",
    ]);
    assert!(
        upd.status.success(),
        "update failed:\n{}",
        String::from_utf8_lossy(&upd.stderr)
    );
    let step = proto
        .manifest()
        .top_level_steps()
        .iter()
        .find(|s| s.name == "ingest_data")
        .cloned()
        .unwrap();
    assert_eq!(step.extensions, vec!["httpfs"]);
    assert_eq!(step.secrets, vec!["prod_s3"]);

    // 1b. Partial update omitting `--operation` merges per-field over the recorded
    // spec: passing only `--arg where=...` keeps `on: orders`, and passing only
    // `--on` keeps recorded arguments.
    let rec_filter = proto.arc(&[
        "operation",
        "record",
        "filter-rows",
        "--on",
        "orders",
        "--name",
        "big_orders",
        "--arg",
        "where=amount > 100",
    ]);
    assert!(rec_filter.status.success());

    let arg_only = proto.arc(&[
        "operation",
        "update",
        "--step",
        "big_orders",
        "--arg",
        "where=amount > 200",
        "--json",
    ]);
    assert!(
        arg_only.status.success(),
        "arg-only partial update failed:\n{}",
        String::from_utf8_lossy(&arg_only.stderr)
    );
    assert!(
        proto
            .model_text("big_orders")
            .contains("FROM orders\nWHERE amount > 200;")
    );

    let on_only = proto.arc(&[
        "operation",
        "update",
        "--step",
        "big_orders",
        "--on",
        "ingest_data",
        "--json",
    ]);
    assert!(
        on_only.status.success(),
        "on-only partial update failed:\n{}",
        String::from_utf8_lossy(&on_only.stderr)
    );
    assert!(
        proto
            .model_text("big_orders")
            .contains("FROM ingest_data\nWHERE amount > 200;")
    );

    // 2. Metadata-only update (omitting --operation/--on/--arg) clears secrets in place
    // without touching the generated SQL.
    let sql_before = proto.model_text("ingest_data");
    let meta_only = proto.arc(&[
        "operation",
        "update",
        "--step",
        "ingest_data",
        "--clear-secrets",
        "--description",
        "Local parquet only",
    ]);
    assert!(
        meta_only.status.success(),
        "metadata-only update failed:\n{}",
        String::from_utf8_lossy(&meta_only.stderr)
    );
    assert_eq!(proto.model_text("ingest_data"), sql_before);
    let step_after = proto
        .manifest()
        .top_level_steps()
        .iter()
        .find(|s| s.name == "ingest_data")
        .cloned()
        .unwrap();
    assert!(step_after.secrets.is_empty());
    assert_eq!(
        step_after.description.as_deref(),
        Some("Local parquet only")
    );

    // 3. Flow-mapping step and dash-line `secrets:` / `description:` keys clear safely.
    let flow_proto = Protocol::new(MANIFEST_WITH_SECRETS);
    assert!(
        flow_proto
            .arc(&[
                "operation",
                "record",
                "filter-rows",
                "--on",
                "orders",
                "--name",
                "big_orders",
                "--arg",
                "where=amount > 100",
                "--secret",
                "prod_s3",
                "--description",
                "Initial",
            ])
            .status
            .success()
    );
    let flow_manifest = "\
name: shop
engine: duckdb
secrets:
  prod_s3:
    type: s3
    env:
      key_id: PROD_S3_KEY_ID
      secret: PROD_S3_SECRET
steps:
  - name: load_orders
    sql: models/01_orders.sql
  - { name: big_orders, sql: models/02_big_orders.sql, secrets: [prod_s3], description: \"Initial\" }
";
    std::fs::write(flow_proto.dir.join("arcform.yaml"), flow_manifest).unwrap();
    let flow_clear = flow_proto.arc(&[
        "operation",
        "update",
        "--step",
        "big_orders",
        "--clear-secrets",
        "--clear-description",
    ]);
    assert!(
        flow_clear.status.success(),
        "flow clear failed:\n{}",
        String::from_utf8_lossy(&flow_clear.stderr)
    );
    let flow_step_manifest = flow_proto.manifest();
    let flow_step = &flow_step_manifest.top_level_steps()[1];
    assert!(flow_step.secrets.is_empty());
    assert_eq!(flow_step.description, None);

    // Dash-line `secrets:` in block mapping must replace with `[]` rather than deleting `- `.
    let dash_manifest = "\
name: shop
engine: duckdb
secrets:
  prod_s3:
    type: s3
    env:
      key_id: PROD_S3_KEY_ID
      secret: PROD_S3_SECRET
steps:
  - name: load_orders
    sql: models/01_orders.sql
  - secrets: [prod_s3]
    name: big_orders
    sql: models/02_big_orders.sql
";
    std::fs::write(flow_proto.dir.join("arcform.yaml"), dash_manifest).unwrap();
    let dash_clear = flow_proto.arc(&[
        "operation",
        "update",
        "--step",
        "big_orders",
        "--clear-secrets",
    ]);
    assert!(
        dash_clear.status.success(),
        "dash-line clear failed:\n{}",
        String::from_utf8_lossy(&dash_clear.stderr)
    );
    assert!(
        flow_proto.manifest().top_level_steps()[1]
            .secrets
            .is_empty()
    );

    // 4. Outside-Protocol `sql:` path is refused before reading or writing (both with
    // and without `--operation`).
    let outside_file = flow_proto.dir.parent().unwrap().join("outside.sql");
    std::fs::write(&outside_file, "-- outside\n").unwrap();
    let escape_manifest = "\
name: shop
engine: duckdb
steps:
  - name: load_orders
    sql: models/01_orders.sql
  - name: escaped
    sql: ../outside.sql
";
    std::fs::write(flow_proto.dir.join("arcform.yaml"), escape_manifest).unwrap();
    let escaped_no_op = flow_proto.arc(&[
        "operation",
        "update",
        "--step",
        "escaped",
        "--arg",
        "where=amount > 1",
    ]);
    assert!(
        !escaped_no_op.status.success(),
        "outside-Protocol sql: path must be refused even without --operation"
    );
    assert!(
        String::from_utf8_lossy(&escaped_no_op.stderr).contains("outside the Protocol folder"),
        "{}",
        String::from_utf8_lossy(&escaped_no_op.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&outside_file).unwrap(),
        "-- outside\n"
    );
}
