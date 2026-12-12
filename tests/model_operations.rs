//! End-to-end integration tests for the nine SQL modelling catalogue
//! operations in `src/record/model_ops.rs`: `find-similar`, `find-outliers`,
//! `find-itemsets`, `evaluate-model`, `build-features`, `walk-graph`,
//! `fit-regression`, `classify-neighbours`, and `resample-series`.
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
  - name: seed_scored
    sql: models/06_scored.sql
  - name: seed_roc
    sql: models/07_roc.sql
  - name: seed_features
    sql: models/08_features.sql
  - name: seed_edges
    sql: models/09_edges.sql
  - name: seed_org
    sql: models/10_org.sql
  - name: seed_dense_graph
    sql: models/11_dense_graph.sql
  - name: seed_reg_pts
    sql: models/12_reg_pts.sql
  - name: seed_knn_train
    sql: models/13_knn_train.sql
  - name: seed_knn_query
    sql: models/14_knn_query.sql
  - name: seed_ts_daily
    sql: models/15_ts_daily.sql
  - name: seed_ts_quarterly
    sql: models/16_ts_quarterly.sql
  - name: seed_ts_hourly
    sql: models/17_ts_hourly.sql
  - name: seed_unpredicted
    sql: models/18_unpredicted.sql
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
  (13, 'south', 105.0),
  (14, 'flat',  10.0),
  (15, 'flat',  10.0),
  (16, 'flat',  10.0),
  (17, 'flat',  10.0),
  (18, 'flat',  50.0)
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

const SCORED_SQL: &str = "\
CREATE OR REPLACE TABLE scored AS
SELECT * FROM (VALUES
  ('m1', 'y', 'y', 10.0, 12.0),
  ('m1', 'y', 'n', 20.0, 18.0),
  ('m1', 'n', 'n', 30.0, 30.0),
  ('m1', 'n', 'n', 40.0, 42.0),
  ('m1', 'y', 'y', 50.0, 48.0),
  ('m1', 'n', 'y', 60.0, 60.0)
) AS t(model, actual, predicted, y_true, y_pred);
";

const UNPREDICTED_SQL: &str = "\
CREATE OR REPLACE TABLE scored_unpredicted AS
SELECT * FROM (VALUES
  ('a', 'a'),
  ('a', 'a'),
  ('b', 'a')
) AS t(actual, predicted);
";

const ROC_SQL: &str = "\
CREATE OR REPLACE TABLE roc_data AS
SELECT * FROM (VALUES
  (1, 0.95, 1), (2, 0.90, 1), (3, 0.80, 0), (4, 0.80, 1), (5, 0.70, 1),
  (6, 0.60, 0), (7, 0.50, 1), (8, 0.40, 0), (9, 0.30, 0), (10, 0.20, 0)
) AS t(id, score, actual);
";

const FEATURES_SQL: &str = "\
CREATE OR REPLACE TABLE feat_src AS
SELECT * FROM (VALUES
  (1, 'a', 10.0, 'pos'),
  (2, 'a', 20.0, 'pos'),
  (3, 'a', 30.0, 'neg'),
  (4, 'b', 40.0, 'pos'),
  (5, 'b', NULL::DOUBLE, NULL::VARCHAR)
) AS t(day, grp, amount, label);
";

const EDGES_SQL: &str = "\
CREATE OR REPLACE TABLE edges AS
SELECT * FROM (VALUES
  ('a', 'b'),
  ('b', 'c'),
  ('c', 'a'),
  ('b', 'd'),
  ('x', 'y')
) AS t(src, dst);
";

const ORG_SQL: &str = "\
CREATE OR REPLACE TABLE org_nodes AS
SELECT * FROM (VALUES
  (1, NULL::INTEGER, 'company', 10),
  (2, 1, 'sales', 5),
  (3, 1, 'support', 7),
  (4, 2, 'emea', 3),
  (5, 2, 'apac', 2),
  (6, 4, 'uk', 1),
  (10, 4, NULL::VARCHAR, 2),
  (11, 10, 'london', 1),
  (9, NULL::INTEGER, 'foundation', 4),
  (7, 8, 'loop a', 100),
  (8, 7, 'loop b', 100)
) AS t(id, parent, name, amount);
";

const DENSE_GRAPH_SQL: &str = "\
CREATE OR REPLACE TABLE dense_graph AS
SELECT a AS src, b AS dst
FROM range(1, 13) r1(a), range(1, 13) r2(b)
WHERE a < b;
";

const REG_PTS_SQL: &str = "\
CREATE OR REPLACE TABLE reg_pts AS
SELECT 'g1' AS grp, i::DOUBLE AS x, 3.0 * i + 2.0 AS y FROM range(1, 11) t(i)
UNION ALL
SELECT 'g2' AS grp, i::DOUBLE AS x, -2.0 * i + 10.0 AS y FROM range(1, 11) t(i);
";

const KNN_TRAIN_SQL: &str = "\
CREATE OR REPLACE TABLE knn_train AS
SELECT * FROM (VALUES
  (1, 0.1, 0.2, 'a', 10.0),
  (2, 0.3, 0.1, 'a', 12.0),
  (3, 0.2, 0.4, 'a', 14.0),
  (4, 4.0, 3.1, 'b', 40.0),
  (5, 4.2, 3.3, 'b', 42.0),
  (6, 3.9, 2.8, 'b', 44.0)
) AS t(id, x1, x2, label, val);
";

const KNN_QUERY_SQL: &str = "\
CREATE OR REPLACE TABLE knn_query AS
SELECT * FROM (VALUES
  (10, 0.2, 0.2),
  (11, 4.1, 3.0),
  (12, NULL::DOUBLE, 1.0)
) AS t(nid, x1, x2);
";

const TS_DAILY_SQL: &str = "\
CREATE OR REPLACE TABLE ts_daily AS
SELECT day::DATE AS day, sales::DOUBLE AS sales
FROM (VALUES
  ('2026-01-01', 10.0),
  ('2026-01-02', 20.0),
  ('2026-01-05', 50.0)
) AS t(day, sales);
";

const TS_QUARTERLY_SQL: &str = "\
CREATE OR REPLACE TABLE ts_quarterly AS
SELECT 'b' AS s, t, (100 - 3 * t + [1, -2, 3, -2][(t - 1) % 4 + 1])::DOUBLE AS y
FROM range(1, 13) r(t);
";

const TS_HOURLY_SQL: &str = "\
CREATE OR REPLACE TABLE ts_hourly AS
SELECT grp, ts::TIMESTAMP AS bucket, v::DOUBLE AS v
FROM (VALUES
  ('a', '2026-01-01 00:00:00', 10.0),
  ('a', '2026-01-01 00:30:00', 14.0),
  ('a', '2026-01-01 01:00:00', 20.0),
  ('a', '2026-01-01 02:30:00', 50.0),
  ('b', '2026-01-01 00:00:00', 100.0),
  ('b', '2026-01-01 02:00:00', 200.0)
) AS t(grp, ts, v);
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
        std::fs::write(dir.join("models/06_scored.sql"), SCORED_SQL).unwrap();
        std::fs::write(dir.join("models/07_roc.sql"), ROC_SQL).unwrap();
        std::fs::write(dir.join("models/08_features.sql"), FEATURES_SQL).unwrap();
        std::fs::write(dir.join("models/09_edges.sql"), EDGES_SQL).unwrap();
        std::fs::write(dir.join("models/10_org.sql"), ORG_SQL).unwrap();
        std::fs::write(dir.join("models/11_dense_graph.sql"), DENSE_GRAPH_SQL).unwrap();
        std::fs::write(dir.join("models/12_reg_pts.sql"), REG_PTS_SQL).unwrap();
        std::fs::write(dir.join("models/13_knn_train.sql"), KNN_TRAIN_SQL).unwrap();
        std::fs::write(dir.join("models/14_knn_query.sql"), KNN_QUERY_SQL).unwrap();
        std::fs::write(dir.join("models/15_ts_daily.sql"), TS_DAILY_SQL).unwrap();
        std::fs::write(dir.join("models/16_ts_quarterly.sql"), TS_QUARTERLY_SQL).unwrap();
        std::fs::write(dir.join("models/17_ts_hourly.sql"), TS_HOURLY_SQL).unwrap();
        std::fs::write(dir.join("models/18_unpredicted.sql"), UNPREDICTED_SQL).unwrap();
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

    // Zero-IQR group (`flat`: [10, 10, 10, 10, 50] has Q1=Q3=10): consistently unflagged with NULL score.
    let flat_rows = proto
        .query("SELECT id, flagged, iqr_score FROM outliers_iqr WHERE region = 'flat' ORDER BY id");
    assert_eq!(flat_rows.len(), 5);
    for row in &flat_rows {
        assert_eq!(
            row["flagged"], false,
            "zero-IQR row should not be flagged: {row}"
        );
        assert!(
            row["iqr_score"].is_null(),
            "zero-IQR score should be NULL: {row}"
        );
    }

    // Drop outliers removes id=6 (18 rows total minus id=6 = 17; flat has zscore sd > 0 so check id=6 dropped, north clean).
    let clean_north = proto.query("SELECT count(*) AS n FROM clean_z WHERE region = 'north'");
    assert_eq!(clean_north[0]["n"], 6);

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

#[test]
fn evaluate_model_runs_classification_confusion_regression_and_roc() {
    let proto = Protocol::new();

    proto.record_op(
        "evaluate-model",
        "scored",
        &[],
        "eval_cls",
        &[
            "actual_column=actual",
            "predicted_column=predicted",
            "task=classification",
            "positive_label=y",
        ],
    );
    proto.record_op(
        "evaluate-model",
        "scored",
        &[],
        "eval_macro",
        &[
            "actual_column=actual",
            "predicted_column=predicted",
            "task=classification",
            "group_by=model",
        ],
    );
    proto.record_op(
        "evaluate-model",
        "scored",
        &[],
        "eval_cm",
        &[
            "actual_column=actual",
            "predicted_column=predicted",
            "task=confusion_matrix",
        ],
    );
    proto.record_op(
        "evaluate-model",
        "scored",
        &[],
        "eval_reg",
        &[
            "actual_column=y_true",
            "predicted_column=y_pred",
            "task=regression",
        ],
    );
    proto.record_op(
        "evaluate-model",
        "roc_data",
        &[],
        "eval_roc",
        &[
            "actual_column=actual",
            "predicted_column=score",
            "task=roc_curve",
            "positive_label=1",
        ],
    );
    proto.record_op(
        "evaluate-model",
        "scored_unpredicted",
        &[],
        "eval_unpredicted",
        &[
            "actual_column=actual",
            "predicted_column=predicted",
            "task=classification",
        ],
    );

    proto.arc_ok(&["run"]);

    let cls = proto.query("SELECT n, correct, round(accuracy, 3) AS acc, tp, fp, tn, fn, round(precision, 3) AS p, round(recall, 3) AS r, round(f1, 3) AS f1 FROM eval_cls");
    assert_eq!(cls.len(), 1);
    assert_eq!(cls[0]["n"], 6);
    assert_eq!(cls[0]["correct"], 4);
    assert_eq!(cls[0]["acc"], 0.667);
    assert_eq!(cls[0]["tp"], 2);
    assert_eq!(cls[0]["fp"], 1);
    assert_eq!(cls[0]["tn"], 2);
    assert_eq!(cls[0]["fn"], 1);
    assert_eq!(cls[0]["p"], 0.667);
    assert_eq!(cls[0]["r"], 0.667);
    assert_eq!(cls[0]["f1"], 0.667);

    let mac = proto.query("SELECT model, round(macro_f1, 3) AS mf1 FROM eval_macro");
    assert_eq!(mac[0]["model"], "m1");
    assert_eq!(mac[0]["mf1"], 0.667);

    let cm = proto.query("SELECT actual, predicted, n FROM eval_cm");
    assert_eq!(cm.len(), 4);

    let reg = proto.query(
        "SELECT n, round(mae, 4) AS mae, round(mse, 4) AS mse, round(r2, 4) AS r2 FROM eval_reg",
    );
    assert_eq!(reg[0]["n"], 6);
    // Errors: 2, -2, 0, 2, -2, 0 -> MAE = 8/6 = 1.3333, MSE = 16/6 = 2.6667
    assert_eq!(reg[0]["mae"], 1.3333);
    assert_eq!(reg[0]["mse"], 2.6667);

    let roc = proto.query("SELECT count(*) AS n_cutoffs, round(max(auc), 4) AS auc FROM eval_roc");
    assert_eq!(roc[0]["n_cutoffs"], 9);
    assert_eq!(roc[0]["auc"], 0.86);

    // Unpredicted class 'b' contributes 0.0 to macro_precision: avg(2/3, 0.0) = 1/3 = 0.3333.
    let unpred = proto.query("SELECT round(macro_precision, 4) AS mp, round(macro_recall, 4) AS mr FROM eval_unpredicted");
    assert_eq!(unpred[0]["mp"], 0.3333);
    assert_eq!(unpred[0]["mr"], 0.5);

    let reading = read_protocol(&proto.dir, &ReadOptions::default()).unwrap();
    for step_name in ["eval_cls", "eval_macro", "eval_cm", "eval_reg"] {
        let step = reading.steps.iter().find(|s| s.name == step_name).unwrap();
        assert_eq!(step.reads, vec!["scored"]);
    }
    let roc_step = reading.steps.iter().find(|s| s.name == "eval_roc").unwrap();
    assert_eq!(roc_step.reads, vec!["roc_data"]);
}

#[test]
fn build_features_runs_scale_encode_lag_roll_weight_and_bin_modes() {
    let proto = Protocol::new();

    proto.record_op(
        "build-features",
        "feat_src",
        &[],
        "feat_scale",
        &["mode=scale", "columns=amount", "scaler=minmax"],
    );
    proto.record_op(
        "build-features",
        "feat_src",
        &[],
        "feat_onehot",
        &[
            "mode=encode",
            "column=grp",
            "encoding=one_hot",
            "categories=a,b",
        ],
    );
    proto.record_op(
        "build-features",
        "feat_src",
        &[],
        "feat_freq",
        &["mode=encode", "column=grp", "encoding=frequency"],
    );
    proto.record_op(
        "build-features",
        "feat_src",
        &[],
        "feat_lag",
        &[
            "mode=lag_roll",
            "columns=amount",
            "partition_by=grp",
            "order_by=day asc",
            "lags=1",
            "windows=2",
        ],
    );
    proto.record_op(
        "build-features",
        "feat_src",
        &[],
        "feat_weight",
        &["mode=weight_rows", "column=label", "weight_scheme=balanced"],
    );
    proto.record_op(
        "build-features",
        "feat_src",
        &[],
        "feat_bin",
        &[
            "mode=bin",
            "column=amount",
            "buckets=2",
            "bin_strategy=quantile",
        ],
    );

    proto.arc_ok(&["run"]);

    let scaled =
        proto.query("SELECT day, round(amount_minmax, 4) AS s FROM feat_scale ORDER BY day");
    assert_eq!(scaled[0]["s"], 0.0);
    assert_eq!(scaled[3]["s"], 1.0);
    assert!(scaled[4]["s"].is_null());

    let onehot = proto.query("SELECT day, grp_a, grp_b FROM feat_onehot ORDER BY day");
    assert_eq!(onehot[0]["grp_a"], 1);
    assert_eq!(onehot[0]["grp_b"], 0);
    assert_eq!(onehot[3]["grp_a"], 0);
    assert_eq!(onehot[3]["grp_b"], 1);

    let freq = proto.query("SELECT day, round(grp_freq, 4) AS f FROM feat_freq ORDER BY day");
    assert_eq!(freq[0]["f"], 0.6);
    assert_eq!(freq[3]["f"], 0.4);

    // Group 'a' has amounts [10, 20, 30] on days [1, 2, 3]: day 3 lag_1 = 20, roll_avg_2 = (10+20)/2 = 15.
    let lag =
        proto.query("SELECT day, amount_lag_1, amount_roll_avg_2 FROM feat_lag WHERE day = 3");
    assert_eq!(lag[0]["amount_lag_1"], 20.0);
    assert_eq!(lag[0]["amount_roll_avg_2"], 15.0);

    // Label has 3 'pos', 1 'neg', 1 NULL -> N=4, K=2 -> pos weight = 4/(2*3)=0.6667, neg weight = 4/(2*1)=2.0, NULL -> NULL.
    let wt = proto.query("SELECT day, round(sample_weight, 4) AS w FROM feat_weight ORDER BY day");
    assert_eq!(wt[0]["w"], 0.6667);
    assert_eq!(wt[2]["w"], 2.0);
    assert!(wt[4]["w"].is_null());

    // Quantile bin into 2 buckets over [10, 20, 30, 40] + NULL -> bins [1, 1, 2, 2, NULL].
    let binned = proto.query("SELECT day, amount_bin FROM feat_bin ORDER BY day");
    assert_eq!(binned[0]["amount_bin"], 1);
    assert_eq!(binned[1]["amount_bin"], 1);
    assert_eq!(binned[2]["amount_bin"], 2);
    assert_eq!(binned[3]["amount_bin"], 2);
    assert!(binned[4]["amount_bin"].is_null());

    let reading = read_protocol(&proto.dir, &ReadOptions::default()).unwrap();
    for step_name in [
        "feat_scale",
        "feat_onehot",
        "feat_freq",
        "feat_lag",
        "feat_weight",
        "feat_bin",
    ] {
        let step = reading.steps.iter().find(|s| s.name == step_name).unwrap();
        assert_eq!(step.reads, vec!["feat_src"], "{step_name}");
    }
}

#[test]
fn walk_graph_runs_reachability_hierarchy_closure_rollup_and_degree() {
    let proto = Protocol::new();

    proto.record_op(
        "walk-graph",
        "edges",
        &[],
        "graph_reach",
        &[
            "mode=reachability",
            "source_column=src",
            "target_column=dst",
            "start='a'",
        ],
    );
    proto.record_op(
        "walk-graph",
        "dense_graph",
        &[],
        "graph_k12",
        &[
            "mode=reachability",
            "source_column=src",
            "target_column=dst",
            "start=1",
            "directed=false",
        ],
    );
    proto.record_op(
        "walk-graph",
        "edges",
        &[],
        "graph_deg",
        &["mode=degree", "source_column=src", "target_column=dst"],
    );
    proto.record_op(
        "walk-graph",
        "org_nodes",
        &[],
        "org_paths",
        &[
            "mode=hierarchy_paths",
            "id_column=id",
            "parent_column=parent",
            "label_column=name",
        ],
    );
    proto.record_op(
        "walk-graph",
        "org_nodes",
        &[],
        "org_closure",
        &["mode=closure", "id_column=id", "parent_column=parent"],
    );
    proto.record_op(
        "walk-graph",
        "org_nodes",
        &[],
        "org_rollup",
        &[
            "mode=rollup",
            "id_column=id",
            "parent_column=parent",
            "value_column=amount",
        ],
    );

    proto.arc_ok(&["run"]);

    // Cycle a->b->c->a terminates cleanly; reachable from 'a' are a(0), b(1), c(2), d(2); x,y unreachable.
    let reach = proto.query("SELECT node, depth FROM graph_reach ORDER BY depth, node");
    assert_eq!(reach.len(), 4);
    assert_eq!(reach[0]["node"], "a");
    assert_eq!(reach[0]["depth"], 0);
    assert_eq!(reach[3]["node"], "d");
    assert_eq!(reach[3]["depth"], 2);

    // Degree of 'b': in=1 (a->b), out=2 (b->c, b->d), total=3.
    let deg = proto
        .query("SELECT node, in_degree, out_degree, total_degree FROM graph_deg WHERE node = 'b'");
    assert_eq!(deg[0]["in_degree"], 1);
    assert_eq!(deg[0]["out_degree"], 2);
    assert_eq!(deg[0]["total_degree"], 3);

    // Hierarchy paths: 9 rooted nodes (loop 7-8 excluded); interior node 10 has NULL label so falls back to id '10'
    // and descendant 11 keeps a non-NULL path 'company > sales > emea > 10 > london'.
    let paths = proto.query("SELECT id, depth, path FROM org_paths ORDER BY id");
    assert_eq!(paths.len(), 9);
    let uk = paths.iter().find(|r| r["id"] == 6).unwrap();
    assert_eq!(uk["depth"], 3);
    assert_eq!(uk["path"], "company > sales > emea > uk");
    let london = paths.iter().find(|r| r["id"] == 11).unwrap();
    assert_eq!(london["depth"], 4);
    assert_eq!(london["path"], "company > sales > emea > 10 > london");

    // Closure: 16 original + 4 ancestors for node 10 + 5 ancestors for node 11 = 25 rows (loop 7-8 excluded).
    let clos = proto.query("SELECT count(*) AS n FROM org_closure");
    assert_eq!(clos[0]["n"], 25);

    // Rollup: node 1 (company) total = 28 + 2 + 1 = 31, descendants = 7.
    let roll = proto.query("SELECT id, total, descendants FROM org_rollup WHERE id = 1");
    assert_eq!(roll[0]["total"], 31);
    assert_eq!(roll[0]["descendants"], 7);

    // Verify search finds the three Batch B ops.
    for (query, expected) in [
        ("ROC Curve", "evaluate-model"),
        ("One-Hot Encode", "build-features"),
        ("WITH RECURSIVE", "walk-graph"),
    ] {
        let out = proto.arc_ok(&["operation", "search", "--json", query]);
        let hits: Vec<Value> = serde_json::from_str(&out).unwrap();
        assert!(
            hits.iter().any(|h| h["long_name"] == expected),
            "query {query:?} did not find {expected}: {hits:?}"
        );
    }

    // Undirected complete graph K_12 completes in O(V+E): 12 nodes, node 1 at depth 0, all 11 others at depth 1.
    let k12 =
        proto.query("SELECT count(*) AS n, count(*) FILTER (WHERE depth = 1) AS d1 FROM graph_k12");
    assert_eq!(k12[0]["n"], 12);
    assert_eq!(k12[0]["d1"], 11);

    // Verify lineage sees only the base tables (no recursive CTE ghosts).
    let reading = read_protocol(&proto.dir, &ReadOptions::default()).unwrap();
    for step_name in ["graph_reach", "graph_deg"] {
        let step = reading.steps.iter().find(|s| s.name == step_name).unwrap();
        assert_eq!(step.reads, vec!["edges"], "{step_name}");
    }
    let k12_step = reading
        .steps
        .iter()
        .find(|s| s.name == "graph_k12")
        .unwrap();
    assert_eq!(k12_step.reads, vec!["dense_graph"]);
    for step_name in ["org_paths", "org_closure", "org_rollup"] {
        let step = reading.steps.iter().find(|s| s.name == step_name).unwrap();
        assert_eq!(step.reads, vec!["org_nodes"], "{step_name}");
    }
}

#[test]
fn fit_regression_runs_summary_and_predict_grouped() {
    let proto = Protocol::new();

    proto.record_op(
        "fit-regression",
        "reg_pts",
        &[],
        "reg_summary",
        &["target_column=y", "predictor_column=x", "group_by=grp"],
    );
    proto.record_op(
        "fit-regression",
        "reg_pts",
        &[],
        "reg_pred",
        &[
            "target_column=y",
            "predictor_column=x",
            "group_by=grp",
            "output=predict",
            "predicted_column=y_hat",
            "residual_column=resid",
        ],
    );

    proto.arc_ok(&["run"]);

    let summary = proto.query("SELECT grp, n, round(slope, 6) AS slope, round(intercept, 6) AS intercept, round(r2, 6) AS r2, round(std_err, 6) AS se FROM reg_summary ORDER BY grp");
    assert_eq!(summary.len(), 2);
    assert_eq!(summary[0]["grp"], "g1");
    assert_eq!(summary[0]["n"], 10);
    assert_eq!(summary[0]["slope"], 3.0);
    assert_eq!(summary[0]["intercept"], 2.0);
    assert_eq!(summary[0]["r2"], 1.0);
    assert_eq!(summary[0]["se"], 0.0);
    assert_eq!(summary[1]["grp"], "g2");
    assert_eq!(summary[1]["slope"], -2.0);
    assert_eq!(summary[1]["intercept"], 10.0);

    let pred =
        proto.query("SELECT count(*) AS n, round(max(abs(resid)), 9) AS max_err FROM reg_pred");
    assert_eq!(pred[0]["n"], 20);
    assert_eq!(pred[0]["max_err"], 0.0);

    let reading = read_protocol(&proto.dir, &ReadOptions::default()).unwrap();
    for step_name in ["reg_summary", "reg_pred"] {
        let step = reading.steps.iter().find(|s| s.name == step_name).unwrap();
        assert_eq!(step.reads, vec!["reg_pts"], "{step_name}");
    }
}

#[test]
fn classify_neighbours_runs_classification_and_regression_with_null_preservation() {
    let proto = Protocol::new();

    proto.record_op(
        "classify-neighbours",
        "knn_query",
        &[("train", "knn_train")],
        "knn_cls",
        &[
            "features=x1,x2",
            "label_column=label",
            "k=3",
            "standardise=true",
        ],
    );
    proto.record_op(
        "classify-neighbours",
        "knn_query",
        &[("train", "knn_train")],
        "knn_reg",
        &[
            "features=x1,x2",
            "label_column=val",
            "k=3",
            "task=regress",
            "weights=uniform",
            "prediction_column=est_val",
        ],
    );
    proto.record_op(
        "classify-neighbours",
        "knn_query",
        &[("train", "knn_train")],
        "knn_cos_dist",
        &[
            "features=x1,x2",
            "label_column=label",
            "k=3",
            "metric=cosine_distance",
            "weights=distance",
        ],
    );

    proto.arc_ok(&["run"]);

    let cls = proto.query("SELECT nid, predicted FROM knn_cls ORDER BY nid");
    assert_eq!(cls.len(), 3);
    assert_eq!(cls[0]["predicted"], "a");
    assert_eq!(cls[1]["predicted"], "b");
    assert!(cls[2]["predicted"].is_null());

    // Mean of [10, 12, 14] = 12.0; mean of [40, 42, 44] = 42.0; NULL row -> NULL.
    let reg = proto.query("SELECT nid, round(est_val, 4) AS est_val FROM knn_reg ORDER BY nid");
    assert_eq!(reg[0]["est_val"], 12.0);
    assert_eq!(reg[1]["est_val"], 42.0);
    assert!(reg[2]["est_val"].is_null());

    // Distance-weighted cosine kNN also predicts non-null labels for valid queries and NULL for NULL query.
    let cos = proto.query("SELECT nid, predicted FROM knn_cos_dist ORDER BY nid");
    assert_eq!(cos.len(), 3);
    assert!(!cos[0]["predicted"].is_null());
    assert!(!cos[1]["predicted"].is_null());
    assert!(cos[2]["predicted"].is_null());

    let reading = read_protocol(&proto.dir, &ReadOptions::default()).unwrap();
    for step_name in ["knn_cls", "knn_reg", "knn_cos_dist"] {
        let step = reading.steps.iter().find(|s| s.name == step_name).unwrap();
        assert_eq!(step.reads, vec!["knn_query", "knn_train"], "{step_name}");
    }
}

#[test]
fn resample_series_runs_bucket_fill_gaps_difference_decompose_and_acf() {
    let proto = Protocol::new();

    proto.record_op(
        "resample-series",
        "ts_daily",
        &[],
        "ts_bucket_zero",
        &[
            "time_column=day",
            "value_column=sales",
            "mode=bucket",
            "interval=1 day",
            "aggregate=sum",
            "fill=zero",
        ],
    );
    proto.record_op(
        "resample-series",
        "ts_daily",
        &[],
        "ts_linear",
        &[
            "time_column=day",
            "value_column=sales",
            "mode=fill_gaps",
            "interval=1 day",
            "fill=linear",
            "inserted_column=inserted",
        ],
    );
    proto.record_op(
        "resample-series",
        "ts_daily",
        &[],
        "ts_diff",
        &[
            "time_column=day",
            "value_column=sales",
            "mode=difference",
            "transform=diff",
            "lag=1",
            "into=delta",
        ],
    );
    proto.record_op(
        "resample-series",
        "ts_quarterly",
        &[],
        "ts_decomp",
        &[
            "time_column=t",
            "value_column=y",
            "mode=decompose",
            "period=4",
            "group_by=s",
        ],
    );
    proto.record_op(
        "resample-series",
        "ts_quarterly",
        &[],
        "ts_acf",
        &[
            "time_column=t",
            "value_column=y",
            "mode=autocorrelation",
            "max_lag=4",
            "group_by=s",
        ],
    );
    // Unfilled bucket mode where the source time_column is literally named `bucket`.
    proto.record_op(
        "resample-series",
        "ts_hourly",
        &[],
        "ts_bkt_col_collision",
        &[
            "time_column=bucket",
            "value_column=v",
            "mode=bucket",
            "interval=1 hour",
            "aggregate=sum",
            "group_by=grp",
        ],
    );
    // Grouped fill_gaps with linear interpolation and off-grid timestamps (00:30, 02:30).
    proto.record_op(
        "resample-series",
        "ts_hourly",
        &[],
        "ts_offgrid_lin",
        &[
            "time_column=bucket",
            "value_column=v",
            "mode=fill_gaps",
            "interval=1 hour",
            "fill=linear",
            "group_by=grp",
            "inserted_column=inserted",
        ],
    );
    // Grouped ffill and bfill.
    proto.record_op(
        "resample-series",
        "ts_hourly",
        &[],
        "ts_ffill",
        &[
            "time_column=bucket",
            "value_column=v",
            "mode=fill_gaps",
            "interval=1 hour",
            "fill=ffill",
            "group_by=grp",
        ],
    );
    proto.record_op(
        "resample-series",
        "ts_hourly",
        &[],
        "ts_bfill",
        &[
            "time_column=bucket",
            "value_column=v",
            "mode=fill_gaps",
            "interval=1 hour",
            "fill=bfill",
            "group_by=grp",
        ],
    );
    // Additional difference transforms: cumsum, pct_change, rolling_avg.
    proto.record_op(
        "resample-series",
        "ts_daily",
        &[],
        "ts_cumsum",
        &[
            "time_column=day",
            "value_column=sales",
            "mode=difference",
            "transform=cumsum",
            "into=running",
        ],
    );
    proto.record_op(
        "resample-series",
        "ts_daily",
        &[],
        "ts_pct",
        &[
            "time_column=day",
            "value_column=sales",
            "mode=difference",
            "transform=pct_change",
            "lag=1",
            "into=pct",
        ],
    );
    proto.record_op(
        "resample-series",
        "ts_daily",
        &[],
        "ts_roll",
        &[
            "time_column=day",
            "value_column=sales",
            "mode=difference",
            "transform=rolling_avg",
            "window=2",
            "into=ma2",
        ],
    );
    // Odd-period decompose and ungrouped autocorrelation.
    proto.record_op(
        "resample-series",
        "ts_quarterly",
        &[],
        "ts_decomp_odd",
        &[
            "time_column=t",
            "value_column=y",
            "mode=decompose",
            "period=3",
        ],
    );
    proto.record_op(
        "resample-series",
        "ts_quarterly",
        &[],
        "ts_acf_ungrouped",
        &[
            "time_column=t",
            "value_column=y",
            "mode=autocorrelation",
            "max_lag=3",
        ],
    );

    proto.arc_ok(&["run"]);

    // 5 days (Jan 1..5); missing Jan 3 and Jan 4 filled with 0.0.
    let bkt = proto.query("SELECT count(*) AS n, sum(value) AS total FROM ts_bucket_zero");
    assert_eq!(bkt[0]["n"], 5);
    assert_eq!(bkt[0]["total"], 80.0);

    // Linear interpolation between Jan 2 (20) and Jan 5 (50): Jan 3 = 30, Jan 4 = 40, both inserted=true.
    let lin = proto.query("SELECT sales, inserted FROM ts_linear ORDER BY day");
    assert_eq!(lin.len(), 5);
    assert_eq!(lin[2]["sales"], 30.0);
    assert_eq!(lin[2]["inserted"], true);
    assert_eq!(lin[3]["sales"], 40.0);
    assert_eq!(lin[3]["inserted"], true);

    // Diff over [10, 20, 50] -> [NULL, 10, 30].
    let diff = proto.query("SELECT delta FROM ts_diff ORDER BY day");
    assert!(diff[0]["delta"].is_null());
    assert_eq!(diff[1]["delta"], 10.0);
    assert_eq!(diff[2]["delta"], 30.0);

    // Exact linear + seasonal series: trend recovers 100 - 3*t and remainder is 0 everywhere trend is defined.
    let dec = proto.query("SELECT count(trend) AS n_trend, round(max(abs(remainder)), 9) AS max_rem, round(sum(seasonal) FILTER (WHERE t <= 4), 9) AS seas_sum FROM ts_decomp");
    assert_eq!(dec[0]["n_trend"], 8);
    assert_eq!(dec[0]["max_rem"], 0.0);
    assert_eq!(dec[0]["seas_sum"], 0.0);

    // ACF: lag 0 is exactly 1.0, 5 rows (lags 0..=4).
    let acf = proto.query("SELECT lag, round(autocorrelation, 6) AS r FROM ts_acf ORDER BY lag");
    assert_eq!(acf.len(), 5);
    assert_eq!(acf[0]["lag"], 0);
    assert_eq!(acf[0]["r"], 1.0);

    // Unfilled bucket mode with source column literally named `bucket`:
    // group 'a' 00:00 (10) + 00:30 (14) collapse into one 00:00 bucket = 24.0; 3 buckets for 'a' + 2 for 'b' = 5 rows.
    let bkt_col = proto.query(
        "SELECT grp, bucket::VARCHAR AS b, value FROM ts_bkt_col_collision ORDER BY grp, bucket",
    );
    assert_eq!(bkt_col.len(), 5);
    assert_eq!(bkt_col[0]["grp"], "a");
    assert_eq!(bkt_col[0]["value"], 24.0);

    // Off-grid observations (00:30=14, 02:30=50) survive in fill_gaps and missing 02:00 slot interpolates between 01:00 (20) and 02:30 (50) -> 40.0;
    // group 'b' missing 01:00 interpolates between 00:00 (100) and 02:00 (200) -> 150.0.
    let off_a = proto.query("SELECT bucket::VARCHAR AS ts, round(v, 4) AS v, inserted FROM ts_offgrid_lin WHERE grp = 'a' ORDER BY bucket");
    assert_eq!(off_a.len(), 5);
    assert_eq!(off_a[1]["v"], 14.0);
    assert_eq!(off_a[1]["inserted"], false);
    assert_eq!(off_a[3]["v"], 40.0);
    assert_eq!(off_a[3]["inserted"], true);
    assert_eq!(off_a[4]["v"], 50.0);
    assert_eq!(off_a[4]["inserted"], false);

    let off_b = proto.query(
        "SELECT round(v, 4) AS v, inserted FROM ts_offgrid_lin WHERE grp = 'b' ORDER BY bucket",
    );
    assert_eq!(off_b.len(), 3);
    assert_eq!(off_b[1]["v"], 150.0);
    assert_eq!(off_b[1]["inserted"], true);

    // ffill/bfill for group 'b' at 01:00 -> ffill=100.0, bfill=200.0.
    let ff = proto.query("SELECT v FROM ts_ffill WHERE grp = 'b' ORDER BY bucket");
    assert_eq!(ff[1]["v"], 100.0);
    let bf = proto.query("SELECT v FROM ts_bfill WHERE grp = 'b' ORDER BY bucket");
    assert_eq!(bf[1]["v"], 200.0);

    // cumsum: [10, 30, 80]; pct_change: [NULL, 1.0, 1.5]; rolling_avg(2): [10, 15, 35].
    let cs = proto.query("SELECT running FROM ts_cumsum ORDER BY day");
    assert_eq!(cs[2]["running"], 80.0);
    let pc = proto.query("SELECT round(pct, 4) AS pct FROM ts_pct ORDER BY day");
    assert!(pc[0]["pct"].is_null());
    assert_eq!(pc[1]["pct"], 1.0);
    assert_eq!(pc[2]["pct"], 1.5);
    let ma = proto.query("SELECT round(ma2, 4) AS ma2 FROM ts_roll ORDER BY day");
    assert_eq!(ma[1]["ma2"], 15.0);
    assert_eq!(ma[2]["ma2"], 35.0);

    // Odd-period decompose (period=3): 10 defined trend rows (first and last are NULL).
    let odd = proto.query("SELECT count(trend) AS n_trend FROM ts_decomp_odd");
    assert_eq!(odd[0]["n_trend"], 10);

    // Ungrouped ACF: lag 0 = 1.0, 4 rows (lags 0..=3).
    let uacf = proto
        .query("SELECT lag, round(autocorrelation, 6) AS r FROM ts_acf_ungrouped ORDER BY lag");
    assert_eq!(uacf.len(), 4);
    assert_eq!(uacf[0]["r"], 1.0);

    // Verify search finds the three Batch C ops.
    for (query, expected) in [
        ("Linear Regression", "fit-regression"),
        ("k-NN", "classify-neighbours"),
        ("time_bucket", "resample-series"),
    ] {
        let out = proto.arc_ok(&["operation", "search", "--json", query]);
        let hits: Vec<Value> = serde_json::from_str(&out).unwrap();
        assert!(
            hits.iter().any(|h| h["long_name"] == expected),
            "query {query:?} did not find {expected}: {hits:?}"
        );
    }

    // Verify lineage sees only the base tables.
    let reading = read_protocol(&proto.dir, &ReadOptions::default()).unwrap();
    for step_name in ["ts_bucket_zero", "ts_linear", "ts_diff"] {
        let step = reading.steps.iter().find(|s| s.name == step_name).unwrap();
        assert_eq!(step.reads, vec!["ts_daily"], "{step_name}");
    }
    for step_name in ["ts_decomp", "ts_acf"] {
        let step = reading.steps.iter().find(|s| s.name == step_name).unwrap();
        assert_eq!(step.reads, vec!["ts_quarterly"], "{step_name}");
    }
}
