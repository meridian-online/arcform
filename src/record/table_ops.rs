//! Table-shaping and correlation catalogue operations: `pivot-table`,
//! `unpivot-table`, `transpose-table`, `rollup-rows`, `window-column`,
//! `normalise-table`, `split-table`, and `correlate-columns`.
//!
//! Kept in a private submodule of `record` so `src/record.rs` stays focused on
//! the recording pipeline (shared probes live in `src/record/arguments.rs`)
//! while every catalogue entry still flows through one `CATALOGUE` table.

use std::collections::HashSet;

use super::*;

pub(super) const PIVOT_TABLE: &str = "pivot-table";
pub(super) const UNPIVOT_TABLE: &str = "unpivot-table";
pub(super) const TRANSPOSE_TABLE: &str = "transpose-table";
pub(super) const ROLLUP_ROWS: &str = "rollup-rows";
pub(super) const WINDOW_COLUMN: &str = "window-column";
pub(super) const NORMALISE_TABLE: &str = "normalise-table";
pub(super) const SPLIT_TABLE: &str = "split-table";
pub(super) const CORRELATE_COLUMNS: &str = "correlate-columns";

const UNPIVOT_NULLS: [&str; 2] = ["exclude", "include"];
const ROLLUP_MODES: [&str; 3] = ["rollup", "cube", "grouping_sets"];
const SPLIT_MODES: [&str; 4] = ["by_key", "by_size", "by_parts", "by_condition"];
const SPLIT_BRANCHES: [&str; 3] = ["all", "matching", "remainder"];
const CORRELATION_METHODS: [&str; 5] = [
    "pearson",
    "spearman",
    "covariance_sample",
    "covariance_population",
    "crosstab",
];
const CORRELATION_SHAPES: [&str; 2] = ["pairs", "matrix"];

pub(super) const PIVOT_TABLE_OP: Operation = Operation {
    long_name: PIVOT_TABLE,
    stage: Stage::Shape,
    summary: "Reshapes a table from long to wide by turning values of key columns into new columns with DuckDB `PIVOT`.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose rows are pivoted into columns.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column of the table, which `on`, `values` or `group_by` may name.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: pivot_table_parameters,
    sql: pivot_table_sql,
    recognised: None,
    checks: Some(pivot_table_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const UNPIVOT_TABLE_OP: Operation = Operation {
    long_name: UNPIVOT_TABLE,
    stage: Stage::Shape,
    summary: "Reshapes a table from wide to long by melting chosen columns into name and value rows with DuckDB `UNPIVOT`.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose columns are unpivoted into rows.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column of the table, which `columns` may name with others.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: unpivot_table_parameters,
    sql: unpivot_table_sql,
    recognised: None,
    checks: Some(unpivot_table_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const TRANSPOSE_TABLE_OP: Operation = Operation {
    long_name: TRANSPOSE_TABLE,
    stage: Stage::Shape,
    summary: "Swaps rows and columns of a table by unpivoting selected columns and pivoting them across row headers.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose rows and columns are swapped.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column of the table, which `header_column` or `columns` may name.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: transpose_table_parameters,
    sql: transpose_table_sql,
    recognised: None,
    checks: Some(transpose_table_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const ROLLUP_ROWS_OP: Operation = Operation {
    long_name: ROLLUP_ROWS,
    stage: Stage::Shape,
    summary: "Summarises a table with subtotals and grand totals using SQL `GROUP BY ROLLUP`, `CUBE` or `GROUPING SETS`.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose rows are summarised with subtotals.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column of the table, which `group_by` or `aggregates` may name.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: rollup_rows_parameters,
    sql: rollup_rows_sql,
    recognised: None,
    checks: Some(rollup_rows_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const WINDOW_COLUMN_OP: Operation = Operation {
    long_name: WINDOW_COLUMN,
    stage: Stage::Shape,
    summary: "Adds one column computed over a SQL window (`OVER`), keeping every other column and every row.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table a window column is added to.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column of the table, which `expression`, `partition_by` or `order_by` may name.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: window_column_parameters,
    sql: window_column_sql,
    recognised: None,
    checks: Some(window_column_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const NORMALISE_TABLE_OP: Operation = Operation {
    long_name: NORMALISE_TABLE,
    stage: Stage::Shape,
    summary: "Groups rows by key columns and gathers a column's values into numbered positional columns using DuckDB `list()` indexing.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose row groups are flattened into numbered columns.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column of the table, which `group_by`, `value` or `order_by` may name.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: normalise_table_parameters,
    sql: normalise_table_sql,
    recognised: None,
    checks: Some(normalise_table_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const SPLIT_TABLE_OP: Operation = Operation {
    long_name: SPLIT_TABLE,
    stage: Stage::Shape,
    summary: "Splits a table by key, fixed chunk size, equal or hash-partitioned parts, or a SQL condition, tagging every row or extracting one branch.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table divided into branches or chunks.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column of the table, which `column`, `order_by` or `condition` may name.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: split_table_parameters,
    sql: split_table_sql,
    recognised: None,
    checks: Some(split_table_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const CORRELATE_COLUMNS_OP: Operation = Operation {
    long_name: CORRELATE_COLUMNS,
    stage: Stage::Shape,
    summary: "Computes pairwise Pearson or Spearman correlation, sample or population covariance, or a two-column contingency table, as pairs or a matrix.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose columns are correlated or cross-tabulated.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column of the table, which `columns` may name with others.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: correlate_columns_parameters,
    sql: correlate_columns_sql,
    recognised: None,
    checks: Some(correlate_columns_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

// ------------------------------------------------------------------ helpers

/// Format an array argument of column names as comma-separated SQL identifiers.
fn column_list(arguments: &serde_json::Map<String, serde_json::Value>, key: &str) -> String {
    string_list(arguments, key)
        .into_iter()
        .map(column_ident)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Refuse duplicate column names in a list argument, compared case-insensitively
/// as DuckDB folds identifiers.
pub(super) fn check_no_duplicate_columns(operation: &str, key: &str, cols: &[&str]) -> Result<()> {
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
pub(super) fn check_disjoint_columns(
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

// --------------------------------------------------------------- pivot-table

fn pivot_table_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "on": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "The column or columns whose distinct values become new output columns: \
                    names, not SQL, so a name that needs quotes is given without them.",
            },
            "values": {
                "type": "string",
                "description": "The SQL aggregate expression or comma-separated list of aggregates for \
                    each pivoted cell, recorded as written (`sum(amount)`, `sum(amount) AS total, count(*) AS n`).",
                "x-kind": "select-list",
            },
            "group_by": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "The columns that identify each output row: names, not SQL. \
                    When omitted, DuckDB groups by every column not named in `on` or `values`.",
            },
        },
        "required": ["on", "values"],
    })
}

/// Return the output column-name suffix each aggregate in `values` adds to the
/// pivoted key: `None` for a single unaliased aggregate (column is `<key>`), or
/// `Some(alias)` for an aliased aggregate (column is `<key>_<alias>`).
fn pivot_value_suffixes(values: &str) -> Vec<Option<String>> {
    let probe = format!("SELECT 1, {values}, 1 AS {SENTINEL}");
    let Some(items) = probe_items(&probe) else {
        return Vec::new();
    };
    if items.len() < 3 {
        return Vec::new();
    }
    let agg_items = &items[1..items.len() - 1];
    if agg_items.len() == 1 {
        let alias = agg_items[0]["alias"].as_str().unwrap_or_default();
        if alias.is_empty() {
            return vec![None];
        }
        return vec![Some(alias.to_lowercase())];
    }
    agg_items
        .iter()
        .filter_map(|item| {
            let alias = item["alias"].as_str().unwrap_or_default();
            (!alias.is_empty()).then(|| Some(alias.to_lowercase()))
        })
        .collect()
}

fn pivot_table_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let on_raw = string_list(recording.arguments, "on");
    let on_idents: Vec<String> = on_raw.iter().map(|c| column_ident(c)).collect();
    let on = on_idents.join(", ");
    let on_distinct = on_idents
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{c} AS __arc_on_{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let on_key_expr = if on_idents.len() == 1 {
        format!("coalesce(CAST({} AS VARCHAR), 'NULL')", on_idents[0])
    } else {
        let parts: Vec<String> = on_idents
            .iter()
            .map(|c| format!("coalesce(CAST({c} AS VARCHAR), 'NULL')"))
            .collect();
        format!("concat_ws('_', {})", parts.join(", "))
    };
    let values = recording.text("values");
    let group_by_raw = string_list(recording.arguments, "group_by");
    let mut group_clash_clauses = String::new();
    if !group_by_raw.is_empty() {
        let group_by_lower = group_by_raw
            .iter()
            .map(|c| sql_string(&c.to_lowercase()))
            .collect::<Vec<_>>()
            .join(", ");
        for suffix in pivot_value_suffixes(values) {
            match suffix {
                None => {
                    group_clash_clauses.push_str(&format!(
                        "\n         WHEN lower(__arc_key) IN ({group_by_lower})\n\
                         \x20        THEN error('pivot-table: pivot column label clashes with group_by column: ' || __arc_key)"
                    ));
                }
                Some(alias) => {
                    let s = sql_string(&format!("_{alias}"));
                    group_clash_clauses.push_str(&format!(
                        "\n         WHEN lower(__arc_key || {s}) IN ({group_by_lower})\n\
                         \x20        THEN error('pivot-table: pivot column label clashes with group_by column: ' || __arc_key || {s})"
                    ));
                }
            }
        }
    }
    let group_by = if recording.arguments.contains_key("group_by") {
        format!(
            "\nGROUP BY {}",
            column_list(recording.arguments, "group_by")
        )
    } else {
        String::new()
    };
    format!(
        "BEGIN TRANSACTION;\n\
         CREATE OR REPLACE TABLE {table} AS\n\
         WITH __arc_pivot_check AS MATERIALIZED (\n\
           SELECT CASE WHEN count(*) OVER (PARTITION BY lower(__arc_key)) > 1\n\
                       THEN error('pivot-table: duplicate pivot column label: ' || __arc_key){group_clash_clauses}\n\
                       ELSE __arc_key\n\
                  END AS __arc_key\n\
           FROM (\n\
             SELECT DISTINCT {on_distinct},\n\
                    {on_key_expr} AS __arc_key\n\
             FROM {from}\n\
           )\n\
         ),\n\
         __arc_src AS (\n\
           SELECT * FROM {from}\n\
           WHERE (SELECT count(*) FROM __arc_pivot_check) >= 0\n\
         )\n\
         PIVOT __arc_src\n\
         ON {on}\n\
         USING {values}{group_by};\n\
         COMMIT;\n"
    )
}

fn pivot_table_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let on = string_list(arguments, "on");
    check_no_duplicate_columns(PIVOT_TABLE, "on", &on)?;
    let group_by = string_list(arguments, "group_by");
    check_no_duplicate_columns(PIVOT_TABLE, "group_by", &group_by)?;
    check_disjoint_columns(PIVOT_TABLE, "on", &on, "group_by", &group_by)?;
    let values = arguments
        .get("values")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if duckdb_statement_count(&format!("PIVOT __arc_t ON __arc_c USING {values}")) != 1 {
        return Err(refused(format!(
            "the aggregate list `values` of `{PIVOT_TABLE}` does not parse inside `PIVOT ... USING`: {values}"
        )));
    }
    Ok(())
}

// ------------------------------------------------------------- unpivot-table

fn unpivot_table_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "The columns to melt into rows: names, not SQL, so a name that needs quotes is given without them.",
            },
            "name_column": {
                "type": "string",
                "description": "The name of the new column holding each melted column's name; `name` by default.",
                "x-kind": "column",
                "x-new": true,
            },
            "value_column": {
                "type": "string",
                "description": "The name of the new column holding each melted cell's value; `value` by default.",
                "x-kind": "column",
                "x-new": true,
            },
            "nulls": {
                "type": "string",
                "enum": UNPIVOT_NULLS,
                "default": UNPIVOT_NULLS[0],
                "description": "Whether rows whose melted value is null are dropped (`exclude`, the default) or kept (`include`).",
            },
        },
        "required": ["columns"],
    })
}

fn unpivot_table_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let cols = column_list(recording.arguments, "columns");
    let name_col = column_ident(
        recording
            .arguments
            .get("name_column")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("name"),
    );
    let value_col = column_ident(
        recording
            .arguments
            .get("value_column")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("value"),
    );
    let nulls = match recording
        .arguments
        .get("nulls")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(UNPIVOT_NULLS[0])
    {
        "include" => "INCLUDE NULLS",
        _ => "EXCLUDE NULLS",
    };
    format!(
        "BEGIN TRANSACTION;\n\
         CREATE OR REPLACE TABLE {table} AS\n\
         SELECT *\n\
         FROM {}\n\
         UNPIVOT {nulls} (__arc_unpivot_val FOR __arc_unpivot_name IN ({cols}));\n\
         ALTER TABLE {table} RENAME COLUMN __arc_unpivot_name TO {name_col};\n\
         ALTER TABLE {table} RENAME COLUMN __arc_unpivot_val TO {value_col};\n\
         COMMIT;\n",
        from_ident(recording.on),
    )
}

fn unpivot_table_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let columns = string_list(arguments, "columns");
    check_no_duplicate_columns(UNPIVOT_TABLE, "columns", &columns)?;
    let name_col = arguments
        .get("name_column")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("name");
    let value_col = arguments
        .get("value_column")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("value");
    if name_col.to_lowercase() == value_col.to_lowercase() {
        return Err(refused(format!(
            "`name_column` (`{name_col}`) and `value_column` (`{value_col}`) of `{UNPIVOT_TABLE}` \
             must differ, in any case"
        )));
    }
    Ok(())
}

// ----------------------------------------------------------- transpose-table

fn transpose_table_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "header_column": {
                "type": "string",
                "description": "The column whose values (cast to `VARCHAR`, must be unique) name the transposed columns; \
                    when omitted, rows become zero-padded `row_1`, `row_2` (or `row_01` for 10+ rows) so pivoted columns follow row order.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "The columns to become rows in the transposed table (ordered alphabetically by name); \
                    when omitted, every column other than `header_column` is transposed.",
            },
            "name_column": {
                "type": "string",
                "description": "The name of the first output column holding original column names; \
                    `column` by default. Internal names `__arc_header`, `__arc_name` and `__arc_val` are reserved.",
                "x-kind": "column",
                "x-new": true,
            },
            "value_type": {
                "type": "string",
                "description": "Optional DuckDB type to cast each transposed column to (such as `VARCHAR` \
                    when transposing columns of mixed types); when omitted, columns keep their common type.",
                "x-kind": "type",
            },
        },
    })
}

fn transpose_table_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let header_col = recording
        .arguments
        .get("header_column")
        .and_then(serde_json::Value::as_str);
    let header_expr = match header_col {
        Some(h) => format!("coalesce(CAST({} AS VARCHAR), 'NULL')", column_ident(h)),
        None => "'row_' || lpad(CAST(row_number() OVER () AS VARCHAR), CAST(length(CAST(count(*) OVER () AS VARCHAR)) AS INTEGER), '0')".to_string(),
    };
    let name_col = column_ident(
        recording
            .arguments
            .get("name_column")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("column"),
    );
    let value_type = recording
        .arguments
        .get("value_type")
        .and_then(serde_json::Value::as_str);
    let cols = string_list(recording.arguments, "columns");
    let (select_cols, unpivot_in) = if cols.is_empty() {
        let star = match header_col {
            Some(h) => format!("* EXCLUDE ({})", column_ident(h)),
            None => "*".to_string(),
        };
        let select_expr = match value_type {
            Some(ty) => format!("CAST(COLUMNS({star}) AS {ty})"),
            None => star,
        };
        (select_expr, "COLUMNS(* EXCLUDE (__arc_header))".to_string())
    } else {
        let idents: Vec<String> = cols.iter().map(|c| column_ident(c)).collect();
        let select_expr = match value_type {
            Some(ty) => idents
                .iter()
                .map(|c| format!("CAST({c} AS {ty}) AS {c}"))
                .collect::<Vec<_>>()
                .join(", "),
            None => idents.join(", "),
        };
        (select_expr, idents.join(", "))
    };
    // A column of that name is a row of the result, unless it is not transposed or is
    // the header itself.
    let is_header = |name: &str| name.eq_ignore_ascii_case("__arc_header");
    let transposed = cols.is_empty() || cols.iter().any(|c| is_header(c));
    let working: &[&str] = if transposed && !header_col.is_some_and(is_header) {
        &["__arc_header"]
    } else {
        &[]
    };
    let guard = refuse_working_columns(TRANSPOSE_TABLE, &[(recording.on, working)]);
    format!(
        "BEGIN TRANSACTION;\n\
         {guard}CREATE OR REPLACE TABLE {table} AS\n\
         WITH __arc_raw AS (\n\
           SELECT {header_expr} AS __arc_header, {select_cols}\n\
           FROM {}\n\
         ),\n\
         __arc_src AS (\n\
           SELECT CASE WHEN count(*) OVER (PARTITION BY lower(__arc_header)) > 1\n\
                       THEN error('duplicate header value in transpose-table: ' || __arc_header)\n\
                       ELSE __arc_header END AS __arc_header,\n\
                  * EXCLUDE (__arc_header)\n\
           FROM __arc_raw\n\
         ),\n\
         __arc_unpivoted AS (\n\
           SELECT __arc_header, __arc_name, __arc_val\n\
           FROM __arc_src\n\
           UNPIVOT INCLUDE NULLS (__arc_val FOR __arc_name IN ({unpivot_in}))\n\
         )\n\
         PIVOT __arc_unpivoted ON __arc_header USING first(__arc_val) GROUP BY __arc_name ORDER BY __arc_name;\n\
         ALTER TABLE {table} RENAME COLUMN __arc_name TO {name_col};\n\
         COMMIT;\n",
        from_ident(recording.on),
    )
}

fn transpose_table_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let cols = string_list(arguments, "columns");
    check_no_duplicate_columns(TRANSPOSE_TABLE, "columns", &cols)?;
    if let Some(header) = arguments
        .get("header_column")
        .and_then(serde_json::Value::as_str)
    {
        check_disjoint_columns(
            TRANSPOSE_TABLE,
            "header_column",
            &[header],
            "columns",
            &cols,
        )?;
    }
    Ok(())
}

// --------------------------------------------------------------- rollup-rows

fn rollup_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "aggregates": {
                "type": "string",
                "description": "What each summary row holds: a SQL select list of aggregates, \
                    recorded as written (`sum(amount) AS total, count(*) AS n`).",
                "x-kind": "select-list",
            },
            "group_by": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "The grouping columns carried into the summary: names, not SQL, \
                    in hierarchy order for `rollup`.",
            },
            "mode": {
                "type": "string",
                "enum": ROLLUP_MODES,
                "default": ROLLUP_MODES[0],
                "description": "How subtotals are generated: `rollup` for hierarchical subtotals and a grand total, \
                    `cube` for every combination of grouping columns, or `grouping_sets` for explicit sets given in `sets`.",
            },
            "sets": {
                "type": "string",
                "description": "Required when `mode` is `grouping_sets` and refused otherwise: the parenthesised \
                    grouping sets inside `GROUPING SETS (...)`, such as `(region), (product), ()`.",
            },
            "grouping_column": {
                "type": "string",
                "description": "Optional name for a column holding `grouping(<group_by>)` so subtotal rows \
                    can be told apart from rows with null keys.",
                "x-kind": "column",
                "x-new": true,
            },
        },
        "required": ["aggregates", "group_by"],
    })
}

fn rollup_rows_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let group_cols = column_list(recording.arguments, "group_by");
    let aggregates = recording.text("aggregates");
    let mode = recording
        .arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(ROLLUP_MODES[0]);
    let group_clause = match mode {
        "cube" => format!("CUBE ({group_cols})"),
        "grouping_sets" => format!("GROUPING SETS ({}\n)", recording.text("sets")),
        _ => format!("ROLLUP ({group_cols})"),
    };
    match recording
        .arguments
        .get("grouping_column")
        .and_then(serde_json::Value::as_str)
    {
        Some(col) => format!(
            "BEGIN TRANSACTION;\n\
             CREATE OR REPLACE TABLE {table} AS\n\
             SELECT {group_cols}, {aggregates}, grouping({group_cols}) AS __arc_derived\n\
             FROM {}\n\
             GROUP BY {group_clause};\n\
             ALTER TABLE {table} RENAME COLUMN __arc_derived TO {};\n\
             COMMIT;\n",
            from_ident(recording.on),
            column_ident(col),
        ),
        None => format!(
            "CREATE OR REPLACE TABLE {table} AS\nSELECT {group_cols}, {aggregates}\nFROM {}\nGROUP BY {group_clause};\n",
            from_ident(recording.on),
        ),
    }
}

fn rollup_rows_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let group_by = string_list(arguments, "group_by");
    check_no_duplicate_columns(ROLLUP_ROWS, "group_by", &group_by)?;
    if let Some(gcol) = arguments
        .get("grouping_column")
        .and_then(serde_json::Value::as_str)
    {
        check_disjoint_columns(
            ROLLUP_ROWS,
            "group_by",
            &group_by,
            "grouping_column",
            &[gcol],
        )?;
    }
    let mode = arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(ROLLUP_MODES[0]);
    let sets = arguments.get("sets").and_then(serde_json::Value::as_str);
    match (mode, sets) {
        ("grouping_sets", None) => {
            return Err(refused(format!(
                "`mode` is `grouping_sets` on `{ROLLUP_ROWS}`, which needs `sets` (such as `(region), ()`)"
            )));
        }
        ("grouping_sets", Some(sets)) => {
            check_grouping_sets(sets)?;
        }
        (_, Some(sets)) => {
            return Err(refused(format!(
                "`sets` of `{ROLLUP_ROWS}` is only taken when `mode` is `grouping_sets`, not `{mode}`: {sets}"
            )));
        }
        (_, None) => {}
    }
    Ok(())
}

/// Probe `sets` inside `SELECT 1 GROUP BY GROUPING SETS (<sets>\n)` on in-memory DuckDB.
fn check_grouping_sets(sets: &str) -> Result<()> {
    if sets.trim().is_empty() {
        return Err(refused(format!(
            "the grouping sets `sets` of `{ROLLUP_ROWS}` is empty or blank"
        )));
    }
    if sets.to_ascii_lowercase().contains(SENTINEL) {
        return Err(refused(format!(
            "the grouping sets `sets` of `{ROLLUP_ROWS}` holds `{SENTINEL}`, which arc's check reserves: {sets}"
        )));
    }
    ends_no_statement(
        "SELECT 1 GROUP BY GROUPING SETS (",
        "grouping sets",
        "sets",
        sets,
    )?;
    let probe = format!("SELECT 1 GROUP BY GROUPING SETS ({sets}\n)");
    let parsed = on_reader(|con| tree(con, &probe)).flatten();
    let node = parsed
        .as_ref()
        .and_then(|t| t["statements"].as_array())
        .and_then(|stmts| match stmts.as_slice() {
            [stmt] => Some(&stmt["node"]),
            _ => None,
        });
    let Some(node) = node else {
        return Err(refused(format!(
            "the grouping sets `sets` of `{ROLLUP_ROWS}` is not a valid SQL `GROUPING SETS` list: {sets}"
        )));
    };
    let empty = |field: &serde_json::Value| field.as_array().is_some_and(Vec::is_empty);
    let valid_shape = node["type"] == "SELECT_NODE"
        && node["from_table"]["type"] == "EMPTY"
        && ["where_clause", "having", "qualify", "sample"]
            .iter()
            .all(|f| node[f].is_null())
        && empty(&node["modifiers"])
        && empty(&node["cte_map"]["map"])
        && node["aggregate_handling"] == "STANDARD_HANDLING"
        && node["group_sets"].as_array().is_some_and(|s| !s.is_empty());
    if !valid_shape {
        return Err(refused(format!(
            "the grouping sets `sets` of `{ROLLUP_ROWS}` does not stay inside `GROUPING SETS (...)`: {sets}"
        )));
    }
    if node["group_expressions"]
        .as_array()
        .is_some_and(|exprs| exprs.iter().any(is_constant))
    {
        return Err(refused(format!(
            "the grouping sets `sets` of `{ROLLUP_ROWS}` holds a constant, which is the same value \
             for every row and groups nothing: {sets}"
        )));
    }
    Ok(())
}

// ------------------------------------------------------------- window-column

fn window_column_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The name of the new window column; a name, not SQL, so a name that needs \
                    quotes is given without them. A name the table already has fails the run. \
                    The step adds the column as `__arc_derived` first and then renames it.",
                "x-kind": "column",
                "x-new": true,
            },
            "expression": {
                "type": "string",
                "description": "The window or aggregate function call without `OVER (...)`, recorded as written \
                    (`sum(amount)`, `lag(amount)`, `avg(amount)`, `row_number()`).",
                "x-kind": "expression",
            },
            "partition_by": {
                "type": "string",
                "description": "Optional SQL `PARTITION BY` list of expressions, recorded as written, with no alias \
                    and no literal constants (`product`, `region, product`).",
                "x-kind": "partition",
            },
            "order_by": {
                "type": "string",
                "description": "Optional SQL `ORDER BY` clause inside `OVER (...)`, recorded as written, \
                    with no literal constants (`order_date asc, order_id asc`).",
                "x-kind": "order",
                "x-directions": directions(),
            },
            "frame": {
                "type": "string",
                "description": "Optional SQL window frame clause inside `OVER (...)`, such as \
                    `ROWS BETWEEN 2 PRECEDING AND CURRENT ROW` or `ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW`.",
            },
        },
        "required": ["column", "expression"],
    })
}

/// Format the clause inside `OVER (...)` for `window-column`.
fn window_spec(arguments: &serde_json::Map<String, serde_json::Value>) -> String {
    let text = |k| arguments.get(k).and_then(serde_json::Value::as_str);
    let mut parts = Vec::new();
    if let Some(p) = text("partition_by") {
        parts.push(format!("PARTITION BY {p}"));
    }
    if let Some(o) = text("order_by") {
        parts.push(format!("ORDER BY {o}"));
    }
    if let Some(f) = text("frame") {
        parts.push(f.to_string());
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("{}\n", parts.join("\n"))
    }
}

fn window_column_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let spec = window_spec(recording.arguments);
    format!(
        "BEGIN TRANSACTION;\n\
         CREATE OR REPLACE TABLE {table} AS\n\
         SELECT *, {} OVER ({spec}) AS __arc_derived\n\
         FROM {};\n\
         ALTER TABLE {table} RENAME COLUMN __arc_derived TO {};\n\
         COMMIT;\n",
        recording.text("expression"),
        from_ident(recording.on),
        recording.column("column"),
    )
}

fn window_column_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let text = |k| arguments.get(k).and_then(serde_json::Value::as_str);
    let expression = text("expression").unwrap_or_default();
    if let Some(order_by) = text("order_by") {
        if order_by.to_ascii_lowercase().contains(SENTINEL) {
            return Err(refused(format!(
                "the order `order_by` of `{WINDOW_COLUMN}` holds `{SENTINEL}`, which arc's check reserves: {order_by}"
            )));
        }
        ends_no_statement("SELECT 1 ORDER BY ", "order", "order_by", order_by)?;
    }
    if let Some(frame) = text("frame") {
        if frame.trim().is_empty() {
            return Err(refused(format!(
                "the window frame `frame` of `{WINDOW_COLUMN}` is empty or blank"
            )));
        }
        if frame.to_ascii_lowercase().contains(SENTINEL) {
            return Err(refused(format!(
                "the window frame `frame` of `{WINDOW_COLUMN}` holds `{SENTINEL}`, which arc's check reserves: {frame}"
            )));
        }
        ends_no_statement("SELECT sum(1) OVER (", "window frame", "frame", frame)?;
    }
    let spec = window_spec(arguments);
    let probe = format!("SELECT {expression} OVER ({spec}) AS {SENTINEL}");
    let items = probe_items(&probe);
    let window = match items.as_deref() {
        Some([item]) if item["alias"] == SENTINEL && item["class"] == "WINDOW" => item,
        _ => {
            return Err(refused(format!(
                "the arguments of `{WINDOW_COLUMN}` do not read as one SQL window expression \
                 `{expression} OVER (...)`"
            )));
        }
    };
    if let Some(partition_by) = text("partition_by")
        && window["partitions"]
            .as_array()
            .is_some_and(|p| p.iter().any(is_constant))
    {
        return Err(refused(format!(
            "the partition key `partition_by` of `{WINDOW_COLUMN}` holds a constant, which inside \
             the window is the same value for every row and partitions nothing: {partition_by}"
        )));
    }
    if let Some(order_by) = text("order_by")
        && window["orders"]
            .as_array()
            .is_some_and(|o| o.iter().any(|item| is_constant(&item["expression"])))
    {
        return Err(refused(format!(
            "the order `order_by` of `{WINDOW_COLUMN}` holds a constant, which inside the window \
             is the same value for every row and ties every row: {order_by}"
        )));
    }
    Ok(())
}

// ----------------------------------------------------------- normalise-table

fn normalise_table_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "group_by": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "The columns identifying each group (one output row per group): names, not SQL.",
            },
            "value": {
                "type": "string",
                "description": "The column whose values across each group's rows are gathered into numbered columns: a name, not SQL.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "count": {
                "type": "integer",
                "minimum": 1,
                "maximum": 1000,
                "description": "How many numbered positional columns (`1` to `count`) to extract for each group.",
            },
            "order_by": {
                "type": "string",
                "description": "Optional SQL `ORDER BY` clause ordering rows within each group before gathering \
                    (`order_date asc`); literal constants are refused.",
                "x-kind": "order",
                "x-directions": directions(),
            },
            "prefix": {
                "type": "string",
                "description": "Optional prefix for the numbered output columns (`<prefix>1`, `<prefix>2`, ...); \
                    `<value>_` by default. Empty or control-character prefixes are refused.",
            },
        },
        "required": ["group_by", "value", "count"],
    })
}

fn normalise_prefix(arguments: &serde_json::Map<String, serde_json::Value>) -> String {
    match arguments.get("prefix").and_then(serde_json::Value::as_str) {
        Some(prefix) => prefix.to_string(),
        None => {
            let value = arguments
                .get("value")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            format!("{value}_")
        }
    }
}

fn normalise_table_sql(recording: &Recording) -> String {
    let group_cols = column_list(recording.arguments, "group_by");
    let value_col = recording.column("value");
    let count = recording
        .arguments
        .get("count")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(1);
    let order = match recording
        .arguments
        .get("order_by")
        .and_then(serde_json::Value::as_str)
    {
        Some(order_by) => format!(" ORDER BY {order_by}\n"),
        None => String::new(),
    };
    let prefix = normalise_prefix(recording.arguments);
    let indexed: Vec<String> = (1..=count)
        .map(|i| {
            format!(
                "__arc_items[{i}] AS {}",
                column_ident(&format!("{prefix}{i}"))
            )
        })
        .collect();
    format!(
        "CREATE OR REPLACE TABLE {} AS\n\
         WITH __arc_grouped AS (\n\
           SELECT {group_cols}, list({value_col}{order}) AS __arc_items\n\
           FROM {}\n\
           GROUP BY {group_cols}\n\
         )\n\
         SELECT {group_cols}, {}\n\
         FROM __arc_grouped;\n",
        quote_ident(recording.name),
        from_ident(recording.on),
        indexed.join(", "),
    )
}

fn normalise_table_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let group_by = string_list(arguments, "group_by");
    check_no_duplicate_columns(NORMALISE_TABLE, "group_by", &group_by)?;
    if let Some(prefix) = arguments.get("prefix").and_then(serde_json::Value::as_str) {
        if prefix.is_empty() {
            return Err(refused(format!(
                "the `prefix` of `{NORMALISE_TABLE}` is empty"
            )));
        }
        if prefix.chars().any(char::is_control) {
            return Err(refused(format!(
                "the `prefix` of `{NORMALISE_TABLE}` holds a control character: {prefix:?}"
            )));
        }
    }
    let count = arguments
        .get("count")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let prefix = normalise_prefix(arguments);
    let group_folded: HashSet<String> = group_by.iter().map(|c| c.to_lowercase()).collect();
    for i in 1..=count {
        let generated = format!("{prefix}{i}");
        if group_folded.contains(&generated.to_lowercase()) {
            return Err(refused(format!(
                "the generated column `{generated}` of `{NORMALISE_TABLE}` clashes with a column \
                 in `group_by`; give another `prefix` to avoid it"
            )));
        }
    }
    if let Some(order_by) = arguments
        .get("order_by")
        .and_then(serde_json::Value::as_str)
    {
        if order_by.to_ascii_lowercase().contains(SENTINEL) {
            return Err(refused(format!(
                "the order `order_by` of `{NORMALISE_TABLE}` holds `{SENTINEL}`, which arc's check reserves: {order_by}"
            )));
        }
        ends_no_statement("SELECT 1 ORDER BY ", "order", "order_by", order_by)?;
        let probe = format!("SELECT list(1 ORDER BY {order_by}\n) AS {SENTINEL}");
        let items = probe_items(&probe);
        let list_fn = match items.as_deref() {
            Some([item])
                if item["alias"] == SENTINEL
                    && item["class"] == "FUNCTION"
                    && item["function_name"] == "list"
                    && item["filter"].is_null()
                    && item["arguments"].as_array().is_some_and(|a| a.len() == 1)
                    && item["order_bys"]["orders"]
                        .as_array()
                        .is_some_and(|o| !o.is_empty()) =>
            {
                item
            }
            _ => {
                return Err(refused(format!(
                    "the order `order_by` of `{NORMALISE_TABLE}` does not stay inside \
                     `list(... ORDER BY ...)`: {order_by}"
                )));
            }
        };
        if list_fn["order_bys"]["orders"]
            .as_array()
            .is_some_and(|o| o.iter().any(|item| is_constant(&item["expression"])))
        {
            return Err(refused(format!(
                "the order `order_by` of `{NORMALISE_TABLE}` holds a constant, which inside \
                 `list()` is the same value for every row and ties every row: {order_by}"
            )));
        }
    }
    Ok(())
}

// --------------------------------------------------------------- split-table

fn split_table_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "mode": {
                "type": "string",
                "enum": SPLIT_MODES,
                "default": SPLIT_MODES[0],
                "description": "How rows are divided: `by_key` by values of `column`, `by_size` into fixed-row chunks, \
                    `by_parts` into N equal or hash-partitioned parts, or `by_condition` by a SQL condition.",
            },
            "column": {
                "type": "string",
                "description": "Required for `by_key`, optional for `by_parts` (hash-partitions on `column` so identical \
                    keys stay together), and refused for other modes: a column name, not SQL.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "value": {
                "type": "string",
                "description": "Optional SQL expression for `by_key` (mutually exclusive with `part` and `split_column`): \
                    extracts only rows where `column` matches this value (`'north'`, `42`).",
                "x-kind": "expression",
            },
            "size": {
                "type": "integer",
                "minimum": 1,
                "maximum": i64::MAX,
                "description": "Required for `by_size` and refused for other modes: number of rows per chunk.",
            },
            "parts": {
                "type": "integer",
                "minimum": 2,
                "maximum": i64::MAX,
                "description": "Required for `by_parts` and refused for other modes: number of parts to divide into.",
            },
            "part": {
                "type": "integer",
                "minimum": 1,
                "maximum": i64::MAX,
                "description": "Optional 1-based part or chunk number to extract for `by_key`, `by_size` or `by_parts` \
                    (at most `parts` for `by_parts`); when omitted, every row is kept with its split label in `split_column`.",
            },
            "condition": {
                "type": "string",
                "description": "Required for `by_condition` and refused for other modes: any SQL condition splitting rows \
                    into matching and remainder.",
                "x-kind": "condition",
            },
            "branch": {
                "type": "string",
                "enum": SPLIT_BRANCHES,
                "default": SPLIT_BRANCHES[0],
                "description": "Only for `by_condition`: `all` tags every row with a boolean `split_column`, \
                    `matching` keeps rows where `condition` holds, and `remainder` keeps rows where it does not.",
            },
            "order_by": {
                "type": "string",
                "description": "Optional SQL `ORDER BY` clause for `by_size` and for `by_parts` without `column`, \
                    ordering rows before chunking or tiling; literal constants are refused.",
                "x-kind": "order",
                "x-directions": directions(),
            },
            "split_column": {
                "type": "string",
                "description": "Name of the new tag column when keeping all rows (`split` by default); \
                    refused when extracting a single branch or part. Uses `__arc_derived` as a temporary name.",
                "x-kind": "column",
                "x-new": true,
            },
        },
    })
}

/// Whether a `split-table` request extracts a single branch/part rather than
/// tagging every row with `split_column`.
fn split_extracts_branch(arguments: &serde_json::Map<String, serde_json::Value>) -> bool {
    let branch = arguments
        .get("branch")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(SPLIT_BRANCHES[0]);
    arguments.contains_key("value")
        || arguments.contains_key("part")
        || matches!(branch, "matching" | "remainder")
}

/// Build the `OVER (...)` clause for `by_size` or `by_parts` row numbering/tiling.
fn split_over(arguments: &serde_json::Map<String, serde_json::Value>) -> String {
    match arguments
        .get("order_by")
        .and_then(serde_json::Value::as_str)
    {
        Some(order_by) => format!("OVER (ORDER BY {order_by}\n)"),
        None => "OVER ()".to_string(),
    }
}

/// Write a `split-table` step that adds `<expr>` as `<split_column>` using the
/// same transaction + rename pattern as `derive-column`.
fn split_tag_sql(recording: &Recording, expr: &str) -> String {
    let table = quote_ident(recording.name);
    let split_col = column_ident(
        recording
            .arguments
            .get("split_column")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("split"),
    );
    format!(
        "BEGIN TRANSACTION;\n\
         CREATE OR REPLACE TABLE {table} AS\n\
         SELECT *, {expr} AS __arc_derived\n\
         FROM {};\n\
         ALTER TABLE {table} RENAME COLUMN __arc_derived TO {split_col};\n\
         COMMIT;\n",
        from_ident(recording.on),
    )
}

fn split_table_sql(recording: &Recording) -> String {
    let mode = recording
        .arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(SPLIT_MODES[0]);
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let part = recording
        .arguments
        .get("part")
        .and_then(serde_json::Value::as_i64);

    match mode {
        "by_size" => {
            let size = recording
                .arguments
                .get("size")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(1);
            let expr = format!(
                "((row_number() {} - 1) // {size}) + 1",
                split_over(recording.arguments)
            );
            match part {
                Some(p) => format!(
                    "CREATE OR REPLACE TABLE {table} AS\nSELECT *\nFROM {from}\nQUALIFY {expr} = {p};\n"
                ),
                None => split_tag_sql(recording, &expr),
            }
        }
        "by_parts" => {
            let parts = recording
                .arguments
                .get("parts")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(2);
            if let Some(col) = recording
                .arguments
                .get("column")
                .and_then(serde_json::Value::as_str)
            {
                let expr = format!(
                    "(hash({}) % {parts}::UBIGINT)::BIGINT + 1",
                    column_ident(col)
                );
                match part {
                    Some(p) => format!(
                        "CREATE OR REPLACE TABLE {table} AS\nSELECT *\nFROM {from}\nWHERE {expr} = {p};\n"
                    ),
                    None => split_tag_sql(recording, &expr),
                }
            } else {
                let expr = format!("ntile({parts}) {}", split_over(recording.arguments));
                match part {
                    Some(p) => format!(
                        "CREATE OR REPLACE TABLE {table} AS\nSELECT *\nFROM {from}\nQUALIFY {expr} = {p};\n"
                    ),
                    None => split_tag_sql(recording, &expr),
                }
            }
        }
        "by_condition" => {
            let condition = recording.text("condition");
            let branch = recording
                .arguments
                .get("branch")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(SPLIT_BRANCHES[0]);
            match branch {
                "matching" => format!(
                    "CREATE OR REPLACE TABLE {table} AS\nSELECT *\nFROM {from}\nWHERE ({condition}\n);\n"
                ),
                "remainder" => format!(
                    "CREATE OR REPLACE TABLE {table} AS\nSELECT *\nFROM {from}\nWHERE NOT coalesce(({condition}\n), false);\n"
                ),
                _ => split_tag_sql(recording, &format!("coalesce(({condition}\n), false)")),
            }
        }
        _ => {
            let col = recording.column("column");
            if let Some(value) = recording
                .arguments
                .get("value")
                .and_then(serde_json::Value::as_str)
            {
                format!(
                    "CREATE OR REPLACE TABLE {table} AS\nSELECT *\nFROM {from}\nWHERE {col} IS NOT DISTINCT FROM ({value});\n"
                )
            } else {
                let expr = format!("dense_rank() OVER (ORDER BY {col})");
                match part {
                    Some(p) => format!(
                        "CREATE OR REPLACE TABLE {table} AS\nSELECT *\nFROM {from}\nQUALIFY {expr} = {p};\n"
                    ),
                    None => split_tag_sql(recording, &expr),
                }
            }
        }
    }
}

fn split_table_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let mode = arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(SPLIT_MODES[0]);
    let forbid = |keys: &[&str]| -> Result<()> {
        for &key in keys {
            if arguments.contains_key(key) {
                return Err(refused(format!(
                    "the argument `{key}` of `{SPLIT_TABLE}` is not used when `mode` is `{mode}`"
                )));
            }
        }
        Ok(())
    };
    let require = |key: &str| -> Result<()> {
        if !arguments.contains_key(key) {
            return Err(refused(format!(
                "`{SPLIT_TABLE}` with `mode` `{mode}` needs the argument `{key}`"
            )));
        }
        Ok(())
    };

    match mode {
        "by_key" => {
            require("column")?;
            forbid(&["size", "parts", "condition", "branch", "order_by"])?;
            if arguments.contains_key("value") && arguments.contains_key("part") {
                return Err(refused(format!(
                    "`value` and `part` of `{SPLIT_TABLE}` cannot be given together"
                )));
            }
        }
        "by_size" => {
            require("size")?;
            forbid(&["column", "value", "parts", "condition", "branch"])?;
        }
        "by_parts" => {
            require("parts")?;
            forbid(&["value", "size", "condition", "branch"])?;
            if arguments.contains_key("column") && arguments.contains_key("order_by") {
                return Err(refused(format!(
                    "`order_by` of `{SPLIT_TABLE}` has no effect when `by_parts` hash-partitions on `column`"
                )));
            }
            if let (Some(part), Some(parts)) = (
                arguments.get("part").and_then(serde_json::Value::as_i64),
                arguments.get("parts").and_then(serde_json::Value::as_i64),
            ) && part > parts
            {
                return Err(refused(format!(
                    "`part` ({part}) of `{SPLIT_TABLE}` cannot exceed `parts` ({parts})"
                )));
            }
        }
        "by_condition" => {
            require("condition")?;
            forbid(&["column", "value", "size", "parts", "part", "order_by"])?;
        }
        _ => {}
    }

    if split_extracts_branch(arguments) && arguments.contains_key("split_column") {
        return Err(refused(format!(
            "`split_column` of `{SPLIT_TABLE}` is only used when keeping all rows, not when \
             extracting a single branch or part"
        )));
    }

    if let Some(order_by) = arguments
        .get("order_by")
        .and_then(serde_json::Value::as_str)
    {
        if order_by.to_ascii_lowercase().contains(SENTINEL) {
            return Err(refused(format!(
                "the order `order_by` of `{SPLIT_TABLE}` holds `{SENTINEL}`, which arc's check reserves: {order_by}"
            )));
        }
        ends_no_statement("SELECT 1 ORDER BY ", "order", "order_by", order_by)?;
        let probe = format!("SELECT row_number() OVER (ORDER BY {order_by}\n) AS {SENTINEL}");
        let items = probe_items(&probe);
        let window = match items.as_deref() {
            Some([item])
                if item["alias"] == SENTINEL
                    && item["class"] == "WINDOW"
                    && item["function_name"] == "row_number"
                    && item["start"] == "UNBOUNDED_PRECEDING"
                    && item["end"] == "CURRENT_ROW_RANGE"
                    && item["exclude_clause"] == "NO_OTHER" =>
            {
                item
            }
            _ => {
                return Err(refused(format!(
                    "the order `order_by` of `{SPLIT_TABLE}` does not stay inside `OVER (ORDER BY ...)`: {order_by}"
                )));
            }
        };
        if window["orders"]
            .as_array()
            .is_some_and(|o| o.iter().any(|item| is_constant(&item["expression"])))
        {
            return Err(refused(format!(
                "the order `order_by` of `{SPLIT_TABLE}` holds a constant, which inside the window \
                 is the same value for every row and ties every row: {order_by}"
            )));
        }
    }

    if let Some(condition) = arguments
        .get("condition")
        .and_then(serde_json::Value::as_str)
    {
        ends_no_statement("SELECT 1 WHERE ", "condition", "condition", condition)?;
        let is_bare_where = |query: &str| {
            on_reader(|con| tree(con, query))
                .flatten()
                .is_some_and(|t| {
                    let Some([stmt]) = t["statements"].as_array().map(Vec::as_slice) else {
                        return false;
                    };
                    let node = &stmt["node"];
                    let empty =
                        |field: &serde_json::Value| field.as_array().is_some_and(Vec::is_empty);
                    node["type"] == "SELECT_NODE"
                        && node["from_table"]["type"] == "EMPTY"
                        && !node["where_clause"].is_null()
                        && ["having", "qualify", "sample"]
                            .iter()
                            .all(|f| node[f].is_null())
                        && ["group_expressions", "group_sets", "modifiers"]
                            .iter()
                            .all(|f| empty(&node[f]))
                        && empty(&node["cte_map"]["map"])
                        && node["aggregate_handling"] == "STANDARD_HANDLING"
                })
        };
        if !is_bare_where(&format!("SELECT 1 WHERE {condition}"))
            || !is_bare_where(&format!("SELECT 1 WHERE ({condition}\n)"))
        {
            return Err(refused(format!(
                "the condition `condition` of `{SPLIT_TABLE}` does not stay inside `WHERE (...)`: {condition}"
            )));
        }
    }
    Ok(())
}

// --------------------------------------------------------- correlate-columns

fn correlate_columns_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 2,
                "description": "The columns to correlate or cross-tabulate: names, not SQL. \
                    At least two columns for numeric methods, and exactly two for `crosstab`.",
            },
            "method": {
                "type": "string",
                "enum": CORRELATION_METHODS,
                "default": CORRELATION_METHODS[0],
                "description": "Association measure: `pearson` correlation, `spearman` rank correlation, \
                    `covariance_sample`, `covariance_population`, or `crosstab` (counts across a full two-column grid).",
            },
            "shape": {
                "type": "string",
                "enum": CORRELATION_SHAPES,
                "default": CORRELATION_SHAPES[0],
                "description": "Output layout: `pairs` for one row per pair (`column_a`, `column_b`, `value`, `n`, \
                    or the two columns and `n` for `crosstab`), or `matrix` for a pivoted square or contingency table.",
            },
        },
        "required": ["columns"],
    })
}

pub(super) fn sql_string(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn correlate_columns_sql(recording: &Recording) -> String {
    let cols = string_list(recording.arguments, "columns");
    let method = recording
        .arguments
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(CORRELATION_METHODS[0]);
    let shape = recording
        .arguments
        .get("shape")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(CORRELATION_SHAPES[0]);
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);

    if method == "crosstab" {
        let row_col = column_ident(cols[0]);
        let col_col = column_ident(cols[1]);
        if shape == "matrix" {
            return format!(
                "BEGIN TRANSACTION;\n\
                 CREATE OR REPLACE TABLE {table} AS\n\
                 WITH __arc_r AS (SELECT DISTINCT {row_col} AS __arc_row FROM {from}),\n\
                      __arc_c AS MATERIALIZED (\n\
                        SELECT __arc_col,\n\
                               CASE WHEN count(*) OVER (PARTITION BY lower(__arc_col_key)) > 1\n\
                                    THEN error('correlate-columns: duplicate crosstab column label: ' || __arc_col_key)\n\
                                    ELSE __arc_col_key\n\
                               END AS __arc_col_key\n\
                        FROM (\n\
                          SELECT DISTINCT {col_col} AS __arc_col,\n\
                                 coalesce(CAST({col_col} AS VARCHAR), 'NULL') AS __arc_col_key\n\
                          FROM {from}\n\
                        )\n\
                      ),\n\
                      __arc_src AS (SELECT {row_col} AS __arc_sr, {col_col} AS __arc_sc, 1 AS __arc_hit FROM {from}),\n\
                      __arc_pairs AS (\n\
                        SELECT __arc_r.__arc_row,\n\
                               __arc_c.__arc_col_key,\n\
                               count(__arc_src.__arc_hit) AS __arc_n\n\
                        FROM __arc_r\n\
                        CROSS JOIN __arc_c\n\
                        LEFT JOIN __arc_src ON __arc_src.__arc_sr IS NOT DISTINCT FROM __arc_r.__arc_row AND __arc_src.__arc_sc IS NOT DISTINCT FROM __arc_c.__arc_col\n\
                        GROUP BY __arc_r.__arc_row, __arc_c.__arc_col_key\n\
                      )\n\
                 PIVOT __arc_pairs ON __arc_col_key USING first(__arc_n) GROUP BY __arc_row ORDER BY __arc_row NULLS LAST;\n\
                 ALTER TABLE {table} RENAME COLUMN __arc_row TO {row_col};\n\
                 COMMIT;\n"
            );
        }
        return format!(
            "CREATE OR REPLACE TABLE {table} AS\n\
             WITH __arc_r AS (SELECT DISTINCT {row_col} AS __arc_row FROM {from}),\n\
                  __arc_c AS (SELECT DISTINCT {col_col} AS __arc_col FROM {from}),\n\
                  __arc_src AS (SELECT {row_col} AS __arc_sr, {col_col} AS __arc_sc, 1 AS __arc_hit FROM {from})\n\
             SELECT __arc_r.__arc_row AS {row_col}, __arc_c.__arc_col AS {col_col}, count(__arc_src.__arc_hit) AS n\n\
             FROM __arc_r\n\
             CROSS JOIN __arc_c\n\
             LEFT JOIN __arc_src ON __arc_src.__arc_sr IS NOT DISTINCT FROM __arc_r.__arc_row AND __arc_src.__arc_sc IS NOT DISTINCT FROM __arc_c.__arc_col\n\
             GROUP BY __arc_r.__arc_row, __arc_c.__arc_col\n\
             ORDER BY __arc_r.__arc_row NULLS LAST, __arc_c.__arc_col NULLS LAST;\n"
        );
    }

    let col_idents: Vec<String> = cols.iter().map(|c| column_ident(c)).collect();
    let lateral_values: Vec<String> = cols
        .iter()
        .zip(&col_idents)
        .map(|(raw, ident)| format!("({}, CAST({ident} AS DOUBLE))", sql_string(raw)))
        .collect();
    let base_ctes = format!(
        "WITH __arc_src AS MATERIALIZED (\n\
           SELECT row_number() OVER () AS __arc_row_id, {}\n\
           FROM {from}\n\
         ),\n\
         __arc_cells AS MATERIALIZED (\n\
           SELECT __arc_row_id, __arc_c.col, __arc_c.v\n\
           FROM __arc_src, LATERAL (VALUES {}) __arc_c(col, v)\n\
         )",
        col_idents.join(", "),
        lateral_values.join(", "),
    );

    if method == "spearman" {
        let rank_ctes = format!(
            "{base_ctes},\n\
             __arc_valid AS (\n\
               SELECT a.col AS column_a, b.col AS column_b, a.v AS va, b.v AS vb,\n\
                      row_number() OVER (PARTITION BY a.col, b.col ORDER BY a.v) AS rna,\n\
                      row_number() OVER (PARTITION BY a.col, b.col ORDER BY b.v) AS rnb\n\
               FROM __arc_cells a\n\
               JOIN __arc_cells b USING (__arc_row_id)\n\
               WHERE a.v IS NOT NULL AND b.v IS NOT NULL\n\
             ),\n\
             __arc_ranked AS (\n\
               SELECT column_a, column_b,\n\
                      avg(rna) OVER (PARTITION BY column_a, column_b, va) AS ra,\n\
                      avg(rnb) OVER (PARTITION BY column_a, column_b, vb) AS rb\n\
               FROM __arc_valid\n\
             )"
        );
        if shape == "matrix" {
            return format!(
                "CREATE OR REPLACE TABLE {table} AS\n\
                 {rank_ctes},\n\
                 __arc_pairs AS (\n\
                   SELECT column_a, column_b, corr(ra, rb) AS value\n\
                   FROM __arc_ranked\n\
                   GROUP BY column_a, column_b\n\
                 )\n\
                 PIVOT __arc_pairs ON column_b USING first(value) GROUP BY column_a ORDER BY column_a;\n"
            );
        }
        return format!(
            "CREATE OR REPLACE TABLE {table} AS\n\
             {rank_ctes}\n\
             SELECT column_a, column_b, corr(ra, rb) AS value, count(*) AS n\n\
             FROM __arc_ranked\n\
             GROUP BY column_a, column_b\n\
             ORDER BY column_a, column_b;\n"
        );
    }

    let agg_fn = match method {
        "covariance_sample" => "covar_samp",
        "covariance_population" => "covar_pop",
        _ => "corr",
    };
    if shape == "matrix" {
        format!(
            "CREATE OR REPLACE TABLE {table} AS\n\
             {base_ctes},\n\
             __arc_pairs AS (\n\
               SELECT a.col AS column_a, b.col AS column_b, {agg_fn}(a.v, b.v) AS value\n\
               FROM __arc_cells a\n\
               JOIN __arc_cells b USING (__arc_row_id)\n\
               GROUP BY a.col, b.col\n\
             )\n\
             PIVOT __arc_pairs ON column_b USING first(value) GROUP BY column_a ORDER BY column_a;\n"
        )
    } else {
        format!(
            "CREATE OR REPLACE TABLE {table} AS\n\
             {base_ctes}\n\
             SELECT a.col AS column_a, b.col AS column_b, {agg_fn}(a.v, b.v) AS value, \
             count(*) FILTER (WHERE a.v IS NOT NULL AND b.v IS NOT NULL) AS n\n\
             FROM __arc_cells a\n\
             JOIN __arc_cells b USING (__arc_row_id)\n\
             GROUP BY a.col, b.col\n\
             ORDER BY a.col, b.col;\n"
        )
    }
}

fn correlate_columns_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let cols = string_list(arguments, "columns");
    check_no_duplicate_columns(CORRELATE_COLUMNS, "columns", &cols)?;
    let method = arguments
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(CORRELATION_METHODS[0]);
    let shape = arguments
        .get("shape")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(CORRELATION_SHAPES[0]);
    if method == "crosstab" {
        if cols.len() != 2 {
            return Err(refused(format!(
                "`crosstab` of `{CORRELATE_COLUMNS}` takes exactly two columns, not {}",
                cols.len()
            )));
        }
        if shape == "pairs" && cols.iter().any(|c| c.eq_ignore_ascii_case("n")) {
            return Err(refused(format!(
                "`crosstab` in `pairs` shape of `{CORRELATE_COLUMNS}` emits the count as `n`, \
                 which clashes with a source column named `n`; rename the column first or use `matrix` shape"
            )));
        }
    } else if shape == "matrix" && cols.iter().any(|c| c.eq_ignore_ascii_case("column_a")) {
        return Err(refused(format!(
            "`{method}` in `matrix` shape of `{CORRELATE_COLUMNS}` names the row column `column_a`, \
             which clashes with a source column named `column_a`; rename the column first or use `pairs` shape"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(value: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        value.as_object().cloned().expect("arguments object")
    }

    fn model_sql(op: &Operation, on: &str, name: &str, given: serde_json::Value) -> String {
        let arguments = args(given);
        op.admit(&arguments)
            .unwrap_or_else(|e| panic!("{} refused valid args {arguments:?}: {e}", op.long_name));
        let reads = op
            .admit_reads(Some(on), &serde_json::Map::new())
            .expect("reads");
        (op.sql)(&Recording {
            name,
            on: reads.one("table"),
            reads: &reads,
            arguments: &arguments,
        })
    }

    #[test]
    fn pivot_table_writes_pivot_with_and_without_group_by() {
        let op = operation(PIVOT_TABLE).expect("pivot-table is held");
        let with_group = model_sql(
            op,
            "orders",
            "by_product",
            json!({ "on": ["product"], "values": "sum(amount)", "group_by": ["region"] }),
        );
        assert!(
            with_group
                .starts_with("BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"by_product\" AS\n")
        );
        assert!(with_group.contains("PARTITION BY lower(__arc_key)"));
        assert!(with_group.contains("WHEN lower(__arc_key) IN ('region')"));
        assert!(with_group.contains(
            "PIVOT __arc_src\nON product\nUSING sum(amount)\nGROUP BY region;\nCOMMIT;\n"
        ));

        let without_group = model_sql(
            op,
            "order",
            "pivoted",
            json!({ "on": ["select", "region name"], "values": "sum(amount) AS total, count(*) AS n" }),
        );
        assert!(without_group.contains("concat_ws('_', coalesce(CAST(\"select\" AS VARCHAR), 'NULL'), coalesce(CAST(\"region name\" AS VARCHAR), 'NULL')) AS __arc_key"));
        assert!(without_group.contains("FROM \"order\""));
        assert!(without_group.contains("PIVOT __arc_src\nON \"select\", \"region name\"\nUSING sum(amount) AS total, count(*) AS n;\nCOMMIT;\n"));
    }

    #[test]
    fn pivot_table_refuses_duplicates_overlap_and_bad_values() {
        let op = operation(PIVOT_TABLE).unwrap();
        for (bad, expected) in [
            (
                json!({ "on": ["region", "REGION"], "values": "sum(amount)" }),
                "appears twice in `on`",
            ),
            (
                json!({ "on": ["product"], "values": "sum(amount)", "group_by": ["region", "Region"] }),
                "appears twice in `group_by`",
            ),
            (
                json!({ "on": ["product"], "values": "sum(amount)", "group_by": ["PRODUCT"] }),
                "appears in both `on` and `group_by`",
            ),
            (
                json!({ "on": ["product"], "values": "sum(amount); DROP TABLE orders" }),
                "holds a `;`",
            ),
            (
                json!({ "on": ["product"], "values": "sum(amount) -- comment" }),
                "is not one SQL select list",
            ),
            (
                json!({ "on": ["product"], "values": "sum(amount) GROUP BY region" }),
                "is not one SQL select list",
            ),
        ] {
            let err = op
                .admit(&args(bad.clone()))
                .expect_err(&format!("expected refusal for {bad}"));
            assert!(err.to_string().contains(expected), "for {bad}, got: {err}");
        }
    }

    #[test]
    fn unpivot_table_writes_exclude_and_include_nulls_and_defaults() {
        let op = operation(UNPIVOT_TABLE).expect("unpivot-table is held");
        let default_sql = model_sql(
            op,
            "sales",
            "long_sales",
            json!({ "columns": ["q1", "q2"] }),
        );
        assert_eq!(
            default_sql,
            "BEGIN TRANSACTION;\n\
             CREATE OR REPLACE TABLE \"long_sales\" AS\n\
             SELECT *\n\
             FROM sales\n\
             UNPIVOT EXCLUDE NULLS (__arc_unpivot_val FOR __arc_unpivot_name IN (q1, q2));\n\
             ALTER TABLE \"long_sales\" RENAME COLUMN __arc_unpivot_name TO name;\n\
             ALTER TABLE \"long_sales\" RENAME COLUMN __arc_unpivot_val TO value;\n\
             COMMIT;\n"
        );

        let custom_sql = model_sql(
            op,
            "sales",
            "long_sales",
            json!({
                "columns": ["q1", "select"],
                "name_column": "quarter",
                "value_column": "amount",
                "nulls": "include"
            }),
        );
        assert_eq!(
            custom_sql,
            "BEGIN TRANSACTION;\n\
             CREATE OR REPLACE TABLE \"long_sales\" AS\n\
             SELECT *\n\
             FROM sales\n\
             UNPIVOT INCLUDE NULLS (__arc_unpivot_val FOR __arc_unpivot_name IN (q1, \"select\"));\n\
             ALTER TABLE \"long_sales\" RENAME COLUMN __arc_unpivot_name TO quarter;\n\
             ALTER TABLE \"long_sales\" RENAME COLUMN __arc_unpivot_val TO amount;\n\
             COMMIT;\n"
        );
    }

    #[test]
    fn unpivot_table_refuses_duplicate_columns_and_clashing_output_names() {
        let op = operation(UNPIVOT_TABLE).unwrap();
        for (bad, expected) in [
            (
                json!({ "columns": ["q1", "Q1"] }),
                "appears twice in `columns`",
            ),
            (
                json!({ "columns": ["q1"], "name_column": "val", "value_column": "VAL" }),
                "must differ",
            ),
            (
                json!({ "columns": ["q1"], "name_column": "value" }),
                "must differ",
            ),
            (
                json!({ "columns": ["q1"], "nulls": "maybe" }),
                "is one of `exclude`, `include`",
            ),
        ] {
            let err = op
                .admit(&args(bad.clone()))
                .expect_err(&format!("expected refusal for {bad}"));
            assert!(err.to_string().contains(expected), "for {bad}, got: {err}");
        }
    }

    #[test]
    fn transpose_table_writes_each_combination_of_header_columns_and_type() {
        let op = operation(TRANSPOSE_TABLE).expect("transpose-table is held");
        let bare = model_sql(op, "metrics", "t_bare", json!({}));
        assert!(bare.contains(
            "'row_' || lpad(CAST(row_number() OVER () AS VARCHAR), CAST(length(CAST(count(*) OVER () AS VARCHAR)) AS INTEGER), '0') AS __arc_header, *"
        ));
        assert!(bare.contains(
            "UNPIVOT INCLUDE NULLS (__arc_val FOR __arc_name IN (COLUMNS(* EXCLUDE (__arc_header))))"
        ));
        assert!(bare.contains("ALTER TABLE \"t_bare\" RENAME COLUMN __arc_name TO \"column\";"));

        let with_all = model_sql(
            op,
            "metrics",
            "t_full",
            json!({
                "header_column": "customer",
                "columns": ["lat", "lon"],
                "name_column": "measure",
                "value_type": "VARCHAR"
            }),
        );
        assert!(with_all.contains("coalesce(CAST(customer AS VARCHAR), 'NULL') AS __arc_header"));
        assert!(with_all.contains("duplicate header value in transpose-table"));
        assert!(with_all.contains("CAST(lat AS VARCHAR) AS lat, CAST(lon AS VARCHAR) AS lon"));
        assert!(
            with_all.contains("UNPIVOT INCLUDE NULLS (__arc_val FOR __arc_name IN (lat, lon))")
        );
        assert!(with_all.contains("ALTER TABLE \"t_full\" RENAME COLUMN __arc_name TO measure;"));

        let star_cast = model_sql(
            op,
            "metrics",
            "t_star_cast",
            json!({ "header_column": "customer", "value_type": "VARCHAR" }),
        );
        assert!(star_cast.contains("CAST(COLUMNS(* EXCLUDE (customer)) AS VARCHAR)"));

        let cols_no_cast = model_sql(
            op,
            "metrics",
            "t_cols",
            json!({ "header_column": "customer", "columns": ["lat", "lon"] }),
        );
        assert!(cols_no_cast.contains("AS __arc_header, lat, lon\n"));
    }

    #[test]
    fn transpose_table_refuses_duplicate_columns_header_overlap_and_bad_type() {
        let op = operation(TRANSPOSE_TABLE).unwrap();
        for (bad, expected) in [
            (
                json!({ "columns": ["lat", "LAT"] }),
                "appears twice in `columns`",
            ),
            (
                json!({ "header_column": "customer", "columns": ["CUSTOMER", "lat"] }),
                "appears in both `header_column` and `columns`",
            ),
            (
                json!({ "value_type": "VARCHAR) --" }),
                "is not one SQL type",
            ),
        ] {
            let err = op
                .admit(&args(bad.clone()))
                .expect_err(&format!("expected refusal for {bad}"));
            assert!(err.to_string().contains(expected), "for {bad}, got: {err}");
        }
    }

    #[test]
    fn rollup_rows_writes_rollup_cube_and_grouping_sets() {
        let op = operation(ROLLUP_ROWS).expect("rollup-rows is held");
        let rollup = model_sql(
            op,
            "orders",
            "subtotals",
            json!({
                "group_by": ["region", "product"],
                "aggregates": "sum(amount) AS total",
                "grouping_column": "level"
            }),
        );
        assert_eq!(
            rollup,
            "BEGIN TRANSACTION;\n\
             CREATE OR REPLACE TABLE \"subtotals\" AS\n\
             SELECT region, product, sum(amount) AS total, grouping(region, product) AS __arc_derived\n\
             FROM orders\n\
             GROUP BY ROLLUP (region, product);\n\
             ALTER TABLE \"subtotals\" RENAME COLUMN __arc_derived TO level;\n\
             COMMIT;\n"
        );

        let cube = model_sql(
            op,
            "orders",
            "cubed",
            json!({
                "group_by": ["region", "product"],
                "aggregates": "sum(amount) AS total",
                "mode": "cube"
            }),
        );
        assert_eq!(
            cube,
            "CREATE OR REPLACE TABLE \"cubed\" AS\nSELECT region, product, sum(amount) AS total\nFROM orders\nGROUP BY CUBE (region, product);\n"
        );

        let gsets = model_sql(
            op,
            "orders",
            "custom_sets",
            json!({
                "group_by": ["region", "product"],
                "aggregates": "sum(amount) AS total",
                "mode": "grouping_sets",
                "sets": "(region), (product), ()"
            }),
        );
        assert_eq!(
            gsets,
            "CREATE OR REPLACE TABLE \"custom_sets\" AS\nSELECT region, product, sum(amount) AS total\nFROM orders\nGROUP BY GROUPING SETS ((region), (product), ()\n);\n"
        );
    }

    #[test]
    fn rollup_rows_refuses_bad_modes_sets_clashes_and_injections() {
        let op = operation(ROLLUP_ROWS).unwrap();
        for (bad, expected) in [
            (
                json!({ "group_by": ["region", "REGION"], "aggregates": "count(*) AS n" }),
                "appears twice in `group_by`",
            ),
            (
                json!({ "group_by": ["region"], "aggregates": "count(*) AS n", "grouping_column": "REGION" }),
                "appears in both `group_by` and `grouping_column`",
            ),
            (
                json!({ "group_by": ["region"], "aggregates": "count(*) AS n", "mode": "grouping_sets" }),
                "needs `sets`",
            ),
            (
                json!({ "group_by": ["region"], "aggregates": "count(*) AS n", "mode": "rollup", "sets": "(region)" }),
                "only taken when `mode` is `grouping_sets`",
            ),
            (
                json!({ "group_by": ["region"], "aggregates": "count(*) AS n", "mode": "grouping_sets", "sets": "   " }),
                "is empty or blank",
            ),
            (
                json!({ "group_by": ["region"], "aggregates": "count(*) AS n", "mode": "grouping_sets", "sets": "(__arc_probe)" }),
                "reserves",
            ),
            (
                json!({ "group_by": ["region"], "aggregates": "count(*) AS n", "mode": "grouping_sets", "sets": "(region)); DROP TABLE orders" }),
                "holds a `;`",
            ),
            (
                json!({ "group_by": ["region"], "aggregates": "count(*) AS n", "mode": "grouping_sets", "sets": "(region)) ORDER BY (1" }),
                "does not stay inside `GROUPING SETS (...)`",
            ),
            (
                json!({ "group_by": ["region"], "aggregates": "count(*) AS n", "mode": "grouping_sets", "sets": "(region)) HAVING (count(*) > 0" }),
                "does not stay inside `GROUPING SETS (...)`",
            ),
            (
                json!({ "group_by": ["region"], "aggregates": "count(*) AS n", "mode": "grouping_sets", "sets": "(region)) QUALIFY (count(*) > 0" }),
                "does not stay inside `GROUPING SETS (...)`",
            ),
            (
                json!({ "group_by": ["region"], "aggregates": "count(*) AS n", "mode": "grouping_sets", "sets": "(1)" }),
                "holds a constant",
            ),
            (
                json!({ "group_by": ["region"], "aggregates": "count(*) AS n", "mode": "grouping_sets", "sets": "not valid (" }),
                "is not a valid SQL `GROUPING SETS` list",
            ),
        ] {
            let err = op
                .admit(&args(bad.clone()))
                .expect_err(&format!("expected refusal for {bad}"));
            assert!(err.to_string().contains(expected), "for {bad}, got: {err}");
        }
    }

    #[test]
    fn window_column_writes_transaction_with_over_clauses() {
        let op = operation(WINDOW_COLUMN).expect("window-column is held");
        let full = model_sql(
            op,
            "orders",
            "running",
            json!({
                "column": "running_total",
                "expression": "sum(amount)",
                "partition_by": "product",
                "order_by": "order_date asc, order_id asc",
                "frame": "ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW"
            }),
        );
        assert_eq!(
            full,
            "BEGIN TRANSACTION;\n\
             CREATE OR REPLACE TABLE \"running\" AS\n\
             SELECT *, sum(amount) OVER (PARTITION BY product\n\
             ORDER BY order_date asc, order_id asc\n\
             ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW\n\
             ) AS __arc_derived\n\
             FROM orders;\n\
             ALTER TABLE \"running\" RENAME COLUMN __arc_derived TO running_total;\n\
             COMMIT;\n"
        );

        let grand = model_sql(
            op,
            "orders",
            "with_grand",
            json!({ "column": "grand total", "expression": "sum(amount)" }),
        );
        assert!(grand.contains("SELECT *, sum(amount) OVER () AS __arc_derived"));
        assert!(grand.contains("RENAME COLUMN __arc_derived TO \"grand total\";"));
    }

    #[test]
    fn window_column_refuses_bad_expressions_constants_and_breakouts() {
        let op = operation(WINDOW_COLUMN).unwrap();
        for (bad, expected) in [
            (
                json!({ "column": "x", "expression": "amount + 1" }),
                "do not read as one SQL window expression",
            ),
            (
                json!({ "column": "x", "expression": "sum(amount) OVER ()" }),
                "do not read as one SQL window expression",
            ),
            (
                json!({ "column": "x", "expression": "sum(amount)", "partition_by": "1" }),
                "holds a constant",
            ),
            (
                json!({ "column": "x", "expression": "sum(amount)", "order_by": "1 desc" }),
                "holds a constant",
            ),
            (
                json!({ "column": "x", "expression": "sum(amount)", "order_by": "__arc_probe" }),
                "reserves",
            ),
            (
                json!({ "column": "x", "expression": "sum(amount)", "order_by": "amount; DROP TABLE orders" }),
                "holds a `;`",
            ),
            (
                json!({ "column": "x", "expression": "sum(amount)", "order_by": "amount LIMIT 1" }),
                "do not read as one SQL window expression",
            ),
            (
                json!({ "column": "x", "expression": "sum(amount)", "frame": "   " }),
                "is empty or blank",
            ),
            (
                json!({ "column": "x", "expression": "sum(amount)", "frame": "__arc_probe" }),
                "reserves",
            ),
            (
                json!({ "column": "x", "expression": "sum(amount)", "frame": "ROWS UNBOUNDED PRECEDING); DROP TABLE orders" }),
                "holds a `;`",
            ),
            (
                json!({ "column": "x", "expression": "sum(amount)", "frame": "ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) + (1" }),
                "do not read as one SQL window expression",
            ),
        ] {
            let err = op
                .admit(&args(bad.clone()))
                .expect_err(&format!("expected refusal for {bad}"));
            assert!(err.to_string().contains(expected), "for {bad}, got: {err}");
        }
    }

    #[test]
    fn normalise_table_writes_list_and_indexed_columns() {
        let op = operation(NORMALISE_TABLE).expect("normalise-table is held");
        let sql = model_sql(
            op,
            "orders",
            "customer_items",
            json!({
                "group_by": ["customer"],
                "value": "product",
                "count": 2,
                "order_by": "order_date asc"
            }),
        );
        assert_eq!(
            sql,
            "CREATE OR REPLACE TABLE \"customer_items\" AS\n\
             WITH __arc_grouped AS (\n\
               SELECT customer, list(product ORDER BY order_date asc\n) AS __arc_items\n\
               FROM orders\n\
               GROUP BY customer\n\
             )\n\
             SELECT customer, __arc_items[1] AS product_1, __arc_items[2] AS product_2\n\
             FROM __arc_grouped;\n"
        );

        let custom = model_sql(
            op,
            "orders",
            "customer_items",
            json!({
                "group_by": ["customer"],
                "value": "product",
                "count": 2,
                "prefix": "item "
            }),
        );
        assert!(custom.contains("list(product) AS __arc_items"));
        assert!(custom.contains("__arc_items[1] AS \"item 1\", __arc_items[2] AS \"item 2\""));
    }

    #[test]
    fn normalise_table_refuses_duplicates_clashes_bad_prefix_and_bad_order() {
        let op = operation(NORMALISE_TABLE).unwrap();
        for (bad, expected) in [
            (
                json!({ "group_by": ["customer", "CUSTOMER"], "value": "product", "count": 2 }),
                "appears twice in `group_by`",
            ),
            (
                json!({ "group_by": ["customer"], "value": "product", "count": 2, "prefix": "" }),
                "is empty",
            ),
            (
                json!({ "group_by": ["customer"], "value": "product", "count": 2, "prefix": "a\nb" }),
                "holds a control character",
            ),
            (
                json!({ "group_by": ["product_1"], "value": "product", "count": 2 }),
                "clashes with a column in `group_by`",
            ),
            (
                json!({ "group_by": ["customer"], "value": "product", "count": 0 }),
                "has a minimum of 1",
            ),
            (
                json!({ "group_by": ["customer"], "value": "product", "count": 2, "order_by": "__arc_probe" }),
                "reserves",
            ),
            (
                json!({ "group_by": ["customer"], "value": "product", "count": 2, "order_by": "order_date; DROP TABLE orders" }),
                "holds a `;`",
            ),
            (
                json!({ "group_by": ["customer"], "value": "product", "count": 2, "order_by": "1 desc" }),
                "holds a constant",
            ),
            (
                json!({ "group_by": ["customer"], "value": "product", "count": 2, "order_by": "order_date LIMIT 1" }),
                "does not stay inside `list(... ORDER BY ...)`",
            ),
        ] {
            let err = op
                .admit(&args(bad.clone()))
                .expect_err(&format!("expected refusal for {bad}"));
            assert!(err.to_string().contains(expected), "for {bad}, got: {err}");
        }
    }

    #[test]
    fn split_table_writes_all_four_modes_for_tagging_and_extraction() {
        let op = operation(SPLIT_TABLE).expect("split-table is held");

        let by_key_tag = model_sql(op, "orders", "s1", json!({ "column": "region" }));
        assert!(by_key_tag.contains("dense_rank() OVER (ORDER BY region) AS __arc_derived"));
        assert!(by_key_tag.contains("RENAME COLUMN __arc_derived TO split;"));

        let by_key_val = model_sql(
            op,
            "orders",
            "s2",
            json!({ "column": "region", "value": "'north'" }),
        );
        assert_eq!(
            by_key_val,
            "CREATE OR REPLACE TABLE \"s2\" AS\nSELECT *\nFROM orders\nWHERE region IS NOT DISTINCT FROM ('north');\n"
        );

        let by_key_part = model_sql(op, "orders", "s3", json!({ "column": "region", "part": 2 }));
        assert_eq!(
            by_key_part,
            "CREATE OR REPLACE TABLE \"s3\" AS\nSELECT *\nFROM orders\nQUALIFY dense_rank() OVER (ORDER BY region) = 2;\n"
        );

        let by_size_tag = model_sql(
            op,
            "orders",
            "s4",
            json!({ "mode": "by_size", "size": 100, "order_by": "id asc", "split_column": "chunk" }),
        );
        assert!(
            by_size_tag.contains(
                "((row_number() OVER (ORDER BY id asc\n) - 1) // 100) + 1 AS __arc_derived"
            )
        );
        assert!(by_size_tag.contains("RENAME COLUMN __arc_derived TO chunk;"));

        let by_size_part = model_sql(
            op,
            "orders",
            "s5",
            json!({ "mode": "by_size", "size": 50, "part": 1 }),
        );
        assert!(by_size_part.contains("QUALIFY ((row_number() OVER () - 1) // 50) + 1 = 1;"));

        let by_parts_tile = model_sql(
            op,
            "orders",
            "s6",
            json!({ "mode": "by_parts", "parts": 4, "part": 2, "order_by": "amount desc" }),
        );
        assert!(by_parts_tile.contains("QUALIFY ntile(4) OVER (ORDER BY amount desc\n) = 2;"));

        let by_parts_tile_tag = model_sql(
            op,
            "orders",
            "s6b",
            json!({ "mode": "by_parts", "parts": 4 }),
        );
        assert!(by_parts_tile_tag.contains("ntile(4) OVER () AS __arc_derived"));

        let by_parts_hash = model_sql(
            op,
            "orders",
            "s7",
            json!({ "mode": "by_parts", "parts": 3, "column": "customer", "part": 1 }),
        );
        assert!(by_parts_hash.contains("WHERE (hash(customer) % 3::UBIGINT)::BIGINT + 1 = 1;"));

        let by_parts_hash_tag = model_sql(
            op,
            "orders",
            "s7b",
            json!({ "mode": "by_parts", "parts": 3, "column": "customer" }),
        );
        assert!(
            by_parts_hash_tag
                .contains("(hash(customer) % 3::UBIGINT)::BIGINT + 1 AS __arc_derived")
        );

        let by_cond_all = model_sql(
            op,
            "orders",
            "s8",
            json!({ "mode": "by_condition", "condition": "amount > 100" }),
        );
        assert!(by_cond_all.contains("coalesce((amount > 100\n), false) AS __arc_derived"));

        let by_cond_match = model_sql(
            op,
            "orders",
            "s9",
            json!({ "mode": "by_condition", "condition": "amount > 100", "branch": "matching" }),
        );
        assert_eq!(
            by_cond_match,
            "CREATE OR REPLACE TABLE \"s9\" AS\nSELECT *\nFROM orders\nWHERE (amount > 100\n);\n"
        );

        let by_cond_rem = model_sql(
            op,
            "orders",
            "s10",
            json!({ "mode": "by_condition", "condition": "amount > 100", "branch": "remainder" }),
        );
        assert_eq!(
            by_cond_rem,
            "CREATE OR REPLACE TABLE \"s10\" AS\nSELECT *\nFROM orders\nWHERE NOT coalesce((amount > 100\n), false);\n"
        );
    }

    #[test]
    fn split_table_refuses_invalid_mode_combinations_and_injections() {
        let op = operation(SPLIT_TABLE).unwrap();
        for (bad, expected) in [
            (json!({}), "needs the argument `column`"),
            (
                json!({ "column": "region", "size": 10 }),
                "is not used when `mode` is `by_key`",
            ),
            (
                json!({ "column": "region", "value": "'a'", "part": 1 }),
                "cannot be given together",
            ),
            (
                json!({ "column": "region", "value": "'a'", "split_column": "s" }),
                "only used when keeping all rows",
            ),
            (json!({ "mode": "by_size" }), "needs the argument `size`"),
            (
                json!({ "mode": "by_size", "size": 10, "column": "region" }),
                "is not used when `mode` is `by_size`",
            ),
            (
                json!({ "mode": "by_size", "size": 10, "part": 1, "split_column": "s" }),
                "only used when keeping all rows",
            ),
            (
                json!({ "mode": "by_size", "size": 10, "order_by": "__arc_probe" }),
                "reserves",
            ),
            (
                json!({ "mode": "by_size", "size": 10, "order_by": "id; DROP TABLE orders" }),
                "holds a `;`",
            ),
            (
                json!({ "mode": "by_size", "size": 10, "order_by": "1 desc" }),
                "holds a constant",
            ),
            (
                json!({ "mode": "by_size", "size": 10, "order_by": "id LIMIT 1" }),
                "does not stay inside `OVER (ORDER BY ...)`",
            ),
            (json!({ "mode": "by_parts" }), "needs the argument `parts`"),
            (
                json!({ "mode": "by_parts", "parts": 2, "size": 10 }),
                "is not used when `mode` is `by_parts`",
            ),
            (
                json!({ "mode": "by_parts", "parts": 2, "column": "k", "order_by": "id" }),
                "has no effect when `by_parts` hash-partitions on `column`",
            ),
            (
                json!({ "mode": "by_parts", "parts": 2, "part": 3 }),
                "cannot exceed `parts`",
            ),
            (
                json!({ "mode": "by_condition" }),
                "needs the argument `condition`",
            ),
            (
                json!({ "mode": "by_condition", "condition": "a > 1", "column": "a" }),
                "is not used when `mode` is `by_condition`",
            ),
            (
                json!({ "mode": "by_condition", "condition": "a > 1", "branch": "matching", "split_column": "s" }),
                "only used when keeping all rows",
            ),
            (
                json!({ "mode": "by_condition", "condition": "a > 1; DROP TABLE orders" }),
                "holds a `;`",
            ),
            (
                json!({ "mode": "by_condition", "condition": "a > 1) OR (1 = 1" }),
                "not one SQL statement",
            ),
            (
                json!({ "mode": "by_condition", "condition": "a > 1 ORDER BY id" }),
                "does not stay inside `WHERE (...)`",
            ),
        ] {
            let err = op
                .admit(&args(bad.clone()))
                .expect_err(&format!("expected refusal for {bad}"));
            assert!(err.to_string().contains(expected), "for {bad}, got: {err}");
        }
    }

    #[test]
    fn correlate_columns_writes_numeric_and_crosstab_pairs_and_matrices() {
        let op = operation(CORRELATE_COLUMNS).expect("correlate-columns is held");

        let pearson_pairs = model_sql(op, "nums", "c1", json!({ "columns": ["x", "y's"] }));
        assert!(pearson_pairs.contains("('y''s', CAST(\"y's\" AS DOUBLE))"));
        assert!(pearson_pairs.contains("corr(a.v, b.v) AS value"));

        let pearson_matrix = model_sql(
            op,
            "nums",
            "c2",
            json!({ "columns": ["x", "y"], "shape": "matrix" }),
        );
        assert!(
            pearson_matrix
                .contains("PIVOT __arc_pairs ON column_b USING first(value) GROUP BY column_a")
        );

        let cov_samp = model_sql(
            op,
            "nums",
            "c3",
            json!({ "columns": ["x", "y"], "method": "covariance_sample" }),
        );
        assert!(cov_samp.contains("covar_samp(a.v, b.v) AS value"));

        let cov_pop = model_sql(
            op,
            "nums",
            "c4",
            json!({ "columns": ["x", "y"], "method": "covariance_population" }),
        );
        assert!(cov_pop.contains("covar_pop(a.v, b.v) AS value"));

        let spearman_pairs = model_sql(
            op,
            "nums",
            "c5",
            json!({ "columns": ["x", "y"], "method": "spearman" }),
        );
        assert!(spearman_pairs.contains("__arc_ranked"));
        assert!(
            spearman_pairs
                .contains("SELECT column_a, column_b, corr(ra, rb) AS value, count(*) AS n")
        );

        let spearman_matrix = model_sql(
            op,
            "nums",
            "c6",
            json!({ "columns": ["x", "y"], "method": "spearman", "shape": "matrix" }),
        );
        assert!(
            spearman_matrix
                .contains("PIVOT __arc_pairs ON column_b USING first(value) GROUP BY column_a")
        );

        let xtab_pairs = model_sql(
            op,
            "orders",
            "c7",
            json!({ "columns": ["region", "product"], "method": "crosstab" }),
        );
        assert!(xtab_pairs.contains("count(__arc_src.__arc_hit) AS n"));
        assert!(
            xtab_pairs
                .contains("ORDER BY __arc_r.__arc_row NULLS LAST, __arc_c.__arc_col NULLS LAST;")
        );

        let xtab_matrix = model_sql(
            op,
            "orders",
            "c8",
            json!({ "columns": ["region", "product"], "method": "crosstab", "shape": "matrix" }),
        );
        assert!(xtab_matrix.contains("duplicate crosstab column label"));
        assert!(xtab_matrix.contains(
            "PIVOT __arc_pairs ON __arc_col_key USING first(__arc_n) GROUP BY __arc_row"
        ));
        assert!(xtab_matrix.contains("ALTER TABLE \"c8\" RENAME COLUMN __arc_row TO region;"));
    }

    #[test]
    fn correlate_columns_refuses_too_few_duplicates_and_three_column_crosstab() {
        let op = operation(CORRELATE_COLUMNS).unwrap();
        for (bad, expected) in [
            (
                json!({ "columns": ["x"] }),
                "shorter than its `minItems` of 2",
            ),
            (
                json!({ "columns": ["x", "X"] }),
                "appears twice in `columns`",
            ),
            (
                json!({ "columns": ["a", "b", "c"], "method": "crosstab" }),
                "takes exactly two columns, not 3",
            ),
            (
                json!({ "columns": ["region", "N"], "method": "crosstab" }),
                "clashes with a source column named `n`",
            ),
            (
                json!({ "columns": ["column_a", "y"], "shape": "matrix" }),
                "clashes with a source column named `column_a`",
            ),
            (
                json!({ "columns": ["x", "COLUMN_A"], "method": "spearman", "shape": "matrix" }),
                "clashes with a source column named `column_a`",
            ),
            (
                json!({ "columns": ["a", "b"], "method": "kendall" }),
                "is one of",
            ),
            (
                json!({ "columns": ["a", "b"], "shape": "wide" }),
                "is one of `pairs`, `matrix`",
            ),
        ] {
            let err = op
                .admit(&args(bad.clone()))
                .expect_err(&format!("expected refusal for {bad}"));
            assert!(err.to_string().contains(expected), "for {bad}, got: {err}");
        }
        // `pairs` shape still admits a source column named `column_a`.
        op.admit(&args(json!({ "columns": ["column_a", "y"] })))
            .expect("pairs shape admits `column_a`");
    }
}
