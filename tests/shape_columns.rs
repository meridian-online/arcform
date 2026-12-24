//! End-to-end integration tests for the eight `shape.columns` SQL catalogue
//! operations:
//!
//!   1. `reorder-columns`
//!   2. `split-column`
//!   3. `promote-headers`
//!   4. `set-column-metadata`
//!   5. `encode-column`
//!   6. `scale-column`
//!   7. `map-schema`
//!   8. `cluster-values`
//!
//! Each operation is recorded through the real `arc` binary, verified with
//! `arc operation read` (`as_recorded: true`), executed against DuckDB via
//! `arc run`, and inspected for exact columns, values, metadata, lineage edges
//! and CLI/MCP byte parity.

use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;

const MANIFEST: &str = "\
name: shape_cols
engine: duckdb
db: shop.duckdb

steps:
  - name: load_orders
    sql: models/01_orders.sql
";

const ORDERS_SQL: &str = "\
CREATE OR REPLACE TABLE orders AS
SELECT * FROM (VALUES
  (1, 'Alice Ng',    'north', 'widget', 100.0, '2026-01-03', 'a|b',   '42'),
  (2, 'alice ng',    'north', 'gadget', 200.0, '2026-01-04', 'a||c',  'bad'),
  (3, 'Bob  Okafor', 'south', 'widget', 300.0, '2026-02-10', 'only',  NULL),
  (4, 'Bob Okafor',  'south', 'gizmo',  400.0, '2026-02-11', NULL,    '7'),
  (5, 'Ng, Alice!',  NULL,    'widget', 100.0, '2026-02-12', 'x|y|z', '10')
) AS t(id, customer, region, product, amount, order_date, tags, raw_qty);
";

struct Protocol {
    _root: tempfile::TempDir,
    dir: PathBuf,
    history: PathBuf,
}

impl Protocol {
    fn new() -> Self {
        Self::with_seed(ORDERS_SQL)
    }

    fn with_seed(seed_sql: &str) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("shop");
        let history = root.path().join("history");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(dir.join("arcform.yaml"), MANIFEST).unwrap();
        std::fs::write(dir.join("models/01_orders.sql"), seed_sql).unwrap();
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

    fn ok(&self, args: &[&str]) -> String {
        let out = self.arc(args);
        assert!(
            out.status.success(),
            "arc {args:?} failed (code {:?}):\nstdout:\n{}\nstderr:\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).expect("stdout is UTF-8")
    }

    fn read_op(&self, step: &str) -> Value {
        let stdout = self.ok(&["operation", "read", step]);
        serde_json::from_str(&stdout).expect("operation read json")
    }

    fn db(&self) -> duckdb::Connection {
        duckdb::Connection::open(self.dir.join("shop.duckdb")).expect("open shop.duckdb")
    }

    fn columns(&self, table: &str) -> Vec<String> {
        let db = self.db();
        db.prepare(
            "SELECT column_name FROM information_schema.columns \
             WHERE table_name = ? ORDER BY ordinal_position",
        )
        .unwrap()
        .query_map([table], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    #[cfg(feature = "mcp")]
    fn model_of(&self, step: &str) -> String {
        let manifest = arcform::spec::Manifest::load(&self.dir).unwrap();
        let found = manifest
            .top_level_steps()
            .iter()
            .find(|s| s.name == step)
            .unwrap();
        std::fs::read_to_string(self.dir.join(found.sql.as_deref().unwrap())).unwrap()
    }
}

#[test]
fn reorder_columns_reorders_keeps_or_drops_others() {
    let p = Protocol::new();
    p.ok(&[
        "operation",
        "record",
        "reorder-columns",
        "--on",
        "orders",
        "--name",
        "reordered",
        "--arg",
        "columns=amount, customer",
    ]);
    p.ok(&[
        "operation",
        "record",
        "reorder-columns",
        "--on",
        "orders",
        "--name",
        "subset",
        "--arg",
        "columns=id, amount",
        "--arg",
        "keep_others=false",
    ]);

    assert_eq!(p.read_op("reordered")["as_recorded"], true);
    assert_eq!(p.read_op("subset")["as_recorded"], true);

    p.ok(&["run"]);

    assert_eq!(
        p.columns("reordered"),
        [
            "amount",
            "customer",
            "id",
            "region",
            "product",
            "order_date",
            "tags",
            "raw_qty"
        ]
    );
    assert_eq!(p.columns("subset"), ["id", "amount"]);
}

#[test]
fn split_column_runs_delimiter_position_and_list_modes() {
    let p = Protocol::new();
    p.ok(&[
        "operation",
        "record",
        "split-column",
        "--on",
        "orders",
        "--name",
        "split_tags",
        "--arg",
        "column=tags",
        "--arg",
        "delimiter=|",
        "--arg",
        "into=t1, t2, t3",
    ]);
    p.ok(&[
        "operation",
        "record",
        "split-column",
        "--on",
        "orders",
        "--name",
        "split_dates",
        "--arg",
        "column=order_date",
        "--arg",
        "mode=position",
        "--arg",
        "starts=1, 6, 9",
        "--arg",
        "widths=4, 2, 2",
        "--arg",
        "into=year, month, day",
        "--arg",
        "keep_source=false",
    ]);
    p.ok(&[
        "operation",
        "record",
        "split-column",
        "--on",
        "orders",
        "--name",
        "tag_list",
        "--arg",
        "column=tags",
        "--arg",
        "mode=list",
        "--arg",
        "delimiter=|",
        "--arg",
        "into=tag_items",
    ]);

    for step in ["split_tags", "split_dates", "tag_list"] {
        assert_eq!(p.read_op(step)["as_recorded"], true, "{step}");
    }

    p.ok(&["run"]);

    let db = p.db();
    type TagRow = (i32, Option<String>, Option<String>, Option<String>);
    let tag_rows: Vec<TagRow> = db
        .prepare("SELECT id, t1, t2, t3 FROM split_tags ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        tag_rows,
        vec![
            (1, Some("a".into()), Some("b".into()), None),
            (2, Some("a".into()), Some("".into()), Some("c".into())),
            (3, Some("only".into()), None, None),
            (4, None, None, None),
            (5, Some("x".into()), Some("y".into()), Some("z".into())),
        ]
    );

    assert!(!p.columns("split_dates").contains(&"order_date".to_string()));
    let date_row: (String, String, String) = db
        .query_row(
            "SELECT year, month, day FROM split_dates WHERE id = 3",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(date_row, ("2026".into(), "02".into(), "10".into()));

    let lens: Vec<Option<i64>> = db
        .prepare("SELECT len(tag_items) FROM tag_list ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(lens, vec![Some(2), Some(3), Some(1), None, Some(3)]);
}

#[test]
fn promote_headers_runs_promote_demote_and_clean_modes() {
    let seed = "\
CREATE OR REPLACE TABLE orders AS
SELECT * FROM (VALUES
  ('exported 2026-12-12', NULL, NULL, NULL, NULL, NULL, NULL),
  ('Order ID', 'Unit Price ($)', 'Unit Price', 'unit_price_2', 'a', 'a', 'a_2'),
  ('1', '10.5', '12.0', '14.0', '16.0', '18.0', '20.0'),
  ('2', '20.0', '25.0', '30.0', '35.0', '40.0', '45.0')
) AS t(column0, column1, column2, column3, column4, column5, column6);
";
    let p = Protocol::with_seed(seed);
    p.ok(&[
        "operation",
        "record",
        "promote-headers",
        "--on",
        "orders",
        "--name",
        "promoted",
        "--arg",
        "mode=promote",
        "--arg",
        "row=2",
    ]);
    p.ok(&[
        "operation",
        "record",
        "promote-headers",
        "--on",
        "promoted",
        "--name",
        "cleaned",
        "--arg",
        "mode=clean",
        "--arg",
        "style=snake",
    ]);
    p.ok(&[
        "operation",
        "record",
        "promote-headers",
        "--on",
        "cleaned",
        "--name",
        "demoted",
        "--arg",
        "mode=demote",
    ]);

    for step in ["promoted", "cleaned", "demoted"] {
        assert_eq!(p.read_op(step)["as_recorded"], true, "{step}");
    }

    p.ok(&["run"]);

    assert_eq!(
        p.columns("promoted"),
        [
            "Order ID",
            "Unit Price ($)",
            "Unit Price",
            "unit_price_2",
            "a",
            "a_2",
            "a_2_2",
        ]
    );
    assert_eq!(
        p.columns("cleaned"),
        [
            "order_id",
            "unit_price",
            "unit_price_2",
            "unit_price_2_2",
            "a",
            "a_2",
            "a_2_2",
        ]
    );
    assert_eq!(
        p.columns("demoted"),
        [
            "column0", "column1", "column2", "column3", "column4", "column5", "column6"
        ]
    );

    let db = p.db();
    let count: i64 = db
        .query_row("SELECT count(*) FROM promoted", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 2);
    let demoted_col0: Vec<String> = db
        .prepare("SELECT column0 FROM demoted")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(demoted_col0, ["order_id", "1", "2"]);
}

#[test]
fn set_column_metadata_persists_json_comment_and_rolls_back_missing_column() {
    let p = Protocol::new();
    p.ok(&[
        "operation",
        "record",
        "set-column-metadata",
        "--on",
        "orders",
        "--name",
        "annotated",
        "--arg",
        "column=amount",
        "--arg",
        "role=measure",
        "--arg",
        "format=currency",
        "--arg",
        "unit=USD",
        "--arg",
        "description=Order gross amount",
    ]);
    p.ok(&[
        "operation",
        "record",
        "set-column-metadata",
        "--on",
        "orders",
        "--name",
        "annotated_multi",
        "--arg",
        r#"columns=[{"column":"amount","role":"measure","unit":"USD"},{"column":"region","role":"dimension","description":"Sales region"}]"#,
    ]);
    assert_eq!(p.read_op("annotated")["as_recorded"], true);
    assert_eq!(p.read_op("annotated_multi")["as_recorded"], true);

    p.ok(&["run"]);

    let db = p.db();
    let (role, unit, format, desc): (String, String, String, String) = db
        .query_row(
            "SELECT comment->>'$.role', comment->>'$.unit', comment->>'$.format', comment->>'$.description' \
             FROM duckdb_columns() WHERE table_name = 'annotated' AND column_name = 'amount'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        (role, unit, format, desc),
        (
            "measure".into(),
            "USD".into(),
            "currency".into(),
            "Order gross amount".into()
        )
    );

    let multi_meta: Vec<(String, String)> = db
        .prepare(
            "SELECT column_name, comment->>'$.role' FROM duckdb_columns() \
             WHERE table_name = 'annotated_multi' AND comment IS NOT NULL ORDER BY column_name",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        multi_meta,
        vec![
            ("amount".into(), "measure".into()),
            ("region".into(), "dimension".into()),
        ]
    );

    // Missing column fails the run and leaves no partial table behind.
    let bad = Protocol::new();
    bad.ok(&[
        "operation",
        "record",
        "set-column-metadata",
        "--on",
        "orders",
        "--name",
        "bad_meta",
        "--arg",
        "column=no_such_col",
        "--arg",
        "role=key",
    ]);
    let run = bad.arc(&["run"]);
    assert!(!run.status.success(), "missing column must fail the run");
    let exists: i64 = bad
        .db()
        .query_row(
            "SELECT count(*) FROM information_schema.tables WHERE table_name = 'bad_meta'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(exists, 0, "transaction must roll back on missing column");
}

#[test]
fn encode_column_runs_one_hot_label_target_and_collapse() {
    let p = Protocol::new();
    p.ok(&[
        "operation",
        "record",
        "encode-column",
        "--on",
        "orders",
        "--name",
        "oh_region",
        "--arg",
        "column=region",
        "--arg",
        "include_null=true",
    ]);
    p.ok(&[
        "operation",
        "record",
        "encode-column",
        "--on",
        "orders",
        "--name",
        "oh_region_nonull",
        "--arg",
        "column=region",
    ]);
    p.ok(&[
        "operation",
        "record",
        "encode-column",
        "--on",
        "orders",
        "--name",
        "oh_prod_explicit",
        "--arg",
        "column=product",
        "--arg",
        "categories=widget, gadget, gizmo",
        "--arg",
        "prefix=",
        "--arg",
        "keep_source=false",
    ]);
    p.ok(&[
        "operation",
        "record",
        "encode-column",
        "--on",
        "oh_prod_explicit",
        "--name",
        "collapsed",
        "--arg",
        "method=collapse",
        "--arg",
        "columns=widget, gadget, gizmo",
        "--arg",
        "into=product_back",
        "--arg",
        "keep_source=false",
    ]);
    p.ok(&[
        "operation",
        "record",
        "encode-column",
        "--on",
        "orders",
        "--name",
        "labelled",
        "--arg",
        "method=label",
        "--arg",
        "column=region",
        "--arg",
        "into=region_code",
    ]);
    p.ok(&[
        "operation",
        "record",
        "encode-column",
        "--on",
        "orders",
        "--name",
        "target_enc",
        "--arg",
        "method=target",
        "--arg",
        "column=region",
        "--arg",
        "target=amount",
        "--arg",
        "into=region_avg",
    ]);

    for step in [
        "oh_region",
        "oh_region_nonull",
        "oh_prod_explicit",
        "collapsed",
        "labelled",
        "target_enc",
    ] {
        assert_eq!(p.read_op(step)["as_recorded"], true, "{step}");
    }

    p.ok(&["run"]);

    // Pin the exact output column lists: DuckDB PIVOT omits NULL keys, so neither step
    // emits an extra `NULL` column and only `oh_region` adds `region_missing`.
    assert_eq!(
        p.columns("oh_region"),
        [
            "id",
            "customer",
            "region",
            "product",
            "amount",
            "order_date",
            "tags",
            "raw_qty",
            "region_north",
            "region_south",
            "region_missing",
        ]
    );
    assert_eq!(
        p.columns("oh_region_nonull"),
        [
            "id",
            "customer",
            "region",
            "product",
            "amount",
            "order_date",
            "tags",
            "raw_qty",
            "region_north",
            "region_south",
        ]
    );

    let db = p.db();
    let missing_flag: i32 = db
        .query_row(
            "SELECT region_missing FROM oh_region WHERE id = 5",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(missing_flag, 1);

    let nonull_flags: (i32, i32) = db
        .query_row(
            "SELECT region_north, region_south FROM oh_region_nonull WHERE id = 5",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(nonull_flags, (0, 0));

    // A literal 'missing' value clashes with include_null=true and fails cleanly rather than merging with NULLs.
    let clash = Protocol::with_seed(
        "CREATE OR REPLACE TABLE orders AS SELECT * FROM (VALUES (1, 'north'), (2, 'missing'), (3, NULL)) AS t(id, region);",
    );
    clash.ok(&[
        "operation",
        "record",
        "encode-column",
        "--on",
        "orders",
        "--name",
        "oh_clash",
        "--arg",
        "column=region",
        "--arg",
        "include_null=true",
    ]);
    let clash_run = clash.arc(&["run"]);
    assert!(
        !clash_run.status.success(),
        "literal 'missing' must clash with include_null=true"
    );
    let clash_exists: i64 = clash
        .db()
        .query_row(
            "SELECT count(*) FROM information_schema.tables WHERE table_name = 'oh_clash'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        clash_exists, 0,
        "failed include_null rename must roll back cleanly"
    );

    // Dynamic one_hot with prefix="" clashes with a kept column name and fails cleanly.
    let col_clash = Protocol::with_seed(
        "CREATE OR REPLACE TABLE orders AS SELECT * FROM (VALUES (1, 'id'), (2, 'north')) AS t(id, region);",
    );
    col_clash.ok(&[
        "operation",
        "record",
        "encode-column",
        "--on",
        "orders",
        "--name",
        "oh_col_clash",
        "--arg",
        "column=region",
        "--arg",
        "prefix=",
    ]);
    let col_clash_run = col_clash.arc(&["run"]);
    assert!(
        !col_clash_run.status.success(),
        "dynamic one_hot indicator clashing with kept column must fail"
    );
    let col_clash_exists: i64 = col_clash
        .db()
        .query_row(
            "SELECT count(*) FROM information_schema.tables WHERE table_name = 'oh_col_clash'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        col_clash_exists, 0,
        "clashing dynamic one_hot must roll back"
    );

    // Distinct categories differing only in case fail cleanly rather than suffixing _1.
    let case_clash = Protocol::with_seed(
        "CREATE OR REPLACE TABLE orders AS SELECT * FROM (VALUES (1, 'North'), (2, 'north')) AS t(id, region);",
    );
    case_clash.ok(&[
        "operation",
        "record",
        "encode-column",
        "--on",
        "orders",
        "--name",
        "oh_case_clash",
        "--arg",
        "column=region",
    ]);
    let case_clash_run = case_clash.arc(&["run"]);
    assert!(
        !case_clash_run.status.success(),
        "case-colliding categories in dynamic one_hot must fail"
    );
    let case_clash_exists: i64 = case_clash
        .db()
        .query_row(
            "SELECT count(*) FROM information_schema.tables WHERE table_name = 'oh_case_clash'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        case_clash_exists, 0,
        "case-colliding dynamic one_hot must roll back"
    );

    // With keep_source=false and prefix="", a category spelling the dropped source column's
    // own name is allowed because the source column is excluded from the output.
    let drop_ok = Protocol::with_seed(
        "CREATE OR REPLACE TABLE orders AS SELECT * FROM (VALUES (1, 'region'), (2, 'north')) AS t(id, region);",
    );
    drop_ok.ok(&[
        "operation",
        "record",
        "encode-column",
        "--on",
        "orders",
        "--name",
        "oh_drop_ok",
        "--arg",
        "column=region",
        "--arg",
        "prefix=",
        "--arg",
        "keep_source=false",
    ]);
    drop_ok.ok(&["run"]);
    assert!(
        drop_ok
            .columns("oh_drop_ok")
            .contains(&"region".to_string()),
        "indicator column named after dropped source column must exist"
    );
    let dropped_flag: i32 = drop_ok
        .db()
        .query_row("SELECT region FROM oh_drop_ok WHERE id = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(dropped_flag, 1);

    let collapsed_vals: Vec<String> = db
        .prepare("SELECT product_back FROM collapsed ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        collapsed_vals,
        ["widget", "gadget", "widget", "gizmo", "widget"]
    );

    let codes: Vec<Option<i64>> = db
        .prepare("SELECT region_code FROM labelled ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(codes, vec![Some(0), Some(0), Some(1), Some(1), None]);

    let means: Vec<Option<f64>> = db
        .prepare("SELECT region_avg FROM target_enc ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        means,
        vec![Some(150.0), Some(150.0), Some(350.0), Some(350.0), None]
    );
}

#[test]
fn scale_column_runs_zscore_minmax_robust_and_log_methods() {
    let p = Protocol::new();
    p.ok(&[
        "operation",
        "record",
        "scale-column",
        "--on",
        "orders",
        "--name",
        "z_by_region",
        "--arg",
        "column=amount",
        "--arg",
        "method=zscore",
        "--arg",
        "partition_by=region",
        "--arg",
        "into=z",
    ]);
    p.ok(&[
        "operation",
        "record",
        "scale-column",
        "--on",
        "orders",
        "--name",
        "mm_custom",
        "--arg",
        "column=amount",
        "--arg",
        "method=minmax",
        "--arg",
        "min=-1",
        "--arg",
        "max=1",
        "--arg",
        "into=mm",
    ]);
    p.ok(&[
        "operation",
        "record",
        "scale-column",
        "--on",
        "orders",
        "--name",
        "rob_scaled",
        "--arg",
        "column=amount",
        "--arg",
        "method=robust",
        "--arg",
        "into=rob_amt",
    ]);
    p.ok(&[
        "operation",
        "record",
        "scale-column",
        "--on",
        "orders",
        "--name",
        "log_scaled",
        "--arg",
        "column=amount",
        "--arg",
        "method=log10",
        "--arg",
        "into=log_amt",
    ]);

    for step in ["z_by_region", "mm_custom", "rob_scaled", "log_scaled"] {
        assert_eq!(p.read_op(step)["as_recorded"], true, "{step}");
    }

    p.ok(&["run"]);

    let db = p.db();
    // Single-row NULL partition has stddev_samp = NULL -> z is NULL (no div-by-zero).
    let z5: Option<f64> = db
        .query_row("SELECT z FROM z_by_region WHERE id = 5", [], |r| r.get(0))
        .unwrap();
    assert_eq!(z5, None);
    let (z1, z2): (f64, f64) = db
        .query_row(
            "SELECT min(z), max(z) FROM z_by_region WHERE region = 'north'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!((z1 + z2).abs() < 1e-9, "north z-scores balance around 0");

    let (mm_min, mm_max): (f64, f64) = db
        .query_row("SELECT min(mm), max(mm) FROM mm_custom", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert!((mm_min - (-1.0)).abs() < 1e-9 && (mm_max - 1.0).abs() < 1e-9);

    // amounts [100, 100, 200, 300, 400] -> median 200, Q1 100, Q3 300, IQR 200 -> (-0.5, 0.0, 1.0).
    let rob_vals: Vec<f64> = db
        .prepare("SELECT rob_amt FROM rob_scaled WHERE id IN (1, 2, 4) ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!((rob_vals[0] - (-0.5)).abs() < 1e-9);
    assert!(rob_vals[1].abs() < 1e-9);
    assert!((rob_vals[2] - 1.0).abs() < 1e-9);

    let log1: f64 = db
        .query_row("SELECT log_amt FROM log_scaled WHERE id = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!((log1 - 2.0).abs() < 1e-9, "log10(100) = 2");

    // Out-of-domain inputs (0, -1, -2) yield NULL cleanly rather than failing the run.
    let domain = Protocol::with_seed(
        "CREATE OR REPLACE TABLE orders AS SELECT * FROM (VALUES (1, -2.0), (2, -1.0), (3, 0.0), (4, 10.0)) AS t(id, amount);",
    );
    domain.ok(&[
        "operation",
        "record",
        "scale-column",
        "--on",
        "orders",
        "--name",
        "s_log",
        "--arg",
        "column=amount",
        "--arg",
        "method=log",
        "--arg",
        "into=v",
    ]);
    domain.ok(&[
        "operation",
        "record",
        "scale-column",
        "--on",
        "orders",
        "--name",
        "s_log1p",
        "--arg",
        "column=amount",
        "--arg",
        "method=log1p",
        "--arg",
        "into=v",
    ]);
    domain.ok(&[
        "operation",
        "record",
        "scale-column",
        "--on",
        "orders",
        "--name",
        "s_log10",
        "--arg",
        "column=amount",
        "--arg",
        "method=log10",
        "--arg",
        "into=v",
    ]);
    domain.ok(&["run"]);
    let ddb = domain.db();
    let log_vals: Vec<Option<f64>> = ddb
        .prepare("SELECT v FROM s_log ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(log_vals[0].is_none() && log_vals[1].is_none() && log_vals[2].is_none());
    assert!((log_vals[3].unwrap() - 10.0_f64.ln()).abs() < 1e-9);

    let log1p_vals: Vec<Option<f64>> = ddb
        .prepare("SELECT v FROM s_log1p ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(log1p_vals[0].is_none() && log1p_vals[1].is_none());
    assert!(log1p_vals[2].unwrap().abs() < 1e-9);
    assert!((log1p_vals[3].unwrap() - 11.0_f64.ln()).abs() < 1e-9);

    let log10_vals: Vec<Option<f64>> = ddb
        .prepare("SELECT v FROM s_log10 ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(log10_vals[0].is_none() && log10_vals[1].is_none() && log10_vals[2].is_none());
    assert!((log10_vals[3].unwrap() - 1.0).abs() < 1e-9);
}

#[test]
fn map_schema_maps_casts_fills_defaults_and_keeps_unmapped() {
    let p = Protocol::new();
    p.ok(&[
        "operation",
        "record",
        "map-schema",
        "--on",
        "orders",
        "--name",
        "fitted",
        "--arg",
        r#"mapping=[{"to":"order_id","from":"id","type":"BIGINT"},{"to":"quantity","from":"raw_qty","type":"INTEGER","default":"0"},{"to":"channel","default":"'direct'","type":"VARCHAR"},{"to":"notes","type":"VARCHAR"}]"#,
        "--arg",
        "try_cast=true",
    ]);
    p.ok(&[
        "operation",
        "record",
        "map-schema",
        "--on",
        "orders",
        "--name",
        "fitted_keep",
        "--arg",
        r#"mapping=[{"to":"quantity","from":"raw_qty","type":"INTEGER","default":"0"}]"#,
        "--arg",
        "try_cast=true",
        "--arg",
        "keep_unmapped=true",
    ]);
    assert_eq!(p.read_op("fitted")["as_recorded"], true);
    assert_eq!(p.read_op("fitted_keep")["as_recorded"], true);

    p.ok(&["run"]);

    assert_eq!(
        p.columns("fitted"),
        ["order_id", "quantity", "channel", "notes"]
    );
    assert_eq!(
        p.columns("fitted_keep"),
        [
            "quantity",
            "id",
            "customer",
            "region",
            "product",
            "amount",
            "order_date",
            "tags"
        ]
    );
    let db = p.db();
    let qtys: Vec<(i64, i32, String, Option<String>)> = db
        .prepare("SELECT order_id, quantity, channel, notes FROM fitted ORDER BY order_id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        qtys,
        vec![
            (1, 42, "direct".into(), None),
            (2, 0, "direct".into(), None),
            (3, 0, "direct".into(), None),
            (4, 7, "direct".into(), None),
            (5, 10, "direct".into(), None),
        ]
    );

    // With keep_unmapped=true, a `to` name clashing with an unmapped column fails and rolls back.
    let clash = Protocol::new();
    clash.ok(&[
        "operation",
        "record",
        "map-schema",
        "--on",
        "orders",
        "--name",
        "clash_map",
        "--arg",
        r#"mapping=[{"to":"region","from":"product"}]"#,
        "--arg",
        "keep_unmapped=true",
    ]);
    let clash_run = clash.arc(&["run"]);
    assert!(
        !clash_run.status.success(),
        "keep_unmapped clash with an existing unmapped column must fail the run"
    );
    let clash_exists: i64 = clash
        .db()
        .query_row(
            "SELECT count(*) FROM information_schema.tables WHERE table_name = 'clash_map'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        clash_exists, 0,
        "failed keep_unmapped rename must roll back cleanly"
    );
}

#[test]
fn cluster_values_runs_fingerprint_soundex_and_levenshtein() {
    let seed = "\
CREATE OR REPLACE TABLE orders AS
SELECT * FROM (VALUES
  (1,  'Alice Ng',     'Jon Smith'),
  (2,  'Alice Ng',     'Jon Smith'),
  (3,  'alice ng',     'Jon Smith'),
  (4,  'Ng, Alice!',   'John Smith'),
  (5,  'Bob Okafor',   'Jon Smyth'),
  (6,  'Bob  Okafor',  'Mary Jones'),
  (7,  'Bob Okafor -', 'Mary Jonas'),
  (8,  '-',            '123'),
  (9,  '?',            NULL),
  (10, 'Москва',       NULL),
  (11, 'Киев',         NULL),
  (12, 'Smith',        NULL),
  (13, 'Smyth',        NULL),
  (14, NULL,           NULL)
) AS t(id, customer, fuzzy_name);
";
    let p = Protocol::with_seed(seed);
    p.ok(&[
        "operation",
        "record",
        "cluster-values",
        "--on",
        "orders",
        "--name",
        "fp_merged",
        "--arg",
        "column=customer",
    ]);
    p.ok(&[
        "operation",
        "record",
        "cluster-values",
        "--on",
        "orders",
        "--name",
        "fp_key",
        "--arg",
        "column=customer",
        "--arg",
        "output=key",
        "--arg",
        "into=fp",
    ]);
    p.ok(&[
        "operation",
        "record",
        "cluster-values",
        "--on",
        "orders",
        "--name",
        "sdx_key",
        "--arg",
        "column=customer",
        "--arg",
        "method=soundex",
        "--arg",
        "output=key",
        "--arg",
        "into=soundex_code",
    ]);
    p.ok(&[
        "operation",
        "record",
        "cluster-values",
        "--on",
        "orders",
        "--name",
        "sdx_merged",
        "--arg",
        "column=customer",
        "--arg",
        "method=soundex",
        "--arg",
        "output=merge",
    ]);
    p.ok(&[
        "operation",
        "record",
        "cluster-values",
        "--on",
        "orders",
        "--name",
        "lev_merged",
        "--arg",
        "column=fuzzy_name",
        "--arg",
        "method=levenshtein",
        "--arg",
        "max_distance=1",
        "--arg",
        "into=canonical",
    ]);

    for step in ["fp_merged", "fp_key", "sdx_key", "sdx_merged", "lev_merged"] {
        assert_eq!(p.read_op(step)["as_recorded"], true, "{step}");
    }

    p.ok(&["run"]);

    let db = p.db();
    // Bob Okafor / Bob  Okafor / Bob Okafor - tie 1-1-1 -> lexicographically smallest
    // "Bob  Okafor" wins; punctuation-only and non-Latin values stay untouched.
    let fp_vals: Vec<Option<String>> = db
        .prepare("SELECT customer FROM fp_merged WHERE id IN (1, 3, 4, 5, 6, 7, 8, 9, 10, 11, 14) ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        fp_vals,
        vec![
            Some("Alice Ng".into()),
            Some("Alice Ng".into()),
            Some("Alice Ng".into()),
            Some("Bob  Okafor".into()),
            Some("Bob  Okafor".into()),
            Some("Bob  Okafor".into()),
            Some("-".into()),
            Some("?".into()),
            Some("Москва".into()),
            Some("Киев".into()),
            None,
        ]
    );

    let fp_keys: Vec<Option<String>> = db
        .prepare("SELECT fp FROM fp_key WHERE id IN (7, 8, 10, 11, 14) ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        fp_keys,
        vec![
            Some("bob okafor".into()),
            None,
            Some("москва".into()),
            Some("киев".into()),
            None,
        ]
    );

    let sdx: Vec<Option<String>> = db
        .prepare("SELECT soundex_code FROM sdx_key WHERE id IN (12, 13, 14) ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(sdx, vec![Some("S530".into()), Some("S530".into()), None]);

    let sdx_vals: Vec<Option<String>> = db
        .prepare("SELECT customer FROM sdx_merged WHERE id IN (8, 12, 13, 14) ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        sdx_vals,
        vec![
            Some("-".into()),
            Some("Smith".into()),
            Some("Smith".into()),
            None,
        ]
    );

    // Jon Smith (3x) absorbs John Smith (1x) and Jon Smyth (1x) via edit distance 1;
    // Mary Jones vs Mary Jonas tie 1-1 -> lexicographically smaller "Mary Jonas" wins.
    let lev: Vec<Option<String>> = db
        .prepare("SELECT canonical FROM lev_merged WHERE id IN (4, 5, 6, 7, 8, 14) ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        lev,
        vec![
            Some("Jon Smith".into()),
            Some("Jon Smith".into()),
            Some("Mary Jonas".into()),
            Some("Mary Jonas".into()),
            Some("123".into()),
            None,
        ]
    );
}

#[cfg(feature = "mcp")]
#[test]
fn cli_and_mcp_record_identical_models_for_all_eight_operations() {
    use serde_json::json;
    use std::io::Write;
    use std::process::Stdio;

    let cases: [(&str, &str, &[&str], Value); 8] = [
        (
            "reorder-columns",
            "s_reorder",
            &["--arg", "columns=amount, id", "--arg", "keep_others=false"],
            json!({ "columns": ["amount", "id"], "keep_others": false }),
        ),
        (
            "split-column",
            "s_split",
            &[
                "--arg",
                "column=tags",
                "--arg",
                "delimiter=|",
                "--arg",
                "into=a, b",
            ],
            json!({ "column": "tags", "delimiter": "|", "into": ["a", "b"] }),
        ),
        (
            "promote-headers",
            "s_headers",
            &["--arg", "mode=clean", "--arg", "style=snake"],
            json!({ "mode": "clean", "style": "snake" }),
        ),
        (
            "set-column-metadata",
            "s_meta",
            &["--arg", "column=amount", "--arg", "role=measure"],
            json!({ "column": "amount", "role": "measure" }),
        ),
        (
            "encode-column",
            "s_encode",
            &[
                "--arg",
                "method=label",
                "--arg",
                "column=region",
                "--arg",
                "into=rc",
            ],
            json!({ "method": "label", "column": "region", "into": "rc" }),
        ),
        (
            "scale-column",
            "s_scale",
            &[
                "--arg",
                "column=amount",
                "--arg",
                "method=minmax",
                "--arg",
                "min=0",
                "--arg",
                "max=100",
            ],
            json!({ "column": "amount", "method": "minmax", "min": 0, "max": 100 }),
        ),
        (
            "map-schema",
            "s_map",
            &[
                "--arg",
                r#"mapping=[{"to":"amt","from":"amount","type":"DOUBLE"}]"#,
            ],
            json!({ "mapping": [{ "to": "amt", "from": "amount", "type": "DOUBLE" }] }),
        ),
        (
            "cluster-values",
            "s_cluster",
            &["--arg", "column=customer", "--arg", "method=soundex"],
            json!({ "column": "customer", "method": "soundex" }),
        ),
    ];

    let cli_p = Protocol::new();
    let mcp_p = Protocol::new();
    let mcp_dir = mcp_p.dir.to_str().unwrap().to_string();

    let mut requests = Vec::new();
    for (idx, (op, name, flags, args)) in cases.iter().enumerate() {
        let mut argv = vec!["operation", "record", op, "--on", "orders", "--name", name];
        argv.extend_from_slice(flags);
        cli_p.ok(&argv);

        requests.push(json!({
            "jsonrpc": "2.0",
            "id": idx + 1,
            "method": "tools/call",
            "params": {
                "name": "operation_record",
                "arguments": {
                    "operation": op,
                    "on": "orders",
                    "name": name,
                    "arguments": args,
                    "dir": mcp_dir,
                }
            }
        }));
    }

    let mut child = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(&mcp_p.dir)
        .env("ARCFORM_HISTORY_DIR", &mcp_p.history)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn arc mcp");
    {
        let mut stdin = child.stdin.take().unwrap();
        for req in &requests {
            writeln!(stdin, "{req}").unwrap();
        }
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "arc mcp failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for line in String::from_utf8(out.stdout).unwrap().lines() {
        let resp: Value = serde_json::from_str(line).unwrap();
        assert_eq!(resp["result"]["isError"], false, "{resp}");
    }

    for (_, name, _, _) in cases {
        assert_eq!(
            cli_p.model_of(name),
            mcp_p.model_of(name),
            "{name}: CLI and MCP models differ"
        );
    }
}

#[test]
fn protocol_read_discovers_input_and_output_lineage_for_all_eight_operations() {
    let p = Protocol::new();
    let specs: [(&str, &str, &[&str]); 10] = [
        ("reorder-columns", "s_reorder", &["--arg", "columns=amount"]),
        (
            "split-column",
            "s_split",
            &[
                "--arg",
                "column=tags",
                "--arg",
                "delimiter=|",
                "--arg",
                "into=a,b",
            ],
        ),
        ("promote-headers", "s_headers", &["--arg", "mode=promote"]),
        (
            "promote-headers",
            "s_headers_demote",
            &["--arg", "mode=demote"],
        ),
        (
            "promote-headers",
            "s_headers_clean",
            &["--arg", "mode=clean", "--arg", "style=snake"],
        ),
        (
            "set-column-metadata",
            "s_meta",
            &["--arg", "column=amount", "--arg", "role=measure"],
        ),
        ("encode-column", "s_encode", &["--arg", "column=product"]),
        ("scale-column", "s_scale", &["--arg", "column=amount"]),
        (
            "map-schema",
            "s_map",
            &["--arg", r#"mapping=[{"to":"amt","from":"amount"}]"#],
        ),
        ("cluster-values", "s_cluster", &["--arg", "column=customer"]),
    ];
    for (op, name, flags) in specs {
        let mut argv = vec!["operation", "record", op, "--on", "orders", "--name", name];
        argv.extend_from_slice(flags);
        p.ok(&argv);
    }

    let read_out = p.ok(&["protocol", "read", "--json"]);
    let doc: Value = serde_json::from_str(&read_out).expect("protocol read json");
    let steps = doc["steps"].as_array().expect("steps array");
    for (_, name, _) in specs {
        let step = steps
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("missing step {name} in {doc}"));
        let reads: Vec<&str> = step["reads"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let creates: Vec<&str> = step["creates"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(reads.contains(&"orders"), "{name} reads: {reads:?}");
        assert!(creates.contains(&name), "{name} creates: {creates:?}");
    }
}
