//! File-writing SQL catalogue operations: `write-file`, `write-delimited`,
//! `write-json` and `write-columnar`.
//!
//! Each writes one table to the destination its `path` names with one DuckDB
//! `COPY … TO`, declares that destination as a typed output, and gives the rows
//! it writes as a read-only preview query. None makes a table.
//!
//! Most write one file. A partitioned export and a Delta Lake or Iceberg table
//! write a folder, which DuckDB will not write over: `crate::owned_folder` lets a
//! later run replace the folder the step itself wrote, so an operation admits a
//! folder only at a local path, where that holds.

use super::extension_ops::{
    arg_bool, arg_str, check_non_empty_text, check_unique_names, forbid_args, require_arg,
};
use super::*;

pub(super) const WRITE_FILE: &str = "write-file";
pub(super) const WRITE_DELIMITED: &str = "write-delimited";
pub(super) const WRITE_JSON: &str = "write-json";
pub(super) const WRITE_COLUMNAR: &str = "write-columnar";

const DELIMITED_MODES: [&str; 2] = ["delimited", "fixed_width"];
const JSON_LAYOUTS: [&str; 2] = ["array", "lines"];
const COMPRESSIONS: [&str; 3] = ["none", "gzip", "zstd"];
const COLUMNAR_FORMATS: [&str; 4] = ["avro", "orc", "iceberg", "delta"];
const ALIGNMENTS: [&str; 2] = ["left", "right"];

/// The endings `write-file` picks a format from, as its description and its
/// refusal list them.
const FILE_ENDINGS: &str =
    "`.csv`, `.tsv`, `.json`, `.ndjson`, `.jsonl` (each also with `.gz` or `.zst`) and `.parquet`";

pub(super) const WRITTEN_TABLE: Role = Role {
    name: "table",
    kind: "table",
    list: false,
    required: true,
    of: None,
    min_items: None,
    description: "The table to write out, every row and column of it.",
};

pub(super) const WRITE_FILE_OP: Operation = Operation {
    long_name: WRITE_FILE,
    stage: Stage::Publish,
    summary: "Writes a table to a CSV, TSV, JSON or Parquet file, picking the format from the file's ending.",
    reads: &[WRITTEN_TABLE],
    writes: &[STEP_FILE],
    parameters: write_file_parameters,
    sql: write_file_sql,
    recognised: None,
    checks: Some(write_file_checks),
    reads_checks: None,
    notes: Some(sink_path_notes),
    extensions: None,
    extension_hint: None,
    preview_sql: Some(preview_table),
    outputs: Some(file_output),
};

pub(super) const WRITE_DELIMITED_OP: Operation = Operation {
    long_name: WRITE_DELIMITED,
    stage: Stage::Publish,
    summary: "Writes a table to a CSV, TSV, custom-delimited or fixed-width text file with explicit formatting options.",
    reads: &[WRITTEN_TABLE],
    writes: &[STEP_OUTPUT],
    parameters: write_delimited_parameters,
    sql: write_delimited_sql,
    recognised: None,
    checks: Some(write_delimited_checks),
    reads_checks: None,
    notes: Some(sink_path_notes),
    extensions: None,
    extension_hint: None,
    preview_sql: Some(write_delimited_preview),
    outputs: Some(partitionable_output),
};

pub(super) const WRITE_JSON_OP: Operation = Operation {
    long_name: WRITE_JSON,
    stage: Stage::Publish,
    summary: "Writes a table to a JSON file, as one array or as one object per line.",
    reads: &[WRITTEN_TABLE],
    writes: &[STEP_OUTPUT],
    parameters: write_json_parameters,
    sql: write_json_sql,
    recognised: None,
    checks: Some(write_json_checks),
    reads_checks: None,
    notes: Some(sink_path_notes),
    extensions: None,
    extension_hint: None,
    preview_sql: Some(preview_table),
    outputs: Some(partitionable_output),
};

pub(super) const WRITE_COLUMNAR_OP: Operation = Operation {
    long_name: WRITE_COLUMNAR,
    stage: Stage::Publish,
    summary: "Writes a table to an Avro or ORC file, or to a new Apache Iceberg or Delta Lake table folder.",
    reads: &[WRITTEN_TABLE],
    writes: &[STEP_OUTPUT],
    parameters: write_columnar_parameters,
    sql: write_columnar_sql,
    recognised: None,
    checks: Some(write_columnar_checks),
    reads_checks: None,
    notes: Some(write_columnar_notes),
    extensions: Some(write_columnar_extensions),
    extension_hint: Some(ExtensionHint::ByArgument(&COLUMNAR_FORMATS_SORTED)),
    preview_sql: Some(preview_table),
    outputs: Some(write_columnar_output),
};

/// [`COLUMNAR_FORMATS`] in the order an extension hint lists them. Each format is
/// written by the extension of its own name.
const COLUMNAR_FORMATS_SORTED: [&str; 4] = ["avro", "delta", "iceberg", "orc"];

pub(super) type Arguments = serde_json::Map<String, serde_json::Value>;

// ------------------------------------------------------------ shared

/// The rows a step that writes its table unchanged writes.
pub(super) fn preview_table(recording: &Recording) -> String {
    format!("SELECT * FROM {}", from_ident(recording.on))
}

/// The one output of a step, of `local` kind unless `path` is a URL.
pub(super) fn output_of(recording: &Recording, local: OutputKind) -> Vec<DeclaredOutput> {
    let path = recording.text("path");
    vec![DeclaredOutput {
        path: path.to_string(),
        kind: match path_place(path) {
            PathPlace::Remote(_) => OutputKind::Url,
            PathPlace::Outside | PathPlace::Inside => local,
        },
    }]
}

pub(super) fn file_output(recording: &Recording) -> Vec<DeclaredOutput> {
    output_of(recording, OutputKind::File)
}

fn partitionable_output(recording: &Recording) -> Vec<DeclaredOutput> {
    let kind = if recording.arguments.contains_key("partition_by") {
        OutputKind::Directory
    } else {
        OutputKind::File
    };
    output_of(recording, kind)
}

pub(super) fn copy_table_sql(recording: &Recording, options: &[String]) -> String {
    copy_sql(&from_ident(recording.on), recording, options)
}

pub(super) fn copy_sql(source: &str, recording: &Recording, options: &[String]) -> String {
    format!(
        "COPY {source} TO '{}' ({});\n",
        sql_escape(recording.text("path")),
        options.join(", ")
    )
}

fn names_of<'a>(arguments: &'a Arguments, key: &str) -> Vec<&'a str> {
    arguments
        .get(key)
        .and_then(serde_json::Value::as_array)
        .map(|items| items.iter().filter_map(serde_json::Value::as_str).collect())
        .unwrap_or_default()
}

/// `PARTITION_BY ('a', 'b')` when `partition_by` is given. The names are string
/// literals, which DuckDB matches to columns as it does bare names, and which it
/// takes without the deprecation warning a bare name gets here.
fn partition_option(arguments: &Arguments) -> Option<String> {
    let columns: Vec<String> = names_of(arguments, "partition_by")
        .iter()
        .map(|name| format!("'{}'", sql_escape(name)))
        .collect();
    (!columns.is_empty()).then(|| format!("PARTITION_BY ({})", columns.join(", ")))
}

fn partition_by_property() -> serde_json::Value {
    serde_json::json!({
        "type": "array",
        "minItems": 1,
        "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
        "description": "Columns to split the rows by: `path` then names a local folder holding \
            one `column=value` folder for each value, and the columns are left out of the files.",
    })
}

pub(super) fn output_path_property(description: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "string",
        "x-kind": "output_path",
        "description": description,
    })
}

fn text_format_properties() -> [(&'static str, serde_json::Value); 3] {
    [
        (
            "compression",
            serde_json::json!({
                "type": "string",
                "enum": COMPRESSIONS,
                "description": "How the file is compressed. Omit to go by the ending: `.gz` is \
                    gzip, `.zst` is zstd and any other is not compressed.",
            }),
        ),
        (
            "date_format",
            serde_json::json!({
                "type": "string",
                "description": "How dates are written, as a `strftime` format such as \
                    `%d/%m/%Y`. Omit for `YYYY-MM-DD`.",
            }),
        ),
        (
            "timestamp_format",
            serde_json::json!({
                "type": "string",
                "description": "How timestamps are written, as a `strftime` format such as \
                    `%Y-%m-%dT%H:%M:%S`. Omit for DuckDB's own.",
            }),
        ),
    ]
}

fn with_text_format(mut schema: serde_json::Value) -> serde_json::Value {
    let properties = schema["properties"]
        .as_object_mut()
        .expect("a schema with properties");
    for (name, property) in text_format_properties() {
        properties.insert(name.to_string(), property);
    }
    schema
}

fn text_format_options(arguments: &Arguments) -> Vec<String> {
    let mut options = Vec::new();
    for (key, option) in [
        ("date_format", "DATEFORMAT"),
        ("timestamp_format", "TIMESTAMPFORMAT"),
        ("compression", "COMPRESSION"),
    ] {
        if let Some(value) = arg_str(arguments, key) {
            options.push(format!("{option} '{}'", sql_escape(value)));
        }
    }
    options
}

fn check_text_format(long_name: &str, arguments: &Arguments) -> Result<()> {
    for key in ["date_format", "timestamp_format"] {
        if let Some(value) = arg_str(arguments, key) {
            check_non_empty_text(long_name, key, value)?;
        }
    }
    Ok(())
}

/// Refuse a folder at a URL. A later run replaces the folder the step wrote only
/// on a local disk, so a remote one could be written once and never again.
pub(super) fn check_local_folder(long_name: &str, what: &str, arguments: &Arguments) -> Result<()> {
    let path = arg_str(arguments, "path").unwrap_or_default();
    if crate::asset_kind::is_remote(path) {
        return Err(refused(format!(
            "`{long_name}` writes {what} to a local folder, not to the URL `{path}`: a later run \
             could not replace what is there"
        )));
    }
    Ok(())
}

fn check_partition_by(long_name: &str, arguments: &Arguments) -> Result<()> {
    let columns = names_of(arguments, "partition_by");
    if columns.is_empty() {
        return Ok(());
    }
    check_unique_names(long_name, "partition_by", &columns)?;
    check_local_folder(long_name, "a partitioned export", arguments)
}

/// The ending of `path`'s last name, lower case and without its dot, with a
/// compression ending taken off first.
pub(super) fn data_ending(path: &str) -> (String, Option<&'static str>) {
    let name = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_lowercase();
    let (name, compression) = if let Some(rest) = name.strip_suffix(".gz") {
        (rest, Some("gzip"))
    } else if let Some(rest) = name.strip_suffix(".zst") {
        (rest, Some("zstd"))
    } else {
        (name.as_str(), None)
    };
    let ending = name
        .rsplit_once('.')
        .map(|(_, ending)| ending.to_string())
        .unwrap_or_default();
    (ending, compression)
}

/// Whether a JSON file at `path` holds one object per line, by its ending.
fn json_lines_by_ending(path: &str) -> bool {
    matches!(data_ending(path).0.as_str(), "ndjson" | "jsonl")
}

// ------------------------------------------------------------ write-file

fn write_file_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["path"],
        "properties": {
            "path": output_path_property(&format!(
                "File to write, or its URL. Its ending picks the format: {FILE_ENDINGS}. \
                 `.json` holds one array; `.ndjson` and `.jsonl` hold one object per line."
            )),
        },
    })
}

/// The `COPY` options for `path`'s ending, or `None` for one `write-file` does not
/// know. DuckDB is always told the format: by name alone it writes comma-separated
/// text to a file it does not recognise, `.orc` and `.tsv` among them.
fn write_file_options(path: &str) -> Option<Vec<String>> {
    let (ending, compression) = data_ending(path);
    let mut options: Vec<String> = match ending.as_str() {
        "csv" => vec!["FORMAT csv".into(), "HEADER true".into()],
        "tsv" => vec![
            "FORMAT csv".into(),
            "HEADER true".into(),
            "DELIMITER '\\t'".into(),
        ],
        "json" | "ndjson" | "jsonl" => vec![
            "FORMAT json".into(),
            format!("ARRAY {}", !json_lines_by_ending(path)),
        ],
        "parquet" if compression.is_none() => vec!["FORMAT parquet".into()],
        _ => return None,
    };
    if let Some(compression) = compression {
        options.push(format!("COMPRESSION '{compression}'"));
    }
    Some(options)
}

fn write_file_checks(arguments: &Arguments) -> Result<()> {
    let path = arg_str(arguments, "path").unwrap_or_default();
    if write_file_options(path).is_some() {
        return Ok(());
    }
    Err(refused(format!(
        "`{WRITE_FILE}` picks the format from the file's ending, and `{path}` has none it knows; \
         it knows {FILE_ENDINGS}. `{WRITE_DELIMITED}`, `{WRITE_JSON}` and `{WRITE_COLUMNAR}` \
         (Avro, ORC, Iceberg and Delta) take any name"
    )))
}

fn write_file_sql(recording: &Recording) -> String {
    let options = write_file_options(recording.text("path")).expect("admitted file ending");
    copy_table_sql(recording, &options)
}

// ------------------------------------------------------------ write-delimited

fn write_delimited_parameters() -> serde_json::Value {
    with_text_format(serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["path"],
        "properties": {
            "path": output_path_property(
                "Text file to write, or its URL; with `partition_by`, the local folder to write."
            ),
            "mode": {
                "type": "string",
                "enum": DELIMITED_MODES,
                "default": DELIMITED_MODES[0],
                "description": "How a row becomes a line: `delimited` (default) puts a separator \
                    between the values; `fixed_width` pads each value to the width `fields` gives.",
            },
            "delimiter": {
                "type": "string",
                "description": "Separator between values in `delimited` mode, one to four bytes \
                    (such as `;`, `|` or a tab character). Omit for a tab when the file ends in \
                    `.tsv`, and a comma otherwise.",
            },
            "header": {
                "type": "boolean",
                "default": true,
                "description": "Whether the first line holds the column names in `delimited` mode.",
            },
            "quote": {
                "type": "string",
                "description": "Single-byte character put round a value that needs it in \
                    `delimited` mode. Omit for `\"`.",
            },
            "escape": {
                "type": "string",
                "description": "Single-byte character put before a quote character inside a \
                    quoted value in `delimited` mode. Omit to repeat the quote character.",
            },
            "quote_all": {
                "type": "boolean",
                "default": false,
                "description": "Quote every value in `delimited` mode, not only those that need it.",
            },
            "null_text": {
                "type": "string",
                "description": "Text written for a missing value in `delimited` mode. Omit to \
                    write nothing.",
            },
            "fields": {
                "type": "array",
                "minItems": 1,
                "description": "The columns of a `fixed_width` file in order, each with its \
                    `width`. A value longer than its width, or holding a line break, fails the \
                    step; a missing value is all spaces. The file has no header line.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["column", "width"],
                    "properties": {
                        "column": {
                            "type": "string",
                            "x-kind": "column",
                            "x-of": ["table"],
                            "description": "Column to write.",
                        },
                        "width": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 1_000_000,
                            "description": "Number of characters the value takes up.",
                        },
                        "align": {
                            "type": "string",
                            "enum": ALIGNMENTS,
                            "default": ALIGNMENTS[0],
                            "description": "Side the value sits on, with spaces on the other.",
                        },
                    },
                },
            },
            "partition_by": partition_by_property(),
        },
    }))
}

fn is_fixed_width(arguments: &Arguments) -> bool {
    arg_str(arguments, "mode") == Some("fixed_width")
}

fn write_delimited_checks(arguments: &Arguments) -> Result<()> {
    if is_fixed_width(arguments) {
        forbid_args(
            WRITE_DELIMITED,
            "in `fixed_width` mode",
            arguments,
            &[
                "delimiter",
                "header",
                "quote",
                "escape",
                "quote_all",
                "null_text",
                "date_format",
                "timestamp_format",
                "partition_by",
            ],
        )?;
        require_arg(
            WRITE_DELIMITED,
            "in `fixed_width` mode",
            arguments,
            "fields",
        )?;
        return Ok(());
    }
    forbid_args(
        WRITE_DELIMITED,
        "in `delimited` mode",
        arguments,
        &["fields"],
    )?;
    let line_break = |text: &str| text.chars().any(|c| matches!(c, '\r' | '\n' | '\0'));
    let delimiter = delimiter_of(arguments);
    if delimiter.is_empty() || delimiter.len() > 4 || line_break(delimiter) {
        return Err(refused(format!(
            "the `delimiter` of `{WRITE_DELIMITED}` must be one to four bytes with no newline or \
             NUL character"
        )));
    }
    for key in ["quote", "escape"] {
        // DuckDB quotes and escapes with `"` unless told otherwise.
        let value = arg_str(arguments, key)
            .or_else(|| arg_str(arguments, "quote"))
            .unwrap_or("\"");
        if value.len() != 1 || line_break(value) {
            return Err(refused(format!(
                "the `{key}` of `{WRITE_DELIMITED}` must be one single-byte character that is not \
                 a newline or NUL"
            )));
        }
        if delimiter.contains(value) {
            return Err(refused(format!(
                "the `{key}` of `{WRITE_DELIMITED}`, `{value}`, cannot be part of the \
                 `delimiter`"
            )));
        }
    }
    if arg_str(arguments, "null_text").is_some_and(line_break) {
        return Err(refused(format!(
            "the `null_text` of `{WRITE_DELIMITED}` cannot contain a newline or NUL character"
        )));
    }
    check_text_format(WRITE_DELIMITED, arguments)?;
    check_partition_by(WRITE_DELIMITED, arguments)
}

fn delimiter_of(arguments: &Arguments) -> &str {
    arg_str(arguments, "delimiter").unwrap_or_else(|| {
        let path = arg_str(arguments, "path").unwrap_or_default();
        if data_ending(path).0 == "tsv" {
            "\t"
        } else {
            ","
        }
    })
}

/// The one-column query a fixed-width file is written from: each row as its line.
fn fixed_width_query(recording: &Recording) -> String {
    let fields = recording.arguments["fields"]
        .as_array()
        .expect("admitted fields");
    let parts: Vec<String> = fields
        .iter()
        .map(|field| {
            let name = field["column"].as_str().expect("field column");
            let width = field["width"].as_i64().expect("field width");
            let pad = if field["align"] == "right" {
                "lpad"
            } else {
                "rpad"
            };
            let value = format!("coalesce(CAST({} AS VARCHAR), '')", column_ident(name));
            let shown = sql_escape(name);
            format!(
                "    CASE\n        \
                 WHEN length({value}) > {width} THEN error('a value of the column \"{shown}\" is longer than its width of {width}')\n        \
                 WHEN regexp_matches({value}, '[\\r\\n]') THEN error('a value of the column \"{shown}\" holds a line break')\n        \
                 ELSE {pad}({value}, {width}, ' ')\n    \
                 END"
            )
        })
        .collect();
    format!(
        "SELECT concat(\n{}\n) AS line\nFROM {}",
        parts.join(",\n"),
        from_ident(recording.on)
    )
}

fn write_delimited_preview(recording: &Recording) -> String {
    if is_fixed_width(recording.arguments) {
        fixed_width_query(recording)
    } else {
        preview_table(recording)
    }
}

fn write_delimited_sql(recording: &Recording) -> String {
    let arguments = recording.arguments;
    if is_fixed_width(arguments) {
        let mut options: Vec<String> = [
            "FORMAT csv",
            "HEADER false",
            "DELIMITER ''",
            "QUOTE ''",
            "ESCAPE ''",
        ]
        .map(String::from)
        .into();
        options.extend(text_format_options(arguments));
        let query = format!("(\n{}\n)", fixed_width_query(recording));
        return copy_sql(&query, recording, &options);
    }
    let delimiter = match delimiter_of(arguments) {
        "\t" => "\\t".to_string(),
        other => sql_escape(other),
    };
    let mut options = vec![
        "FORMAT csv".to_string(),
        format!("HEADER {}", arg_bool(arguments, "header", true)),
        format!("DELIMITER '{delimiter}'"),
    ];
    let quote = arg_str(arguments, "quote");
    for (option, value) in [
        ("QUOTE", quote),
        // DuckDB escapes with `"` whatever the quote is, which would leave a quote
        // character inside a value unescaped.
        ("ESCAPE", arg_str(arguments, "escape").or(quote)),
        ("NULLSTR", arg_str(arguments, "null_text")),
    ] {
        if let Some(value) = value {
            options.push(format!("{option} '{}'", sql_escape(value)));
        }
    }
    if arg_bool(arguments, "quote_all", false) {
        options.push("FORCE_QUOTE *".to_string());
    }
    options.extend(text_format_options(arguments));
    options.extend(partition_option(arguments));
    copy_table_sql(recording, &options)
}

// ------------------------------------------------------------ write-json

fn write_json_parameters() -> serde_json::Value {
    with_text_format(serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["path"],
        "properties": {
            "path": output_path_property(
                "JSON file to write, or its URL; with `partition_by`, the local folder to write."
            ),
            "layout": {
                "type": "string",
                "enum": JSON_LAYOUTS,
                "description": "`array` writes one JSON array of objects; `lines` writes one \
                    object per line (NDJSON, also called JSON Lines). Omit for `lines` when the \
                    file ends in `.ndjson` or `.jsonl`, and `array` otherwise.",
            },
            "partition_by": partition_by_property(),
        },
    }))
}

fn write_json_checks(arguments: &Arguments) -> Result<()> {
    check_text_format(WRITE_JSON, arguments)?;
    check_partition_by(WRITE_JSON, arguments)
}

fn write_json_sql(recording: &Recording) -> String {
    let lines = match arg_str(recording.arguments, "layout") {
        Some(layout) => layout == "lines",
        None => json_lines_by_ending(recording.text("path")),
    };
    let mut options = vec!["FORMAT json".to_string(), format!("ARRAY {}", !lines)];
    options.extend(text_format_options(recording.arguments));
    options.extend(partition_option(recording.arguments));
    copy_table_sql(recording, &options)
}

// ------------------------------------------------------------ write-columnar

fn write_columnar_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["path", "format"],
        "properties": {
            "path": output_path_property(
                "File to write (`avro`, `orc`), or local folder to hold the table (`iceberg`, \
                 `delta`). Only `avro` takes a URL."
            ),
            "format": {
                "type": "string",
                "enum": COLUMNAR_FORMATS,
                "description": "Format to write. `avro` needs column names of letters, digits \
                    and underscores. `orc` writes the columns as `column_0`, `column_1` and so \
                    on, not by name, and takes no decimal, list or struct column. `iceberg` and \
                    `delta` write a new table with one version, which a later run replaces. For \
                    Parquet, use `write-file` or the `parquet_export` operator.",
            },
            "partition_by": {
                "type": "array",
                "minItems": 1,
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "description": "Columns to partition the table by (`delta` only).",
            },
        },
    })
}

fn writes_table_folder(arguments: &Arguments) -> bool {
    matches!(arg_str(arguments, "format"), Some("iceberg" | "delta"))
}

fn write_columnar_checks(arguments: &Arguments) -> Result<()> {
    let format = arg_str(arguments, "format").expect("admitted required format");
    let path = arg_str(arguments, "path").unwrap_or_default();
    if format != "delta" {
        // The Iceberg writer takes the option and ignores it.
        forbid_args(
            WRITE_COLUMNAR,
            &format!("with `format: \"{format}\"`"),
            arguments,
            &["partition_by"],
        )?;
    }
    match format {
        "orc" if crate::asset_kind::is_remote(path) => {
            return Err(refused(format!(
                "`{WRITE_COLUMNAR}` with `format: \"orc\"` writes a local file, not the URL `{path}`"
            )));
        }
        "iceberg" => check_local_folder(WRITE_COLUMNAR, "an Iceberg table", arguments)?,
        "delta" => {
            check_local_folder(WRITE_COLUMNAR, "a Delta Lake table", arguments)?;
            if path.starts_with('~') {
                return Err(refused(format!(
                    "`{WRITE_COLUMNAR}` with `format: \"delta\"` does not read `~` as the home \
                     folder; write `{path}` out in full"
                )));
            }
            check_partition_by(WRITE_COLUMNAR, arguments)?;
        }
        _ => {}
    }
    Ok(())
}

fn write_columnar_notes(arguments: &Arguments) -> Vec<String> {
    let mut notes = sink_path_notes(arguments);
    if arg_str(arguments, "format") == Some("orc") {
        notes.push(
            "The ORC file will not hold the table's column names: DuckDB's ORC extension writes \
             them as `column_0`, `column_1` and so on, in the table's order. Use Avro or Parquet \
             to keep them."
                .to_string(),
        );
    }
    notes
}

fn write_columnar_extensions(recording: &Recording) -> Vec<&'static str> {
    COLUMNAR_FORMATS
        .into_iter()
        .filter(|format| *format == recording.text("format"))
        .collect()
}

fn write_columnar_output(recording: &Recording) -> Vec<DeclaredOutput> {
    let kind = if writes_table_folder(recording.arguments) {
        OutputKind::Directory
    } else {
        OutputKind::File
    };
    output_of(recording, kind)
}

fn write_columnar_sql(recording: &Recording) -> String {
    let mut options = vec![format!("FORMAT {}", recording.text("format"))];
    options.extend(partition_option(recording.arguments));
    format!(
        "{}{}",
        load_extensions_sql(&write_columnar_extensions(recording)),
        copy_table_sql(recording, &options)
    )
}
