//! `arcform::spec::operation_model`: the model `arc operation record` would write
//! for a request, given by the library with nothing written and no Protocol read.
//!
//!   1. **the same bytes** — for a request of each shape (one table, a second
//!      table, a list of tables, no table, an integer argument, a list argument,
//!      a description), the model is the file the real `arc operation record`
//!      writes for it in a Protocol, byte for byte, and the notes are the notes it
//!      prints;
//!   2. **the same refusals** — what `arc operation record` refuses before it
//!      looks at the Protocol is refused here with the same message;
//!   3. **no Protocol** — a table no step makes and a name a step already has are
//!      not refused, since there is no Protocol to ask; `arc operation record`
//!      still refuses them.

use std::path::PathBuf;
use std::process::{Command, Output};

use arcform::spec::{OperationModel, OperationRequest, operation_model};
use serde_json::{Map, Value, json};

/// A Protocol whose steps make `orders` and `returns`, for the record side.
const MANIFEST: &str = "\
name: shop
engine: duckdb
db: shop.duckdb
steps:
  - name: load_orders
    sql: models/01_orders.sql
  - name: load_returns
    sql: models/02_returns.sql
";

struct Protocol {
    _root: tempfile::TempDir,
    dir: PathBuf,
    history: PathBuf,
}

impl Protocol {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("shop");
        let history = root.path().join("history");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(dir.join("arcform.yaml"), MANIFEST).unwrap();
        std::fs::write(
            dir.join("models/01_orders.sql"),
            "CREATE OR REPLACE TABLE orders AS SELECT 1 AS id, 150 AS amount;\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("models/02_returns.sql"),
            "CREATE OR REPLACE TABLE returns AS SELECT 1 AS id, 150 AS amount;\n",
        )
        .unwrap();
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

    /// The bytes of the model the manifest's step `name` cites.
    fn model_of(&self, name: &str) -> String {
        let manifest = arcform::spec::Manifest::load(&self.dir).unwrap();
        let step = manifest
            .top_level_steps()
            .iter()
            .find(|s| s.name == name)
            .unwrap();
        std::fs::read_to_string(self.dir.join(step.sql.as_deref().unwrap())).unwrap()
    }

    /// The `extensions:` declared on the manifest's step `name`.
    fn extensions_of(&self, name: &str) -> Vec<String> {
        let manifest = arcform::spec::Manifest::load(&self.dir).unwrap();
        let step = manifest
            .top_level_steps()
            .iter()
            .find(|s| s.name == name)
            .unwrap();
        step.extensions.clone()
    }
}

/// One request, as the command line takes it and as the library takes it.
struct Case {
    long_name: &'static str,
    on: Option<&'static str>,
    reads: Value,
    name: &'static str,
    arguments: Value,
    description: Option<&'static str>,
    /// The command line's `--read` and `--arg` flags for the same request.
    flags: &'static [&'static str],
}

impl Case {
    fn model(&self) -> arcform::spec::Result<OperationModel> {
        let reads: Map<String, Value> = self.reads.as_object().unwrap().clone();
        let arguments: Map<String, Value> = self.arguments.as_object().unwrap().clone();
        operation_model(&OperationRequest {
            long_name: self.long_name,
            on: self.on,
            reads: &reads,
            name: self.name,
            arguments: &arguments,
            description: self.description,
            stage: None,
            group: None,
            tags: &[],
            secrets: &[],
            connection: None,
        })
    }

    fn record(&self, protocol: &Protocol) -> Output {
        // `--name=…` in one word, so a name opening with `-` is the name's value
        // and not a flag of its own.
        let name = format!("--name={}", self.name);
        let mut args = vec!["operation", "record", self.long_name, &name];
        if let Some(on) = self.on {
            args.extend(["--on", on]);
        }
        if let Some(description) = self.description {
            args.extend(["--description", description]);
        }
        args.extend(self.flags);
        protocol.arc(&args)
    }
}

/// The lines `arc` printed on stderr as `note: …`, without the prefix.
fn notes(out: &Output) -> Vec<String> {
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter_map(|line| line.strip_prefix("note: ").map(str::to_string))
        .collect()
}

/// `arc`'s refusal on stderr, flattened from structured `error:` / `  cause:` lines back
/// to the single-line `Display` wording for direct comparison with `operation_model`.
fn refusal(out: &Output) -> String {
    assert!(!out.status.success(), "arc did not refuse");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let mut lines = stderr.trim_end().lines();
    let head = lines
        .next()
        .and_then(|l| l.strip_prefix("error: "))
        .unwrap_or_else(|| panic!("no `error: ` on stderr:\n{stderr}"));
    let mut causes = Vec::new();
    for line in lines {
        if line.is_empty() || line.starts_with("hint: ") {
            break;
        }
        if let Some(cause) = line.strip_prefix("  cause: ") {
            causes.push(cause);
        }
    }
    if causes.is_empty() {
        head.to_string()
    } else {
        format!("{head}: {}", causes.join(": "))
    }
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            long_name: "filter-rows",
            on: Some("orders"),
            reads: json!({}),
            name: "big_orders",
            arguments: json!({ "where": "amount > 100" }),
            description: Some("Keep the orders worth chasing: over 100"),
            flags: &["--arg", "where=amount > 100"],
        },
        Case {
            long_name: "limit-rows",
            on: Some("orders"),
            reads: json!({}),
            name: "top_orders",
            arguments: json!({ "count": 2, "offset": 1, "order_by": "amount desc" }),
            description: None,
            flags: &[
                "--arg",
                "order_by=amount desc",
                "--arg",
                "count=2",
                "--arg",
                "offset=1",
            ],
        },
        Case {
            long_name: "sample-rows",
            on: Some("orders"),
            reads: json!({}),
            name: "sampled_orders",
            arguments: json!({ "percent": 25.5, "seed": 42 }),
            description: None,
            flags: &["--arg", "percent=25.5", "--arg", "seed=42"],
        },
        Case {
            long_name: "number-rows",
            on: Some("orders"),
            reads: json!({}),
            name: "numbered_orders",
            arguments: json!({ "column": "rn", "order_by": "amount desc", "start": 0 }),
            description: None,
            flags: &[
                "--arg",
                "column=rn",
                "--arg",
                "order_by=amount desc",
                "--arg",
                "start=0",
            ],
        },
        Case {
            long_name: "fill-rows",
            on: Some("orders"),
            reads: json!({}),
            name: "filled_orders",
            arguments: json!({ "columns": ["amount"], "direction": "up", "order_by": "id" }),
            description: None,
            flags: &[
                "--arg",
                "columns=amount",
                "--arg",
                "direction=up",
                "--arg",
                "order_by=id",
            ],
        },
        Case {
            long_name: "expand-rows",
            on: Some("orders"),
            reads: json!({}),
            name: "expanded_orders",
            arguments: json!({ "column": "amount", "keep_empty": true }),
            description: None,
            flags: &["--arg", "column=amount", "--arg", "keep_empty=true"],
        },
        Case {
            long_name: "patch-rows",
            on: Some("orders"),
            reads: json!({ "patch": "returns" }),
            name: "patched_orders",
            arguments: json!({ "keys": ["id"], "columns": ["amount"] }),
            description: None,
            flags: &[
                "--read",
                "patch=returns",
                "--arg",
                "keys=id",
                "--arg",
                "columns=amount",
            ],
        },
        Case {
            long_name: "join-tables",
            on: None,
            reads: json!({ "table": "orders", "other": "returns" }),
            name: "orders_returned",
            arguments: json!({ "using": ["id", "amount"] }),
            description: None,
            flags: &[
                "--read",
                "table=orders",
                "--read",
                "other=returns",
                "--arg",
                "using=id, amount",
            ],
        },
        Case {
            long_name: "append-rows",
            on: Some("orders"),
            reads: json!({ "other": ["returns"] }),
            name: "everything",
            arguments: json!({}),
            description: None,
            flags: &["--read", "other=returns"],
        },
        Case {
            long_name: "join-positional",
            on: Some("orders"),
            reads: json!({ "other": "returns" }),
            name: "side_by_side",
            arguments: json!({ "order_by": "id asc", "prefix": "ret_" }),
            description: None,
            flags: &[
                "--read",
                "other=returns",
                "--arg",
                "order_by=id asc",
                "--arg",
                "prefix=ret_",
            ],
        },
        Case {
            long_name: "set-operation",
            on: Some("orders"),
            reads: json!({ "other": "returns" }),
            name: "shared_ids",
            arguments: json!({ "kind": "intersect", "all": true, "columns": ["id"] }),
            description: None,
            flags: &[
                "--read",
                "other=returns",
                "--arg",
                "kind=intersect",
                "--arg",
                "all=true",
                "--arg",
                "columns=id",
            ],
        },
        Case {
            long_name: "compare-tables",
            on: Some("orders"),
            reads: json!({ "other": "returns" }),
            name: "diff_orders",
            arguments: json!({ "keys": ["id"], "columns": ["amount"], "include_same": true }),
            description: None,
            flags: &[
                "--read",
                "other=returns",
                "--arg",
                "keys=id",
                "--arg",
                "columns=amount",
                "--arg",
                "include_same=true",
            ],
        },
        Case {
            long_name: "join-range",
            on: Some("orders"),
            reads: json!({ "other": "returns" }),
            name: "nearest_return",
            arguments: json!({ "on": "id", "direction": "nearest", "tolerance": "2" }),
            description: None,
            flags: &[
                "--read",
                "other=returns",
                "--arg",
                "on=id",
                "--arg",
                "direction=nearest",
                "--arg",
                "tolerance=2",
            ],
        },
        Case {
            long_name: "join-fuzzy",
            on: Some("orders"),
            reads: json!({ "other": "returns" }),
            name: "fuzzy_orders",
            arguments: json!({
                "left_column": "id",
                "metric": "levenshtein",
                "threshold": 1,
                "best_only": true,
                "score_column": "dist"
            }),
            description: None,
            flags: &[
                "--read",
                "other=returns",
                "--arg",
                "left_column=id",
                "--arg",
                "metric=levenshtein",
                "--arg",
                "threshold=1",
                "--arg",
                "best_only=true",
                "--arg",
                "score_column=dist",
            ],
        },
        Case {
            long_name: "group-matches",
            on: Some("orders"),
            reads: json!({ "nodes": "returns" }),
            name: "grouped_orders",
            arguments: json!({
                "left_column": "id",
                "right_column": "amount",
                "node_column": "id"
            }),
            description: None,
            flags: &[
                "--read",
                "nodes=returns",
                "--arg",
                "left_column=id",
                "--arg",
                "right_column=amount",
                "--arg",
                "node_column=id",
            ],
        },
        Case {
            long_name: "merge-tables",
            on: Some("orders"),
            reads: json!({ "other": "returns" }),
            name: "merged_orders",
            arguments: json!({ "mode": "upsert", "keys": ["id"], "columns": ["amount"] }),
            description: None,
            flags: &[
                "--read",
                "other=returns",
                "--arg",
                "mode=upsert",
                "--arg",
                "keys=id",
                "--arg",
                "columns=amount",
            ],
        },
        Case {
            long_name: "pick-survivor",
            on: Some("orders"),
            reads: json!({}),
            name: "surviving_orders",
            arguments: json!({
                "group_by": ["id"],
                "rules": [{ "column": "amount", "strategy": "max", "as": "max_amount" }],
                "count_column": "n"
            }),
            description: None,
            flags: &[
                "--arg",
                "group_by=id",
                "--arg",
                r#"rules=[{"column":"amount","strategy":"max","as":"max_amount"}]"#,
                "--arg",
                "count_column=n",
            ],
        },
        Case {
            long_name: "read-file",
            on: None,
            reads: json!({}),
            name: "outside",
            arguments: json!({ "path": "/tmp/elsewhere.csv" }),
            description: None,
            flags: &["--arg", "path=/tmp/elsewhere.csv"],
        },
        Case {
            long_name: "reorder-columns",
            on: Some("orders"),
            reads: json!({}),
            name: "reordered",
            arguments: json!({ "columns": ["amount", "id"], "keep_others": false }),
            description: None,
            flags: &["--arg", "columns=amount, id", "--arg", "keep_others=false"],
        },
        Case {
            long_name: "split-column",
            on: Some("orders"),
            reads: json!({}),
            name: "split_pos",
            arguments: json!({
                "column": "id",
                "mode": "position",
                "into": ["a", "b"],
                "widths": [2, 3],
                "starts": [1, 4],
            }),
            description: None,
            flags: &[
                "--arg",
                "column=id",
                "--arg",
                "mode=position",
                "--arg",
                "into=a, b",
                "--arg",
                "widths=2, 3",
                "--arg",
                "starts=[1, 4]",
            ],
        },
        Case {
            long_name: "scale-column",
            on: Some("orders"),
            reads: json!({}),
            name: "scaled",
            arguments: json!({ "column": "amount", "method": "minmax", "min": -1.5, "max": 2.5 }),
            description: None,
            flags: &[
                "--arg",
                "column=amount",
                "--arg",
                "method=minmax",
                "--arg",
                "min=-1.5",
                "--arg",
                "max=2.5",
            ],
        },
        Case {
            long_name: "map-schema",
            on: Some("orders"),
            reads: json!({}),
            name: "mapped",
            arguments: json!({
                "mapping": [{ "to": "total", "from": "amount", "type": "DOUBLE" }],
                "try_cast": true,
            }),
            description: None,
            flags: &[
                "--arg",
                r#"mapping=[{"to":"total","from":"amount","type":"DOUBLE"}]"#,
                "--arg",
                "try_cast=true",
            ],
        },
        Case {
            long_name: "find-similar",
            on: Some("orders"),
            reads: json!({ "other": "returns" }),
            name: "nearest_returns",
            arguments: json!({
                "id_column": "id",
                "columns": ["amount"],
                "metric": "euclidean",
                "k": 2
            }),
            description: None,
            flags: &[
                "--read",
                "other=returns",
                "--arg",
                "id_column=id",
                "--arg",
                "columns=amount",
                "--arg",
                "metric=euclidean",
                "--arg",
                "k=2",
            ],
        },
        Case {
            long_name: "find-outliers",
            on: Some("orders"),
            reads: json!({}),
            name: "flagged_orders",
            arguments: json!({ "column": "amount", "method": "iqr", "threshold": 1.5 }),
            description: None,
            flags: &[
                "--arg",
                "column=amount",
                "--arg",
                "method=iqr",
                "--arg",
                "threshold=1.5",
            ],
        },
        Case {
            long_name: "find-itemsets",
            on: Some("orders"),
            reads: json!({}),
            name: "basket_pairs",
            arguments: json!({ "transaction_column": "id", "item_column": "amount", "min_count": 2 }),
            description: None,
            flags: &[
                "--arg",
                "transaction_column=id",
                "--arg",
                "item_column=amount",
                "--arg",
                "min_count=2",
            ],
        },
        Case {
            long_name: "evaluate-model",
            on: Some("orders"),
            reads: json!({}),
            name: "eval_reg",
            arguments: json!({
                "actual_column": "id",
                "predicted_column": "amount",
                "task": "regression"
            }),
            description: None,
            flags: &[
                "--arg",
                "actual_column=id",
                "--arg",
                "predicted_column=amount",
                "--arg",
                "task=regression",
            ],
        },
        Case {
            long_name: "build-features",
            on: Some("orders"),
            reads: json!({}),
            name: "lagged_orders",
            arguments: json!({
                "mode": "lag_roll",
                "columns": ["amount"],
                "order_by": "id asc",
                "lags": [1, 2],
                "windows": [3]
            }),
            description: None,
            flags: &[
                "--arg",
                "mode=lag_roll",
                "--arg",
                "columns=amount",
                "--arg",
                "order_by=id asc",
                "--arg",
                "lags=1,2",
                "--arg",
                "windows=3",
            ],
        },
        Case {
            long_name: "walk-graph",
            on: Some("orders"),
            reads: json!({}),
            name: "reach_a",
            arguments: json!({
                "mode": "reachability",
                "source_column": "id",
                "target_column": "amount",
                "start": "1"
            }),
            description: None,
            flags: &[
                "--arg",
                "mode=reachability",
                "--arg",
                "source_column=id",
                "--arg",
                "target_column=amount",
                "--arg",
                "start=1",
            ],
        },
        Case {
            long_name: "fit-regression",
            on: Some("orders"),
            reads: json!({}),
            name: "ols_fit",
            arguments: json!({
                "target_column": "amount",
                "predictor_column": "id"
            }),
            description: None,
            flags: &[
                "--arg",
                "target_column=amount",
                "--arg",
                "predictor_column=id",
            ],
        },
        Case {
            long_name: "classify-neighbours",
            on: Some("orders"),
            reads: json!({ "train": "returns" }),
            name: "knn_pred",
            arguments: json!({
                "features": ["id"],
                "label_column": "amount",
                "k": 3
            }),
            description: None,
            flags: &[
                "--read",
                "train=returns",
                "--arg",
                "features=id",
                "--arg",
                "label_column=amount",
                "--arg",
                "k=3",
            ],
        },
        Case {
            long_name: "resample-series",
            on: Some("orders"),
            reads: json!({}),
            name: "acf_orders",
            arguments: json!({
                "time_column": "id",
                "value_column": "amount",
                "mode": "autocorrelation",
                "max_lag": 4
            }),
            description: None,
            flags: &[
                "--arg",
                "time_column=id",
                "--arg",
                "value_column=amount",
                "--arg",
                "mode=autocorrelation",
                "--arg",
                "max_lag=4",
            ],
        },
        Case {
            long_name: "read-delimited",
            on: None,
            reads: json!({}),
            name: "delim_data",
            arguments: json!({
                "path": "../outside/orders.tsv",
                "delimiter": "|",
                "header": true,
                "skip": 1,
                "null_values": ["NA", "-"],
            }),
            description: None,
            flags: &[
                "--arg",
                "path=../outside/orders.tsv",
                "--arg",
                "delimiter=|",
                "--arg",
                "header=true",
                "--arg",
                "skip=1",
                "--arg",
                "null_values=NA,-",
            ],
        },
        Case {
            long_name: "list-files",
            on: None,
            reads: json!({}),
            name: "csv_inventory",
            arguments: json!({
                "path": "data/*.csv",
                "min_size": 10,
                "include_content": false,
            }),
            description: None,
            flags: &[
                "--arg",
                "path=data/*.csv",
                "--arg",
                "min_size=10",
                "--arg",
                "include_content=false",
            ],
        },
        Case {
            long_name: "generate-rows",
            on: None,
            reads: json!({}),
            name: "week_spine",
            arguments: json!({
                "mode": "dates",
                "start_date": "2026-01-01",
                "end_date": "2026-01-07",
                "interval": "1 day",
                "column": "day",
            }),
            description: None,
            flags: &[
                "--arg",
                "mode=dates",
                "--arg",
                "start_date=2026-01-01",
                "--arg",
                "end_date=2026-01-07",
                "--arg",
                "interval=1 day",
                "--arg",
                "column=day",
            ],
        },
        Case {
            long_name: "simulate-rows",
            on: None,
            reads: json!({}),
            name: "demand",
            arguments: json!({
                "count": 50,
                "seed": 7,
                "columns": [
                    { "name": "orders", "distribution": "poisson", "mean": 4.5 },
                    { "name": "price", "distribution": "normal", "mean": 20, "sd": 2 },
                ],
            }),
            description: None,
            flags: &[
                "--arg",
                "count=50",
                "--arg",
                "seed=7",
                "--arg",
                r#"columns=[{"name":"orders","distribution":"poisson","mean":4.5},{"name":"price","distribution":"normal","mean":20,"sd":2}]"#,
            ],
        },
        Case {
            long_name: "fit-survival",
            on: Some("orders"),
            reads: json!({}),
            name: "survival_curve",
            arguments: json!({
                "time_column": "amount",
                "event_column": "status",
                "method": "kaplan_meier",
                "confidence": 0.95,
            }),
            description: None,
            flags: &[
                "--arg",
                "time_column=amount",
                "--arg",
                "event_column=status",
                "--arg",
                "method=kaplan_meier",
                "--arg",
                "confidence=0.95",
            ],
        },
        Case {
            long_name: "evaluate-distribution",
            on: Some("orders"),
            reads: json!({}),
            name: "normal_pdf",
            arguments: json!({
                "distribution": "normal",
                "function": "density",
                "parameters": { "mean": 0, "stddev": 1 },
                "column": "amount",
                "into": "pdf",
            }),
            description: None,
            flags: &[
                "--arg",
                "distribution=normal",
                "--arg",
                "function=density",
                "--arg",
                r#"parameters={"mean":0,"stddev":1}"#,
                "--arg",
                "column=amount",
                "--arg",
                "into=pdf",
            ],
        },
        Case {
            long_name: "estimate-density",
            on: Some("orders"),
            reads: json!({}),
            name: "amount_density",
            arguments: json!({
                "columns": ["amount"],
                "method": "gaussian_kernel",
                "grid_points": 25,
                "density_column": "dens",
            }),
            description: None,
            flags: &[
                "--arg",
                "columns=amount",
                "--arg",
                "method=gaussian_kernel",
                "--arg",
                "grid_points=25",
                "--arg",
                "density_column=dens",
            ],
        },
        Case {
            long_name: "manage-ddl",
            on: None,
            reads: json!({}),
            name: "customers",
            arguments: json!({
                "action": "create_table",
                "columns": [
                    { "name": "id", "type": "INTEGER", "not_null": true },
                    { "name": "email", "type": "VARCHAR", "unique": true },
                ],
                "primary_key": ["id"],
            }),
            description: None,
            flags: &[
                "--arg",
                "action=create_table",
                "--arg",
                r#"columns=[{"name":"id","type":"INTEGER","not_null":true},{"name":"email","type":"VARCHAR","unique":true}]"#,
                "--arg",
                "primary_key=id",
            ],
        },
        Case {
            long_name: "read-columnar",
            on: None,
            reads: json!({}),
            name: "pq_orders",
            arguments: json!({
                "path": "data/*.parquet",
                "format": "parquet",
                "filename": true,
                "hive_partitioning": true,
                "union_by_name": true,
                "file_row_number": true,
            }),
            description: None,
            flags: &[
                "--arg",
                "path=data/*.parquet",
                "--arg",
                "format=parquet",
                "--arg",
                "filename=true",
                "--arg",
                "hive_partitioning=true",
                "--arg",
                "union_by_name=true",
                "--arg",
                "file_row_number=true",
            ],
        },
        Case {
            long_name: "read-columnar",
            on: None,
            reads: json!({}),
            name: "delta_remote",
            arguments: json!({
                "path": "https://example.com/warehouse/orders",
                "format": "delta",
                "version": 2,
            }),
            description: None,
            flags: &[
                "--arg",
                "path=https://example.com/warehouse/orders",
                "--arg",
                "format=delta",
                "--arg",
                "version=2",
            ],
        },
        Case {
            long_name: "parse-xml",
            on: Some("orders"),
            reads: json!({}),
            name: "parsed_xml",
            arguments: json!({
                "column": "id",
                "fields": [
                    { "name": "title", "xpath": "//ns:title" },
                    { "name": "qty", "xpath": "//ns:qty", "type": "INTEGER" },
                ],
                "namespaces": [
                    { "prefix": "ns", "uri": "http://example.com/ns" },
                ],
                "keep_source": false,
            }),
            description: None,
            flags: &[
                "--arg",
                "column=id",
                "--arg",
                r#"fields=[{"name":"title","xpath":"//ns:title"},{"name":"qty","xpath":"//ns:qty","type":"INTEGER"}]"#,
                "--arg",
                r#"namespaces=[{"prefix":"ns","uri":"http://example.com/ns"}]"#,
                "--arg",
                "keep_source=false",
            ],
        },
        Case {
            long_name: "tokenise-text",
            on: Some("orders"),
            reads: json!({}),
            name: "core_tokens",
            arguments: json!({
                "column": "amount",
                "tokenizer": "whitespace",
                "lowercase": true,
                "strip_accents": true,
                "stop_words": ["the", "and"],
                "min_length": 2,
            }),
            description: None,
            flags: &[
                "--arg",
                "column=amount",
                "--arg",
                "tokenizer=whitespace",
                "--arg",
                "lowercase=true",
                "--arg",
                "strip_accents=true",
                "--arg",
                "stop_words=the,and",
                "--arg",
                "min_length=2",
            ],
        },
        Case {
            long_name: "tokenise-text",
            on: Some("orders"),
            reads: json!({}),
            name: "fts_tokens",
            arguments: json!({
                "column": "amount",
                "mode": "tokens",
                "tokenizer": "standard",
                "stemmer": "english",
                "keep_empty": true,
            }),
            description: None,
            flags: &[
                "--arg",
                "column=amount",
                "--arg",
                "mode=tokens",
                "--arg",
                "tokenizer=standard",
                "--arg",
                "stemmer=english",
                "--arg",
                "keep_empty=true",
            ],
        },
        Case {
            long_name: "grid-cell",
            on: Some("orders"),
            reads: json!({}),
            name: "cells",
            arguments: json!({ "geometry": "id", "resolution": 7 }),
            description: None,
            flags: &["--arg", "geometry=id", "--arg", "resolution=7"],
        },
        Case {
            long_name: "buffer-geometry",
            on: Some("orders"),
            reads: json!({}),
            name: "zones",
            arguments: json!({ "geometry": "id", "distance": -2.5 }),
            description: None,
            flags: &["--arg", "geometry=id", "--arg", "distance=-2.5"],
        },
    ]
}

#[test]
fn the_model_is_the_file_arc_operation_record_writes_with_its_notes() {
    let mut noted = false;
    let mut had_extensions = false;
    for case in cases() {
        let protocol = Protocol::new();
        let model = case
            .model()
            .unwrap_or_else(|e| panic!("{}: {e}", case.long_name));
        let out = case.record(&protocol);
        assert!(
            out.status.success(),
            "{}: arc refused:\n{}",
            case.long_name,
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            model.model,
            protocol.model_of(case.name),
            "{}: the model is not what arc recorded",
            case.long_name
        );
        assert_eq!(model.notes, notes(&out), "{}: the notes", case.long_name);
        assert_eq!(
            model.extensions,
            protocol.extensions_of(case.name),
            "{}: the extensions",
            case.long_name
        );
        noted |= !model.notes.is_empty();
        had_extensions |= !model.extensions.is_empty();
    }
    assert!(noted, "no case carried a note, so the notes went unchecked");
    assert!(
        had_extensions,
        "no case carried extensions, so the extensions went unchecked"
    );
}

#[test]
fn what_arc_operation_record_refuses_before_the_protocol_is_refused_in_its_words() {
    let base = || Case {
        long_name: "filter-rows",
        on: Some("orders"),
        reads: json!({}),
        name: "big_orders",
        arguments: json!({ "where": "amount > 100" }),
        description: None,
        flags: &["--arg", "where=amount > 100"],
    };
    let refused = [
        Case {
            long_name: "filter-everything",
            ..base()
        },
        Case {
            arguments: json!({}),
            flags: &[],
            ..base()
        },
        Case {
            arguments: json!({ "where": "amount > 100; DROP TABLE orders" }),
            flags: &["--arg", "where=amount > 100; DROP TABLE orders"],
            ..base()
        },
        Case {
            name: "big:orders",
            ..base()
        },
        Case {
            name: "-big",
            ..base()
        },
        Case {
            description: Some(" "),
            ..base()
        },
        Case {
            long_name: "join-tables",
            on: None,
            reads: json!({ "table": "orders", "other": "orders" }),
            arguments: json!({ "using": ["id"] }),
            flags: &[
                "--read",
                "table=orders",
                "--read",
                "other=orders",
                "--arg",
                "using=id",
            ],
            ..base()
        },
        Case {
            long_name: "patch-rows",
            on: Some("orders"),
            reads: json!({ "patch": "orders" }),
            arguments: json!({ "keys": ["id"], "columns": ["amount"] }),
            flags: &[
                "--read",
                "patch=orders",
                "--arg",
                "keys=id",
                "--arg",
                "columns=amount",
            ],
            ..base()
        },
        Case {
            long_name: "read-columnar",
            on: None,
            reads: json!({}),
            name: "bad_orc",
            arguments: json!({ "path": "a.orc", "format": "orc", "filename": true }),
            flags: &[
                "--arg",
                "path=a.orc",
                "--arg",
                "format=orc",
                "--arg",
                "filename=true",
            ],
            ..base()
        },
        Case {
            long_name: "parse-xml",
            on: Some("orders"),
            reads: json!({}),
            name: "bad_xml",
            arguments: json!({ "column": "id", "mode": "to_json", "into": "j", "xpath": "//a" }),
            flags: &[
                "--arg",
                "column=id",
                "--arg",
                "mode=to_json",
                "--arg",
                "into=j",
                "--arg",
                "xpath=//a",
            ],
            ..base()
        },
        Case {
            long_name: "tokenise-text",
            on: Some("orders"),
            reads: json!({}),
            name: "bad_stem",
            arguments: json!({ "column": "id", "mode": "stem", "into": "s", "stemmer": "none" }),
            flags: &[
                "--arg",
                "column=id",
                "--arg",
                "mode=stem",
                "--arg",
                "into=s",
                "--arg",
                "stemmer=none",
            ],
            ..base()
        },
    ];
    for case in refused {
        let protocol = Protocol::new();
        let Err(error) = case.model() else {
            panic!("{} {:?}: not refused", case.long_name, case.name);
        };
        assert_eq!(
            error.to_string(),
            refusal(&case.record(&protocol)),
            "{} {:?}",
            case.long_name,
            case.name
        );
    }
}

#[test]
fn a_table_no_step_makes_and_a_name_a_step_has_are_left_to_the_record_path() {
    let protocol = Protocol::new();
    for case in [
        Case {
            long_name: "filter-rows",
            on: Some("nowhere"),
            reads: json!({}),
            name: "kept",
            arguments: json!({ "where": "true" }),
            description: None,
            flags: &["--arg", "where=true"],
        },
        Case {
            long_name: "filter-rows",
            on: Some("orders"),
            reads: json!({}),
            name: "load_orders",
            arguments: json!({ "where": "true" }),
            description: None,
            flags: &["--arg", "where=true"],
        },
    ] {
        assert!(case.model().is_ok(), "{:?} {:?}", case.on, case.name);
        refusal(&case.record(&protocol));
    }
    // Neither refusal recorded anything.
    assert_eq!(
        std::fs::read_to_string(protocol.dir.join("arcform.yaml")).unwrap(),
        MANIFEST
    );
}
