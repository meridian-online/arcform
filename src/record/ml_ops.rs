//! Modelling and statistical-test catalogue operations: `train-linear-model`,
//! `apply-model`, `cluster-rows`, `test-means`, `test-groups` and `test-counts`.
//!
//! A trained model is a table of one row per parameter, so it can be read,
//! exported and scored with SQL alone: [`APPLY_MODEL`] loads no extension.
//! Clustering is DuckDB SQL too. `stats_duck` fits the regressions and runs the
//! tests; `mlpack` trains the softmax and SVM classifiers.

use super::extension_ops::{arg_bool, arg_str, forbid_args, require_arg};
use super::table_ops::{check_disjoint_columns, check_no_duplicate_columns};
use super::*;

pub(super) const TRAIN_LINEAR_MODEL: &str = "train-linear-model";
pub(super) const APPLY_MODEL: &str = "apply-model";
pub(super) const CLUSTER_ROWS: &str = "cluster-rows";
pub(super) const TEST_MEANS: &str = "test-means";
pub(super) const TEST_GROUPS: &str = "test-groups";
pub(super) const TEST_COUNTS: &str = "test-counts";

const LINEAR_ALGORITHMS: [&str; 5] = [
    "linear_regression",
    "logistic_regression",
    "softmax_regression",
    "naive_bayes",
    "linear_svm",
];

/// The most rows `mlpack` trains on. Its table functions return every row in one
/// DuckDB chunk, and a row past the chunk's 2,048 ends the DuckDB process with an
/// internal error, so the step counts the rows first.
const MLPACK_MAX_ROWS: usize = 2048;

const CLUSTER_METHODS: [&str; 3] = ["kmeans", "hierarchical", "dbscan"];
const LINKAGES: [&str; 3] = ["average", "complete", "single"];

/// The most rows `cluster-rows` clusters hierarchically: it holds the distance
/// between every two rows, 50 million of them at this many.
const HIERARCHICAL_MAX_ROWS: usize = 10_000;

/// Rounds of k-means after which a start stops, whether or not it has settled.
const KMEANS_MAX_ROUNDS: usize = 300;

const MEANS_KINDS: [&str; 3] = ["two_sample", "paired", "one_sample"];
const ALTERNATIVES: [&str; 3] = ["two_sided", "less", "greater"];
const COUNTS_KINDS: [&str; 2] = ["independence", "goodness_of_fit"];

const fn table_role(description: &'static str) -> Role {
    named_table_role("table", description)
}

const fn named_table_role(name: &'static str, description: &'static str) -> Role {
    Role {
        name,
        kind: "table",
        list: false,
        required: true,
        of: None,
        min_items: None,
        description,
    }
}

const fn column_role(description: &'static str) -> Role {
    Role {
        name: "column",
        kind: "column",
        list: false,
        required: false,
        of: Some("table"),
        min_items: None,
        description,
    }
}

pub(super) const TRAIN_LINEAR_MODEL_OP: Operation = Operation {
    long_name: TRAIN_LINEAR_MODEL,
    stage: Stage::Model,
    summary: "Trains a linear, logistic or softmax regression, a naive Bayes classifier or a linear SVM, and keeps the model as a table.",
    reads: &[
        table_role("The table of rows to learn from."),
        column_role("The column to predict, which the `target_column` argument names."),
    ],
    writes: &[STEP_TABLE],
    parameters: train_linear_model_parameters,
    sql: train_linear_model_sql,
    recognised: None,
    checks: Some(train_linear_model_checks),
    reads_checks: None,
    notes: Some(train_linear_model_notes),
    extensions: Some(train_linear_model_extensions),
    extension_hint: Some(ExtensionHint::ByArgument(&["mlpack", "stats_duck"])),
    preview_sql: None,
    outputs: None,
};

pub(super) const APPLY_MODEL_OP: Operation = Operation {
    long_name: APPLY_MODEL,
    stage: Stage::Model,
    summary: "Scores each row of a table with a model an earlier step trained, without its training data.",
    reads: &[
        table_role("The table of rows to score, holding every feature the model learned from."),
        column_role("A feature column of the table; the model names the columns it reads."),
        named_table_role("model", "The model table `train-linear-model` made."),
    ],
    writes: &[STEP_TABLE],
    parameters: apply_model_parameters,
    sql: apply_model_sql,
    recognised: None,
    checks: Some(apply_model_checks),
    reads_checks: Some(apply_model_reads_checks),
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const CLUSTER_ROWS_OP: Operation = Operation {
    long_name: CLUSTER_ROWS,
    stage: Stage::Model,
    summary: "Groups similar rows by their numeric columns with k-means, hierarchical clustering or DBSCAN.",
    reads: &[
        table_role("The table whose rows are grouped."),
        column_role("A numeric column rows are compared by, which `features` may name."),
    ],
    writes: &[STEP_TABLE],
    parameters: cluster_rows_parameters,
    sql: cluster_rows_sql,
    recognised: None,
    checks: Some(cluster_rows_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const TEST_MEANS_OP: Operation = Operation {
    long_name: TEST_MEANS,
    stage: Stage::Model,
    summary: "Tests whether a mean differs between two groups, between paired columns or from a set value, with a t-test.",
    reads: &[
        table_role("The table holding the measurements."),
        column_role("The numeric column tested, which the `value_column` argument names."),
    ],
    writes: &[STEP_TABLE],
    parameters: test_means_parameters,
    sql: test_means_sql,
    recognised: None,
    checks: Some(test_means_checks),
    reads_checks: None,
    notes: None,
    extensions: Some(stats_duck),
    extension_hint: Some(ExtensionHint::Fixed(&["stats_duck"])),
    preview_sql: None,
    outputs: None,
};

pub(super) const TEST_GROUPS_OP: Operation = Operation {
    long_name: TEST_GROUPS,
    stage: Stage::Model,
    summary: "Tests whether the means of two or more groups differ, with a one-way analysis of variance.",
    reads: &[
        table_role("The table holding the measurements."),
        column_role("The numeric column tested, which the `value_column` argument names."),
    ],
    writes: &[STEP_TABLE],
    parameters: test_groups_parameters,
    sql: test_groups_sql,
    recognised: None,
    checks: Some(test_groups_checks),
    reads_checks: None,
    notes: None,
    extensions: Some(stats_duck),
    extension_hint: Some(ExtensionHint::Fixed(&["stats_duck"])),
    preview_sql: None,
    outputs: None,
};

pub(super) const TEST_COUNTS_OP: Operation = Operation {
    long_name: TEST_COUNTS,
    stage: Stage::Model,
    summary: "Tests whether two categories are related, or whether one is evenly spread, with a chi-square test on row counts.",
    reads: &[
        table_role("The table with one row per observation."),
        column_role("The category column tested, which the `category_column` argument names."),
    ],
    writes: &[STEP_TABLE],
    parameters: test_counts_parameters,
    sql: test_counts_sql,
    recognised: None,
    checks: Some(test_counts_checks),
    reads_checks: None,
    notes: None,
    extensions: Some(stats_duck),
    extension_hint: Some(ExtensionHint::Fixed(&["stats_duck"])),
    preview_sql: None,
    outputs: None,
};

fn stats_duck(_: &Recording) -> Vec<&'static str> {
    vec!["stats_duck"]
}

fn features_schema(description: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "array",
        "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
        "minItems": 1,
        "description": description,
    })
}

fn column_schema(description: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "string",
        "x-kind": "column",
        "x-of": ["table"],
        "description": description,
    })
}

fn closed_object(properties: serde_json::Value, required: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": properties,
        "required": required,
    })
}

/// `[CAST(a AS DOUBLE), …]`, the row's features as one list of numbers.
fn feature_list(features: &[&str]) -> String {
    let items: Vec<String> = features
        .iter()
        .map(|c| format!("CAST({} AS DOUBLE)", column_ident(c)))
        .collect();
    format!("[{}]", items.join(", "))
}

fn all_present<'a>(columns: impl IntoIterator<Item = &'a str>) -> String {
    columns
        .into_iter()
        .map(|c| format!("{} IS NOT NULL", column_ident(c)))
        .collect::<Vec<_>>()
        .join(" AND ")
}

// ------------------------------------------------------- train-linear-model

fn train_linear_model_parameters() -> serde_json::Value {
    closed_object(
        serde_json::json!({
            "target_column": column_schema(
                "The column the model learns to predict: a number for `linear_regression`, a class for the others."
            ),
            "features": features_schema(
                "The numeric columns the model learns from. Turn a category into numbers with `encode-column` first."
            ),
            "algorithm": {
                "type": "string",
                "enum": LINEAR_ALGORITHMS,
                "default": LINEAR_ALGORITHMS[0],
                "description": "`linear_regression` predicts a number by least squares; `logistic_regression` \
                    separates exactly two classes; `softmax_regression`, `naive_bayes` (Gaussian) and \
                    `linear_svm` separate two or more. `softmax_regression` and `linear_svm` train on at most \
                    2,048 rows, and the step fails above that.",
            },
            "regularisation": {
                "type": "number",
                "minimum": 0,
                "default": 0.0001,
                "description": "How strongly large coefficients are held back, for `softmax_regression` and \
                    `linear_svm` only. `softmax_regression` holds its intercepts back too, so centre \
                    features that sit far from zero with `scale-column` first.",
            },
        }),
        &["target_column", "features"],
    )
}

fn algorithm_of(arguments: &serde_json::Map<String, serde_json::Value>) -> &str {
    arg_str(arguments, "algorithm").unwrap_or(LINEAR_ALGORITHMS[0])
}

fn uses_mlpack(algorithm: &str) -> bool {
    matches!(algorithm, "softmax_regression" | "linear_svm")
}

fn train_linear_model_extensions(recording: &Recording) -> Vec<&'static str> {
    match algorithm_of(recording.arguments) {
        "naive_bayes" => vec![],
        algorithm if uses_mlpack(algorithm) => vec!["mlpack"],
        _ => vec!["stats_duck"],
    }
}

fn train_linear_model_notes(arguments: &serde_json::Map<String, serde_json::Value>) -> Vec<String> {
    let algorithm = algorithm_of(arguments);
    if uses_mlpack(algorithm) {
        vec![format!(
            "`{algorithm}` trains on at most {MLPACK_MAX_ROWS} rows, and the run fails above that; take a \
             sample with `sample-rows` first, or use `naive_bayes`, which has no limit."
        )]
    } else {
        vec![]
    }
}

fn train_linear_model_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let features = string_list(arguments, "features");
    let target = arg_str(arguments, "target_column").unwrap_or_default();
    check_no_duplicate_columns(TRAIN_LINEAR_MODEL, "features", &features)?;
    check_disjoint_columns(
        TRAIN_LINEAR_MODEL,
        "target_column",
        &[target],
        "features",
        &features,
    )?;
    let algorithm = algorithm_of(arguments);
    if !uses_mlpack(algorithm) {
        forbid_args(
            TRAIN_LINEAR_MODEL,
            &format!("with `algorithm: \"{algorithm}\"`"),
            arguments,
            &["regularisation"],
        )?;
    }
    Ok(())
}

/// The model table's columns after the common ones, in the order every algorithm
/// writes them. `__arc_params` holds `class`, `position` (0 for a value that
/// belongs to no feature), `parameter` and `value`.
fn model_table_tail(recording: &Recording, library: &str) -> String {
    let features = string_list(recording.arguments, "features");
    let names: Vec<String> = features.iter().map(|f| sql_literal(f)).collect();
    let version = if library == "duckdb" {
        "version()".to_string()
    } else {
        format!(
            "(SELECT extension_version FROM duckdb_extensions() WHERE extension_name = '{library}')"
        )
    };
    format!(
        "SELECT '{}' AS algorithm,\n       \
           {} AS target,\n       \
           (SELECT any_value(__arc_type) FROM __arc_rows) AS target_type,\n       \
           __arc_class AS class,\n       \
           [{}][nullif(__arc_position, 0)] AS feature,\n       \
           __arc_parameter AS parameter,\n       \
           CAST(__arc_value AS DOUBLE) AS value,\n       \
           '{library}' AS library,\n       \
           {version} AS library_version\n\
         FROM __arc_params\n\
         ORDER BY __arc_class, __arc_position, __arc_parameter;\n",
        algorithm_of(recording.arguments),
        sql_literal(recording.text("target_column")),
        names.join(", "),
    )
}

/// The training rows: those with a target and every feature.
fn training_rows(recording: &Recording) -> String {
    let features = string_list(recording.arguments, "features");
    let target = recording.column("target_column");
    let present = all_present(
        std::iter::once(recording.text("target_column")).chain(features.iter().copied()),
    );
    let value = if algorithm_of(recording.arguments) == "linear_regression" {
        format!("CAST({target} AS DOUBLE)")
    } else {
        format!("CAST({target} AS VARCHAR)")
    };
    format!(
        "SELECT {value} AS __arc_y, typeof({target}) AS __arc_type,\n         \
           {} AS __arc_x\n  \
         FROM {}\n  \
         WHERE {present}",
        feature_list(&features),
        from_ident(recording.on),
    )
}

fn train_linear_model_sql(recording: &Recording) -> String {
    let algorithm = algorithm_of(recording.arguments);
    let prelude = load_extensions_sql(&train_linear_model_extensions(recording));
    let body = match algorithm {
        "linear_regression" => linear_regression_sql(recording),
        "logistic_regression" => logistic_regression_sql(recording),
        "naive_bayes" => naive_bayes_sql(recording),
        _ => mlpack_sql(recording, algorithm),
    };
    format!("{prelude}{body}")
}

/// The coefficients of a `stats_duck` fit as `position` and `value`. It names the
/// features `x1`, `x2` and so on, and gives no estimate for one that repeats others.
const STATS_DUCK_TERMS: &str = "\
  SELECT CASE WHEN __arc_c.term = '(Intercept)' THEN 0 ELSE CAST(substr(__arc_c.term, 2) AS INTEGER) END AS __arc_position,\n         \
         coalesce(__arc_c.estimate, 0) AS __arc_value\n  \
  FROM (SELECT unnest(__arc_model.coefficients) AS __arc_c FROM __arc_checked)";

fn linear_regression_sql(recording: &Recording) -> String {
    format!(
        "CREATE OR REPLACE TABLE {} AS\n\
         WITH __arc_rows AS MATERIALIZED (\n  {}\n),\n\
         __arc_fit AS (SELECT lm_fit(__arc_y, __arc_x) AS __arc_model FROM __arc_rows),\n\
         __arc_checked AS (\n  \
           SELECT CASE WHEN __arc_model IS NULL\n              \
             THEN error('train-linear-model: too few complete rows to fit linear_regression; it needs more rows than features')\n              \
             ELSE __arc_model END AS __arc_model\n  \
           FROM __arc_fit\n\
         ),\n\
         __arc_terms AS (\n{STATS_DUCK_TERMS}\n),\n\
         __arc_params AS (\n  \
           SELECT CAST(NULL AS VARCHAR) AS __arc_class, __arc_position, __arc_value,\n         \
             CASE WHEN __arc_position = 0 THEN 'intercept' ELSE 'coefficient' END AS __arc_parameter\n  \
           FROM __arc_terms\n\
         )\n{}",
        quote_ident(recording.name),
        training_rows(recording),
        model_table_tail(recording, "stats_duck"),
    )
}

fn logistic_regression_sql(recording: &Recording) -> String {
    // The first class in order is the baseline, held at zero, so a logistic model
    // is a softmax of two classes and `apply-model` scores both alike.
    format!(
        "CREATE OR REPLACE TABLE {} AS\n\
         WITH __arc_rows AS MATERIALIZED (\n  {}\n),\n\
         __arc_classes AS MATERIALIZED (\n  \
           SELECT CASE WHEN count(DISTINCT __arc_y) <> 2\n              \
             THEN error('train-linear-model: logistic_regression needs exactly two classes and the target holds ' || count(DISTINCT __arc_y) || '; use softmax_regression, naive_bayes or linear_svm')\n              \
             ELSE min(__arc_y) END AS __arc_base,\n         \
             max(__arc_y) AS __arc_other\n  \
           FROM __arc_rows\n\
         ),\n\
         __arc_fit AS (\n  \
           SELECT glm_fit(CASE WHEN __arc_y = __arc_other THEN 1.0::DOUBLE ELSE 0.0::DOUBLE END, __arc_x, 'binomial') AS __arc_model\n  \
           FROM __arc_rows CROSS JOIN __arc_classes\n\
         ),\n\
         __arc_checked AS (\n  \
           SELECT CASE\n    \
             WHEN __arc_model IS NULL\n      \
             THEN error('train-linear-model: too few complete rows to fit logistic_regression; it needs more rows than features')\n    \
             WHEN __arc_model.separation OR NOT __arc_model.converged\n      \
             THEN error('train-linear-model: logistic_regression did not settle, because the features separate the two classes completely; use linear_svm or naive_bayes')\n    \
             ELSE __arc_model END AS __arc_model\n  \
           FROM __arc_fit\n\
         ),\n\
         __arc_terms AS (\n{STATS_DUCK_TERMS}\n),\n\
         __arc_params AS (\n  \
           SELECT unnest([__arc_base, __arc_other]) AS __arc_class, __arc_position,\n         \
             unnest([0.0::DOUBLE, __arc_value]) AS __arc_value,\n         \
             CASE WHEN __arc_position = 0 THEN 'intercept' ELSE 'coefficient' END AS __arc_parameter\n  \
           FROM __arc_terms CROSS JOIN __arc_classes\n\
         )\n{}",
        quote_ident(recording.name),
        training_rows(recording),
        model_table_tail(recording, "stats_duck"),
    )
}

/// An expression that is `expr`, or fails the run when the target holds fewer than
/// two classes, to be written in an aggregate over `__arc_rows`.
fn two_classes_or_error(algorithm: &str, expr: &str) -> String {
    format!(
        "CASE WHEN count(DISTINCT __arc_y) < 2 \
         THEN error('train-linear-model: {algorithm} needs at least two classes and the target holds ' || count(DISTINCT __arc_y)) \
         ELSE {expr} END"
    )
}

fn naive_bayes_sql(recording: &Recording) -> String {
    // Variances are widened by a billionth of the largest feature variance, as
    // scikit-learn's GaussianNB does, so a feature constant within a class can score.
    let n = string_list(recording.arguments, "features").len();
    format!(
        "CREATE OR REPLACE TABLE {} AS\n\
         WITH __arc_rows AS MATERIALIZED (\n  {}\n),\n\
         __arc_total AS MATERIALIZED (\n  \
           SELECT {} AS __arc_n FROM __arc_rows\n\
         ),\n\
         __arc_long AS MATERIALIZED (\n  \
           SELECT __arc_y, unnest(range(1, {n} + 1)) AS __arc_position, unnest(__arc_x) AS __arc_v FROM __arc_rows\n\
         ),\n\
         __arc_widen AS (\n  \
           SELECT greatest(1e-9 * max(__arc_var), 1e-300) AS __arc_eps\n  \
           FROM (SELECT var_pop(__arc_v) AS __arc_var FROM __arc_long GROUP BY __arc_position)\n\
         ),\n\
         __arc_params AS (\n  \
           SELECT __arc_y AS __arc_class, 0 AS __arc_position, 'log_prior' AS __arc_parameter,\n         \
             ln(count(*) / any_value(__arc_n)) AS __arc_value\n  \
           FROM __arc_rows CROSS JOIN __arc_total GROUP BY __arc_y\n  \
           UNION ALL\n  \
           SELECT __arc_y, __arc_position, 'mean', avg(__arc_v) FROM __arc_long GROUP BY __arc_y, __arc_position\n  \
           UNION ALL\n  \
           SELECT __arc_y, __arc_position, 'variance', var_pop(__arc_v) + any_value(__arc_eps)\n  \
           FROM __arc_long CROSS JOIN __arc_widen GROUP BY __arc_y, __arc_position\n\
         )\n{}",
        quote_ident(recording.name),
        training_rows(recording),
        two_classes_or_error("naive_bayes", "count(*)"),
        model_table_tail(recording, "duckdb"),
    )
}

/// `mlpack` reads its inputs and writes its model over a connection of its own, by
/// table name, so they stand in an in-memory database every connection sees, and
/// nothing of them is left in the Protocol's.
fn mlpack_sql(recording: &Recording, algorithm: &str) -> String {
    let features = string_list(recording.arguments, "features");
    let n = features.len();
    let columns: Vec<String> = (1..=n).map(|i| format!("__arc_x[{i}] AS x{i}")).collect();
    let regularisation = recording
        .arguments
        .get("regularisation")
        .map_or_else(|| "0.0001".to_string(), format_sql_number);
    let numbers = |key: &str, name: &str| {
        format!(
            "(SELECT list_transform(regexp_extract_all(json, '\"{name}\": (\\S+?),?\\n', 1), lambda s: CAST(s AS DOUBLE)) \
             FROM __arc_mlpack.main.model WHERE key = '{key}')"
        )
    };
    let list = |key: &str| {
        format!(
            "(SELECT from_json(json_extract(json, '$.parameters'), '[\"DOUBLE\"]') \
             FROM __arc_mlpack.main.model WHERE key = '{key}')"
        )
    };
    // softmax: a row per class, a column per term, the intercept first.
    // SVM: a row per term, the intercept last, a column per class, on features
    // scaled to their mean and deviation, which the coefficients are taken back from.
    let (function, matrix) = if algorithm == "softmax_regression" {
        (
            "mlpack_softmax_regression_fit",
            format!(
                "__arc_grid AS (\n  \
                   SELECT __arc_code, __arc_position, __arc_w[__arc_position * __arc_k + __arc_code + 1] AS __arc_value\n  \
                   FROM (SELECT {} AS __arc_w, (SELECT count(*) FROM __arc_mlpack.main.classes) AS __arc_k),\n       \
                     (SELECT __arc_code FROM __arc_mlpack.main.classes),\n       \
                     (SELECT unnest(range(0, {n} + 1)) AS __arc_position)\n\
                 )",
                numbers("model", "elem")
            ),
        )
    } else {
        (
            "mlpack_linear_svm_train",
            format!(
                "__arc_scaled AS MATERIALIZED (\n  \
                   SELECT __arc_code, __arc_position,\n         \
                     __arc_w[__arc_code * ({n} + 1) + CASE WHEN __arc_position = 0 THEN {n} + 1 ELSE __arc_position END] AS __arc_v,\n         \
                     __arc_mean[nullif(__arc_position, 0)] AS __arc_mean, __arc_sd[nullif(__arc_position, 0)] AS __arc_sd\n  \
                   FROM (SELECT {} AS __arc_w, {} AS __arc_mean, {} AS __arc_sd),\n       \
                     (SELECT __arc_code FROM __arc_mlpack.main.classes),\n       \
                     (SELECT unnest(range(0, {n} + 1)) AS __arc_position)\n\
                 ),\n\
                 __arc_grid AS (\n  \
                   SELECT __arc_code, 0 AS __arc_position,\n         \
                     sum(CASE WHEN __arc_position = 0 THEN __arc_v ELSE -__arc_v * __arc_mean / __arc_sd END) AS __arc_value\n  \
                   FROM __arc_scaled GROUP BY __arc_code\n  \
                   UNION ALL\n  \
                   SELECT __arc_code, __arc_position, __arc_v / __arc_sd FROM __arc_scaled WHERE __arc_position > 0\n\
                 )",
                numbers("model", "elem"),
                list("means"),
                list("stds"),
            ),
        )
    };
    format!(
        "SET mlpack_silent = true;\n\
         ATTACH IF NOT EXISTS ':memory:' AS __arc_mlpack;\n\
         CREATE OR REPLACE TABLE __arc_mlpack.main.rows AS\n  {}\n  LIMIT {MLPACK_MAX_ROWS} + 1;\n\
         CREATE OR REPLACE TABLE __arc_mlpack.main.classes AS\n\
         WITH __arc_rows AS (SELECT * FROM __arc_mlpack.main.rows),\n\
         __arc_checked AS (\n  \
           SELECT CASE WHEN count(*) > {MLPACK_MAX_ROWS}\n              \
             THEN error('train-linear-model: {algorithm} trains on at most {MLPACK_MAX_ROWS} rows and the table holds more; take a sample first, or use naive_bayes')\n              \
             ELSE {} END AS __arc_n\n  \
           FROM __arc_rows\n\
         )\n\
         SELECT __arc_y AS __arc_class, row_number() OVER (ORDER BY __arc_y) - 1 AS __arc_code\n\
         FROM (SELECT DISTINCT __arc_y FROM __arc_rows) CROSS JOIN __arc_checked WHERE __arc_n > 0;\n\
         CREATE OR REPLACE TABLE __arc_mlpack.main.coded AS\n\
         SELECT CAST(__arc_code AS DOUBLE) AS __arc_code, __arc_x\n\
         FROM __arc_mlpack.main.rows JOIN __arc_mlpack.main.classes ON __arc_class = __arc_y\n\
         ORDER BY __arc_code, __arc_x;\n\
         CREATE OR REPLACE TABLE __arc_mlpack.main.features AS SELECT {} FROM __arc_mlpack.main.coded;\n\
         CREATE OR REPLACE TABLE __arc_mlpack.main.labels AS SELECT __arc_code FROM __arc_mlpack.main.coded;\n\
         CREATE OR REPLACE TABLE __arc_mlpack.main.options AS SELECT 'lambda' AS name, '{regularisation}' AS value;\n\
         CREATE OR REPLACE TABLE __arc_mlpack.main.model (key VARCHAR, json VARCHAR);\n\
         CREATE OR REPLACE TABLE __arc_mlpack.main.fitted AS SELECT * FROM {function}('__arc_mlpack.main.features', '__arc_mlpack.main.labels', '__arc_mlpack.main.options', '__arc_mlpack.main.model');\n\
         CREATE OR REPLACE TABLE {} AS\n\
         WITH __arc_rows AS (SELECT * FROM __arc_mlpack.main.rows),\n\
         {matrix},\n\
         __arc_params AS (\n  \
           SELECT __arc_class, __arc_position, __arc_value,\n         \
             CASE WHEN __arc_position = 0 THEN 'intercept' ELSE 'coefficient' END AS __arc_parameter\n  \
           FROM __arc_grid JOIN __arc_mlpack.main.classes USING (__arc_code)\n\
         )\n{}\
         DETACH __arc_mlpack;\n",
        training_rows(recording),
        two_classes_or_error(algorithm, "count(*)"),
        columns.join(", "),
        quote_ident(recording.name),
        model_table_tail(recording, "mlpack"),
    )
}

// -------------------------------------------------------------- apply-model

fn apply_model_parameters() -> serde_json::Value {
    closed_object(
        serde_json::json!({
            "prediction_column": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "default": "prediction",
                "description": "Name of the prediction column added to every row. A regression predicts a \
                    DOUBLE; a classifier predicts a whole number, a boolean or text, as its target was. A row \
                    with a feature missing gets no prediction.",
            },
            "probability_column": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "description": "Name of a column added with the probability of the predicted class, for a \
                    logistic, softmax or naive Bayes model. The run fails on a model that gives none.",
            },
        }),
        &[],
    )
}

fn apply_model_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let prediction = arg_str(arguments, "prediction_column").unwrap_or("prediction");
    if arg_str(arguments, "probability_column")
        .is_some_and(|p| p.to_lowercase() == prediction.to_lowercase())
    {
        return Err(refused(format!(
            "`prediction_column` and `probability_column` of `{APPLY_MODEL}` cannot name the same column `{prediction}`"
        )));
    }
    Ok(())
}

fn apply_model_reads_checks(
    reads: &Reads,
    _: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    if reads.one("table").to_lowercase() == reads.one("model").to_lowercase() {
        return Err(refused(format!(
            "`{APPLY_MODEL}` scores one table with another: `table` and `model` are both `{}`",
            reads.one("table")
        )));
    }
    Ok(())
}

fn apply_model_sql(recording: &Recording) -> String {
    let step = quote_ident(recording.name);
    let table = from_ident(recording.on);
    let model = from_ident(recording.reads.one("model"));
    let prediction = arg_str(recording.arguments, "prediction_column").unwrap_or("prediction");
    let probability = arg_str(recording.arguments, "probability_column");
    let (probability_check, probability_select, probability_rename) = match probability {
        Some(column) => (
            "\n    WHEN min(algorithm) IN ('linear_regression', 'linear_svm') THEN error('apply-model: a ' || min(algorithm) || ' model gives no probability; leave out probability_column')",
            ", __arc_p.__arc_probability",
            format!(
                "ALTER TABLE {step} RENAME COLUMN __arc_probability TO {};\n",
                column_ident(column)
            ),
        ),
        None => ("", "", String::new()),
    };
    let known: Vec<String> = LINEAR_ALGORITHMS.iter().map(|a| sql_literal(a)).collect();
    // The model names its features, so they are not known until the run: the two
    // variables hand their names, and the prediction's type, to `COLUMNS`.
    format!(
        "SET VARIABLE __arc_features = (\n  \
           SELECT CASE\n    \
             WHEN count(DISTINCT algorithm) <> 1 OR min(algorithm) NOT IN ({}) THEN error('apply-model: the model table does not hold one model train-linear-model made'){probability_check}\n    \
             ELSE list(DISTINCT lower(feature)) FILTER (feature IS NOT NULL) END\n  \
           FROM {model}\n\
         );\n\
         SET VARIABLE __arc_type = (\n  \
           SELECT CASE\n    \
             WHEN min(algorithm) = 'linear_regression' THEN '__arc_double'\n    \
             WHEN min(target_type) IN ('TINYINT', 'SMALLINT', 'INTEGER', 'BIGINT', 'UTINYINT', 'USMALLINT', 'UINTEGER') THEN '__arc_bigint'\n    \
             WHEN min(target_type) IN ('UBIGINT', 'HUGEINT') THEN '__arc_hugeint'\n    \
             WHEN min(target_type) = 'UHUGEINT' THEN '__arc_uhugeint'\n    \
             WHEN min(target_type) = 'BOOLEAN' THEN '__arc_boolean'\n    \
             ELSE '__arc_varchar' END\n  \
           FROM {model}\n\
         );\n\
         SET VARIABLE __arc_missing = (\n\
         SELECT CASE WHEN len(__arc_missing) > 0\n       \
           THEN error('apply-model: the table lacks columns the model learned from: ' || array_to_string(__arc_missing, ', ')) END\n\
         FROM (\n  \
           SELECT list_sort(list_filter(getvariable('__arc_features'), lambda f: NOT list_contains(__arc_have, f))) AS __arc_missing\n  \
           FROM (SELECT list(lower(column_name)) AS __arc_have FROM (DESCRIBE SELECT * FROM {table}))\n\
         ));\n\
         BEGIN TRANSACTION;\n\
         CREATE OR REPLACE TABLE {step} AS\n\
         WITH __arc_t AS MATERIALIZED (SELECT row_number() OVER () AS __arc_rn, * FROM {table}),\n\
         __arc_x AS (\n  \
           SELECT __arc_rn, CAST(COLUMNS(lambda c: list_contains(getvariable('__arc_features'), lower(c))) AS DOUBLE) FROM __arc_t\n\
         ),\n\
         __arc_long AS (\n  \
           SELECT __arc_rn, lower(__arc_feature) AS __arc_feature, __arc_v\n  \
           FROM (UNPIVOT __arc_x ON COLUMNS(* EXCLUDE (__arc_rn)) INTO NAME __arc_feature VALUE __arc_v)\n\
         ),\n\
         __arc_whole AS (\n  \
           SELECT __arc_rn FROM __arc_long GROUP BY __arc_rn HAVING count(*) = len(getvariable('__arc_features'))\n\
         ),\n\
         __arc_base AS (SELECT class, sum(value) AS __arc_b FROM {model} WHERE feature IS NULL GROUP BY class),\n\
         __arc_weights AS (\n  \
           SELECT class, lower(feature) AS __arc_feature,\n         \
             max(value) FILTER (parameter = 'coefficient') AS __arc_coefficient,\n         \
             max(value) FILTER (parameter = 'mean') AS __arc_mean,\n         \
             max(value) FILTER (parameter = 'variance') AS __arc_variance\n  \
           FROM {model} WHERE feature IS NOT NULL GROUP BY class, lower(feature)\n\
         ),\n\
         __arc_scores AS (\n  \
           SELECT __arc_rn, w.class AS __arc_class,\n         \
             any_value(__arc_b) + sum(CASE WHEN __arc_coefficient IS NOT NULL THEN __arc_coefficient * __arc_v\n           \
               ELSE -0.5 * ln(2 * pi() * __arc_variance) - (__arc_v - __arc_mean) ** 2 / (2 * __arc_variance) END) AS __arc_score\n  \
           FROM __arc_long SEMI JOIN __arc_whole USING (__arc_rn)\n  \
           JOIN __arc_weights w USING (__arc_feature)\n  \
           JOIN __arc_base b ON b.class IS NOT DISTINCT FROM w.class\n  \
           GROUP BY __arc_rn, w.class\n\
         ),\n\
         __arc_best AS (\n  \
           SELECT __arc_rn, max(__arc_score) AS __arc_top,\n         \
             first(__arc_class ORDER BY __arc_score DESC, __arc_class) AS __arc_class\n  \
           FROM __arc_scores GROUP BY __arc_rn\n\
         ),\n\
         __arc_typed AS (\n  \
           SELECT __arc_rn, any_value(__arc_top) AS __arc_double,\n         \
             TRY_CAST(any_value(b.__arc_class) AS BIGINT) AS __arc_bigint,\n         \
             TRY_CAST(any_value(b.__arc_class) AS HUGEINT) AS __arc_hugeint,\n         \
             TRY_CAST(any_value(b.__arc_class) AS UHUGEINT) AS __arc_uhugeint,\n         \
             TRY_CAST(any_value(b.__arc_class) AS BOOLEAN) AS __arc_boolean,\n         \
             any_value(b.__arc_class) AS __arc_varchar,\n         \
             1 / sum(exp(__arc_score - __arc_top)) AS __arc_share\n  \
           FROM __arc_scores JOIN __arc_best b USING (__arc_rn) GROUP BY __arc_rn\n\
         ),\n\
         __arc_p AS (\n  \
           SELECT __arc_rn AS __arc_row, __arc_share AS __arc_probability,\n         \
             COLUMNS(lambda c: c = getvariable('__arc_type')) AS __arc_prediction\n  \
           FROM __arc_typed\n\
         )\n\
         SELECT __arc_t.* EXCLUDE (__arc_rn), __arc_p.__arc_prediction{probability_select}\n\
         FROM __arc_t LEFT JOIN __arc_p ON __arc_p.__arc_row = __arc_t.__arc_rn\n\
         ORDER BY __arc_t.__arc_rn;\n\
         ALTER TABLE {step} RENAME COLUMN __arc_prediction TO {};\n\
         {probability_rename}\
         COMMIT;\n",
        known.join(", "),
        column_ident(prediction),
    )
}

// ------------------------------------------------------------- cluster-rows

fn cluster_rows_parameters() -> serde_json::Value {
    closed_object(
        serde_json::json!({
            "features": features_schema(
                "The numeric columns rows are compared by, with Euclidean distance. A row missing one is kept and put in no cluster."
            ),
            "method": {
                "type": "string",
                "enum": CLUSTER_METHODS,
                "default": CLUSTER_METHODS[0],
                "description": "`kmeans` splits rows around `clusters` centres; `hierarchical` joins the \
                    nearest rows and groups until `clusters` remain, on at most 10,000 rows; `dbscan` finds \
                    dense groups of any shape and number, and leaves outlying rows in none.",
            },
            "clusters": {
                "type": "integer",
                "minimum": 1,
                "description": "How many clusters to make. Required by `kmeans` and `hierarchical`.",
            },
            "linkage": {
                "type": "string",
                "enum": LINKAGES,
                "default": LINKAGES[0],
                "description": "How `hierarchical` measures the distance between two groups: the `average` \
                    over their pairs of rows, the farthest pair (`complete`) or the nearest (`single`).",
            },
            "radius": {
                "type": "number",
                "exclusiveMinimum": 0,
                "description": "How near two rows must be to be neighbours. Required by `dbscan`.",
            },
            "min_points": {
                "type": "integer",
                "minimum": 1,
                "default": 5,
                "description": "How many rows within `radius`, itself included, make a row the core of a `dbscan` cluster.",
            },
            "starts": {
                "type": "integer",
                "minimum": 1,
                "maximum": 100,
                "default": 10,
                "description": "How many sets of starting centres `kmeans` tries, keeping the tightest result.",
            },
            "seed": {
                "type": "integer",
                "minimum": 0,
                "default": 1,
                "description": "Picks the starting centres of `kmeans`. The same seed and rows give the same clusters.",
            },
            "standardise": {
                "type": "boolean",
                "default": false,
                "description": "When `true`, scales each feature to its mean and sample standard deviation first, \
                    so that a feature in large units does not outweigh the rest.",
            },
            "cluster_column": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "default": "cluster",
                "description": "Name of the cluster number column added to every row, counting from 1 in the \
                    order clusters first appear.",
            },
        }),
        &["features"],
    )
}

fn cluster_rows_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    check_no_duplicate_columns(
        CLUSTER_ROWS,
        "features",
        &string_list(arguments, "features"),
    )?;
    let method = arg_str(arguments, "method").unwrap_or(CLUSTER_METHODS[0]);
    let context = format!("with `method: \"{method}\"`");
    let (needs, forbids): (&str, &[&str]) = match method {
        "kmeans" => ("clusters", &["linkage", "radius", "min_points"]),
        "hierarchical" => ("clusters", &["radius", "min_points", "starts", "seed"]),
        _ => ("radius", &["clusters", "linkage", "starts", "seed"]),
    };
    require_arg(CLUSTER_ROWS, &context, arguments, needs)?;
    forbid_args(CLUSTER_ROWS, &context, arguments, forbids)
}

fn arg_u64(recording: &Recording, key: &str, default: u64) -> u64 {
    recording
        .arguments
        .get(key)
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(default)
}

fn cluster_rows_sql(recording: &Recording) -> String {
    let step = quote_ident(recording.name);
    let features = string_list(recording.arguments, "features");
    let present = all_present(features.iter().copied());
    let points = if arg_bool(recording.arguments, "standardise", false) {
        let scaled: Vec<String> = features
            .iter()
            .map(|c| {
                let v = format!("CAST({} AS DOUBLE)", column_ident(c));
                format!(
                    "({v} - avg({v}) OVER ()) / coalesce(nullif(stddev_samp({v}) OVER (), 0), 1)"
                )
            })
            .collect();
        format!("[{}]", scaled.join(",\n         "))
    } else {
        feature_list(&features)
    };
    let method = match arg_str(recording.arguments, "method").unwrap_or(CLUSTER_METHODS[0]) {
        "kmeans" => kmeans_ctes(recording, features.len()),
        "hierarchical" => hierarchical_ctes(recording),
        _ => dbscan_ctes(recording),
    };
    format!(
        "BEGIN TRANSACTION;\n\
         CREATE OR REPLACE TABLE {step} AS\n\
         WITH RECURSIVE\n\
         __arc_t AS MATERIALIZED (SELECT row_number() OVER () AS __arc_rn, * FROM {}),\n\
         __arc_x AS MATERIALIZED (\n  \
           SELECT __arc_rn AS rn, {points} AS v\n  \
           FROM __arc_t WHERE {present}\n\
         ),\n\
         {method},\n\
         __arc_numbers AS (\n  \
           SELECT label, row_number() OVER (ORDER BY min(rn)) AS __arc_cluster FROM __arc_labels GROUP BY label\n\
         ),\n\
         __arc_c AS (SELECT rn, __arc_cluster FROM __arc_labels JOIN __arc_numbers USING (label))\n\
         SELECT __arc_t.* EXCLUDE (__arc_rn), __arc_c.__arc_cluster\n\
         FROM __arc_t LEFT JOIN __arc_c ON __arc_c.rn = __arc_t.__arc_rn\n\
         ORDER BY __arc_t.__arc_rn;\n\
         ALTER TABLE {step} RENAME COLUMN __arc_cluster TO {};\n\
         COMMIT;\n",
        from_ident(recording.on),
        column_ident(arg_str(recording.arguments, "cluster_column").unwrap_or("cluster")),
    )
}

/// k-means: each start picks its first centre at random and each next one with a
/// chance in proportion to its squared distance from those picked (k-means++), by
/// the smallest of `-ln(u) / gap`; then rows go to their nearest centre and centres
/// to their rows' mean until the total squared distance settles.
fn kmeans_ctes(recording: &Recording, dimensions: usize) -> String {
    let k = arg_u64(recording, "clusters", 1);
    let starts = arg_u64(recording, "starts", 10);
    let seed = arg_u64(recording, "seed", 1);
    let mean: Vec<String> = (1..=dimensions).map(|i| format!("avg(v[{i}])")).collect();
    format!(
        "__arc_checked AS MATERIALIZED (\n  \
           SELECT CASE WHEN count(DISTINCT v) < {k}\n              \
             THEN error('cluster-rows: {k} clusters need at least {k} different rows and the table holds ' || count(DISTINCT v)) ELSE {k} END AS k\n  \
           FROM __arc_x\n\
         ),\n\
         __arc_seeds(start, picked, centres) AS (\n  \
           SELECT start, 1, [arg_min(v, (hash({seed}, start, 0, rn), rn))]\n  \
           FROM range({starts}) r(start), __arc_x GROUP BY start\n  \
           UNION ALL\n  \
           SELECT start, picked + 1, list_append(any_value(centres), arg_min(v, (\n           \
             CASE WHEN gap > 0 THEN -ln((hash({seed}, start, picked, rn) % 1000000007 + 1) / 1000000009.0) / gap ELSE 'inf'::DOUBLE END,\n           \
             hash({seed}, start, picked, rn), rn)))\n  \
           FROM (\n    \
             SELECT start, picked, centres, rn, v,\n           \
               list_min(list_transform(centres, lambda c: list_distance(v, c))) ** 2 AS gap\n    \
             FROM __arc_seeds, __arc_x, __arc_checked WHERE picked < k\n  \
           ) GROUP BY start, picked\n\
         ),\n\
         __arc_rounds(start, round, centres, cost, done) AS (\n  \
           SELECT start, 0, centres, 'inf'::DOUBLE, false FROM __arc_seeds, __arc_checked WHERE picked = k\n  \
           UNION ALL\n  \
           SELECT start, round + 1, list(coalesce(mean, centres[label]) ORDER BY label), sum(within),\n         \
             any_value(cost) - sum(within) <= 1e-9 * sum(within) OR round + 1 >= {KMEANS_MAX_ROUNDS}\n  \
           FROM (\n    \
             SELECT g.*, a.mean, a.within\n    \
             FROM (SELECT start, round, centres, cost, unnest(range(1, {k} + 1)) AS label FROM __arc_rounds WHERE NOT done) g\n    \
             LEFT JOIN (\n      \
               SELECT start, label, [{}] AS mean, sum(near * near) AS within\n      \
               FROM (\n        \
                 SELECT start, v, list_min(gaps) AS near, list_position(gaps, list_min(gaps)) AS label\n        \
                 FROM (SELECT start, v, list_transform(centres, lambda c: list_distance(v, c)) AS gaps FROM __arc_rounds, __arc_x WHERE NOT done)\n      \
               ) GROUP BY start, label\n    \
             ) a ON a.start = g.start AND a.label = g.label\n  \
           ) GROUP BY start, round\n\
         ),\n\
         __arc_best AS MATERIALIZED (SELECT centres FROM __arc_rounds WHERE done ORDER BY cost, start LIMIT 1),\n\
         __arc_labels AS MATERIALIZED (\n  \
           SELECT rn, list_position(gaps, list_min(gaps)) AS label\n  \
           FROM (SELECT rn, list_transform(centres, lambda c: list_distance(v, c)) AS gaps FROM __arc_x, __arc_best)\n\
         )",
        mean.join(", "),
    )
}

/// Hierarchical clustering: every round joins each pair of groups that are each
/// other's nearest, which for these three linkages makes the same tree as joining
/// one pair at a time, in far fewer rounds; the tree is then cut by dropping its
/// `clusters - 1` highest joins. `pairs` counts the pairs of rows a distance covers.
fn hierarchical_ctes(recording: &Recording) -> String {
    let k = arg_u64(recording, "clusters", 1);
    let combined = match arg_str(recording.arguments, "linkage").unwrap_or(LINKAGES[0]) {
        "single" => "min(gap)",
        "complete" => "max(gap)",
        _ => "sum(gap * pairs) / sum(pairs)",
    };
    format!(
        "__arc_checked AS MATERIALIZED (\n  \
           SELECT CASE\n    \
             WHEN count(*) < {k} THEN error('cluster-rows: {k} clusters need at least {k} rows and the table holds ' || count(*))\n    \
             WHEN count(*) > {HIERARCHICAL_MAX_ROWS} THEN error('cluster-rows: hierarchical clusters at most {HIERARCHICAL_MAX_ROWS} rows and the table holds ' || count(*) || '; use kmeans or dbscan, or take a sample first')\n    \
             ELSE count(*) END AS n\n  \
           FROM __arc_x\n\
         ),\n\
         __arc_tree(joined, a, b, gap, pairs, round) AS (\n  \
           SELECT false, x.rn, y.rn, list_distance(x.v, y.v), 1::DOUBLE, 0\n  \
           FROM __arc_checked, __arc_x x JOIN __arc_x y ON x.rn < y.rn WHERE n > 0\n  \
           UNION ALL\n  \
           SELECT * FROM (\n    \
             WITH live AS MATERIALIZED (SELECT a, b, gap, pairs, round FROM __arc_tree WHERE NOT joined),\n    \
             nearest AS (\n      \
               SELECT side, min_by((a, b), (gap, a, b)) AS pair\n      \
               FROM (SELECT a AS side, a, b, gap FROM live UNION ALL SELECT b, a, b, gap FROM live) GROUP BY side\n    \
             ),\n    \
             mutual AS MATERIALIZED (SELECT pair[1] AS a, pair[2] AS b FROM nearest GROUP BY pair HAVING count(*) = 2),\n    \
             moved AS (\n      \
               SELECT coalesce(ma.a, live.a) AS a, coalesce(mb.a, live.b) AS b, gap, pairs, round\n      \
               FROM live LEFT JOIN mutual ma ON ma.b = live.a LEFT JOIN mutual mb ON mb.b = live.b\n    \
             )\n    \
             SELECT true, live.a, live.b, gap, pairs, round + 1 FROM live JOIN mutual ON mutual.a = live.a AND mutual.b = live.b\n    \
             UNION ALL\n    \
             SELECT false, least(a, b) AS low, greatest(a, b) AS high, {combined}, sum(pairs), any_value(round) + 1\n    \
             FROM moved WHERE a <> b GROUP BY low, high\n  \
           )\n\
         ),\n\
         __arc_kept AS MATERIALIZED (\n  \
           SELECT a, b FROM __arc_tree WHERE joined ORDER BY gap, round, a, b LIMIT (SELECT n - {k} FROM __arc_checked)\n\
         ),\n\
         __arc_climb(rn, top) AS (\n  \
           SELECT rn, rn FROM __arc_x\n  \
           UNION ALL\n  \
           SELECT c.rn, j.a FROM __arc_climb c JOIN __arc_kept j ON j.b = c.top\n\
         ),\n\
         __arc_labels AS MATERIALIZED (SELECT rn, min(top) AS label FROM __arc_climb GROUP BY rn)"
    )
}

/// DBSCAN: core rows within `radius` of each other share a cluster, and a row that
/// is not core joins the first cluster with a core row within `radius` of it.
fn dbscan_ctes(recording: &Recording) -> String {
    let radius = recording
        .arguments
        .get("radius")
        .map_or_else(|| "0".to_string(), format_sql_number);
    let min_points = arg_u64(recording, "min_points", 5);
    format!(
        "__arc_near AS MATERIALIZED (\n  \
           SELECT x.rn AS a, y.rn AS b FROM __arc_x x JOIN __arc_x y ON list_distance(x.v, y.v) <= {radius}\n\
         ),\n\
         __arc_core AS MATERIALIZED (SELECT a AS rn FROM __arc_near GROUP BY a HAVING count(*) >= {min_points}),\n\
         __arc_edges AS MATERIALIZED (\n  \
           SELECT a, b FROM __arc_near SEMI JOIN __arc_core c ON c.rn = a SEMI JOIN __arc_core d ON d.rn = b WHERE a <> b\n\
         ),\n\
         __arc_groups(rn, label) USING KEY (rn) AS (\n  \
           SELECT rn, rn FROM __arc_core\n  \
           UNION\n  \
           SELECT e.b, min(g.label)\n  \
           FROM __arc_groups g JOIN __arc_edges e ON e.a = g.rn\n  \
           JOIN recurring.__arc_groups now ON now.rn = e.b\n  \
           WHERE g.label < now.label GROUP BY e.b\n\
         ),\n\
         __arc_labels AS MATERIALIZED (\n  \
           SELECT rn, label FROM __arc_groups\n  \
           UNION ALL\n  \
           SELECT b, min(label) FROM __arc_near JOIN __arc_groups ON __arc_groups.rn = a\n  \
           ANTI JOIN __arc_core c ON c.rn = b GROUP BY b\n\
         )"
    )
}

// ------------------------------------------- test-means, -groups and -counts

fn test_means_parameters() -> serde_json::Value {
    closed_object(
        serde_json::json!({
            "value_column": column_schema("The numeric column tested."),
            "kind": {
                "type": "string",
                "enum": MEANS_KINDS,
                "default": MEANS_KINDS[0],
                "description": "`two_sample` compares the two groups `group_column` holds; `paired` compares \
                    `value_column` with `other_column` on the same row; `one_sample` compares `value_column` \
                    with `mean`.",
            },
            "group_column": column_schema(
                "The column holding exactly two groups, for `two_sample`. The difference is the first group in order less the second."
            ),
            "other_column": column_schema("The second numeric column, for `paired`."),
            "mean": {
                "type": "number",
                "default": 0,
                "description": "The mean `one_sample` tests against.",
            },
            "equal_variances": {
                "type": "boolean",
                "default": false,
                "description": "For `two_sample`: `true` runs Student's test, which takes the groups to vary \
                    equally; `false` runs Welch's, which does not.",
            },
            "alternative": {
                "type": "string",
                "enum": ALTERNATIVES,
                "default": ALTERNATIVES[0],
                "description": "What the test looks for: a difference either way, or only a `less` or a \
                    `greater` one.",
            },
            "confidence": {
                "type": "number",
                "exclusiveMinimum": 0,
                "exclusiveMaximum": 1,
                "default": 0.95,
                "description": "The confidence level of `ci_lower` and `ci_upper`, the interval around the difference.",
            },
        }),
        &["value_column"],
    )
}

fn test_means_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let kind = arg_str(arguments, "kind").unwrap_or(MEANS_KINDS[0]);
    let context = format!("with `kind: \"{kind}\"`");
    let (needs, forbids): (Option<&str>, &[&str]) = match kind {
        "two_sample" => (Some("group_column"), &["other_column", "mean"]),
        "paired" => (
            Some("other_column"),
            &["group_column", "mean", "equal_variances"],
        ),
        _ => (None, &["group_column", "other_column", "equal_variances"]),
    };
    forbid_args(TEST_MEANS, &context, arguments, forbids)?;
    if let Some(key) = needs {
        require_arg(TEST_MEANS, &context, arguments, key)?;
        check_disjoint_columns(
            TEST_MEANS,
            "value_column",
            &[arg_str(arguments, "value_column").unwrap_or_default()],
            key,
            &[arg_str(arguments, key).unwrap_or_default()],
        )?;
    }
    Ok(())
}

fn test_means_sql(recording: &Recording) -> String {
    let step = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let value = format!("CAST({} AS DOUBLE)", recording.column("value_column"));
    let number = |key: &str, default: &str| {
        recording
            .arguments
            .get(key)
            .map_or_else(|| default.to_string(), format_sql_number)
    };
    let tail = format!(
        "1 - {}, '{}'",
        number("confidence", "0.95"),
        arg_str(recording.arguments, "alternative")
            .unwrap_or(ALTERNATIVES[0])
            .replace('_', "-"),
    );
    // Each arm gives the rows, the test, the count that must reach two and what
    // names the sides.
    let kind = arg_str(recording.arguments, "kind").unwrap_or(MEANS_KINDS[0]);
    let (rows, test, enough, sides) = match kind {
        "two_sample" => {
            let group = recording.column("group_column");
            (
                format!(
                    "__arc_all AS MATERIALIZED (\n  \
                       SELECT CAST({group} AS VARCHAR) AS __arc_g, {value} AS __arc_v FROM {from}\n  \
                       WHERE {group} IS NOT NULL AND {} IS NOT NULL\n\
                     ),\n\
                     __arc_sides AS MATERIALIZED (\n  \
                       SELECT CASE WHEN count(DISTINCT __arc_g) <> 2\n              \
                         THEN error('test-means: a two_sample test needs exactly two groups and the column holds ' || count(DISTINCT __arc_g) || '; use test-groups for more')\n              \
                         ELSE min(__arc_g) END AS __arc_first, max(__arc_g) AS __arc_second\n  \
                       FROM __arc_all\n\
                     ),\n\
                     __arc_rows AS (\n  \
                       SELECT CASE WHEN __arc_g = __arc_first THEN __arc_v END AS __arc_a,\n         \
                         CASE WHEN __arc_g = __arc_second THEN __arc_v END AS __arc_b,\n         \
                         __arc_first, __arc_second\n  \
                       FROM __arc_all CROSS JOIN __arc_sides\n\
                     )",
                    recording.column("value_column"),
                ),
                format!(
                    "ttest_2samp(__arc_a, __arc_b, {}, {tail})",
                    arg_bool(recording.arguments, "equal_variances", false)
                ),
                "least(count(__arc_a), count(__arc_b))",
                "any_value(__arc_first) AS first_side, any_value(__arc_second) AS second_side",
            )
        }
        "paired" => {
            let other = recording.column("other_column");
            (
                format!(
                    "__arc_rows AS (\n  \
                       SELECT {value} AS __arc_a, CAST({other} AS DOUBLE) AS __arc_b FROM {from}\n  \
                       WHERE {} IS NOT NULL AND {other} IS NOT NULL\n\
                     )",
                    recording.column("value_column"),
                ),
                format!("ttest_paired(__arc_a, __arc_b, {tail})"),
                "count(__arc_a)",
                "",
            )
        }
        _ => (
            format!(
                "__arc_rows AS (SELECT {value} AS __arc_a, {}::DOUBLE AS __arc_b FROM {from} WHERE {} IS NOT NULL)",
                number("mean", "0"),
                recording.column("value_column"),
            ),
            format!("ttest_1samp(__arc_a, {}, {tail})", number("mean", "0")),
            "count(__arc_a)",
            "",
        ),
    };
    // A one-sample test's second side is a set value, which no rows hold.
    let second_n = if kind == "one_sample" {
        "CAST(NULL AS BIGINT)"
    } else {
        "count(__arc_b)"
    };
    let names = if sides.is_empty() {
        let second = match arg_str(recording.arguments, "other_column") {
            Some(other) => sql_literal(other),
            None => format!("'{}'", number("mean", "0")),
        };
        format!(
            "{} AS first_side, {second} AS second_side",
            sql_literal(recording.text("value_column"))
        )
    } else {
        sides.to_string()
    };
    format!(
        "{}CREATE OR REPLACE TABLE {step} AS\n\
         WITH {rows},\n\
         __arc_test AS (\n  \
           SELECT {names},\n         \
             avg(__arc_a) AS first_mean, avg(__arc_b) AS second_mean, count(__arc_a) AS first_n, {second_n} AS second_n,\n         \
             CASE WHEN {enough} < 2 THEN error('test-means: a t-test needs at least two values on each side') END AS __arc_enough,\n         \
             {test} AS __arc_r\n  \
           FROM __arc_rows\n\
         )\n\
         SELECT __arc_r.test_type AS test, first_side, second_side, first_mean, second_mean, first_n, second_n,\n       \
           __arc_r.mean_diff AS mean_difference, __arc_r.t_statistic, __arc_r.df, __arc_r.p_value,\n       \
           replace(__arc_r.alternative, '-', '_') AS alternative, __arc_r.ci_lower, __arc_r.ci_upper, __arc_r.cohens_d\n\
         FROM __arc_test WHERE __arc_enough IS NULL;\n",
        load_extensions_sql(&["stats_duck"]),
    )
}

fn test_groups_parameters() -> serde_json::Value {
    closed_object(
        serde_json::json!({
            "value_column": column_schema("The numeric column tested."),
            "group_column": column_schema("The column naming each row's group; two groups or more."),
        }),
        &["value_column", "group_column"],
    )
}

fn test_groups_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    check_disjoint_columns(
        TEST_GROUPS,
        "value_column",
        &[arg_str(arguments, "value_column").unwrap_or_default()],
        "group_column",
        &[arg_str(arguments, "group_column").unwrap_or_default()],
    )
}

/// One test over the whole table, its result struct spread over one row's columns.
fn one_test_sql(recording: &Recording, test: &str, refusal: &str) -> String {
    format!(
        "{}CREATE OR REPLACE TABLE {} AS\n\
         SELECT * RENAME (test_type AS test) FROM (\n  \
           SELECT unnest(CASE WHEN __arc_r IS NULL THEN error('{refusal}') ELSE __arc_r END)\n  \
           FROM (SELECT {test} AS __arc_r FROM {})\n\
         );\n",
        load_extensions_sql(&["stats_duck"]),
        quote_ident(recording.name),
        from_ident(recording.on),
    )
}

fn test_groups_sql(recording: &Recording) -> String {
    one_test_sql(
        recording,
        &format!(
            "anova_oneway(CAST({} AS DOUBLE), CAST({} AS VARCHAR))",
            recording.column("value_column"),
            recording.column("group_column"),
        ),
        "test-groups: the test needs at least two groups, and more values than groups",
    )
}

fn test_counts_parameters() -> serde_json::Value {
    closed_object(
        serde_json::json!({
            "category_column": column_schema("The category column tested."),
            "kind": {
                "type": "string",
                "enum": COUNTS_KINDS,
                "default": COUNTS_KINDS[0],
                "description": "`independence` tests whether `category_column` and `other_column` are related; \
                    `goodness_of_fit` tests whether the rows are spread evenly over the categories present.",
            },
            "other_column": column_schema("The second category column, for `independence`."),
            "continuity_correction": {
                "type": "boolean",
                "default": false,
                "description": "For `independence`: `true` applies Yates' correction to a table of two by two \
                    categories. A larger table is never corrected.",
            },
        }),
        &["category_column"],
    )
}

fn test_counts_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let kind = arg_str(arguments, "kind").unwrap_or(COUNTS_KINDS[0]);
    let context = format!("with `kind: \"{kind}\"`");
    if kind == "goodness_of_fit" {
        return forbid_args(
            TEST_COUNTS,
            &context,
            arguments,
            &["other_column", "continuity_correction"],
        );
    }
    require_arg(TEST_COUNTS, &context, arguments, "other_column")?;
    check_disjoint_columns(
        TEST_COUNTS,
        "category_column",
        &[arg_str(arguments, "category_column").unwrap_or_default()],
        "other_column",
        &[arg_str(arguments, "other_column").unwrap_or_default()],
    )
}

fn test_counts_sql(recording: &Recording) -> String {
    let category = format!("CAST({} AS VARCHAR)", recording.column("category_column"));
    if arg_str(recording.arguments, "kind") == Some("goodness_of_fit") {
        return one_test_sql(
            recording,
            &format!("chisq_goodness_of_fit({category})"),
            "test-counts: the test needs at least two categories",
        );
    }
    one_test_sql(
        recording,
        &format!(
            "chisq_independence({category}, CAST({} AS VARCHAR), {})",
            recording.column("other_column"),
            arg_bool(recording.arguments, "continuity_correction", false),
        ),
        "test-counts: the test needs at least two categories in each column",
    )
}
