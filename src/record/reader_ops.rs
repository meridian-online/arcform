//! Catalogue operations that read files DuckDB does not open by itself:
//! `read-yaml`, `read-log`, `read-ods`, `read-google-sheet`, `read-xml` and
//! `read-html-table`.
//!
//! Each reads one `path` (or a sheet's address) into the step's table and reads no
//! table. The ones over a community extension declare it, so `arc run` installs it.
//! SAS, SPSS, Stata, PDF and Windows event-log files have no permissive extension on
//! the DuckDB arc runs, so operators read those (`src/operator/`).

use super::column_ops::HEADER_DEDUPE_CTE;
use super::extension_ops::{
    arg_bool, arg_str, check_non_empty_text, check_unique_names, forbid_args,
};
use super::*;

pub(super) const READ_YAML: &str = "read-yaml";
pub(super) const READ_LOG: &str = "read-log";
pub(super) const READ_ODS: &str = "read-ods";
pub(super) const READ_GOOGLE_SHEET: &str = "read-google-sheet";
pub(super) const READ_XML: &str = "read-xml";
pub(super) const READ_HTML_TABLE: &str = "read-html-table";

const LOG_FORMATS: [&str; 2] = ["access", "syslog"];

/// A connect operation that writes the step's table and reads none.
const fn reader(
    long_name: &'static str,
    summary: &'static str,
    parameters: fn() -> serde_json::Value,
    sql: fn(&Recording) -> String,
    checks: Checks,
    notes: Notes,
) -> Operation {
    Operation {
        long_name,
        stage: Stage::Connect,
        summary,
        reads: &[],
        writes: &[STEP_TABLE],
        parameters,
        sql,
        recognised: None,
        checks: Some(checks),
        reads_checks: None,
        notes: Some(notes),
        extensions: None,
        extension_hint: None,
        preview_sql: None,
        outputs: None,
    }
}

pub(super) const READ_YAML_OP: Operation = Operation {
    extensions: Some(|_| vec!["yaml"]),
    extension_hint: Some(ExtensionHint::Fixed(&["yaml"])),
    ..reader(
        READ_YAML,
        "Reads a YAML file into a table, a row for each document or each item of a list.",
        read_yaml_parameters,
        read_yaml_sql,
        read_yaml_checks,
        read_file_notes,
    )
};

pub(super) const READ_LOG_OP: Operation = reader(
    READ_LOG,
    "Reads web-server access logs or syslog files into a table, a row for each line.",
    read_log_parameters,
    read_log_sql,
    |_| Ok(()),
    read_log_notes,
);

pub(super) const READ_ODS_OP: Operation = Operation {
    extensions: Some(|_| vec!["rusty_sheet"]),
    extension_hint: Some(ExtensionHint::Fixed(&["rusty_sheet"])),
    ..reader(
        READ_ODS,
        "Reads one sheet of an OpenDocument spreadsheet into a table.",
        read_ods_parameters,
        read_ods_sql,
        read_ods_checks,
        read_file_notes,
    )
};

pub(super) const READ_GOOGLE_SHEET_OP: Operation = Operation {
    extensions: Some(|_| vec!["httpfs"]),
    extension_hint: Some(ExtensionHint::Fixed(&["httpfs"])),
    ..reader(
        READ_GOOGLE_SHEET,
        "Reads one tab of a Google Sheet into a table from the sheet's CSV export address.",
        read_google_sheet_parameters,
        read_google_sheet_sql,
        read_google_sheet_checks,
        read_google_sheet_notes,
    )
};

pub(super) const READ_XML_OP: Operation = Operation {
    extensions: Some(|_| vec!["webbed"]),
    extension_hint: Some(ExtensionHint::Fixed(&["webbed"])),
    ..reader(
        READ_XML,
        "Reads the repeating records of an XML file into a table.",
        read_xml_parameters,
        read_xml_sql,
        read_xml_checks,
        read_file_notes,
    )
};

pub(super) const READ_HTML_TABLE_OP: Operation = Operation {
    extensions: Some(|_| vec!["webbed"]),
    extension_hint: Some(ExtensionHint::Fixed(&["webbed"])),
    ..reader(
        READ_HTML_TABLE,
        "Reads one table of an HTML page into a table, its header cells as column names.",
        read_html_table_parameters,
        read_html_table_sql,
        read_html_table_checks,
        read_file_notes,
    )
};

/// A closed parameters schema over `properties`.
fn parameters(required: &[&str], properties: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": required,
        "properties": properties,
    })
}

/// The `columns` parameter: the types of named columns, the rest detected.
fn columns_parameter(description: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "array",
        "minItems": 1,
        "description": description,
        "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["name", "type"],
            "properties": {
                "name": {
                    "type": "string",
                    "x-kind": "column",
                    "x-new": true,
                    "description": "Column name as the file gives it.",
                },
                "type": {
                    "type": "string",
                    "x-kind": "type",
                    "description": "DuckDB type to read the column as (for example `BIGINT`, \
                        `DATE` or `VARCHAR`).",
                },
            },
        },
    })
}

fn column_specs(arguments: &serde_json::Map<String, serde_json::Value>) -> Vec<(&str, &str)> {
    arguments
        .get("columns")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| Some((c.get("name")?.as_str()?, c.get("type")?.as_str()?)))
        .collect()
}

fn check_columns(
    long_name: &str,
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let names: Vec<&str> = column_specs(arguments).iter().map(|(n, _)| *n).collect();
    check_unique_names(long_name, "columns", &names)
}

/// `, columns = {'a': 'BIGINT'}`, or nothing when no column is typed.
fn columns_option(arguments: &serde_json::Map<String, serde_json::Value>) -> String {
    let specs = column_specs(arguments);
    if specs.is_empty() {
        return String::new();
    }
    let entries: Vec<String> = specs
        .iter()
        .map(|(name, ty)| format!("'{}': '{}'", sql_escape(name), sql_escape(ty)))
        .collect();
    format!(", columns = {{{}}}", entries.join(", "))
}

fn text_option(
    arguments: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    option: &str,
) -> String {
    arg_str(arguments, key).map_or(String::new(), |value| {
        format!(", {option} = '{}'", sql_escape(value))
    })
}

fn check_optional_texts(
    long_name: &str,
    arguments: &serde_json::Map<String, serde_json::Value>,
    keys: &[&str],
) -> Result<()> {
    for key in keys {
        if let Some(value) = arg_str(arguments, key) {
            check_non_empty_text(long_name, key, value)?;
        }
    }
    Ok(())
}

/// `CREATE OR REPLACE TABLE <step> AS SELECT * FROM <reader>('<path>'<options>)`.
fn reader_table_sql(recording: &Recording, extension: &str, call: &str, options: &str) -> String {
    format!(
        "{}CREATE OR REPLACE TABLE {} AS\nSELECT *\nFROM {call}('{}'{options});\n",
        load_extensions_sql(&[extension]),
        quote_ident(recording.name),
        sql_escape(recording.text("path")),
    )
}

// ------------------------------------------------------------ read-yaml

fn read_yaml_parameters() -> serde_json::Value {
    parameters(
        &["path"],
        serde_json::json!({
            "path": {
                "type": "string",
                "x-kind": "path",
                "description": "Path, glob or URL of the YAML file to read.",
            },
            "records": {
                "type": "string",
                "description": "Dotted path to the list whose items become rows (for example \
                    `spec.services`). Omitted, each document is a row, and a document that is a \
                    list gives a row for each item.",
            },
            "columns": columns_parameter(
                "Types for named columns; every other column keeps the type detected.",
            ),
        }),
    )
}

fn read_yaml_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    check_optional_texts(READ_YAML, arguments, &["records"])?;
    check_columns(READ_YAML, arguments)
}

fn read_yaml_sql(recording: &Recording) -> String {
    let options = format!(
        "{}{}",
        text_option(recording.arguments, "records", "records"),
        columns_option(recording.arguments)
    );
    reader_table_sql(recording, "yaml", "read_yaml", &options)
}

// ------------------------------------------------------------ read-log

/// The Common and Combined Log Formats: the referrer and user agent are optional.
const ACCESS_LINE: &str = r#"^(\S+) (\S+) (.+?) \[([^\]]+)\] "((?:[^"\\]|\\.)*)" (\d{3}|-) (\d+|-)(?: "((?:[^"\\]|\\.)*)" "((?:[^"\\]|\\.)*)")?\s*$"#;

/// An RFC 5424 message.
const SYSLOG_LINE: &str = r#"^<(\d{1,3})>\d{1,2} (\S+) (\S+) (\S+) (\S+) (\S+) (-|(?:\[[^\s\]"]+(?: [^="\s]+="(?:[^"\\]|\\.)*")*\])+)(?: (.*))?$"#;

/// An RFC 3164 message, with or without its priority, as syslog daemons write it to a
/// file: the time in the traditional form or, as rsyslog writes it, in ISO 8601.
const BSD_SYSLOG_LINE: &str = r"^(?:<(\d{1,3})>)?([A-Z][a-z]{2} [ \d]\d \d{2}:\d{2}:\d{2}|\d{4}-\d{2}-\d{2}T\S+) (\S+) ([^\s:\[]+)(?:\[([^\]]*)\])?: ?(.*)$";

fn read_log_parameters() -> serde_json::Value {
    parameters(
        &["path", "format"],
        serde_json::json!({
            "path": {
                "type": "string",
                "x-kind": "path",
                "description": "Path, glob or URL of the uncompressed log file to read.",
            },
            "format": {
                "type": "string",
                "enum": LOG_FORMATS,
                "description": "How a line is laid out: `access` for a web server's Common or \
                    Combined Log Format (Apache and nginx), `syslog` for RFC 5424 or the older \
                    BSD form.",
            },
            "filename": {
                "type": "boolean",
                "default": false,
                "description": "Add a `filename` column with the source file path.",
            },
        }),
    )
}

fn read_log_notes(arguments: &serde_json::Map<String, serde_json::Value>) -> Vec<String> {
    let mut notes = read_file_notes(arguments);
    notes.push(
        "A line that does not fit the format is kept, with `parsed` false and its text in `line`."
            .to_string(),
    );
    if arg_str(arguments, "format") == Some("syslog") {
        notes.push(
            "The BSD form records no year or time zone, so its `logged_at` is NULL and \
             `logged_text` holds the time as written."
                .to_string(),
        );
    }
    notes
}

fn read_log_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let path = sql_escape(recording.text("path"));
    let filename = if arg_bool(recording.arguments, "filename", false) {
        "    filename,\n"
    } else {
        ""
    };
    let (matches, columns) = match recording.text("format") {
        "access" => (
            format!(
                "        regexp_matches(line, '{ACCESS_LINE}') AS parsed,\n        \
                 regexp_extract(line, '{ACCESS_LINE}', ['host', 'ident', 'remote_user', 'at', \
                 'request', 'status', 'bytes', 'referrer', 'user_agent']) AS f"
            ),
            "    line_number,\n    \
             nullif(f.host, '') AS host,\n    \
             nullif(nullif(f.ident, ''), '-') AS ident,\n    \
             nullif(nullif(f.remote_user, ''), '-') AS remote_user,\n    \
             try_strptime(nullif(f.at, ''), '%d/%b/%Y:%H:%M:%S %z') AS requested_at,\n    \
             nullif(regexp_extract(f.request, '^(\\S+) (\\S+)(?: (\\S+))?$', 1), '') AS method,\n    \
             nullif(regexp_extract(f.request, '^(\\S+) (\\S+)(?: (\\S+))?$', 2), '') AS url,\n    \
             nullif(regexp_extract(f.request, '^(\\S+) (\\S+)(?: (\\S+))?$', 3), '') AS protocol,\n    \
             try_cast(f.status AS INTEGER) AS status,\n    \
             try_cast(f.bytes AS BIGINT) AS bytes,\n    \
             nullif(nullif(f.referrer, ''), '-') AS referrer,\n    \
             nullif(nullif(f.user_agent, ''), '-') AS user_agent,\n    \
             parsed,\n    \
             line"
                .to_string(),
        ),
        "syslog" => {
            // Each field comes from whichever of the two forms the line fits.
            let either = |field: &str| {
                format!("nullif(coalesce(nullif(n.{field}, ''), b.{field}), '')")
            };
            let named = |field: &str| format!("nullif({}, '-')", either(field));
            (
                format!(
                    "        regexp_matches(line, '{SYSLOG_LINE}') OR regexp_matches(line, \
                     '{BSD_SYSLOG_LINE}') AS parsed,\n        \
                     regexp_extract(line, '{SYSLOG_LINE}', ['priority', 'at', 'host', 'app', \
                     'process_id', 'message_id', 'structured_data', 'message']) AS n,\n        \
                     regexp_extract(line, '{BSD_SYSLOG_LINE}', ['priority', 'at', 'host', 'app', \
                     'process_id', 'message']) AS b"
                ),
                format!(
                    "    line_number,\n    \
                     try_cast({priority} AS INTEGER) // 8 AS facility,\n    \
                     try_cast({priority} AS INTEGER) % 8 AS severity,\n    \
                     try_cast({at} AS TIMESTAMPTZ) AS logged_at,\n    \
                     {at} AS logged_text,\n    \
                     {host} AS host,\n    \
                     {app} AS app,\n    \
                     {process_id} AS process_id,\n    \
                     nullif(nullif(n.message_id, ''), '-') AS message_id,\n    \
                     nullif(nullif(n.structured_data, ''), '-') AS structured_data,\n    \
                     ltrim({message}, chr(65279)) AS message,\n    \
                     parsed,\n    \
                     line",
                    priority = either("priority"),
                    at = named("at"),
                    host = named("host"),
                    app = named("app"),
                    process_id = named("process_id"),
                    message = either("message"),
                ),
            )
        }
        _ => unreachable!("admitted log format enum"),
    };
    format!(
        "CREATE OR REPLACE TABLE {table} AS\n\
         WITH files AS (\n    \
             SELECT filename, string_split(replace(content, chr(13) || chr(10), chr(10)), chr(10)) AS lines\n    \
             FROM read_text('{path}')\n\
         ),\n\
         numbered AS (\n    \
             SELECT filename, generate_subscripts(lines, 1) AS line_number, unnest(lines) AS line\n    \
             FROM files\n\
         ),\n\
         matched AS (\n    \
             SELECT\n        \
                 filename,\n        \
                 line_number,\n        \
                 line,\n\
         {matches}\n    \
             FROM numbered\n    \
             WHERE trim(line) <> ''\n\
         )\n\
         SELECT\n\
         {filename}{columns}\n\
         FROM matched\n\
         ORDER BY matched.filename, line_number;\n"
    )
}

// ------------------------------------------------------------ read-ods

fn read_ods_parameters() -> serde_json::Value {
    parameters(
        &["path"],
        serde_json::json!({
            "path": {
                "type": "string",
                "x-kind": "path",
                "description": "Path or URL of the OpenDocument spreadsheet to read.",
            },
            "sheet": {
                "type": "string",
                "description": "Name of the sheet to read. Omitted, the first sheet.",
            },
            "range": {
                "type": "string",
                "pattern": "^[A-Za-z]{0,3}[0-9]*:[A-Za-z]{0,3}[0-9]*$",
                "description": "Cells to read, as a spreadsheet writes them (for example `A2:E100`).",
            },
            "header": {
                "type": "boolean",
                "default": true,
                "description": "Whether the first row read holds the column names. When false, \
                    columns take the sheet's letters.",
            },
            "columns": columns_parameter(
                "Types for named columns; every other column keeps the type detected from its \
                 first rows. Read a code with leading zeros as `VARCHAR`.",
            ),
        }),
    )
}

fn read_ods_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    check_optional_texts(READ_ODS, arguments, &["sheet"])?;
    if let Some(range) = arg_str(arguments, "range")
        && !is_cell_range(range)
    {
        return Err(refused(format!(
            "the `range` of `{READ_ODS}` is `{range}`, which is not a range of cells such as \
             `A2:E100`"
        )));
    }
    check_columns(READ_ODS, arguments)
}

/// Whether `range` is two cells with a colon between them. Either may leave out its column
/// or its row, as in `A:E` or `A2:E`.
fn is_cell_range(range: &str) -> bool {
    let is_cell = |cell: &str| {
        let row = cell.trim_start_matches(|c: char| c.is_ascii_alphabetic());
        cell.len() - row.len() <= 3 && row.bytes().all(|b| b.is_ascii_digit())
    };
    range
        .split_once(':')
        .is_some_and(|(from, to)| range.len() > 1 && is_cell(from) && is_cell(to))
}

fn read_ods_sql(recording: &Recording) -> String {
    let arguments = recording.arguments;
    let options = format!(
        "{}{}, header = {}{}",
        text_option(arguments, "sheet", "sheet"),
        text_option(arguments, "range", "range"),
        arg_bool(arguments, "header", true),
        columns_option(arguments),
    );
    reader_table_sql(recording, "rusty_sheet", "read_sheet", &options)
}

// ------------------------------------------------------------ read-google-sheet

/// Where every Google Sheet lives, and the scope a private sheet's secret needs.
const SHEETS_ROOT: &str = "https://docs.google.com/spreadsheets/";

/// The document id and the tab id (`gid`) a `sheet` argument names: the sheet's address
/// as a browser shows it, or the id alone. `None` for anything else, so nothing but an
/// id reaches the address the step reads.
fn sheet_ids(sheet: &str) -> Option<(&str, Option<&str>)> {
    let is_id = |id: &str| {
        id.len() >= 20
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    };
    let Some(rest) = sheet.strip_prefix(SHEETS_ROOT) else {
        return is_id(sheet).then_some((sheet, None));
    };
    // A signed-in reader's address can carry an account segment: `u/0/d/<id>`.
    let rest = match rest.strip_prefix("u/") {
        Some(account) => account.split_once('/')?.1,
        None => rest,
    };
    let rest = rest.strip_prefix("d/")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (id, tail) = rest.split_at(end);
    let gid = tail
        .split(['?', '#', '&'])
        .filter_map(|part| part.strip_prefix("gid="))
        .find(|gid| !gid.is_empty() && gid.bytes().all(|b| b.is_ascii_digit()));
    is_id(id).then_some((id, gid))
}

fn read_google_sheet_parameters() -> serde_json::Value {
    parameters(
        &["sheet"],
        serde_json::json!({
            "sheet": {
                "type": "string",
                "description": "The sheet's address as a browser shows it, or the document id \
                    in it.",
            },
            "gid": {
                "type": "integer",
                "minimum": 0,
                "maximum": i64::MAX,
                "description": "The tab to read: the number after `gid=` in the address when \
                    the tab is open. Omitted, the tab the address names, or else the first.",
            },
            "header": {
                "type": "boolean",
                "default": true,
                "description": "Whether the first row holds the column names.",
            },
            "all_varchar": {
                "type": "boolean",
                "default": false,
                "description": "Read every column as text rather than detecting its type.",
            },
        }),
    )
}

fn read_google_sheet_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let sheet = arg_str(arguments, "sheet").unwrap_or_default();
    if sheet_ids(sheet).is_none() {
        return Err(refused(format!(
            "the `sheet` of `{READ_GOOGLE_SHEET}` is neither a Google Sheets address \
             ({SHEETS_ROOT}d/<id>/…) nor a document id"
        )));
    }
    Ok(())
}

fn read_google_sheet_notes(_: &serde_json::Map<String, serde_json::Value>) -> Vec<String> {
    vec![
        "The sheet is read live at each run and no copy is kept.".to_string(),
        format!(
            "A sheet that is not shared by link needs a credential: declare a top-level secret of \
             `type: bearer` with `scope: {SHEETS_ROOT}` and `env: {{ token: <VARIABLE> }}` holding \
             a Google OAuth access token, and name it under the step's `secrets:`."
        ),
    ]
}

fn read_google_sheet_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let (id, address_gid) =
        sheet_ids(recording.text("sheet")).expect("admitted Google Sheets address");
    let gid = recording
        .arguments
        .get("gid")
        .and_then(serde_json::Value::as_i64)
        .map(|gid| gid.to_string())
        .or_else(|| address_gid.map(str::to_string));
    // With no `gid` Google exports the first tab, whose own id need not be 0.
    let gid = gid.map_or(String::new(), |gid| format!("&gid={gid}"));
    let url = format!("{SHEETS_ROOT}d/{id}/export?format=csv{gid}");
    let header = arg_bool(recording.arguments, "header", true);
    let all_varchar = if arg_bool(recording.arguments, "all_varchar", false) {
        ", all_varchar = true"
    } else {
        ""
    };
    // Google answers a request it will not serve with its sign-in page and status 200,
    // which `read_csv` would load as a table.
    format!(
        "{}SELECT CASE WHEN bool_or(regexp_matches(content, '^\\s*<(!doctype|html)', 'i'))\n    \
         THEN error('{READ_GOOGLE_SHEET}: Google returned a web page, not the sheet. Share the sheet by link, or give the step a secret that can read it.') END AS sheet_is_readable\n\
         FROM read_text('{url}');\n\
         CREATE OR REPLACE TABLE {table} AS\n\
         SELECT *\n\
         FROM read_csv('{url}', header = {header}{all_varchar});\n",
        load_extensions_sql(&["httpfs"]),
    )
}

// ------------------------------------------------------------ read-xml

fn read_xml_parameters() -> serde_json::Value {
    parameters(
        &["path"],
        serde_json::json!({
            "path": {
                "type": "string",
                "x-kind": "path",
                "description": "Path, glob or URL of the XML file to read.",
            },
            "record": {
                "type": "string",
                "description": "Name of the element that repeats, each of which becomes a row \
                    (for example `book`), or a path of names to it. Omitted, each child of the \
                    root element is a row. An XPath, a name with a prefix (`gml:member`) or a \
                    name with a dot (`a.b` or `//a.b`) works on files up to 16 MiB; give a \
                    dotted name's path from the root (`/root/a.b`) to read a larger one.",
            },
            "columns": columns_parameter(
                "The columns to read, each a child element or attribute of the record, with its \
                 type. Omitted, every file is read through once to find them all, and each is \
                 read as text unless its type is plain.",
            ),
            "all_varchar": {
                "type": "boolean",
                "default": false,
                "description": "Read every column as text (refused alongside `columns`).",
            },
            "filename": {
                "type": "boolean",
                "default": false,
                "description": "Add a `filename` column with the source file path.",
            },
        }),
    )
}

fn read_xml_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    check_optional_texts(READ_XML, arguments, &["record"])?;
    if arguments.contains_key("columns") {
        forbid_args(READ_XML, "with `columns`", arguments, &["all_varchar"])?;
    }
    check_columns(READ_XML, arguments)
}

/// How `webbed` finds the columns: from every record of every file. By default it reads
/// the first records of a file over 16 MiB and the first eight files of a glob, and drops
/// a field that first appears later without an error.
///
/// `sax` streams the file, and refuses a record given as an XPath. `dom` takes one, holds
/// the file in memory, and fails on a file over the limit.
fn xml_inference_options(record: Option<&str>) -> &'static str {
    if record.is_none_or(is_element_path) {
        ", inference_mode = 'sax', sample_files = -1"
    } else {
        ", inference_mode = 'dom', sample_files = -1"
    }
}

/// Whether `record` is an element's name or a path of names (`book`, `//book`,
/// `/catalogue/book`), which `webbed` can stream. Anything else counts as an XPath, as
/// `webbed` counts a name with a prefix, and `a.b` or `//a.b`, though not `/root/a.b`.
fn is_element_path(record: &str) -> bool {
    let (from_top, names) = match record.strip_prefix("//") {
        Some(names) => (false, names),
        None => match record
            .strip_prefix("./")
            .or_else(|| record.strip_prefix('/'))
        {
            Some(names) => (true, names),
            None => (false, record),
        },
    };
    let dots = from_top || names.contains('/');
    names.split('/').all(|name| {
        name.starts_with(|c: char| c.is_alphabetic() || c == '_')
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '-' || (dots && c == '.'))
    })
}

fn read_xml_sql(recording: &Recording) -> String {
    let arguments = recording.arguments;
    let mut options = text_option(arguments, "record", "record_element");
    options.push_str(&columns_option(arguments));
    if !arguments.contains_key("columns") {
        options.push_str(xml_inference_options(arg_str(arguments, "record")));
    }
    for flag in ["all_varchar", "filename"] {
        if arg_bool(arguments, flag, false) {
            options.push_str(&format!(", {flag} = true"));
        }
    }
    reader_table_sql(recording, "webbed", "read_xml", &options)
}

// ------------------------------------------------------------ read-html-table

fn read_html_table_parameters() -> serde_json::Value {
    parameters(
        &["path"],
        serde_json::json!({
            "path": {
                "type": "string",
                "x-kind": "path",
                "description": "Path or URL of the HTML page to read.",
            },
            "table_number": {
                "type": "integer",
                "minimum": 1,
                "maximum": 1_000_000,
                "default": 1,
                "description": "Which of the page's tables to read, counting from 1 in the \
                    order they open and passing over any with no cells.",
            },
            "header_row": {
                "type": "boolean",
                "default": false,
                "description": "Take the first row as the column names, for a table that does \
                    not mark its header cells with `<th>`.",
            },
        }),
    )
}

fn read_html_table_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    check_non_empty_text(
        READ_HTML_TABLE,
        "path",
        arg_str(arguments, "path").unwrap_or_default(),
    )
}

fn read_html_table_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let path = sql_escape(recording.text("path"));
    let number = recording
        .arguments
        .get("table_number")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(1);
    let index = number - 1;
    let (headers, body) = if arg_bool(recording.arguments, "header_row", false) {
        ("t.table_data[1]", "t.table_data[2:]")
    } else {
        ("t.headers", "t.table_data")
    };
    // The table's columns are known only once the page is read, so the cells go into a
    // variable and `from_json` takes the table's shape from it. The page is read once.
    format!(
        "{}SET VARIABLE __arc_html = (\n    \
             WITH RECURSIVE pages AS MATERIALIZED (SELECT content FROM read_text('{path}')),\n    \
             picked AS (\n        \
                 SELECT coalesce({headers}, []) AS headers, {body} AS body\n        \
                 FROM (SELECT unnest(html_extract_tables_json(content)) AS t FROM pages)\n        \
                 WHERE t.table_index = {index}\n    \
             ),\n    \
             __arc_named AS (\n        \
                 SELECT i AS column_index, headers[i] AS column_name, coalesce(nullif(trim(headers[i]), ''), 'column_' || i) AS base_name\n        \
                 FROM (\n            \
                     SELECT headers, unnest(generate_series(1, greatest(len(headers), coalesce(list_max([len(r) FOR r IN body]), 0)))) AS i\n            \
                     FROM picked WHERE (SELECT count(*) FROM pages) = 1\n        \
                 )\n    \
             ),\n    \
             {HEADER_DEDUPE_CTE}\n    \
             SELECT CASE\n        \
                 WHEN (SELECT count(*) FROM pages) > 1 THEN error('{READ_HTML_TABLE}: `path` names more than one page')\n        \
                 WHEN NOT EXISTS (FROM pages) THEN error('{READ_HTML_TABLE}: `path` names no page')\n        \
                 WHEN NOT EXISTS (FROM picked) THEN error('{READ_HTML_TABLE}: the page has no table {number}')\n        \
                 WHEN NOT EXISTS (FROM __arc_named) THEN error('{READ_HTML_TABLE}: table {number} of the page has no row to read, only headings if any')\n        \
                 ELSE {{'names': (SELECT list(final_name ORDER BY column_index) FROM __arc_deduped), 'body': (SELECT any_value(body) FROM picked)}} END\n\
         );\n\
         CREATE OR REPLACE TABLE {table} AS\n\
         SELECT unnest(from_json(\n    \
             to_json(map_from_entries([{{'k': n, 'v': nullif(trim(r[i]), '')}} FOR n, i IN getvariable('__arc_html').names])),\n    \
             to_json(map_from_entries([{{'k': n, 'v': 'VARCHAR'}} FOR n IN getvariable('__arc_html').names]))::VARCHAR\n\
         ))\n\
         FROM (SELECT unnest(getvariable('__arc_html').body) AS r);\n\
         RESET VARIABLE __arc_html;\n",
        load_extensions_sql(&["webbed"]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_record_named_by_a_path_of_names_is_streamed() {
        for record in [
            "book",
            "//book",
            "/catalogue/book",
            "./book",
            "a/b-c_d",
            "/a.b",
            "a/b.c",
            "//a/b.c",
            "\u{e9}l\u{e9}ment",
        ] {
            assert!(is_element_path(record), "{record}");
        }
        for record in [
            "",
            "/",
            "a//b",
            "a/",
            "//book[@id]",
            "a:book",
            "*",
            "a/text()",
            "/catalogue/a:book",
            "a.b",
            "//a.b",
        ] {
            assert!(!is_element_path(record), "{record}");
        }
    }

    #[test]
    fn a_range_of_cells_may_leave_out_a_row_or_a_column() {
        for range in ["A2:E100", "A:E", "A2:E", "2:9", "a1:xfd9"] {
            assert!(is_cell_range(range), "{range}");
        }
        for range in ["", ":", "A2", "all of it", "A2:E1:F9", "ABCD1:E9", "A1B:C2"] {
            assert!(!is_cell_range(range), "{range}");
        }
    }

    #[test]
    fn a_sheet_is_named_by_its_address_or_its_id() {
        const ID: &str = "1BxiMVs0XRA5nFMdKvBdBZjgmUUqptlbs74OgvE2upms";
        for (given, want) in [
            (ID.to_string(), Some((ID, None))),
            (
                format!("{SHEETS_ROOT}d/{ID}/edit#gid=42"),
                Some((ID, Some("42"))),
            ),
            (
                format!("{SHEETS_ROOT}d/{ID}/edit?gid=7#gid=7"),
                Some((ID, Some("7"))),
            ),
            (
                format!("{SHEETS_ROOT}d/{ID}/edit?usp=sharing"),
                Some((ID, None)),
            ),
            (format!("{SHEETS_ROOT}u/1/d/{ID}"), Some((ID, None))),
            (format!("{SHEETS_ROOT}d/{ID}'; DROP TABLE x"), None),
            (format!("https://example.com/spreadsheets/d/{ID}"), None),
            ("Budget 2026".to_string(), None),
            (String::new(), None),
        ] {
            assert_eq!(sheet_ids(&given), want, "{given}");
        }
    }
}
