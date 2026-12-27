//! Extension-backed SQL catalogue operations: `read-columnar`, `parse-xml`,
//! `tokenise-text` and `parse-address`.
//!
//! Kept in a private submodule of `record` (alongside `acquire_ddl_ops`,
//! `model_ops`, and `table_ops`) so every catalogue entry still flows through
//! one `CATALOGUE` table while keeping each operation family self-contained.

use std::collections::HashSet;

use super::*;

pub(super) const READ_COLUMNAR: &str = "read-columnar";
pub(super) const PARSE_XML: &str = "parse-xml";
pub(super) const READ_ELEMENTS: &str = "read-elements";
pub(super) const TOKENISE_TEXT: &str = "tokenise-text";
pub(super) const PARSE_ADDRESS: &str = "parse-address";

/// The fields `addrust_parse` returns, in its order. Each becomes one column, named
/// with the step's `prefix`.
const US_ADDRESS_FIELDS: [&str; 15] = [
    "street_number",
    "pre_direction",
    "street_name",
    "suffix",
    "post_direction",
    "unit_type",
    "unit",
    "po_box",
    "building",
    "building_type",
    "extra_front",
    "extra_back",
    "city",
    "state",
    "zip",
];

const DEFAULT_ADDRESS_PREFIX: &str = "address_";

const COLUMNAR_FORMATS: [&str; 6] = ["parquet", "avro", "orc", "arrow", "delta", "iceberg"];

const XML_MODES: [&str; 6] = [
    "extract",
    "extract_all",
    "extract_elements",
    "attributes",
    "to_json",
    "validate",
];

const TOKENISE_MODES: [&str; 4] = ["tokens", "stem", "ngrams", "tfidf"];
const TEXT_TOKENIZERS: [&str; 3] = ["standard", "whitespace", "regex"];
const TFIDF_METRIC_COLUMNS: [&str; 5] = ["term_count", "tf", "df", "idf", "tfidf"];

pub(super) const TEXT_STEMMERS: [&str; 37] = [
    "none",
    "arabic",
    "armenian",
    "basque",
    "catalan",
    "czech",
    "danish",
    "dutch",
    "dutch_porter",
    "english",
    "esperanto",
    "estonian",
    "finnish",
    "french",
    "german",
    "greek",
    "hindi",
    "hungarian",
    "indonesian",
    "irish",
    "italian",
    "lithuanian",
    "nepali",
    "norwegian",
    "persian",
    "polish",
    "porter",
    "portuguese",
    "romanian",
    "russian",
    "serbian",
    "sesotho",
    "spanish",
    "swedish",
    "tamil",
    "turkish",
    "yiddish",
];

pub(super) const READ_COLUMNAR_OP: Operation = Operation {
    long_name: READ_COLUMNAR,
    stage: Stage::Connect,
    summary: "Reads a Parquet, Avro, ORC, Arrow IPC, Delta Lake or Apache Iceberg table into a table.",
    reads: &[],
    writes: &[STEP_TABLE],
    parameters: read_columnar_parameters,
    sql: read_columnar_sql,
    recognised: None,
    checks: Some(read_columnar_checks),
    reads_checks: None,
    notes: Some(read_columnar_notes),
    extensions: Some(read_columnar_extensions),
    extension_hint: Some(ExtensionHint::ByArgument(&[
        "avro",
        "delta",
        "iceberg",
        "nanoarrow",
        "orc",
    ])),
    preview_sql: None,
    outputs: None,
};

pub(super) const READ_ELEMENTS_OP: Operation = Operation {
    long_name: READ_ELEMENTS,
    stage: Stage::Connect,
    summary: "Reads the elements an XPath picks out of an HTML or XML file into a table, one row each.",
    reads: &[],
    writes: &[STEP_TABLE],
    parameters: read_elements_parameters,
    sql: read_elements_sql,
    recognised: None,
    checks: Some(read_elements_checks),
    reads_checks: None,
    notes: Some(super::read_file_notes),
    extensions: Some(parse_xml_extensions),
    extension_hint: Some(ExtensionHint::Fixed(&["webbed"])),
    preview_sql: None,
    outputs: None,
};

pub(super) const PARSE_XML_OP: Operation = Operation {
    long_name: PARSE_XML,
    stage: Stage::Shape,
    summary: "Extracts text, elements or attributes from an XML column, converts it to JSON, or validates well-formed XML.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table holding the XML column to parse.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "The XML or text column parsed, which the `column` argument names.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: parse_xml_parameters,
    sql: parse_xml_sql,
    recognised: None,
    checks: Some(parse_xml_checks),
    reads_checks: None,
    notes: None,
    extensions: Some(parse_xml_extensions),
    extension_hint: Some(ExtensionHint::Fixed(&["webbed"])),
    preview_sql: None,
    outputs: None,
};

pub(super) const TOKENISE_TEXT_OP: Operation = Operation {
    long_name: TOKENISE_TEXT,
    stage: Stage::Model,
    summary: "Tokenises text into words, n-grams, Snowball stems or per-document TF-IDF weights.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table holding the text column to tokenise.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "The text column tokenised, which the `column` argument names.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: tokenise_text_parameters,
    sql: tokenise_text_sql,
    recognised: None,
    checks: Some(tokenise_text_checks),
    reads_checks: None,
    notes: None,
    extensions: Some(tokenise_text_extensions),
    extension_hint: Some(ExtensionHint::ByArgument(&["fts"])),
    preview_sql: None,
    outputs: None,
};

pub(super) const PARSE_ADDRESS_OP: Operation = Operation {
    long_name: PARSE_ADDRESS,
    stage: Stage::Shape,
    summary: "Splits a column of United States addresses into street number, street name, suffix, unit, city, state and ZIP code columns.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table holding the address column to parse.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "The address column parsed, which the `column` argument names.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: parse_address_parameters,
    sql: parse_address_sql,
    recognised: None,
    checks: Some(parse_address_checks),
    reads_checks: None,
    notes: None,
    extensions: Some(parse_address_extensions),
    extension_hint: Some(ExtensionHint::Fixed(&["us_address_standardizer"])),
    preview_sql: None,
    outputs: None,
};

pub(super) fn check_non_empty_text(long_name: &str, key: &str, value: &str) -> Result<()> {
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

pub(super) fn check_unique_names(long_name: &str, key: &str, names: &[&str]) -> Result<()> {
    let mut seen = HashSet::new();
    for name in names {
        check_non_empty_text(long_name, key, name)?;
        if !seen.insert(name.to_lowercase()) {
            return Err(refused(format!(
                "the name `{name}` is in `{key}` of `{long_name}` twice, in any case, \
                 as DuckDB folds identifiers; name each once"
            )));
        }
    }
    Ok(())
}

pub(super) fn forbid_args(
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

pub(super) fn require_arg<'a>(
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

pub(super) fn arg_bool(
    arguments: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    default: bool,
) -> bool {
    arguments
        .get(key)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(default)
}

fn arg_bool_opt(arguments: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<bool> {
    arguments.get(key).and_then(serde_json::Value::as_bool)
}

pub(super) fn arg_str<'a>(
    arguments: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<&'a str> {
    arguments.get(key).and_then(serde_json::Value::as_str)
}

fn arg_i64(arguments: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<i64> {
    arguments.get(key).and_then(serde_json::Value::as_i64)
}

// ------------------------------------------------------------ read-columnar

fn read_columnar_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["path", "format"],
        "properties": {
            "path": {
                "type": "string",
                "x-kind": "path",
                "description": "File path, glob, URL, table directory (`delta`, `iceberg`), or \
                    metadata file (`iceberg`) to read.",
            },
            "format": {
                "type": "string",
                "enum": COLUMNAR_FORMATS,
                "description": "Columnar file or table format to read (`parquet`, `avro`, `orc`, \
                    `arrow`, `delta`, or `iceberg`).",
            },
            "filename": {
                "type": "boolean",
                "default": false,
                "description": "Add a `filename` column with the source file path (`parquet`, \
                    `avro`, `arrow`, `delta`, `iceberg`; refused on `orc`).",
            },
            "hive_partitioning": {
                "type": "boolean",
                "description": "Parse Hive `key=value` directory segments into columns (`parquet`, \
                    `avro`, `arrow`, `delta`, `iceberg`; refused on `orc`).",
            },
            "union_by_name": {
                "type": "boolean",
                "description": "Align schemas across files by column name instead of position \
                    (`parquet`, `avro`, `arrow`, `delta`, `iceberg`; refused on `orc`).",
            },
            "file_row_number": {
                "type": "boolean",
                "default": false,
                "description": "Add a 0-based `file_row_number` column per source file (`parquet` \
                    and `delta`; refused on `avro`, `arrow`, `iceberg`, and `orc`).",
            },
            "version": {
                "type": "integer",
                "minimum": 0,
                "maximum": i64::MAX,
                "description": "Delta Lake version number for time travel (`format: \"delta\"` \
                    only; mutually exclusive with `timestamp`).",
            },
            "timestamp": {
                "type": "string",
                "description": "ISO-8601 timestamp string for time travel (`format: \"delta\"` \
                    or `format: \"iceberg\"`; mutually exclusive with `version` and \
                    `snapshot_id`).",
            },
            "snapshot_id": {
                "type": "integer",
                "minimum": 0,
                "maximum": i64::MAX,
                "description": "Apache Iceberg snapshot ID for time travel \
                    (`format: \"iceberg\"` only; mutually exclusive with `timestamp`).",
            },
            "allow_moved_paths": {
                "type": "boolean",
                "description": "Allow reading an Apache Iceberg table whose files moved from the \
                    paths recorded in metadata (`format: \"iceberg\"` only).",
            },
        },
    })
}

fn read_columnar_extensions(recording: &Recording) -> Vec<&'static str> {
    match recording.text("format") {
        "parquet" => vec![],
        "avro" => vec!["avro"],
        "orc" => vec!["orc"],
        "arrow" => vec!["nanoarrow"],
        "delta" => vec!["delta"],
        "iceberg" => vec!["iceberg"],
        _ => unreachable!("admitted columnar format enum"),
    }
}

fn read_columnar_notes(arguments: &serde_json::Map<String, serde_json::Value>) -> Vec<String> {
    let format = arg_str(arguments, "format").unwrap_or_default();
    if matches!(format, "delta" | "iceberg") {
        let path = arg_str(arguments, "path").unwrap_or_default();
        let remote_non_file = path
            .split_once("://")
            .filter(|_| crate::asset_kind::is_remote(path))
            .is_some_and(|(scheme, _)| !scheme.eq_ignore_ascii_case("file"));
        if remote_non_file {
            return vec![format!(
                "`{path}` is read live at each run and no copy is kept; a multi-file {format} \
                 table cannot be snapshotted with a single-file fetch."
            )];
        }
    }
    read_file_notes(arguments)
}

fn read_columnar_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let format = arg_str(arguments, "format").expect("admitted required format");
    match format {
        "orc" => {
            forbid_args(
                READ_COLUMNAR,
                "with `format: \"orc\"`",
                arguments,
                &[
                    "filename",
                    "hive_partitioning",
                    "union_by_name",
                    "file_row_number",
                    "version",
                    "timestamp",
                    "snapshot_id",
                    "allow_moved_paths",
                ],
            )?;
        }
        "parquet" => {
            forbid_args(
                READ_COLUMNAR,
                "with `format: \"parquet\"`",
                arguments,
                &["version", "timestamp", "snapshot_id", "allow_moved_paths"],
            )?;
        }
        "avro" | "arrow" => {
            forbid_args(
                READ_COLUMNAR,
                &format!("with `format: \"{format}\"`"),
                arguments,
                &[
                    "file_row_number",
                    "version",
                    "timestamp",
                    "snapshot_id",
                    "allow_moved_paths",
                ],
            )?;
        }
        "delta" => {
            forbid_args(
                READ_COLUMNAR,
                "with `format: \"delta\"`",
                arguments,
                &["snapshot_id", "allow_moved_paths"],
            )?;
            if arguments.contains_key("version") && arguments.contains_key("timestamp") {
                return Err(refused(format!(
                    "`{READ_COLUMNAR}` with `format: \"delta\"` cannot combine `version` and \
                     `timestamp`; supply at most one"
                )));
            }
        }
        "iceberg" => {
            forbid_args(
                READ_COLUMNAR,
                "with `format: \"iceberg\"`",
                arguments,
                &["file_row_number", "version"],
            )?;
            if arguments.contains_key("snapshot_id") && arguments.contains_key("timestamp") {
                return Err(refused(format!(
                    "`{READ_COLUMNAR}` with `format: \"iceberg\"` cannot combine `snapshot_id` \
                     and `timestamp`; supply at most one"
                )));
            }
        }
        _ => unreachable!("admitted columnar format enum"),
    }
    if let Some(ts) = arg_str(arguments, "timestamp") {
        check_non_empty_text(READ_COLUMNAR, "timestamp", ts)?;
    }
    Ok(())
}

fn read_columnar_sql(recording: &Recording) -> String {
    let exts = read_columnar_extensions(recording);
    let prelude = load_extensions_sql(&exts);
    let table = quote_ident(recording.name);
    let path = sql_escape(recording.text("path"));
    let format = recording.text("format");
    let fn_name = match format {
        "parquet" => "read_parquet",
        "avro" => "read_avro",
        "orc" => "read_orc",
        "arrow" => "read_arrow",
        "delta" => "delta_scan",
        "iceberg" => "iceberg_scan",
        _ => unreachable!("admitted columnar format enum"),
    };
    let mut options = vec![format!("'{path}'")];
    if arg_bool(recording.arguments, "filename", false) {
        options.push("filename = true".to_string());
    }
    if let Some(hive) = arg_bool_opt(recording.arguments, "hive_partitioning") {
        options.push(format!("hive_partitioning = {hive}"));
    }
    if let Some(union) = arg_bool_opt(recording.arguments, "union_by_name") {
        options.push(format!("union_by_name = {union}"));
    }
    if arg_bool(recording.arguments, "file_row_number", false) {
        options.push("file_row_number = true".to_string());
    }
    if let Some(version) = arg_i64(recording.arguments, "version") {
        options.push(format!("version = {version}"));
    }
    if let Some(snapshot_id) = arg_i64(recording.arguments, "snapshot_id") {
        options.push(format!("snapshot_from_id = {snapshot_id}"));
    }
    if let Some(ts) = arg_str(recording.arguments, "timestamp") {
        let param = if format == "iceberg" {
            "snapshot_from_timestamp"
        } else {
            "timestamp"
        };
        options.push(format!("{param} = '{}'::TIMESTAMPTZ", sql_escape(ts)));
    }
    if let Some(moved) = arg_bool_opt(recording.arguments, "allow_moved_paths") {
        options.push(format!("allow_moved_paths = {moved}"));
    }
    format!(
        "{prelude}CREATE OR REPLACE TABLE {table} AS\nSELECT *\nFROM {fn_name}({});\n",
        options.join(", ")
    )
}

// ------------------------------------------------------------ parse-xml

fn parse_xml_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["column"],
        "properties": {
            "column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Source XML or text column to parse.",
            },
            "mode": {
                "type": "string",
                "enum": XML_MODES,
                "default": XML_MODES[0],
                "description": "How to parse the XML column: `extract` (first text match, default), \
                    `extract_all` (list of matching texts), `extract_elements` (matched XML \
                    fragments), `attributes` (list of attribute structs), `to_json` (JSON string), \
                    or `validate` (well-formedness boolean).",
            },
            "xpath": {
                "type": "string",
                "description": "XPath expression for `extract` (without `fields`), `extract_all`, \
                    `extract_elements`, or `attributes`.",
            },
            "into": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "description": "Output column name (required in all modes except `extract` with \
                    `fields`).",
            },
            "type": {
                "type": "string",
                "x-kind": "type",
                "description": "Optional DuckDB type to cast extracted scalar text to in \
                    single-field `extract` mode (empty strings become NULL before casting).",
            },
            "fields": {
                "type": "array",
                "minItems": 1,
                "description": "Multiple scalar extractions in `extract` mode (mutually exclusive \
                    with `xpath`, `into`, and `type`).",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["name", "xpath"],
                    "properties": {
                        "name": {
                            "type": "string",
                            "x-kind": "column",
                            "x-new": true,
                            "description": "Output column name for this extracted field.",
                        },
                        "xpath": {
                            "type": "string",
                            "description": "XPath expression selecting this field's scalar text.",
                        },
                        "type": {
                            "type": "string",
                            "x-kind": "type",
                            "description": "Optional DuckDB type to cast the extracted text to.",
                        },
                    },
                },
            },
            "namespaces": {
                "type": "array",
                "minItems": 1,
                "description": "XML namespace bindings passed to XPath modes as a DuckDB `MAP`.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["prefix", "uri"],
                    "properties": {
                        "prefix": {
                            "type": "string",
                            "description": "Namespace prefix used in XPath expressions.",
                        },
                        "uri": {
                            "type": "string",
                            "description": "Namespace URI bound to `prefix`.",
                        },
                    },
                },
            },
            "keep_source": {
                "type": "boolean",
                "default": true,
                "description": "Keep the source XML `column` in the output table (`true` by \
                    default; `false` drops it).",
            },
        },
    })
}

fn parse_xml_extensions(_recording: &Recording) -> Vec<&'static str> {
    vec!["webbed"]
}

fn parse_xml_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let mode = arg_str(arguments, "mode").unwrap_or(XML_MODES[0]);
    match mode {
        "extract" => {
            if let Some(fields) = arguments
                .get("fields")
                .and_then(serde_json::Value::as_array)
            {
                forbid_args(
                    PARSE_XML,
                    "when `fields` is given",
                    arguments,
                    &["xpath", "into", "type"],
                )?;
                let mut names = Vec::with_capacity(fields.len());
                for (idx, field) in fields.iter().enumerate() {
                    let name = field
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .expect("admitted field name");
                    let xpath = field
                        .get("xpath")
                        .and_then(serde_json::Value::as_str)
                        .expect("admitted field xpath");
                    check_non_empty_text(PARSE_XML, &format!("fields[{idx}].xpath"), xpath)?;
                    names.push(name);
                }
                check_unique_names(PARSE_XML, "fields", &names)?;
            } else {
                let xpath = require_arg(
                    PARSE_XML,
                    "in `extract` mode without `fields`",
                    arguments,
                    "xpath",
                )?
                .as_str()
                .expect("admitted xpath");
                let into = require_arg(
                    PARSE_XML,
                    "in `extract` mode without `fields`",
                    arguments,
                    "into",
                )?
                .as_str()
                .expect("admitted into");
                check_non_empty_text(PARSE_XML, "xpath", xpath)?;
                check_non_empty_text(PARSE_XML, "into", into)?;
            }
        }
        "extract_all" | "extract_elements" | "attributes" => {
            let ctx = format!("in `{mode}` mode");
            forbid_args(PARSE_XML, &ctx, arguments, &["type", "fields"])?;
            let xpath = require_arg(PARSE_XML, &ctx, arguments, "xpath")?
                .as_str()
                .expect("admitted xpath");
            let into = require_arg(PARSE_XML, &ctx, arguments, "into")?
                .as_str()
                .expect("admitted into");
            check_non_empty_text(PARSE_XML, "xpath", xpath)?;
            check_non_empty_text(PARSE_XML, "into", into)?;
        }
        "to_json" | "validate" => {
            let ctx = format!("in `{mode}` mode");
            forbid_args(
                PARSE_XML,
                &ctx,
                arguments,
                &["xpath", "type", "fields", "namespaces"],
            )?;
            let into = require_arg(PARSE_XML, &ctx, arguments, "into")?
                .as_str()
                .expect("admitted into");
            check_non_empty_text(PARSE_XML, "into", into)?;
        }
        _ => unreachable!("admitted parse-xml mode enum"),
    }

    check_namespaces(PARSE_XML, arguments)
}

fn check_namespaces(
    long_name: &str,
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    if let Some(namespaces) = arguments
        .get("namespaces")
        .and_then(serde_json::Value::as_array)
    {
        let mut seen_prefixes = HashSet::new();
        for (idx, ns) in namespaces.iter().enumerate() {
            let prefix = ns
                .get("prefix")
                .and_then(serde_json::Value::as_str)
                .expect("admitted namespace prefix");
            let uri = ns
                .get("uri")
                .and_then(serde_json::Value::as_str)
                .expect("admitted namespace uri");
            check_non_empty_text(long_name, &format!("namespaces[{idx}].prefix"), prefix)?;
            check_non_empty_text(long_name, &format!("namespaces[{idx}].uri"), uri)?;
            if !seen_prefixes.insert(prefix) {
                return Err(refused(format!(
                    "the namespace prefix `{prefix}` is in `namespaces` of `{long_name}` twice; \
                     bind each prefix once"
                )));
            }
        }
    }
    Ok(())
}

fn xml_namespace_arg(arguments: &serde_json::Map<String, serde_json::Value>) -> String {
    let Some(namespaces) = arguments
        .get("namespaces")
        .and_then(serde_json::Value::as_array)
    else {
        return String::new();
    };
    let entries: Vec<String> = namespaces
        .iter()
        .map(|ns| {
            let prefix = sql_escape(ns["prefix"].as_str().expect("namespace prefix"));
            let uri = sql_escape(ns["uri"].as_str().expect("namespace uri"));
            format!("'{prefix}': '{uri}'")
        })
        .collect();
    format!(", MAP {{{}}}", entries.join(", "))
}

fn xml_extract_scalar_expr(source: &str, xpath: &str, ns_arg: &str, ty: Option<&str>) -> String {
    let escaped_xpath = sql_escape(xpath);
    let raw = format!("xml_extract_text({source}, '{escaped_xpath}'{ns_arg})[1]");
    match ty {
        Some(ty) => {
            format!("CASE WHEN {source} IS NULL THEN NULL ELSE CAST(nullif({raw}, '') AS {ty}) END")
        }
        None => format!("CASE WHEN {source} IS NULL THEN NULL ELSE {raw} END"),
    }
}

fn parse_xml_sql(recording: &Recording) -> String {
    let exts = parse_xml_extensions(recording);
    let prelude = load_extensions_sql(&exts);
    let table = quote_ident(recording.name);
    let source = recording.column("column");
    let from = from_ident(recording.on);
    let mode = arg_str(recording.arguments, "mode").unwrap_or(XML_MODES[0]);
    let keep_source = arg_bool(recording.arguments, "keep_source", true);
    let base = if keep_source {
        "*".to_string()
    } else {
        format!("* EXCLUDE ({source})")
    };
    let ns_arg = xml_namespace_arg(recording.arguments);

    let mut projections = Vec::new();
    let mut renames = String::new();

    match mode {
        "extract" => {
            if let Some(fields) = recording
                .arguments
                .get("fields")
                .and_then(serde_json::Value::as_array)
            {
                for (idx, field) in fields.iter().enumerate() {
                    let tmp = format!("__arc_xml_{idx}");
                    let xpath = field["xpath"].as_str().expect("field xpath");
                    let ty = field.get("type").and_then(serde_json::Value::as_str);
                    let target = column_ident(field["name"].as_str().expect("field name"));
                    let expr = xml_extract_scalar_expr(&source, xpath, &ns_arg, ty);
                    projections.push(format!("{expr} AS {tmp}"));
                    renames.push_str(&format!(
                        "ALTER TABLE {table} RENAME COLUMN {tmp} TO {target};\n"
                    ));
                }
            } else {
                let xpath = recording.text("xpath");
                let ty = arg_str(recording.arguments, "type");
                let target = recording.column("into");
                let expr = xml_extract_scalar_expr(&source, xpath, &ns_arg, ty);
                projections.push(format!("{expr} AS __arc_xml"));
                renames.push_str(&format!(
                    "ALTER TABLE {table} RENAME COLUMN __arc_xml TO {target};\n"
                ));
            }
        }
        "extract_all" => {
            let xpath = sql_escape(recording.text("xpath"));
            let target = recording.column("into");
            projections.push(format!(
                "CASE WHEN {source} IS NULL THEN NULL ELSE xml_extract_text({source}, '{xpath}'{ns_arg}) END AS __arc_xml"
            ));
            renames.push_str(&format!(
                "ALTER TABLE {table} RENAME COLUMN __arc_xml TO {target};\n"
            ));
        }
        "extract_elements" => {
            let xpath = sql_escape(recording.text("xpath"));
            let target = recording.column("into");
            projections.push(format!(
                "CASE WHEN {source} IS NULL THEN NULL ELSE nullif(xml_extract_elements_string({source}, '{xpath}'{ns_arg}), '') END AS __arc_xml"
            ));
            renames.push_str(&format!(
                "ALTER TABLE {table} RENAME COLUMN __arc_xml TO {target};\n"
            ));
        }
        "attributes" => {
            let xpath = sql_escape(recording.text("xpath"));
            let target = recording.column("into");
            projections.push(format!(
                "CASE WHEN {source} IS NULL THEN NULL ELSE xml_extract_attributes({source}, '{xpath}'{ns_arg}) END AS __arc_xml"
            ));
            renames.push_str(&format!(
                "ALTER TABLE {table} RENAME COLUMN __arc_xml TO {target};\n"
            ));
        }
        "to_json" => {
            let target = recording.column("into");
            projections.push(format!(
                "CASE WHEN {source} IS NULL OR NOT xml_valid({source}) THEN NULL ELSE xml_to_json({source}) END AS __arc_xml"
            ));
            renames.push_str(&format!(
                "ALTER TABLE {table} RENAME COLUMN __arc_xml TO {target};\n"
            ));
        }
        "validate" => {
            let target = recording.column("into");
            projections.push(format!(
                "CASE WHEN {source} IS NULL THEN NULL ELSE xml_valid({source}) END AS __arc_xml"
            ));
            renames.push_str(&format!(
                "ALTER TABLE {table} RENAME COLUMN __arc_xml TO {target};\n"
            ));
        }
        _ => unreachable!("admitted parse-xml mode enum"),
    }

    format!(
        "{prelude}BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT {base}, {}\nFROM {from};\n{renames}COMMIT;\n",
        projections.join(", ")
    )
}

// ------------------------------------------------------------ read-elements

const MARKUP_FORMATS: [&str; 2] = ["html", "xml"];

fn read_elements_parameters() -> serde_json::Value {
    let mut namespaces = parse_xml_parameters()["properties"]["namespaces"].take();
    namespaces["description"] = "The prefixes the paths use for XML namespaces (`xml` only). An \
        element in a default namespace needs one too."
        .into();
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["path", "format", "rows", "fields"],
        "properties": {
            "path": {
                "type": "string",
                "x-kind": "path",
                "description": "The file to read, or a glob of files. A page or a reply is \
                    fetched to a file first, with `http_fetch`.",
            },
            "format": {
                "type": "string",
                "enum": MARKUP_FORMATS,
                "description": "`html` reads a page as a browser would, mending what is \
                    malformed. `xml` fails on a file that is not well-formed.",
            },
            "rows": {
                "type": "string",
                "description": "XPath of the elements that each make a row, such as \
                    `//table[@id='prices']//tr`.",
            },
            "fields": {
                "type": "array",
                "minItems": 1,
                "description": "The columns, in order.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["name", "path"],
                    "properties": {
                        "name": {
                            "type": "string",
                            "x-kind": "column",
                            "x-new": true,
                            "description": "The column's name.",
                        },
                        "path": {
                            "type": "string",
                            "description": "XPath from the row's element down to the value: \
                                `td[2]`, `a/@href`, or `.` for the element's own text. The first \
                                match is taken; the column is null where there is none.",
                        },
                        "type": {
                            "type": "string",
                            "x-kind": "type",
                            "description": "DuckDB type to cast the text to, an empty text \
                                becoming null. Left out, the column is text.",
                        },
                    },
                },
            },
            "namespaces": namespaces,
        },
    })
}

fn read_elements_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    if arg_str(arguments, "format") == Some("html") {
        forbid_args(
            READ_ELEMENTS,
            "with `format: html`",
            arguments,
            &["namespaces"],
        )?;
    }
    check_namespaces(READ_ELEMENTS, arguments)?;
    for key in ["path", "rows"] {
        let text = arg_str(arguments, key).expect("admitted text");
        check_non_empty_text(READ_ELEMENTS, key, text)?;
    }
    let mut names = Vec::new();
    for (idx, field) in element_fields(arguments).iter().enumerate() {
        let key = format!("fields[{idx}].path");
        let path = field["path"].as_str().expect("admitted field path");
        check_non_empty_text(READ_ELEMENTS, &key, path)?;
        // An XML row is cut out of its file before its fields are read, and an HTML one is
        // not, so a path that leaves the row would find different things in the two.
        if path.starts_with('/') || path.contains("..") || path.contains('|') {
            return Err(refused(format!(
                "the argument `{key}` of `{READ_ELEMENTS}` must lead down from the row's \
                 element: it cannot start with `/`, climb with `..` or join paths with `|`"
            )));
        }
        names.push(field["name"].as_str().expect("admitted field name"));
    }
    check_unique_names(READ_ELEMENTS, "fields", &names)
}

fn element_fields(
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> &Vec<serde_json::Value> {
    arguments["fields"].as_array().expect("admitted fields")
}

fn read_elements_sql(recording: &Recording) -> String {
    let prelude = load_extensions_sql(&parse_xml_extensions(recording));
    let table = quote_ident(recording.name);
    let path = sql_escape(recording.text("path"));
    let rows = sql_escape(recording.text("rows"));
    let ns = xml_namespace_arg(recording.arguments);
    let xml = recording.text("format") == "xml";

    // DuckDB hands the text over as UTF-8 whatever the file was, so an XML declaration
    // naming another encoding would have it refused, or decoded twice. Only that name is
    // taken out, so a declaration that is itself malformed still fails.
    let mut source = format!("read_text('{path}')");
    if xml {
        source = format!(
            "(SELECT filename, regexp_replace(content, \
             '^\\x{{FEFF}}?(<\\?xml[^>]*?)\\s+encoding\\s*=\\s*(\"[^\"]*\"|''[^'']*'')', '\\1') \
             AS content FROM {source})"
        );
    }
    let (text, found) = if xml {
        (
            "CASE WHEN xml_valid(content) THEN content \
             ELSE error(filename || ' is not well-formed XML') END"
                .to_string(),
            format!(
                "SELECT file, generate_subscripts(elements, 1) AS position, \
                 unnest(elements) AS element\n  \
                 FROM (SELECT file, xml_extract_elements(text, '{rows}'{ns}) AS elements FROM files)"
            ),
        )
    } else {
        (
            "content".to_string(),
            format!(
                "SELECT file, text, \
                 unnest(range(1, html_extract_text(text, 'count({rows})')[1]::BIGINT + 1)) AS position\n  \
                 FROM files"
            ),
        )
    };
    let columns: Vec<String> = element_fields(recording.arguments)
        .iter()
        .map(|field| {
            let path = sql_escape(field["path"].as_str().expect("admitted field path"));
            let value = if xml {
                format!("xml_extract_text(found.element, '/*/{path}'{ns})[1]")
            } else {
                format!(
                    "html_extract_text(found.text, '({rows})[' || found.position || ']/{path}')[1]"
                )
            };
            let value = match field.get("type").and_then(serde_json::Value::as_str) {
                Some(ty) => format!("CAST(nullif({value}, '') AS {ty})"),
                None => value,
            };
            let name = column_ident(field["name"].as_str().expect("admitted field name"));
            format!("{value} AS {name}")
        })
        .collect();
    format!(
        "{prelude}CREATE OR REPLACE TABLE {table} AS\n\
         WITH files AS (\n  SELECT filename AS file, {text} AS text\n  FROM {source}\n), \
         found AS (\n  {found}\n)\n\
         SELECT\n  {}\nFROM found\nORDER BY found.file, found.position;\n",
        columns.join(",\n  ")
    )
}

// ------------------------------------------------------------ tokenise-text

fn tokenise_text_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["column"],
        "properties": {
            "column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Source text column to tokenise or stem.",
            },
            "mode": {
                "type": "string",
                "enum": TOKENISE_MODES,
                "default": TOKENISE_MODES[0],
                "description": "Output shape: `tokens` (one row per token, default), `stem` \
                    (scalar stemmed column), `ngrams` (one row per consecutive n-gram), or \
                    `tfidf` (per-document term weights).",
            },
            "tokenizer": {
                "type": "string",
                "enum": TEXT_TOKENIZERS,
                "default": TEXT_TOKENIZERS[0],
                "description": "Tokenisation rule for `tokens`, `ngrams`, and `tfidf`: `standard` \
                    (Unicode word boundaries via `fts`, default), `whitespace` (non-space runs), \
                    or `regex` (matches of `pattern`).",
            },
            "pattern": {
                "type": "string",
                "description": "Regular expression passed to `regexp_extract_all` when \
                    `tokenizer` is `regex` (forbidden otherwise).",
            },
            "lowercase": {
                "type": "boolean",
                "default": true,
                "description": "Fold text to lower case before tokenising or stemming (`true` by \
                    default).",
            },
            "strip_accents": {
                "type": "boolean",
                "default": false,
                "description": "Strip diacritics with `strip_accents(...)` before tokenising or \
                    stemming (`false` by default).",
            },
            "stemmer": {
                "type": "string",
                "enum": TEXT_STEMMERS.as_slice(),
                "default": TEXT_STEMMERS[0],
                "description": "Snowball stemmer language (optional on `tokens`, `ngrams`, and \
                    `tfidf`, defaulting to `none`; required and not `none` in `stem` mode).",
            },
            "stop_words": {
                "type": "array",
                "minItems": 1,
                "items": { "type": "string" },
                "description": "Tokens to drop after case/accent normalisation and before \
                    stemming (admitted on `tokens`, `ngrams`, and `tfidf`).",
            },
            "min_length": {
                "type": "integer",
                "minimum": 1,
                "maximum": i64::MAX,
                "description": "Drop tokens shorter than `min_length` characters before stemming \
                    and n-gram construction (admitted on `tokens`, `ngrams`, and `tfidf`).",
            },
            "n": {
                "type": "integer",
                "minimum": 2,
                "maximum": 10,
                "default": 2,
                "description": "Number of consecutive tokens per n-gram in `ngrams` mode (`2` by \
                    default).",
            },
            "id_column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Document identifier column required in `tfidf` mode (forbidden on \
                    other modes).",
            },
            "into": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "description": "Output column name required in `stem` mode (forbidden on other \
                    modes).",
            },
            "keep_source": {
                "type": "boolean",
                "default": true,
                "description": "Keep the source text `column` in `stem` mode (`true` by default; \
                    forbidden on other modes).",
            },
            "token_column": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "default": "token",
                "description": "Output token, n-gram, or term column name in `tokens`, `ngrams`, \
                    and `tfidf` modes (`token` by default; forbidden in `stem` mode).",
            },
            "position_column": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "default": "position",
                "description": "1-based position column name in `tokens` and `ngrams` modes \
                    (`position` by default; forbidden in `stem` and `tfidf` modes).",
            },
            "keep_empty": {
                "type": "boolean",
                "default": false,
                "description": "Keep rows with NULL or zero tokens/n-grams as one row with NULL \
                    token and position in `tokens` and `ngrams` modes (`false` by default).",
            },
        },
    })
}

fn tokenise_text_extensions(recording: &Recording) -> Vec<&'static str> {
    let mode = arg_str(recording.arguments, "mode").unwrap_or(TOKENISE_MODES[0]);
    if mode == "stem" {
        return vec!["fts"];
    }
    let tokenizer = arg_str(recording.arguments, "tokenizer").unwrap_or(TEXT_TOKENIZERS[0]);
    let stemmer = arg_str(recording.arguments, "stemmer").unwrap_or("none");
    if tokenizer == "standard" || stemmer != "none" {
        vec!["fts"]
    } else {
        vec![]
    }
}

fn tokenise_text_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let mode = arg_str(arguments, "mode").unwrap_or(TOKENISE_MODES[0]);
    match mode {
        "stem" => {
            forbid_args(
                TOKENISE_TEXT,
                "in `stem` mode",
                arguments,
                &[
                    "tokenizer",
                    "pattern",
                    "stop_words",
                    "min_length",
                    "n",
                    "id_column",
                    "token_column",
                    "position_column",
                    "keep_empty",
                ],
            )?;
            let into = require_arg(TOKENISE_TEXT, "in `stem` mode", arguments, "into")?
                .as_str()
                .expect("admitted into");
            check_non_empty_text(TOKENISE_TEXT, "into", into)?;
            let stemmer = require_arg(TOKENISE_TEXT, "in `stem` mode", arguments, "stemmer")?
                .as_str()
                .expect("admitted stemmer");
            if stemmer == "none" {
                return Err(refused(format!(
                    "`{TOKENISE_TEXT}` in `stem` mode needs a Snowball `stemmer` other than `none`"
                )));
            }
        }
        "tokens" | "ngrams" | "tfidf" => {
            let ctx = format!("in `{mode}` mode");
            forbid_args(TOKENISE_TEXT, &ctx, arguments, &["into", "keep_source"])?;
            if mode != "ngrams" {
                forbid_args(TOKENISE_TEXT, &ctx, arguments, &["n"])?;
            }
            if mode != "tfidf" {
                forbid_args(TOKENISE_TEXT, &ctx, arguments, &["id_column"])?;
            }
            if mode == "tfidf" {
                forbid_args(
                    TOKENISE_TEXT,
                    &ctx,
                    arguments,
                    &["position_column", "keep_empty"],
                )?;
            }

            let tokenizer = arg_str(arguments, "tokenizer").unwrap_or(TEXT_TOKENIZERS[0]);
            if tokenizer == "regex" {
                let pattern = require_arg(
                    TOKENISE_TEXT,
                    "with `tokenizer: \"regex\"`",
                    arguments,
                    "pattern",
                )?
                .as_str()
                .expect("admitted pattern");
                check_non_empty_text(TOKENISE_TEXT, "pattern", pattern)?;
            } else {
                forbid_args(
                    TOKENISE_TEXT,
                    &format!("with `tokenizer: \"{tokenizer}\"`"),
                    arguments,
                    &["pattern"],
                )?;
            }

            if let Some(stop_words) = arguments
                .get("stop_words")
                .and_then(serde_json::Value::as_array)
            {
                for (idx, word) in stop_words.iter().enumerate() {
                    let word = word.as_str().expect("admitted stop_word string");
                    check_non_empty_text(TOKENISE_TEXT, &format!("stop_words[{idx}]"), word)?;
                }
            }

            let token_col = arg_str(arguments, "token_column").unwrap_or("token");
            check_non_empty_text(TOKENISE_TEXT, "token_column", token_col)?;

            if mode == "tfidf" {
                let id_col = require_arg(TOKENISE_TEXT, &ctx, arguments, "id_column")?
                    .as_str()
                    .expect("admitted id_column");
                check_non_empty_text(TOKENISE_TEXT, "id_column", id_col)?;
                if token_col.to_lowercase() == id_col.to_lowercase() {
                    return Err(refused(format!(
                        "`token_column` (`{token_col}`) of `{TOKENISE_TEXT}` in `tfidf` mode \
                         cannot match `id_column` (`{id_col}`), in any case"
                    )));
                }
                for metric in TFIDF_METRIC_COLUMNS {
                    if token_col.eq_ignore_ascii_case(metric) {
                        return Err(refused(format!(
                            "`token_column` (`{token_col}`) of `{TOKENISE_TEXT}` in `tfidf` mode \
                             clashes with the fixed metric column `{metric}`"
                        )));
                    }
                    if id_col.eq_ignore_ascii_case(metric) {
                        return Err(refused(format!(
                            "`id_column` (`{id_col}`) of `{TOKENISE_TEXT}` in `tfidf` mode \
                             clashes with the fixed metric column `{metric}`"
                        )));
                    }
                }
            } else {
                let pos_col = arg_str(arguments, "position_column").unwrap_or("position");
                check_non_empty_text(TOKENISE_TEXT, "position_column", pos_col)?;
                if token_col.to_lowercase() == pos_col.to_lowercase() {
                    return Err(refused(format!(
                        "`token_column` (`{token_col}`) and `position_column` (`{pos_col}`) of \
                         `{TOKENISE_TEXT}` must differ, in any case, as DuckDB folds identifiers"
                    )));
                }
            }
        }
        _ => unreachable!("admitted tokenise-text mode enum"),
    }
    Ok(())
}

fn preprocess_text_expr(
    source: &str,
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> String {
    let mut expr = format!("CAST({source} AS VARCHAR)");
    if arg_bool(arguments, "strip_accents", false) {
        expr = format!("strip_accents({expr})");
    }
    if arg_bool(arguments, "lowercase", true) {
        expr = format!("lower({expr})");
    }
    expr
}

fn token_list_expr(source: &str, arguments: &serde_json::Map<String, serde_json::Value>) -> String {
    let preproc = preprocess_text_expr(source, arguments);
    let tokenizer = arg_str(arguments, "tokenizer").unwrap_or(TEXT_TOKENIZERS[0]);
    let mut expr = match tokenizer {
        "standard" => format!("fts_tokenize_opensearch_standard({preproc})"),
        "whitespace" => format!("regexp_extract_all({preproc}, '\\S+')"),
        "regex" => {
            let pattern = sql_escape(arg_str(arguments, "pattern").expect("admitted pattern"));
            format!("regexp_extract_all({preproc}, '{pattern}')")
        }
        _ => unreachable!("admitted tokenizer enum"),
    };

    let lowercase = arg_bool(arguments, "lowercase", true);
    let strip_accents = arg_bool(arguments, "strip_accents", false);
    let mut predicates = Vec::new();
    if let Some(min_len) = arg_i64(arguments, "min_length") {
        predicates.push(format!("length(__t) >= {min_len}"));
    }
    if let Some(stop_words) = arguments
        .get("stop_words")
        .and_then(serde_json::Value::as_array)
    {
        let items: Vec<String> = stop_words
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(|w| format!("'{}'", sql_escape(w)))
            .collect();
        let raw_list = format!("[{}]", items.join(", "));
        let stop_list = match (lowercase, strip_accents) {
            (true, true) => {
                format!("list_transform({raw_list}, lambda __w: lower(strip_accents(__w)))")
            }
            (false, true) => format!("list_transform({raw_list}, lambda __w: strip_accents(__w))"),
            (true, false) => format!("list_transform({raw_list}, lambda __w: lower(__w))"),
            (false, false) => raw_list,
        };
        predicates.push(format!("NOT list_contains({stop_list}, __t)"));
    }
    if !predicates.is_empty() {
        expr = format!(
            "list_filter({expr}, lambda __t: {})",
            predicates.join(" AND ")
        );
    }

    let stemmer = arg_str(arguments, "stemmer").unwrap_or("none");
    if stemmer != "none" {
        expr = format!("list_transform({expr}, lambda __t: stem(__t, '{stemmer}'))");
    }

    expr
}

fn tokenise_text_sql(recording: &Recording) -> String {
    let exts = tokenise_text_extensions(recording);
    let prelude = load_extensions_sql(&exts);
    let table = quote_ident(recording.name);
    let source = recording.column("column");
    let from = from_ident(recording.on);
    let mode = arg_str(recording.arguments, "mode").unwrap_or(TOKENISE_MODES[0]);

    match mode {
        "stem" => {
            let keep_source = arg_bool(recording.arguments, "keep_source", true);
            let base = if keep_source {
                "*".to_string()
            } else {
                format!("* EXCLUDE ({source})")
            };
            let preproc = preprocess_text_expr(&source, recording.arguments);
            let stemmer = recording.text("stemmer");
            let into = recording.column("into");
            format!(
                "{prelude}BEGIN TRANSACTION;\n\
                 CREATE OR REPLACE TABLE {table} AS\n\
                 SELECT {base}, stem({preproc}, '{stemmer}') AS __arc_stem\n\
                 FROM {from};\n\
                 ALTER TABLE {table} RENAME COLUMN __arc_stem TO {into};\n\
                 COMMIT;\n"
            )
        }
        "tokens" | "ngrams" => {
            let tok_expr = token_list_expr(&source, recording.arguments);
            let token_col =
                column_ident(arg_str(recording.arguments, "token_column").unwrap_or("token"));
            let pos_col =
                column_ident(arg_str(recording.arguments, "position_column").unwrap_or("position"));
            let keep_empty = arg_bool(recording.arguments, "keep_empty", false);

            let (ctes, source_cte) = if mode == "ngrams" {
                let n = arg_i64(recording.arguments, "n").unwrap_or(2);
                (
                    format!(
                        "WITH __arc_tok AS (\n\
                             SELECT *, {tok_expr} AS __arc_raw_tokens\n\
                             FROM {from}\n\
                         ),\n\
                         __arc_ng AS (\n\
                             SELECT * EXCLUDE (__arc_raw_tokens),\n\
                                 CASE\n\
                                     WHEN __arc_raw_tokens IS NULL THEN NULL::VARCHAR[]\n\
                                     WHEN len(__arc_raw_tokens) < {n} THEN []::VARCHAR[]\n\
                                     ELSE list_transform(\n\
                                         range(1, len(__arc_raw_tokens) - {n} + 2),\n\
                                         lambda __i: array_to_string(__arc_raw_tokens[__i:__i + {n} - 1], ' ')\n\
                                     )\n\
                                 END AS __arc_tokens\n\
                             FROM __arc_tok\n\
                         )"
                    ),
                    "__arc_ng",
                )
            } else {
                (
                    format!(
                        "WITH __arc_tok AS (\n\
                             SELECT *, {tok_expr} AS __arc_tokens\n\
                             FROM {from}\n\
                         )"
                    ),
                    "__arc_tok",
                )
            };

            let working: &[&str] = if mode == "ngrams" {
                &["__arc_raw_tokens", "__arc_tokens"]
            } else {
                &["__arc_tokens"]
            };
            let guard = refuse_working_columns(TOKENISE_TEXT, &[(recording.on, working)]);

            let unnest_select = if keep_empty {
                format!(
                    "SELECT * EXCLUDE (__arc_tokens),\n\
                         unnest(CASE WHEN __arc_tokens IS NULL OR len(__arc_tokens) = 0 THEN [NULL::BIGINT] ELSE range(1, len(__arc_tokens) + 1) END) AS __arc_pos,\n\
                         unnest(CASE WHEN __arc_tokens IS NULL OR len(__arc_tokens) = 0 THEN [NULL::VARCHAR] ELSE __arc_tokens END) AS __arc_tok_val\n\
                     FROM {source_cte}"
                )
            } else {
                format!(
                    "SELECT * EXCLUDE (__arc_tokens),\n\
                         generate_subscripts(__arc_tokens, 1) AS __arc_pos,\n\
                         unnest(__arc_tokens) AS __arc_tok_val\n\
                     FROM {source_cte}\n\
                     WHERE len(__arc_tokens) > 0"
                )
            };

            format!(
                "{prelude}BEGIN TRANSACTION;\n\
                 {guard}CREATE OR REPLACE TABLE {table} AS\n\
                 {ctes}\n\
                 {unnest_select};\n\
                 ALTER TABLE {table} RENAME COLUMN __arc_pos TO {pos_col};\n\
                 ALTER TABLE {table} RENAME COLUMN __arc_tok_val TO {token_col};\n\
                 COMMIT;\n"
            )
        }
        "tfidf" => {
            let tok_expr = token_list_expr(&source, recording.arguments);
            let id_col = recording.column("id_column");
            let token_col =
                column_ident(arg_str(recording.arguments, "token_column").unwrap_or("token"));
            format!(
                "{prelude}CREATE OR REPLACE TABLE {table} AS\n\
                 WITH __arc_doc_count AS (\n\
                     SELECT count(DISTINCT {id_col}) AS __arc_n\n\
                     FROM {from}\n\
                     WHERE {id_col} IS NOT NULL\n\
                 ),\n\
                 __arc_tok AS (\n\
                     SELECT {id_col} AS __arc_doc_id,\n\
                         {tok_expr} AS __arc_tokens\n\
                     FROM {from}\n\
                     WHERE {id_col} IS NOT NULL\n\
                 ),\n\
                 __arc_unnested AS (\n\
                     SELECT __arc_doc_id,\n\
                         unnest(__arc_tokens) AS __arc_tok_val\n\
                     FROM __arc_tok\n\
                     WHERE len(__arc_tokens) > 0\n\
                 ),\n\
                 __arc_counts AS (\n\
                     SELECT __arc_doc_id,\n\
                         __arc_tok_val,\n\
                         count(*)::BIGINT AS __arc_term_count\n\
                     FROM __arc_unnested\n\
                     GROUP BY __arc_doc_id, __arc_tok_val\n\
                 ),\n\
                 __arc_metrics AS (\n\
                     SELECT c.__arc_doc_id,\n\
                         c.__arc_tok_val,\n\
                         c.__arc_term_count,\n\
                         c.__arc_term_count::DOUBLE / nullif(sum(c.__arc_term_count) OVER (PARTITION BY c.__arc_doc_id)::DOUBLE, 0) AS __arc_tf,\n\
                         count(*) OVER (PARTITION BY c.__arc_tok_val)::BIGINT AS __arc_df,\n\
                         ln(d.__arc_n::DOUBLE / nullif(count(*) OVER (PARTITION BY c.__arc_tok_val)::DOUBLE, 0)) AS __arc_idf\n\
                     FROM __arc_counts AS c\n\
                     CROSS JOIN __arc_doc_count AS d\n\
                 )\n\
                 SELECT __arc_doc_id AS {id_col},\n\
                     __arc_tok_val AS {token_col},\n\
                     __arc_term_count AS term_count,\n\
                     __arc_tf AS tf,\n\
                     __arc_df AS df,\n\
                     __arc_idf AS idf,\n\
                     __arc_tf * __arc_idf AS tfidf\n\
                 FROM __arc_metrics\n\
                 ORDER BY {id_col}, {token_col};\n"
            )
        }
        _ => unreachable!("admitted tokenise-text mode enum"),
    }
}

// ------------------------------------------------------------ parse-address

fn parse_address_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["column"],
        "properties": {
            "column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Column of one-line United States addresses to parse.",
            },
            "prefix": {
                "type": "string",
                "default": DEFAULT_ADDRESS_PREFIX,
                "description": "Text put before each new column's name, as in `address_city`. \
                    An empty string adds the columns under their bare names.",
            },
            "keep_source": {
                "type": "boolean",
                "default": true,
                "description": "Keep the source address column beside the parsed columns.",
            },
        },
    })
}

fn parse_address_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    match arg_str(arguments, "prefix") {
        Some(prefix) if !prefix.is_empty() => check_non_empty_text(PARSE_ADDRESS, "prefix", prefix),
        _ => Ok(()),
    }
}

fn parse_address_extensions(_recording: &Recording) -> Vec<&'static str> {
    vec!["us_address_standardizer"]
}

/// `addrust_parse` is never handed a NULL: given a column holding one, the extension
/// crashes the DuckDB process rather than returning an error. `coalesce` sits in the
/// function's own argument, where a `CASE` around the call would leave the guard to
/// DuckDB's evaluation order. An empty address parses to all-NULL parts, so a NULL one
/// does too.
fn parse_address_sql(recording: &Recording) -> String {
    let prelude = load_extensions_sql(&parse_address_extensions(recording));
    let table = quote_ident(recording.name);
    let source = recording.column("column");
    let from = from_ident(recording.on);
    let prefix = arg_str(recording.arguments, "prefix").unwrap_or(DEFAULT_ADDRESS_PREFIX);
    let excluded = if arg_bool(recording.arguments, "keep_source", true) {
        "__arc_address".to_string()
    } else {
        format!("__arc_address, {source}")
    };
    let guard = refuse_working_columns(PARSE_ADDRESS, &[(recording.on, &["__arc_address"])]);
    let mut parts = Vec::with_capacity(US_ADDRESS_FIELDS.len());
    let mut renames = String::new();
    for field in US_ADDRESS_FIELDS {
        parts.push(format!("    __arc_address.{field} AS __arc_{field}"));
        renames.push_str(&format!(
            "ALTER TABLE {table} RENAME COLUMN __arc_{field} TO {};\n",
            column_ident(&format!("{prefix}{field}"))
        ));
    }
    format!(
        "{prelude}BEGIN TRANSACTION;\n\
         {guard}CREATE OR REPLACE TABLE {table} AS\n\
         WITH __arc_parsed AS (\n\
             SELECT *, addrust_parse(coalesce(CAST({source} AS VARCHAR), '')) AS __arc_address\n\
             FROM {from}\n\
         )\n\
         SELECT * EXCLUDE ({excluded}),\n{}\n\
         FROM __arc_parsed;\n\
         {renames}COMMIT;\n",
        parts.join(",\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_address_never_hands_the_extension_a_null() {
        let (sql, extensions) = render_model(
            PARSE_ADDRESS,
            Some("offices"),
            serde_json::json!({ "column": "addr" }),
        )
        .unwrap();
        assert_eq!(extensions, vec!["us_address_standardizer"]);
        assert!(sql.starts_with("LOAD us_address_standardizer;\nBEGIN TRANSACTION;\n"));
        assert_eq!(sql.matches("addrust_parse(").count(), 1, "{sql}");
        assert!(
            sql.contains("addrust_parse(coalesce(CAST(addr AS VARCHAR), ''))"),
            "{sql}"
        );
        assert!(
            sql.contains("RENAME COLUMN __arc_city TO address_city;"),
            "{sql}"
        );
        assert!(sql.contains("* EXCLUDE (__arc_address),"), "{sql}");
    }

    #[test]
    fn parse_address_takes_a_prefix_an_empty_one_and_drops_its_source() {
        let (sql, _) = render_model(
            PARSE_ADDRESS,
            Some("offices"),
            serde_json::json!({ "column": "addr", "prefix": "", "keep_source": false }),
        )
        .unwrap();
        assert!(sql.contains("RENAME COLUMN __arc_city TO city;"), "{sql}");
        assert!(sql.contains("* EXCLUDE (__arc_address, addr),"), "{sql}");
        for prefix in ["  ", "a\nb"] {
            assert!(
                render_model(
                    PARSE_ADDRESS,
                    Some("offices"),
                    serde_json::json!({ "column": "addr", "prefix": prefix }),
                )
                .is_err(),
                "{prefix:?}"
            );
        }
    }

    fn args(value: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        value.as_object().cloned().expect("object arguments")
    }

    fn render_model(
        op: &str,
        on: Option<&str>,
        arguments: serde_json::Value,
    ) -> Result<(String, Vec<String>)> {
        let arguments = args(arguments);
        let reads = serde_json::Map::new();
        let model = operation_model(&OperationRequest {
            long_name: op,
            name: "step_out",
            on,
            reads: &reads,
            arguments: &arguments,
            description: None,
            stage: None,
            group: None,
            tags: &[],
            secrets: &[],
            connection: None,
        })?;
        // Strip the two header lines (`-- generated:` and `-- operation:`) so
        // assertions inspect the SQL body directly.
        let sql = model.model.lines().skip(2).collect::<Vec<_>>().join("\n") + "\n";
        Ok((sql, model.extensions))
    }

    #[test]
    fn read_columnar_extensions_and_sql_per_format() {
        let cases = [
            ("parquet", vec![], "", "read_parquet"),
            ("avro", vec!["avro"], "LOAD avro;\n", "read_avro"),
            ("orc", vec!["orc"], "LOAD orc;\n", "read_orc"),
            (
                "arrow",
                vec!["nanoarrow"],
                "LOAD nanoarrow;\n",
                "read_arrow",
            ),
            ("delta", vec!["delta"], "LOAD delta;\n", "delta_scan"),
            (
                "iceberg",
                vec!["iceberg"],
                "LOAD iceberg;\n",
                "iceberg_scan",
            ),
        ];
        for (format, expected_exts, expected_load, expected_fn) in cases {
            let (sql, extensions) = render_model(
                READ_COLUMNAR,
                None,
                serde_json::json!({ "path": "data/sample", "format": format }),
            )
            .unwrap_or_else(|e| panic!("format {format} failed: {e}"));
            let expected: Vec<String> = expected_exts.into_iter().map(str::to_string).collect();
            assert_eq!(extensions, expected, "format={format}");
            assert!(
                sql.starts_with(expected_load),
                "format={format} sql:\n{sql}"
            );
            assert!(
                sql.contains(&format!("FROM {expected_fn}('data/sample');")),
                "format={format} sql:\n{sql}"
            );
            assert!(
                !sql.contains("INSTALL"),
                "generated SQL must never emit INSTALL:\n{sql}"
            );
        }
    }

    #[test]
    fn read_columnar_renders_time_travel_and_reader_options() {
        let (delta, _) = render_model(
            READ_COLUMNAR,
            None,
            serde_json::json!({
                "path": "data/delta_tbl",
                "format": "delta",
                "filename": true,
                "hive_partitioning": false,
                "union_by_name": true,
                "file_row_number": true,
                "version": 3,
            }),
        )
        .unwrap();
        assert!(delta.contains("delta_scan('data/delta_tbl', filename = true, hive_partitioning = false, union_by_name = true, file_row_number = true, version = 3)"));

        let (delta_ts, _) = render_model(
            READ_COLUMNAR,
            None,
            serde_json::json!({
                "path": "data/delta_tbl",
                "format": "delta",
                "timestamp": "2026-01-15T12:00:00Z",
            }),
        )
        .unwrap();
        assert!(delta_ts.contains("timestamp = '2026-01-15T12:00:00Z'::TIMESTAMPTZ"));

        let (iceberg, _) = render_model(
            READ_COLUMNAR,
            None,
            serde_json::json!({
                "path": "data/iceberg_tbl",
                "format": "iceberg",
                "snapshot_id": 42,
                "allow_moved_paths": true,
            }),
        )
        .unwrap();
        assert!(iceberg.contains(
            "iceberg_scan('data/iceberg_tbl', snapshot_from_id = 42, allow_moved_paths = true)"
        ));

        let (iceberg_ts, _) = render_model(
            READ_COLUMNAR,
            None,
            serde_json::json!({
                "path": "data/iceberg_tbl",
                "format": "iceberg",
                "timestamp": "2026-01-15T12:00:00Z",
            }),
        )
        .unwrap();
        assert!(
            iceberg_ts.contains("snapshot_from_timestamp = '2026-01-15T12:00:00Z'::TIMESTAMPTZ")
        );
    }

    #[test]
    fn read_columnar_notes_distinguish_remote_tables_from_single_files() {
        let model_notes = |arguments: serde_json::Value| -> Vec<String> {
            let arguments = args(arguments);
            let reads = serde_json::Map::new();
            operation_model(&OperationRequest {
                long_name: READ_COLUMNAR,
                name: "step_out",
                on: None,
                reads: &reads,
                arguments: &arguments,
                description: None,
                stage: None,
                group: None,
                tags: &[],
                secrets: &[],
                connection: None,
            })
            .unwrap()
            .notes
        };

        for format in ["delta", "iceberg"] {
            let notes = model_notes(serde_json::json!({
                "path": "https://example.com/warehouse/tbl",
                "format": format,
            }));
            assert_eq!(notes.len(), 1, "format={format}");
            assert!(
                notes[0].contains("read live at each run")
                    && notes[0].contains("cannot be snapshotted with a single-file fetch"),
                "format={format} notes={notes:?}"
            );
            assert!(
                !notes[0].contains("http_fetch") && !notes[0].contains("opendal_fetch"),
                "format={format} notes={notes:?}"
            );

            let local_outside = model_notes(serde_json::json!({
                "path": "/tmp/warehouse/tbl",
                "format": format,
            }));
            assert_eq!(local_outside.len(), 1, "format={format}");
            assert!(
                local_outside[0].contains("outside the Protocol's folder"),
                "format={format} notes={local_outside:?}"
            );
        }

        for format in ["parquet", "avro"] {
            let notes = model_notes(serde_json::json!({
                "path": "https://example.com/data/file",
                "format": format,
            }));
            assert_eq!(notes.len(), 1, "format={format}");
            assert!(
                notes[0].contains("http_fetch"),
                "format={format} notes={notes:?}"
            );
        }
    }

    #[test]
    fn read_columnar_refuses_invalid_format_options() {
        let bad_cases = [
            serde_json::json!({ "path": "a.orc", "format": "orc", "filename": true }),
            serde_json::json!({ "path": "a.orc", "format": "orc", "hive_partitioning": true }),
            serde_json::json!({ "path": "a.orc", "format": "orc", "union_by_name": true }),
            serde_json::json!({ "path": "a.orc", "format": "orc", "file_row_number": true }),
            serde_json::json!({ "path": "a.avro", "format": "avro", "file_row_number": true }),
            serde_json::json!({ "path": "a.arrow", "format": "arrow", "file_row_number": true }),
            serde_json::json!({ "path": "ice_tbl", "format": "iceberg", "file_row_number": true }),
            serde_json::json!({ "path": "a.parquet", "format": "parquet", "version": 1 }),
            serde_json::json!({ "path": "a.avro", "format": "avro", "timestamp": "2026-01-01T00:00:00Z" }),
            serde_json::json!({ "path": "a.arrow", "format": "arrow", "snapshot_id": 1 }),
            serde_json::json!({ "path": "a.arrow", "format": "arrow", "allow_moved_paths": true }),
            serde_json::json!({ "path": "delta_tbl", "format": "delta", "snapshot_id": 1 }),
            serde_json::json!({ "path": "delta_tbl", "format": "delta", "allow_moved_paths": true }),
            serde_json::json!({ "path": "delta_tbl", "format": "delta", "version": 1, "timestamp": "2026-01-01T00:00:00Z" }),
            serde_json::json!({ "path": "ice_tbl", "format": "iceberg", "version": 1 }),
            serde_json::json!({ "path": "ice_tbl", "format": "iceberg", "snapshot_id": 1, "timestamp": "2026-01-01T00:00:00Z" }),
            serde_json::json!({ "path": "delta_tbl", "format": "delta", "timestamp": "   " }),
            serde_json::json!({ "path": "delta_tbl", "format": "delta", "timestamp": "2026-01-01\n00:00:00Z" }),
        ];
        for bad in bad_cases {
            assert!(
                render_model(READ_COLUMNAR, None, bad.clone()).is_err(),
                "expected refusal for {bad}"
            );
        }
    }

    #[test]
    fn parse_xml_renders_all_modes_with_null_guards_and_namespaces() {
        let (single, single_exts) = render_model(
            PARSE_XML,
            Some("raw"),
            serde_json::json!({
                "column": "payload",
                "xpath": "//price",
                "into": "price",
                "type": "DOUBLE",
                "namespaces": [{ "prefix": "ns", "uri": "http://example.com/ns" }],
            }),
        )
        .unwrap();
        assert_eq!(single_exts, vec!["webbed"]);
        assert!(single.starts_with("LOAD webbed;\nBEGIN TRANSACTION;\n"));
        assert!(single.contains("CASE WHEN payload IS NULL THEN NULL ELSE CAST(nullif(xml_extract_text(payload, '//price', MAP {'ns': 'http://example.com/ns'})[1], '') AS DOUBLE) END AS __arc_xml"));
        assert!(single.contains("ALTER TABLE \"step_out\" RENAME COLUMN __arc_xml TO price;"));

        let (multi, _) = render_model(
            PARSE_XML,
            Some("raw"),
            serde_json::json!({
                "column": "payload",
                "keep_source": false,
                "fields": [
                    { "name": "title", "xpath": "//title" },
                    { "name": "qty", "xpath": "//qty", "type": "INTEGER" },
                ],
            }),
        )
        .unwrap();
        assert!(multi.contains("SELECT * EXCLUDE (payload),"));
        assert!(multi.contains("__arc_xml_0"));
        assert!(multi.contains("__arc_xml_1"));
        assert!(multi.contains("RENAME COLUMN __arc_xml_0 TO title;"));
        assert!(multi.contains("RENAME COLUMN __arc_xml_1 TO qty;"));

        let (extract_all, _) = render_model(
            PARSE_XML,
            Some("raw"),
            serde_json::json!({
                "column": "payload",
                "mode": "extract_all",
                "xpath": "//tag",
                "into": "tags",
            }),
        )
        .unwrap();
        assert!(extract_all.contains(
            "CASE WHEN payload IS NULL THEN NULL ELSE xml_extract_text(payload, '//tag') END AS __arc_xml"
        ));
        assert!(extract_all.contains("ALTER TABLE \"step_out\" RENAME COLUMN __arc_xml TO tags;"));

        let (extract_elements, _) = render_model(
            PARSE_XML,
            Some("raw"),
            serde_json::json!({
                "column": "payload",
                "mode": "extract_elements",
                "xpath": "//item",
                "into": "items_xml",
                "namespaces": [{ "prefix": "ns", "uri": "http://example.com/ns" }],
            }),
        )
        .unwrap();
        assert!(extract_elements.contains(
            "CASE WHEN payload IS NULL THEN NULL ELSE nullif(xml_extract_elements_string(payload, '//item', MAP {'ns': 'http://example.com/ns'}), '') END AS __arc_xml"
        ));
        assert!(
            extract_elements
                .contains("ALTER TABLE \"step_out\" RENAME COLUMN __arc_xml TO items_xml;")
        );

        let (attributes, _) = render_model(
            PARSE_XML,
            Some("raw"),
            serde_json::json!({
                "column": "payload",
                "mode": "attributes",
                "xpath": "//item",
                "into": "attrs",
            }),
        )
        .unwrap();
        assert!(attributes.contains(
            "CASE WHEN payload IS NULL THEN NULL ELSE xml_extract_attributes(payload, '//item') END AS __arc_xml"
        ));
        assert!(attributes.contains("ALTER TABLE \"step_out\" RENAME COLUMN __arc_xml TO attrs;"));

        let (to_json, _) = render_model(
            PARSE_XML,
            Some("raw"),
            serde_json::json!({
                "column": "payload",
                "mode": "to_json",
                "into": "as_json",
            }),
        )
        .unwrap();
        assert!(to_json.contains("CASE WHEN payload IS NULL OR NOT xml_valid(payload) THEN NULL ELSE xml_to_json(payload) END AS __arc_xml"));

        let (validate, _) = render_model(
            PARSE_XML,
            Some("raw"),
            serde_json::json!({
                "column": "payload",
                "mode": "validate",
                "into": "is_valid",
            }),
        )
        .unwrap();
        assert!(validate.contains(
            "CASE WHEN payload IS NULL THEN NULL ELSE xml_valid(payload) END AS __arc_xml"
        ));
    }

    #[test]
    fn read_elements_refuses_paths_that_leave_the_row() {
        let with = |path: &str| {
            render_model(
                READ_ELEMENTS,
                None,
                serde_json::json!({
                    "path": "page.html",
                    "format": "html",
                    "rows": "//tr",
                    "fields": [{ "name": "a", "path": path }],
                }),
            )
        };
        for good in ["td[2]", ".", "a/@href", ".//span"] {
            with(good).unwrap_or_else(|e| panic!("{good}: {e}"));
        }
        for bad in ["/html/body", "//td", "../th", "td | th", " "] {
            assert!(with(bad).is_err(), "{bad}");
        }
        let html_with_namespaces = serde_json::json!({
            "path": "page.html",
            "format": "html",
            "rows": "//tr",
            "fields": [{ "name": "a", "path": "." }],
            "namespaces": [{ "prefix": "n", "uri": "urn:n" }],
        });
        assert!(render_model(READ_ELEMENTS, None, html_with_namespaces).is_err());
    }

    #[test]
    fn parse_xml_refuses_invalid_combinations() {
        let bad_cases = [
            serde_json::json!({ "column": "xml" }),
            serde_json::json!({ "column": "xml", "xpath": "//a" }),
            serde_json::json!({ "column": "xml", "into": "a" }),
            serde_json::json!({ "column": "xml", "xpath": "   ", "into": "a" }),
            serde_json::json!({ "column": "xml", "xpath": "//a", "into": "a", "fields": [{ "name": "b", "xpath": "//b" }] }),
            serde_json::json!({ "column": "xml", "type": "INTEGER", "fields": [{ "name": "b", "xpath": "//b" }] }),
            serde_json::json!({ "column": "xml", "fields": [{ "name": "Dup", "xpath": "//a" }, { "name": "dup", "xpath": "//b" }] }),
            serde_json::json!({ "column": "xml", "mode": "extract_all", "xpath": "//a", "into": "a", "type": "INTEGER" }),
            serde_json::json!({ "column": "xml", "mode": "to_json", "into": "j", "xpath": "//a" }),
            serde_json::json!({ "column": "xml", "mode": "validate", "into": "v", "namespaces": [{ "prefix": "ns", "uri": "http://example.com" }] }),
            serde_json::json!({ "column": "xml", "xpath": "//a", "into": "a", "namespaces": [{ "prefix": "ns", "uri": "http://a" }, { "prefix": "ns", "uri": "http://b" }] }),
            serde_json::json!({ "column": "xml", "xpath": "//a", "into": "a", "namespaces": [{ "prefix": "", "uri": "http://a" }] }),
        ];
        for bad in bad_cases {
            assert!(
                render_model(PARSE_XML, Some("raw"), bad.clone()).is_err(),
                "expected refusal for {bad}"
            );
        }
    }

    #[test]
    fn tokenise_text_extensions_and_lambda_sql() {
        let (std_tokens, std_exts) = render_model(
            TOKENISE_TEXT,
            Some("docs"),
            serde_json::json!({ "column": "body" }),
        )
        .unwrap();
        assert_eq!(std_exts, vec!["fts"]);
        assert!(std_tokens.starts_with("LOAD fts;\nBEGIN TRANSACTION;\n"));

        let (ws_tokens, ws_exts) = render_model(
            TOKENISE_TEXT,
            Some("docs"),
            serde_json::json!({
                "column": "body",
                "tokenizer": "whitespace",
                "min_length": 3,
                "stop_words": ["the", "and"],
            }),
        )
        .unwrap();
        assert!(ws_exts.is_empty());
        assert!(!ws_tokens.contains("LOAD "));
        assert!(ws_tokens.contains("lambda __t:"));
        assert!(ws_tokens.contains(
            "NOT list_contains(list_transform(['the', 'and'], lambda __w: lower(__w)), __t)"
        ));
        assert!(!ws_tokens.contains("->"));

        let (accented_stops, _) = render_model(
            TOKENISE_TEXT,
            Some("docs"),
            serde_json::json!({
                "column": "body",
                "tokenizer": "whitespace",
                "lowercase": true,
                "strip_accents": true,
                "stop_words": ["für", "été"],
            }),
        )
        .unwrap();
        assert!(accented_stops.contains(
            "NOT list_contains(list_transform(['für', 'été'], lambda __w: lower(strip_accents(__w))), __t)"
        ));

        let (accent_only_stops, _) = render_model(
            TOKENISE_TEXT,
            Some("docs"),
            serde_json::json!({
                "column": "body",
                "tokenizer": "whitespace",
                "lowercase": false,
                "strip_accents": true,
                "stop_words": ["Café"],
            }),
        )
        .unwrap();
        assert!(accent_only_stops.contains(
            "NOT list_contains(list_transform(['Café'], lambda __w: strip_accents(__w)), __t)"
        ));

        let (raw_stops, _) = render_model(
            TOKENISE_TEXT,
            Some("docs"),
            serde_json::json!({
                "column": "body",
                "tokenizer": "whitespace",
                "lowercase": false,
                "strip_accents": false,
                "stop_words": ["The"],
            }),
        )
        .unwrap();
        assert!(raw_stops.contains("NOT list_contains(['The'], __t)"));

        let (ws_stemmed, ws_stemmed_exts) = render_model(
            TOKENISE_TEXT,
            Some("docs"),
            serde_json::json!({
                "column": "body",
                "tokenizer": "whitespace",
                "stemmer": "english",
            }),
        )
        .unwrap();
        assert_eq!(ws_stemmed_exts, vec!["fts"]);
        assert!(ws_stemmed.contains("lambda __t: stem(__t, 'english')"));

        let (ngrams, ngrams_exts) = render_model(
            TOKENISE_TEXT,
            Some("docs"),
            serde_json::json!({
                "column": "body",
                "mode": "ngrams",
                "tokenizer": "whitespace",
                "n": 3,
                "keep_empty": true,
            }),
        )
        .unwrap();
        assert!(ngrams_exts.is_empty());
        assert!(ngrams.contains("lambda __i: array_to_string"));
        assert!(!ngrams.contains("->"));

        let (stem, stem_exts) = render_model(
            TOKENISE_TEXT,
            Some("docs"),
            serde_json::json!({
                "column": "word",
                "mode": "stem",
                "stemmer": "french",
                "into": "stemmed",
                "keep_source": false,
            }),
        )
        .unwrap();
        assert_eq!(stem_exts, vec!["fts"]);
        assert!(stem.contains(
            "SELECT * EXCLUDE (word), stem(lower(CAST(word AS VARCHAR)), 'french') AS __arc_stem"
        ));

        let (tfidf, tfidf_exts) = render_model(
            TOKENISE_TEXT,
            Some("docs"),
            serde_json::json!({
                "column": "body",
                "mode": "tfidf",
                "tokenizer": "regex",
                "pattern": "[a-z]+",
                "id_column": "doc_id",
                "token_column": "term",
            }),
        )
        .unwrap();
        assert!(tfidf_exts.is_empty());
        assert!(tfidf.contains("count(DISTINCT doc_id)"));
        assert!(tfidf.contains("WHERE doc_id IS NOT NULL"));
        assert!(tfidf.contains("ORDER BY doc_id, term;"));
    }

    #[test]
    fn tokenise_text_refuses_invalid_combinations() {
        let bad_cases = [
            serde_json::json!({ "column": "body", "tokenizer": "regex" }),
            serde_json::json!({ "column": "body", "tokenizer": "regex", "pattern": "   " }),
            serde_json::json!({ "column": "body", "tokenizer": "whitespace", "pattern": "[a-z]+" }),
            serde_json::json!({ "column": "body", "mode": "tokens", "n": 2 }),
            serde_json::json!({ "column": "body", "mode": "tokens", "id_column": "doc_id" }),
            serde_json::json!({ "column": "body", "mode": "tokens", "into": "out" }),
            serde_json::json!({ "column": "body", "mode": "tokens", "keep_source": false }),
            serde_json::json!({ "column": "body", "mode": "tokens", "token_column": "tok", "position_column": "TOK" }),
            serde_json::json!({ "column": "body", "mode": "stem", "into": "out" }),
            serde_json::json!({ "column": "body", "mode": "stem", "into": "out", "stemmer": "none" }),
            serde_json::json!({ "column": "body", "mode": "stem", "stemmer": "english" }),
            serde_json::json!({ "column": "body", "mode": "stem", "into": "out", "stemmer": "english", "tokenizer": "whitespace" }),
            serde_json::json!({ "column": "body", "mode": "tfidf" }),
            serde_json::json!({ "column": "body", "mode": "tfidf", "id_column": "doc_id", "position_column": "pos" }),
            serde_json::json!({ "column": "body", "mode": "tfidf", "id_column": "doc_id", "keep_empty": true }),
            serde_json::json!({ "column": "body", "mode": "tfidf", "id_column": "doc_id", "token_column": "DOC_ID" }),
            serde_json::json!({ "column": "body", "mode": "tfidf", "id_column": "doc_id", "token_column": "tfidf" }),
            serde_json::json!({ "column": "body", "mode": "tfidf", "id_column": "tf" }),
            serde_json::json!({ "column": "body", "stop_words": [""] }),
        ];
        for bad in bad_cases {
            assert!(
                render_model(TOKENISE_TEXT, Some("docs"), bad.clone()).is_err(),
                "expected refusal for {bad}"
            );
        }
    }
}
