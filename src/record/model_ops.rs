//! SQL modelling catalogue operations: `find-similar`, `find-outliers`,
//! `find-itemsets`, `evaluate-model`, `build-features`, `walk-graph`,
//! `fit-regression`, `classify-neighbours`, and `resample-series`.
//!
//! Kept in a private submodule of `record` so `src/record.rs` stays focused on
//! the recording pipeline (shared probes live in `src/record/arguments.rs`)
//! while every catalogue entry still flows through one `CATALOGUE` table.

use std::collections::HashSet;

use super::table_ops::{check_disjoint_columns, check_no_duplicate_columns, sql_string};
use super::*;

pub(super) const FIND_SIMILAR: &str = "find-similar";
pub(super) const FIND_OUTLIERS: &str = "find-outliers";
pub(super) const FIND_ITEMSETS: &str = "find-itemsets";
pub(super) const EVALUATE_MODEL: &str = "evaluate-model";
pub(super) const BUILD_FEATURES: &str = "build-features";
pub(super) const WALK_GRAPH: &str = "walk-graph";
pub(super) const FIT_REGRESSION: &str = "fit-regression";
pub(super) const CLASSIFY_NEIGHBOURS: &str = "classify-neighbours";
pub(super) const RESAMPLE_SERIES: &str = "resample-series";

const SIMILARITY_METRICS: [&str; 4] = [
    "euclidean",
    "cosine_distance",
    "cosine_similarity",
    "inner_product",
];
const SIMILARITY_MODES: [&str; 2] = ["nearest", "pairwise"];

const OUTLIER_METHODS: [&str; 3] = ["iqr", "zscore", "modified_zscore"];
const OUTLIER_ACTIONS: [&str; 3] = ["flag", "keep_outliers", "drop_outliers"];

const ITEMSET_MODES: [&str; 2] = ["pairs", "rules"];

const EVALUATE_TASKS: [&str; 4] = [
    "classification",
    "confusion_matrix",
    "regression",
    "roc_curve",
];

const FEATURE_MODES: [&str; 5] = ["scale", "encode", "lag_roll", "weight_rows", "bin"];
const FEATURE_SCALERS: [&str; 4] = ["zscore", "minmax", "robust", "log1p"];
const FEATURE_ENCODINGS: [&str; 2] = ["one_hot", "frequency"];
const FEATURE_WEIGHT_SCHEMES: [&str; 2] = ["balanced", "equal_total"];
const FEATURE_BIN_STRATEGIES: [&str; 2] = ["quantile", "width"];

const GRAPH_MODES: [&str; 5] = [
    "reachability",
    "hierarchy_paths",
    "closure",
    "rollup",
    "degree",
];

const REGRESSION_OUTPUTS: [&str; 2] = ["summary", "predict"];

const KNN_TASKS: [&str; 2] = ["classify", "regress"];
const KNN_METRICS: [&str; 2] = ["euclidean", "cosine_distance"];
const KNN_WEIGHTS: [&str; 2] = ["uniform", "distance"];

const SERIES_MODES: [&str; 5] = [
    "bucket",
    "fill_gaps",
    "difference",
    "decompose",
    "autocorrelation",
];
const SERIES_AGGREGATES: [&str; 7] = ["sum", "avg", "min", "max", "count", "first", "last"];
const SERIES_FILLS: [&str; 6] = ["none", "null", "zero", "ffill", "bfill", "linear"];
const SERIES_TRANSFORMS: [&str; 4] = ["diff", "pct_change", "cumsum", "rolling_avg"];

pub(super) const FIND_SIMILAR_OP: Operation = Operation {
    long_name: FIND_SIMILAR,
    stage: Stage::Model,
    summary: "Measures vector distance or similarity across rows and returns either the top-k nearest matches or pairwise scores.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table of query rows to find similar matches for.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A feature or vector column of `table`, which `columns` may name.",
        },
        Role {
            name: "other",
            kind: "table",
            list: false,
            required: false,
            of: None,
            min_items: None,
            description: "Optional candidate table to search against; when omitted, compares rows of `table` against each other.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: find_similar_parameters,
    sql: find_similar_sql,
    recognised: None,
    checks: Some(find_similar_checks),
    reads_checks: Some(find_similar_reads_checks),
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const FIND_OUTLIERS_OP: Operation = Operation {
    long_name: FIND_OUTLIERS,
    stage: Stage::Model,
    summary: "Detects numeric outliers by the interquartile range, z-score, or modified z-score rule and flags, keeps, or drops them.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose rows are checked for outliers.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "The numeric column checked for outliers.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: find_outliers_parameters,
    sql: find_outliers_sql,
    recognised: None,
    checks: Some(find_outliers_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const FIND_ITEMSETS_OP: Operation = Operation {
    long_name: FIND_ITEMSETS,
    stage: Stage::Model,
    summary: "Finds items that occur together in the same transaction, reporting co-occurrence pairs or directed association rules with support, confidence, and lift.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The transaction table with one row per basket and item.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "An item or transaction column of `table`.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: find_itemsets_parameters,
    sql: find_itemsets_sql,
    recognised: None,
    checks: Some(find_itemsets_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const EVALUATE_MODEL_OP: Operation = Operation {
    long_name: EVALUATE_MODEL,
    stage: Stage::Model,
    summary: "Evaluates predictions against actual outcomes with classification metrics, a confusion matrix, regression error metrics, or a ROC and lift curve.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table holding actual outcomes and model predictions or scores.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "An actual or predicted column of `table`.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: evaluate_model_parameters,
    sql: evaluate_model_sql,
    recognised: None,
    checks: Some(evaluate_model_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const BUILD_FEATURES_OP: Operation = Operation {
    long_name: BUILD_FEATURES,
    stage: Stage::Model,
    summary: "Adds model features or training row weights to a table by scaling, encoding, lagging and rolling, class-weighting, or binning columns.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table to add feature or row-weight columns to.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column of `table` used to build features or weights.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: build_features_parameters,
    sql: build_features_sql,
    recognised: None,
    checks: Some(build_features_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const WALK_GRAPH_OP: Operation = Operation {
    long_name: WALK_GRAPH,
    stage: Stage::Model,
    summary: "Analyses a graph or parent-child hierarchy with recursive reachability, ancestor paths, transitive closure, rolled-up totals, or node degree.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The edge list or parent-child node table to walk.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A node, source, target, or parent column of `table`.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: walk_graph_parameters,
    sql: walk_graph_sql,
    recognised: None,
    checks: Some(walk_graph_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const FIT_REGRESSION_OP: Operation = Operation {
    long_name: FIT_REGRESSION,
    stage: Stage::Model,
    summary: "Fits an ordinary least-squares simple linear regression using DuckDB `regr_*` aggregates, returning fit statistics or predicted values and residuals.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table of observations to fit a regression on.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "The target or predictor column of `table`.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: fit_regression_parameters,
    sql: fit_regression_sql,
    recognised: None,
    checks: Some(fit_regression_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const CLASSIFY_NEIGHBOURS_OP: Operation = Operation {
    long_name: CLASSIFY_NEIGHBOURS,
    stage: Stage::Model,
    summary: "Classifies or predicts each row of a table from its k nearest labelled neighbours in a training table.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table of query rows to classify or predict.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A feature column of `table`, which `features` may name.",
        },
        Role {
            name: "train",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The labelled training table searched for nearest neighbours.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: classify_neighbours_parameters,
    sql: classify_neighbours_sql,
    recognised: None,
    checks: Some(classify_neighbours_checks),
    reads_checks: Some(classify_neighbours_reads_checks),
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const RESAMPLE_SERIES_OP: Operation = Operation {
    long_name: RESAMPLE_SERIES,
    stage: Stage::Model,
    summary: "Transforms a time series by bucketing into regular intervals, filling gaps, differencing or smoothing, decomposing into trend and season, or measuring autocorrelation.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The time-series table to transform.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "The time or value column of `table`.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: resample_series_parameters,
    sql: resample_series_sql,
    recognised: None,
    checks: Some(resample_series_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

// ------------------------------------------------------------------ helpers

/// Extract the integers of an array argument `key`, in order.
fn int_list(arguments: &serde_json::Map<String, serde_json::Value>, key: &str) -> Vec<i64> {
    arguments
        .get(key)
        .and_then(serde_json::Value::as_array)
        .map(|items| items.iter().filter_map(serde_json::Value::as_i64).collect())
        .unwrap_or_default()
}

/// Probe a SQL `ORDER BY` list inside `SELECT row_number() OVER (ORDER BY <o>\n) AS __arc_probe`
/// and refuse literal constants or anything that escapes `ORDER BY (...)`.
fn check_window_order_by(operation: &str, key: &str, order_by: &str) -> Result<()> {
    if order_by.to_ascii_lowercase().contains(SENTINEL) {
        return Err(refused(format!(
            "the order `{key}` of `{operation}` holds `{SENTINEL}`, which arc's check reserves: {order_by}"
        )));
    }
    ends_no_statement("SELECT 1 ORDER BY ", "order", key, order_by)?;
    let probe = format!("SELECT row_number() OVER (ORDER BY {order_by}\n) AS {SENTINEL}");
    let items = probe_items(&probe);
    let window = match items.as_deref() {
        Some([item])
            if item["alias"] == SENTINEL
                && item["class"] == "WINDOW"
                && item["function_name"] == "row_number"
                && item["partitions"].as_array().is_some_and(Vec::is_empty)
                && item["start"] == "UNBOUNDED_PRECEDING"
                && item["end"] == "CURRENT_ROW_RANGE"
                && item["exclude_clause"] == "NO_OTHER" =>
        {
            item
        }
        _ => {
            return Err(refused(format!(
                "the order `{key}` of `{operation}` does not stay inside `OVER (ORDER BY ...)`: {order_by}"
            )));
        }
    };
    if window["orders"]
        .as_array()
        .is_some_and(|o| o.iter().any(|item| is_constant(&item["expression"])))
    {
        return Err(refused(format!(
            "the order `{key}` of `{operation}` holds a constant, which inside the window \
             is the same value for every row and ties every row: {order_by}"
        )));
    }
    Ok(())
}

/// Refuse any column name that collides case-insensitively with a fixed output column name.
fn check_no_reserved_output_collision(
    operation: &str,
    key: &str,
    cols: &[&str],
    reserved: &[&str],
) -> Result<()> {
    for &col in cols {
        let lower = col.to_lowercase();
        if reserved.iter().any(|r| r.eq_ignore_ascii_case(&lower)) {
            return Err(refused(format!(
                "the column `{col}` in `{key}` of `{operation}` clashes with the output column \
                 `{lower}`; choose another name"
            )));
        }
    }
    Ok(())
}

/// Probe a SQL `PARTITION BY` list inside `SELECT row_number() OVER (PARTITION BY <p>\n) AS __arc_probe`
/// and refuse literal constants or anything that escapes `PARTITION BY (...)`.
fn check_partition_by(operation: &str, key: &str, partition_by: &str) -> Result<()> {
    if partition_by.to_ascii_lowercase().contains(SENTINEL) {
        return Err(refused(format!(
            "the partition key `{key}` of `{operation}` holds `{SENTINEL}`, which arc's check reserves: {partition_by}"
        )));
    }
    ends_no_statement(
        "SELECT row_number() OVER (PARTITION BY ",
        "partition key",
        key,
        partition_by,
    )?;
    let probe = format!("SELECT row_number() OVER (PARTITION BY {partition_by}\n) AS {SENTINEL}");
    let items = probe_items(&probe);
    let window = match items.as_deref() {
        Some([item])
            if item["alias"] == SENTINEL
                && item["class"] == "WINDOW"
                && item["function_name"] == "row_number"
                && item["orders"].as_array().is_some_and(Vec::is_empty)
                && item["start"] == "UNBOUNDED_PRECEDING"
                && item["end"] == "CURRENT_ROW_RANGE"
                && item["exclude_clause"] == "NO_OTHER" =>
        {
            item
        }
        _ => {
            return Err(refused(format!(
                "the partition key `{key}` of `{operation}` does not stay inside `OVER (PARTITION BY ...)`: {partition_by}"
            )));
        }
    };
    if window["partitions"]
        .as_array()
        .is_some_and(|p| p.iter().any(is_constant))
    {
        return Err(refused(format!(
            "the partition key `{key}` of `{operation}` holds a constant, which inside the \
             window is the same value for every row and partitions nothing: {partition_by}"
        )));
    }
    Ok(())
}

/// Build a SQL `DOUBLE[]` vector expression and a non-null filter predicate for
/// either a list of numeric feature columns or a single list/array vector column.
fn vector_expr_and_filter(cols: &[&str], vector: bool) -> (String, String) {
    if vector {
        let ident = column_ident(cols[0]);
        let cast = format!("CAST({ident} AS DOUBLE[])");
        let filter = format!(
            "{ident} IS NOT NULL AND len({cast}) > 0 \
             AND NOT coalesce(list_contains(list_transform({cast}, lambda __v: __v IS NULL), true), true)"
        );
        (cast, filter)
    } else {
        let items: Vec<String> = cols
            .iter()
            .map(|c| format!("CAST({} AS DOUBLE)", column_ident(c)))
            .collect();
        let filters: Vec<String> = cols
            .iter()
            .map(|c| format!("{} IS NOT NULL", column_ident(c)))
            .collect();
        (format!("[{}]", items.join(", ")), filters.join(" AND "))
    }
}

/// Validate that `interval` parses as a strictly positive DuckDB `INTERVAL`
/// on the thread's in-memory DuckDB connection.
fn check_positive_interval(operation: &str, key: &str, interval: &str) -> Result<()> {
    if interval.trim().is_empty() || interval.chars().any(char::is_control) {
        return Err(refused(format!(
            "the interval `{key}` of `{operation}` is empty, blank, or holds a control character"
        )));
    }
    let valid = on_reader(|con| {
        con.query_row(
            "SELECT CAST(? AS INTERVAL) > INTERVAL '0 seconds'",
            [interval],
            |row| row.get::<_, bool>(0),
        )
        .ok()
    })
    .flatten();
    match valid {
        Some(true) => Ok(()),
        Some(false) => Err(refused(format!(
            "the interval `{key}` of `{operation}` must be positive, not `{interval}`"
        ))),
        None => Err(refused(format!(
            "the interval `{key}` of `{operation}` is not a valid DuckDB interval (such as `1 day` or `15 minutes`): `{interval}`"
        ))),
    }
}

/// Format an `f64` cleanly as a SQL numeric literal, preserving `.0` on whole
/// numbers so DuckDB reads it as `DOUBLE` rather than `INTEGER`.
fn sql_float(v: f64) -> String {
    let s = format!("{v}");
    if s.contains('.') || s.contains('e') || s.contains('E') {
        s
    } else {
        format!("{s}.0")
    }
}

// -------------------------------------------------------------- find-similar

fn find_similar_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "id_column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Identifier column of `table`, emitted as `query_id` (in `nearest` mode) or `left_id` (in `pairwise` mode).",
            },
            "other_id_column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["other"],
                "description": "Identifier column of `other`, emitted as `match_id` or `right_id`. Defaults to `id_column` when `other` is read; refused when `other` is omitted.",
            },
            "columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "Numeric feature columns on `table` to pack into a vector, or one list/array column when `vector` is `true`.",
            },
            "other_columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["other"] },
                "minItems": 1,
                "description": "Feature or vector column(s) on `other`, matching `columns` in length and order. Defaults to `columns` when `other` is read; refused when `other` is omitted.",
            },
            "vector": {
                "type": "boolean",
                "default": false,
                "description": "When `true`, `columns` (and `other_columns`) must hold one list or fixed-size array vector column; when `false`, numeric columns are packed into `DOUBLE[]`.",
            },
            "metric": {
                "type": "string",
                "enum": SIMILARITY_METRICS,
                "default": SIMILARITY_METRICS[0],
                "description": "Vector distance or similarity function: `euclidean` (`list_distance`), `cosine_distance` (`list_cosine_distance`), `cosine_similarity` (`list_cosine_similarity`), or `inner_product` (`list_inner_product`).",
            },
            "mode": {
                "type": "string",
                "enum": SIMILARITY_MODES,
                "default": SIMILARITY_MODES[0],
                "description": "`nearest` returns the top `k` closest matches per query row; `pairwise` returns all scored pairs (unordered pairs when comparing one table to itself).",
            },
            "k": {
                "type": "integer",
                "minimum": 1,
                "default": 5,
                "description": "Number of closest matches kept per query row in `nearest` mode. Refused in `pairwise` mode.",
            },
            "threshold": {
                "type": "number",
                "description": "Optional score cutoff: keeps `score <= threshold` for distance metrics (`euclidean`, `cosine_distance`) or `score >= threshold` for similarity metrics (`cosine_similarity`, `inner_product`).",
            },
            "score_column": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "default": "score",
                "description": "Name of the output distance or similarity score column.",
            },
        },
        "required": ["id_column", "columns"],
    })
}

fn find_similar_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let other = recording.reads.maybe_one("other");
    let id_col = recording.text("id_column");
    let other_id_col = recording
        .arguments
        .get("other_id_column")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(id_col);
    let cols = string_list(recording.arguments, "columns");
    let other_cols_owned = string_list(recording.arguments, "other_columns");
    let other_cols: &[&str] = if other_cols_owned.is_empty() {
        &cols
    } else {
        &other_cols_owned
    };
    let vector = recording
        .arguments
        .get("vector")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let metric = recording
        .arguments
        .get("metric")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(SIMILARITY_METRICS[0]);
    let mode = recording
        .arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(SIMILARITY_MODES[0]);
    let k = recording
        .arguments
        .get("k")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(5);
    let threshold = recording
        .arguments
        .get("threshold")
        .and_then(serde_json::Value::as_f64);
    let score_col = column_ident(
        recording
            .arguments
            .get("score_column")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("score"),
    );

    let (q_vec, q_filter) = vector_expr_and_filter(&cols, vector);
    let (fn_name, higher_is_better) = match metric {
        "cosine_distance" => ("list_cosine_distance", false),
        "cosine_similarity" => ("list_cosine_similarity", true),
        "inner_product" => ("list_inner_product", true),
        _ => ("list_distance", false),
    };
    let order_dir = if higher_is_better { "DESC" } else { "ASC" };
    let threshold_clause = match threshold {
        Some(t) => {
            let op = if higher_is_better { ">=" } else { "<=" };
            format!(" AND __arc_score {op} {}", sql_float(t))
        }
        None => String::new(),
    };

    let (candidate_cte, join_clause) = match other {
        Some(other_table) => {
            let (c_vec, c_filter) = vector_expr_and_filter(other_cols, vector);
            let cte = format!(
                ",\n     __arc_c AS MATERIALIZED (\n\
                   SELECT row_number() OVER () AS __arc_crn,\n\
                          {} AS __arc_cid,\n\
                          {c_vec} AS __arc_vec\n\
                   FROM {}\n\
                   WHERE {c_filter}\n\
                 )",
                column_ident(other_id_col),
                from_ident(other_table),
            );
            (cte, "FROM __arc_q q\n     CROSS JOIN __arc_c c".to_string())
        }
        None => {
            let cmp = if mode == "pairwise" { "<" } else { "<>" };
            (
                String::new(),
                format!("FROM __arc_q q\n     JOIN __arc_q c ON q.__arc_qrn {cmp} c.__arc_qrn"),
            )
        }
    };

    let (cid_expr, crn_expr) = if other.is_some() {
        ("c.__arc_cid", "c.__arc_crn")
    } else {
        ("c.__arc_qid", "c.__arc_qrn")
    };

    let body = if mode == "pairwise" {
        format!(
            "SELECT __arc_qid AS left_id, __arc_cid AS right_id, __arc_score AS {score_col}\n\
             FROM __arc_scored\n\
             ORDER BY __arc_score {order_dir}, __arc_qid ASC, __arc_cid ASC, __arc_qrn ASC, __arc_crn ASC;\n"
        )
    } else {
        format!(
            "SELECT __arc_qid AS query_id, __arc_cid AS match_id, __arc_rank AS rank, __arc_score AS {score_col}\n\
             FROM (\n\
               SELECT __arc_qrn, __arc_qid, __arc_cid, __arc_score,\n\
                      row_number() OVER (\n\
                        PARTITION BY __arc_qrn\n\
                        ORDER BY __arc_score {order_dir}, __arc_cid ASC, __arc_crn ASC\n\
                      ) AS __arc_rank\n\
               FROM __arc_scored\n\
             )\n\
             WHERE __arc_rank <= {k}\n\
             ORDER BY __arc_qid ASC, __arc_qrn ASC, __arc_rank ASC;\n"
        )
    };

    format!(
        "CREATE OR REPLACE TABLE {table} AS\n\
         WITH __arc_q AS MATERIALIZED (\n\
           SELECT row_number() OVER () AS __arc_qrn,\n\
                  {} AS __arc_qid,\n\
                  {q_vec} AS __arc_vec\n\
           FROM {from}\n\
           WHERE {q_filter}\n\
         ){candidate_cte},\n\
              __arc_raw AS (\n\
           SELECT q.__arc_qrn,\n\
                  q.__arc_qid,\n\
                  {crn_expr} AS __arc_crn,\n\
                  {cid_expr} AS __arc_cid,\n\
                  {fn_name}(q.__arc_vec, c.__arc_vec) AS __arc_score\n\
           {join_clause}\n\
         ),\n\
              __arc_scored AS (\n\
           SELECT *\n\
           FROM __arc_raw\n\
           WHERE __arc_score IS NOT NULL AND NOT isnan(__arc_score){threshold_clause}\n\
         )\n\
         {body}",
        column_ident(id_col),
    )
}

fn find_similar_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let cols = string_list(arguments, "columns");
    check_no_duplicate_columns(FIND_SIMILAR, "columns", &cols)?;
    let other_cols = string_list(arguments, "other_columns");
    if !other_cols.is_empty() {
        check_no_duplicate_columns(FIND_SIMILAR, "other_columns", &other_cols)?;
        if other_cols.len() != cols.len() {
            return Err(refused(format!(
                "`other_columns` ({}) of `{FIND_SIMILAR}` must have the same length as `columns` ({})",
                other_cols.len(),
                cols.len()
            )));
        }
    }
    let vector = arguments
        .get("vector")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if vector && cols.len() != 1 {
        return Err(refused(format!(
            "`columns` of `{FIND_SIMILAR}` must name exactly one vector column when `vector` is `true`, not {}",
            cols.len()
        )));
    }
    let mode = arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(SIMILARITY_MODES[0]);
    if mode == "pairwise" && arguments.contains_key("k") {
        return Err(refused(format!(
            "`k` of `{FIND_SIMILAR}` is only used in `nearest` mode, not `pairwise`"
        )));
    }
    let score_col = arguments
        .get("score_column")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("score");
    let reserved: &[&str] = if mode == "pairwise" {
        &["left_id", "right_id"]
    } else {
        &["query_id", "match_id", "rank"]
    };
    check_no_reserved_output_collision(FIND_SIMILAR, "score_column", &[score_col], reserved)?;
    Ok(())
}

fn find_similar_reads_checks(
    reads: &Reads,
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let table = reads.one("table");
    if let Some(other) = reads.maybe_one("other") {
        if table.eq_ignore_ascii_case(other) {
            return Err(refused(format!(
                "`{FIND_SIMILAR}` cannot read the same table `{table}` as both `table` and `other`; \
                 omit `other` to compare rows of `{table}` against each other"
            )));
        }
    } else {
        for key in ["other_id_column", "other_columns"] {
            if arguments.contains_key(key) {
                return Err(refused(format!(
                    "`{key}` of `{FIND_SIMILAR}` is only taken when `other` is read"
                )));
            }
        }
    }
    Ok(())
}

// ------------------------------------------------------------- find-outliers

fn find_outliers_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Numeric column tested for outliers.",
            },
            "method": {
                "type": "string",
                "enum": OUTLIER_METHODS,
                "default": OUTLIER_METHODS[0],
                "description": "Outlier detection rule: `iqr` (Tukey interquartile fence), `zscore` (standard deviations from mean), or `modified_zscore` (median absolute deviation).",
            },
            "threshold": {
                "type": "number",
                "exclusiveMinimum": 0,
                "description": "Positive fence multiplier: defaults to `1.5` for `iqr`, `3.0` for `zscore`, and `3.5` for `modified_zscore`.",
            },
            "partition_by": {
                "type": "string",
                "x-kind": "partition",
                "description": "Optional SQL `PARTITION BY` list to compute fences separately per group (`region`, `region, product`).",
            },
            "action": {
                "type": "string",
                "enum": OUTLIER_ACTIONS,
                "default": OUTLIER_ACTIONS[0],
                "description": "How to handle detected outliers: `flag` keeps every row and adds `flag_column`, `keep_outliers` keeps only flagged rows, `drop_outliers` removes flagged rows.",
            },
            "flag_column": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "default": "is_outlier",
                "description": "Name of the boolean flag column added in `flag` mode. Refused in `keep_outliers` and `drop_outliers` modes.",
            },
            "score_column": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "description": "Optional numeric anomaly score column added in `flag` mode (signed IQR fence distance, z-score, or modified z-score). Refused in `keep_outliers` and `drop_outliers` modes.",
            },
        },
        "required": ["column"],
    })
}

fn find_outliers_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let col = recording.column("column");
    let val = format!("CAST({col} AS DOUBLE)");
    let method = recording
        .arguments
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(OUTLIER_METHODS[0]);
    let default_threshold = match method {
        "zscore" => 3.0,
        "modified_zscore" => 3.5,
        _ => 1.5,
    };
    let threshold = sql_float(
        recording
            .arguments
            .get("threshold")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(default_threshold),
    );
    let over = match recording
        .arguments
        .get("partition_by")
        .and_then(serde_json::Value::as_str)
    {
        Some(p) => format!("OVER (PARTITION BY {p}\n)"),
        None => "OVER ()".to_string(),
    };
    let action = recording
        .arguments
        .get("action")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(OUTLIER_ACTIONS[0]);
    let flag_col = recording
        .arguments
        .get("flag_column")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("is_outlier");
    let score_col = recording
        .arguments
        .get("score_column")
        .and_then(serde_json::Value::as_str);

    let (stats_ctes, flag_expr, score_expr, exclude_list) = match method {
        "zscore" => (
            format!(
                "__arc_stats AS (\n\
                   SELECT *,\n\
                          avg({val}) {over} AS __arc_mu,\n\
                          stddev_samp({val}) {over} AS __arc_sd\n\
                   FROM {from}\n\
                 )"
            ),
            format!(
                "CASE WHEN {col} IS NULL OR __arc_sd IS NULL OR __arc_sd = 0.0 THEN false \
                 ELSE abs({val} - __arc_mu) / __arc_sd > {threshold} END"
            ),
            format!("({val} - __arc_mu) / nullif(__arc_sd, 0.0)"),
            "__arc_mu, __arc_sd",
        ),
        "modified_zscore" => (
            format!(
                "__arc_meds AS (\n\
                   SELECT *, median({val}) {over} AS __arc_med\n\
                   FROM {from}\n\
                 ),\n\
                 __arc_stats AS (\n\
                   SELECT *, median(abs({val} - __arc_med)) {over} AS __arc_mad\n\
                   FROM __arc_meds\n\
                 )"
            ),
            format!(
                "CASE WHEN {col} IS NULL OR __arc_mad IS NULL OR __arc_mad = 0.0 THEN false \
                 ELSE 0.6744897501960817 * abs({val} - __arc_med) / __arc_mad > {threshold} END"
            ),
            format!("0.6744897501960817 * ({val} - __arc_med) / nullif(__arc_mad, 0.0)"),
            "__arc_med, __arc_mad",
        ),
        _ => (
            format!(
                "__arc_stats AS (\n\
                   SELECT *,\n\
                          quantile_cont({val}, 0.25) {over} AS __arc_q1,\n\
                          quantile_cont({val}, 0.75) {over} AS __arc_q3\n\
                   FROM {from}\n\
                 )"
            ),
            format!(
                "CASE WHEN {col} IS NULL OR __arc_q1 IS NULL OR __arc_q3 IS NULL OR __arc_q3 = __arc_q1 THEN false \
                 ELSE ({val} > __arc_q3 + {threshold} * (__arc_q3 - __arc_q1) \
                 OR {val} < __arc_q1 - {threshold} * (__arc_q3 - __arc_q1)) END"
            ),
            format!(
                "CASE WHEN {col} IS NULL OR __arc_q1 IS NULL OR __arc_q3 IS NULL OR __arc_q3 = __arc_q1 THEN NULL \
                 WHEN {val} > __arc_q3 THEN ({val} - __arc_q3) / (__arc_q3 - __arc_q1) \
                 WHEN {val} < __arc_q1 THEN ({val} - __arc_q1) / (__arc_q3 - __arc_q1) \
                 ELSE 0.0 END"
            ),
            "__arc_q1, __arc_q3",
        ),
    };

    let working: Vec<&str> = exclude_list.split(", ").collect();
    let guard = refuse_working_columns(FIND_OUTLIERS, &[(recording.on, &working)]);

    match action {
        "keep_outliers" => format!(
            "{guard}CREATE OR REPLACE TABLE {table} AS\n\
             WITH {stats_ctes}\n\
             SELECT * EXCLUDE ({exclude_list})\n\
             FROM __arc_stats\n\
             WHERE {flag_expr};\n"
        ),
        "drop_outliers" => format!(
            "{guard}CREATE OR REPLACE TABLE {table} AS\n\
             WITH {stats_ctes}\n\
             SELECT * EXCLUDE ({exclude_list})\n\
             FROM __arc_stats\n\
             WHERE NOT ({flag_expr});\n"
        ),
        _ => {
            let (score_select, score_rename) = match score_col {
                Some(sc) => (
                    format!(",\n       {score_expr} AS __arc_score"),
                    format!(
                        "ALTER TABLE {table} RENAME COLUMN __arc_score TO {};\n",
                        column_ident(sc)
                    ),
                ),
                None => (String::new(), String::new()),
            };
            format!(
                "BEGIN TRANSACTION;\n\
                 {guard}CREATE OR REPLACE TABLE {table} AS\n\
                 WITH {stats_ctes}\n\
                 SELECT * EXCLUDE ({exclude_list}),\n\
                        {flag_expr} AS __arc_outlier{score_select}\n\
                 FROM __arc_stats;\n\
                 ALTER TABLE {table} RENAME COLUMN __arc_outlier TO {};\n\
                 {score_rename}\
                 COMMIT;\n",
                column_ident(flag_col),
            )
        }
    }
}

fn find_outliers_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let action = arguments
        .get("action")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(OUTLIER_ACTIONS[0]);
    if action != "flag" {
        for key in ["flag_column", "score_column"] {
            if arguments.contains_key(key) {
                return Err(refused(format!(
                    "`{key}` of `{FIND_OUTLIERS}` is only used when `action` is `flag`, not `{action}`"
                )));
            }
        }
    } else if let Some(score_col) = arguments
        .get("score_column")
        .and_then(serde_json::Value::as_str)
    {
        let flag_col = arguments
            .get("flag_column")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("is_outlier");
        if flag_col.eq_ignore_ascii_case(score_col) {
            return Err(refused(format!(
                "`flag_column` and `score_column` of `{FIND_OUTLIERS}` cannot name the same column `{score_col}`"
            )));
        }
    }
    if let Some(partition_by) = arguments
        .get("partition_by")
        .and_then(serde_json::Value::as_str)
    {
        check_partition_by(FIND_OUTLIERS, "partition_by", partition_by)?;
    }
    Ok(())
}

// ------------------------------------------------------------- find-itemsets

fn find_itemsets_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "transaction_column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Column identifying each basket or transaction.",
            },
            "item_column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Column holding each item within a transaction. Must differ from `transaction_column`.",
            },
            "mode": {
                "type": "string",
                "enum": ITEMSET_MODES,
                "default": ITEMSET_MODES[0],
                "description": "`pairs` outputs each unordered item pair once (`item_a`, `item_b`, `co_occurrences`, `support`, `lift`); `rules` outputs directed rules (`antecedent`, `consequent`, `co_occurrences`, `support`, `confidence`, `lift`).",
            },
            "min_count": {
                "type": "integer",
                "minimum": 1,
                "default": 1,
                "description": "Minimum number of transactions containing both items.",
            },
            "min_support": {
                "type": "number",
                "minimum": 0,
                "maximum": 1,
                "description": "Optional minimum support (share of distinct non-null transactions containing both items).",
            },
            "min_confidence": {
                "type": "number",
                "minimum": 0,
                "maximum": 1,
                "description": "Optional minimum confidence (`P(consequent | antecedent)`). Only used in `rules` mode.",
            },
            "min_lift": {
                "type": "number",
                "minimum": 0,
                "description": "Optional minimum lift (`support / (support_a * support_b)`).",
            },
            "normalise": {
                "type": "boolean",
                "default": false,
                "description": "When `true`, normalises item values to lower-case, accent-stripped, single-spaced text before pairing.",
            },
        },
        "required": ["transaction_column", "item_column"],
    })
}

fn find_itemsets_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let tx_col = recording.column("transaction_column");
    let item_col = recording.column("item_column");
    let mode = recording
        .arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(ITEMSET_MODES[0]);
    let min_count = recording
        .arguments
        .get("min_count")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(1);
    let min_support = recording
        .arguments
        .get("min_support")
        .and_then(serde_json::Value::as_f64);
    let min_confidence = recording
        .arguments
        .get("min_confidence")
        .and_then(serde_json::Value::as_f64);
    let min_lift = recording
        .arguments
        .get("min_lift")
        .and_then(serde_json::Value::as_f64);
    let normalise = recording
        .arguments
        .get("normalise")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    let item_expr = if normalise {
        format!(
            "lower(strip_accents(regexp_replace(trim(CAST({item_col} AS VARCHAR)), '\\s+', ' ', 'g')))"
        )
    } else {
        item_col.clone()
    };

    let mut filters = vec![format!("co_occurrences >= {min_count}")];
    if let Some(ms) = min_support {
        filters.push(format!("support >= {}", sql_float(ms)));
    }
    if let Some(mc) = min_confidence {
        filters.push(format!("confidence >= {}", sql_float(mc)));
    }
    if let Some(ml) = min_lift {
        filters.push(format!("lift >= {}", sql_float(ml)));
    }
    let where_clause = filters.join(" AND ");

    if mode == "rules" {
        format!(
            "CREATE OR REPLACE TABLE {table} AS\n\
             WITH __arc_baskets AS MATERIALIZED (\n\
               SELECT DISTINCT {tx_col} AS __arc_tx, {item_expr} AS __arc_item\n\
               FROM {from}\n\
               WHERE {tx_col} IS NOT NULL AND {item_col} IS NOT NULL\n\
             ),\n\
                  __arc_total AS (\n\
               SELECT count(DISTINCT __arc_tx)::DOUBLE AS __arc_n FROM __arc_baskets\n\
             ),\n\
                  __arc_counts AS (\n\
               SELECT __arc_item, count(*)::DOUBLE AS __arc_cnt\n\
               FROM __arc_baskets\n\
               GROUP BY __arc_item\n\
             ),\n\
                  __arc_pairs AS (\n\
               SELECT a.__arc_item AS antecedent,\n\
                      b.__arc_item AS consequent,\n\
                      count(*) AS co_occurrences\n\
               FROM __arc_baskets a\n\
               JOIN __arc_baskets b ON a.__arc_tx = b.__arc_tx AND a.__arc_item <> b.__arc_item\n\
               GROUP BY a.__arc_item, b.__arc_item\n\
             ),\n\
                  __arc_scored AS (\n\
               SELECT p.antecedent,\n\
                      p.consequent,\n\
                      p.co_occurrences,\n\
                      p.co_occurrences::DOUBLE / nullif(t.__arc_n, 0.0) AS support,\n\
                      p.co_occurrences::DOUBLE / nullif(ca.__arc_cnt, 0.0) AS confidence,\n\
                      (p.co_occurrences::DOUBLE * t.__arc_n) / nullif(ca.__arc_cnt * cb.__arc_cnt, 0.0) AS lift\n\
               FROM __arc_pairs p\n\
               JOIN __arc_counts ca ON ca.__arc_item = p.antecedent\n\
               JOIN __arc_counts cb ON cb.__arc_item = p.consequent\n\
               CROSS JOIN __arc_total t\n\
             )\n\
             SELECT antecedent, consequent, co_occurrences, support, confidence, lift\n\
             FROM __arc_scored\n\
             WHERE {where_clause}\n\
             ORDER BY lift DESC, confidence DESC, co_occurrences DESC, antecedent ASC, consequent ASC;\n"
        )
    } else {
        format!(
            "CREATE OR REPLACE TABLE {table} AS\n\
             WITH __arc_baskets AS MATERIALIZED (\n\
               SELECT DISTINCT {tx_col} AS __arc_tx, {item_expr} AS __arc_item\n\
               FROM {from}\n\
               WHERE {tx_col} IS NOT NULL AND {item_col} IS NOT NULL\n\
             ),\n\
                  __arc_total AS (\n\
               SELECT count(DISTINCT __arc_tx)::DOUBLE AS __arc_n FROM __arc_baskets\n\
             ),\n\
                  __arc_counts AS (\n\
               SELECT __arc_item, count(*)::DOUBLE AS __arc_cnt\n\
               FROM __arc_baskets\n\
               GROUP BY __arc_item\n\
             ),\n\
                  __arc_pairs AS (\n\
               SELECT a.__arc_item AS item_a,\n\
                      b.__arc_item AS item_b,\n\
                      count(*) AS co_occurrences\n\
               FROM __arc_baskets a\n\
               JOIN __arc_baskets b ON a.__arc_tx = b.__arc_tx AND a.__arc_item < b.__arc_item\n\
               GROUP BY a.__arc_item, b.__arc_item\n\
             ),\n\
                  __arc_scored AS (\n\
               SELECT p.item_a,\n\
                      p.item_b,\n\
                      p.co_occurrences,\n\
                      p.co_occurrences::DOUBLE / nullif(t.__arc_n, 0.0) AS support,\n\
                      (p.co_occurrences::DOUBLE * t.__arc_n) / nullif(ca.__arc_cnt * cb.__arc_cnt, 0.0) AS lift\n\
               FROM __arc_pairs p\n\
               JOIN __arc_counts ca ON ca.__arc_item = p.item_a\n\
               JOIN __arc_counts cb ON cb.__arc_item = p.item_b\n\
               CROSS JOIN __arc_total t\n\
             )\n\
             SELECT item_a, item_b, co_occurrences, support, lift\n\
             FROM __arc_scored\n\
             WHERE {where_clause}\n\
             ORDER BY co_occurrences DESC, lift DESC, item_a ASC, item_b ASC;\n"
        )
    }
}

fn find_itemsets_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let tx = arguments
        .get("transaction_column")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let item = arguments
        .get("item_column")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    check_disjoint_columns(
        FIND_ITEMSETS,
        "transaction_column",
        &[tx],
        "item_column",
        &[item],
    )?;
    let mode = arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(ITEMSET_MODES[0]);
    if mode != "rules" && arguments.contains_key("min_confidence") {
        return Err(refused(format!(
            "`min_confidence` of `{FIND_ITEMSETS}` is only used when `mode` is `rules`, not `{mode}`"
        )));
    }
    Ok(())
}

// ------------------------------------------------------------ evaluate-model

fn evaluate_model_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "actual_column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Column holding the ground-truth actual outcome.",
            },
            "predicted_column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Column holding the predicted label, numeric prediction, or numeric score (for `roc_curve`). Must differ from `actual_column`.",
            },
            "task": {
                "type": "string",
                "enum": EVALUATE_TASKS,
                "default": EVALUATE_TASKS[0],
                "description": "Evaluation report: `classification` (accuracy and precision/recall/F1), `confusion_matrix` (counts per actual/predicted pair), `regression` (MAE, MSE, RMSE, R², MAPE), or `roc_curve` (cut-off gain, FPR, lift, and trapezoid AUC).",
            },
            "positive_label": {
                "type": "string",
                "description": "Label identifying the positive class (compared as text). Gives binary `tp`/`fp`/`tn`/`fn`/`precision`/`recall`/`f1` in `classification` and is required in `roc_curve`. Refused in `confusion_matrix` and `regression`.",
            },
            "group_by": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "Optional grouping columns to evaluate separately per model, fold, or segment. Allowed in `classification`, `confusion_matrix`, and `regression`; refused in `roc_curve`.",
            },
        },
        "required": ["actual_column", "predicted_column"],
    })
}

fn evaluate_model_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let actual = recording.column("actual_column");
    let predicted = recording.column("predicted_column");
    let task = recording
        .arguments
        .get("task")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(EVALUATE_TASKS[0]);
    let positive_label = recording
        .arguments
        .get("positive_label")
        .and_then(serde_json::Value::as_str);
    let group_cols = string_list(recording.arguments, "group_by");
    let group_idents: Vec<String> = group_cols.iter().map(|c| column_ident(c)).collect();

    match task {
        "confusion_matrix" => {
            let group_prefix = if group_idents.is_empty() {
                String::new()
            } else {
                format!("{}, ", group_idents.join(", "))
            };
            let share_over = if group_idents.is_empty() {
                "OVER ()".to_string()
            } else {
                format!("OVER (PARTITION BY {})", group_idents.join(", "))
            };
            let group_clause = if group_idents.is_empty() {
                format!("{actual}, {predicted}")
            } else {
                format!("{}, {actual}, {predicted}", group_idents.join(", "))
            };
            let order_clause = if group_idents.is_empty() {
                "actual ASC, predicted ASC".to_string()
            } else {
                format!("{}, actual ASC, predicted ASC", group_idents.join(", "))
            };
            format!(
                "CREATE OR REPLACE TABLE {table} AS\n\
                 SELECT {group_prefix}{actual} AS actual,\n\
                        {predicted} AS predicted,\n\
                        count(*) AS n,\n\
                        count(*)::DOUBLE / sum(count(*)) {share_over} AS share\n\
                 FROM {from}\n\
                 WHERE {actual} IS NOT NULL AND {predicted} IS NOT NULL\n\
                 GROUP BY {group_clause}\n\
                 ORDER BY {order_clause};\n"
            )
        }
        "regression" => {
            if group_idents.is_empty() {
                format!(
                    "CREATE OR REPLACE TABLE {table} AS\n\
                     WITH __arc_base AS (\n\
                       SELECT CAST({actual} AS DOUBLE) AS __arc_a,\n\
                              CAST({predicted} AS DOUBLE) AS __arc_p\n\
                       FROM {from}\n\
                       WHERE {actual} IS NOT NULL AND {predicted} IS NOT NULL\n\
                     ),\n\
                          __arc_mean AS (\n\
                       SELECT avg(__arc_a) AS __arc_mu FROM __arc_base\n\
                     )\n\
                     SELECT count(*) AS n,\n\
                            avg(abs(__arc_a - __arc_p)) AS mae,\n\
                            avg(power(__arc_a - __arc_p, 2)) AS mse,\n\
                            sqrt(avg(power(__arc_a - __arc_p, 2))) AS rmse,\n\
                            1.0 - sum(power(__arc_a - __arc_p, 2)) / nullif(sum(power(__arc_a - __arc_mean.__arc_mu, 2)), 0.0) AS r2,\n\
                            avg(abs(__arc_a - __arc_p) / nullif(abs(__arc_a), 0.0)) AS mape\n\
                     FROM __arc_base\n\
                     CROSS JOIN __arc_mean;\n"
                )
            } else {
                let g_select = group_idents.join(", ");
                let g_base: String = group_idents
                    .iter()
                    .enumerate()
                    .map(|(i, c)| format!("{c} AS __arc_g{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let g_alias_list: String = (0..group_idents.len())
                    .map(|i| format!("__arc_g{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let g_join: String = (0..group_idents.len())
                    .map(|i| format!("b.__arc_g{i} IS NOT DISTINCT FROM m.__arc_g{i}"))
                    .collect::<Vec<_>>()
                    .join(" AND ");
                let g_out: String = group_idents
                    .iter()
                    .enumerate()
                    .map(|(i, c)| format!("b.__arc_g{i} AS {c}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let g_group: String = (0..group_idents.len())
                    .map(|i| format!("b.__arc_g{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "CREATE OR REPLACE TABLE {table} AS\n\
                     WITH __arc_base AS (\n\
                       SELECT {g_base},\n\
                              CAST({actual} AS DOUBLE) AS __arc_a,\n\
                              CAST({predicted} AS DOUBLE) AS __arc_p\n\
                       FROM {from}\n\
                       WHERE {actual} IS NOT NULL AND {predicted} IS NOT NULL\n\
                     ),\n\
                          __arc_mean AS (\n\
                       SELECT {g_alias_list}, avg(__arc_a) AS __arc_mu\n\
                       FROM __arc_base\n\
                       GROUP BY {g_alias_list}\n\
                     )\n\
                     SELECT {g_out},\n\
                            count(*) AS n,\n\
                            avg(abs(b.__arc_a - b.__arc_p)) AS mae,\n\
                            avg(power(b.__arc_a - b.__arc_p, 2)) AS mse,\n\
                            sqrt(avg(power(b.__arc_a - b.__arc_p, 2))) AS rmse,\n\
                            1.0 - sum(power(b.__arc_a - b.__arc_p, 2)) / nullif(sum(power(b.__arc_a - m.__arc_mu, 2)), 0.0) AS r2,\n\
                            avg(abs(b.__arc_a - b.__arc_p) / nullif(abs(b.__arc_a), 0.0)) AS mape\n\
                     FROM __arc_base b\n\
                     JOIN __arc_mean m ON {g_join}\n\
                     GROUP BY {g_group}\n\
                     ORDER BY {g_select};\n"
                )
            }
        }
        "roc_curve" => {
            let pos_lit = sql_string(positive_label.unwrap_or_default());
            let pos_expr =
                format!("CASE WHEN CAST({actual} AS VARCHAR) = {pos_lit} THEN 1 ELSE 0 END");
            format!(
                "CREATE OR REPLACE TABLE {table} AS\n\
                 WITH __arc_scored AS MATERIALIZED (\n\
                   SELECT CAST({predicted} AS DOUBLE) AS __arc_score,\n\
                          {pos_expr} AS __arc_pos\n\
                   FROM {from}\n\
                   WHERE {actual} IS NOT NULL AND {predicted} IS NOT NULL\n\
                 ),\n\
                      __arc_totals AS (\n\
                   SELECT count(*)::DOUBLE AS __arc_n,\n\
                          sum(__arc_pos)::DOUBLE AS __arc_p,\n\
                          sum(1 - __arc_pos)::DOUBLE AS __arc_neg\n\
                   FROM __arc_scored\n\
                 ),\n\
                      __arc_cutoffs AS (\n\
                   SELECT __arc_score AS cutoff,\n\
                          sum(sum(__arc_pos)) OVER w AS tp,\n\
                          sum(sum(1 - __arc_pos)) OVER w AS fp,\n\
                          sum(count(*)) OVER w AS flagged\n\
                   FROM __arc_scored\n\
                   GROUP BY __arc_score\n\
                   WINDOW w AS (ORDER BY __arc_score DESC ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)\n\
                 ),\n\
                      __arc_curve AS (\n\
                   SELECT c.cutoff,\n\
                          c.tp::BIGINT AS tp,\n\
                          c.fp::BIGINT AS fp,\n\
                          c.tp::DOUBLE / nullif(t.__arc_p, 0.0) AS tpr,\n\
                          c.fp::DOUBLE / nullif(t.__arc_neg, 0.0) AS fpr,\n\
                          c.tp::DOUBLE / nullif(c.flagged::DOUBLE, 0.0) AS precision,\n\
                          c.flagged::DOUBLE / nullif(t.__arc_n, 0.0) AS share_flagged,\n\
                          (c.tp::DOUBLE / nullif(c.flagged::DOUBLE, 0.0)) / nullif(t.__arc_p / nullif(t.__arc_n, 0.0), 0.0) AS lift\n\
                   FROM __arc_cutoffs c\n\
                   CROSS JOIN __arc_totals t\n\
                 ),\n\
                      __arc_auc_steps AS (\n\
                   SELECT fpr - coalesce(lag(fpr) OVER o, 0.0) AS __arc_w,\n\
                          tpr + coalesce(lag(tpr) OVER o, 0.0) AS __arc_h\n\
                   FROM __arc_curve\n\
                   WINDOW o AS (ORDER BY cutoff DESC)\n\
                 ),\n\
                      __arc_auc AS (\n\
                   SELECT sum(__arc_w * __arc_h / 2.0) AS auc FROM __arc_auc_steps\n\
                 )\n\
                 SELECT c.cutoff, c.tp, c.fp, c.tpr, c.fpr, c.precision, c.share_flagged, c.lift, a.auc\n\
                 FROM __arc_curve c\n\
                 CROSS JOIN __arc_auc a\n\
                 ORDER BY c.cutoff DESC;\n"
            )
        }
        _ => {
            if let Some(lbl) = positive_label {
                let pos_lit = sql_string(lbl);
                let (g_select, g_group, g_order) = if group_idents.is_empty() {
                    (String::new(), String::new(), String::new())
                } else {
                    let list = group_idents.join(", ");
                    (
                        format!("{list}, "),
                        format!("\nGROUP BY {list}"),
                        format!("\nORDER BY {list}"),
                    )
                };
                format!(
                    "CREATE OR REPLACE TABLE {table} AS\n\
                     WITH __arc_base AS (\n\
                       SELECT {g_select}CAST({actual} AS VARCHAR) AS __arc_a,\n\
                              CAST({predicted} AS VARCHAR) AS __arc_p\n\
                       FROM {from}\n\
                       WHERE {actual} IS NOT NULL AND {predicted} IS NOT NULL\n\
                     ),\n\
                          __arc_counts AS (\n\
                       SELECT {g_select}count(*) AS n,\n\
                              count(*) FILTER (WHERE __arc_a = __arc_p) AS correct,\n\
                              count(*) FILTER (WHERE __arc_a = {pos_lit} AND __arc_p = {pos_lit}) AS tp,\n\
                              count(*) FILTER (WHERE __arc_a <> {pos_lit} AND __arc_p = {pos_lit}) AS fp,\n\
                              count(*) FILTER (WHERE __arc_a <> {pos_lit} AND __arc_p <> {pos_lit}) AS tn,\n\
                              count(*) FILTER (WHERE __arc_a = {pos_lit} AND __arc_p <> {pos_lit}) AS fn\n\
                       FROM __arc_base{g_group}\n\
                     )\n\
                     SELECT {g_select}n,\n\
                            correct,\n\
                            correct::DOUBLE / nullif(n::DOUBLE, 0.0) AS accuracy,\n\
                            tp,\n\
                            fp,\n\
                            tn,\n\
                            fn,\n\
                            tp::DOUBLE / nullif((tp + fp)::DOUBLE, 0.0) AS precision,\n\
                            tp::DOUBLE / nullif((tp + fn)::DOUBLE, 0.0) AS recall,\n\
                            (2.0 * tp::DOUBLE) / nullif((2 * tp + fp + fn)::DOUBLE, 0.0) AS f1\n\
                     FROM __arc_counts{g_order};\n"
                )
            } else if group_idents.is_empty() {
                format!(
                    "CREATE OR REPLACE TABLE {table} AS\n\
                     WITH __arc_base AS MATERIALIZED (\n\
                       SELECT CAST({actual} AS VARCHAR) AS __arc_a,\n\
                              CAST({predicted} AS VARCHAR) AS __arc_p\n\
                       FROM {from}\n\
                       WHERE {actual} IS NOT NULL AND {predicted} IS NOT NULL\n\
                     ),\n\
                          __arc_overall AS (\n\
                       SELECT count(*) AS n,\n\
                              count(*) FILTER (WHERE __arc_a = __arc_p) AS correct\n\
                       FROM __arc_base\n\
                     ),\n\
                          __arc_labels AS (\n\
                       SELECT __arc_a AS __arc_lbl FROM __arc_base\n\
                       UNION\n\
                       SELECT __arc_p AS __arc_lbl FROM __arc_base\n\
                     ),\n\
                          __arc_per_label AS (\n\
                       SELECT l.__arc_lbl,\n\
                              count(*) FILTER (WHERE b.__arc_a = l.__arc_lbl AND b.__arc_p = l.__arc_lbl)::DOUBLE AS __arc_tp,\n\
                              count(*) FILTER (WHERE b.__arc_p = l.__arc_lbl)::DOUBLE AS __arc_pred,\n\
                              count(*) FILTER (WHERE b.__arc_a = l.__arc_lbl)::DOUBLE AS __arc_act\n\
                       FROM __arc_labels l\n\
                       CROSS JOIN __arc_base b\n\
                       GROUP BY l.__arc_lbl\n\
                     ),\n\
                          __arc_macro AS (\n\
                       SELECT avg(coalesce(__arc_tp / nullif(__arc_pred, 0.0), 0.0)) AS macro_precision,\n\
                              avg(coalesce(__arc_tp / nullif(__arc_act, 0.0), 0.0)) AS macro_recall,\n\
                              avg(coalesce((2.0 * __arc_tp) / nullif(__arc_pred + __arc_act, 0.0), 0.0)) AS macro_f1\n\
                       FROM __arc_per_label\n\
                     )\n\
                     SELECT o.n,\n\
                            o.correct,\n\
                            o.correct::DOUBLE / nullif(o.n::DOUBLE, 0.0) AS accuracy,\n\
                            m.macro_precision,\n\
                            m.macro_recall,\n\
                            m.macro_f1\n\
                     FROM __arc_overall o\n\
                     CROSS JOIN __arc_macro m;\n"
                )
            } else {
                let g_base: String = group_idents
                    .iter()
                    .enumerate()
                    .map(|(i, c)| format!("{c} AS __arc_g{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let g_aliases: String = (0..group_idents.len())
                    .map(|i| format!("__arc_g{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let g_l: String = (0..group_idents.len())
                    .map(|i| format!("l.__arc_g{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let g_lb_join: String = (0..group_idents.len())
                    .map(|i| format!("l.__arc_g{i} IS NOT DISTINCT FROM b.__arc_g{i}"))
                    .collect::<Vec<_>>()
                    .join(" AND ");
                let g_om_join: String = (0..group_idents.len())
                    .map(|i| format!("o.__arc_g{i} IS NOT DISTINCT FROM m.__arc_g{i}"))
                    .collect::<Vec<_>>()
                    .join(" AND ");
                let g_out: String = group_idents
                    .iter()
                    .enumerate()
                    .map(|(i, c)| format!("o.__arc_g{i} AS {c}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let g_order = group_idents.join(", ");
                format!(
                    "CREATE OR REPLACE TABLE {table} AS\n\
                     WITH __arc_base AS MATERIALIZED (\n\
                       SELECT {g_base},\n\
                              CAST({actual} AS VARCHAR) AS __arc_a,\n\
                              CAST({predicted} AS VARCHAR) AS __arc_p\n\
                       FROM {from}\n\
                       WHERE {actual} IS NOT NULL AND {predicted} IS NOT NULL\n\
                     ),\n\
                          __arc_overall AS (\n\
                       SELECT {g_aliases},\n\
                              count(*) AS n,\n\
                              count(*) FILTER (WHERE __arc_a = __arc_p) AS correct\n\
                       FROM __arc_base\n\
                       GROUP BY {g_aliases}\n\
                     ),\n\
                          __arc_labels AS (\n\
                       SELECT {g_aliases}, __arc_a AS __arc_lbl FROM __arc_base\n\
                       UNION\n\
                       SELECT {g_aliases}, __arc_p AS __arc_lbl FROM __arc_base\n\
                     ),\n\
                          __arc_per_label AS (\n\
                       SELECT {g_l}, l.__arc_lbl,\n\
                              count(*) FILTER (WHERE b.__arc_a = l.__arc_lbl AND b.__arc_p = l.__arc_lbl)::DOUBLE AS __arc_tp,\n\
                              count(*) FILTER (WHERE b.__arc_p = l.__arc_lbl)::DOUBLE AS __arc_pred,\n\
                              count(*) FILTER (WHERE b.__arc_a = l.__arc_lbl)::DOUBLE AS __arc_act\n\
                       FROM __arc_labels l\n\
                       JOIN __arc_base b ON {g_lb_join}\n\
                       GROUP BY {g_l}, l.__arc_lbl\n\
                     ),\n\
                          __arc_macro AS (\n\
                       SELECT {g_aliases},\n\
                              avg(coalesce(__arc_tp / nullif(__arc_pred, 0.0), 0.0)) AS macro_precision,\n\
                              avg(coalesce(__arc_tp / nullif(__arc_act, 0.0), 0.0)) AS macro_recall,\n\
                              avg(coalesce((2.0 * __arc_tp) / nullif(__arc_pred + __arc_act, 0.0), 0.0)) AS macro_f1\n\
                       FROM __arc_per_label\n\
                       GROUP BY {g_aliases}\n\
                     )\n\
                     SELECT {g_out},\n\
                            o.n,\n\
                            o.correct,\n\
                            o.correct::DOUBLE / nullif(o.n::DOUBLE, 0.0) AS accuracy,\n\
                            m.macro_precision,\n\
                            m.macro_recall,\n\
                            m.macro_f1\n\
                     FROM __arc_overall o\n\
                     LEFT JOIN __arc_macro m ON {g_om_join}\n\
                     ORDER BY {g_order};\n"
                )
            }
        }
    }
}

fn evaluate_model_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let actual = arguments
        .get("actual_column")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let predicted = arguments
        .get("predicted_column")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    check_disjoint_columns(
        EVALUATE_MODEL,
        "actual_column",
        &[actual],
        "predicted_column",
        &[predicted],
    )?;

    let task = arguments
        .get("task")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(EVALUATE_TASKS[0]);

    if task == "roc_curve" && !arguments.contains_key("positive_label") {
        return Err(refused(format!(
            "`{EVALUATE_MODEL}` with `task` `roc_curve` needs `positive_label` to identify the positive class"
        )));
    }

    if let Some(pos) = arguments
        .get("positive_label")
        .and_then(serde_json::Value::as_str)
    {
        if !matches!(task, "classification" | "roc_curve") {
            return Err(refused(format!(
                "`positive_label` of `{EVALUATE_MODEL}` is only used for `classification` and \
                 `roc_curve`, not `{task}`"
            )));
        }
        if pos.trim().is_empty() {
            return Err(refused(format!(
                "`positive_label` of `{EVALUATE_MODEL}` is empty or blank"
            )));
        }
    }

    let group_by = string_list(arguments, "group_by");
    if !group_by.is_empty() {
        if task == "roc_curve" {
            return Err(refused(format!(
                "`group_by` of `{EVALUATE_MODEL}` is not supported when `task` is `roc_curve`"
            )));
        }
        check_no_duplicate_columns(EVALUATE_MODEL, "group_by", &group_by)?;
        check_disjoint_columns(
            EVALUATE_MODEL,
            "actual_column",
            &[actual],
            "group_by",
            &group_by,
        )?;
        check_disjoint_columns(
            EVALUATE_MODEL,
            "predicted_column",
            &[predicted],
            "group_by",
            &group_by,
        )?;
        let reserved: &[&str] = match task {
            "confusion_matrix" => &["actual", "predicted", "n", "share"],
            "regression" => &["n", "mae", "mse", "rmse", "r2", "mape"],
            _ if arguments.contains_key("positive_label") => &[
                "n",
                "correct",
                "accuracy",
                "tp",
                "fp",
                "tn",
                "fn",
                "precision",
                "recall",
                "f1",
            ],
            _ => &[
                "n",
                "correct",
                "accuracy",
                "macro_precision",
                "macro_recall",
                "macro_f1",
            ],
        };
        check_no_reserved_output_collision(EVALUATE_MODEL, "group_by", &group_by, reserved)?;
    }

    Ok(())
}

// ------------------------------------------------------------ build-features

fn build_features_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "mode": {
                "type": "string",
                "enum": FEATURE_MODES,
                "default": FEATURE_MODES[0],
                "description": "Feature transform: `scale` (z-score, min-max, robust, or log1p), `encode` (one-hot or frequency encoding), `lag_roll` (lag and prior rolling-average features), `weight_rows` (class-balanced row weights), or `bin` (quantile or equal-width discretisation).",
            },
            "columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "Numeric input columns for `scale` and `lag_roll` modes. Refused in `encode`, `weight_rows`, and `bin`.",
            },
            "column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Single input column for `encode`, `weight_rows`, and `bin` modes. Refused in `scale` and `lag_roll`.",
            },
            "scaler": {
                "type": "string",
                "enum": FEATURE_SCALERS,
                "default": FEATURE_SCALERS[0],
                "description": "Scaling formula for `scale` mode: `zscore`, `minmax`, `robust` (median/IQR), or `log1p`.",
            },
            "suffix": {
                "type": "string",
                "description": "Suffix appended to each column name in `scale` mode (defaults to `_<scaler>`).",
            },
            "encoding": {
                "type": "string",
                "enum": FEATURE_ENCODINGS,
                "default": FEATURE_ENCODINGS[0],
                "description": "Categorical encoding for `encode` mode: `one_hot` (0/1 columns for explicit `categories`) or `frequency` (class proportion).",
            },
            "categories": {
                "type": "array",
                "items": { "type": "string" },
                "minItems": 1,
                "description": "Explicit category values for `encode` with `one_hot` encoding. Refused otherwise.",
            },
            "prefix": {
                "type": "string",
                "description": "Column prefix for `encode` with `one_hot` encoding (defaults to `<column>_`).",
            },
            "into": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "description": "Output column name for `encode` (`frequency`), `weight_rows` (default `sample_weight`), or `bin` (default `<column>_bin`).",
            },
            "partition_by": {
                "type": "string",
                "x-kind": "partition",
                "description": "Optional SQL `PARTITION BY` list for `scale`, `lag_roll`, or `bin` modes.",
            },
            "order_by": {
                "type": "string",
                "x-kind": "order",
                "x-directions": directions(),
                "description": "SQL `ORDER BY` clause required in `lag_roll` mode; refused in other modes.",
            },
            "lags": {
                "type": "array",
                "items": { "type": "integer", "minimum": 1 },
                "minItems": 1,
                "description": "Positive lag offsets to generate (`<col>_lag_<k>`) in `lag_roll` mode.",
            },
            "windows": {
                "type": "array",
                "items": { "type": "integer", "minimum": 1 },
                "minItems": 1,
                "description": "Positive prior rolling window widths (`ROWS BETWEEN <w> PRECEDING AND 1 PRECEDING`, `<col>_roll_avg_<w>`) in `lag_roll` mode.",
            },
            "weight_scheme": {
                "type": "string",
                "enum": FEATURE_WEIGHT_SCHEMES,
                "default": FEATURE_WEIGHT_SCHEMES[0],
                "description": "Row weighting formula in `weight_rows` mode: `balanced` (mean weight 1.0, equal total per class) or `equal_total` (weights sum to 1.0 per class).",
            },
            "buckets": {
                "type": "integer",
                "minimum": 2,
                "description": "Number of bins (at least 2) required in `bin` mode; refused in other modes.",
            },
            "bin_strategy": {
                "type": "string",
                "enum": FEATURE_BIN_STRATEGIES,
                "default": FEATURE_BIN_STRATEGIES[0],
                "description": "Binning strategy in `bin` mode: `quantile` (equal-frequency `ntile`) or `width` (equal-width intervals).",
            },
        },
    })
}

fn build_features_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let mode = recording
        .arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(FEATURE_MODES[0]);
    let partition_by = recording
        .arguments
        .get("partition_by")
        .and_then(serde_json::Value::as_str);
    let over_part = match partition_by {
        Some(p) => format!("OVER (PARTITION BY {p}\n)"),
        None => "OVER ()".to_string(),
    };

    match mode {
        "encode" => {
            let col_raw = recording.text("column");
            let col = column_ident(col_raw);
            let encoding = recording
                .arguments
                .get("encoding")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(FEATURE_ENCODINGS[0]);
            if encoding == "frequency" {
                let default_into = format!("{col_raw}_freq");
                let into = recording
                    .arguments
                    .get("into")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(&default_into);
                format!(
                    "BEGIN TRANSACTION;\n\
                     CREATE OR REPLACE TABLE {table} AS\n\
                     WITH __arc_tot AS (\n\
                       SELECT count(*)::DOUBLE AS __arc_n FROM {from} WHERE {col} IS NOT NULL\n\
                     )\n\
                     SELECT __arc_t.*,\n\
                            CASE WHEN __arc_t.{col} IS NULL THEN NULL \
                            ELSE count(*) OVER (PARTITION BY __arc_t.{col})::DOUBLE / nullif(__arc_tot.__arc_n, 0.0) END AS __arc_feat_0\n\
                     FROM {from} __arc_t\n\
                     CROSS JOIN __arc_tot;\n\
                     ALTER TABLE {table} RENAME COLUMN __arc_feat_0 TO {};\n\
                     COMMIT;\n",
                    column_ident(into),
                )
            } else {
                let cats = string_list(recording.arguments, "categories");
                let default_prefix = format!("{col_raw}_");
                let prefix = recording
                    .arguments
                    .get("prefix")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(&default_prefix);
                let mut exprs = Vec::with_capacity(cats.len());
                let mut renames = Vec::with_capacity(cats.len());
                for (i, cat) in cats.iter().enumerate() {
                    exprs.push(format!(
                        "CASE WHEN CAST({col} AS VARCHAR) = {} THEN 1 ELSE 0 END AS __arc_feat_{i}",
                        sql_string(cat)
                    ));
                    renames.push(format!(
                        "ALTER TABLE {table} RENAME COLUMN __arc_feat_{i} TO {};",
                        column_ident(&format!("{prefix}{cat}"))
                    ));
                }
                format!(
                    "BEGIN TRANSACTION;\n\
                     CREATE OR REPLACE TABLE {table} AS\n\
                     SELECT *,\n\
                            {}\n\
                     FROM {from};\n\
                     {}\n\
                     COMMIT;\n",
                    exprs.join(",\n       "),
                    renames.join("\n"),
                )
            }
        }
        "lag_roll" => {
            let cols = string_list(recording.arguments, "columns");
            let order_by = recording.text("order_by");
            let lags = int_list(recording.arguments, "lags");
            let windows = int_list(recording.arguments, "windows");
            let win_head = match partition_by {
                Some(p) => format!("PARTITION BY {p}\nORDER BY {order_by}\n"),
                None => format!("ORDER BY {order_by}\n"),
            };
            let mut exprs = Vec::new();
            let mut renames = Vec::new();
            for col_raw in cols {
                let col = column_ident(col_raw);
                for lag in &lags {
                    let idx = exprs.len();
                    exprs.push(format!(
                        "lag({col}, {lag}) OVER ({win_head}) AS __arc_feat_{idx}"
                    ));
                    renames.push(format!(
                        "ALTER TABLE {table} RENAME COLUMN __arc_feat_{idx} TO {};",
                        column_ident(&format!("{col_raw}_lag_{lag}"))
                    ));
                }
                for w in &windows {
                    let idx = exprs.len();
                    exprs.push(format!(
                        "avg(CAST({col} AS DOUBLE)) OVER ({win_head}ROWS BETWEEN {w} PRECEDING AND 1 PRECEDING) AS __arc_feat_{idx}"
                    ));
                    renames.push(format!(
                        "ALTER TABLE {table} RENAME COLUMN __arc_feat_{idx} TO {};",
                        column_ident(&format!("{col_raw}_roll_avg_{w}"))
                    ));
                }
            }
            format!(
                "BEGIN TRANSACTION;\n\
                 CREATE OR REPLACE TABLE {table} AS\n\
                 SELECT *,\n\
                        {}\n\
                 FROM {from};\n\
                 {}\n\
                 COMMIT;\n",
                exprs.join(",\n       "),
                renames.join("\n"),
            )
        }
        "weight_rows" => {
            let col = recording.column("column");
            let scheme = recording
                .arguments
                .get("weight_scheme")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(FEATURE_WEIGHT_SCHEMES[0]);
            let into = recording
                .arguments
                .get("into")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("sample_weight");
            let weight_expr = if scheme == "equal_total" {
                "1.0 / nullif(__arc_cls.__arc_cnt, 0.0)"
            } else {
                "__arc_meta.__arc_n / nullif(__arc_meta.__arc_k * __arc_cls.__arc_cnt, 0.0)"
            };
            format!(
                "BEGIN TRANSACTION;\n\
                 CREATE OR REPLACE TABLE {table} AS\n\
                 WITH __arc_cls AS (\n\
                   SELECT {col} AS __arc_lbl, count(*)::DOUBLE AS __arc_cnt\n\
                   FROM {from}\n\
                   WHERE {col} IS NOT NULL\n\
                   GROUP BY {col}\n\
                 ),\n\
                      __arc_meta AS (\n\
                   SELECT count(*)::DOUBLE AS __arc_k, sum(__arc_cnt) AS __arc_n\n\
                   FROM __arc_cls\n\
                 )\n\
                 SELECT __arc_t.*,\n\
                        CASE WHEN __arc_t.{col} IS NULL THEN NULL ELSE {weight_expr} END AS __arc_feat_0\n\
                 FROM {from} __arc_t\n\
                 LEFT JOIN __arc_cls ON __arc_cls.__arc_lbl = __arc_t.{col}\n\
                 CROSS JOIN __arc_meta;\n\
                 ALTER TABLE {table} RENAME COLUMN __arc_feat_0 TO {};\n\
                 COMMIT;\n",
                column_ident(into),
            )
        }
        "bin" => {
            let col_raw = recording.text("column");
            let col = column_ident(col_raw);
            let buckets = recording
                .arguments
                .get("buckets")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(4);
            let strategy = recording
                .arguments
                .get("bin_strategy")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(FEATURE_BIN_STRATEGIES[0]);
            let default_into = format!("{col_raw}_bin");
            let into = recording
                .arguments
                .get("into")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(&default_into);
            if strategy == "width" {
                let val = format!("CAST({col} AS DOUBLE)");
                let guard = refuse_working_columns(
                    BUILD_FEATURES,
                    &[(recording.on, &["__arc_min", "__arc_max"])],
                );
                format!(
                    "BEGIN TRANSACTION;\n\
                     {guard}CREATE OR REPLACE TABLE {table} AS\n\
                     WITH __arc_bounds AS (\n\
                       SELECT *,\n\
                              min({val}) {over_part} AS __arc_min,\n\
                              max({val}) {over_part} AS __arc_max\n\
                       FROM {from}\n\
                     )\n\
                     SELECT * EXCLUDE (__arc_min, __arc_max),\n\
                            CASE WHEN {col} IS NULL THEN NULL \
                            WHEN __arc_max = __arc_min THEN 1 \
                            ELSE least({buckets}, floor(({val} - __arc_min) / ((__arc_max - __arc_min) / {buckets}.0))::INTEGER + 1) END AS __arc_feat_0\n\
                     FROM __arc_bounds;\n\
                     ALTER TABLE {table} RENAME COLUMN __arc_feat_0 TO {};\n\
                     COMMIT;\n",
                    column_ident(into),
                )
            } else {
                let guard =
                    refuse_working_columns(BUILD_FEATURES, &[(recording.on, &["__arc_rn"])]);
                let ntile_over = match partition_by {
                    Some(p) => format!(
                        "OVER (PARTITION BY {p}\nORDER BY CAST({col} AS DOUBLE) ASC, __arc_rn ASC)"
                    ),
                    None => format!("OVER (ORDER BY CAST({col} AS DOUBLE) ASC, __arc_rn ASC)"),
                };
                format!(
                    "BEGIN TRANSACTION;\n\
                     {guard}CREATE OR REPLACE TABLE {table} AS\n\
                     WITH __arc_src AS MATERIALIZED (\n\
                       SELECT *, row_number() OVER () AS __arc_rn\n\
                       FROM {from}\n\
                     ),\n\
                          __arc_binned AS (\n\
                       SELECT __arc_rn,\n\
                              ntile({buckets}) {ntile_over} AS __arc_feat_0\n\
                       FROM __arc_src\n\
                       WHERE {col} IS NOT NULL\n\
                     )\n\
                     SELECT __arc_src.* EXCLUDE (__arc_rn), __arc_binned.__arc_feat_0\n\
                     FROM __arc_src\n\
                     LEFT JOIN __arc_binned USING (__arc_rn)\n\
                     ORDER BY __arc_src.__arc_rn;\n\
                     ALTER TABLE {table} RENAME COLUMN __arc_feat_0 TO {};\n\
                     COMMIT;\n",
                    column_ident(into),
                )
            }
        }
        _ => {
            let cols = string_list(recording.arguments, "columns");
            let scaler = recording
                .arguments
                .get("scaler")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(FEATURE_SCALERS[0]);
            let default_suffix = format!("_{scaler}");
            let suffix = recording
                .arguments
                .get("suffix")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(&default_suffix);
            let mut exprs = Vec::with_capacity(cols.len());
            let mut renames = Vec::with_capacity(cols.len());
            for (i, col_raw) in cols.iter().enumerate() {
                let col = column_ident(col_raw);
                let val = format!("CAST({col} AS DOUBLE)");
                let expr = match scaler {
                    "minmax" => format!(
                        "({val} - min({val}) {over_part}) / nullif(max({val}) {over_part} - min({val}) {over_part}, 0.0)"
                    ),
                    "robust" => format!(
                        "({val} - median({val}) {over_part}) / nullif(quantile_cont({val}, 0.75) {over_part} - quantile_cont({val}, 0.25) {over_part}, 0.0)"
                    ),
                    "log1p" => format!("CASE WHEN {val} > -1.0 THEN ln(1.0 + {val}) ELSE NULL END"),
                    _ => format!(
                        "({val} - avg({val}) {over_part}) / nullif(stddev_samp({val}) {over_part}, 0.0)"
                    ),
                };
                exprs.push(format!("{expr} AS __arc_feat_{i}"));
                renames.push(format!(
                    "ALTER TABLE {table} RENAME COLUMN __arc_feat_{i} TO {};",
                    column_ident(&format!("{col_raw}{suffix}"))
                ));
            }
            format!(
                "BEGIN TRANSACTION;\n\
                 CREATE OR REPLACE TABLE {table} AS\n\
                 SELECT *,\n\
                        {}\n\
                 FROM {from};\n\
                 {}\n\
                 COMMIT;\n",
                exprs.join(",\n       "),
                renames.join("\n"),
            )
        }
    }
}

fn build_features_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let mode = arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(FEATURE_MODES[0]);
    let forbid = |keys: &[&str]| -> Result<()> {
        for &key in keys {
            if arguments.contains_key(key) {
                return Err(refused(format!(
                    "the argument `{key}` of `{BUILD_FEATURES}` is not used when `mode` is `{mode}`"
                )));
            }
        }
        Ok(())
    };
    let require = |key: &str| -> Result<()> {
        if !arguments.contains_key(key) {
            return Err(refused(format!(
                "`{BUILD_FEATURES}` with `mode` `{mode}` needs the argument `{key}`"
            )));
        }
        Ok(())
    };

    match mode {
        "scale" => {
            require("columns")?;
            forbid(&[
                "column",
                "encoding",
                "categories",
                "prefix",
                "into",
                "order_by",
                "lags",
                "windows",
                "weight_scheme",
                "buckets",
                "bin_strategy",
            ])?;
            let cols = string_list(arguments, "columns");
            check_no_duplicate_columns(BUILD_FEATURES, "columns", &cols)?;
            if let Some(suffix) = arguments.get("suffix").and_then(serde_json::Value::as_str)
                && (suffix.trim().is_empty() || suffix.chars().any(char::is_control))
            {
                return Err(refused(format!(
                    "`suffix` of `{BUILD_FEATURES}` cannot be empty, blank, or hold a control character"
                )));
            }
            if arguments.get("scaler").and_then(serde_json::Value::as_str) == Some("log1p")
                && arguments.contains_key("partition_by")
            {
                return Err(refused(format!(
                    "`partition_by` of `{BUILD_FEATURES}` has no effect when `scaler` is `log1p`"
                )));
            }
        }
        "encode" => {
            require("column")?;
            forbid(&[
                "columns",
                "scaler",
                "suffix",
                "partition_by",
                "order_by",
                "lags",
                "windows",
                "weight_scheme",
                "buckets",
                "bin_strategy",
            ])?;
            let encoding = arguments
                .get("encoding")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(FEATURE_ENCODINGS[0]);
            if encoding == "one_hot" {
                require("categories")?;
                if arguments.contains_key("into") {
                    return Err(refused(format!(
                        "`into` of `{BUILD_FEATURES}` is only used with `frequency` encoding, not `one_hot`"
                    )));
                }
                let cats = string_list(arguments, "categories");
                let mut seen = HashSet::new();
                for &cat in &cats {
                    if cat.trim().is_empty() || cat.chars().any(char::is_control) {
                        return Err(refused(format!(
                            "each category in `categories` of `{BUILD_FEATURES}` must be non-empty \
                             with no control characters: {cat:?}"
                        )));
                    }
                    if !seen.insert(cat.to_lowercase()) {
                        return Err(refused(format!(
                            "the category `{cat}` appears twice in `categories` of `{BUILD_FEATURES}`, in any case"
                        )));
                    }
                }
                if let Some(prefix) = arguments.get("prefix").and_then(serde_json::Value::as_str)
                    && (prefix.is_empty() || prefix.chars().any(char::is_control))
                {
                    return Err(refused(format!(
                        "`prefix` of `{BUILD_FEATURES}` cannot be empty or hold a control character"
                    )));
                }
            } else {
                for key in ["categories", "prefix"] {
                    if arguments.contains_key(key) {
                        return Err(refused(format!(
                            "`{key}` of `{BUILD_FEATURES}` is only used with `one_hot` encoding, not `frequency`"
                        )));
                    }
                }
            }
        }
        "lag_roll" => {
            require("columns")?;
            require("order_by")?;
            forbid(&[
                "column",
                "scaler",
                "suffix",
                "encoding",
                "categories",
                "prefix",
                "into",
                "weight_scheme",
                "buckets",
                "bin_strategy",
            ])?;
            let cols = string_list(arguments, "columns");
            check_no_duplicate_columns(BUILD_FEATURES, "columns", &cols)?;
            let lags = int_list(arguments, "lags");
            let windows = int_list(arguments, "windows");
            if lags.is_empty() && windows.is_empty() {
                return Err(refused(format!(
                    "`{BUILD_FEATURES}` with `mode` `lag_roll` needs at least one of `lags` or `windows`"
                )));
            }
            let mut seen_lags = HashSet::new();
            for &l in &lags {
                if l < 1 {
                    return Err(refused(format!(
                        "each item of `lags` in `{BUILD_FEATURES}` must be at least 1, not {l}"
                    )));
                }
                if !seen_lags.insert(l) {
                    return Err(refused(format!(
                        "`lags` of `{BUILD_FEATURES}` names lag {l} more than once"
                    )));
                }
            }
            let mut seen_windows = HashSet::new();
            for &w in &windows {
                if w < 1 {
                    return Err(refused(format!(
                        "each item of `windows` in `{BUILD_FEATURES}` must be at least 1, not {w}"
                    )));
                }
                if !seen_windows.insert(w) {
                    return Err(refused(format!(
                        "`windows` of `{BUILD_FEATURES}` names window {w} more than once"
                    )));
                }
            }
            if let Some(order_by) = arguments
                .get("order_by")
                .and_then(serde_json::Value::as_str)
            {
                check_window_order_by(BUILD_FEATURES, "order_by", order_by)?;
            }
        }
        "weight_rows" => {
            require("column")?;
            forbid(&[
                "columns",
                "scaler",
                "suffix",
                "encoding",
                "categories",
                "prefix",
                "partition_by",
                "order_by",
                "lags",
                "windows",
                "buckets",
                "bin_strategy",
            ])?;
        }
        "bin" => {
            require("column")?;
            require("buckets")?;
            forbid(&[
                "columns",
                "scaler",
                "suffix",
                "encoding",
                "categories",
                "prefix",
                "order_by",
                "lags",
                "windows",
                "weight_scheme",
            ])?;
        }
        _ => {}
    }

    if let Some(partition_by) = arguments
        .get("partition_by")
        .and_then(serde_json::Value::as_str)
    {
        check_partition_by(BUILD_FEATURES, "partition_by", partition_by)?;
    }

    Ok(())
}

// ---------------------------------------------------------------- walk-graph

fn walk_graph_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "mode": {
                "type": "string",
                "enum": GRAPH_MODES,
                "default": GRAPH_MODES[0],
                "description": "Graph analysis: `reachability` (nodes reachable from `start` with hop depth and path), `hierarchy_paths` (root-to-node ancestor paths), `closure` (transitive ancestor-descendant pairs with distance), `rollup` (totals rolled up a parent-child hierarchy), or `degree` (in/out/total degree per node).",
            },
            "source_column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Edge source node column, required in `reachability` and `degree` modes.",
            },
            "target_column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Edge target node column, required in `reachability` and `degree` modes. Must differ from `source_column`.",
            },
            "start": {
                "type": "string",
                "x-kind": "expression",
                "description": "SQL literal or expression for the starting node in `reachability` mode (such as `'a'` or `1`). Refused in other modes.",
            },
            "directed": {
                "type": "boolean",
                "default": true,
                "description": "Whether edges are followed in one direction (`true`) or both (`false`) in `reachability` mode.",
            },
            "id_column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Node identifier column, required in `hierarchy_paths`, `closure`, and `rollup` modes.",
            },
            "parent_column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Parent node identifier column (`NULL` at roots), required in `hierarchy_paths`, `closure`, and `rollup` modes. Must differ from `id_column`.",
            },
            "label_column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Optional display label column joined into paths in `hierarchy_paths` mode (defaults to `id_column`, and falls back to `id_column` for any row whose label is `NULL`).",
            },
            "separator": {
                "type": "string",
                "default": " > ",
                "description": "Path delimiter between ancestor labels in `hierarchy_paths` mode.",
            },
            "value_column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Numeric column summed across each node and all its descendants in `rollup` mode.",
            },
            "max_depth": {
                "type": "integer",
                "minimum": 1,
                "maximum": 1000,
                "default": 50,
                "description": "Maximum recursive hop depth in `reachability`, `hierarchy_paths`, `closure`, and `rollup` modes. Refused in `degree` mode.",
            },
        },
    })
}

fn walk_graph_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let mode = recording
        .arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(GRAPH_MODES[0]);
    let max_depth = recording
        .arguments
        .get("max_depth")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(50);

    match mode {
        "hierarchy_paths" => {
            let id_col = recording.column("id_column");
            let parent_col = recording.column("parent_column");
            let label_col = recording
                .arguments
                .get("label_column")
                .and_then(serde_json::Value::as_str)
                .map_or_else(|| id_col.clone(), column_ident);
            let sep = sql_string(
                recording
                    .arguments
                    .get("separator")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(" > "),
            );
            format!(
                "CREATE OR REPLACE TABLE {table} AS\n\
                 WITH RECURSIVE __arc_nodes AS MATERIALIZED (\n\
                   SELECT {id_col} AS __arc_id,\n\
                          {parent_col} AS __arc_parent,\n\
                          coalesce(CAST({label_col} AS VARCHAR), CAST({id_col} AS VARCHAR)) AS __arc_lbl\n\
                   FROM {from}\n\
                   WHERE {id_col} IS NOT NULL\n\
                 ),\n\
                      __arc_walk(__arc_id, __arc_depth, __arc_path, __arc_seen) AS (\n\
                   SELECT __arc_id, 0, __arc_lbl, [__arc_id]\n\
                   FROM __arc_nodes\n\
                   WHERE __arc_parent IS NULL\n\
                   UNION ALL\n\
                   SELECT n.__arc_id,\n\
                          w.__arc_depth + 1,\n\
                          w.__arc_path || {sep} || n.__arc_lbl,\n\
                          list_append(w.__arc_seen, n.__arc_id)\n\
                   FROM __arc_walk w\n\
                   JOIN __arc_nodes n ON n.__arc_parent = w.__arc_id\n\
                   WHERE w.__arc_depth < {max_depth} AND NOT list_contains(w.__arc_seen, n.__arc_id)\n\
                 )\n\
                 SELECT __arc_id AS id, __arc_depth AS depth, __arc_path AS path\n\
                 FROM __arc_walk\n\
                 ORDER BY depth ASC, id ASC;\n"
            )
        }
        "closure" => {
            let id_col = recording.column("id_column");
            let parent_col = recording.column("parent_column");
            format!(
                "CREATE OR REPLACE TABLE {table} AS\n\
                 WITH RECURSIVE __arc_nodes AS MATERIALIZED (\n\
                   SELECT {id_col} AS __arc_id, {parent_col} AS __arc_parent\n\
                   FROM {from}\n\
                   WHERE {id_col} IS NOT NULL\n\
                 ),\n\
                      __arc_rooted(__arc_id, __arc_depth, __arc_seen) AS (\n\
                   SELECT __arc_id, 0, [__arc_id]\n\
                   FROM __arc_nodes\n\
                   WHERE __arc_parent IS NULL\n\
                   UNION ALL\n\
                   SELECT n.__arc_id, r.__arc_depth + 1, list_append(r.__arc_seen, n.__arc_id)\n\
                   FROM __arc_rooted r\n\
                   JOIN __arc_nodes n ON n.__arc_parent = r.__arc_id\n\
                   WHERE r.__arc_depth < {max_depth} AND NOT list_contains(r.__arc_seen, n.__arc_id)\n\
                 ),\n\
                      __arc_up(__arc_desc, __arc_anc, __arc_dist, __arc_seen) AS (\n\
                   SELECT DISTINCT __arc_id, __arc_id, 0, [__arc_id]\n\
                   FROM __arc_rooted\n\
                   UNION ALL\n\
                   SELECT u.__arc_desc,\n\
                          n.__arc_parent,\n\
                          u.__arc_dist + 1,\n\
                          list_append(u.__arc_seen, n.__arc_parent)\n\
                   FROM __arc_up u\n\
                   JOIN __arc_nodes n ON n.__arc_id = u.__arc_anc\n\
                   WHERE n.__arc_parent IS NOT NULL\n\
                     AND u.__arc_dist < {max_depth}\n\
                     AND NOT list_contains(u.__arc_seen, n.__arc_parent)\n\
                 )\n\
                 SELECT __arc_anc AS ancestor, __arc_desc AS descendant, __arc_dist AS distance\n\
                 FROM __arc_up\n\
                 ORDER BY ancestor ASC, distance ASC, descendant ASC;\n"
            )
        }
        "rollup" => {
            let id_col = recording.column("id_column");
            let parent_col = recording.column("parent_column");
            let val_col = recording.column("value_column");
            format!(
                "CREATE OR REPLACE TABLE {table} AS\n\
                 WITH RECURSIVE __arc_nodes AS MATERIALIZED (\n\
                   SELECT {id_col} AS __arc_id,\n\
                          {parent_col} AS __arc_parent,\n\
                          {val_col} AS __arc_val\n\
                   FROM {from}\n\
                   WHERE {id_col} IS NOT NULL\n\
                 ),\n\
                      __arc_rooted(__arc_id, __arc_depth, __arc_seen) AS (\n\
                   SELECT __arc_id, 0, [__arc_id]\n\
                   FROM __arc_nodes\n\
                   WHERE __arc_parent IS NULL\n\
                   UNION ALL\n\
                   SELECT n.__arc_id, r.__arc_depth + 1, list_append(r.__arc_seen, n.__arc_id)\n\
                   FROM __arc_rooted r\n\
                   JOIN __arc_nodes n ON n.__arc_parent = r.__arc_id\n\
                   WHERE r.__arc_depth < {max_depth} AND NOT list_contains(r.__arc_seen, n.__arc_id)\n\
                 ),\n\
                      __arc_up(__arc_desc, __arc_anc, __arc_dist, __arc_seen) AS (\n\
                   SELECT DISTINCT __arc_id, __arc_id, 0, [__arc_id]\n\
                   FROM __arc_rooted\n\
                   UNION ALL\n\
                   SELECT u.__arc_desc,\n\
                          n.__arc_parent,\n\
                          u.__arc_dist + 1,\n\
                          list_append(u.__arc_seen, n.__arc_parent)\n\
                   FROM __arc_up u\n\
                   JOIN __arc_nodes n ON n.__arc_id = u.__arc_anc\n\
                   WHERE n.__arc_parent IS NOT NULL\n\
                     AND u.__arc_dist < {max_depth}\n\
                     AND NOT list_contains(u.__arc_seen, n.__arc_parent)\n\
                 )\n\
                 SELECT u.__arc_anc AS id,\n\
                        sum(n.__arc_val) AS total,\n\
                        count(*) - 1 AS descendants\n\
                 FROM __arc_up u\n\
                 JOIN __arc_nodes n ON n.__arc_id = u.__arc_desc\n\
                 GROUP BY u.__arc_anc\n\
                 ORDER BY id ASC;\n"
            )
        }
        "degree" => {
            let src_col = recording.column("source_column");
            let dst_col = recording.column("target_column");
            format!(
                "CREATE OR REPLACE TABLE {table} AS\n\
                 WITH __arc_edges AS MATERIALIZED (\n\
                   SELECT {src_col} AS __arc_src, {dst_col} AS __arc_dst\n\
                   FROM {from}\n\
                   WHERE {src_col} IS NOT NULL AND {dst_col} IS NOT NULL\n\
                 ),\n\
                      __arc_nodes AS (\n\
                   SELECT __arc_src AS __arc_node FROM __arc_edges\n\
                   UNION\n\
                   SELECT __arc_dst AS __arc_node FROM __arc_edges\n\
                 ),\n\
                      __arc_out AS (\n\
                   SELECT __arc_src AS __arc_node, count(*) AS out_degree\n\
                   FROM __arc_edges\n\
                   GROUP BY __arc_src\n\
                 ),\n\
                      __arc_in AS (\n\
                   SELECT __arc_dst AS __arc_node, count(*) AS in_degree\n\
                   FROM __arc_edges\n\
                   GROUP BY __arc_dst\n\
                 )\n\
                 SELECT n.__arc_node AS node,\n\
                        coalesce(i.in_degree, 0) AS in_degree,\n\
                        coalesce(o.out_degree, 0) AS out_degree,\n\
                        coalesce(i.in_degree, 0) + coalesce(o.out_degree, 0) AS total_degree\n\
                 FROM __arc_nodes n\n\
                 LEFT JOIN __arc_in i ON i.__arc_node = n.__arc_node\n\
                 LEFT JOIN __arc_out o ON o.__arc_node = n.__arc_node\n\
                 ORDER BY total_degree DESC, node ASC;\n"
            )
        }
        _ => {
            let src_col = recording.column("source_column");
            let dst_col = recording.column("target_column");
            let start = recording.text("start");
            let directed = recording
                .arguments
                .get("directed")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true);
            let edges_sql = if directed {
                format!(
                    "SELECT {src_col} AS __arc_src, {dst_col} AS __arc_dst\n\
                     FROM {from}\n\
                     WHERE {src_col} IS NOT NULL AND {dst_col} IS NOT NULL"
                )
            } else {
                format!(
                    "SELECT {src_col} AS __arc_src, {dst_col} AS __arc_dst\n\
                     FROM {from}\n\
                     WHERE {src_col} IS NOT NULL AND {dst_col} IS NOT NULL\n\
                     UNION ALL\n\
                     SELECT {dst_col} AS __arc_src, {src_col} AS __arc_dst\n\
                     FROM {from}\n\
                     WHERE {src_col} IS NOT NULL AND {dst_col} IS NOT NULL"
                )
            };
            format!(
                "CREATE OR REPLACE TABLE {table} AS\n\
                 WITH RECURSIVE __arc_edges AS MATERIALIZED (\n\
                   {edges_sql}\n\
                 ),\n\
                      __arc_start AS (\n\
                   SELECT __arc_src AS __arc_node FROM __arc_edges WHERE __arc_src = ({start}\n)\n\
                   UNION\n\
                   SELECT __arc_dst AS __arc_node FROM __arc_edges WHERE __arc_dst = ({start}\n)\n\
                 ),\n\
                      __arc_walk(__arc_node, __arc_depth, __arc_path) USING KEY (__arc_node) AS (\n\
                   SELECT __arc_node, 0, [__arc_node] FROM __arc_start\n\
                   UNION\n\
                   SELECT e.__arc_dst,\n\
                          w.__arc_depth + 1,\n\
                          list_append(w.__arc_path, e.__arc_dst)\n\
                   FROM __arc_walk w\n\
                   JOIN __arc_edges e ON e.__arc_src = w.__arc_node\n\
                   LEFT JOIN recurring.__arc_walk __arc_seen ON __arc_seen.__arc_node = e.__arc_dst\n\
                   WHERE __arc_seen.__arc_node IS NULL AND w.__arc_depth < {max_depth}\n\
                   QUALIFY row_number() OVER (PARTITION BY e.__arc_dst ORDER BY w.__arc_path ASC) = 1\n\
                 )\n\
                 SELECT __arc_node AS node, __arc_depth AS depth, __arc_path AS path\n\
                 FROM __arc_walk\n\
                 ORDER BY depth ASC, node ASC;\n"
            )
        }
    }
}

fn walk_graph_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let mode = arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(GRAPH_MODES[0]);
    let forbid = |keys: &[&str]| -> Result<()> {
        for &key in keys {
            if arguments.contains_key(key) {
                return Err(refused(format!(
                    "the argument `{key}` of `{WALK_GRAPH}` is not used when `mode` is `{mode}`"
                )));
            }
        }
        Ok(())
    };
    let require = |key: &str| -> Result<()> {
        if !arguments.contains_key(key) {
            return Err(refused(format!(
                "`{WALK_GRAPH}` with `mode` `{mode}` needs the argument `{key}`"
            )));
        }
        Ok(())
    };

    match mode {
        "reachability" => {
            require("source_column")?;
            require("target_column")?;
            require("start")?;
            forbid(&[
                "id_column",
                "parent_column",
                "label_column",
                "separator",
                "value_column",
            ])?;
            let src = arguments["source_column"].as_str().unwrap_or_default();
            let dst = arguments["target_column"].as_str().unwrap_or_default();
            check_disjoint_columns(WALK_GRAPH, "source_column", &[src], "target_column", &[dst])?;
        }
        "hierarchy_paths" => {
            require("id_column")?;
            require("parent_column")?;
            forbid(&[
                "source_column",
                "target_column",
                "start",
                "directed",
                "value_column",
            ])?;
            let id = arguments["id_column"].as_str().unwrap_or_default();
            let parent = arguments["parent_column"].as_str().unwrap_or_default();
            check_disjoint_columns(WALK_GRAPH, "id_column", &[id], "parent_column", &[parent])?;
        }
        "closure" => {
            require("id_column")?;
            require("parent_column")?;
            forbid(&[
                "source_column",
                "target_column",
                "start",
                "directed",
                "label_column",
                "separator",
                "value_column",
            ])?;
            let id = arguments["id_column"].as_str().unwrap_or_default();
            let parent = arguments["parent_column"].as_str().unwrap_or_default();
            check_disjoint_columns(WALK_GRAPH, "id_column", &[id], "parent_column", &[parent])?;
        }
        "rollup" => {
            require("id_column")?;
            require("parent_column")?;
            require("value_column")?;
            forbid(&[
                "source_column",
                "target_column",
                "start",
                "directed",
                "label_column",
                "separator",
            ])?;
            let id = arguments["id_column"].as_str().unwrap_or_default();
            let parent = arguments["parent_column"].as_str().unwrap_or_default();
            let val = arguments["value_column"].as_str().unwrap_or_default();
            check_disjoint_columns(WALK_GRAPH, "id_column", &[id], "parent_column", &[parent])?;
            check_disjoint_columns(WALK_GRAPH, "id_column", &[id], "value_column", &[val])?;
            check_disjoint_columns(
                WALK_GRAPH,
                "parent_column",
                &[parent],
                "value_column",
                &[val],
            )?;
        }
        "degree" => {
            require("source_column")?;
            require("target_column")?;
            forbid(&[
                "start",
                "directed",
                "id_column",
                "parent_column",
                "label_column",
                "separator",
                "value_column",
                "max_depth",
            ])?;
            let src = arguments["source_column"].as_str().unwrap_or_default();
            let dst = arguments["target_column"].as_str().unwrap_or_default();
            check_disjoint_columns(WALK_GRAPH, "source_column", &[src], "target_column", &[dst])?;
        }
        _ => {}
    }

    Ok(())
}

// ------------------------------------------------------------ fit-regression

fn fit_regression_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "target_column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Dependent numeric variable (`y`).",
            },
            "predictor_column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Independent numeric variable (`x`). Must differ from `target_column`.",
            },
            "group_by": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "Optional grouping columns to fit a separate linear regression per group.",
            },
            "output": {
                "type": "string",
                "enum": REGRESSION_OUTPUTS,
                "default": REGRESSION_OUTPUTS[0],
                "description": "`summary` returns fit statistics (`n`, `slope`, `intercept`, `r2`, `correlation`, `avg_x`, `avg_y`, `std_err`); `predict` keeps all rows of `table` and appends `predicted_column` (and optional `residual_column`).",
            },
            "predicted_column": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "default": "predicted",
                "description": "Name of the predicted value column appended in `predict` mode. Refused in `summary` mode.",
            },
            "residual_column": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "description": "Optional residual (`y - predicted`) column appended in `predict` mode. Refused in `summary` mode.",
            },
        },
        "required": ["target_column", "predictor_column"],
    })
}

fn fit_regression_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let y_col = recording.column("target_column");
    let x_col = recording.column("predictor_column");
    let y = format!("CAST({y_col} AS DOUBLE)");
    let x = format!("CAST({x_col} AS DOUBLE)");
    let group_cols = string_list(recording.arguments, "group_by");
    let group_idents: Vec<String> = group_cols.iter().map(|c| column_ident(c)).collect();
    let output = recording
        .arguments
        .get("output")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(REGRESSION_OUTPUTS[0]);

    if output == "predict" {
        let pred_col = recording
            .arguments
            .get("predicted_column")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("predicted");
        let resid_col = recording
            .arguments
            .get("residual_column")
            .and_then(serde_json::Value::as_str);
        let pred_expr = format!(
            "__arc_fit.__arc_intercept + __arc_fit.__arc_slope * CAST(__arc_t.{x_col} AS DOUBLE)"
        );
        let (resid_select, resid_rename) = match resid_col {
            Some(rc) => (
                format!(",\n       CAST(__arc_t.{y_col} AS DOUBLE) - ({pred_expr}) AS __arc_resid"),
                format!(
                    "ALTER TABLE {table} RENAME COLUMN __arc_resid TO {};\n",
                    column_ident(rc)
                ),
            ),
            None => (String::new(), String::new()),
        };

        if group_idents.is_empty() {
            format!(
                "BEGIN TRANSACTION;\n\
                 CREATE OR REPLACE TABLE {table} AS\n\
                 WITH __arc_fit AS (\n\
                   SELECT regr_slope({y}, {x}) AS __arc_slope,\n\
                          regr_intercept({y}, {x}) AS __arc_intercept\n\
                   FROM {from}\n\
                 )\n\
                 SELECT __arc_t.*,\n\
                        {pred_expr} AS __arc_pred{resid_select}\n\
                 FROM {from} __arc_t\n\
                 CROSS JOIN __arc_fit;\n\
                 ALTER TABLE {table} RENAME COLUMN __arc_pred TO {};\n\
                 {resid_rename}\
                 COMMIT;\n",
                column_ident(pred_col),
            )
        } else {
            let g_fit_select: String = group_idents
                .iter()
                .enumerate()
                .map(|(i, c)| format!("{c} AS __arc_g{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let g_fit_group: String = (0..group_idents.len())
                .map(|i| format!("__arc_g{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let g_join: String = group_idents
                .iter()
                .enumerate()
                .map(|(i, c)| format!("__arc_t.{c} IS NOT DISTINCT FROM __arc_fit.__arc_g{i}"))
                .collect::<Vec<_>>()
                .join(" AND ");
            format!(
                "BEGIN TRANSACTION;\n\
                 CREATE OR REPLACE TABLE {table} AS\n\
                 WITH __arc_fit AS (\n\
                   SELECT {g_fit_select},\n\
                          regr_slope({y}, {x}) AS __arc_slope,\n\
                          regr_intercept({y}, {x}) AS __arc_intercept\n\
                   FROM {from}\n\
                   GROUP BY {g_fit_group}\n\
                 )\n\
                 SELECT __arc_t.*,\n\
                        {pred_expr} AS __arc_pred{resid_select}\n\
                 FROM {from} __arc_t\n\
                 LEFT JOIN __arc_fit ON {g_join};\n\
                 ALTER TABLE {table} RENAME COLUMN __arc_pred TO {};\n\
                 {resid_rename}\
                 COMMIT;\n",
                column_ident(pred_col),
            )
        }
    } else {
        let (g_select, g_tail) = if group_idents.is_empty() {
            (String::new(), String::new())
        } else {
            let list = group_idents.join(", ");
            (
                format!("{list}, "),
                format!("\nGROUP BY {list}\nORDER BY {list}"),
            )
        };
        format!(
            "CREATE OR REPLACE TABLE {table} AS\n\
             SELECT {g_select}regr_count({y}, {x}) AS n,\n\
                    regr_slope({y}, {x}) AS slope,\n\
                    regr_intercept({y}, {x}) AS intercept,\n\
                    regr_r2({y}, {x}) AS r2,\n\
                    corr({y}, {x}) AS correlation,\n\
                    regr_avgx({y}, {x}) AS avg_x,\n\
                    regr_avgy({y}, {x}) AS avg_y,\n\
                    sqrt(greatest(regr_syy({y}, {x}) - regr_slope({y}, {x}) * regr_sxy({y}, {x}), 0.0) / nullif(regr_count({y}, {x})::DOUBLE - 2.0, 0.0)) AS std_err\n\
             FROM {from}{g_tail};\n"
        )
    }
}

fn fit_regression_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let target = arguments
        .get("target_column")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let predictor = arguments
        .get("predictor_column")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    check_disjoint_columns(
        FIT_REGRESSION,
        "target_column",
        &[target],
        "predictor_column",
        &[predictor],
    )?;

    let output = arguments
        .get("output")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(REGRESSION_OUTPUTS[0]);
    if output != "predict" {
        for key in ["predicted_column", "residual_column"] {
            if arguments.contains_key(key) {
                return Err(refused(format!(
                    "`{key}` of `{FIT_REGRESSION}` is only used when `output` is `predict`, not `{output}`"
                )));
            }
        }
    } else if let Some(resid) = arguments
        .get("residual_column")
        .and_then(serde_json::Value::as_str)
    {
        let pred = arguments
            .get("predicted_column")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("predicted");
        if pred.eq_ignore_ascii_case(resid) {
            return Err(refused(format!(
                "`predicted_column` and `residual_column` of `{FIT_REGRESSION}` cannot name the same column `{resid}`"
            )));
        }
    }

    let group_by = string_list(arguments, "group_by");
    if !group_by.is_empty() {
        check_no_duplicate_columns(FIT_REGRESSION, "group_by", &group_by)?;
        check_disjoint_columns(
            FIT_REGRESSION,
            "target_column",
            &[target],
            "group_by",
            &group_by,
        )?;
        check_disjoint_columns(
            FIT_REGRESSION,
            "predictor_column",
            &[predictor],
            "group_by",
            &group_by,
        )?;
        if output == "summary" {
            check_no_reserved_output_collision(
                FIT_REGRESSION,
                "group_by",
                &group_by,
                &[
                    "n",
                    "slope",
                    "intercept",
                    "r2",
                    "correlation",
                    "avg_x",
                    "avg_y",
                    "std_err",
                ],
            )?;
        }
    }
    Ok(())
}

// ------------------------------------------------------- classify-neighbours

fn classify_neighbours_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "features": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "Numeric feature columns on `table` used to measure distance to training rows.",
            },
            "train_features": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["train"] },
                "minItems": 1,
                "description": "Numeric feature columns on `train`, matching `features` in length and order. Defaults to `features`.",
            },
            "label_column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["train"],
                "description": "Target label column (for `classify`) or numeric target column (for `regress`) on `train`.",
            },
            "k": {
                "type": "integer",
                "minimum": 1,
                "default": 5,
                "description": "Number of nearest neighbours used to predict each query row.",
            },
            "task": {
                "type": "string",
                "enum": KNN_TASKS,
                "default": KNN_TASKS[0],
                "description": "`classify` predicts the majority (or distance-weighted) label; `regress` predicts the mean (or distance-weighted mean) numeric target.",
            },
            "metric": {
                "type": "string",
                "enum": KNN_METRICS,
                "default": KNN_METRICS[0],
                "description": "Distance function: `euclidean` (`list_distance`) or `cosine_distance` (`list_cosine_distance`).",
            },
            "weights": {
                "type": "string",
                "enum": KNN_WEIGHTS,
                "default": KNN_WEIGHTS[0],
                "description": "Neighbour weighting: `uniform` (equal votes) or `distance` (inverse-distance weighted).",
            },
            "standardise": {
                "type": "boolean",
                "default": false,
                "description": "When `true`, z-score standardises each feature using the training table's mean and sample standard deviation before measuring distance.",
            },
            "prediction_column": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "default": "predicted",
                "description": "Name of the predicted column appended to every row of `table`.",
            },
        },
        "required": ["features", "label_column"],
    })
}

fn classify_neighbours_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let train = from_ident(recording.reads.one("train"));
    let features = string_list(recording.arguments, "features");
    let train_features_owned = string_list(recording.arguments, "train_features");
    let train_features: &[&str] = if train_features_owned.is_empty() {
        &features
    } else {
        &train_features_owned
    };
    let label_col = recording.column("label_column");
    let k = recording
        .arguments
        .get("k")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(5);
    let task = recording
        .arguments
        .get("task")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(KNN_TASKS[0]);
    let metric = recording
        .arguments
        .get("metric")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(KNN_METRICS[0]);
    let weights = recording
        .arguments
        .get("weights")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(KNN_WEIGHTS[0]);
    let standardise = recording
        .arguments
        .get("standardise")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let pred_col = recording
        .arguments
        .get("prediction_column")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("predicted");

    let dist_fn = if metric == "cosine_distance" {
        "list_cosine_distance"
    } else {
        "list_distance"
    };

    let q_filter: String = features
        .iter()
        .map(|c| format!("{} IS NOT NULL", column_ident(c)))
        .collect::<Vec<_>>()
        .join(" AND ");
    let mut t_filters: Vec<String> = train_features
        .iter()
        .map(|c| format!("{} IS NOT NULL", column_ident(c)))
        .collect();
    t_filters.push(format!("{label_col} IS NOT NULL"));
    let t_filter = t_filters.join(" AND ");

    let (scale_cte, q_vec, t_vec, q_scale_join, t_scale_join) = if standardise {
        let mut stats = Vec::with_capacity(train_features.len() * 2);
        let mut q_items = Vec::with_capacity(features.len());
        let mut t_items = Vec::with_capacity(train_features.len());
        for (i, (&qf, &tf)) in features.iter().zip(train_features.iter()).enumerate() {
            let qi = column_ident(qf);
            let ti = column_ident(tf);
            stats.push(format!("avg(CAST({ti} AS DOUBLE)) AS __arc_mu_{i}"));
            stats.push(format!(
                "coalesce(nullif(stddev_samp(CAST({ti} AS DOUBLE)), 0.0), 1.0) AS __arc_sd_{i}"
            ));
            q_items.push(format!(
                "(CAST(__arc_q_all.{qi} AS DOUBLE) - __arc_sc.__arc_mu_{i}) / __arc_sc.__arc_sd_{i}"
            ));
            t_items.push(format!(
                "(CAST(__arc_t_raw.{ti} AS DOUBLE) - __arc_sc.__arc_mu_{i}) / __arc_sc.__arc_sd_{i}"
            ));
        }
        (
            format!(
                ",\n     __arc_sc AS (\n\
                   SELECT {}\n\
                   FROM {train}\n\
                   WHERE {t_filter}\n\
                 )",
                stats.join(",\n          "),
            ),
            format!("[{}]", q_items.join(", ")),
            format!("[{}]", t_items.join(", ")),
            "\n     CROSS JOIN __arc_sc",
            "\n     CROSS JOIN __arc_sc",
        )
    } else {
        let q_items: Vec<String> = features
            .iter()
            .map(|c| format!("CAST({} AS DOUBLE)", column_ident(c)))
            .collect();
        let t_items: Vec<String> = train_features
            .iter()
            .map(|c| format!("CAST({} AS DOUBLE)", column_ident(c)))
            .collect();
        (
            String::new(),
            format!("[{}]", q_items.join(", ")),
            format!("[{}]", t_items.join(", ")),
            "",
            "",
        )
    };

    let preds_cte = match (task, weights) {
        ("regress", "distance") => "\
              __arc_preds AS (\n\
           SELECT __arc_rn,\n\
                  sum(CAST(__arc_lbl AS DOUBLE) / (__arc_dist + 1e-12)) / sum(1.0 / (__arc_dist + 1e-12)) AS __arc_pred\n\
           FROM __arc_topk\n\
           GROUP BY __arc_rn\n\
         )"
        .to_string(),
        ("regress", _) => "\
              __arc_preds AS (\n\
           SELECT __arc_rn,\n\
                  avg(CAST(__arc_lbl AS DOUBLE)) AS __arc_pred\n\
           FROM __arc_topk\n\
           GROUP BY __arc_rn\n\
         )"
        .to_string(),
        (_, "distance") => "\
              __arc_preds AS (\n\
           SELECT __arc_rn, __arc_lbl AS __arc_pred\n\
           FROM __arc_topk\n\
           GROUP BY __arc_rn, __arc_lbl\n\
           QUALIFY row_number() OVER (\n\
             PARTITION BY __arc_rn\n\
             ORDER BY sum(1.0 / (__arc_dist + 1e-12)) DESC, __arc_lbl ASC\n\
           ) = 1\n\
         )"
        .to_string(),
        _ => "\
              __arc_preds AS (\n\
           SELECT __arc_rn, __arc_lbl AS __arc_pred\n\
           FROM __arc_topk\n\
           GROUP BY __arc_rn, __arc_lbl\n\
           QUALIFY row_number() OVER (\n\
             PARTITION BY __arc_rn\n\
             ORDER BY count(*) DESC, sum(__arc_dist) ASC, __arc_lbl ASC\n\
           ) = 1\n\
         )"
        .to_string(),
    };

    let guard = refuse_working_columns(CLASSIFY_NEIGHBOURS, &[(recording.on, &["__arc_rn"])]);
    format!(
        "BEGIN TRANSACTION;\n\
         {guard}CREATE OR REPLACE TABLE {table} AS\n\
         WITH __arc_q_all AS MATERIALIZED (\n\
           SELECT *, row_number() OVER () AS __arc_rn\n\
           FROM {from}\n\
         ){scale_cte},\n\
              __arc_q AS (\n\
           SELECT __arc_q_all.__arc_rn, {q_vec} AS __arc_vec\n\
           FROM __arc_q_all{q_scale_join}\n\
           WHERE {q_filter}\n\
         ),\n\
              __arc_t AS (\n\
           SELECT row_number() OVER () AS __arc_trn,\n\
                  __arc_t_raw.{label_col} AS __arc_lbl,\n\
                  {t_vec} AS __arc_vec\n\
           FROM {train} __arc_t_raw{t_scale_join}\n\
           WHERE {t_filter}\n\
         ),\n\
              __arc_dists AS (\n\
           SELECT q.__arc_rn,\n\
                  t.__arc_trn,\n\
                  t.__arc_lbl,\n\
                  {dist_fn}(q.__arc_vec, t.__arc_vec) AS __arc_dist\n\
           FROM __arc_q q\n\
           CROSS JOIN __arc_t t\n\
         ),\n\
              __arc_topk AS (\n\
           SELECT __arc_rn, __arc_lbl, __arc_dist\n\
           FROM __arc_dists\n\
           WHERE __arc_dist IS NOT NULL AND NOT isnan(__arc_dist)\n\
           QUALIFY row_number() OVER (\n\
             PARTITION BY __arc_rn\n\
             ORDER BY __arc_dist ASC, __arc_trn ASC\n\
           ) <= {k}\n\
         ),\n\
         {preds_cte}\n\
         SELECT __arc_q_all.* EXCLUDE (__arc_rn), __arc_preds.__arc_pred\n\
         FROM __arc_q_all\n\
         LEFT JOIN __arc_preds USING (__arc_rn)\n\
         ORDER BY __arc_q_all.__arc_rn;\n\
         ALTER TABLE {table} RENAME COLUMN __arc_pred TO {};\n\
         COMMIT;\n",
        column_ident(pred_col),
    )
}

fn classify_neighbours_checks(
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let features = string_list(arguments, "features");
    check_no_duplicate_columns(CLASSIFY_NEIGHBOURS, "features", &features)?;
    let train_features = string_list(arguments, "train_features");
    if !train_features.is_empty() {
        check_no_duplicate_columns(CLASSIFY_NEIGHBOURS, "train_features", &train_features)?;
        if train_features.len() != features.len() {
            return Err(refused(format!(
                "`train_features` ({}) of `{CLASSIFY_NEIGHBOURS}` must have the same length as `features` ({})",
                train_features.len(),
                features.len()
            )));
        }
    }
    let label = arguments
        .get("label_column")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let effective_train_features = if train_features.is_empty() {
        &features
    } else {
        &train_features
    };
    let train_key = if train_features.is_empty() {
        "features"
    } else {
        "train_features"
    };
    check_disjoint_columns(
        CLASSIFY_NEIGHBOURS,
        train_key,
        effective_train_features,
        "label_column",
        &[label],
    )?;
    Ok(())
}

fn classify_neighbours_reads_checks(
    reads: &Reads,
    _arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let table = reads.one("table");
    let train = reads.one("train");
    if table.eq_ignore_ascii_case(train) {
        return Err(refused(format!(
            "`{CLASSIFY_NEIGHBOURS}` cannot read the same table `{table}` as both `table` and `train`"
        )));
    }
    Ok(())
}

// ----------------------------------------------------------- resample-series

fn resample_series_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "time_column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Date, timestamp, or ordered period column of the time series.",
            },
            "value_column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Numeric value column of the time series. Must differ from `time_column`.",
            },
            "mode": {
                "type": "string",
                "enum": SERIES_MODES,
                "default": SERIES_MODES[0],
                "description": "Time-series operation: `bucket` (aggregate into regular intervals), `fill_gaps` (keep all observed rows, insert missing spine periods on `generate_series`, and fill or interpolate), `difference` (diff, pct_change, cumsum, or rolling_avg), `decompose` (additive trend, seasonal, remainder), or `autocorrelation` (lagged ACF).",
            },
            "interval": {
                "type": "string",
                "description": "Positive DuckDB interval (such as `1 day`, `1 hour`, `15 minutes`), required in `bucket` and `fill_gaps` modes.",
            },
            "aggregate": {
                "type": "string",
                "enum": SERIES_AGGREGATES,
                "default": SERIES_AGGREGATES[0],
                "description": "Bucket aggregation function in `bucket` mode: `sum`, `avg`, `min`, `max`, `count`, `first`, or `last`.",
            },
            "fill": {
                "type": "string",
                "enum": SERIES_FILLS,
                "description": "Missing-period fill strategy: `none` (default in `bucket`, no spine), `null` (default in `fill_gaps`), `zero`, `ffill`, `bfill`, or `linear` interpolation.",
            },
            "inserted_column": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "description": "Optional boolean column added in `fill_gaps` mode marking rows inserted for missing periods.",
            },
            "transform": {
                "type": "string",
                "enum": SERIES_TRANSFORMS,
                "default": SERIES_TRANSFORMS[0],
                "description": "Pointwise series transform in `difference` mode: `diff`, `pct_change`, `cumsum`, or `rolling_avg`.",
            },
            "lag": {
                "type": "integer",
                "minimum": 1,
                "default": 1,
                "description": "Lag offset for `diff` and `pct_change` in `difference` mode.",
            },
            "window": {
                "type": "integer",
                "minimum": 2,
                "default": 3,
                "description": "Rolling window width (including the current period) for `rolling_avg` in `difference` mode.",
            },
            "into": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "default": "transformed",
                "description": "Name of the new transformed column appended in `difference` mode.",
            },
            "period": {
                "type": "integer",
                "minimum": 2,
                "description": "Seasonal period length (at least 2), required in `decompose` mode.",
            },
            "max_lag": {
                "type": "integer",
                "minimum": 1,
                "default": 10,
                "description": "Maximum lag computed (0 through `max_lag`) in `autocorrelation` mode.",
            },
            "group_by": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "Optional series identifier columns so each series is transformed independently.",
            },
        },
        "required": ["time_column", "value_column"],
    })
}

/// Emit SQL filling `__arc_val` on a regular spine table `__arc_joined`
/// (`[__arc_g0, ...], __arc_ts, __arc_val, __arc_inserted`) according to `fill`.
fn series_fill_sql(
    out_time_col: &str,
    out_val_col: &str,
    inserted_col: Option<&str>,
    group_idents: &[String],
    fill: &str,
) -> String {
    let g_out: String = group_idents
        .iter()
        .enumerate()
        .map(|(i, c)| format!("__arc_out.__arc_g{i} AS {c}, "))
        .collect();
    let g_part: String = if group_idents.is_empty() {
        String::new()
    } else {
        let list: Vec<String> = (0..group_idents.len())
            .map(|i| format!("__arc_g{i}"))
            .collect();
        format!("PARTITION BY {} ", list.join(", "))
    };
    let g_order: String = if group_idents.is_empty() {
        out_time_col.to_string()
    } else {
        format!("{}, {out_time_col}", group_idents.join(", "))
    };
    let ins_sel = match inserted_col {
        Some(ic) => format!(", __arc_out.__arc_inserted AS {}", column_ident(ic)),
        None => String::new(),
    };

    if fill == "linear" {
        let g_obs_sel: String = group_idents
            .iter()
            .enumerate()
            .map(|(i, _)| format!("__arc_g{i}, "))
            .collect();
        let g_p_join: String = (0..group_idents.len())
            .map(|i| format!("j.__arc_g{i} IS NOT DISTINCT FROM p.__arc_g{i} AND "))
            .collect();
        let g_n_join: String = (0..group_idents.len())
            .map(|i| format!("j.__arc_g{i} IS NOT DISTINCT FROM n.__arc_g{i} AND "))
            .collect();
        let g_out_sel: String = group_idents
            .iter()
            .enumerate()
            .map(|(i, _)| format!("j.__arc_g{i}, "))
            .collect();
        format!(
            ",\n     __arc_obs AS MATERIALIZED (\n\
               SELECT {g_obs_sel}__arc_ts, __arc_val\n\
               FROM __arc_joined\n\
               WHERE __arc_val IS NOT NULL\n\
             ),\n\
                  __arc_out AS (\n\
               SELECT {g_out_sel}j.__arc_ts,\n\
                      CASE WHEN j.__arc_val IS NOT NULL THEN j.__arc_val\n\
                           WHEN p.__arc_ts IS NULL OR n.__arc_ts IS NULL THEN coalesce(p.__arc_val, n.__arc_val)\n\
                           WHEN p.__arc_ts = n.__arc_ts THEN p.__arc_val\n\
                           ELSE p.__arc_val + (n.__arc_val - p.__arc_val) * epoch(j.__arc_ts - p.__arc_ts) / epoch(n.__arc_ts - p.__arc_ts)\n\
                      END AS __arc_filled,\n\
                      j.__arc_inserted\n\
               FROM __arc_joined j\n\
               ASOF LEFT JOIN __arc_obs p ON {g_p_join}j.__arc_ts >= p.__arc_ts\n\
               ASOF LEFT JOIN __arc_obs n ON {g_n_join}j.__arc_ts <= n.__arc_ts\n\
             )\n\
             SELECT {g_out}__arc_out.__arc_ts AS {out_time_col}, __arc_out.__arc_filled AS {out_val_col}{ins_sel}\n\
             FROM __arc_out\n\
             ORDER BY {g_order};\n"
        )
    } else {
        let filled_expr = match fill {
            "zero" => "coalesce(__arc_val, 0.0)".to_string(),
            "ffill" => format!(
                "last_value(__arc_val IGNORE NULLS) OVER ({g_part}ORDER BY __arc_ts ASC ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)"
            ),
            "bfill" => format!(
                "first_value(__arc_val IGNORE NULLS) OVER ({g_part}ORDER BY __arc_ts ASC ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING)"
            ),
            _ => "__arc_val".to_string(),
        };
        format!(
            ",\n     __arc_out AS (\n\
               SELECT *, {filled_expr} AS __arc_filled\n\
               FROM __arc_joined\n\
             )\n\
             SELECT {g_out}__arc_out.__arc_ts AS {out_time_col}, __arc_out.__arc_filled AS {out_val_col}{ins_sel}\n\
             FROM __arc_out\n\
             ORDER BY {g_order};\n"
        )
    }
}

fn resample_series_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let t_col = recording.column("time_column");
    let v_col = recording.column("value_column");
    let mode = recording
        .arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(SERIES_MODES[0]);
    let group_cols = string_list(recording.arguments, "group_by");
    let group_idents: Vec<String> = group_cols.iter().map(|c| column_ident(c)).collect();

    match mode {
        "bucket" => {
            let iv = sql_string(recording.text("interval"));
            let agg = recording
                .arguments
                .get("aggregate")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(SERIES_AGGREGATES[0]);
            let fill = recording
                .arguments
                .get("fill")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("none");
            let agg_expr = match agg {
                "avg" => format!("avg(CAST({v_col} AS DOUBLE))"),
                "min" => format!("min(CAST({v_col} AS DOUBLE))"),
                "max" => format!("max(CAST({v_col} AS DOUBLE))"),
                "count" => format!("count({v_col})::DOUBLE"),
                "first" => format!("arg_min(CAST({v_col} AS DOUBLE), {t_col})"),
                "last" => format!("arg_max(CAST({v_col} AS DOUBLE), {t_col})"),
                _ => format!("sum(CAST({v_col} AS DOUBLE))"),
            };
            if fill == "none" {
                let g_base: String = group_idents
                    .iter()
                    .enumerate()
                    .map(|(i, c)| format!("{c} AS __arc_g{i}, "))
                    .collect();
                let g_out: String = group_idents
                    .iter()
                    .enumerate()
                    .map(|(i, c)| format!("__arc_g{i} AS {c}, "))
                    .collect();
                let g_grp = if group_idents.is_empty() {
                    "__arc_ts".to_string()
                } else {
                    let aliases: Vec<String> = (0..group_idents.len())
                        .map(|i| format!("__arc_g{i}"))
                        .collect();
                    format!("{}, __arc_ts", aliases.join(", "))
                };
                let bkt_agg = match agg {
                    "avg" => "avg(CAST(__arc_v AS DOUBLE))",
                    "min" => "min(CAST(__arc_v AS DOUBLE))",
                    "max" => "max(CAST(__arc_v AS DOUBLE))",
                    "count" => "count(__arc_v)::DOUBLE",
                    "first" => "arg_min(CAST(__arc_v AS DOUBLE), __arc_t)",
                    "last" => "arg_max(CAST(__arc_v AS DOUBLE), __arc_t)",
                    _ => "sum(CAST(__arc_v AS DOUBLE))",
                };
                format!(
                    "CREATE OR REPLACE TABLE {table} AS\n\
                     WITH __arc_bkt AS (\n\
                       SELECT {g_base}time_bucket(CAST({iv} AS INTERVAL), CAST({t_col} AS TIMESTAMP)) AS __arc_ts,\n\
                              {v_col} AS __arc_v,\n\
                              {t_col} AS __arc_t\n\
                       FROM {from}\n\
                       WHERE {t_col} IS NOT NULL\n\
                     )\n\
                     SELECT {g_out}__arc_ts AS bucket,\n\
                            {bkt_agg} AS value\n\
                     FROM __arc_bkt\n\
                     GROUP BY {g_grp}\n\
                     ORDER BY {g_grp};\n"
                )
            } else {
                let g_base: String = group_idents
                    .iter()
                    .enumerate()
                    .map(|(i, c)| format!("{c} AS __arc_g{i}, "))
                    .collect();
                let g_aliases: String = (0..group_idents.len())
                    .map(|i| format!("__arc_g{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let g_bkt_grp = if group_idents.is_empty() {
                    "__arc_ts".to_string()
                } else {
                    format!("{g_aliases}, __arc_ts")
                };
                let (bounds_sel, bounds_grp, spine_sel, join_sel, join_on) = if group_idents
                    .is_empty()
                {
                    (
                        "min(__arc_ts) AS __arc_lo, max(__arc_ts) AS __arc_hi".to_string(),
                        String::new(),
                        format!(
                            "unnest(generate_series(__arc_lo, __arc_hi, CAST({iv} AS INTERVAL))) AS __arc_ts"
                        ),
                        "s.__arc_ts, b.__arc_val, b.__arc_ts IS NULL AS __arc_inserted".to_string(),
                        "s.__arc_ts = b.__arc_ts".to_string(),
                    )
                } else {
                    let s_cols: String = (0..group_idents.len())
                        .map(|i| format!("s.__arc_g{i}, "))
                        .collect();
                    let g_eq: String = (0..group_idents.len())
                        .map(|i| format!("s.__arc_g{i} IS NOT DISTINCT FROM b.__arc_g{i} AND "))
                        .collect();
                    (
                        format!(
                            "{g_aliases}, min(__arc_ts) AS __arc_lo, max(__arc_ts) AS __arc_hi"
                        ),
                        format!("\n       GROUP BY {g_aliases}"),
                        format!(
                            "{g_aliases}, unnest(generate_series(__arc_lo, __arc_hi, CAST({iv} AS INTERVAL))) AS __arc_ts"
                        ),
                        format!(
                            "{s_cols}s.__arc_ts, b.__arc_val, b.__arc_ts IS NULL AS __arc_inserted"
                        ),
                        format!("{g_eq}s.__arc_ts = b.__arc_ts"),
                    )
                };
                let fill_tail = series_fill_sql("bucket", "value", None, &group_idents, fill);
                format!(
                    "CREATE OR REPLACE TABLE {table} AS\n\
                     WITH __arc_bkt AS MATERIALIZED (\n\
                       SELECT {g_base}time_bucket(CAST({iv} AS INTERVAL), CAST({t_col} AS TIMESTAMP)) AS __arc_ts,\n\
                              {agg_expr} AS __arc_val\n\
                       FROM {from}\n\
                       WHERE {t_col} IS NOT NULL\n\
                       GROUP BY {g_bkt_grp}\n\
                     ),\n\
                          __arc_bounds AS (\n\
                       SELECT {bounds_sel}\n\
                       FROM __arc_bkt{bounds_grp}\n\
                     ),\n\
                          __arc_spine AS (\n\
                       SELECT {spine_sel}\n\
                       FROM __arc_bounds\n\
                       WHERE __arc_lo IS NOT NULL AND __arc_hi IS NOT NULL\n\
                     ),\n\
                          __arc_joined AS (\n\
                       SELECT {join_sel}\n\
                       FROM __arc_spine s\n\
                       LEFT JOIN __arc_bkt b ON {join_on}\n\
                     ){fill_tail}"
                )
            }
        }
        "fill_gaps" => {
            let iv = sql_string(recording.text("interval"));
            let fill = recording
                .arguments
                .get("fill")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("null");
            let inserted_col = recording
                .arguments
                .get("inserted_column")
                .and_then(serde_json::Value::as_str);
            let g_base: String = group_idents
                .iter()
                .enumerate()
                .map(|(i, c)| format!("{c} AS __arc_g{i}, "))
                .collect();
            let g_aliases: String = (0..group_idents.len())
                .map(|i| format!("__arc_g{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let (bounds_sel, bounds_grp, spine_sel, src_sel, missing_sel, exists_on) =
                if group_idents.is_empty() {
                    (
                        "min(__arc_ts) AS __arc_lo, max(__arc_ts) AS __arc_hi".to_string(),
                        String::new(),
                        format!(
                            "unnest(generate_series(__arc_lo, __arc_hi, CAST({iv} AS INTERVAL))) AS __arc_ts"
                        ),
                        "__arc_ts, __arc_val, false AS __arc_inserted".to_string(),
                        "s.__arc_ts, NULL::DOUBLE AS __arc_val, true AS __arc_inserted".to_string(),
                        "d.__arc_ts = s.__arc_ts".to_string(),
                    )
                } else {
                    let s_cols: String = (0..group_idents.len())
                        .map(|i| format!("s.__arc_g{i}, "))
                        .collect();
                    let g_eq: String = (0..group_idents.len())
                        .map(|i| format!("d.__arc_g{i} IS NOT DISTINCT FROM s.__arc_g{i} AND "))
                        .collect();
                    (
                        format!(
                            "{g_aliases}, min(__arc_ts) AS __arc_lo, max(__arc_ts) AS __arc_hi"
                        ),
                        format!("\n       GROUP BY {g_aliases}"),
                        format!(
                            "{g_aliases}, unnest(generate_series(__arc_lo, __arc_hi, CAST({iv} AS INTERVAL))) AS __arc_ts"
                        ),
                        format!("{g_aliases}, __arc_ts, __arc_val, false AS __arc_inserted"),
                        format!(
                            "{s_cols}s.__arc_ts, NULL::DOUBLE AS __arc_val, true AS __arc_inserted"
                        ),
                        format!("{g_eq}d.__arc_ts = s.__arc_ts"),
                    )
                };
            let fill_tail = series_fill_sql(&t_col, &v_col, inserted_col, &group_idents, fill);
            format!(
                "CREATE OR REPLACE TABLE {table} AS\n\
                 WITH __arc_src AS MATERIALIZED (\n\
                   SELECT {g_base}CAST({t_col} AS TIMESTAMP) AS __arc_ts,\n\
                          CAST({v_col} AS DOUBLE) AS __arc_val\n\
                   FROM {from}\n\
                   WHERE {t_col} IS NOT NULL\n\
                 ),\n\
                      __arc_bounds AS (\n\
                   SELECT {bounds_sel}\n\
                   FROM __arc_src{bounds_grp}\n\
                 ),\n\
                      __arc_spine AS (\n\
                   SELECT {spine_sel}\n\
                   FROM __arc_bounds\n\
                   WHERE __arc_lo IS NOT NULL AND __arc_hi IS NOT NULL\n\
                 ),\n\
                      __arc_joined AS (\n\
                   SELECT {src_sel}\n\
                   FROM __arc_src\n\
                   UNION ALL\n\
                   SELECT {missing_sel}\n\
                   FROM __arc_spine s\n\
                   WHERE NOT EXISTS (SELECT 1 FROM __arc_src d WHERE {exists_on})\n\
                 ){fill_tail}"
            )
        }
        "difference" => {
            let transform = recording
                .arguments
                .get("transform")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(SERIES_TRANSFORMS[0]);
            let lag = recording
                .arguments
                .get("lag")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(1);
            let window = recording
                .arguments
                .get("window")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(3);
            let into = recording
                .arguments
                .get("into")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("transformed");
            let val = format!("CAST({v_col} AS DOUBLE)");
            let win_part = if group_idents.is_empty() {
                format!("ORDER BY {t_col} ASC")
            } else {
                format!(
                    "PARTITION BY {} ORDER BY {t_col} ASC",
                    group_idents.join(", ")
                )
            };
            let expr = match transform {
                "pct_change" => format!(
                    "({val} - lag({val}, {lag}) OVER ({win_part})) / nullif(lag({val}, {lag}) OVER ({win_part}), 0.0)"
                ),
                "cumsum" => format!(
                    "sum({val}) OVER ({win_part} ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)"
                ),
                "rolling_avg" => format!(
                    "avg({val}) OVER ({win_part} ROWS BETWEEN {} PRECEDING AND CURRENT ROW)",
                    window - 1
                ),
                _ => format!("{val} - lag({val}, {lag}) OVER ({win_part})"),
            };
            let order_by = if group_idents.is_empty() {
                format!("{t_col} ASC")
            } else {
                format!("{}, {t_col} ASC", group_idents.join(", "))
            };
            format!(
                "BEGIN TRANSACTION;\n\
                 CREATE OR REPLACE TABLE {table} AS\n\
                 SELECT *,\n\
                        {expr} AS __arc_derived\n\
                 FROM {from}\n\
                 ORDER BY {order_by};\n\
                 ALTER TABLE {table} RENAME COLUMN __arc_derived TO {};\n\
                 COMMIT;\n",
                column_ident(into),
            )
        }
        "decompose" => {
            let period = recording
                .arguments
                .get("period")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(4);
            let half = period / 2;
            let g_base: String = group_idents
                .iter()
                .enumerate()
                .map(|(i, c)| format!("{c} AS __arc_g{i}, "))
                .collect();
            let g_aliases: String = (0..group_idents.len())
                .map(|i| format!("__arc_g{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let g_part = if group_idents.is_empty() {
                String::new()
            } else {
                format!("PARTITION BY {g_aliases} ")
            };
            let g_sel_prefix = if group_idents.is_empty() {
                String::new()
            } else {
                format!("{g_aliases}, ")
            };
            let g_join: String = (0..group_idents.len())
                .map(|i| format!("t.__arc_g{i} IS NOT DISTINCT FROM c.__arc_g{i} AND "))
                .collect();
            let g_out: String = group_idents
                .iter()
                .enumerate()
                .map(|(i, c)| format!("t.__arc_g{i} AS {c}, "))
                .collect();
            let g_order = if group_idents.is_empty() {
                format!("{t_col} ASC")
            } else {
                format!("{}, {t_col} ASC", group_idents.join(", "))
            };
            let trend_expr = if period % 2 == 1 {
                format!(
                    "CASE WHEN count(__arc_y) OVER ({g_part}ORDER BY __arc_i ASC ROWS BETWEEN {half} PRECEDING AND {half} FOLLOWING) = {period}\n\
                          THEN avg(__arc_y) OVER ({g_part}ORDER BY __arc_i ASC ROWS BETWEEN {half} PRECEDING AND {half} FOLLOWING) END"
                )
            } else {
                let inner = half - 1;
                let inner_count = period - 1;
                format!(
                    "CASE WHEN lag(__arc_y, {half}) OVER ({g_part}ORDER BY __arc_i ASC) IS NOT NULL\n\
                           AND lead(__arc_y, {half}) OVER ({g_part}ORDER BY __arc_i ASC) IS NOT NULL\n\
                           AND count(__arc_y) OVER ({g_part}ORDER BY __arc_i ASC ROWS BETWEEN {inner} PRECEDING AND {inner} FOLLOWING) = {inner_count}\n\
                          THEN (0.5 * lag(__arc_y, {half}) OVER ({g_part}ORDER BY __arc_i ASC)\n\
                                + sum(__arc_y) OVER ({g_part}ORDER BY __arc_i ASC ROWS BETWEEN {inner} PRECEDING AND {inner} FOLLOWING)\n\
                                + 0.5 * lead(__arc_y, {half}) OVER ({g_part}ORDER BY __arc_i ASC)) / {period}.0 END"
                )
            };
            let centred_over = if group_idents.is_empty() {
                "OVER ()".to_string()
            } else {
                format!("OVER (PARTITION BY {g_aliases})")
            };
            format!(
                "CREATE OR REPLACE TABLE {table} AS\n\
                 WITH __arc_src AS MATERIALIZED (\n\
                   SELECT {g_base}{t_col} AS __arc_t,\n\
                          CAST({v_col} AS DOUBLE) AS __arc_y\n\
                   FROM {from}\n\
                   WHERE {t_col} IS NOT NULL\n\
                 ),\n\
                      __arc_idx AS (\n\
                   SELECT {g_sel_prefix}__arc_t,\n\
                          __arc_y,\n\
                          row_number() OVER ({g_part}ORDER BY __arc_t ASC) AS __arc_i\n\
                   FROM __arc_src\n\
                 ),\n\
                      __arc_trended AS (\n\
                   SELECT {g_sel_prefix}__arc_t,\n\
                          __arc_y,\n\
                          (__arc_i - 1) % {period} AS __arc_phase,\n\
                          {trend_expr} AS trend\n\
                   FROM __arc_idx\n\
                 ),\n\
                      __arc_phases AS (\n\
                   SELECT {g_sel_prefix}__arc_phase, avg(__arc_y - trend) AS __arc_raw\n\
                   FROM __arc_trended\n\
                   WHERE trend IS NOT NULL\n\
                   GROUP BY {g_sel_prefix}__arc_phase\n\
                 ),\n\
                      __arc_centred AS (\n\
                   SELECT {g_sel_prefix}__arc_phase,\n\
                          __arc_raw - avg(__arc_raw) {centred_over} AS seasonal\n\
                   FROM __arc_phases\n\
                 )\n\
                 SELECT {g_out}t.__arc_t AS {t_col},\n\
                        t.__arc_y AS {v_col},\n\
                        t.trend,\n\
                        c.seasonal,\n\
                        t.__arc_y - t.trend - c.seasonal AS remainder\n\
                 FROM __arc_trended t\n\
                 LEFT JOIN __arc_centred c ON {g_join}c.__arc_phase = t.__arc_phase\n\
                 ORDER BY {g_order};\n"
            )
        }
        _ => {
            let max_lag = recording
                .arguments
                .get("max_lag")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(10);
            let g_base: String = group_idents
                .iter()
                .enumerate()
                .map(|(i, c)| format!("{c} AS __arc_g{i}, "))
                .collect();
            let g_aliases: String = (0..group_idents.len())
                .map(|i| format!("__arc_g{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let g_sel_prefix = if group_idents.is_empty() {
                String::new()
            } else {
                format!("{g_aliases}, ")
            };
            let g_part = if group_idents.is_empty() {
                String::new()
            } else {
                format!("PARTITION BY {g_aliases} ")
            };
            let (stats_grp, ab_join, m_join, a_sel, a_grp, out_order) = if group_idents.is_empty() {
                (
                    String::new(),
                    "b.__arc_i = a.__arc_i + l.lag".to_string(),
                    "CROSS JOIN __arc_stats m".to_string(),
                    String::new(),
                    "l.lag, m.__arc_var".to_string(),
                    "lag ASC".to_string(),
                )
            } else {
                let ab_g: String = (0..group_idents.len())
                    .map(|i| format!("a.__arc_g{i} IS NOT DISTINCT FROM b.__arc_g{i} AND "))
                    .collect();
                let am_g: String = (0..group_idents.len())
                    .map(|i| format!("a.__arc_g{i} IS NOT DISTINCT FROM m.__arc_g{i}"))
                    .collect::<Vec<_>>()
                    .join(" AND ");
                let a_out: String = group_idents
                    .iter()
                    .enumerate()
                    .map(|(i, c)| format!("a.__arc_g{i} AS {c}, "))
                    .collect();
                let a_g: String = (0..group_idents.len())
                    .map(|i| format!("a.__arc_g{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                (
                    format!("\n       GROUP BY {g_aliases}"),
                    format!("{ab_g}b.__arc_i = a.__arc_i + l.lag"),
                    format!("JOIN __arc_stats m ON {am_g}"),
                    a_out,
                    format!("{a_g}, l.lag, m.__arc_var"),
                    format!("{}, lag ASC", group_idents.join(", ")),
                )
            };
            format!(
                "CREATE OR REPLACE TABLE {table} AS\n\
                 WITH __arc_src AS MATERIALIZED (\n\
                   SELECT {g_base}row_number() OVER ({g_part}ORDER BY {t_col} ASC) AS __arc_i,\n\
                          CAST({v_col} AS DOUBLE) AS __arc_y\n\
                   FROM {from}\n\
                   WHERE {t_col} IS NOT NULL AND {v_col} IS NOT NULL\n\
                 ),\n\
                      __arc_means AS (\n\
                   SELECT {g_sel_prefix}avg(__arc_y) AS __arc_mu\n\
                   FROM __arc_src{stats_grp}\n\
                 ),\n\
                      __arc_stats AS (\n\
                   SELECT {g_stats_prefix}m.__arc_mu,\n\
                          sum(power(s.__arc_y - m.__arc_mu, 2)) AS __arc_var\n\
                   FROM __arc_src s\n\
                   {stats_join}\n\
                   GROUP BY {stats_var_grp}\n\
                 )\n\
                 SELECT {a_sel}l.lag,\n\
                        sum((a.__arc_y - m.__arc_mu) * (b.__arc_y - m.__arc_mu)) / nullif(m.__arc_var, 0.0) AS autocorrelation\n\
                 FROM range(0, {end_lag}) l(lag)\n\
                 CROSS JOIN __arc_src a\n\
                 JOIN __arc_src b ON {ab_join}\n\
                 {m_join}\n\
                 GROUP BY {a_grp}\n\
                 ORDER BY {out_order};\n",
                stats_join = if group_idents.is_empty() {
                    "CROSS JOIN __arc_means m".to_string()
                } else {
                    let eq: String = (0..group_idents.len())
                        .map(|i| format!("s.__arc_g{i} IS NOT DISTINCT FROM m.__arc_g{i}"))
                        .collect::<Vec<_>>()
                        .join(" AND ");
                    format!("JOIN __arc_means m ON {eq}")
                },
                stats_var_grp = if group_idents.is_empty() {
                    "m.__arc_mu".to_string()
                } else {
                    let s_g: String = (0..group_idents.len())
                        .map(|i| format!("s.__arc_g{i}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("{s_g}, m.__arc_mu")
                },
                g_stats_prefix = if group_idents.is_empty() {
                    String::new()
                } else {
                    (0..group_idents.len())
                        .map(|i| format!("s.__arc_g{i} AS __arc_g{i}, "))
                        .collect::<String>()
                },
                end_lag = max_lag + 1,
            )
        }
    }
}

fn resample_series_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let time_col = arguments
        .get("time_column")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let val_col = arguments
        .get("value_column")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    check_disjoint_columns(
        RESAMPLE_SERIES,
        "time_column",
        &[time_col],
        "value_column",
        &[val_col],
    )?;

    let mode = arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(SERIES_MODES[0]);
    let forbid = |keys: &[&str]| -> Result<()> {
        for &key in keys {
            if arguments.contains_key(key) {
                return Err(refused(format!(
                    "the argument `{key}` of `{RESAMPLE_SERIES}` is not used when `mode` is `{mode}`"
                )));
            }
        }
        Ok(())
    };
    let require = |key: &str| -> Result<()> {
        if !arguments.contains_key(key) {
            return Err(refused(format!(
                "`{RESAMPLE_SERIES}` with `mode` `{mode}` needs the argument `{key}`"
            )));
        }
        Ok(())
    };

    let group_by = string_list(arguments, "group_by");
    if !group_by.is_empty() {
        check_no_duplicate_columns(RESAMPLE_SERIES, "group_by", &group_by)?;
        check_disjoint_columns(
            RESAMPLE_SERIES,
            "time_column",
            &[time_col],
            "group_by",
            &group_by,
        )?;
        check_disjoint_columns(
            RESAMPLE_SERIES,
            "value_column",
            &[val_col],
            "group_by",
            &group_by,
        )?;
    }

    match mode {
        "bucket" => {
            require("interval")?;
            forbid(&[
                "inserted_column",
                "transform",
                "lag",
                "window",
                "into",
                "period",
                "max_lag",
            ])?;
            check_positive_interval(
                RESAMPLE_SERIES,
                "interval",
                arguments["interval"].as_str().unwrap_or_default(),
            )?;
            if !group_by.is_empty() {
                check_no_reserved_output_collision(
                    RESAMPLE_SERIES,
                    "group_by",
                    &group_by,
                    &["bucket", "value"],
                )?;
            }
        }
        "fill_gaps" => {
            require("interval")?;
            forbid(&[
                "aggregate",
                "transform",
                "lag",
                "window",
                "into",
                "period",
                "max_lag",
            ])?;
            check_positive_interval(
                RESAMPLE_SERIES,
                "interval",
                arguments["interval"].as_str().unwrap_or_default(),
            )?;
            if arguments.get("fill").and_then(serde_json::Value::as_str) == Some("none") {
                return Err(refused(format!(
                    "`fill` of `{RESAMPLE_SERIES}` cannot be `none` when `mode` is `fill_gaps`"
                )));
            }
            if let Some(ic) = arguments
                .get("inserted_column")
                .and_then(serde_json::Value::as_str)
            {
                check_disjoint_columns(
                    RESAMPLE_SERIES,
                    "time_column",
                    &[time_col],
                    "inserted_column",
                    &[ic],
                )?;
                check_disjoint_columns(
                    RESAMPLE_SERIES,
                    "value_column",
                    &[val_col],
                    "inserted_column",
                    &[ic],
                )?;
                if !group_by.is_empty() {
                    check_disjoint_columns(
                        RESAMPLE_SERIES,
                        "group_by",
                        &group_by,
                        "inserted_column",
                        &[ic],
                    )?;
                }
            }
        }
        "difference" => {
            forbid(&[
                "interval",
                "aggregate",
                "fill",
                "inserted_column",
                "period",
                "max_lag",
            ])?;
            let transform = arguments
                .get("transform")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(SERIES_TRANSFORMS[0]);
            if transform == "rolling_avg" && arguments.contains_key("lag") {
                return Err(refused(format!(
                    "`lag` of `{RESAMPLE_SERIES}` is not used when `transform` is `rolling_avg`"
                )));
            }
            if transform == "cumsum" {
                for key in ["lag", "window"] {
                    if arguments.contains_key(key) {
                        return Err(refused(format!(
                            "`{key}` of `{RESAMPLE_SERIES}` is not used when `transform` is `cumsum`"
                        )));
                    }
                }
            }
            if matches!(transform, "diff" | "pct_change") && arguments.contains_key("window") {
                return Err(refused(format!(
                    "`window` of `{RESAMPLE_SERIES}` is only used when `transform` is `rolling_avg`, not `{transform}`"
                )));
            }
        }
        "decompose" => {
            require("period")?;
            forbid(&[
                "interval",
                "aggregate",
                "fill",
                "inserted_column",
                "transform",
                "lag",
                "window",
                "into",
                "max_lag",
            ])?;
            let reserved = ["trend", "seasonal", "remainder"];
            check_no_reserved_output_collision(
                RESAMPLE_SERIES,
                "time_column",
                &[time_col],
                &reserved,
            )?;
            check_no_reserved_output_collision(
                RESAMPLE_SERIES,
                "value_column",
                &[val_col],
                &reserved,
            )?;
            if !group_by.is_empty() {
                check_no_reserved_output_collision(
                    RESAMPLE_SERIES,
                    "group_by",
                    &group_by,
                    &reserved,
                )?;
            }
        }
        "autocorrelation" => {
            forbid(&[
                "interval",
                "aggregate",
                "fill",
                "inserted_column",
                "transform",
                "lag",
                "window",
                "into",
                "period",
            ])?;
            if !group_by.is_empty() {
                check_no_reserved_output_collision(
                    RESAMPLE_SERIES,
                    "group_by",
                    &group_by,
                    &["lag", "autocorrelation"],
                )?;
            }
        }
        _ => {}
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(value: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        value.as_object().cloned().expect("json object")
    }

    #[test]
    fn find_similar_admits_valid_and_refuses_invalid_arguments() {
        let op = operation(FIND_SIMILAR).expect("find-similar is held");
        assert!(
            op.admit(&args(json!({
                "id_column": "id",
                "columns": ["x1", "x2"],
                "metric": "cosine_similarity",
                "k": 3
            })))
            .is_ok()
        );
        assert!(
            op.admit(&args(json!({
                "id_column": "id",
                "columns": ["embedding"],
                "vector": true,
                "mode": "pairwise",
                "threshold": 0.5
            })))
            .is_ok()
        );

        let err = op
            .admit(&args(json!({
                "id_column": "id",
                "columns": ["x1", "x2"],
                "vector": true
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("exactly one vector column"), "{err}");

        let err = op
            .admit(&args(json!({
                "id_column": "id",
                "columns": ["x1"],
                "mode": "pairwise",
                "k": 3
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("only used in `nearest` mode"), "{err}");

        let err = op
            .admit(&args(json!({
                "id_column": "id",
                "columns": ["x1", "x2"],
                "other_columns": ["y1"]
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("same length as `columns`"), "{err}");

        let err = op
            .admit(&args(json!({
                "id_column": "id",
                "columns": ["x1"],
                "score_column": "RANK"
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("clashes with the output column"), "{err}");

        // Reads checks: self-read refused; other_* refused when other omitted.
        let self_reads = op
            .admit_reads(Some("items"), &args(json!({ "other": "items" })))
            .unwrap();
        let err = (op.reads_checks.unwrap())(
            &self_reads,
            &args(json!({ "id_column": "id", "columns": ["x"] })),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("omit `other`"), "{err}");

        let single_reads = op.admit_reads(Some("items"), &args(json!({}))).unwrap();
        let err = (op.reads_checks.unwrap())(
            &single_reads,
            &args(json!({ "id_column": "id", "columns": ["x"], "other_id_column": "oid" })),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("only taken when `other` is read"), "{err}");
    }

    #[test]
    fn find_outliers_admits_valid_and_refuses_invalid_arguments() {
        let op = operation(FIND_OUTLIERS).expect("find-outliers is held");
        assert!(op.admit(&args(json!({ "column": "amount" }))).is_ok());
        assert!(
            op.admit(&args(json!({
                "column": "amount",
                "method": "modified_zscore",
                "threshold": 3.5,
                "partition_by": "region",
                "flag_column": "flagged",
                "score_column": "mz"
            })))
            .is_ok()
        );

        let err = op
            .admit(&args(json!({
                "column": "amount",
                "action": "drop_outliers",
                "flag_column": "flagged"
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("only used when `action` is `flag`"), "{err}");

        let err = op
            .admit(&args(json!({
                "column": "amount",
                "flag_column": "z",
                "score_column": "Z"
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot name the same column"), "{err}");

        let err = op
            .admit(&args(json!({
                "column": "amount",
                "partition_by": "1"
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("holds a constant"), "{err}");

        let err = op
            .admit(&args(json!({
                "column": "amount",
                "threshold": 0
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("must be greater than 0"), "{err}");
    }

    #[test]
    fn find_itemsets_admits_valid_and_refuses_invalid_arguments() {
        let op = operation(FIND_ITEMSETS).expect("find-itemsets is held");
        assert!(
            op.admit(&args(json!({
                "transaction_column": "order_id",
                "item_column": "product"
            })))
            .is_ok()
        );
        assert!(
            op.admit(&args(json!({
                "transaction_column": "order_id",
                "item_column": "product",
                "mode": "rules",
                "min_count": 2,
                "min_support": 0.1,
                "min_confidence": 0.5,
                "min_lift": 1.2,
                "normalise": true
            })))
            .is_ok()
        );

        let err = op
            .admit(&args(json!({
                "transaction_column": "product",
                "item_column": "PRODUCT"
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot play both roles"), "{err}");

        let err = op
            .admit(&args(json!({
                "transaction_column": "order_id",
                "item_column": "product",
                "mode": "pairs",
                "min_confidence": 0.5
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("only used when `mode` is `rules`"), "{err}");
    }

    #[test]
    fn evaluate_model_admits_valid_and_refuses_invalid_arguments() {
        let op = operation(EVALUATE_MODEL).expect("evaluate-model is held");
        assert!(
            op.admit(&args(json!({
                "actual_column": "actual",
                "predicted_column": "predicted",
                "positive_label": "y"
            })))
            .is_ok()
        );
        assert!(
            op.admit(&args(json!({
                "actual_column": "actual",
                "predicted_column": "score",
                "task": "roc_curve",
                "positive_label": "1"
            })))
            .is_ok()
        );

        let err = op
            .admit(&args(json!({
                "actual_column": "y",
                "predicted_column": "Y"
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot play both roles"), "{err}");

        let err = op
            .admit(&args(json!({
                "actual_column": "actual",
                "predicted_column": "predicted",
                "task": "regression",
                "positive_label": "1"
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("only used for `classification`"), "{err}");

        let err = op
            .admit(&args(json!({
                "actual_column": "actual",
                "predicted_column": "score",
                "task": "roc_curve"
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("needs `positive_label`"), "{err}");

        let err = op
            .admit(&args(json!({
                "actual_column": "actual",
                "predicted_column": "score",
                "task": "roc_curve",
                "positive_label": "1",
                "group_by": ["fold"]
            })))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("not supported when `task` is `roc_curve`"),
            "{err}"
        );

        let err = op
            .admit(&args(json!({
                "actual_column": "actual",
                "predicted_column": "predicted",
                "task": "regression",
                "group_by": ["rmse"]
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("clashes with the output column"), "{err}");
    }

    #[test]
    fn build_features_admits_valid_and_refuses_invalid_arguments() {
        let op = operation(BUILD_FEATURES).expect("build-features is held");
        assert!(
            op.admit(&args(json!({
                "mode": "scale",
                "columns": ["amount", "qty"],
                "scaler": "robust",
                "partition_by": "region"
            })))
            .is_ok()
        );
        assert!(
            op.admit(&args(json!({
                "mode": "encode",
                "column": "region",
                "encoding": "one_hot",
                "categories": ["north", "south"]
            })))
            .is_ok()
        );
        assert!(
            op.admit(&args(json!({
                "mode": "lag_roll",
                "columns": ["amount"],
                "order_by": "order_date asc",
                "lags": [1, 7],
                "windows": [3]
            })))
            .is_ok()
        );
        assert!(
            op.admit(&args(json!({
                "mode": "weight_rows",
                "column": "label",
                "weight_scheme": "balanced"
            })))
            .is_ok()
        );
        assert!(
            op.admit(&args(json!({
                "mode": "bin",
                "column": "amount",
                "buckets": 4,
                "bin_strategy": "width"
            })))
            .is_ok()
        );

        let err = op
            .admit(&args(json!({
                "mode": "lag_roll",
                "columns": ["amount"],
                "order_by": "order_date asc"
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("at least one of `lags` or `windows`"), "{err}");

        let err = op
            .admit(&args(json!({
                "mode": "lag_roll",
                "columns": ["amount"],
                "order_by": "1",
                "lags": [1]
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("holds a constant"), "{err}");

        let err = op
            .admit(&args(json!({
                "mode": "encode",
                "column": "region",
                "categories": ["north", "NORTH"]
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("appears twice"), "{err}");

        let err = op
            .admit(&args(json!({
                "mode": "bin",
                "column": "amount",
                "buckets": 1
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("minimum of 2"), "{err}");
    }

    #[test]
    fn walk_graph_admits_valid_and_refuses_invalid_arguments() {
        let op = operation(WALK_GRAPH).expect("walk-graph is held");
        assert!(
            op.admit(&args(json!({
                "mode": "reachability",
                "source_column": "src",
                "target_column": "dst",
                "start": "'a'",
                "directed": false
            })))
            .is_ok()
        );
        assert!(
            op.admit(&args(json!({
                "mode": "rollup",
                "id_column": "id",
                "parent_column": "parent",
                "value_column": "amount"
            })))
            .is_ok()
        );

        let err = op
            .admit(&args(json!({
                "mode": "reachability",
                "source_column": "src",
                "target_column": "dst"
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("needs the argument `start`"), "{err}");

        let err = op
            .admit(&args(json!({
                "mode": "degree",
                "source_column": "src",
                "target_column": "dst",
                "max_depth": 10
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("not used when `mode` is `degree`"), "{err}");

        let err = op
            .admit(&args(json!({
                "mode": "rollup",
                "id_column": "id",
                "parent_column": "parent",
                "value_column": "ID"
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot play both roles"), "{err}");
    }

    #[test]
    fn fit_regression_admits_valid_and_refuses_invalid_arguments() {
        let op = operation(FIT_REGRESSION).expect("fit-regression is held");
        assert!(
            op.admit(&args(json!({
                "target_column": "y",
                "predictor_column": "x",
                "group_by": ["region"]
            })))
            .is_ok()
        );
        assert!(
            op.admit(&args(json!({
                "target_column": "y",
                "predictor_column": "x",
                "output": "predict",
                "predicted_column": "y_hat",
                "residual_column": "err"
            })))
            .is_ok()
        );

        let err = op
            .admit(&args(json!({
                "target_column": "x",
                "predictor_column": "X"
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot play both roles"), "{err}");

        let err = op
            .admit(&args(json!({
                "target_column": "y",
                "predictor_column": "x",
                "output": "summary",
                "predicted_column": "y_hat"
            })))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("only used when `output` is `predict`"),
            "{err}"
        );

        let err = op
            .admit(&args(json!({
                "target_column": "y",
                "predictor_column": "x",
                "group_by": ["slope"]
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("clashes with the output column"), "{err}");
    }

    #[test]
    fn classify_neighbours_admits_valid_and_refuses_invalid_arguments() {
        let op = operation(CLASSIFY_NEIGHBOURS).expect("classify-neighbours is held");
        assert!(
            op.admit(&args(json!({
                "features": ["x1", "x2"],
                "label_column": "label",
                "k": 3,
                "weights": "distance",
                "standardise": true
            })))
            .is_ok()
        );

        let err = op
            .admit(&args(json!({
                "features": ["x1", "x2"],
                "train_features": ["f1"],
                "label_column": "label"
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("same length as `features`"), "{err}");

        let err = op
            .admit(&args(json!({
                "features": ["x1", "label"],
                "label_column": "LABEL"
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot play both roles"), "{err}");

        let self_reads = op
            .admit_reads(Some("pts"), &args(json!({ "train": "pts" })))
            .unwrap();
        let err = (op.reads_checks.unwrap())(
            &self_reads,
            &args(json!({ "features": ["x1"], "label_column": "label" })),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("same table"), "{err}");
    }

    #[test]
    fn resample_series_admits_valid_and_refuses_invalid_arguments() {
        let op = operation(RESAMPLE_SERIES).expect("resample-series is held");
        assert!(
            op.admit(&args(json!({
                "time_column": "day",
                "value_column": "sales",
                "mode": "bucket",
                "interval": "1 day",
                "fill": "zero"
            })))
            .is_ok()
        );
        assert!(
            op.admit(&args(json!({
                "time_column": "ts",
                "value_column": "v",
                "mode": "fill_gaps",
                "interval": "1 hour",
                "fill": "linear",
                "inserted_column": "was_missing"
            })))
            .is_ok()
        );
        assert!(
            op.admit(&args(json!({
                "time_column": "t",
                "value_column": "y",
                "mode": "decompose",
                "period": 4
            })))
            .is_ok()
        );

        let err = op
            .admit(&args(json!({
                "time_column": "day",
                "value_column": "sales",
                "mode": "bucket",
                "interval": "-1 day"
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("must be positive"), "{err}");

        let err = op
            .admit(&args(json!({
                "time_column": "day",
                "value_column": "sales",
                "mode": "bucket",
                "interval": "not a real interval"
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a valid DuckDB interval"), "{err}");

        let err = op
            .admit(&args(json!({
                "time_column": "day",
                "value_column": "sales",
                "mode": "fill_gaps",
                "interval": "1 day",
                "fill": "none"
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot be `none`"), "{err}");

        let err = op
            .admit(&args(json!({
                "time_column": "day",
                "value_column": "sales",
                "mode": "decompose"
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("needs the argument `period`"), "{err}");

        let err = op
            .admit(&args(json!({
                "time_column": "day",
                "value_column": "trend",
                "mode": "decompose",
                "period": 4
            })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("clashes with the output column"), "{err}");
    }
}
