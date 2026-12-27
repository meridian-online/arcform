//! File-writing SQL catalogue operations for the formats an extension writes:
//! `write-xlsx`, `write-xml`, `write-html-table`, `write-feed` and `write-map`.
//!
//! Each keeps the contract of `sink_ops`: one `COPY … TO` the destination `path`
//! names, that destination declared as a typed output, and a read-only preview.
//! `webbed` has no `COPY` writer, so the three text formats build their lines in a
//! query and write it with DuckDB's CSV writer, every separator and quote turned off.
//! That query is their preview, so what is previewed is the text itself.

use super::extension_ops::{arg_bool, arg_str, check_non_empty_text, forbid_args, require_arg};
use super::sink_ops::{
    Arguments, WRITTEN_TABLE, check_local_folder, copy_sql, copy_table_sql, data_ending,
    file_output, output_of, output_path_property, preview_table,
};
use super::*;

pub(super) const WRITE_XLSX: &str = "write-xlsx";
pub(super) const WRITE_XML: &str = "write-xml";
pub(super) const WRITE_HTML_TABLE: &str = "write-html-table";
pub(super) const WRITE_FEED: &str = "write-feed";
pub(super) const WRITE_MAP: &str = "write-map";

const FEED_FORMATS: [&str; 2] = ["rss", "atom"];
const GEOMETRY_TYPES: [&str; 6] = [
    "POINT",
    "LINESTRING",
    "POLYGON",
    "MULTIPOINT",
    "MULTILINESTRING",
    "MULTIPOLYGON",
];

/// The endings `write-map` picks a format from, as its description and its refusal
/// list them.
const MAP_ENDINGS: &str = "`.geojson` (GeoJSON), `.geojsonl` (one GeoJSON feature per line), \
     `.gpkg` (GeoPackage), `.shp` (Shapefile), `.fgb` (FlatGeobuf), `.gml` (GML), `.kml` (KML) \
     and `.gdb` (Esri file geodatabase, a folder)";

pub(super) const WRITE_XLSX_OP: Operation = Operation {
    long_name: WRITE_XLSX,
    stage: Stage::Publish,
    summary: "Writes a table to one sheet of a new Excel workbook.",
    reads: &[WRITTEN_TABLE],
    writes: &[STEP_FILE],
    parameters: write_xlsx_parameters,
    sql: write_xlsx_sql,
    recognised: None,
    checks: Some(write_xlsx_checks),
    reads_checks: None,
    notes: Some(sink_path_notes),
    extensions: Some(excel_extension),
    extension_hint: Some(ExtensionHint::Fixed(&["excel"])),
    preview_sql: Some(preview_table),
    outputs: Some(file_output),
};

pub(super) const WRITE_XML_OP: Operation = Operation {
    long_name: WRITE_XML,
    stage: Stage::Publish,
    summary: "Writes a table to an XML file, one element per row, with structs and lists as nested elements.",
    reads: &[WRITTEN_TABLE],
    writes: &[STEP_FILE],
    parameters: write_xml_parameters,
    // `to_xml` is given the whole row as `__arc_row`, which a column of that name would
    // stand in for.
    sql: |recording| {
        refuse_working_columns(WRITE_XML, &[(recording.on, &["__arc_row"])])
            + &write_text_sql(recording, xml_lines)
    },
    recognised: None,
    checks: Some(write_xml_checks),
    reads_checks: None,
    notes: Some(sink_path_notes),
    extensions: Some(webbed_extension),
    extension_hint: Some(ExtensionHint::Fixed(&["webbed"])),
    preview_sql: Some(xml_lines),
    outputs: Some(file_output),
};

pub(super) const WRITE_HTML_TABLE_OP: Operation = Operation {
    long_name: WRITE_HTML_TABLE,
    stage: Stage::Publish,
    summary: "Writes a table as an HTML table, in a web page of its own or as a fragment to paste into one.",
    reads: &[WRITTEN_TABLE],
    writes: &[STEP_FILE],
    parameters: write_html_table_parameters,
    sql: |recording| write_text_sql(recording, html_lines),
    recognised: None,
    checks: Some(write_html_table_checks),
    reads_checks: None,
    notes: Some(sink_path_notes),
    extensions: Some(webbed_extension),
    extension_hint: Some(ExtensionHint::Fixed(&["webbed"])),
    preview_sql: Some(html_lines),
    outputs: Some(file_output),
};

pub(super) const WRITE_FEED_OP: Operation = Operation {
    long_name: WRITE_FEED,
    stage: Stage::Publish,
    summary: "Writes a table as an RSS or Atom feed, one item per row in the table's order.",
    reads: &[WRITTEN_TABLE],
    writes: &[STEP_FILE],
    parameters: write_feed_parameters,
    sql: |recording| write_text_sql(recording, feed_lines),
    recognised: None,
    checks: Some(write_feed_checks),
    reads_checks: None,
    notes: Some(sink_path_notes),
    extensions: Some(webbed_extension),
    extension_hint: Some(ExtensionHint::Fixed(&["webbed"])),
    preview_sql: Some(feed_lines),
    outputs: Some(file_output),
};

pub(super) const WRITE_MAP_OP: Operation = Operation {
    long_name: WRITE_MAP,
    stage: Stage::Publish,
    summary: "Writes a table with a geometry column to a map file, such as GeoJSON, GeoPackage or Shapefile.",
    reads: &[WRITTEN_TABLE],
    writes: &[STEP_OUTPUT],
    parameters: write_map_parameters,
    sql: write_map_sql,
    recognised: None,
    checks: Some(write_map_checks),
    reads_checks: None,
    notes: Some(write_map_notes),
    extensions: Some(spatial_extension),
    extension_hint: Some(ExtensionHint::Fixed(&["spatial"])),
    preview_sql: Some(preview_table),
    outputs: Some(write_map_output),
};

fn excel_extension(_: &Recording) -> Vec<&'static str> {
    vec!["excel"]
}

fn webbed_extension(_: &Recording) -> Vec<&'static str> {
    vec!["webbed"]
}

fn spatial_extension(_: &Recording) -> Vec<&'static str> {
    vec!["spatial"]
}

// ------------------------------------------------------------ text formats

/// Write the lines `lines` gives, as they are.
fn write_text_sql(recording: &Recording, lines: fn(&Recording) -> String) -> String {
    let options = [
        "FORMAT csv",
        "HEADER false",
        "DELIMITER ''",
        "QUOTE ''",
        "ESCAPE ''",
        "COMPRESSION 'none'",
    ]
    .map(String::from);
    format!(
        "{}{}",
        load_extensions_sql(&webbed_extension(recording)),
        copy_sql(&format!("(\n{}\n)", lines(recording)), recording, &options)
    )
}

/// `SELECT … AS line` of `head`, then a line for each row of the table, then `foot`.
fn framed_lines(head: &str, rows: &str, foot: &str) -> String {
    format!(
        "SELECT {head} AS line\nUNION ALL\n{rows}\nUNION ALL\nSELECT '{}'",
        sql_escape(foot)
    )
}

/// `text` as a SQL string literal holding it escaped for XML and HTML text.
fn escaped_literal(text: &str) -> String {
    let escaped = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    format!("'{}'", sql_escape(&escaped))
}

/// `value` as text escaped for XML and HTML. Neither can hold a control character
/// even escaped, so each becomes U+FFFD, as `webbed`'s own XML writer makes it.
fn escaped_sql(value: &str) -> String {
    format!(
        "html_escape(regexp_replace(CAST({value} AS VARCHAR), \
         '[\\x00-\\x08\\x0B\\x0C\\x0E-\\x1F]', chr(65533), 'g'))"
    )
}

fn local_or_url(what: &str) -> serde_json::Value {
    output_path_property(&format!("{what} to write, or its URL."))
}

// ------------------------------------------------------------ write-xlsx

fn write_xlsx_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["path"],
        "properties": {
            "path": output_path_property(
                "Local workbook to write, ending in `.xlsx`. One already there is replaced, \
                 every sheet of it. Excel keeps 15 digits of a number, so cast a longer \
                 identifier to text first."
            ),
            "sheet": {
                "type": "string",
                "default": "Sheet1",
                "description": "Name of the sheet, up to 31 characters and none of `[ ] : * ? / \\`.",
            },
            "header": {
                "type": "boolean",
                "default": true,
                "description": "Whether the first row holds the column names.",
            },
        },
    })
}

fn write_xlsx_checks(arguments: &Arguments) -> Result<()> {
    let path = arg_str(arguments, "path").unwrap_or_default();
    if data_ending(path) != ("xlsx".to_string(), None) {
        return Err(refused(format!(
            "`{WRITE_XLSX}` writes an Excel workbook, and `{path}` does not end in `.xlsx`"
        )));
    }
    if crate::asset_kind::is_remote(path) {
        return Err(refused(format!(
            "`{WRITE_XLSX}` writes a local file, not the URL `{path}`"
        )));
    }
    let Some(sheet) = arg_str(arguments, "sheet") else {
        return Ok(());
    };
    check_non_empty_text(WRITE_XLSX, "sheet", sheet)?;
    // Excel's own rules, which DuckDB's writer does not hold a name to: Excel calls a
    // workbook that breaks one damaged.
    if sheet.encode_utf16().count() > 31
        || sheet.contains(['[', ']', ':', '*', '?', '/', '\\'])
        || sheet.starts_with('\'')
        || sheet.ends_with('\'')
        || sheet.eq_ignore_ascii_case("history")
    {
        return Err(refused(format!(
            "Excel does not take `{sheet}` as a sheet name: it must be 31 characters or fewer, \
             hold none of `[ ] : * ? / \\`, neither start nor end with `'`, and not be `History`"
        )));
    }
    Ok(())
}

fn write_xlsx_sql(recording: &Recording) -> String {
    let arguments = recording.arguments;
    let options = [
        "FORMAT xlsx".to_string(),
        format!("HEADER {}", arg_bool(arguments, "header", true)),
        format!(
            "SHEET '{}'",
            sql_escape(arg_str(arguments, "sheet").unwrap_or("Sheet1"))
        ),
    ];
    format!(
        "{}{}",
        load_extensions_sql(&excel_extension(recording)),
        copy_table_sql(recording, &options)
    )
}

// ------------------------------------------------------------ write-xml

fn write_xml_parameters() -> serde_json::Value {
    let element = |what: &str, default: &str| {
        serde_json::json!({
            "type": "string",
            "default": default,
            "description": format!(
                "Name of the element {what}: letters, digits, `_`, `-` and `.`, starting with a \
                 letter or `_`."
            ),
        })
    };
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["path"],
        "properties": {
            "path": output_path_property(
                "XML file to write, or its URL. Each column becomes an element of its own name, \
                 so the step fails on a column whose name XML does not allow, such as one with a \
                 space. A missing value is an empty element."
            ),
            "root": element("around every row", "rows"),
            "row": element("for each row", "row"),
        },
    })
}

fn write_xml_checks(arguments: &Arguments) -> Result<()> {
    for key in ["root", "row"] {
        let Some(name) = arg_str(arguments, key) else {
            continue;
        };
        let starts = |c: char| c.is_ascii_alphabetic() || c == '_';
        if !name.starts_with(starts)
            || !name
                .chars()
                .all(|c| starts(c) || c.is_ascii_digit() || matches!(c, '-' | '.'))
            || name.to_ascii_lowercase().starts_with("xml")
        {
            return Err(refused(format!(
                "the `{key}` of `{WRITE_XML}`, `{name}`, is not an element name: use letters, \
                 digits, `_`, `-` and `.`, start with a letter or `_`, and do not start with `xml`"
            )));
        }
    }
    Ok(())
}

fn xml_lines(recording: &Recording) -> String {
    let root = arg_str(recording.arguments, "root").unwrap_or("rows");
    let row = arg_str(recording.arguments, "row").unwrap_or("row");
    // `to_xml` gives a document for each row, its declaration first and a newline last.
    framed_lines(
        &format!("concat('<?xml version=\"1.0\" encoding=\"UTF-8\"?>', chr(10), '<{root}>')"),
        &format!(
            "SELECT rtrim(regexp_replace(CAST(to_xml(__arc_row, '{row}') AS VARCHAR), \
             '^<\\?xml[^>]*\\?>\\s*', ''), chr(10))\nFROM {} AS __arc_row",
            from_ident(recording.on)
        ),
        &format!("</{root}>"),
    )
}

// ------------------------------------------------------------ write-html-table

fn write_html_table_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["path"],
        "properties": {
            "path": local_or_url("HTML file"),
            "title": {
                "type": "string",
                "description": "Caption above the table, and the page's title. Omit for no \
                    caption, and the table's name as the page's title.",
            },
            "page": {
                "type": "boolean",
                "default": true,
                "description": "Whether to write a whole web page; `false` writes the `<table>` \
                    element alone.",
            },
        },
    })
}

fn write_html_table_checks(arguments: &Arguments) -> Result<()> {
    match arg_str(arguments, "title") {
        Some(title) => check_non_empty_text(WRITE_HTML_TABLE, "title", title),
        None => Ok(()),
    }
}

fn html_lines(recording: &Recording) -> String {
    let table = from_ident(recording.on);
    let title = arg_str(recording.arguments, "title");
    let page = arg_bool(recording.arguments, "page", true);
    let mut head = vec![];
    if page {
        head.push(format!(
            "'<!DOCTYPE html>', chr(10), '<html><head><meta charset=\"utf-8\"><title>', {}, \
             '</title></head><body>', chr(10)",
            escaped_literal(title.unwrap_or(recording.on))
        ));
    }
    head.push("'<table>'".to_string());
    if let Some(title) = title {
        head.push(format!(
            "'<caption>', {}, '</caption>'",
            escaped_literal(title)
        ));
    }
    head.push(format!(
        "'<thead><tr>', (SELECT string_agg(concat('<th>', {}, '</th>'), '') \
         FROM (DESCRIBE {table})), '</tr></thead><tbody>'",
        escaped_sql("column_name")
    ));
    framed_lines(
        &format!("concat({})", head.join(", ")),
        &format!(
            "SELECT concat('<tr>', array_to_string(list_transform(list_value(*COLUMNS(*)), \
             lambda v: concat('<td>', {}, '</td>')), ''), '</tr>')\n\
             FROM (SELECT CAST(COLUMNS(*) AS VARCHAR) FROM {table})",
            escaped_sql("v")
        ),
        if page {
            "</tbody></table></body></html>"
        } else {
            "</tbody></table>"
        },
    )
}

// ------------------------------------------------------------ write-feed

fn write_feed_parameters() -> serde_json::Value {
    let column = |description: &str| {
        serde_json::json!({
            "type": "string",
            "x-kind": "column",
            "x-of": ["table"],
            "description": description,
        })
    };
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["path", "title", "link", "item_title"],
        "properties": {
            "path": local_or_url("Feed file"),
            "format": {
                "type": "string",
                "enum": FEED_FORMATS,
                "default": FEED_FORMATS[0],
                "description": "`rss` writes RSS 2.0. `atom` writes Atom, which also needs \
                    `author`, `item_date`, and `item_link` or `item_id`.",
            },
            "title": { "type": "string", "description": "The feed's title." },
            "link": {
                "type": "string",
                "description": "Web address of the page the feed is about, starting `http://` or \
                    `https://`.",
            },
            "description": {
                "type": "string",
                "description": "A sentence on what the feed holds. Omit to use the title.",
            },
            "author": {
                "type": "string",
                "description": "Who writes the feed (`atom` only).",
            },
            "item_title": column("Column holding each item's title."),
            "item_link": column("Column holding each item's web address."),
            "item_description": column("Column holding each item's text."),
            "item_date": column(
                "Date or timestamp column saying when each item was published. A timestamp \
                 without a time zone is read as UTC."
            ),
            "item_id": column(
                "Column whose value stays with an item for good, so a reader app does not show it \
                 twice. An Atom item's must be a web address or another URI. Omit to use the link."
            ),
        },
    })
}

fn is_atom(arguments: &Arguments) -> bool {
    arg_str(arguments, "format") == Some("atom")
}

fn write_feed_checks(arguments: &Arguments) -> Result<()> {
    for key in ["title", "link", "description", "author"] {
        if let Some(text) = arg_str(arguments, key) {
            check_non_empty_text(WRITE_FEED, key, text)?;
        }
    }
    let link = arg_str(arguments, "link").unwrap_or_default();
    if !["http://", "https://"].iter().any(|s| link.starts_with(s)) {
        return Err(refused(format!(
            "the `link` of `{WRITE_FEED}` must start with `http://` or `https://`, not `{link}`"
        )));
    }
    if !is_atom(arguments) {
        return forbid_args(WRITE_FEED, "with `format: \"rss\"`", arguments, &["author"]);
    }
    let context = "with `format: \"atom\"`";
    require_arg(WRITE_FEED, context, arguments, "author")?;
    require_arg(WRITE_FEED, context, arguments, "item_date")?;
    if arg_str(arguments, "item_id").is_none() {
        require_arg(WRITE_FEED, context, arguments, "item_link")?;
    }
    Ok(())
}

/// An element holding `column`'s value, `NULL` (so left out by `concat`) where it is
/// missing.
fn element_sql(open: &str, column: &str, close: &str) -> String {
    format!(
        "'{open}' || {} || '{close}'",
        escaped_sql(&column_ident(column))
    )
}

/// `moment` in UTC, laid out by the `strftime` format `layout`. `epoch_us` reads a
/// date, a timestamp and a timestamp with a time zone alike, whatever the session's
/// time zone.
fn utc_sql(moment: &str, layout: &str) -> String {
    format!("strftime(make_timestamp(epoch_us({moment})), '{layout}')")
}

const ATOM_DATE: &str = "%Y-%m-%dT%H:%M:%SZ";

fn feed_lines(recording: &Recording) -> String {
    let arguments = recording.arguments;
    let table = from_ident(recording.on);
    let text = |key: &str| arg_str(arguments, key);
    let title = text("title").expect("admitted title");
    let link = escaped_literal(text("link").expect("admitted link"));
    let description = escaped_literal(text("description").unwrap_or(title));
    let title = escaped_literal(title);
    let item_title = text("item_title").expect("admitted item title");
    let mut item: Vec<String> = Vec::new();

    if !is_atom(arguments) {
        item.push("'<item>'".to_string());
        item.push(element_sql("<title>", item_title, "</title>"));
        if let Some(column) = text("item_link") {
            item.push(element_sql("<link>", column, "</link>"));
        }
        if let Some(column) = text("item_description") {
            item.push(element_sql("<description>", column, "</description>"));
        }
        if let Some(column) = text("item_id") {
            item.push(element_sql(
                "<guid isPermaLink=\"false\">",
                column,
                "</guid>",
            ));
        }
        if let Some(column) = text("item_date") {
            item.push(format!(
                "'<pubDate>' || {} || '</pubDate>'",
                utc_sql(&column_ident(column), "%a, %d %b %Y %H:%M:%S +0000")
            ));
        }
        item.push("'</item>'".to_string());
        return framed_lines(
            &format!(
                "concat('<?xml version=\"1.0\" encoding=\"UTF-8\"?>', chr(10), \
                 '<rss version=\"2.0\"><channel>', chr(10), '<title>', {title}, '</title><link>', \
                 {link}, '</link><description>', {description}, '</description>')"
            ),
            &format!("SELECT concat({})\nFROM {table}", item.join(", ")),
            "</channel></rss>",
        );
    }

    let date = column_ident(text("item_date").expect("admitted item date"));
    let id = text("item_id")
        .or(text("item_link"))
        .expect("admitted item id");
    // Atom requires these of every entry, and a reader rejects a feed without them.
    let required = |value: String, column: &str| {
        format!(
            "coalesce({value}, error('{WRITE_FEED}: an Atom item has no value in the column \"{}\"'))",
            sql_escape(column)
        )
    };
    item.push("'<entry><title>'".to_string());
    item.push(escaped_sql(&column_ident(item_title)));
    item.push("'</title><id>'".to_string());
    item.push(required(escaped_sql(&column_ident(id)), id));
    item.push("'</id>'".to_string());
    if let Some(column) = text("item_link") {
        item.push(element_sql("<link href=\"", column, "\"/>"));
    }
    item.push("'<updated>'".to_string());
    item.push(required(
        utc_sql(&date, ATOM_DATE),
        text("item_date").unwrap_or_default(),
    ));
    item.push("'</updated>'".to_string());
    if let Some(column) = text("item_description") {
        item.push(element_sql("<summary>", column, "</summary>"));
    }
    item.push("'</entry>'".to_string());
    // The feed was last updated when its newest item was, not when the step ran, so the
    // same rows write the same bytes.
    framed_lines(
        &format!(
            "concat('<?xml version=\"1.0\" encoding=\"UTF-8\"?>', chr(10), \
             '<feed xmlns=\"http://www.w3.org/2005/Atom\">', chr(10), '<title>', {title}, \
             '</title><id>', {link}, '</id><link href=\"', {link}, '\"/><updated>', \
             coalesce((SELECT {} FROM {table}), '1970-01-01T00:00:00Z'), \
             '</updated><author><name>', {}, '</name></author><subtitle>', {description}, \
             '</subtitle>')",
            utc_sql(&format!("max({date})"), ATOM_DATE),
            escaped_literal(text("author").expect("admitted author")),
        ),
        &format!("SELECT concat({})\nFROM {table}", item.join(", ")),
        "</feed>",
    )
}

// ------------------------------------------------------------ write-map

/// The GDAL driver for `path`'s ending, or `None` for one `write-map` does not know.
///
/// MapInfo is left out though DuckDB offers its driver: it writes a missing number as
/// 0 and a missing boolean as false, and rounds coordinates to a grid.
fn map_driver(path: &str) -> Option<&'static str> {
    let (ending, None) = data_ending(path.trim_end_matches('/')) else {
        return None;
    };
    Some(match ending.as_str() {
        "geojson" => "GeoJSON",
        "geojsonl" => "GeoJSONSeq",
        "gpkg" => "GPKG",
        "shp" => "ESRI Shapefile",
        "fgb" => "FlatGeobuf",
        "gml" => "GML",
        "kml" => "KML",
        "gdb" => "OpenFileGDB",
        _ => return None,
    })
}

fn driver_of(arguments: &Arguments) -> &'static str {
    map_driver(arg_str(arguments, "path").unwrap_or_default()).expect("admitted map ending")
}

fn write_map_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["path", "geometry"],
        "properties": {
            "path": output_path_property(&format!(
                "Local file to write. Its ending picks the format: {MAP_ENDINGS}."
            )),
            "geometry": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Column holding each row's shape, of DuckDB's `GEOMETRY` type. A \
                    table with a second geometry column is refused when the step runs.",
            },
            "crs": {
                "type": "string",
                "description": "Coordinate system the shapes are in, such as `EPSG:4326` for \
                    longitude and latitude. It labels the file and moves nothing. Omit when the \
                    column already carries one.",
            },
            "geometry_type": {
                "type": "string",
                "enum": GEOMETRY_TYPES,
                "description": "The one kind of shape the file holds. `.gdb` needs it; for any \
                    other format omit it to go by the shapes.",
            },
        },
    })
}

fn write_map_checks(arguments: &Arguments) -> Result<()> {
    let path = arg_str(arguments, "path").unwrap_or_default();
    let Some(driver) = map_driver(path) else {
        return Err(refused(format!(
            "`{WRITE_MAP}` picks the format from the file's ending, and `{path}` has none it \
             knows; it knows {MAP_ENDINGS}"
        )));
    };
    check_local_folder(WRITE_MAP, "a map file", arguments)?;
    if let Some(crs) = arg_str(arguments, "crs") {
        check_non_empty_text(WRITE_MAP, "crs", crs)?;
    }
    if driver == "OpenFileGDB" {
        require_arg(
            WRITE_MAP,
            "for a `.gdb` geodatabase",
            arguments,
            "geometry_type",
        )?;
    }
    Ok(())
}

fn write_map_notes(arguments: &Arguments) -> Vec<String> {
    let mut notes = sink_path_notes(arguments);
    let also = match driver_of(arguments) {
        "ESRI Shapefile" => {
            "A Shapefile is several files: `.shx` and `.dbf` are written beside the `.shp`, and \
             `.prj` when the shapes have a coordinate system, and all of them travel together. It \
             cuts column names to 10 characters and keeps a timestamp as text."
        }
        "GML" => "The GML file's `.xsd` schema is written beside it, and the two travel together.",
        "FlatGeobuf" => "FlatGeobuf takes no row without a shape: the step fails on one.",
        "KML" => {
            "KML is always longitude and latitude, so give `crs` when the shapes are in another \
             coordinate system."
        }
        _ => return notes,
    };
    notes.push(also.to_string());
    notes
}

fn write_map_output(recording: &Recording) -> Vec<DeclaredOutput> {
    output_of(
        recording,
        if driver_of(recording.arguments) == "OpenFileGDB" {
            OutputKind::Directory
        } else {
            OutputKind::File
        },
    )
}

fn write_map_sql(recording: &Recording) -> String {
    let arguments = recording.arguments;
    let driver = driver_of(arguments);
    let column = column_ident(recording.text("geometry"));
    // GDAL writes a column of any other type as a plain attribute, and a map file whose
    // every shape is missing.
    let shape = format!(
        "CASE WHEN starts_with(typeof({column}), 'GEOMETRY') THEN {column} \
         ELSE error('{WRITE_MAP}: the column \"{}\" is not a GEOMETRY; make one with ST_Point or ST_GeomFromText') END",
        sql_escape(recording.text("geometry"))
    );
    let shape = match arg_str(arguments, "crs") {
        Some(crs) => format!("CAST({shape} AS GEOMETRY('{}'))", sql_escape(crs)),
        None => shape,
    };
    let mut options = vec!["FORMAT gdal".to_string(), format!("DRIVER '{driver}'")];
    if let Some(kind) = arg_str(arguments, "geometry_type") {
        options.push(format!("GEOMETRY_TYPE '{kind}'"));
    }
    if driver == "GML" {
        // Written through a temporary file, the `.xsd` beside it keeps the temporary name.
        options.push("USE_TMP_FILE false".to_string());
    }
    // DuckDB 2.0 refuses to write a coordinate system until it is told that x comes
    // first, as it does in every GEOMETRY.
    format!(
        "{}SET geometry_always_xy = true;\n{}",
        load_extensions_sql(&spatial_extension(recording)),
        copy_sql(
            &format!(
                "(\n    SELECT * REPLACE ({shape} AS {column})\n    FROM {}\n)",
                from_ident(recording.on)
            ),
            recording,
            &options
        )
    )
}
