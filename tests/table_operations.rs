//! End-to-end integration tests for the eight `shape.table` and correlation
//! catalogue operations: `pivot-table`, `unpivot-table`, `transpose-table`,
//! `rollup-rows`, `window-column`, `normalise-table`, `split-table`, and
//! `correlate-columns`.
//!
//! Each test drives the real `arc` binary to record steps, runs them on DuckDB
//! via `arc run`, queries the materialised tables to assert exact results,
//! checks `operation_model` byte parity and `arc operation read` round-trips,
//! and verifies `read_protocol` reads every generated model cleanly via DuckDB.

use std::path::PathBuf;
use std::process::{Command, Output};

use arcform::spec::{OperationRequest, ReadOptions, operation_model, read_protocol};
use serde_json::{Map, Value, json};

const MANIFEST: &str = "\
name: table_ops
engine: duckdb
db: table_ops.duckdb

steps:
  - name: seed_orders
    sql: models/01_orders.sql
  - name: seed_wide
    sql: models/02_wide.sql
  - name: seed_metrics
    sql: models/03_metrics.sql
  - name: seed_nums
    sql: models/04_nums.sql
";

const ORDERS_SQL: &str = "\
CREATE OR REPLACE TABLE orders AS
SELECT * FROM (VALUES
  (1, 'Alice', 'north', 'widget', 120.0, DATE '2026-01-01'),
  (2, 'Bob',   'west',  'gadget',  80.5, DATE '2026-01-02'),
  (3, 'Alice', 'north', 'gizmo',   99.9, DATE '2026-01-05'),
  (4, 'Cara',  'east',  'widget', 300.0, DATE '2026-01-06'),
  (5, 'Bob',   'west',  'widget',  NULL, DATE '2026-01-07'),
  (6, 'Alice', NULL,    'widget',  50.0, DATE '2026-01-08')
) AS t(order_id, customer, region, product, amount, order_date);
";

const WIDE_SQL: &str = "\
CREATE OR REPLACE TABLE wide AS
SELECT * FROM (VALUES
  ('Alice', 10, NULL::INTEGER),
  ('Bob',   20, 30)
) AS t(customer, q1, q2);
";

const METRICS_SQL: &str = "\
CREATE OR REPLACE TABLE metrics AS
SELECT * FROM (VALUES
  ('Alice', 52.5, 13.4),
  ('Bob',   48.8,  2.3)
) AS t(customer, lat, lon);
";

const NUMS_SQL: &str = "\
CREATE OR REPLACE TABLE nums AS
SELECT * FROM (VALUES
  (1.0, 2.0, 10.0),
  (2.0, 4.0,  8.0),
  (3.0, 6.0,  9.0),
  (4.0, NULL, 7.0),
  (4.0, 8.0,  7.0)
) AS t(x, y, z);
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
        std::fs::write(dir.join("models/01_orders.sql"), ORDERS_SQL).unwrap();
        std::fs::write(dir.join("models/02_wide.sql"), WIDE_SQL).unwrap();
        std::fs::write(dir.join("models/03_metrics.sql"), METRICS_SQL).unwrap();
        std::fs::write(dir.join("models/04_nums.sql"), NUMS_SQL).unwrap();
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

    fn record_op(&self, op: &str, on: &str, name: &str, args: &[&str]) {
        let mut cmd = vec!["operation", "record", op, "--on", on, "--name", name];
        for arg in args {
            cmd.push("--arg");
            cmd.push(arg);
        }
        self.arc_ok(&cmd);
    }

    fn model_of(&self, step_name: &str) -> String {
        let manifest = arcform::spec::Manifest::load(&self.dir).unwrap();
        let step = manifest
            .top_level_steps()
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

fn as_map(value: Value) -> Map<String, Value> {
    value.as_object().cloned().expect("json object")
}

#[test]
fn all_eight_operations_record_run_read_back_and_pass_lineage() {
    let proto = Protocol::new();

    // 1. pivot-table
    proto.record_op(
        "pivot-table",
        "orders",
        "pivoted_orders",
        &["on=product", "values=sum(amount)", "group_by=region"],
    );

    // 2. unpivot-table (exclude and include nulls)
    proto.record_op(
        "unpivot-table",
        "wide",
        "unpivoted_exclude",
        &["columns=q1,q2", "name_column=quarter", "value_column=val"],
    );
    proto.record_op(
        "unpivot-table",
        "wide",
        "unpivoted_include",
        &[
            "columns=q1,q2",
            "name_column=quarter",
            "value_column=val",
            "nulls=include",
        ],
    );

    // 3. transpose-table (numeric + mixed with value_type + default row headers)
    proto.record_op(
        "transpose-table",
        "metrics",
        "transposed_numeric",
        &[
            "header_column=customer",
            "columns=lat,lon",
            "name_column=measure",
        ],
    );
    proto.record_op(
        "transpose-table",
        "metrics",
        "transposed_text",
        &["value_type=VARCHAR"],
    );

    // 4. rollup-rows (rollup, cube, grouping_sets)
    proto.record_op(
        "rollup-rows",
        "orders",
        "rollup_subtotals",
        &[
            "group_by=region,product",
            "aggregates=sum(amount) AS total",
            "grouping_column=grp",
        ],
    );
    proto.record_op(
        "rollup-rows",
        "orders",
        "cube_subtotals",
        &[
            "group_by=region,product",
            "aggregates=count(*) AS n",
            "mode=cube",
        ],
    );
    proto.record_op(
        "rollup-rows",
        "orders",
        "gsets_subtotals",
        &[
            "group_by=region,product",
            "aggregates=sum(amount) AS total",
            "mode=grouping_sets",
            "sets=(region), (product), ()",
        ],
    );

    // 5. window-column (running total + grand total)
    proto.record_op(
        "window-column",
        "orders",
        "windowed_running",
        &[
            "column=running_total",
            "expression=sum(amount)",
            "partition_by=product",
            "order_by=order_date asc, order_id asc",
            "frame=ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW",
        ],
    );
    proto.record_op(
        "window-column",
        "orders",
        "windowed_grand",
        &["column=grand_total", "expression=sum(amount)"],
    );

    // 6. normalise-table
    proto.record_op(
        "normalise-table",
        "orders",
        "normalised_orders",
        &[
            "group_by=customer",
            "value=product",
            "count=3",
            "order_by=order_date asc, order_id asc",
        ],
    );

    // 7. split-table (all four modes, tagging and extracting)
    proto.record_op(
        "split-table",
        "orders",
        "split_key_north",
        &["mode=by_key", "column=region", "value='north'"],
    );
    proto.record_op(
        "split-table",
        "orders",
        "split_key_tagged",
        &["mode=by_key", "column=region", "split_column=region_group"],
    );
    proto.record_op(
        "split-table",
        "orders",
        "split_size_chunk2",
        &["mode=by_size", "size=2", "order_by=order_id asc", "part=2"],
    );
    proto.record_op(
        "split-table",
        "orders",
        "split_parts_hash",
        &["mode=by_parts", "parts=3", "column=customer"],
    );
    proto.record_op(
        "split-table",
        "orders",
        "split_cond_rem",
        &[
            "mode=by_condition",
            "condition=amount > 100",
            "branch=remainder",
        ],
    );
    proto.record_op(
        "split-table",
        "orders",
        "split_cond_all",
        &["mode=by_condition", "condition=amount > 100"],
    );

    // 8. correlate-columns (pearson pairs/matrix, spearman, covariance, crosstab pairs/matrix)
    proto.record_op(
        "correlate-columns",
        "nums",
        "corr_pearson_pairs",
        &["columns=x,y,z"],
    );
    proto.record_op(
        "correlate-columns",
        "nums",
        "corr_pearson_matrix",
        &["columns=x,y,z", "shape=matrix"],
    );
    proto.record_op(
        "correlate-columns",
        "nums",
        "corr_spearman_pairs",
        &["columns=x,y,z", "method=spearman"],
    );
    proto.record_op(
        "correlate-columns",
        "nums",
        "corr_cov_pop",
        &["columns=x,y", "method=covariance_population"],
    );
    proto.record_op(
        "correlate-columns",
        "orders",
        "corr_xtab_pairs",
        &["columns=region,product", "method=crosstab"],
    );
    proto.record_op(
        "correlate-columns",
        "orders",
        "corr_xtab_matrix",
        &["columns=region,product", "method=crosstab", "shape=matrix"],
    );

    // Verify lineage reading via `read_protocol` BEFORE running: every generated
    // step must be read by DuckDB (`read_by == "duckdb"`) and read its exact source table.
    let reading = read_protocol(&proto.dir, &ReadOptions::default()).expect("read_protocol");
    let expected_sources = [
        ("pivoted_orders", "orders"),
        ("unpivoted_exclude", "wide"),
        ("unpivoted_include", "wide"),
        ("transposed_numeric", "metrics"),
        ("transposed_text", "metrics"),
        ("rollup_subtotals", "orders"),
        ("cube_subtotals", "orders"),
        ("gsets_subtotals", "orders"),
        ("windowed_running", "orders"),
        ("windowed_grand", "orders"),
        ("normalised_orders", "orders"),
        ("split_key_north", "orders"),
        ("split_key_tagged", "orders"),
        ("split_size_chunk2", "orders"),
        ("split_parts_hash", "orders"),
        ("split_cond_rem", "orders"),
        ("split_cond_all", "orders"),
        ("corr_pearson_pairs", "nums"),
        ("corr_pearson_matrix", "nums"),
        ("corr_spearman_pairs", "nums"),
        ("corr_cov_pop", "nums"),
        ("corr_xtab_pairs", "orders"),
        ("corr_xtab_matrix", "orders"),
    ];
    for (step_name, source) in expected_sources {
        let step = reading
            .steps
            .iter()
            .find(|s| s.name == step_name)
            .unwrap_or_else(|| panic!("missing step `{step_name}` in reading"));
        assert_eq!(
            step.reads,
            vec![source.to_string()],
            "step `{step_name}` reads mismatch: {:?}",
            step.reads
        );
        assert_eq!(
            step.creates,
            vec![step_name.to_string()],
            "step `{step_name}` creates mismatch: {:?}",
            step.creates
        );
        for stmt in &step.statements {
            assert_eq!(
                stmt.read_by, "duckdb",
                "step `{step_name}` statement not read by duckdb: {stmt:?}"
            );
        }
        // Round-trip via `arc operation read`.
        let read_out = proto.arc_ok(&["operation", "read", step_name]);
        let read_json: Value = serde_json::from_str(&read_out).expect("read json");
        assert_eq!(
            read_json["as_recorded"], true,
            "step `{step_name}` not as_recorded: {read_json}"
        );
    }

    // Run the full Protocol on real DuckDB 2.0.1!
    proto.arc_ok(&["run"]);

    // Assert exact DuckDB execution results for all 8 operations:
    // 1. pivot-table
    let rows = proto.query(
        "SELECT region, CAST(widget AS DOUBLE) AS widget, CAST(gizmo AS DOUBLE) AS gizmo FROM pivoted_orders WHERE region = 'north'",
    );
    assert_eq!(
        rows,
        vec![json!({ "region": "north", "widget": 120.0, "gizmo": 99.9 })]
    );

    // 2. unpivot-table
    let ex = proto.query("SELECT count(*) AS n FROM unpivoted_exclude");
    assert_eq!(ex, vec![json!({ "n": 3 })]);
    let inc = proto.query("SELECT count(*) AS n FROM unpivoted_include");
    assert_eq!(inc, vec![json!({ "n": 4 })]);

    // 3. transpose-table
    let tr_num = proto.query(
        "SELECT measure, CAST(Alice AS DOUBLE) AS Alice, CAST(Bob AS DOUBLE) AS Bob FROM transposed_numeric ORDER BY measure",
    );
    assert_eq!(
        tr_num,
        vec![
            json!({ "measure": "lat", "Alice": 52.5, "Bob": 48.8 }),
            json!({ "measure": "lon", "Alice": 13.4, "Bob": 2.3 }),
        ]
    );
    let tr_txt =
        proto.query("SELECT \"column\", row_1, row_2 FROM transposed_text ORDER BY \"column\"");
    assert_eq!(tr_txt.len(), 3);
    assert_eq!(
        tr_txt[0],
        json!({ "column": "customer", "row_1": "Alice", "row_2": "Bob" })
    );

    // 4. rollup-rows
    let grand = proto
        .query("SELECT CAST(round(total, 2) AS DOUBLE) AS t FROM rollup_subtotals WHERE grp = 3");
    assert_eq!(grand, vec![json!({ "t": 650.4 })]);
    let cube_rows = proto.query("SELECT count(*) AS n FROM cube_subtotals");
    assert!(cube_rows[0]["n"].as_i64().unwrap() > 10);
    // Both the `(region)` subtotal for `region IS NULL` (50.0) and the grand total `()` (650.4).
    let gsets_grand = proto.query(
        "SELECT CAST(round(total, 2) AS DOUBLE) AS t FROM gsets_subtotals WHERE region IS NULL AND product IS NULL ORDER BY t",
    );
    assert_eq!(
        gsets_grand,
        vec![json!({ "t": 50.0 }), json!({ "t": 650.4 })]
    );

    // 5. window-column
    let running = proto.query(
        "SELECT order_id, CAST(running_total AS DOUBLE) AS running_total FROM windowed_running WHERE product = 'widget' ORDER BY order_id",
    );
    assert_eq!(
        running,
        vec![
            json!({ "order_id": 1, "running_total": 120.0 }),
            json!({ "order_id": 4, "running_total": 420.0 }),
            json!({ "order_id": 5, "running_total": 420.0 }),
            json!({ "order_id": 6, "running_total": 470.0 }),
        ]
    );
    let grand_win = proto.query(
        "SELECT count(DISTINCT round(grand_total, 2)) AS c, CAST(round(min(grand_total), 2) AS DOUBLE) AS g FROM windowed_grand",
    );
    assert_eq!(grand_win, vec![json!({ "c": 1, "g": 650.4 })]);

    // 6. normalise-table
    let norm = proto.query(
        "SELECT customer, product_1, product_2, product_3 FROM normalised_orders ORDER BY customer",
    );
    assert_eq!(
        norm,
        vec![
            json!({ "customer": "Alice", "product_1": "widget", "product_2": "gizmo", "product_3": "widget" }),
            json!({ "customer": "Bob",   "product_1": "gadget", "product_2": "widget", "product_3": null }),
            json!({ "customer": "Cara",  "product_1": "widget", "product_2": null,     "product_3": null }),
        ]
    );

    // 7. split-table
    let key_north = proto.query("SELECT count(*) AS n FROM split_key_north");
    assert_eq!(key_north, vec![json!({ "n": 2 })]);
    let key_tag = proto.query(
        "SELECT count(DISTINCT region_group) AS groups, count(*) AS total FROM split_key_tagged",
    );
    assert_eq!(key_tag, vec![json!({ "groups": 4, "total": 6 })]);
    let chunk2 = proto.query("SELECT order_id FROM split_size_chunk2 ORDER BY order_id");
    assert_eq!(
        chunk2,
        vec![json!({ "order_id": 3 }), json!({ "order_id": 4 })]
    );
    // Hash-partitioning keeps every row for the same customer in one part.
    let hash_check = proto.query(
        "SELECT max(distinct_parts) AS m FROM (SELECT customer, count(DISTINCT split) AS distinct_parts FROM split_parts_hash GROUP BY customer)",
    );
    assert_eq!(hash_check, vec![json!({ "m": 1 })]);
    // Remainder includes NULL amount (order_id 5) as well as <= 100 (order_ids 2, 3, 6).
    let rem = proto.query("SELECT order_id FROM split_cond_rem ORDER BY order_id");
    assert_eq!(
        rem,
        vec![
            json!({ "order_id": 2 }),
            json!({ "order_id": 3 }),
            json!({ "order_id": 5 }),
            json!({ "order_id": 6 }),
        ]
    );
    let cond_all = proto.query("SELECT count(*) FILTER (WHERE split) AS t, count(*) FILTER (WHERE NOT split) AS f FROM split_cond_all");
    assert_eq!(cond_all, vec![json!({ "t": 2, "f": 4 })]);

    // 8. correlate-columns
    let pearson = proto.query(
        "SELECT round(value, 4) AS r, n FROM corr_pearson_pairs WHERE column_a = 'x' AND column_b = 'y'",
    );
    assert_eq!(pearson, vec![json!({ "r": 1.0, "n": 4 })]);
    let p_mat = proto
        .query("SELECT column_a, round(y, 4) AS y FROM corr_pearson_matrix WHERE column_a = 'x'");
    assert_eq!(p_mat, vec![json!({ "column_a": "x", "y": 1.0 })]);
    let spearman = proto.query(
        "SELECT round(value, 4) AS r, n FROM corr_spearman_pairs WHERE column_a = 'x' AND column_b = 'y'",
    );
    assert_eq!(spearman, vec![json!({ "r": 1.0, "n": 4 })]);
    let cov = proto.query(
        "SELECT round(value, 4) AS v, n FROM corr_cov_pop WHERE column_a = 'x' AND column_b = 'y'",
    );
    assert_eq!(cov, vec![json!({ "v": 2.5, "n": 4 })]);
    // Crosstab: 4 distinct regions (east, north, west, NULL) x 3 distinct products = 12 cells, 6 distinct pairs -> 6 zeros.
    let xtab = proto.query("SELECT count(*) AS cells, sum(n) AS total, count(*) FILTER (WHERE n = 0) AS zeros FROM corr_xtab_pairs");
    assert_eq!(xtab, vec![json!({ "cells": 12, "total": 6, "zeros": 6 })]);
    // Specifically check that (NULL, gadget) is 0 (no false NULL=NULL match on LEFT JOIN).
    let null_gadget =
        proto.query("SELECT n FROM corr_xtab_pairs WHERE region IS NULL AND product = 'gadget'");
    assert_eq!(null_gadget, vec![json!({ "n": 0 })]);
    let xtab_mat = proto.query("SELECT widget, gadget FROM corr_xtab_matrix WHERE region IS NULL");
    assert_eq!(xtab_mat, vec![json!({ "widget": 1, "gadget": 0 })]);
}

#[test]
fn operation_model_matches_cli_record_byte_for_byte_for_all_eight_operations() {
    let proto = Protocol::new();
    let empty_reads = Map::new();

    let cases: Vec<(&str, &str, &str, Vec<&str>, Value)> = vec![
        (
            "pivot-table",
            "orders",
            "m_pivot",
            vec!["on=product", "values=sum(amount)", "group_by=region"],
            json!({ "on": ["product"], "values": "sum(amount)", "group_by": ["region"] }),
        ),
        (
            "unpivot-table",
            "wide",
            "m_unpivot",
            vec!["columns=q1,q2", "nulls=include"],
            json!({ "columns": ["q1", "q2"], "nulls": "include" }),
        ),
        (
            "transpose-table",
            "metrics",
            "m_transpose",
            vec!["header_column=customer", "columns=lat,lon"],
            json!({ "header_column": "customer", "columns": ["lat", "lon"] }),
        ),
        (
            "rollup-rows",
            "orders",
            "m_rollup",
            vec![
                "group_by=region,product",
                "aggregates=count(*) AS n",
                "mode=cube",
            ],
            json!({ "group_by": ["region", "product"], "aggregates": "count(*) AS n", "mode": "cube" }),
        ),
        (
            "window-column",
            "orders",
            "m_window",
            vec![
                "column=rn",
                "expression=row_number()",
                "order_by=order_id asc",
            ],
            json!({ "column": "rn", "expression": "row_number()", "order_by": "order_id asc" }),
        ),
        (
            "normalise-table",
            "orders",
            "m_normalise",
            vec!["group_by=customer", "value=product", "count=2"],
            json!({ "group_by": ["customer"], "value": "product", "count": 2 }),
        ),
        (
            "split-table",
            "orders",
            "m_split",
            vec!["mode=by_size", "size=3", "part=1"],
            json!({ "mode": "by_size", "size": 3, "part": 1 }),
        ),
        (
            "correlate-columns",
            "nums",
            "m_corr",
            vec!["columns=x,y", "method=spearman", "shape=matrix"],
            json!({ "columns": ["x", "y"], "method": "spearman", "shape": "matrix" }),
        ),
    ];

    for (op, on, name, cli_args, json_args) in cases {
        proto.record_op(op, on, name, &cli_args);
        let on_disk = proto.model_of(name);
        let arguments = as_map(json_args);
        let rendered = operation_model(&OperationRequest {
            long_name: op,
            on: Some(on),
            reads: &empty_reads,
            name,
            arguments: &arguments,
            description: None,
            stage: None,
            group: None,
            tags: &[],
            secrets: &[],
            connection: None,
        })
        .unwrap_or_else(|e| panic!("operation_model failed for {op}: {e}"));
        assert_eq!(rendered.model, on_disk, "model bytes differed for `{op}`");
        assert!(rendered.notes.is_empty());
    }
}

#[test]
fn window_column_name_clash_fails_run_and_rolls_back_transaction() {
    let proto = Protocol::new();
    // `orders` already has a column named `amount`, so renaming `__arc_derived` to `amount` fails.
    proto.record_op(
        "window-column",
        "orders",
        "clashing_window",
        &["column=amount", "expression=sum(amount)"],
    );
    let out = proto.arc(&["run"]);
    assert!(
        !out.status.success(),
        "expected column name clash to fail `arc run`"
    );
    // Transaction rolled back: no partial `clashing_window` table survives.
    let tables = proto.query(
        "SELECT table_name FROM information_schema.tables WHERE table_name = 'clashing_window'",
    );
    assert!(
        tables.is_empty(),
        "partial table survived rollback: {tables:?}"
    );
}

#[test]
fn search_finds_all_eight_operations_by_long_name_and_alias() {
    let proto = Protocol::new();
    for (query, expected) in [
        ("pivot-table", "pivot-table"),
        ("unstack", "pivot-table"),
        ("melt", "unpivot-table"),
        ("Table Transposer", "transpose-table"),
        ("GROUPING SETS", "rollup-rows"),
        ("window-column", "window-column"),
        ("Row Flattener", "normalise-table"),
        ("partition_by", "split-table"),
        ("corr", "correlate-columns"),
    ] {
        let out = proto.arc_ok(&["operation", "search", "--json", query]);
        let hits: Vec<Value> = serde_json::from_str(&out).expect("search json");
        assert!(
            hits.iter().any(|h| h["long_name"] == expected),
            "query {query:?} did not find `{expected}` in {hits:?}"
        );
    }
}

#[cfg(feature = "mcp")]
#[test]
fn mcp_operation_record_writes_same_bytes_as_cli_for_new_operations() {
    use std::io::Write;
    use std::process::Stdio;

    let proto_cli = Protocol::new();
    let proto_mcp = Protocol::new();

    proto_cli.record_op(
        "correlate-columns",
        "nums",
        "corr_step",
        &["columns=x,y", "method=pearson", "shape=matrix"],
    );

    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "operation_record",
            "arguments": {
                "operation": "correlate-columns",
                "on": "nums",
                "name": "corr_step",
                "arguments": {
                    "columns": ["x", "y"],
                    "method": "pearson",
                    "shape": "matrix"
                }
            }
        }
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(&proto_mcp.dir)
        .env("ARCFORM_HISTORY_DIR", &proto_mcp.history)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn arc mcp");
    writeln!(child.stdin.take().unwrap(), "{req}").unwrap();
    let out = child.wait_with_output().expect("wait arc mcp");
    assert!(
        out.status.success(),
        "arc mcp failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let resp: Value = serde_json::from_slice(&out.stdout).expect("mcp response");
    assert_eq!(resp["result"]["isError"], false, "mcp error: {resp}");
    assert_eq!(
        proto_mcp.model_of("corr_step"),
        proto_cli.model_of("corr_step"),
        "MCP and CLI wrote different model bytes"
    );
}

#[test]
fn reserved_keyword_table_and_column_names_execute_cleanly() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = root.path().join("kw");
    let history = root.path().join("history");
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(
        dir.join("arcform.yaml"),
        "name: kw\nengine: duckdb\ndb: kw.duckdb\nsteps:\n  - name: seed\n    sql: models/01_seed.sql\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("models/01_seed.sql"),
        "CREATE OR REPLACE TABLE \"order\" AS SELECT * FROM (VALUES ('a', 'x', 10.0), ('a', 'y', 20.0), ('b', 'x', 30.0)) AS t(\"select\", \"group\", \"from\");\n",
    )
    .unwrap();
    let proto = Protocol {
        _root: root,
        dir,
        history,
    };

    proto.record_op(
        "pivot-table",
        "order",
        "kw_pivot",
        &["on=group", "values=sum(\"from\")", "group_by=select"],
    );
    proto.record_op(
        "normalise-table",
        "order",
        "kw_norm",
        &[
            "group_by=select",
            "value=group",
            "count=2",
            "order_by=\"from\" asc",
        ],
    );
    proto.record_op(
        "split-table",
        "order",
        "kw_split",
        &["mode=by_key", "column=select", "value='a'"],
    );
    proto.arc_ok(&["run"]);

    let piv = proto.query(
        "SELECT \"select\", CAST(x AS DOUBLE) AS x, CAST(y AS DOUBLE) AS y FROM kw_pivot WHERE \"select\" = 'a'",
    );
    assert_eq!(piv, vec![json!({ "select": "a", "x": 10.0, "y": 20.0 })]);
    let norm =
        proto.query("SELECT \"select\", group_1, group_2 FROM kw_norm WHERE \"select\" = 'a'");
    assert_eq!(
        norm,
        vec![json!({ "select": "a", "group_1": "x", "group_2": "y" })]
    );
    let split = proto.query("SELECT count(*) AS n FROM kw_split");
    assert_eq!(split, vec![json!({ "n": 2 })]);
}

#[test]
fn duplicate_transpose_headers_and_output_column_clashes_fail_run_cleanly() {
    // 1. Duplicate header in transpose-table fails the run and rolls back.
    {
        let proto = Protocol::new();
        // `orders` has repeated `customer` ('Alice', 'Bob').
        proto.record_op(
            "transpose-table",
            "orders",
            "dup_transpose",
            &["header_column=customer", "columns=amount"],
        );
        let out = proto.arc(&["run"]);
        assert!(
            !out.status.success(),
            "expected duplicate transpose header to fail `arc run`"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("duplicate header value"),
            "expected duplicate header error, got: {stderr}"
        );
        let tables = proto.query(
            "SELECT table_name FROM information_schema.tables WHERE table_name = 'dup_transpose'",
        );
        assert!(
            tables.is_empty(),
            "partial table survived rollback: {tables:?}"
        );
    }

    // 2. `rollup-rows` grouping_column clashing with an aggregates alias fails and rolls back.
    {
        let proto = Protocol::new();
        proto.record_op(
            "rollup-rows",
            "orders",
            "clashing_rollup",
            &[
                "group_by=region",
                "aggregates=count(*) AS level",
                "grouping_column=level",
            ],
        );
        let out = proto.arc(&["run"]);
        assert!(
            !out.status.success(),
            "expected rollup grouping_column clash to fail `arc run`"
        );
        let tables = proto.query(
            "SELECT table_name FROM information_schema.tables WHERE table_name = 'clashing_rollup'",
        );
        assert!(
            tables.is_empty(),
            "partial table survived rollback: {tables:?}"
        );
    }

    // 3. `unpivot-table` name_column clashing with a kept column fails and rolls back.
    {
        let proto = Protocol::new();
        // `wide` keeps `customer`; naming `name_column=customer` clashes.
        proto.record_op(
            "unpivot-table",
            "wide",
            "clashing_unpivot",
            &["columns=q1,q2", "name_column=customer"],
        );
        let out = proto.arc(&["run"]);
        assert!(
            !out.status.success(),
            "expected unpivot name_column clash to fail `arc run`"
        );
        let tables = proto.query(
            "SELECT table_name FROM information_schema.tables WHERE table_name = 'clashing_unpivot'",
        );
        assert!(
            tables.is_empty(),
            "partial table survived rollback: {tables:?}"
        );
    }

    // 4. `transpose-table` without header_column zero-pads 12 rows (`row_01`..`row_12`) in order.
    {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("dozen");
        let history = root.path().join("history");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(
            dir.join("arcform.yaml"),
            "name: dozen\nengine: duckdb\ndb: dozen.duckdb\nsteps:\n  - name: seed\n    sql: models/01_seed.sql\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("models/01_seed.sql"),
            "CREATE OR REPLACE TABLE items AS SELECT range AS v FROM range(1, 13);\n",
        )
        .unwrap();
        let proto = Protocol {
            _root: root,
            dir,
            history,
        };
        proto.record_op("transpose-table", "items", "transposed_dozen", &[]);
        proto.arc_ok(&["run"]);
        let cols = proto.query("SELECT column_name FROM (DESCRIBE transposed_dozen)");
        let names: Vec<&str> = cols
            .iter()
            .map(|r| r["column_name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "column", "row_01", "row_02", "row_03", "row_04", "row_05", "row_06", "row_07",
                "row_08", "row_09", "row_10", "row_11", "row_12"
            ]
        );
    }

    // 5. `correlate-columns` crosstab in `matrix` shape handles a first column named `n` accurately.
    {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("xtab_n");
        let history = root.path().join("history");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(
            dir.join("arcform.yaml"),
            "name: xtab_n\nengine: duckdb\ndb: xtab_n.duckdb\nsteps:\n  - name: seed\n    sql: models/01_seed.sql\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("models/01_seed.sql"),
            "CREATE OR REPLACE TABLE tagged AS SELECT * FROM (VALUES ('a', 'widget'), ('a', 'widget'), ('b', 'gadget')) AS t(n, product);\n",
        )
        .unwrap();
        let proto = Protocol {
            _root: root,
            dir,
            history,
        };
        proto.record_op(
            "correlate-columns",
            "tagged",
            "xtab_n_mat",
            &["columns=n,product", "method=crosstab", "shape=matrix"],
        );
        proto.arc_ok(&["run"]);
        let rows = proto.query("SELECT n, gadget, widget FROM xtab_n_mat ORDER BY n");
        assert_eq!(
            rows,
            vec![
                json!({ "n": "a", "gadget": 0, "widget": 2 }),
                json!({ "n": "b", "gadget": 1, "widget": 0 }),
            ]
        );
    }

    // 6. `correlate-columns` crosstab in `matrix` shape fails cleanly when the second column
    //    contains both SQL NULL and the literal text 'NULL' (which map to the same output column).
    {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("xtab_null_collision");
        let history = root.path().join("history");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(
            dir.join("arcform.yaml"),
            "name: xtab_null_collision\nengine: duckdb\ndb: xtab_null_collision.duckdb\nsteps:\n  - name: seed\n    sql: models/01_seed.sql\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("models/01_seed.sql"),
            "CREATE OR REPLACE TABLE raw_tags AS SELECT * FROM (VALUES ('a', NULL), ('a', 'NULL'), ('b', 'widget')) AS t(region, label);\n",
        )
        .unwrap();
        let proto = Protocol {
            _root: root,
            dir,
            history,
        };
        proto.record_op(
            "correlate-columns",
            "raw_tags",
            "xtab_collide",
            &["columns=region,label", "method=crosstab", "shape=matrix"],
        );
        let out = proto.arc(&["run"]);
        assert!(
            !out.status.success(),
            "crosstab matrix should fail when second column holds both NULL and 'NULL'"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("duplicate crosstab column label"),
            "expected duplicate label error, got:\n{stderr}"
        );
        let tables = proto.query(
            "SELECT table_name FROM information_schema.tables WHERE table_name = 'xtab_collide'",
        );
        assert!(
            tables.is_empty(),
            "failed crosstab matrix must not leave output table behind: {tables:?}"
        );
    }

    // 7. `transpose-table` fails cleanly when `header_column` values differ only in case
    //    (e.g. 'Alice' and 'ALICE'), which DuckDB would otherwise suffix `_1`.
    {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("dup_transpose_case");
        let history = root.path().join("history");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(
            dir.join("arcform.yaml"),
            "name: dup_transpose_case\nengine: duckdb\ndb: dup_transpose_case.duckdb\nsteps:\n  - name: seed\n    sql: models/01_seed.sql\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("models/01_seed.sql"),
            "CREATE OR REPLACE TABLE people AS SELECT * FROM (VALUES ('Alice', 10), ('ALICE', 20)) AS t(person, score);\n",
        )
        .unwrap();
        let proto = Protocol {
            _root: root,
            dir,
            history,
        };
        proto.record_op(
            "transpose-table",
            "people",
            "transposed_case",
            &["header_column=person"],
        );
        let out = proto.arc(&["run"]);
        assert!(
            !out.status.success(),
            "transpose-table should fail on case-colliding header_column values"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("duplicate header value"),
            "expected duplicate header error, got:\n{stderr}"
        );
        let tables = proto.query(
            "SELECT table_name FROM information_schema.tables WHERE table_name = 'transposed_case'",
        );
        assert!(
            tables.is_empty(),
            "failed transpose-table must not leave output table behind: {tables:?}"
        );
    }

    // 8. `pivot-table` fails cleanly on case-colliding `on` values ('Widget' and 'widget')
    //    and on an `on` value matching an explicit `group_by` column, leaving no table behind.
    {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("dup_pivot_case");
        let history = root.path().join("history");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(
            dir.join("arcform.yaml"),
            "name: dup_pivot_case\nengine: duckdb\ndb: dup_pivot_case.duckdb\nsteps:\n  - name: seed\n    sql: models/01_seed.sql\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("models/01_seed.sql"),
            "CREATE OR REPLACE TABLE sales AS SELECT * FROM (VALUES ('North', 'Widget', 10), ('North', 'widget', 20)) AS t(region, product, amount);\n",
        )
        .unwrap();
        let proto = Protocol {
            _root: root,
            dir,
            history,
        };
        proto.record_op(
            "pivot-table",
            "sales",
            "pivoted_dup",
            &["on=product", "values=sum(amount)", "group_by=region"],
        );
        let out = proto.arc(&["run"]);
        assert!(
            !out.status.success(),
            "pivot-table should fail on case-colliding on values"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("duplicate pivot column label"),
            "expected duplicate pivot column label error, got:\n{stderr}"
        );
        let tables = proto.query(
            "SELECT table_name FROM information_schema.tables WHERE table_name = 'pivoted_dup'",
        );
        assert!(
            tables.is_empty(),
            "failed pivot-table must not leave output table behind: {tables:?}"
        );
    }

    {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("pivot_group_clash");
        let history = root.path().join("history");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(
            dir.join("arcform.yaml"),
            "name: pivot_group_clash\nengine: duckdb\ndb: pivot_group_clash.duckdb\nsteps:\n  - name: seed\n    sql: models/01_seed.sql\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("models/01_seed.sql"),
            "CREATE OR REPLACE TABLE sales AS SELECT * FROM (VALUES ('North', 'Region', 10), ('North', 'Widget', 20)) AS t(region, product, amount);\n",
        )
        .unwrap();
        let proto = Protocol {
            _root: root,
            dir,
            history,
        };
        proto.record_op(
            "pivot-table",
            "sales",
            "pivoted_clash",
            &["on=product", "values=sum(amount)", "group_by=region"],
        );
        let out = proto.arc(&["run"]);
        assert!(
            !out.status.success(),
            "pivot-table should fail when an on value clashes with group_by"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("clashes with group_by column"),
            "expected group_by clash error, got:\n{stderr}"
        );
        let tables = proto.query(
            "SELECT table_name FROM information_schema.tables WHERE table_name = 'pivoted_clash'",
        );
        assert!(
            tables.is_empty(),
            "failed pivot-table must not leave output table behind: {tables:?}"
        );
    }

    // 9. `window-column` keeps `frame` active even when `order_by` ends with a `--` comment.
    {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("window_comment_frame");
        let history = root.path().join("history");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(
            dir.join("arcform.yaml"),
            "name: window_comment_frame\nengine: duckdb\ndb: window_comment_frame.duckdb\nsteps:\n  - name: seed\n    sql: models/01_seed.sql\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("models/01_seed.sql"),
            "CREATE OR REPLACE TABLE series AS SELECT * FROM (VALUES (1, 10), (2, 20), (3, 30)) AS t(seq, amount);\n",
        )
        .unwrap();
        let proto = Protocol {
            _root: root,
            dir,
            history,
        };
        proto.record_op(
            "window-column",
            "series",
            "moving",
            &[
                "column=rolling2",
                "expression=sum(amount)",
                "order_by=seq asc -- ascending sequence",
                "frame=ROWS BETWEEN 1 PRECEDING AND CURRENT ROW",
            ],
        );
        proto.arc_ok(&["run"]);
        let rows = proto.query("SELECT seq, rolling2 FROM moving ORDER BY seq");
        assert_eq!(
            rows,
            vec![
                json!({ "seq": 1, "rolling2": 10 }),
                json!({ "seq": 2, "rolling2": 30 }),
                json!({ "seq": 3, "rolling2": 50 }),
            ]
        );
    }
}
