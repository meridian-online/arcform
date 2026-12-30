//! Local acquisition and DDL catalogue operations: `read-file`,
//! `read-delimited`, `list-files`, `generate-rows`, and `manage-ddl`.
//!
//! Kept in a private submodule of `record` (alongside `table_ops`) so
//! `src/record.rs` stays focused on the recording pipeline (shared probes live
//! in `src/record/arguments.rs`) while every catalogue entry still flows
//! through one `CATALOGUE` table.

use std::collections::HashSet;

use super::*;

pub(super) const READ_DELIMITED: &str = "read-delimited";
pub(super) const LIST_FILES: &str = "list-files";
pub(super) const GENERATE_ROWS: &str = "generate-rows";
pub(super) const MANAGE_DDL: &str = "manage-ddl";

const READ_DELIMITED_MODES: [&str; 2] = ["delimited", "fixed_width"];
const GENERATE_MODES: [&str; 4] = ["series", "dates", "repeat", "values"];
const DDL_ACTIONS: [&str; 8] = [
    "create_table",
    "create_view",
    "alter_table",
    "truncate_table",
    "drop_table",
    "drop_view",
    "create_index",
    "drop_index",
];
const ALTER_ACTIONS: [&str; 10] = [
    "add_column",
    "drop_column",
    "rename_column",
    "alter_column_type",
    "set_not_null",
    "drop_not_null",
    "set_default",
    "drop_default",
    "rename_table",
    "add_primary_key",
];

const DDL_OUT_TABLE: Role = Role {
    name: "out",
    kind: "table",
    list: false,
    required: false,
    of: None,
    min_items: None,
    description: "The table or view created (`target`, or the step's name when `target` is \
        omitted) by `create_table` or `create_view`, `new_name` for `alter_table` with \
        `rename_table`, and no table for the other alter, truncate, drop and index actions.",
};

pub(super) const READ_DELIMITED_OP: Operation = Operation {
    long_name: READ_DELIMITED,
    stage: Stage::Connect,
    summary: "Reads a CSV, TSV, custom-delimited or fixed-width text file into a table with explicit parsing options.",
    reads: &[],
    writes: &[STEP_TABLE],
    parameters: read_delimited_parameters,
    sql: read_delimited_sql,
    recognised: None,
    checks: Some(read_delimited_checks),
    reads_checks: None,
    notes: Some(read_file_notes),
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const LIST_FILES_OP: Operation = Operation {
    long_name: LIST_FILES,
    stage: Stage::Connect,
    summary: "Lists files matching a path or glob pattern with their sizes and modification timestamps.",
    reads: &[],
    writes: &[STEP_TABLE],
    parameters: list_files_parameters,
    sql: list_files_sql,
    recognised: None,
    checks: Some(list_files_checks),
    reads_checks: None,
    notes: Some(read_file_notes),
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const GENERATE_ROWS_OP: Operation = Operation {
    long_name: GENERATE_ROWS,
    stage: Stage::Connect,
    summary: "Generates a synthetic table of number sequences, date or timestamp spines, repeated rows or inline values.",
    reads: &[],
    writes: &[STEP_TABLE],
    parameters: generate_rows_parameters,
    sql: generate_rows_sql,
    recognised: None,
    checks: Some(generate_rows_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const MANAGE_DDL_OP: Operation = Operation {
    long_name: MANAGE_DDL,
    stage: Stage::Shape,
    summary: "Creates, alters, truncates, drops or indexes a table or view with DuckDB DDL.",
    reads: &[],
    writes: &[DDL_OUT_TABLE],
    parameters: manage_ddl_parameters,
    sql: manage_ddl_sql,
    recognised: None,
    checks: Some(manage_ddl_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

/// Existing tables referenced by a [`MANAGE_DDL`] request that must be made
/// by an earlier step of the Protocol at record time (`source` for
/// `create_view`, `target` for `alter_table`, `truncate_table`, `create_index`,
/// non-`if_exists` `drop_table`/`drop_view`, and `drop_index` when `target` is
/// supplied).
pub(super) fn manage_ddl_referenced_tables(
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Vec<&str> {
    match arg_str(arguments, "action") {
        Some("create_view") => arg_str(arguments, "source").into_iter().collect(),
        Some("alter_table" | "truncate_table" | "create_index" | "drop_index") => {
            arg_str(arguments, "target").into_iter().collect()
        }
        Some("drop_table" | "drop_view") if !arg_bool(arguments, "if_exists", false) => {
            arg_str(arguments, "target").into_iter().collect()
        }
        _ => Vec::new(),
    }
}

/// Destination table name for [`MANAGE_DDL`] `rename_table` when it differs
/// case-insensitively from `target`, which must not collide with any table
/// already made by an existing step of the Protocol.
pub(super) fn manage_ddl_rename_destination(
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Option<&str> {
    if arg_str(arguments, "action") != Some("alter_table")
        || arg_str(arguments, "alter_action") != Some("rename_table")
    {
        return None;
    }
    let target = arg_str(arguments, "target")?;
    let new_name = arg_str(arguments, "new_name")?;
    if target.to_lowercase() == new_name.to_lowercase() {
        None
    } else {
        Some(new_name)
    }
}

fn check_identifier(long_name: &str, key: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(refused(format!(
            "the argument `{key}` of `{long_name}` is empty or blank"
        )));
    }
    if value.chars().any(char::is_control) {
        return Err(refused(format!(
            "the argument `{key}` of `{long_name}` holds a control character"
        )));
    }
    Ok(())
}

fn check_unique_names(long_name: &str, key: &str, names: &[&str]) -> Result<()> {
    let mut seen = HashSet::new();
    for name in names {
        check_identifier(long_name, key, name)?;
        if !seen.insert(name.to_lowercase()) {
            return Err(refused(format!(
                "the name `{name}` is in `{key}` of `{long_name}` twice, in any case, \
                 as DuckDB folds identifiers; name each once"
            )));
        }
    }
    Ok(())
}

fn forbid_args(
    long_name: &str,
    context: &str,
    arguments: &serde_json::Map<String, serde_json::Value>,
    forbidden: &[&str],
) -> Result<()> {
    for key in forbidden {
        if arguments.contains_key(*key) {
            return Err(refused(format!(
                "`{long_name}` {context} takes no `{key}` argument"
            )));
        }
    }
    Ok(())
}

fn require_arg<'a>(
    long_name: &str,
    context: &str,
    arguments: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<&'a serde_json::Value> {
    arguments.get(key).ok_or_else(|| {
        refused(format!(
            "`{long_name}` {context} needs the argument `{key}`, and none was given"
        ))
    })
}

fn arg_bool(
    arguments: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    default: bool,
) -> bool {
    arguments
        .get(key)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(default)
}

fn arg_str<'a>(
    arguments: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<&'a str> {
    arguments.get(key).and_then(serde_json::Value::as_str)
}

fn arg_i64(arguments: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<i64> {
    arguments.get(key).and_then(serde_json::Value::as_i64)
}

// ------------------------------------------------------------ read-delimited

fn read_delimited_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["path"],
        "properties": {
            "path": {
                "type": "string",
                "x-kind": "path",
                "description": "Path, glob or URL of the delimited or fixed-width text file to read.",
            },
            "mode": {
                "type": "string",
                "enum": READ_DELIMITED_MODES,
                "default": READ_DELIMITED_MODES[0],
                "description": "How lines are split into columns: `delimited` (default) uses DuckDB \
                    `read_csv` with explicit dialect options; `fixed_width` slices each line by \
                    character positions named in `fields`.",
            },
            "delimiter": {
                "type": "string",
                "description": "Field separator string in `delimited` mode (for example `,`, `;`, `|`, \
                    or a tab character). Omit to let DuckDB auto-detect.",
            },
            "header": {
                "type": "boolean",
                "description": "Whether the first row after `skip` holds column names in `delimited` \
                    mode. Omit to let DuckDB auto-detect.",
            },
            "skip": {
                "type": "integer",
                "minimum": 0,
                "maximum": i64::MAX,
                "description": "Number of leading lines to skip at the start of each file before \
                    reading (`0` by default).",
            },
            "quote": {
                "type": "string",
                "description": "Single-byte quote character in `delimited` mode; pass an empty string \
                    to disable quoting.",
            },
            "escape": {
                "type": "string",
                "description": "Single-byte escape character inside quoted fields in `delimited` mode; \
                    pass an empty string to disable escaping.",
            },
            "null_values": {
                "type": "array",
                "items": { "type": "string" },
                "minItems": 1,
                "description": "Strings interpreted as SQL NULL in `delimited` mode (passed as \
                    `nullstr`).",
            },
            "all_varchar": {
                "type": "boolean",
                "default": false,
                "description": "Read every column as `VARCHAR` without type sniffing in `delimited` \
                    mode (refused alongside explicit `columns`).",
            },
            "null_padding": {
                "type": "boolean",
                "default": false,
                "description": "Pad short rows with NULLs instead of failing in `delimited` mode.",
            },
            "ignore_errors": {
                "type": "boolean",
                "default": false,
                "description": "Skip malformed rows instead of failing the run in `delimited` mode.",
            },
            "columns": {
                "type": "array",
                "minItems": 1,
                "description": "Explicit ordered column schema for `delimited` mode (`columns = {...}` \
                    in `read_csv`). Each entry names `name` and a DuckDB `type`.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["name", "type"],
                    "properties": {
                        "name": {
                            "type": "string",
                            "x-kind": "column",
                            "x-new": true,
                            "description": "Output column name.",
                        },
                        "type": {
                            "type": "string",
                            "x-kind": "type",
                            "description": "DuckDB type for the column (such as `INTEGER`, `VARCHAR`, \
                                `DATE`, `DECIMAL(10, 2)`).",
                        },
                    },
                },
            },
            "fields": {
                "type": "array",
                "minItems": 1,
                "description": "Ordered fixed-width column slices required in `fixed_width` mode. \
                    Each entry gives `name`, 1-based `start`, `width`, optional DuckDB `type` and \
                    optional `trim` (`true` by default).",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["name", "start", "width"],
                    "properties": {
                        "name": {
                            "type": "string",
                            "x-kind": "column",
                            "x-new": true,
                            "description": "Output column name.",
                        },
                        "start": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": i64::MAX,
                            "description": "1-based starting character position in each line.",
                        },
                        "width": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": i64::MAX,
                            "description": "Number of characters to extract from `start`.",
                        },
                        "type": {
                            "type": "string",
                            "x-kind": "type",
                            "description": "Optional DuckDB type to cast the extracted slice to; \
                                blank slices become NULL before casting.",
                        },
                        "trim": {
                            "type": "boolean",
                            "default": true,
                            "description": "Trim leading and trailing spaces from the slice (`true` \
                                by default).",
                        },
                    },
                },
            },
        },
    })
}

fn read_delimited_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let mode = arg_str(arguments, "mode").unwrap_or(READ_DELIMITED_MODES[0]);
    match mode {
        "delimited" => {
            forbid_args(
                READ_DELIMITED,
                "in `delimited` mode",
                arguments,
                &["fields"],
            )?;
            if let Some(delim) = arg_str(arguments, "delimiter") {
                if delim.is_empty() {
                    return Err(refused(format!(
                        "the `delimiter` of `{READ_DELIMITED}` cannot be empty"
                    )));
                }
                if delim.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
                    return Err(refused(format!(
                        "the `delimiter` of `{READ_DELIMITED}` cannot contain a newline or NUL character"
                    )));
                }
            }
            for opt in ["quote", "escape"] {
                if let Some(val) = arg_str(arguments, opt) {
                    if val.len() > 1 {
                        return Err(refused(format!(
                            "the `{opt}` of `{READ_DELIMITED}` must be empty or a single-byte character, not `{val}`"
                        )));
                    }
                    if val.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
                        return Err(refused(format!(
                            "the `{opt}` of `{READ_DELIMITED}` cannot be a newline or NUL character"
                        )));
                    }
                }
            }
            if let Some(nulls) = arguments
                .get("null_values")
                .and_then(serde_json::Value::as_array)
            {
                for item in nulls.iter().filter_map(serde_json::Value::as_str) {
                    if item.contains('\0') {
                        return Err(refused(format!(
                            "`null_values` of `{READ_DELIMITED}` cannot contain a NUL character"
                        )));
                    }
                }
            }
            if let Some(cols) = arguments
                .get("columns")
                .and_then(serde_json::Value::as_array)
            {
                if arg_bool(arguments, "all_varchar", false) {
                    return Err(refused(format!(
                        "`{READ_DELIMITED}` cannot combine `all_varchar: true` with explicit `columns`; \
                         set `type: \"VARCHAR\"` in `columns` or omit `columns`"
                    )));
                }
                let names: Vec<&str> = cols
                    .iter()
                    .filter_map(|c| c.get("name").and_then(serde_json::Value::as_str))
                    .collect();
                check_unique_names(READ_DELIMITED, "columns", &names)?;
            }
        }
        "fixed_width" => {
            forbid_args(
                READ_DELIMITED,
                "in `fixed_width` mode",
                arguments,
                &[
                    "delimiter",
                    "header",
                    "quote",
                    "escape",
                    "null_values",
                    "all_varchar",
                    "null_padding",
                    "ignore_errors",
                    "columns",
                ],
            )?;
            let fields = require_arg(READ_DELIMITED, "in `fixed_width` mode", arguments, "fields")?
                .as_array()
                .expect("admitted array");
            let names: Vec<&str> = fields
                .iter()
                .filter_map(|f| f.get("name").and_then(serde_json::Value::as_str))
                .collect();
            check_unique_names(READ_DELIMITED, "fields", &names)?;
        }
        _ => unreachable!("admitted mode enum"),
    }
    Ok(())
}

fn read_delimited_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let path = sql_escape(recording.text("path"));
    let mode = arg_str(recording.arguments, "mode").unwrap_or(READ_DELIMITED_MODES[0]);
    if mode == "fixed_width" {
        let skip = arg_i64(recording.arguments, "skip").unwrap_or(0);
        let fields = recording.arguments["fields"]
            .as_array()
            .expect("admitted fields");
        let projections: Vec<String> = fields
            .iter()
            .map(|field| {
                let name = quote_ident(field["name"].as_str().expect("field name"));
                let start = field["start"].as_i64().expect("field start");
                let width = field["width"].as_i64().expect("field width");
                let trim = field
                    .get("trim")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true);
                let slice = format!("substr(__arc_line, {start}, {width})");
                match (field.get("type").and_then(serde_json::Value::as_str), trim) {
                    (Some(ty), true) => {
                        format!("    CAST(nullif(trim({slice}), '') AS {ty}) AS {name}")
                    }
                    (Some(ty), false) => format!(
                        "    CAST(CASE WHEN trim({slice}) = '' THEN NULL ELSE {slice} END AS {ty}) AS {name}"
                    ),
                    (None, true) => format!("    trim({slice}) AS {name}"),
                    (None, false) => format!("    {slice} AS {name}"),
                }
            })
            .collect();
        let where_clause = if skip > 0 {
            format!("\nWHERE __arc_line_no > {skip} AND regexp_matches(__arc_line, '\\S')")
        } else {
            "\nWHERE regexp_matches(__arc_line, '\\S')".to_string()
        };
        return format!(
            "CREATE OR REPLACE TABLE {table} AS\n\
             WITH __arc_raw AS (\n\
                 SELECT string_split_regex(regexp_replace(content, '\\r?\\n$', ''), '\\r?\\n') AS __arc_arr\n\
                 FROM read_text('{path}')\n\
                 WHERE length(content) > 0\n\
             ),\n\
             __arc_lines AS (\n\
                 SELECT unnest(__arc_arr) AS __arc_line,\n\
                        generate_subscripts(__arc_arr, 1) AS __arc_line_no\n\
                 FROM __arc_raw\n\
             )\n\
             SELECT\n\
             {}\n\
             FROM __arc_lines{where_clause};\n",
            projections.join(",\n")
        );
    }

    let mut options = vec![format!("'{path}'")];
    if let Some(delim) = arg_str(recording.arguments, "delimiter") {
        options.push(format!("delim = '{}'", sql_escape(delim)));
    }
    if let Some(header) = recording
        .arguments
        .get("header")
        .and_then(serde_json::Value::as_bool)
    {
        options.push(format!("header = {header}"));
    }
    if let Some(skip) = arg_i64(recording.arguments, "skip")
        && skip > 0
    {
        options.push(format!("skip = {skip}"));
    }
    if let Some(quote) = arg_str(recording.arguments, "quote") {
        options.push(format!("quote = '{}'", sql_escape(quote)));
    }
    if let Some(escape) = arg_str(recording.arguments, "escape") {
        options.push(format!("escape = '{}'", sql_escape(escape)));
    }
    if let Some(nulls) = recording
        .arguments
        .get("null_values")
        .and_then(serde_json::Value::as_array)
    {
        let items: Vec<String> = nulls
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(|s| format!("'{}'", sql_escape(s)))
            .collect();
        options.push(format!("nullstr = [{}]", items.join(", ")));
    }
    if arg_bool(recording.arguments, "all_varchar", false) {
        options.push("all_varchar = true".to_string());
    }
    if arg_bool(recording.arguments, "null_padding", false) {
        options.push("null_padding = true".to_string());
    }
    if arg_bool(recording.arguments, "ignore_errors", false) {
        options.push("ignore_errors = true".to_string());
    }
    if let Some(cols) = recording
        .arguments
        .get("columns")
        .and_then(serde_json::Value::as_array)
    {
        let entries: Vec<String> = cols
            .iter()
            .map(|col| {
                let name = sql_escape(col["name"].as_str().expect("column name"));
                let ty = sql_escape(col["type"].as_str().expect("column type"));
                format!("'{name}': '{ty}'")
            })
            .collect();
        options.push(format!("columns = {{{}}}", entries.join(", ")));
    }
    format!(
        "CREATE OR REPLACE TABLE {table} AS\nSELECT *\nFROM read_csv({});\n",
        options.join(", ")
    )
}

// ------------------------------------------------------------ list-files

fn list_files_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["path"],
        "properties": {
            "path": {
                "type": "string",
                "x-kind": "path",
                "description": "File path or glob pattern to list (for example `data/*.csv` or \
                    `data/**/*.parquet`).",
            },
            "include_content": {
                "type": "boolean",
                "default": false,
                "description": "Include raw file bytes as a `content` (`BLOB`) column alongside \
                    `filename`, `size` and `last_modified` (`false` by default).",
            },
            "min_size": {
                "type": "integer",
                "minimum": 0,
                "maximum": i64::MAX,
                "description": "Keep only files whose size in bytes is at least `min_size`.",
            },
            "max_size": {
                "type": "integer",
                "minimum": 0,
                "maximum": i64::MAX,
                "description": "Keep only files whose size in bytes is at most `max_size`.",
            },
        },
    })
}

fn list_files_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    if let (Some(min), Some(max)) = (
        arg_i64(arguments, "min_size"),
        arg_i64(arguments, "max_size"),
    ) && min > max
    {
        return Err(refused(format!(
            "`min_size` ({min}) of `{LIST_FILES}` cannot be greater than `max_size` ({max})"
        )));
    }
    Ok(())
}

fn list_files_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let path = sql_escape(recording.text("path"));
    let include_content = arg_bool(recording.arguments, "include_content", false);
    let cols = if include_content {
        "filename, size, last_modified, content"
    } else {
        "filename, size, last_modified"
    };
    let mut filters = Vec::new();
    if let Some(min) = arg_i64(recording.arguments, "min_size") {
        filters.push(format!("size >= {min}"));
    }
    if let Some(max) = arg_i64(recording.arguments, "max_size") {
        filters.push(format!("size <= {max}"));
    }
    let where_clause = if filters.is_empty() {
        String::new()
    } else {
        format!("\nWHERE {}", filters.join(" AND "))
    };
    format!(
        "CREATE OR REPLACE TABLE {table} AS\n\
         SELECT {cols}\n\
         FROM read_blob('{path}'){where_clause}\n\
         ORDER BY filename;\n"
    )
}

// ------------------------------------------------------------ generate-rows

fn generate_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "mode": {
                "type": "string",
                "enum": GENERATE_MODES,
                "default": GENERATE_MODES[0],
                "description": "Kind of rows to generate: `series` (default) emits an integer \
                    sequence, `dates` emits a date or timestamp spine, `repeat` emits a fixed count \
                    of rows with optional expressions and seed, and `values` builds a table from \
                    inline typed rows.",
            },
            "start": {
                "type": "integer",
                "minimum": i64::MIN,
                "maximum": i64::MAX,
                "description": "Starting integer in `series` mode.",
            },
            "stop": {
                "type": "integer",
                "minimum": i64::MIN,
                "maximum": i64::MAX,
                "description": "Ending integer in `series` mode (inclusive when `inclusive` is `true`).",
            },
            "step": {
                "type": "integer",
                "minimum": i64::MIN,
                "maximum": i64::MAX,
                "default": 1,
                "description": "Non-zero integer step increment in `series` mode (`1` by default).",
            },
            "inclusive": {
                "type": "boolean",
                "default": true,
                "description": "Include the end bound (`generate_series`, `true` by default) or \
                    exclude it (`range`, `false`) in `series` and `dates` modes.",
            },
            "start_date": {
                "type": "string",
                "description": "Start ISO date (`YYYY-MM-DD`) or timestamp (`YYYY-MM-DD HH:MM:SS`) \
                    in `dates` mode.",
            },
            "end_date": {
                "type": "string",
                "description": "End ISO date (`YYYY-MM-DD`) or timestamp (`YYYY-MM-DD HH:MM:SS`) \
                    in `dates` mode.",
            },
            "interval": {
                "type": "string",
                "default": "1 day",
                "description": "Step interval in `dates` mode, such as `1 day`, `1 week`, `1 month`, \
                    `1 hour` or `-1 day` (`1 day` by default).",
            },
            "count": {
                "type": "integer",
                "minimum": 0,
                "maximum": i64::MAX - 1,
                "description": "Number of rows to emit in `repeat` mode.",
            },
            "seed": {
                "type": "number",
                "minimum": -1.0,
                "maximum": 1.0,
                "description": "Optional random seed between `-1` and `1` passed to DuckDB `setseed` \
                    in `repeat` mode for reproducible `random()` expressions.",
            },
            "column": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "description": "Output column name for single-column `series` (`value` by default), \
                    `dates` (`date` by default) or `repeat` (`row_number` by default when `columns` \
                    is omitted).",
            },
            "columns": {
                "type": "array",
                "minItems": 1,
                "description": "Column definitions for `repeat` (optional) or `values` (required) \
                    mode. In `repeat` mode each entry may name `expression` (which may reference \
                    `row_number`) and optional `type`; in `values` mode each entry names `name` and \
                    optional `type`.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["name"],
                    "properties": {
                        "name": {
                            "type": "string",
                            "x-kind": "column",
                            "x-new": true,
                            "description": "Output column name.",
                        },
                        "type": {
                            "type": "string",
                            "x-kind": "type",
                            "description": "Optional DuckDB type for the column.",
                        },
                        "expression": {
                            "type": "string",
                            "x-kind": "expression",
                            "description": "SQL expression evaluated per row in `repeat` mode (may \
                                reference `row_number` from `1` to `count`).",
                        },
                    },
                },
            },
            "rows": {
                "type": "array",
                "description": "Inline row objects for `values` mode, mapping column names to scalar \
                    JSON values (`null`, boolean, number or string). Omit or pass an empty array \
                    for an empty typed table.",
                "items": {
                    "type": "object",
                },
            },
        },
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TemporalKind {
    Date,
    Timestamp,
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Validates an ISO-8601 date (`YYYY-MM-DD`) or timestamp
/// (`YYYY-MM-DD[T ]HH:MM[:SS[.fff...]]`) without running SQL.
fn parse_iso_temporal(long_name: &str, key: &str, text: &str) -> Result<TemporalKind> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed != text || text.chars().any(char::is_control) {
        return Err(refused(format!(
            "the argument `{key}` of `{long_name}` must be an ISO date (`YYYY-MM-DD`) or \
             timestamp (`YYYY-MM-DD HH:MM:SS`) without surrounding whitespace or control characters, not `{text}`"
        )));
    }
    let bytes = text.as_bytes();
    if bytes.len() < 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes[0..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return Err(refused(format!(
            "the argument `{key}` of `{long_name}` must be an ISO date (`YYYY-MM-DD`) or \
             timestamp (`YYYY-MM-DD HH:MM:SS`), not `{text}`"
        )));
    }
    let year: i32 = text[0..4].parse().unwrap_or(0);
    let month: u32 = text[5..7].parse().unwrap_or(0);
    let day: u32 = text[8..10].parse().unwrap_or(0);
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return Err(refused(format!(
            "the argument `{key}` of `{long_name}` is not a valid calendar date: `{text}`"
        )));
    }
    if bytes.len() == 10 {
        return Ok(TemporalKind::Date);
    }
    if bytes[10] != b' ' && bytes[10] != b'T' {
        return Err(refused(format!(
            "the argument `{key}` of `{long_name}` must separate date and time with a space or `T`, not `{text}`"
        )));
    }
    let time = &text[11..];
    let tb = time.as_bytes();
    if tb.len() < 5
        || tb[2] != b':'
        || !tb[0..2].iter().all(u8::is_ascii_digit)
        || !tb[3..5].iter().all(u8::is_ascii_digit)
    {
        return Err(refused(format!(
            "the argument `{key}` of `{long_name}` has an invalid time component: `{text}`"
        )));
    }
    let hour: u32 = time[0..2].parse().unwrap_or(99);
    let minute: u32 = time[3..5].parse().unwrap_or(99);
    if hour > 23 || minute > 59 {
        return Err(refused(format!(
            "the argument `{key}` of `{long_name}` has an out-of-range hour or minute: `{text}`"
        )));
    }
    if tb.len() == 5 {
        return Ok(TemporalKind::Timestamp);
    }
    if tb.len() < 8 || tb[5] != b':' || !tb[6..8].iter().all(u8::is_ascii_digit) {
        return Err(refused(format!(
            "the argument `{key}` of `{long_name}` has an invalid seconds component: `{text}`"
        )));
    }
    let second: u32 = time[6..8].parse().unwrap_or(99);
    if second > 59 {
        return Err(refused(format!(
            "the argument `{key}` of `{long_name}` has an out-of-range second: `{text}`"
        )));
    }
    if tb.len() == 8 {
        return Ok(TemporalKind::Timestamp);
    }
    if tb[8] != b'.' || tb.len() == 9 || !tb[9..].iter().all(u8::is_ascii_digit) || tb.len() > 18 {
        return Err(refused(format!(
            "the argument `{key}` of `{long_name}` has an invalid fractional seconds component: `{text}`"
        )));
    }
    Ok(TemporalKind::Timestamp)
}

/// Validates a DuckDB interval string (`<non-zero integer> <unit>`) and returns
/// `(is_sub_day, normalized)` where `is_sub_day` indicates TIMESTAMP output is
/// needed rather than DATE.
fn parse_interval(long_name: &str, text: &str) -> Result<(bool, String)> {
    let trimmed = text.trim();
    if trimmed.is_empty() || text.chars().any(char::is_control) {
        return Err(refused(format!(
            "the `interval` of `{long_name}` must be a non-zero integer and unit such as `1 day` or `1 hour`, not `{text}`"
        )));
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() != 2 {
        return Err(refused(format!(
            "the `interval` of `{long_name}` must have one integer and one unit (such as `1 day` or `15 minutes`), not `{text}`"
        )));
    }
    let amount: i64 = parts[0].parse().map_err(|_| {
        refused(format!(
            "the `interval` of `{long_name}` must open with a non-zero integer, not `{}`",
            parts[0]
        ))
    })?;
    if amount == 0 {
        return Err(refused(format!(
            "the `interval` of `{long_name}` cannot be zero: `{text}`"
        )));
    }
    let unit = parts[1].to_ascii_lowercase();
    let is_sub_day = match unit.as_str() {
        "year" | "years" | "quarter" | "quarters" | "month" | "months" | "week" | "weeks"
        | "day" | "days" => false,
        "hour" | "hours" | "minute" | "minutes" | "second" | "seconds" | "millisecond"
        | "milliseconds" | "microsecond" | "microseconds" => true,
        _ => {
            return Err(refused(format!(
                "the `interval` unit `{}` of `{long_name}` is not supported; use year, quarter, \
                 month, week, day, hour, minute, second, millisecond or microsecond",
                parts[1]
            )));
        }
    };
    Ok((is_sub_day, format!("{amount} {unit}")))
}

fn generate_rows_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let mode = arg_str(arguments, "mode").unwrap_or(GENERATE_MODES[0]);
    match mode {
        "series" => {
            forbid_args(
                GENERATE_ROWS,
                "in `series` mode",
                arguments,
                &[
                    "start_date",
                    "end_date",
                    "interval",
                    "count",
                    "seed",
                    "columns",
                    "rows",
                ],
            )?;
            require_arg(GENERATE_ROWS, "in `series` mode", arguments, "start")?;
            require_arg(GENERATE_ROWS, "in `series` mode", arguments, "stop")?;
            if let Some(step) = arg_i64(arguments, "step")
                && step == 0
            {
                return Err(refused(format!(
                    "the `step` of `{GENERATE_ROWS}` cannot be 0"
                )));
            }
        }
        "dates" => {
            forbid_args(
                GENERATE_ROWS,
                "in `dates` mode",
                arguments,
                &["start", "stop", "step", "count", "seed", "columns", "rows"],
            )?;
            let start_date =
                require_arg(GENERATE_ROWS, "in `dates` mode", arguments, "start_date")?
                    .as_str()
                    .expect("admitted string");
            let end_date = require_arg(GENERATE_ROWS, "in `dates` mode", arguments, "end_date")?
                .as_str()
                .expect("admitted string");
            parse_iso_temporal(GENERATE_ROWS, "start_date", start_date)?;
            parse_iso_temporal(GENERATE_ROWS, "end_date", end_date)?;
            let interval = arg_str(arguments, "interval").unwrap_or("1 day");
            parse_interval(GENERATE_ROWS, interval)?;
        }
        "repeat" => {
            forbid_args(
                GENERATE_ROWS,
                "in `repeat` mode",
                arguments,
                &[
                    "start",
                    "stop",
                    "step",
                    "inclusive",
                    "start_date",
                    "end_date",
                    "interval",
                    "rows",
                ],
            )?;
            require_arg(GENERATE_ROWS, "in `repeat` mode", arguments, "count")?;
            if arguments.contains_key("column") && arguments.contains_key("columns") {
                return Err(refused(format!(
                    "`{GENERATE_ROWS}` in `repeat` mode takes `column` or `columns`, not both"
                )));
            }
            if let Some(cols) = arguments
                .get("columns")
                .and_then(serde_json::Value::as_array)
            {
                let names: Vec<&str> = cols
                    .iter()
                    .filter_map(|c| c.get("name").and_then(serde_json::Value::as_str))
                    .collect();
                check_unique_names(GENERATE_ROWS, "columns", &names)?;
            }
        }
        "values" => {
            forbid_args(
                GENERATE_ROWS,
                "in `values` mode",
                arguments,
                &[
                    "start",
                    "stop",
                    "step",
                    "inclusive",
                    "start_date",
                    "end_date",
                    "interval",
                    "count",
                    "seed",
                    "column",
                ],
            )?;
            let cols = require_arg(GENERATE_ROWS, "in `values` mode", arguments, "columns")?
                .as_array()
                .expect("admitted array");
            let mut names = Vec::with_capacity(cols.len());
            let mut declared = HashSet::new();
            for (idx, col) in cols.iter().enumerate() {
                if col.get("expression").is_some() {
                    return Err(refused(format!(
                        "`columns[{idx}].expression` of `{GENERATE_ROWS}` is only allowed in `repeat` mode"
                    )));
                }
                let name = col["name"].as_str().expect("admitted name");
                names.push(name);
                declared.insert(name.to_string());
            }
            check_unique_names(GENERATE_ROWS, "columns", &names)?;
            if let Some(rows) = arguments.get("rows").and_then(serde_json::Value::as_array) {
                for (row_idx, row) in rows.iter().enumerate() {
                    let obj = row.as_object().expect("admitted object");
                    for (key, value) in obj {
                        if !declared.contains(key) {
                            return Err(refused(format!(
                                "`rows[{row_idx}]` of `{GENERATE_ROWS}` sets unknown column `{key}`, \
                                 which is not declared in `columns`"
                            )));
                        }
                        match value {
                            serde_json::Value::Null
                            | serde_json::Value::Bool(_)
                            | serde_json::Value::String(_) => {}
                            serde_json::Value::Number(n) => {
                                if n.as_f64().is_some_and(|f| !f.is_finite()) {
                                    return Err(refused(format!(
                                        "`rows[{row_idx}].{key}` of `{GENERATE_ROWS}` must be a finite number"
                                    )));
                                }
                            }
                            serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
                                return Err(refused(format!(
                                    "`rows[{row_idx}].{key}` of `{GENERATE_ROWS}` must be a scalar value \
                                     (null, boolean, number or string), not {value}"
                                )));
                            }
                        }
                    }
                }
            }
        }
        _ => unreachable!("admitted mode enum"),
    }
    Ok(())
}

fn json_scalar_sql(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "NULL".to_string(),
        serde_json::Value::Bool(true) => "TRUE".to_string(),
        serde_json::Value::Bool(false) => "FALSE".to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => format!("'{}'", sql_escape(s)),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            unreachable!("admitted scalar")
        }
    }
}

fn generate_rows_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let mode = arg_str(recording.arguments, "mode").unwrap_or(GENERATE_MODES[0]);
    match mode {
        "series" => {
            let start = arg_i64(recording.arguments, "start").expect("admitted start");
            let stop = arg_i64(recording.arguments, "stop").expect("admitted stop");
            let step = arg_i64(recording.arguments, "step").unwrap_or(1);
            let inclusive = arg_bool(recording.arguments, "inclusive", true);
            let col = quote_ident(arg_str(recording.arguments, "column").unwrap_or("value"));
            let func = if inclusive {
                "generate_series"
            } else {
                "range"
            };
            format!(
                "CREATE OR REPLACE TABLE {table} AS\n\
                 SELECT __arc_v AS {col}\n\
                 FROM {func}({start}, {stop}, {step}) AS __arc_t(__arc_v);\n"
            )
        }
        "dates" => {
            let start_date =
                arg_str(recording.arguments, "start_date").expect("admitted start_date");
            let end_date = arg_str(recording.arguments, "end_date").expect("admitted end_date");
            let interval = arg_str(recording.arguments, "interval")
                .unwrap_or("1 day")
                .trim();
            let inclusive = arg_bool(recording.arguments, "inclusive", true);
            let col = quote_ident(arg_str(recording.arguments, "column").unwrap_or("date"));
            let start_kind = parse_iso_temporal(GENERATE_ROWS, "start_date", start_date)
                .expect("admitted start_date");
            let end_kind =
                parse_iso_temporal(GENERATE_ROWS, "end_date", end_date).expect("admitted end_date");
            let (sub_day, normalized_interval) =
                parse_interval(GENERATE_ROWS, interval).expect("admitted interval");
            let use_date =
                start_kind == TemporalKind::Date && end_kind == TemporalKind::Date && !sub_day;
            let func = if inclusive {
                "generate_series"
            } else {
                "range"
            };
            if use_date {
                format!(
                    "CREATE OR REPLACE TABLE {table} AS\n\
                     SELECT CAST(__arc_d AS DATE) AS {col}\n\
                     FROM {func}(DATE '{start_date}', DATE '{end_date}', INTERVAL '{normalized_interval}') AS __arc_t(__arc_d);\n"
                )
            } else {
                format!(
                    "CREATE OR REPLACE TABLE {table} AS\n\
                     SELECT __arc_d AS {col}\n\
                     FROM {func}(TIMESTAMP '{start_date}', TIMESTAMP '{end_date}', INTERVAL '{normalized_interval}') AS __arc_t(__arc_d);\n"
                )
            }
        }
        "repeat" => {
            let count = arg_i64(recording.arguments, "count").expect("admitted count");
            let end_exclusive = count + 1;
            // DuckDB's `range(...)` scan preserves deterministic order across
            // row groups after `setseed(...)`, so seeded `random()` projections
            // repeat identically even above one row group.
            let seed_prefix = match recording
                .arguments
                .get("seed")
                .and_then(serde_json::Value::as_f64)
            {
                Some(seed) => format!("SELECT setseed({seed});\n"),
                None => String::new(),
            };
            if let Some(cols) = recording
                .arguments
                .get("columns")
                .and_then(serde_json::Value::as_array)
            {
                let projections: Vec<String> = cols
                    .iter()
                    .map(|col| {
                        let name = quote_ident(col["name"].as_str().expect("column name"));
                        let expr = col.get("expression").and_then(serde_json::Value::as_str);
                        let ty = col.get("type").and_then(serde_json::Value::as_str);
                        match (expr, ty) {
                            (Some(e), Some(t)) => format!("    CAST(({e}) AS {t}) AS {name}"),
                            (Some(e), None) => format!("    ({e}) AS {name}"),
                            (None, Some(t)) => format!("    CAST(NULL AS {t}) AS {name}"),
                            (None, None) => format!("    CAST(NULL AS VARCHAR) AS {name}"),
                        }
                    })
                    .collect();
                format!(
                    "{seed_prefix}CREATE OR REPLACE TABLE {table} AS\n\
                     SELECT\n\
                     {}\n\
                     FROM range(1, {end_exclusive}) AS __arc_t(row_number);\n",
                    projections.join(",\n")
                )
            } else {
                let col =
                    quote_ident(arg_str(recording.arguments, "column").unwrap_or("row_number"));
                format!(
                    "{seed_prefix}CREATE OR REPLACE TABLE {table} AS\n\
                     SELECT __arc_i AS {col}\n\
                     FROM range(1, {end_exclusive}) AS __arc_t(__arc_i);\n"
                )
            }
        }
        "values" => {
            let cols = recording.arguments["columns"]
                .as_array()
                .expect("admitted columns");
            let rows = recording
                .arguments
                .get("rows")
                .and_then(serde_json::Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if rows.is_empty() {
                let defs: Vec<String> = cols
                    .iter()
                    .map(|col| {
                        let name = quote_ident(col["name"].as_str().expect("column name"));
                        let ty = col
                            .get("type")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("VARCHAR");
                        format!("    {name} {ty}")
                    })
                    .collect();
                return format!(
                    "CREATE OR REPLACE TABLE {table} (\n{}\n);\n",
                    defs.join(",\n")
                );
            }
            let raw_aliases: Vec<String> = (0..cols.len()).map(|i| format!("__arc_c{i}")).collect();
            let projections: Vec<String> = cols
                .iter()
                .enumerate()
                .map(|(i, col)| {
                    let col_name = col["name"].as_str().expect("column name");
                    let name = quote_ident(col_name);
                    let alias = &raw_aliases[i];
                    if col
                        .get("type")
                        .and_then(serde_json::Value::as_str)
                        .is_some()
                    {
                        format!("    {alias} AS {name}")
                    } else {
                        let all_null = rows.iter().all(|row| {
                            row.as_object()
                                .and_then(|obj| obj.get(col_name))
                                .is_none_or(serde_json::Value::is_null)
                        });
                        if all_null {
                            format!("    CAST({alias} AS VARCHAR) AS {name}")
                        } else {
                            format!("    {alias} AS {name}")
                        }
                    }
                })
                .collect();
            let tuples: Vec<String> = rows
                .iter()
                .map(|row| {
                    let obj = row.as_object().expect("admitted object");
                    let cells: Vec<String> = cols
                        .iter()
                        .map(|col| {
                            let col_name = col["name"].as_str().expect("column name");
                            let lit = obj
                                .get(col_name)
                                .map_or_else(|| "NULL".to_string(), json_scalar_sql);
                            match col.get("type").and_then(serde_json::Value::as_str) {
                                Some(ty) => format!("CAST({lit} AS {ty})"),
                                None => lit,
                            }
                        })
                        .collect();
                    format!("    ({})", cells.join(", "))
                })
                .collect();
            format!(
                "CREATE OR REPLACE TABLE {table} AS\n\
                 SELECT\n\
                 {}\n\
                 FROM (VALUES\n\
                 {}\n\
                 ) AS __arc_v({});\n",
                projections.join(",\n"),
                tuples.join(",\n"),
                raw_aliases.join(", ")
            )
        }
        _ => unreachable!("admitted mode enum"),
    }
}

// ------------------------------------------------------------ manage-ddl

fn manage_ddl_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["action"],
        "properties": {
            "action": {
                "type": "string",
                "enum": DDL_ACTIONS,
                "description": "DDL action to perform: `create_table`, `create_view`, `alter_table`, \
                    `truncate_table`, `drop_table`, `drop_view`, `create_index` or `drop_index`.",
            },
            "target": {
                "type": "string",
                "description": "Table or view name to create, alter, truncate, drop or index. \
                    Optional for `create_table` and `create_view` (defaults to the step name) and \
                    optional for `drop_index` (when given, links the drop step to rebuilds of that \
                    table); required for `alter_table`, `truncate_table`, `drop_table`, \
                    `drop_view` and `create_index`.",
            },
            "source": {
                "type": "string",
                "description": "Existing table or view queried by `create_view`.",
            },
            "columns": {
                "type": "array",
                "minItems": 1,
                "description": "Column definitions for `create_table`: each entry names `name`, \
                    DuckDB `type`, and optional `not_null`, `unique` and SQL `default` expression.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["name", "type"],
                    "properties": {
                        "name": {
                            "type": "string",
                            "x-kind": "column",
                            "x-new": true,
                            "description": "Column name.",
                        },
                        "type": {
                            "type": "string",
                            "x-kind": "type",
                            "description": "DuckDB type for the column.",
                        },
                        "not_null": {
                            "type": "boolean",
                            "default": false,
                            "description": "Add a `NOT NULL` constraint to the column.",
                        },
                        "unique": {
                            "type": "boolean",
                            "default": false,
                            "description": "Add a `UNIQUE` constraint to the column.",
                        },
                        "default": {
                            "type": "string",
                            "x-kind": "expression",
                            "description": "Optional SQL `DEFAULT` expression for the column.",
                        },
                    },
                },
            },
            "primary_key": {
                "type": "array",
                "items": { "type": "string" },
                "minItems": 1,
                "description": "Primary key column names for `create_table` or `alter_table` with \
                    `alter_action: \"add_primary_key\"`.",
            },
            "select": {
                "type": "array",
                "items": { "type": "string" },
                "minItems": 1,
                "description": "Optional list of columns from `source` projected by `create_view`; \
                    omit to select all columns (`*`).",
            },
            "where": {
                "type": "string",
                "x-kind": "condition",
                "description": "Optional SQL `WHERE` condition applied by `create_view`.",
            },
            "alter_action": {
                "type": "string",
                "enum": ALTER_ACTIONS,
                "description": "Specific alteration for `action: \"alter_table\"`: `add_column`, \
                    `drop_column`, `rename_column`, `alter_column_type`, `set_not_null`, \
                    `drop_not_null`, `set_default`, `drop_default`, `rename_table` or \
                    `add_primary_key`.",
            },
            "column": {
                "type": "string",
                "description": "Column name acted on by `alter_table` column actions.",
            },
            "column_type": {
                "type": "string",
                "x-kind": "type",
                "description": "DuckDB column type for `add_column` or `alter_column_type`.",
            },
            "new_name": {
                "type": "string",
                "description": "New column or table name for `rename_column` or `rename_table`. \
                    Editing `new_name` on a previously run `rename_table` step leaves the earlier \
                    destination table in the database.",
            },
            "default": {
                "type": "string",
                "x-kind": "expression",
                "description": "SQL `DEFAULT` expression for `add_column` (optional) or \
                    `set_default` (required).",
            },
            "index_name": {
                "type": "string",
                "description": "Index name for `create_index` or `drop_index`.",
            },
            "index_columns": {
                "type": "array",
                "items": { "type": "string" },
                "minItems": 1,
                "description": "Ordered column names indexed by `create_index`.",
            },
            "unique": {
                "type": "boolean",
                "default": false,
                "description": "Create a `UNIQUE` index in `create_index` (`false` by default).",
            },
            "or_replace": {
                "type": "boolean",
                "description": "Emit `CREATE OR REPLACE` for `create_table` or `create_view` \
                    (default when `if_not_exists` is not set); cannot be combined with \
                    `if_not_exists: true`.",
            },
            "if_not_exists": {
                "type": "boolean",
                "default": false,
                "description": "Emit `IF NOT EXISTS` for `create_table`, `create_view`, \
                    `create_index`, or `alter_table` with `add_column`. When a create step \
                    re-runs, later alter, truncate and drop steps on that table still re-run, \
                    so pair `if_not_exists: true` with idempotent downstream DDL.",
            },
            "if_exists": {
                "type": "boolean",
                "default": false,
                "description": "Emit `IF EXISTS` for `drop_table`, `drop_view`, `drop_index`, or \
                    `alter_table` with `drop_column`.",
            },
            "cascade": {
                "type": "boolean",
                "default": false,
                "description": "Emit `CASCADE` for `drop_table` or `drop_view` (`false` by default).",
            },
        },
    })
}

fn check_create_mode_flags(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    if arg_bool(arguments, "or_replace", false) && arg_bool(arguments, "if_not_exists", false) {
        return Err(refused(format!(
            "`{MANAGE_DDL}` cannot set both `or_replace: true` and `if_not_exists: true`"
        )));
    }
    Ok(())
}

fn manage_ddl_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let action = arg_str(arguments, "action").expect("admitted action");
    let check_opt_ident = |key: &str| -> Result<()> {
        if let Some(val) = arg_str(arguments, key) {
            check_identifier(MANAGE_DDL, key, val)?;
        }
        Ok(())
    };
    let check_req_ident = |context: &str, key: &str| -> Result<()> {
        let val = require_arg(MANAGE_DDL, context, arguments, key)?
            .as_str()
            .expect("admitted string");
        check_identifier(MANAGE_DDL, key, val)
    };
    let check_string_list = |key: &str| -> Result<Vec<&str>> {
        let items: Vec<&str> = arguments
            .get(key)
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .collect();
        check_unique_names(MANAGE_DDL, key, &items)?;
        Ok(items)
    };

    match action {
        "create_table" => {
            forbid_args(
                MANAGE_DDL,
                "for `create_table`",
                arguments,
                &[
                    "source",
                    "select",
                    "where",
                    "alter_action",
                    "column",
                    "column_type",
                    "new_name",
                    "default",
                    "index_name",
                    "index_columns",
                    "unique",
                    "if_exists",
                    "cascade",
                ],
            )?;
            check_opt_ident("target")?;
            check_create_mode_flags(arguments)?;
            let cols = require_arg(MANAGE_DDL, "for `create_table`", arguments, "columns")?
                .as_array()
                .expect("admitted columns");
            let names: Vec<&str> = cols
                .iter()
                .filter_map(|c| c.get("name").and_then(serde_json::Value::as_str))
                .collect();
            check_unique_names(MANAGE_DDL, "columns", &names)?;
            if arguments.contains_key("primary_key") {
                let pk = check_string_list("primary_key")?;
                let declared: HashSet<String> = names.iter().map(|n| n.to_lowercase()).collect();
                for col in pk {
                    if !declared.contains(&col.to_lowercase()) {
                        return Err(refused(format!(
                            "`primary_key` column `{col}` of `{MANAGE_DDL}` is not declared in `columns`"
                        )));
                    }
                }
            }
        }
        "create_view" => {
            forbid_args(
                MANAGE_DDL,
                "for `create_view`",
                arguments,
                &[
                    "columns",
                    "primary_key",
                    "alter_action",
                    "column",
                    "column_type",
                    "new_name",
                    "default",
                    "index_name",
                    "index_columns",
                    "unique",
                    "if_exists",
                    "cascade",
                ],
            )?;
            check_opt_ident("target")?;
            check_req_ident("for `create_view`", "source")?;
            check_create_mode_flags(arguments)?;
            if arguments.contains_key("select") {
                check_string_list("select")?;
            }
        }
        "alter_table" => {
            forbid_args(
                MANAGE_DDL,
                "for `alter_table`",
                arguments,
                &[
                    "source",
                    "columns",
                    "select",
                    "where",
                    "index_name",
                    "index_columns",
                    "unique",
                    "or_replace",
                    "cascade",
                ],
            )?;
            check_req_ident("for `alter_table`", "target")?;
            let alter = require_arg(MANAGE_DDL, "for `alter_table`", arguments, "alter_action")?
                .as_str()
                .expect("admitted alter_action");
            match alter {
                "add_column" => {
                    forbid_args(
                        MANAGE_DDL,
                        "for `alter_action: \"add_column\"`",
                        arguments,
                        &["new_name", "primary_key", "if_exists"],
                    )?;
                    check_req_ident("for `alter_action: \"add_column\"`", "column")?;
                    require_arg(
                        MANAGE_DDL,
                        "for `alter_action: \"add_column\"`",
                        arguments,
                        "column_type",
                    )?;
                }
                "drop_column" => {
                    forbid_args(
                        MANAGE_DDL,
                        "for `alter_action: \"drop_column\"`",
                        arguments,
                        &[
                            "column_type",
                            "new_name",
                            "default",
                            "primary_key",
                            "if_not_exists",
                        ],
                    )?;
                    check_req_ident("for `alter_action: \"drop_column\"`", "column")?;
                }
                "rename_column" => {
                    forbid_args(
                        MANAGE_DDL,
                        "for `alter_action: \"rename_column\"`",
                        arguments,
                        &[
                            "column_type",
                            "default",
                            "primary_key",
                            "if_not_exists",
                            "if_exists",
                        ],
                    )?;
                    check_req_ident("for `alter_action: \"rename_column\"`", "column")?;
                    check_req_ident("for `alter_action: \"rename_column\"`", "new_name")?;
                }
                "alter_column_type" => {
                    forbid_args(
                        MANAGE_DDL,
                        "for `alter_action: \"alter_column_type\"`",
                        arguments,
                        &[
                            "new_name",
                            "default",
                            "primary_key",
                            "if_not_exists",
                            "if_exists",
                        ],
                    )?;
                    check_req_ident("for `alter_action: \"alter_column_type\"`", "column")?;
                    require_arg(
                        MANAGE_DDL,
                        "for `alter_action: \"alter_column_type\"`",
                        arguments,
                        "column_type",
                    )?;
                }
                "set_not_null" | "drop_not_null" | "drop_default" => {
                    let ctx = format!("for `alter_action: \"{alter}\"`");
                    forbid_args(
                        MANAGE_DDL,
                        &ctx,
                        arguments,
                        &[
                            "column_type",
                            "new_name",
                            "default",
                            "primary_key",
                            "if_not_exists",
                            "if_exists",
                        ],
                    )?;
                    check_req_ident(&ctx, "column")?;
                }
                "set_default" => {
                    forbid_args(
                        MANAGE_DDL,
                        "for `alter_action: \"set_default\"`",
                        arguments,
                        &[
                            "column_type",
                            "new_name",
                            "primary_key",
                            "if_not_exists",
                            "if_exists",
                        ],
                    )?;
                    check_req_ident("for `alter_action: \"set_default\"`", "column")?;
                    require_arg(
                        MANAGE_DDL,
                        "for `alter_action: \"set_default\"`",
                        arguments,
                        "default",
                    )?;
                }
                "rename_table" => {
                    forbid_args(
                        MANAGE_DDL,
                        "for `alter_action: \"rename_table\"`",
                        arguments,
                        &[
                            "column",
                            "column_type",
                            "default",
                            "primary_key",
                            "if_not_exists",
                            "if_exists",
                        ],
                    )?;
                    check_req_ident("for `alter_action: \"rename_table\"`", "new_name")?;
                }
                "add_primary_key" => {
                    forbid_args(
                        MANAGE_DDL,
                        "for `alter_action: \"add_primary_key\"`",
                        arguments,
                        &[
                            "column",
                            "column_type",
                            "new_name",
                            "default",
                            "if_not_exists",
                            "if_exists",
                        ],
                    )?;
                    require_arg(
                        MANAGE_DDL,
                        "for `alter_action: \"add_primary_key\"`",
                        arguments,
                        "primary_key",
                    )?;
                    check_string_list("primary_key")?;
                }
                _ => unreachable!("admitted alter_action"),
            }
        }
        "truncate_table" => {
            forbid_args(
                MANAGE_DDL,
                "for `truncate_table`",
                arguments,
                &[
                    "source",
                    "columns",
                    "primary_key",
                    "select",
                    "where",
                    "alter_action",
                    "column",
                    "column_type",
                    "new_name",
                    "default",
                    "index_name",
                    "index_columns",
                    "unique",
                    "or_replace",
                    "if_not_exists",
                    "if_exists",
                    "cascade",
                ],
            )?;
            check_req_ident("for `truncate_table`", "target")?;
        }
        "drop_table" | "drop_view" => {
            let ctx = format!("for `{action}`");
            forbid_args(
                MANAGE_DDL,
                &ctx,
                arguments,
                &[
                    "source",
                    "columns",
                    "primary_key",
                    "select",
                    "where",
                    "alter_action",
                    "column",
                    "column_type",
                    "new_name",
                    "default",
                    "index_name",
                    "index_columns",
                    "unique",
                    "or_replace",
                    "if_not_exists",
                ],
            )?;
            check_req_ident(&ctx, "target")?;
        }
        "create_index" => {
            forbid_args(
                MANAGE_DDL,
                "for `create_index`",
                arguments,
                &[
                    "source",
                    "columns",
                    "primary_key",
                    "select",
                    "where",
                    "alter_action",
                    "column",
                    "column_type",
                    "new_name",
                    "default",
                    "or_replace",
                    "if_exists",
                    "cascade",
                ],
            )?;
            check_req_ident("for `create_index`", "target")?;
            check_req_ident("for `create_index`", "index_name")?;
            require_arg(MANAGE_DDL, "for `create_index`", arguments, "index_columns")?;
            check_string_list("index_columns")?;
        }
        "drop_index" => {
            forbid_args(
                MANAGE_DDL,
                "for `drop_index`",
                arguments,
                &[
                    "source",
                    "columns",
                    "primary_key",
                    "select",
                    "where",
                    "alter_action",
                    "column",
                    "column_type",
                    "new_name",
                    "default",
                    "index_columns",
                    "unique",
                    "or_replace",
                    "if_not_exists",
                    "cascade",
                ],
            )?;
            check_opt_ident("target")?;
            check_req_ident("for `drop_index`", "index_name")?;
        }
        _ => unreachable!("admitted ddl action"),
    }
    Ok(())
}

fn create_prefix(arguments: &serde_json::Map<String, serde_json::Value>, kind: &str) -> String {
    let if_not_exists = arg_bool(arguments, "if_not_exists", false);
    let or_replace = arguments
        .get("or_replace")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(!if_not_exists);
    match (or_replace, if_not_exists) {
        (true, false) => format!("CREATE OR REPLACE {kind}"),
        (false, true) => format!("CREATE {kind} IF NOT EXISTS"),
        (false, false) => format!("CREATE {kind}"),
        (true, true) => unreachable!("refused in manage_ddl_checks"),
    }
}

fn manage_ddl_sql(recording: &Recording) -> String {
    let args = recording.arguments;
    let action = arg_str(args, "action").expect("admitted action");
    match action {
        "create_table" => {
            let target = quote_ident(arg_str(args, "target").unwrap_or(recording.name));
            let prefix = create_prefix(args, "TABLE");
            let cols = args["columns"].as_array().expect("admitted columns");
            let mut items: Vec<String> = cols
                .iter()
                .map(|col| {
                    let name = quote_ident(col["name"].as_str().expect("column name"));
                    let ty = col["type"].as_str().expect("column type");
                    let mut def = format!("    {name} {ty}");
                    if col
                        .get("not_null")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false)
                    {
                        def.push_str(" NOT NULL");
                    }
                    if col
                        .get("unique")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false)
                    {
                        def.push_str(" UNIQUE");
                    }
                    if let Some(default) = col.get("default").and_then(serde_json::Value::as_str) {
                        def.push_str(&format!(" DEFAULT ({default})"));
                    }
                    def
                })
                .collect();
            if let Some(pk) = args
                .get("primary_key")
                .and_then(serde_json::Value::as_array)
            {
                let pk_cols: Vec<String> = pk
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(quote_ident)
                    .collect();
                items.push(format!("    PRIMARY KEY ({})", pk_cols.join(", ")));
            }
            format!("{prefix} {target} (\n{}\n);\n", items.join(",\n"))
        }
        "create_view" => {
            let target = quote_ident(arg_str(args, "target").unwrap_or(recording.name));
            let prefix = create_prefix(args, "VIEW");
            let source = from_ident(arg_str(args, "source").expect("admitted source"));
            let projection = match args.get("select").and_then(serde_json::Value::as_array) {
                Some(cols) => cols
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(quote_ident)
                    .collect::<Vec<_>>()
                    .join(", "),
                None => "*".to_string(),
            };
            let where_clause = match arg_str(args, "where") {
                Some(cond) => format!("\nWHERE {cond}"),
                None => String::new(),
            };
            format!("{prefix} {target} AS\nSELECT {projection}\nFROM {source}{where_clause};\n")
        }
        "alter_table" => {
            let target = quote_ident(arg_str(args, "target").expect("admitted target"));
            let alter = arg_str(args, "alter_action").expect("admitted alter_action");
            match alter {
                "add_column" => {
                    let col = quote_ident(arg_str(args, "column").expect("admitted column"));
                    let ty = arg_str(args, "column_type").expect("admitted column_type");
                    let ine = if arg_bool(args, "if_not_exists", false) {
                        "IF NOT EXISTS "
                    } else {
                        ""
                    };
                    let def = match arg_str(args, "default") {
                        Some(expr) => format!(" DEFAULT ({expr})"),
                        None => String::new(),
                    };
                    format!("ALTER TABLE {target} ADD COLUMN {ine}{col} {ty}{def};\n")
                }
                "drop_column" => {
                    let col = quote_ident(arg_str(args, "column").expect("admitted column"));
                    let ie = if arg_bool(args, "if_exists", false) {
                        "IF EXISTS "
                    } else {
                        ""
                    };
                    format!("ALTER TABLE {target} DROP COLUMN {ie}{col};\n")
                }
                "rename_column" => {
                    let col = quote_ident(arg_str(args, "column").expect("admitted column"));
                    let new_name =
                        quote_ident(arg_str(args, "new_name").expect("admitted new_name"));
                    format!("ALTER TABLE {target} RENAME COLUMN {col} TO {new_name};\n")
                }
                "alter_column_type" => {
                    let col = quote_ident(arg_str(args, "column").expect("admitted column"));
                    let ty = arg_str(args, "column_type").expect("admitted column_type");
                    format!("ALTER TABLE {target} ALTER COLUMN {col} SET DATA TYPE {ty};\n")
                }
                "set_not_null" => {
                    let col = quote_ident(arg_str(args, "column").expect("admitted column"));
                    format!("ALTER TABLE {target} ALTER COLUMN {col} SET NOT NULL;\n")
                }
                "drop_not_null" => {
                    let col = quote_ident(arg_str(args, "column").expect("admitted column"));
                    format!("ALTER TABLE {target} ALTER COLUMN {col} DROP NOT NULL;\n")
                }
                "set_default" => {
                    let col = quote_ident(arg_str(args, "column").expect("admitted column"));
                    let expr = arg_str(args, "default").expect("admitted default");
                    format!("ALTER TABLE {target} ALTER COLUMN {col} SET DEFAULT ({expr});\n")
                }
                "drop_default" => {
                    let col = quote_ident(arg_str(args, "column").expect("admitted column"));
                    format!("ALTER TABLE {target} ALTER COLUMN {col} DROP DEFAULT;\n")
                }
                "rename_table" => {
                    let new_name =
                        quote_ident(arg_str(args, "new_name").expect("admitted new_name"));
                    format!("ALTER TABLE {target} RENAME TO {new_name};\n")
                }
                "add_primary_key" => {
                    let pk_cols: Vec<String> = args["primary_key"]
                        .as_array()
                        .expect("admitted primary_key")
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(quote_ident)
                        .collect();
                    format!(
                        "ALTER TABLE {target} ADD PRIMARY KEY ({});\n",
                        pk_cols.join(", ")
                    )
                }
                _ => unreachable!("admitted alter_action"),
            }
        }
        "truncate_table" => {
            let target = quote_ident(arg_str(args, "target").expect("admitted target"));
            format!("TRUNCATE TABLE {target};\n")
        }
        "drop_table" => {
            let target = quote_ident(arg_str(args, "target").expect("admitted target"));
            let ie = if arg_bool(args, "if_exists", false) {
                "IF EXISTS "
            } else {
                ""
            };
            let cascade = if arg_bool(args, "cascade", false) {
                " CASCADE"
            } else {
                ""
            };
            format!("DROP TABLE {ie}{target}{cascade};\n")
        }
        "drop_view" => {
            let target = quote_ident(arg_str(args, "target").expect("admitted target"));
            let ie = if arg_bool(args, "if_exists", false) {
                "IF EXISTS "
            } else {
                ""
            };
            let cascade = if arg_bool(args, "cascade", false) {
                " CASCADE"
            } else {
                ""
            };
            format!("DROP VIEW {ie}{target}{cascade};\n")
        }
        "create_index" => {
            let target = quote_ident(arg_str(args, "target").expect("admitted target"));
            let index_name = quote_ident(arg_str(args, "index_name").expect("admitted index_name"));
            let unique = if arg_bool(args, "unique", false) {
                "UNIQUE "
            } else {
                ""
            };
            let ine = if arg_bool(args, "if_not_exists", false) {
                "IF NOT EXISTS "
            } else {
                ""
            };
            let cols: Vec<String> = args["index_columns"]
                .as_array()
                .expect("admitted index_columns")
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(quote_ident)
                .collect();
            format!(
                "CREATE {unique}INDEX {ine}{index_name} ON {target} ({});\n",
                cols.join(", ")
            )
        }
        "drop_index" => {
            let index_name = quote_ident(arg_str(args, "index_name").expect("admitted index_name"));
            let ie = if arg_bool(args, "if_exists", false) {
                "IF EXISTS "
            } else {
                ""
            };
            format!("DROP INDEX {ie}{index_name};\n")
        }
        _ => unreachable!("admitted ddl action"),
    }
}

/// The long name of the operation that makes a table from a file, a glob of
/// files or a URL, written once as `FILTER_ROWS` is.
pub(super) const READ_FILE: &str = "read-file";

pub(super) const READ_FILE_OP: Operation = Operation {
    long_name: READ_FILE,
    stage: Stage::Connect,
    summary: "Makes a table from a file, a glob of files or a URL, as DuckDB reads it.",
    reads: &[],
    writes: &[STEP_TABLE],
    parameters: read_file_parameters,
    sql: read_file_sql,
    recognised: None,
    checks: None,
    reads_checks: None,
    notes: Some(read_file_notes),
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

/// The `parameters` schema of [`READ_FILE`]: one required string, `path`,
/// annotated as a `path`. Closed to any other key, as [`hide_column_parameters`](super::column_ops::hide_column_parameters)
/// is.
///
/// The path is written as a single-quoted literal, so [`Operation::admit`]
/// holds it only to be a path at all: not empty or blank, and no control
/// character. It is not required to exist, since a fetch step may write it
/// later and DuckDB fails the run on a path that matches nothing.
pub(super) fn read_file_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["path"],
        "properties": {
            "path": {
                "type": "string",
                "x-kind": "path",
                "description": "What the table is read from: a relative or absolute path, a glob or a URL, \
                    as DuckDB's `FROM '…'` reads it, its format taken from its ending.",
            }
        },
    })
}

/// The SQL step of [`READ_FILE`]: a table named for the step, made by every
/// row DuckDB reads from `path`, written as a single-quoted literal, a `'`
/// inside it doubled.
pub(super) fn read_file_sql(recording: &Recording) -> String {
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT *\nFROM '{}';\n",
        quote_ident(recording.name),
        recording.text("path").replace('\'', "''"),
    )
}
