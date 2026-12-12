//! SQL modelling catalogue operations: `find-similar`, `find-outliers`,
//! `find-itemsets`, `evaluate-model`, `build-features`, `walk-graph`,
//! `fit-regression`, `classify-neighbours`, and `resample-series`.
//!
//! Kept in a private submodule of `record` so `src/record.rs` stays focused on
//! the recording pipeline and shared probes while every catalogue entry still
//! flows through one `CATALOGUE` table.

use std::collections::HashSet;

use super::*;

pub(super) const FIND_SIMILAR: &str = "find-similar";
pub(super) const FIND_OUTLIERS: &str = "find-outliers";
pub(super) const FIND_ITEMSETS: &str = "find-itemsets";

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
};

// ------------------------------------------------------------------ helpers

/// Extract the strings of an array argument `key`, in order.
fn string_list<'a>(
    arguments: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Vec<&'a str> {
    arguments
        .get(key)
        .and_then(serde_json::Value::as_array)
        .map(|items| items.iter().filter_map(serde_json::Value::as_str).collect())
        .unwrap_or_default()
}

/// Refuse duplicate column names in a list argument, compared case-insensitively
/// as DuckDB folds identifiers.
fn check_no_duplicate_columns(operation: &str, key: &str, cols: &[&str]) -> Result<()> {
    let mut seen = HashSet::new();
    for &col in cols {
        if !seen.insert(col.to_lowercase()) {
            return Err(refused(format!(
                "the column `{col}` appears twice in `{key}` of `{operation}`, in any case; \
                 name each column once"
            )));
        }
    }
    Ok(())
}

/// Refuse any column name present in both `first` and `second`, compared
/// case-insensitively.
fn check_disjoint_columns(
    operation: &str,
    first_key: &str,
    first: &[&str],
    second_key: &str,
    second: &[&str],
) -> Result<()> {
    let first_folded: HashSet<String> = first.iter().map(|c| c.to_lowercase()).collect();
    for &col in second {
        if first_folded.contains(&col.to_lowercase()) {
            return Err(refused(format!(
                "the column `{col}` appears in both `{first_key}` and `{second_key}` of \
                 `{operation}`, in any case; a column cannot play both roles"
            )));
        }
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
                "CASE WHEN {col} IS NULL OR __arc_q1 IS NULL OR __arc_q3 IS NULL THEN false \
                 ELSE ({val} > __arc_q3 + {threshold} * (__arc_q3 - __arc_q1) \
                 OR {val} < __arc_q1 - {threshold} * (__arc_q3 - __arc_q1)) END"
            ),
            format!(
                "CASE WHEN {col} IS NULL OR __arc_q1 IS NULL OR __arc_q3 IS NULL THEN NULL \
                 WHEN {val} > __arc_q3 THEN ({val} - __arc_q3) / nullif(__arc_q3 - __arc_q1, 0.0) \
                 WHEN {val} < __arc_q1 THEN ({val} - __arc_q1) / nullif(__arc_q3 - __arc_q1, 0.0) \
                 ELSE 0.0 END"
            ),
            "__arc_q1, __arc_q3",
        ),
    };

    match action {
        "keep_outliers" => format!(
            "CREATE OR REPLACE TABLE {table} AS\n\
             WITH {stats_ctes}\n\
             SELECT * EXCLUDE ({exclude_list})\n\
             FROM __arc_stats\n\
             WHERE {flag_expr};\n"
        ),
        "drop_outliers" => format!(
            "CREATE OR REPLACE TABLE {table} AS\n\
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
                 CREATE OR REPLACE TABLE {table} AS\n\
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
}
