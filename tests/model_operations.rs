//! End-to-end integration tests for the nine SQL modelling catalogue
//! operations (`src/record/model_ops.rs`).
//!
//! Each test drives the real `arc` binary to record steps, executes them on
//! DuckDB via `arc run`, queries the materialised tables to assert exact
//! results, checks `operation_model` byte parity and `arc operation read`
//! round-trips, verifies `read_protocol` lineage via DuckDB, and exercises
//! `arc operation search`.

use std::path::PathBuf;
use std::process::{Command, Output};

use arcform::spec::{OperationRequest, ReadOptions, operation_model, read_protocol};
use serde_json::{Map, Value, json};

const MANIFEST: &str = "\
name: model_ops
engine: duckdb
db: model_ops.duckdb

steps:
  - name: seed_queries
    sql: models/01_queries.sql
  - name: seed_candidates
    sql: models/02_candidates.sql
  - name: seed_vectors
    sql: models/03_vectors.sql
  - name: seed_readings
    sql: models/04_readings.sql
  - name: seed_baskets
    sql: models/05_baskets.sql
";

const QUERIES_SQL: &str = "\
CREATE OR REPLACE TABLE queries AS
SELECT * FROM (VALUES
  ('q1', 1.0, 0.0),
  ('q2', 0.0, 2.0),
  ('q_null', NULL::DOUBLE, 1.0)
) AS t(id, x1, x2);
";

const CANDIDATES_SQL: &str = "\
CREATE OR REPLACE TABLE candidates AS
SELECT * FROM (VALUES
  ('c1', 1.1, 0.1),
  ('c2', 0.0, 2.2),
  ('c3', 5.0, 5.0),
  ('c_null', 1.0, NULL::DOUBLE)
) AS t(cid, y1, y2);
";

const VECTORS_SQL: &str = "\
CREATE OR REPLACE TABLE vectors AS
SELECT * FROM (VALUES
  ('a', [1.0, 0.0, 1.0]::DOUBLE[3]),
  ('b', [0.9, 0.1, 1.0]::DOUBLE[3]),
  ('c', [0.0, 1.0, 0.0]::DOUBLE[3]),
  ('z', [0.0, 0.0, 0.0]::DOUBLE[3])
) AS t(id, emb);
";

const READINGS_SQL: &str = "\
CREATE OR REPLACE TABLE readings AS
SELECT * FROM (VALUES
  (1, 'north', 10.0),
  (2, 'north', 11.0),
  (3, 'north', 12.0),
  (4, 'north', 13.0),
  (5, 'north', 14.0),
  (6, 'north', 500.0),
  (7, 'north', NULL::DOUBLE),
  (8, 'south', 100.0),
  (9, 'south', 101.0),
  (10, 'south', 102.0),
  (11, 'south', 103.0),
  (12, 'south', 104.0),
  (13, 'south', 105.0)
) AS t(id, region, amount);
";

const BASKETS_SQL: &str = "\
CREATE OR REPLACE TABLE baskets AS
SELECT * FROM (VALUES
  ('alice', 'widget'),
  ('alice', 'Widget '),
  ('alice', 'gadget'),
  ('bob',   'widget'),
  ('bob',   'gadget'),
  ('bob',   'gizmo'),
  ('cara',  'widget'),
  ('dave',  NULL::VARCHAR)
) AS t(customer, product);
";

struct Protocol {
    _root: tempfile::TempDir,
    dir: PathBuf,
    history: PathBuf,
}

impl Protocol {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("proto");
        let history = root.path().join("history");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(dir.join("arcform.yaml"), MANIFEST).unwrap();
        std::fs::write(dir.join("models/01_queries.sql"), QUERIES_SQL).unwrap();
        std::fs::write(dir.join("models/02_candidates.sql"), CANDIDATES_SQL).unwrap();
        std::fs::write(dir.join("models/03_vectors.sql"), VECTORS_SQL).unwrap();
        std::fs::write(dir.join("models/04_readings.sql"), READINGS_SQL).unwrap();
        std::fs::write(dir.join("models/05_baskets.sql"), BASKETS_SQL).unwrap();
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

    fn arc_ok(&self, args: &[&str]) -> String {
        let out = self.arc(args);
        assert!(
            out.status.success(),
            "arc {args:?} failed (code {:?}):\nstdout:\n{}\nstderr:\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).expect("utf-8 stdout")
    }

    fn record_op(&self, op: &str, on: &str, reads: &[(&str, &str)], name: &str, args: &[&str]) {
        let mut cmd = vec!["operation", "record", op, "--on", on, "--name", name];
        let read_flags: Vec<String> = reads.iter().map(|(k, v)| format!("{k}={v}")).collect();
        for rf in &read_flags {
            cmd.push("--read");
            cmd.push(rf);
        }
        for arg in args {
            cmd.push("--arg");
            cmd.push(arg);
        }
        self.arc_ok(&cmd);
    }

    fn model_of(&self, step_name: &str) -> String {
        let manifest = arcform::spec::Manifest::load(&self.dir).unwrap();
        let step = manifest
            .steps
            .iter()
            .find(|s| s.name == step_name)
            .unwrap_or_else(|| panic!("no step named `{step_name}`"));
        std::fs::read_to_string(self.dir.join(step.sql.as_deref().unwrap())).unwrap()
    }

    fn query(&self, sql: &str) -> Vec<Value> {
        let out = self.arc_ok(&["sql", "query", sql]);
        let doc: Value = serde_json::from_str(&out).expect("query json");
        let first = &doc["results"][0];
        let cols: Vec<&str> = first["columns"]
            .as_array()
            .unwrap_or_else(|| panic!("expected columns array in {doc}"))
            .iter()
            .map(|c| c["name"].as_str().expect("column name"))
            .collect();
        first["rows"]
            .as_array()
            .unwrap_or_else(|| panic!("expected rows array in {doc}"))
            .iter()
            .map(|row| {
                let cells = row.as_array().expect("row array");
                let obj: Map<String, Value> = cols
                    .iter()
                    .zip(cells.iter())
                    .map(|(k, v)| ((*k).to_string(), v.clone()))
                    .collect();
                Value::Object(obj)
            })
            .collect()
    }
}

#[test]
fn find_similar_runs_nearest_cross_table_and_pairwise_vector_modes() {
    let proto = Protocol::new();

    // 1. Cross-table top-2 nearest by Euclidean distance over numeric features.
    proto.record_op(
        "find-similar",
        "queries",
        &[("other", "candidates")],
        "nearest_cross",
        &[
            "id_column=id",
            "other_id_column=cid",
            "columns=x1,x2",
            "other_columns=y1,y2",
            "metric=euclidean",
            "k=2",
            "score_column=dist",
        ],
    );

    // 2. Single-table pairwise cosine similarity over a fixed-size vector column (zero vector excluded via isnan).
    proto.record_op(
        "find-similar",
        "vectors",
        &[],
        "pairwise_cos",
        &[
            "id_column=id",
            "columns=emb",
            "vector=true",
            "metric=cosine_similarity",
            "mode=pairwise",
            "score_column=cos",
        ],
    );

    proto.arc_ok(&["run"]);

    // Verify cross-table nearest: q1 -> c1 (closest), c2; q2 -> c2, c1; q_null excluded, c_null excluded.
    let nearest = proto.query("SELECT query_id, match_id, rank, round(dist, 4) AS dist FROM nearest_cross ORDER BY query_id, rank");
    assert_eq!(nearest.len(), 4);
    assert_eq!(nearest[0]["query_id"], "q1");
    assert_eq!(nearest[0]["match_id"], "c1");
    assert_eq!(nearest[0]["rank"], 1);
    assert_eq!(nearest[1]["query_id"], "q1");
    assert_eq!(nearest[1]["match_id"], "c2");
    assert_eq!(nearest[1]["rank"], 2);
    assert_eq!(nearest[2]["query_id"], "q2");
    assert_eq!(nearest[2]["match_id"], "c2");
    assert_eq!(nearest[2]["rank"], 1);

    // Verify pairwise cosine: 3 non-zero vectors -> 3 unordered pairs; a-b highest, a-c = 0.0, zero vector z excluded.
    let pairs = proto.query("SELECT left_id, right_id, round(cos, 4) AS cos FROM pairwise_cos");
    assert_eq!(pairs.len(), 3);
    assert_eq!(pairs[0]["left_id"], "a");
    assert_eq!(pairs[0]["right_id"], "b");
    let ac = pairs
        .iter()
        .find(|r| r["left_id"] == "a" && r["right_id"] == "c")
        .expect("a-c pair");
    assert_eq!(ac["cos"], 0.0);

    // Verify operation_model byte parity and read_protocol lineage.
    let req_reads = json!({ "other": "candidates" })
        .as_object()
        .unwrap()
        .clone();
    let req_args = json!({
        "id_column": "id",
        "other_id_column": "cid",
        "columns": ["x1", "x2"],
        "other_columns": ["y1", "y2"],
        "metric": "euclidean",
        "k": 2,
        "score_column": "dist"
    })
    .as_object()
    .unwrap()
    .clone();
    let rendered = operation_model(&OperationRequest {
        long_name: "find-similar",
        on: Some("queries"),
        reads: &req_reads,
        name: "nearest_cross",
        arguments: &req_args,
        description: None,
    })
    .unwrap();
    assert_eq!(rendered.model, proto.model_of("nearest_cross"));

    let reading = read_protocol(&proto.dir, &ReadOptions::default()).unwrap();
    let step = reading
        .steps
        .iter()
        .find(|s| s.name == "nearest_cross")
        .unwrap();
    assert_eq!(step.reads, vec!["candidates", "queries"]);
}

#[test]
fn find_outliers_runs_iqr_zscore_modified_zscore_and_actions() {
    let proto = Protocol::new();

    // 1. Flag by IQR partitioned by region, with anomaly score column.
    proto.record_op(
        "find-outliers",
        "readings",
        &[],
        "outliers_iqr",
        &[
            "column=amount",
            "method=iqr",
            "partition_by=region",
            "flag_column=flagged",
            "score_column=iqr_score",
        ],
    );

    // 2. Keep only outliers by modified z-score globally.
    proto.record_op(
        "find-outliers",
        "readings",
        &[],
        "outliers_mz",
        &[
            "column=amount",
            "method=modified_zscore",
            "partition_by=region",
            "action=keep_outliers",
        ],
    );

    // 3. Drop outliers by z-score (threshold 1.8) within region.
    proto.record_op(
        "find-outliers",
        "readings",
        &[],
        "clean_z",
        &[
            "column=amount",
            "method=zscore",
            "threshold=1.8",
            "partition_by=region",
            "action=drop_outliers",
        ],
    );

    proto.arc_ok(&["run"]);

    // Only id=6 (500.0 in north) is flagged; id=7 (NULL) is false; all south rows (100..105) are false.
    let flagged = proto.query("SELECT id, flagged FROM outliers_iqr WHERE flagged ORDER BY id");
    assert_eq!(flagged.len(), 1);
    assert_eq!(flagged[0]["id"], 6);

    let null_row = proto.query("SELECT flagged, iqr_score FROM outliers_iqr WHERE id = 7");
    assert_eq!(null_row[0]["flagged"], false);
    assert!(null_row[0]["iqr_score"].is_null());

    // Modified z-score keeps only id=6.
    let mz = proto.query("SELECT id FROM outliers_mz ORDER BY id");
    assert_eq!(mz.len(), 1);
    assert_eq!(mz[0]["id"], 6);

    // Drop outliers removes id=6 and keeps the other 12 rows (including NULL id=7).
    let clean = proto.query("SELECT count(*) AS n FROM clean_z");
    assert_eq!(clean[0]["n"], 12);

    // Verify operation read round-trip reports as_recorded = true.
    let read_out = proto.arc_ok(&["operation", "read", "outliers_iqr"]);
    let read_doc: Value = serde_json::from_str(&read_out).unwrap();
    assert_eq!(read_doc["operation"], "find-outliers");
    assert_eq!(read_doc["as_recorded"], true);

    // Verify lineage sees only `readings`.
    let reading = read_protocol(&proto.dir, &ReadOptions::default()).unwrap();
    for step_name in ["outliers_iqr", "outliers_mz", "clean_z"] {
        let step = reading.steps.iter().find(|s| s.name == step_name).unwrap();
        assert_eq!(step.reads, vec!["readings"], "{step_name} reads");
    }
}

#[test]
fn find_itemsets_runs_pairs_and_rules_with_normalisation() {
    let proto = Protocol::new();

    // 1. Pairs with normalisation: alice={widget, gadget}, bob={widget, gadget, gizmo}, cara={widget}.
    // Total non-null baskets = 3.
    proto.record_op(
        "find-itemsets",
        "baskets",
        &[],
        "item_pairs",
        &[
            "transaction_column=customer",
            "item_column=product",
            "mode=pairs",
            "normalise=true",
        ],
    );

    // 2. Rules with min_confidence = 0.9: gadget->widget (conf 1.0), gizmo->widget (conf 1.0), gizmo->gadget (conf 1.0).
    proto.record_op(
        "find-itemsets",
        "baskets",
        &[],
        "item_rules",
        &[
            "transaction_column=customer",
            "item_column=product",
            "mode=rules",
            "normalise=true",
            "min_confidence=0.9",
        ],
    );

    proto.arc_ok(&["run"]);

    let pairs = proto.query("SELECT item_a, item_b, co_occurrences, round(support, 4) AS support, round(lift, 4) AS lift FROM item_pairs");
    assert_eq!(pairs.len(), 3);
    assert_eq!(pairs[0]["item_a"], "gadget");
    assert_eq!(pairs[0]["item_b"], "widget");
    assert_eq!(pairs[0]["co_occurrences"], 2);
    assert_eq!(pairs[0]["support"], 0.6667);
    assert_eq!(pairs[0]["lift"], 1.0);

    let rules = proto.query("SELECT antecedent, consequent, round(confidence, 4) AS confidence, round(lift, 4) AS lift FROM item_rules");
    assert_eq!(rules.len(), 3);
    // Highest lift is gizmo -> gadget: support 1/3, P(gizmo)=1/3, P(gadget)=2/3 => lift = 1.5.
    assert_eq!(rules[0]["antecedent"], "gizmo");
    assert_eq!(rules[0]["consequent"], "gadget");
    assert_eq!(rules[0]["confidence"], 1.0);
    assert_eq!(rules[0]["lift"], 1.5);

    // Verify operation search finds all three operations by alias and title.
    for (query, expected) in [
        ("Vector Similarity Search", "find-similar"),
        ("Outlier detection", "find-outliers"),
        ("Market Basket", "find-itemsets"),
    ] {
        let out = proto.arc_ok(&["operation", "search", "--json", query]);
        let hits: Vec<Value> = serde_json::from_str(&out).unwrap();
        assert!(
            hits.iter().any(|h| h["long_name"] == expected),
            "query {query:?} did not find {expected}: {hits:?}"
        );
    }

    // Verify lineage sees only `baskets`.
    let reading = read_protocol(&proto.dir, &ReadOptions::default()).unwrap();
    for step_name in ["item_pairs", "item_rules"] {
        let step = reading.steps.iter().find(|s| s.name == step_name).unwrap();
        assert_eq!(step.reads, vec!["baskets"], "{step_name} reads");
    }
}
