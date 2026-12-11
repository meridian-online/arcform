//! Table-shaping and correlation catalogue operations: `pivot-table`,
//! `unpivot-table`, `transpose-table`, and `rollup-rows` (with the remaining
//! four operations in the batch added beside them).
//!
//! Kept in a private submodule of `record` so `src/record.rs` stays focused on
//! the recording pipeline and shared probes while every catalogue entry still
//! flows through one `CATALOGUE` table.

use std::collections::HashSet;

use super::*;

pub(super) const PIVOT_TABLE: &str = "pivot-table";
pub(super) const UNPIVOT_TABLE: &str = "unpivot-table";
pub(super) const TRANSPOSE_TABLE: &str = "transpose-table";
pub(super) const ROLLUP_ROWS: &str = "rollup-rows";

const UNPIVOT_NULLS: [&str; 2] = ["exclude", "include"];
const ROLLUP_MODES: [&str; 3] = ["rollup", "cube", "grouping_sets"];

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

fn pivot_table_sql(recording: &Recording) -> String {
    let on = column_list(recording.arguments, "on");
    let values = recording.text("values");
    let group_by = if recording.arguments.contains_key("group_by") {
        format!(
            "\nGROUP BY {}",
            column_list(recording.arguments, "group_by")
        )
    } else {
        String::new()
    };
    format!(
        "CREATE OR REPLACE TABLE {} AS\nPIVOT {}\nON {on}\nUSING {values}{group_by};\n",
        quote_ident(recording.name),
        from_ident(recording.on),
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
        "CREATE OR REPLACE TABLE {} AS\nSELECT *\nFROM {}\nUNPIVOT {nulls} ({value_col} FOR {name_col} IN ({cols}));\n",
        quote_ident(recording.name),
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
                "description": "The column whose values (cast to `VARCHAR`) name the transposed columns; \
                    when omitted, rows become `row_1`, `row_2` and so on.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "The columns to become rows in the transposed table; \
                    when omitted, every column other than `header_column` is transposed.",
            },
            "name_column": {
                "type": "string",
                "description": "The name of the first output column holding original column names; \
                    `column` by default. Internal names `__arc_header` and `__arc_val` are reserved.",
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
    let header_col = recording
        .arguments
        .get("header_column")
        .and_then(serde_json::Value::as_str);
    let header_expr = match header_col {
        Some(h) => format!("coalesce(CAST({} AS VARCHAR), 'NULL')", column_ident(h)),
        None => "'row_' || CAST(row_number() OVER () AS VARCHAR)".to_string(),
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
    format!(
        "CREATE OR REPLACE TABLE {} AS\n\
         WITH __arc_src AS (\n\
           SELECT {header_expr} AS __arc_header, {select_cols}\n\
           FROM {}\n\
         ),\n\
         __arc_unpivoted AS (\n\
           SELECT __arc_header, {name_col}, __arc_val\n\
           FROM __arc_src\n\
           UNPIVOT INCLUDE NULLS (__arc_val FOR {name_col} IN ({unpivot_in}))\n\
         )\n\
         PIVOT __arc_unpivoted ON __arc_header USING first(__arc_val) GROUP BY {name_col} ORDER BY {name_col};\n",
        quote_ident(recording.name),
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
    let group_cols = column_list(recording.arguments, "group_by");
    let aggregates = recording.text("aggregates");
    let grouping_expr = match recording
        .arguments
        .get("grouping_column")
        .and_then(serde_json::Value::as_str)
    {
        Some(col) => format!(", grouping({group_cols}) AS {}", column_ident(col)),
        None => String::new(),
    };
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
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT {group_cols}, {aggregates}{grouping_expr}\nFROM {}\nGROUP BY {group_clause};\n",
        quote_ident(recording.name),
        from_ident(recording.on),
    )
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
        assert_eq!(
            with_group,
            "CREATE OR REPLACE TABLE \"by_product\" AS\nPIVOT orders\nON product\nUSING sum(amount)\nGROUP BY region;\n"
        );

        let without_group = model_sql(
            op,
            "order",
            "pivoted",
            json!({ "on": ["select", "region name"], "values": "sum(amount) AS total, count(*) AS n" }),
        );
        assert_eq!(
            without_group,
            "CREATE OR REPLACE TABLE \"pivoted\" AS\nPIVOT \"order\"\nON \"select\", \"region name\"\nUSING sum(amount) AS total, count(*) AS n;\n"
        );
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
            "CREATE OR REPLACE TABLE \"long_sales\" AS\nSELECT *\nFROM sales\nUNPIVOT EXCLUDE NULLS (value FOR name IN (q1, q2));\n"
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
            "CREATE OR REPLACE TABLE \"long_sales\" AS\nSELECT *\nFROM sales\nUNPIVOT INCLUDE NULLS (amount FOR quarter IN (q1, \"select\"));\n"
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
        assert!(
            bare.contains("'row_' || CAST(row_number() OVER () AS VARCHAR) AS __arc_header, *")
        );
        assert!(bare.contains("UNPIVOT INCLUDE NULLS (__arc_val FOR \"column\" IN (COLUMNS(* EXCLUDE (__arc_header))))"));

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
        assert!(with_all.contains("CAST(lat AS VARCHAR) AS lat, CAST(lon AS VARCHAR) AS lon"));
        assert!(with_all.contains("UNPIVOT INCLUDE NULLS (__arc_val FOR measure IN (lat, lon))"));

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
            "CREATE OR REPLACE TABLE \"subtotals\" AS\nSELECT region, product, sum(amount) AS total, grouping(region, product) AS level\nFROM orders\nGROUP BY ROLLUP (region, product);\n"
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
}
