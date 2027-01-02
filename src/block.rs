//! Blocks of steps, and waits.
//!
//! An entry of `steps:` may hold steps of its own. Such a *block* runs its steps for each
//! item of a list (`for_each:`), only when a query says yes (`only_if:`), or again when a
//! check inside it fails (`retry:`). A *wait* is a step of its own that holds the run until
//! a file exists, an address answers, a query says yes or a time has passed.
//!
//! This module holds their types, the rules on what a block may hold, and the reading of a
//! list's steps before its items are known: a step inside a list writes `{{column}}` where
//! an item's value goes, and [`stand_in`] puts a value the step's operator accepts in its
//! place so the step can be checked and its files named.
//!
//! This version of arc runs waits, `only_if:` blocks, and `for_each:` blocks (for files,
//! commands, operators, SQL, and checks), and reads and checks block `retry:`:
//! [`refuse_unbuilt`] stops a run that holds an unbuilt setting (block `retry:`, or
//! `{{column}}` inside a wait's `query`), naming the setting it can't run yet.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::asset_kind::AssetKind;
use crate::error::{Error, Result};
use crate::manifest::{Manifest, Step};
use crate::precondition::Precondition;

/// Column names reserved for a list block's `<block>_items` table. A list whose key or
/// columns use any of these names (in any case) is refused.
pub(crate) const RESERVED_ITEMS_COLUMNS: &[&str] =
    &["outcome", "failed_step", "message", "attempts", "asked_at"];

/// One item read from a `for_each` list: its identifying key and every column's value, in
/// the order the source gave them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Item {
    pub(crate) key: String,
    pub(crate) values: IndexMap<String, serde_json::Value>,
}

/// The list a block works through: `for_each:` on a block.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForEach {
    /// The items, typed in the Protocol: plain values, or mappings of several fields each.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<serde_yaml::Value>>,

    /// A table an earlier step made, one item per row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,

    /// A file an earlier step or the author wrote: CSV, JSON or Parquet, one item per
    /// row, or `.txt`, one item per line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,

    /// The column that names each item. For plain values and lines of text it is the
    /// name the value goes by.
    pub key: String,

    /// The answers from a fetch that mean "it isn't there": an HTTP status, or the word
    /// `missing` for a store's "no such object".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_found: Vec<NotFound>,

    /// Seconds to pause after an item that ran a step or asked its source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pause_sec: Option<f64>,
}

/// One answer a list reads as "the item isn't there".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotFound {
    /// An HTTP status, such as `404`.
    Status(u16),
    /// A store's "no such object", written `missing`.
    Missing,
}

impl Serialize for NotFound {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            NotFound::Status(status) => serializer.serialize_u16(*status),
            NotFound::Missing => serializer.serialize_str("missing"),
        }
    }
}

impl<'de> Deserialize<'de> for NotFound {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let refusal = || {
            serde::de::Error::custom(
                "not_found takes a status from 400 to 599, or the word missing",
            )
        };
        match serde_yaml::Value::deserialize(deserializer)? {
            serde_yaml::Value::Number(number) => number
                .as_u64()
                .filter(|status| (400..=599).contains(status))
                .map(|status| NotFound::Status(status as u16))
                .ok_or_else(refusal),
            serde_yaml::Value::String(word) if word == "missing" => Ok(NotFound::Missing),
            _ => Err(refusal()),
        }
    }
}

/// A wait: `wait:` on a step of its own.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wait {
    /// What the step waits for.
    pub r#for: WaitFor,

    /// Seconds between one look and the next. Unset: 30.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub every_sec: Option<f64>,

    /// The longest the wait may take, in seconds: reaching it fails the step. Needed unless
    /// the wait is a fixed pause.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at_most_sec: Option<f64>,
}

/// What a wait is for: exactly one of `file`, `url`, `query` or `sec`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaitFor {
    /// A file that exists, relative to the Protocol's folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,

    /// An `http://` or `https://` address that answers 200.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,

    /// With `url`: a value its JSON answer must hold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub json: Option<JsonMatch>,

    /// With `url`: request headers whose values come from environment variables, as
    /// `http_fetch` takes them.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub headers_env: IndexMap<String, serde_yaml::Value>,

    /// A read-only query that answers yes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,

    /// A fixed pause, in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sec: Option<f64>,
}

/// The value a waited-for address must hold: `equals` at `path` of its JSON answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JsonMatch {
    /// Where the value is, as keys joined by dots. A number names a place in a list,
    /// counted from 0.
    pub path: String,
    /// The value that ends the wait.
    pub equals: serde_yaml::Value,
}

// ------------------------------------------------------------------ placeholders

/// The start of the token [`stand_in`] writes for a `{{column}}`. The column's name follows
/// in hex and a `z` ends it, so the token is one word in a path, a URL or a table's name and
/// reads back to the one column it was written for.
const TOKEN_START: &str = "arcitem";

/// The token standing in for `column`.
fn token(column: &str) -> String {
    let mut out = String::from(TOKEN_START);
    for byte in column.bytes() {
        out.push_str(&format!("{byte:02x}"));
    }
    out.push('z');
    out
}

/// Each `{{column}}` in `text`: where it is and the column it names. A column's name is a
/// letter or `_`, then letters, digits and `_`; spaces may sit inside the braces.
pub(crate) fn placeholders(text: &str) -> Vec<(std::ops::Range<usize>, &str)> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(open) = text[from..].find("{{").map(|at| from + at) {
        let inner_start = open + 2;
        let Some(close) = text[inner_start..].find("}}").map(|at| inner_start + at) else {
            break;
        };
        let column = text[inner_start..close].trim();
        let named = column
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && column
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_');
        if named {
            found.push((open..close + 2, column));
            from = close + 2;
        } else {
            // One character on, so the `{{` of `{{{column}}}` is still found.
            from = open + 1;
        }
    }
    found
}

/// `text` with each `{{column}}` replaced by its token.
fn with_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (range, column) in placeholders(text) {
        out.push_str(&text[at..range.start]);
        out.push_str(&token(column));
        at = range.end;
    }
    out.push_str(&text[at..]);
    out
}

/// Each token in `text`: where it is and the column it stands for.
fn tokens(text: &str) -> Vec<(std::ops::Range<usize>, String)> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(start) = text[from..].find(TOKEN_START).map(|at| from + at) {
        let hex_start = start + TOKEN_START.len();
        let hex_len = text[hex_start..]
            .bytes()
            .take_while(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            .count();
        let end = hex_start + hex_len;
        let column = (hex_len > 0 && hex_len % 2 == 0 && text[end..].starts_with('z'))
            .then(|| {
                (0..hex_len)
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&text[hex_start + i..hex_start + i + 2], 16).ok())
                    .collect::<Option<Vec<u8>>>()
                    .and_then(|bytes| String::from_utf8(bytes).ok())
            })
            .flatten();
        match column {
            Some(column) => {
                found.push((start..end + 1, column));
                from = end + 1;
            }
            None => from = hex_start,
        }
    }
    found
}

/// `text` with each token written back as the `{{column}}` it stands for, so a refusal of
/// a list's step names what its author wrote.
pub(crate) fn restore(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (range, column) in tokens(text) {
        out.push_str(&text[at..range.start]);
        out.push_str(&format!("{{{{{column}}}}}"));
        at = range.end;
    }
    out.push_str(&text[at..]);
    out
}

/// A refusal with each token in its words written back as its `{{column}}`.
pub(crate) fn restore_error(error: Error) -> Error {
    match error {
        Error::ManifestValidation(message) => Error::ManifestValidation(restore(&message)),
        other => other,
    }
}

/// Whether `text` holds a `{{column}}` or a token standing in for one.
pub(crate) fn holds_item_value(text: &str) -> bool {
    !placeholders(text).is_empty() || !tokens(text).is_empty()
}

/// The path `path` as a pattern over every item: each `{{column}}`, and each token standing
/// in for one, becomes `*`. A folder's path gains `/**`, since a pattern matches files and
/// never a folder: `build/files/{{ticker}}/` is `build/files/*/**`.
pub(crate) fn as_pattern(path: &str, kind: AssetKind) -> String {
    let tokened = with_tokens(path);
    let mut out = String::with_capacity(tokened.len());
    let mut at = 0;
    for (range, _) in tokens(&tokened) {
        out.push_str(&tokened[at..range.start]);
        out.push('*');
        at = range.end;
    }
    out.push_str(&tokened[at..]);
    if kind == AssetKind::Directory {
        let trimmed = out.trim_end_matches('/').len();
        out.truncate(trimmed);
        out.push_str("/**");
    }
    out
}

/// Whether a file could be both one a list writes, by `made` (a path [`as_pattern`] gave),
/// and one `read` names: a file's path, a folder's (`folder` set) or a pattern. Each is
/// compared part by part between `/`, lower-cased as the asset graph holds names. A `*`
/// stands for any run of characters in one part and a `**` for any parts that follow; two
/// patterns in one part meet only when [`crate::asset_kind::component_patterns_meet`]
/// allows it.
pub(crate) fn may_meet(made: &str, read: &str, folder: bool) -> bool {
    fn parts(path: &str) -> Vec<String> {
        crate::manifest::normalize_declared_path(path)
            .to_lowercase()
            .split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect()
    }
    let made = parts(made);
    let mut read = parts(read);
    if folder {
        read.push("**".to_string());
    }
    let mut at = 0;
    loop {
        match (made.get(at), read.get(at)) {
            (None, None) => return true,
            (Some(part), _) | (_, Some(part)) if part == "**" => {
                // Everything from here on, as long as the other side has a part left.
                return made.len() > at && read.len() > at;
            }
            (Some(a), Some(b)) => {
                if !crate::asset_kind::component_patterns_meet(a, b) {
                    return false;
                }
            }
            _ => return false,
        }
        at += 1;
    }
}

// ------------------------------------------------------------------ item values & filling

/// Percent-encode characters of `value` that are unsafe in a file name or DuckDB path:
/// `/`, `\`, `%`, a leading `.`, control characters, and glob metacharacters (`*`, `?`,
/// `[`, `]`, `{`, `}`). Encoding `%` as `%25` keeps the mapping injective (no two inputs
/// give one output) while leaving ordinary text (including non-ASCII letters) unchanged.
pub(crate) fn path_safe(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for (idx, c) in value.char_indices() {
        let encode = (idx == 0 && c == '.')
            || matches!(c, '/' | '\\' | '%' | '*' | '?' | '[' | ']' | '{' | '}')
            || c.is_control();
        if encode {
            let mut buf = [0u8; 4];
            for byte in c.encode_utf8(&mut buf).as_bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Environment variables injected for a list item: `ARC_ITEM_<COLUMN>` holds the value as
/// written, and `ARC_ITEM_<COLUMN>_FILE` holds the [`path_safe`] form.
pub(crate) fn item_env(item: &Item) -> Vec<(String, String)> {
    let mut env = Vec::with_capacity(item.values.len() * 2);
    for (col, val) in &item.values {
        let upper = col.to_ascii_uppercase();
        let raw = crate::block_tables::json_value_as_string(val);
        let safe = path_safe(&raw);
        env.push((format!("ARC_ITEM_{upper}"), raw));
        env.push((format!("ARC_ITEM_{upper}_FILE"), safe));
    }
    env
}

/// Validate raw list rows (from `values:`, `table:`, or `file:`) into [`Item`]s: refuse
/// reserved column names, empty keys, and repeated keys, naming the row's values.
pub(crate) fn items_from_rows(
    block_name: &str,
    key: &str,
    rows: Vec<IndexMap<String, serde_json::Value>>,
) -> Result<Vec<Item>> {
    let fail = |msg: String| Error::BlockFailed {
        step: block_name.to_string(),
        reason: format!("block '{block_name}': {msg}"),
    };
    let key_lower = key.to_lowercase();
    let mut seen: HashSet<String> = HashSet::new();
    let mut env_owners: std::collections::HashMap<String, (String, String)> =
        std::collections::HashMap::new();
    let mut items = Vec::with_capacity(rows.len());
    for (at, row) in rows.into_iter().enumerate() {
        let row_num = at + 1;
        let mut col_owners: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        let mut row_env_owners: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for col in row.keys() {
            if RESERVED_ITEMS_COLUMNS
                .iter()
                .any(|reserved| col.eq_ignore_ascii_case(reserved))
            {
                return Err(fail(format!(
                    "list has a column named '{col}', which is reserved for the items table \
                     (outcome, failed_step, message, attempts, asked_at)"
                )));
            }
            let col_lower = col.to_lowercase();
            let upper = col.to_ascii_uppercase();
            for var in [
                format!("ARC_ITEM_{upper}"),
                format!("ARC_ITEM_{upper}_FILE"),
            ] {
                if let Some(prev) = row_env_owners.insert(var.clone(), col.clone()) {
                    return Err(fail(format!(
                        "columns '{prev}' and '{col}' both map to environment variable '{var}'"
                    )));
                }
                if let Some((prev_lower, prev_display)) = env_owners.get(&var) {
                    if *prev_lower != col_lower {
                        return Err(fail(format!(
                            "columns '{prev_display}' and '{col}' both map to environment \
                             variable '{var}'"
                        )));
                    }
                } else {
                    env_owners.insert(var, (col_lower.clone(), col.clone()));
                }
            }
            if let Some(prev) = col_owners.insert(col_lower, col.clone()) {
                return Err(fail(format!(
                    "columns '{prev}' and '{col}' differ only in case"
                )));
            }
        }
        let key_val = row
            .get(key)
            .or_else(|| {
                row.iter()
                    .find(|(col, _)| col.to_lowercase() == key_lower)
                    .map(|(_, v)| v)
            })
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let key_str = crate::block_tables::json_value_as_string(&key_val);
        let summary = format_row_summary(&row);
        if key_str.trim().is_empty() {
            return Err(fail(format!(
                "item {row_num} of the list has an empty key ({summary})"
            )));
        }
        if !seen.insert(key_str.clone()) {
            return Err(fail(format!(
                "item {row_num} of the list repeats the key '{key_str}' ({summary})"
            )));
        }
        items.push(Item {
            key: key_str,
            values: row,
        });
    }
    Ok(items)
}

fn format_row_summary(row: &IndexMap<String, serde_json::Value>) -> String {
    row.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Convert a YAML value from `for_each.values` or a JSON value from a `.json` list file
/// into one row mapping. Plain scalars become `{ key => scalar }`.
fn json_item_to_row(
    block_name: &str,
    row_num: usize,
    key: &str,
    value: serde_json::Value,
) -> Result<IndexMap<String, serde_json::Value>> {
    match value {
        serde_json::Value::Object(map) => Ok(map.into_iter().collect()),
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_) => {
            let mut row = IndexMap::new();
            row.insert(key.to_string(), value);
            Ok(row)
        }
        _ => Err(Error::BlockFailed {
            step: block_name.to_string(),
            reason: format!(
                "block '{block_name}': item {row_num} of the list is neither a plain value nor a set of fields"
            ),
        }),
    }
}

/// Whether `text` contains at least one `{{column}}` placeholder.
#[cfg(feature = "cli")]
pub(crate) fn has_placeholder(text: &str) -> bool {
    !placeholders(text).is_empty()
}

/// Read the items of a `for_each` block from its `values:`, `table:`, or `file:` source.
/// Typed values and files preserve the order written; table rows run in key order.
/// Refuses an empty list, a missing key column, a reserved column name, an empty key, or
/// a repeated key before any item starts.
pub(crate) fn read_list(
    block: &Step,
    dir: &Path,
    db: &Path,
    inputs: &indexmap::IndexMap<String, crate::manifest::InputSpec>,
) -> Result<Vec<Item>> {
    let Some(list) = &block.for_each else {
        return Err(Error::BlockFailed {
            step: block.name.clone(),
            reason: format!("block '{}': has no for_each list", block.name),
        });
    };
    let fail = |msg: String| Error::BlockFailed {
        step: block.name.clone(),
        reason: format!("block '{}': {msg}", block.name),
    };

    let (items, empty_label) = if let Some(values) = &list.values {
        let mut rows = Vec::with_capacity(values.len());
        for (at, yaml_val) in values.iter().enumerate() {
            let row = if let serde_yaml::Value::Mapping(map) = yaml_val {
                let mut row = IndexMap::with_capacity(map.len());
                for (k, v) in map {
                    let key_str = k.as_str().ok_or_else(|| {
                        fail(format!(
                            "item {} of the list has a non-text field name",
                            at + 1
                        ))
                    })?;
                    let json_v = serde_json::to_value(v).map_err(|e| {
                        fail(format!(
                            "item {} of the list could not be read: {e}",
                            at + 1
                        ))
                    })?;
                    row.insert(key_str.to_string(), json_v);
                }
                row
            } else {
                let json_val: serde_json::Value = serde_json::to_value(yaml_val).map_err(|e| {
                    fail(format!(
                        "item {} of the list could not be read: {e}",
                        at + 1
                    ))
                })?;
                json_item_to_row(&block.name, at + 1, &list.key, json_val)?
            };
            rows.push(row);
        }
        (items_from_rows(&block.name, &list.key, rows)?, None)
    } else if let Some(table) = &list.table {
        let items = crate::block_tables::read_table_items(block, db, table, &list.key)?;
        (items, Some(table.as_str()))
    } else if let Some(file) = &list.file {
        let raw_full = dir.join(file);
        let norm_file = crate::manifest::normalize_declared_path(file);
        let full = match crate::subflow::canonicalize_inside(dir, &raw_full) {
            Ok(canon) => canon,
            Err(_) => match crate::subflow::resolve_staged_input(dir, inputs, &norm_file) {
                Ok(Some(staged)) => staged,
                Ok(None) | Err(_) => {
                    return Err(fail(format!(
                        "list file '{file}' points outside the Protocol's folder"
                    )));
                }
            },
        };
        if !full.exists() {
            return Err(fail(format!("list file '{file}' was not found")));
        }
        let ext = Path::new(file)
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let items = match ext.as_str() {
            "txt" => {
                let text = std::fs::read_to_string(&full)
                    .map_err(|e| fail(format!("could not read list file '{file}': {e}")))?;
                let rows: Vec<IndexMap<String, serde_json::Value>> = text
                    .lines()
                    .map(|line| {
                        let mut row = IndexMap::new();
                        row.insert(
                            list.key.clone(),
                            serde_json::Value::String(line.to_string()),
                        );
                        row
                    })
                    .collect();
                items_from_rows(&block.name, &list.key, rows)?
            }
            "json" | "jsonl" | "ndjson" => {
                #[derive(serde::Deserialize)]
                #[serde(untagged)]
                enum OrderedJsonItem {
                    Object(IndexMap<String, serde_json::Value>),
                    Other(serde_json::Value),
                }
                let to_row = |at: usize,
                              item: OrderedJsonItem|
                 -> Result<IndexMap<String, serde_json::Value>> {
                    match item {
                        OrderedJsonItem::Object(map) => Ok(map),
                        OrderedJsonItem::Other(val) => {
                            json_item_to_row(&block.name, at, &list.key, val)
                        }
                    }
                };
                let text = std::fs::read_to_string(&full)
                    .map_err(|e| fail(format!("could not read list file '{file}': {e}")))?;
                let trimmed = text.trim();
                let mut rows = Vec::new();
                if trimmed.is_empty() {
                    // Handled by the empty-list check below.
                } else if ext == "json" && trimmed.starts_with('[') {
                    let arr: Vec<OrderedJsonItem> = serde_json::from_str(trimmed)
                        .map_err(|e| fail(format!("could not parse list file '{file}': {e}")))?;
                    for (at, val) in arr.into_iter().enumerate() {
                        rows.push(to_row(at + 1, val)?);
                    }
                } else {
                    for (at, line) in text.lines().enumerate() {
                        let line = line.trim();
                        if line.is_empty() {
                            continue;
                        }
                        let val: OrderedJsonItem = serde_json::from_str(line).map_err(|e| {
                            fail(format!(
                                "could not parse line {} of list file '{file}': {e}",
                                at + 1
                            ))
                        })?;
                        rows.push(to_row(at + 1, val)?);
                    }
                }
                items_from_rows(&block.name, &list.key, rows)?
            }
            "csv" => crate::block_tables::read_csv_items(block, &full, file, &list.key)?,
            "parquet" => crate::block_tables::read_parquet_items(block, &full, file, &list.key)?,
            _ => {
                return Err(fail(format!(
                    "list file '{file}' has an unsupported extension (expected .csv, .json, \
                     .parquet or .txt)"
                )));
            }
        };
        (items, Some(file.as_str()))
    } else {
        return Err(fail(
            "for_each takes exactly one of values, table or file".to_string(),
        ));
    };

    if items.is_empty() {
        let msg = match empty_label {
            Some(name) => format!("the list '{name}' is empty"),
            None => "the list is empty".to_string(),
        };
        return Err(fail(msg));
    }
    Ok(items)
}

/// Look up `column` in `item.values` (exact match first, then case-insensitive), or return
/// a refusal naming `step_name`, the unknown placeholder, and the columns the list holds.
fn lookup_item_column<'a>(
    step_name: &str,
    column: &str,
    item: &'a Item,
) -> Result<&'a serde_json::Value> {
    if let Some(val) = item.values.get(column) {
        return Ok(val);
    }
    let col_lower = column.to_lowercase();
    if let Some((_, val)) = item
        .values
        .iter()
        .find(|(col, _)| col.to_lowercase() == col_lower)
    {
        return Ok(val);
    }
    let available: Vec<&str> = item.values.keys().map(String::as_str).collect();
    Err(Error::BlockFailed {
        step: step_name.to_string(),
        reason: format!(
            "step '{step_name}': {{{{{column}}}}} isn't a column of the list; it has {}",
            available.join(", ")
        ),
    })
}

/// Substitute every `{{column}}` in `text` using `item`'s values. When `safe_path` is true,
/// each substituted value is encoded with [`path_safe`].
fn fill_string(step_name: &str, text: &str, item: &Item, safe_path: bool) -> Result<String> {
    let found = placeholders(text);
    if found.is_empty() {
        return Ok(text.to_string());
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (range, column) in found {
        out.push_str(&text[at..range.start]);
        let val = lookup_item_column(step_name, column, item)?;
        let raw = crate::block_tables::json_value_as_string(val);
        if safe_path {
            out.push_str(&path_safe(&raw));
        } else {
            out.push_str(&raw);
        }
        at = range.end;
    }
    out.push_str(&text[at..]);
    Ok(out)
}

/// Filled SQL text for a list item together with the concrete local file, folder, or
/// pattern paths substituted inside string literals that match the step's assets.
#[derive(Debug, Clone)]
pub(crate) struct FilledSql {
    pub(crate) sql: String,
    pub(crate) local_read_paths: Vec<(String, AssetKind)>,
    pub(crate) local_write_paths: Vec<(String, AssetKind)>,
    /// Keys from `StepAssets::reads` that were replaced by concrete paths in `local_read_paths`.
    pub(crate) replaced_graph_reads: BTreeSet<String>,
    /// Whether filling encountered a remote file-reader expression (for example a
    /// concatenated remote URL) that cannot be fingerprinted locally and must keep the step
    /// uncacheable.
    pub(crate) has_uncacheable_read: bool,
}

/// Whether `path` is a genuine network/remote URL (any scheme other than `file://`),
/// using the shared [`crate::record::path_place`] classifier so `file://` URLs stay
/// classified as outside local paths rather than remote URLs.
fn is_network_remote(path: &str) -> bool {
    matches!(
        crate::record::path_place(path),
        crate::record::PathPlace::Remote(_)
    )
}

/// Unquote a double-quoted (`"..."`) or backtick-quoted (`` `...` ``) DuckDB identifier
/// token, unescaping doubled quote characters.
fn unquote_duckdb_ident(word: &str) -> String {
    if word.len() >= 2 && word.starts_with('"') && word.ends_with('"') {
        word[1..word.len() - 1].replace("\"\"", "\"")
    } else if word.len() >= 2 && word.starts_with('`') && word.ends_with('`') {
        word[1..word.len() - 1].replace("``", "`")
    } else {
        word.to_string()
    }
}

/// Whether `decoded` (a SQL string literal containing `{{column}}`) matches a local file,
/// folder, or pattern asset template introspected from the step's SQL. Matching against
/// the un-wildcarded templates preserves placeholder names so unrelated SQL data literals
/// (such as `'{{label}}'`) are never misclassified as file paths even when another literal
/// uses a bare `'{{src_file}}'` or `'{{out_file}}'`. Returns `(read_kind, write_kind,
/// matched_read_keys)` for matched local assets.
fn match_local_sql_asset(
    decoded: &str,
    assets: &crate::asset::StepAssets,
) -> (Option<AssetKind>, Option<AssetKind>, Vec<String>) {
    if is_network_remote(decoded) {
        return (None, None, Vec::new());
    }
    let norm_decoded = crate::manifest::normalize_declared_path(decoded);
    let read = assets.sql_read_templates.get(&norm_decoded).copied();
    let write = assets.sql_write_templates.get(&norm_decoded).copied();
    if read.is_none() && write.is_none() {
        return (None, None, Vec::new());
    }
    let static_read_norms: std::collections::HashSet<String> = assets
        .sql_read_templates
        .keys()
        .filter(|tpl| placeholders(tpl).is_empty())
        .map(|tpl| crate::manifest::normalize_declared_path(tpl).to_lowercase())
        .collect();
    let matched_reads = if let Some(rk) = read {
        let pat = crate::manifest::normalize_declared_path(&as_pattern(decoded, rk)).to_lowercase();
        let pat_file =
            crate::manifest::normalize_declared_path(&as_pattern(decoded, AssetKind::File))
                .to_lowercase();
        let mut matched = Vec::new();
        for name in &assets.reads {
            let kind = assets
                .declared_kind
                .get(name)
                .copied()
                .unwrap_or(AssetKind::Table);
            if !matches!(
                kind,
                AssetKind::File | AssetKind::Directory | AssetKind::Pattern
            ) {
                continue;
            }
            let norm = crate::manifest::normalize_declared_path(name).to_lowercase();
            // Do not suppress a wildcarded graph read when the same SQL step also has a
            // static (placeholder-free) read template that resolves to that exact key
            // (for example `read_csv('data/{{ticker}}.csv')` alongside `read_csv('data/*.csv')`).
            if static_read_norms.contains(&norm) {
                continue;
            }
            if norm == pat || norm == pat_file {
                matched.push(name.clone());
                continue;
            }
            // `AssetGraph::link_reads_to_lists` collapses a file read inside a list's
            // folder (`build/files/*/data.csv`) onto the list's folder pattern
            // (`build/files/*/**`). Match that prefix without matching a bare `*`.
            if kind == AssetKind::Pattern
                && let Some(prefix) = norm.strip_suffix("/**")
                && !prefix.is_empty()
                && pat_file != "*"
                && (pat_file == prefix || pat_file.starts_with(&format!("{prefix}/")))
            {
                matched.push(name.clone());
            }
        }
        matched
    } else {
        Vec::new()
    };
    (read, write, matched_reads)
}

/// Tokenize `sql` through `engine` when available, or through `duckdb_program()` and the
/// shared token cache otherwise.
fn tokenize_sql_for_fill(
    step_name: &str,
    sql: &str,
    engine: Option<&dyn crate::engine::Engine>,
) -> Result<crate::duckdb_tokens::FileTokens> {
    let res = match engine {
        Some(eng) => eng.tokenize(sql.as_bytes()),
        None => {
            let prog =
                crate::engine::duckdb_program().unwrap_or(crate::engine::DuckDbProgram::SearchPath);
            crate::duckdb_tokens::shared_tokens(&prog, sql.as_bytes())
        }
    };
    res.map_err(|r| Error::SqlReader(format!("step '{step_name}': could not tokenize SQL: {r}")))
}

/// Whether `connection` runs as a non-DuckDB passthrough dialect whose SQL must be
/// tokenized with `sqlparser` in that connection's dialect rather than DuckDB's
/// `sql_tokenize` (keeping DuckDB's tokenizer for local DuckDB SQL and DuckDB-executed
/// connections: `duckdb`, `sqlite`, `ducklake`, `motherduck`).
fn passthrough_tokenizer_connection(
    connection: Option<crate::connection::ConnectionType>,
) -> Option<crate::connection::ConnectionType> {
    use crate::connection::ConnectionType;
    match connection {
        Some(
            c @ (ConnectionType::Postgres
            | ConnectionType::Mysql
            | ConnectionType::Mssql
            | ConnectionType::Bigquery
            | ConnectionType::Databricks
            | ConnectionType::Snowflake
            | ConnectionType::Athena
            | ConnectionType::Redshift),
        ) => Some(c),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PassthroughLiteralKind {
    PlainSingle,
    National,
    Escaped,
    DollarQuoted,
    TripleSingle,
    RawSingle,
    TripleRawSingle,
}

struct PassthroughLiteral {
    range: std::ops::Range<usize>,
    decoded: String,
    kind: PassthroughLiteralKind,
}

/// Tokenize `sql` in `conn_type`'s own SQL dialect using `sqlparser::tokenizer::Tokenizer`,
/// stripping a single leading UTF-8 BOM (matching `extract_passthrough_query`), refusing any
/// `{{column}}` placeholder outside supported single-quoted/dollar-quoted string literals
/// (including double-quoted literals and executable MySQL/Athena `/*! ... */` hint comments,
/// while skipping ordinary comments), and returning all supported string literals with their
/// exact byte ranges in `sql`, decoded values, and literal forms.
fn scan_passthrough_sql_literals(
    step_name: &str,
    sql: &str,
    conn_type: crate::connection::ConnectionType,
    for_validation: bool,
) -> Result<Vec<PassthroughLiteral>> {
    use sqlparser::tokenizer::{Token, Tokenizer, Whitespace};
    use std::borrow::Cow;

    let (bom_len, scan_sql) = match sql.strip_prefix('\u{feff}') {
        Some(rest) => ('\u{feff}'.len_utf8(), rest),
        None => (0, sql),
    };
    let dialect = crate::introspect::dialect_for_engine(conn_type.passthrough_dialect());
    // Dialects with `supports_multiline_comment_hints()` (MySQL and Athena's GenericDialect)
    // expand `/*! ... */` into inner tokens with shifted spans. Mask `/*!` to the same-length
    // 3-byte `/* ` before tokenizing (matching `placed_tokens`), then inspect the unmasked
    // `sql` slice on each `MultiLineComment` so placeholders inside executable hints are
    // refused and ordinary string literals containing `/*!` keep their exact unmasked bytes.
    let masked: Cow<'_, str> =
        if dialect.supports_multiline_comment_hints() && scan_sql.contains("/*!") {
            Cow::Owned(scan_sql.replace("/*!", "/* "))
        } else {
            Cow::Borrowed(scan_sql)
        };
    let tokens = Tokenizer::new(dialect.as_ref(), masked.as_ref())
        .tokenize_with_location()
        .map_err(|e| {
            Error::SqlReader(format!("step '{step_name}': could not tokenize SQL: {e}"))
        })?;
    let offsets = crate::connection::ByteOffsets::new(scan_sql);

    let refuse_outside = |col: &str| {
        let msg = format!(
            "step '{step_name}': {{{{{col}}}}} can only be used inside a quoted string in SQL"
        );
        if for_validation {
            Error::ManifestValidation(msg)
        } else {
            Error::BlockFailed {
                step: step_name.to_string(),
                reason: msg,
            }
        }
    };

    let mut run_start: Option<usize> = None;
    let mut run_end: usize = 0;
    let check_run = |start: Option<usize>, end: usize| -> Result<()> {
        if let Some(s) = start
            && s < end
            && let Some(slice) = sql.get(s..end)
            && let Some((_, col)) = placeholders(slice).first()
        {
            return Err(refuse_outside(col));
        }
        Ok(())
    };

    let mut literals: Vec<PassthroughLiteral> = Vec::new();
    let mut prev_raw_prefix_end: Option<usize> = None;
    let mut after_e_literal = false;
    let mut saw_newline_since_e = false;

    for tws in tokens {
        if matches!(tws.token, Token::EOF) {
            break;
        }
        let start = bom_len + offsets.of(tws.span.start);
        let end = bom_len + offsets.of(tws.span.end);
        let raw_slice = sql.get(start..end).unwrap_or("");

        match tws.token {
            Token::Whitespace(Whitespace::SingleLineComment { .. }) => {
                check_run(run_start, run_end)?;
                run_start = None;
                prev_raw_prefix_end = None;
                if after_e_literal {
                    saw_newline_since_e = true;
                }
                continue;
            }
            Token::Whitespace(Whitespace::MultiLineComment(comment)) => {
                check_run(run_start, run_end)?;
                run_start = None;
                prev_raw_prefix_end = None;
                // Executable MySQL/Athena conditional hints `/*! ... */` were masked to
                // `/*  ... */` above so their spans stay exact; refuse any placeholder
                // inside an unmasked `/*!` hint while skipping ordinary `/* ... */` comments.
                if dialect.supports_multiline_comment_hints() && raw_slice.starts_with("/*!") {
                    after_e_literal = false;
                    saw_newline_since_e = false;
                    if let Some((_, col)) = placeholders(raw_slice).first() {
                        return Err(refuse_outside(col));
                    }
                } else if after_e_literal && comment.contains(['\n', '\r']) {
                    saw_newline_since_e = true;
                }
                continue;
            }
            Token::Whitespace(ws) => {
                if after_e_literal && matches!(ws, Whitespace::Newline) {
                    saw_newline_since_e = true;
                }
                prev_raw_prefix_end = None;
                continue;
            }
            Token::DoubleQuotedString(_)
            | Token::TripleDoubleQuotedString(_)
            | Token::DoubleQuotedRawStringLiteral(_)
            | Token::TripleDoubleQuotedRawStringLiteral(_)
            | Token::DoubleQuotedByteStringLiteral(_)
            | Token::TripleDoubleQuotedByteStringLiteral(_) => {
                check_run(run_start, run_end)?;
                run_start = None;
                prev_raw_prefix_end = None;
                after_e_literal = false;
                saw_newline_since_e = false;
                if let Some((_, col)) = placeholders(raw_slice).first() {
                    return Err(refuse_outside(col));
                }
                continue;
            }
            Token::SingleQuotedString(decoded) => {
                check_run(run_start, run_end)?;
                run_start = None;
                let is_raw = prev_raw_prefix_end == Some(start);
                let is_e_cont = after_e_literal && saw_newline_since_e;
                let kind = if is_raw {
                    PassthroughLiteralKind::RawSingle
                } else if is_e_cont {
                    PassthroughLiteralKind::Escaped
                } else {
                    PassthroughLiteralKind::PlainSingle
                };
                literals.push(PassthroughLiteral {
                    range: start..end,
                    decoded,
                    kind,
                });
                prev_raw_prefix_end = None;
                after_e_literal = is_e_cont;
                saw_newline_since_e = false;
                continue;
            }
            Token::SingleQuotedByteStringLiteral(decoded) => {
                check_run(run_start, run_end)?;
                run_start = None;
                literals.push(PassthroughLiteral {
                    range: start..end,
                    decoded,
                    kind: PassthroughLiteralKind::PlainSingle,
                });
                prev_raw_prefix_end = None;
                after_e_literal = false;
                saw_newline_since_e = false;
                continue;
            }
            Token::NationalStringLiteral(decoded) => {
                check_run(run_start, run_end)?;
                run_start = None;
                literals.push(PassthroughLiteral {
                    range: start..end,
                    decoded,
                    kind: PassthroughLiteralKind::National,
                });
                prev_raw_prefix_end = None;
                after_e_literal = false;
                saw_newline_since_e = false;
                continue;
            }
            Token::EscapedStringLiteral(decoded) => {
                check_run(run_start, run_end)?;
                run_start = None;
                literals.push(PassthroughLiteral {
                    range: start..end,
                    decoded,
                    kind: PassthroughLiteralKind::Escaped,
                });
                prev_raw_prefix_end = None;
                after_e_literal = true;
                saw_newline_since_e = false;
                continue;
            }
            Token::DollarQuotedString(dq) => {
                check_run(run_start, run_end)?;
                run_start = None;
                let tag_len = dq.tag.as_deref().map_or(0, str::len) + 2;
                let decoded = raw_slice
                    .get(tag_len..raw_slice.len().saturating_sub(tag_len))
                    .map_or(dq.value, str::to_string);
                literals.push(PassthroughLiteral {
                    range: start..end,
                    decoded,
                    kind: PassthroughLiteralKind::DollarQuoted,
                });
                prev_raw_prefix_end = None;
                after_e_literal = false;
                saw_newline_since_e = false;
                continue;
            }
            Token::TripleSingleQuotedString(decoded) => {
                check_run(run_start, run_end)?;
                run_start = None;
                let kind = if prev_raw_prefix_end == Some(start) {
                    PassthroughLiteralKind::TripleRawSingle
                } else {
                    PassthroughLiteralKind::TripleSingle
                };
                literals.push(PassthroughLiteral {
                    range: start..end,
                    decoded,
                    kind,
                });
                prev_raw_prefix_end = None;
                after_e_literal = false;
                saw_newline_since_e = false;
                continue;
            }
            Token::TripleSingleQuotedByteStringLiteral(decoded) => {
                check_run(run_start, run_end)?;
                run_start = None;
                literals.push(PassthroughLiteral {
                    range: start..end,
                    decoded,
                    kind: PassthroughLiteralKind::TripleSingle,
                });
                prev_raw_prefix_end = None;
                after_e_literal = false;
                saw_newline_since_e = false;
                continue;
            }
            Token::SingleQuotedRawStringLiteral(decoded) => {
                check_run(run_start, run_end)?;
                run_start = None;
                literals.push(PassthroughLiteral {
                    range: start..end,
                    decoded,
                    kind: PassthroughLiteralKind::RawSingle,
                });
                prev_raw_prefix_end = None;
                after_e_literal = false;
                saw_newline_since_e = false;
                continue;
            }
            Token::TripleSingleQuotedRawStringLiteral(decoded) => {
                check_run(run_start, run_end)?;
                run_start = None;
                literals.push(PassthroughLiteral {
                    range: start..end,
                    decoded,
                    kind: PassthroughLiteralKind::TripleRawSingle,
                });
                prev_raw_prefix_end = None;
                after_e_literal = false;
                saw_newline_since_e = false;
                continue;
            }
            Token::Word(w)
                if w.quote_style.is_none()
                    && matches!(
                        conn_type,
                        crate::connection::ConnectionType::Bigquery
                            | crate::connection::ConnectionType::Databricks
                    )
                    && matches!(
                        w.value.as_str(),
                        "r" | "R" | "rb" | "rB" | "Rb" | "RB" | "br" | "bR" | "Br" | "BR"
                    ) =>
            {
                if run_start.is_none() {
                    run_start = Some(start);
                }
                run_end = end;
                prev_raw_prefix_end = Some(end);
                after_e_literal = false;
                saw_newline_since_e = false;
            }
            _ => {
                if run_start.is_none() {
                    run_start = Some(start);
                }
                run_end = end;
                prev_raw_prefix_end = None;
                after_e_literal = false;
                saw_newline_since_e = false;
            }
        }
    }
    check_run(run_start, run_end)?;
    Ok(literals)
}

/// Fill `{{column}}` placeholders inside one passthrough string literal token, preserving
/// the author's original literal form and static text while escaping only substituted item
/// values for `conn_type`'s dialect.
fn fill_passthrough_sql_literal(
    step_name: &str,
    raw_sql_slice: &str,
    kind: PassthroughLiteralKind,
    filled_decoded: &str,
    item: &Item,
    safe_path: bool,
    conn_type: crate::connection::ConnectionType,
) -> Result<String> {
    use crate::connection::ConnectionType;

    match kind {
        PassthroughLiteralKind::DollarQuoted => {
            if raw_sql_slice.starts_with('$')
                && let Some(close) = raw_sql_slice[1..].find('$')
            {
                let tag = &raw_sql_slice[..close + 2];
                if raw_sql_slice.len() >= 2 * tag.len() && raw_sql_slice.ends_with(tag) {
                    let body = &raw_sql_slice[tag.len()..raw_sql_slice.len() - tag.len()];
                    let (new_body, _) =
                        substitute_in_literal_body(step_name, body, item, safe_path, false, |v| {
                            Ok(v.to_string())
                        })?;
                    let assembled = format!("{new_body}{tag}");
                    if assembled.find(tag) == Some(new_body.len()) {
                        return Ok(format!("{tag}{assembled}"));
                    }
                    return Ok(quote_sql_string_literal(&new_body, Some(conn_type)));
                }
            }
            Ok(quote_sql_string_literal(filled_decoded, Some(conn_type)))
        }
        PassthroughLiteralKind::RawSingle => {
            if let Some(quote_idx) = raw_sql_slice.find('\'')
                && raw_sql_slice.ends_with('\'')
                && raw_sql_slice.len() >= quote_idx + 2
            {
                let prefix = &raw_sql_slice[..quote_idx];
                let body = &raw_sql_slice[quote_idx + 1..raw_sql_slice.len() - 1];
                let (new_body, _) =
                    substitute_in_literal_body(step_name, body, item, safe_path, true, |v| {
                        if v.contains(['\'', '\r', '\n']) || v.ends_with('\\') {
                            return Err(Error::BlockFailed {
                                step: step_name.to_string(),
                                reason: format!(
                                    "step '{step_name}': item '{}' holds a quote, newline, or \
                                     trailing backslash that cannot be safely filled into a raw \
                                     SQL string literal",
                                    item.key
                                ),
                            });
                        }
                        Ok(v.to_string())
                    })?;
                return Ok(format!("{prefix}'{new_body}'"));
            }
            Err(Error::BlockFailed {
                step: step_name.to_string(),
                reason: format!("step '{step_name}': could not read raw SQL string literal"),
            })
        }
        PassthroughLiteralKind::TripleRawSingle => {
            if let Some(quote_idx) = raw_sql_slice.find("'''")
                && raw_sql_slice.ends_with("'''")
                && raw_sql_slice.len() >= quote_idx + 6
            {
                let prefix = &raw_sql_slice[..quote_idx];
                let body = &raw_sql_slice[quote_idx + 3..raw_sql_slice.len() - 3];
                let (new_body, _) =
                    substitute_in_literal_body(step_name, body, item, safe_path, true, |v| {
                        if v.contains(['\'', '\r', '\n']) || v.ends_with('\\') {
                            return Err(Error::BlockFailed {
                                step: step_name.to_string(),
                                reason: format!(
                                    "step '{step_name}': item '{}' holds a quote, newline, or \
                                     trailing backslash that cannot be safely filled into a raw \
                                     SQL string literal",
                                    item.key
                                ),
                            });
                        }
                        Ok(v.to_string())
                    })?;
                return Ok(format!("{prefix}'''{new_body}'''"));
            }
            Err(Error::BlockFailed {
                step: step_name.to_string(),
                reason: format!("step '{step_name}': could not read raw SQL string literal"),
            })
        }
        PassthroughLiteralKind::TripleSingle => {
            if let Some(quote_idx) = raw_sql_slice.find("'''")
                && raw_sql_slice.ends_with("'''")
                && raw_sql_slice.len() >= quote_idx + 6
            {
                let prefix = &raw_sql_slice[..quote_idx];
                let body = &raw_sql_slice[quote_idx + 3..raw_sql_slice.len() - 3];
                let (new_body, _) =
                    substitute_in_literal_body(step_name, body, item, safe_path, true, |v| {
                        Ok(crate::database::bq_escape(v))
                    })?;
                return Ok(format!("{prefix}'''{new_body}'''"));
            }
            Ok(quote_sql_string_literal(filled_decoded, Some(conn_type)))
        }
        PassthroughLiteralKind::Escaped => {
            if let Some(quote_idx) = raw_sql_slice.find('\'')
                && raw_sql_slice.ends_with('\'')
                && raw_sql_slice.len() >= quote_idx + 2
            {
                let prefix = &raw_sql_slice[..quote_idx];
                let body = &raw_sql_slice[quote_idx + 1..raw_sql_slice.len() - 1];
                let (new_body, _) =
                    substitute_in_literal_body(step_name, body, item, safe_path, true, |v| {
                        Ok(crate::database::my_escape(v)
                            .replace('\n', "\\n")
                            .replace('\r', "\\r"))
                    })?;
                return Ok(format!("{prefix}'{new_body}'"));
            }
            Ok(quote_sql_string_literal(filled_decoded, Some(conn_type)))
        }
        PassthroughLiteralKind::National => {
            if let Some(quote_idx) = raw_sql_slice.find('\'')
                && raw_sql_slice.ends_with('\'')
                && raw_sql_slice.len() >= quote_idx + 2
            {
                let prefix = &raw_sql_slice[..quote_idx];
                let body = &raw_sql_slice[quote_idx + 1..raw_sql_slice.len() - 1];
                let (_, uses_bs) = escape_sql_value_for_dialect("", Some(conn_type));
                let (new_body, _) =
                    substitute_in_literal_body(step_name, body, item, safe_path, uses_bs, |v| {
                        Ok(escape_sql_value_for_dialect(v, Some(conn_type)).0)
                    })?;
                return Ok(format!("{prefix}'{new_body}'"));
            }
            Ok(quote_sql_string_literal(filled_decoded, Some(conn_type)))
        }
        PassthroughLiteralKind::PlainSingle => {
            if let Some(quote_idx) = raw_sql_slice.find('\'')
                && raw_sql_slice.ends_with('\'')
                && raw_sql_slice.len() >= quote_idx + 2
            {
                let prefix = &raw_sql_slice[..quote_idx];
                let body = &raw_sql_slice[quote_idx + 1..raw_sql_slice.len() - 1];
                let (_, uses_bs) = escape_sql_value_for_dialect("", Some(conn_type));
                let (new_body, _) =
                    substitute_in_literal_body(step_name, body, item, safe_path, uses_bs, |v| {
                        Ok(escape_sql_value_for_dialect(v, Some(conn_type)).0)
                    })?;
                let mssql_prefix = if prefix.is_empty() && conn_type == ConnectionType::Mssql {
                    "N"
                } else {
                    ""
                };
                return Ok(format!("{mssql_prefix}{prefix}'{new_body}'"));
            }
            Ok(quote_sql_string_literal(filled_decoded, Some(conn_type)))
        }
    }
}

fn check_duckdb_tokens_placeholders_outside_quotes(
    step_name: &str,
    file_tokens: &crate::duckdb_tokens::FileTokens,
) -> Result<()> {
    for batch in &file_tokens.batches {
        let tokens = &batch.tokens;
        let mut i = 0;
        let mut run_start: Option<usize> = None;
        let mut run_end: usize = 0;
        let check_run = |start: Option<usize>, end: usize| -> Result<()> {
            if let Some(s) = start
                && s < end
                && let Some(slice) = batch.text.get(s..end)
                && let Some((_, col)) = placeholders(slice).first()
            {
                return Err(Error::ManifestValidation(format!(
                    "step '{step_name}': {{{{{col}}}}} can only be used inside a quoted string in SQL"
                )));
            }
            Ok(())
        };
        while i < tokens.len() {
            let tok = &tokens[i];
            if tok.is_comment() {
                check_run(run_start, run_end)?;
                run_start = None;
                i += 1;
                continue;
            }
            if crate::duckdb_tokens::opens_string_literal(&tok.word)
                && let Some((_, next_i)) =
                    crate::duckdb_tokens::decode_string_literal(batch.text.as_bytes(), tokens, i)
            {
                check_run(run_start, run_end)?;
                run_start = None;
                i = next_i;
                continue;
            }
            if run_start.is_none() {
                run_start = Some(tok.start);
            }
            run_end = tok.start + tok.word.len();
            i += 1;
        }
        check_run(run_start, run_end)?;
    }
    Ok(())
}

/// Refuse any `{{column}}` placeholder that appears in `sql` outside a quoted string
/// literal or SQL comment. Uses `sqlparser` in `connection`'s dialect for non-DuckDB
/// passthrough connections, and DuckDB's own tokens from [`crate::duckdb_tokens`] for
/// local DuckDB SQL and DuckDB-executed connections.
pub(crate) fn refuse_sql_placeholders_outside_quotes(
    step_name: &str,
    sql: &str,
    engine: Option<&dyn crate::engine::Engine>,
    connection: Option<crate::connection::ConnectionType>,
) -> Result<()> {
    if let Some(conn_type) = passthrough_tokenizer_connection(connection) {
        let _ = scan_passthrough_sql_literals(step_name, sql, conn_type, true)?;
        return Ok(());
    }
    let file_tokens = tokenize_sql_for_fill(step_name, sql, engine)?;
    check_duckdb_tokens_placeholders_outside_quotes(step_name, &file_tokens)
}

/// Fill `{{column}}` placeholders inside quoted string literals of `sql` for `item`,
/// encoding values with [`path_safe`] when the literal matches a local file, folder, or
/// pattern asset template of `assets`, escaping only the substituted values for the
/// literal form and step's connection dialect while preserving the author's static text
/// and literal form where safe (falling back to a dialect-escaped single-quoted literal
/// when a dollar-quoted literal's assembled body would form its closing tag), and
/// refusing any `{{column}}` outside a quoted string.
#[allow(dead_code)]
pub(crate) fn fill_sql(
    step_name: &str,
    sql: &str,
    item: &Item,
    assets: &crate::asset::StepAssets,
) -> Result<String> {
    fill_sql_detailed(step_name, sql, item, assets, None, None).map(|f| f.sql)
}

/// Escape `value` as a whole single-quoted SQL string literal for `connection`'s dialect,
/// delegating to the per-database literal helpers. Used as a fallback when a placeholder
/// spans across a continued string literal split over multiple tokens, or when a
/// dollar-quoted literal's assembled body would contain its closing tag.
fn quote_sql_string_literal(
    value: &str,
    connection: Option<crate::connection::ConnectionType>,
) -> String {
    use crate::connection::ConnectionType;
    match connection {
        Some(ConnectionType::Bigquery) => crate::database::bq_literal(value),
        Some(ConnectionType::Databricks) => crate::database::dbx_literal(value),
        Some(ConnectionType::Snowflake | ConnectionType::Mysql | ConnectionType::Redshift) => {
            crate::database::my_literal(value)
        }
        Some(ConnectionType::Mssql) => crate::database::mssql_literal(value),
        _ => format!("'{}'", value.replace('\'', "''")),
    }
}

/// Escape a single substituted item value for insertion inside a normal single-quoted
/// string literal in `connection`'s dialect, returning `(escaped, uses_backslash_escapes)`.
fn escape_sql_value_for_dialect(
    value: &str,
    connection: Option<crate::connection::ConnectionType>,
) -> (String, bool) {
    use crate::connection::ConnectionType;
    match connection {
        Some(ConnectionType::Bigquery | ConnectionType::Databricks) => {
            (crate::database::bq_escape(value), true)
        }
        Some(ConnectionType::Snowflake | ConnectionType::Mysql | ConnectionType::Redshift) => {
            (crate::database::my_escape(value), true)
        }
        _ => (value.replace('\'', "''"), false),
    }
}

/// Whether `prefix` ends with an odd number of consecutive backslashes.
fn ends_with_odd_backslashes(prefix: &str) -> bool {
    prefix.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

/// Whether `prev` is a BigQuery/Databricks raw-string prefix (`r`, `R`, `rb`, `br`, `RB`,
/// `BR`) immediately abutting `tok_start` with no intervening whitespace.
fn has_raw_string_prefix(
    tokens: &[crate::duckdb_tokens::Token],
    i: usize,
    tok_start: usize,
    connection: Option<crate::connection::ConnectionType>,
) -> bool {
    use crate::connection::ConnectionType;
    if !matches!(
        connection,
        Some(ConnectionType::Bigquery | ConnectionType::Databricks)
    ) || i == 0
    {
        return false;
    }
    let prev = &tokens[i - 1];
    prev.start + prev.word.len() == tok_start
        && matches!(
            prev.word.as_str(),
            "r" | "R" | "rb" | "rB" | "Rb" | "RB" | "br" | "bR" | "Br" | "BR"
        )
}

/// Substitute only the `{{column}}` spans inside `body` using `escape_val`, copying all
/// author-written static text in `body` verbatim. When `check_odd_backslash` is true,
/// refuses a placeholder immediately preceded by an unescaped `\`.
fn substitute_in_literal_body(
    step_name: &str,
    body: &str,
    item: &Item,
    safe_path: bool,
    check_odd_backslash: bool,
    mut escape_val: impl FnMut(&str) -> Result<String>,
) -> Result<(String, usize)> {
    let found = placeholders(body);
    if found.is_empty() {
        return Ok((body.to_string(), 0));
    }
    let count = found.len();
    let mut out = String::with_capacity(body.len());
    let mut at = 0;
    for (range, column) in found {
        let before = &body[at..range.start];
        if check_odd_backslash && ends_with_odd_backslashes(&body[..range.start]) {
            return Err(Error::BlockFailed {
                step: step_name.to_string(),
                reason: format!(
                    "step '{step_name}': {{{{{column}}}}} cannot immediately follow an unescaped \
                     backslash in a SQL string literal"
                ),
            });
        }
        out.push_str(before);
        let val = lookup_item_column(step_name, column, item)?;
        let raw = crate::block_tables::json_value_as_string(val);
        let raw = if safe_path { path_safe(&raw) } else { raw };
        if raw.contains('\0') {
            return Err(Error::BlockFailed {
                step: step_name.to_string(),
                reason: format!(
                    "step '{step_name}': item '{}' holds a NUL byte that cannot be written into SQL",
                    item.key
                ),
            });
        }
        out.push_str(&escape_val(&raw)?);
        at = range.end;
    }
    out.push_str(&body[at..]);
    Ok((out, count))
}

/// Fill `{{column}}` placeholders inside one tokenized SQL string literal (`tokens[i..next_i]`),
/// preserving the author's original literal form and static text while escaping only
/// substituted item values for `connection`'s dialect.
#[allow(clippy::too_many_arguments)]
fn fill_sql_literal(
    step_name: &str,
    raw_sql_slice: &str,
    file_start: usize,
    batch: &crate::duckdb_tokens::BatchTokens,
    i: usize,
    next_i: usize,
    expected_placeholders: usize,
    filled_decoded: &str,
    item: &Item,
    safe_path: bool,
    connection: Option<crate::connection::ConnectionType>,
) -> Result<String> {
    use crate::connection::ConnectionType;
    let tokens = &batch.tokens;

    // 1. Dollar-quoted string (`$$...$$` / `$tag$...$tag$`): backslashes and single quotes
    //    are literal. Validate the full assembled body+tag so a tag formed across a value
    //    boundary (such as `US$` inside `$$...$$`, `$ ` after a static `$`, adjacent
    //    placeholders, or `$t` inside `$t$...$t$`) cannot close the literal early; fall
    //    back to an escaped single-quoted literal for `connection`'s dialect when unsafe.
    if next_i == i + 1
        && raw_sql_slice.starts_with('$')
        && let Some(close) = raw_sql_slice[1..].find('$')
    {
        let tag = &raw_sql_slice[..close + 2];
        if raw_sql_slice.len() >= 2 * tag.len() && raw_sql_slice.ends_with(tag) {
            let body = &raw_sql_slice[tag.len()..raw_sql_slice.len() - tag.len()];
            let (new_body, _) =
                substitute_in_literal_body(step_name, body, item, safe_path, false, |v| {
                    Ok(v.to_string())
                })?;
            let assembled = format!("{new_body}{tag}");
            if assembled.find(tag) == Some(new_body.len()) {
                return Ok(format!("{tag}{assembled}"));
            }
            return Ok(quote_sql_string_literal(filled_decoded, connection));
        }
    }

    // 2. BigQuery/Databricks raw string (`r'...'`, `rb'...'`, `br'...'`): backslashes are
    //    literal except before a quote, so refuse values that contain `'`, `\r`, `\n`, or a
    //    trailing `\` and otherwise preserve the raw string verbatim.
    if next_i == i + 1
        && has_raw_string_prefix(tokens, i, tokens[i].start, connection)
        && raw_sql_slice.starts_with('\'')
        && raw_sql_slice.ends_with('\'')
        && raw_sql_slice.len() >= 2
    {
        let body = &raw_sql_slice[1..raw_sql_slice.len() - 1];
        let (new_body, _) =
            substitute_in_literal_body(step_name, body, item, safe_path, true, |v| {
                if v.contains(['\'', '\r', '\n']) || v.ends_with('\\') {
                    return Err(Error::BlockFailed {
                        step: step_name.to_string(),
                        reason: format!(
                            "step '{step_name}': item '{}' holds a quote, newline, or trailing \
                             backslash that cannot be safely filled into a raw SQL string literal",
                            item.key
                        ),
                    });
                }
                Ok(v.to_string())
            })?;
        return Ok(format!("'{new_body}'"));
    }

    // 3. BigQuery/Databricks triple-quoted string (`'''...'''`): keep outer `'''` and
    //    escape only substituted item values with `bq_escape`.
    if next_i == i + 1
        && matches!(
            connection,
            Some(ConnectionType::Bigquery | ConnectionType::Databricks)
        )
        && raw_sql_slice.starts_with("'''")
        && raw_sql_slice.ends_with("'''")
        && raw_sql_slice.len() >= 6
    {
        let body = &raw_sql_slice[3..raw_sql_slice.len() - 3];
        let (new_body, _) =
            substitute_in_literal_body(step_name, body, item, safe_path, true, |v| {
                Ok(crate::database::bq_escape(v))
            })?;
        return Ok(format!("'''{new_body}'''"));
    }

    // 4. Single-quoted literals (plain `'...'`, `E'...'` / `e'...'`, `N'...'`, and SQL
    //    continued literals with optional `--` comments between chunks): substitute inside
    //    each non-comment string token's body while preserving author bytes and intervening
    //    comments/whitespace verbatim. For `E'...'` literals (including their continuation
    //    chunks), double single quotes (`''`) alongside backslash and CR/LF escaping so
    //    both DuckDB and PostgreSQL parse both `E'...'` and plain continuation chunks as
    //    one literal.
    let is_e_literal =
        tokens[i].word.starts_with(['E', 'e']) && tokens[i].word.as_bytes().get(1) == Some(&b'\'');
    let mut out = String::with_capacity(raw_sql_slice.len());
    let mut cursor = 0;
    let mut replaced_count: usize = 0;
    let mut span_ok = true;
    for tok in &tokens[i..next_i] {
        if tok.is_comment() {
            continue;
        }
        let (Some(tok_file_start), Some(tok_file_end_last)) = (
            batch.origin.at(tok.start),
            tok.word
                .len()
                .checked_sub(1)
                .and_then(|last| batch.origin.at(tok.start + last)),
        ) else {
            span_ok = false;
            break;
        };
        let rel_start = tok_file_start.saturating_sub(file_start);
        let rel_end = (tok_file_end_last + 1).saturating_sub(file_start);
        if rel_end > raw_sql_slice.len() || rel_start < cursor {
            span_ok = false;
            break;
        }
        out.push_str(&raw_sql_slice[cursor..rel_start]);
        let chunk = &raw_sql_slice[rel_start..rel_end];
        if let Some(quote_idx) = chunk.find('\'')
            && chunk.ends_with('\'')
            && chunk.len() >= quote_idx + 2
        {
            let prefix = &chunk[..quote_idx];
            let body = &chunk[quote_idx + 1..chunk.len() - 1];
            let uses_bs = is_e_literal || escape_sql_value_for_dialect("", connection).1;
            let (new_body, count) =
                substitute_in_literal_body(step_name, body, item, safe_path, uses_bs, |v| {
                    if is_e_literal {
                        Ok(crate::database::my_escape(v)
                            .replace('\n', "\\n")
                            .replace('\r', "\\r"))
                    } else {
                        Ok(escape_sql_value_for_dialect(v, connection).0)
                    }
                })?;
            replaced_count += count;
            if rel_start == 0 && prefix.is_empty() && connection == Some(ConnectionType::Mssql) {
                out.push('N');
            }
            out.push_str(prefix);
            out.push('\'');
            out.push_str(&new_body);
            out.push('\'');
        } else {
            out.push_str(chunk);
        }
        cursor = rel_end;
    }
    if span_ok && replaced_count == expected_placeholders {
        out.push_str(&raw_sql_slice[cursor..]);
        return Ok(out);
    }

    // Fallback when a `{{column}}` placeholder was split across a continued literal.
    Ok(quote_sql_string_literal(filled_decoded, connection))
}

/// Classification of a DuckDB string literal's SQL position for list placeholder path
/// safety and containment checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DuckDbPathPos {
    /// Ordinary SQL data expression (for example `SELECT '{{src_file}}' AS source_name`,
    /// or a non-path option/argument inside a file-reader call).
    None,
    /// Table or file read position (`FROM`, `JOIN`, `USING`, `PIVOT`, `UNPIVOT`,
    /// comma/parenthesised `FROM` entries, or `COPY ... FROM`).
    TableRead,
    /// `COPY ... TO '<file>'` (including under `EXPLAIN [ANALYZE]` or `PREPARE ... AS`).
    CopyWrite,
    /// `EXPORT DATABASE [db TO] '<dir>'` (including under `EXPLAIN [ANALYZE]` or `PREPARE`).
    ExportWrite,
    /// `IMPORT DATABASE '<dir>'`.
    ImportDatabase,
    /// `ATTACH [OR REPLACE] [DATABASE] [IF NOT EXISTS] '<path>'`.
    Attach,
    /// File-path argument (first positional argument, list in first positional argument,
    /// or named `file`/`files`/`path`/`paths` option) of a file-reading function call
    /// (`read_*`, `*_scan`, `glob`, `st_read*`, `sniff_*`, `parquet_*`, `iceberg_*`).
    FileCall,
}

/// Inspect the parenthesised options of an `ATTACH` statement after the target string
/// literal (`tokens[next_i..]`) and return any declared `TYPE <name>` (lowercased).
fn attach_statement_type(tokens: &[crate::duckdb_tokens::Token], next_i: usize) -> Option<String> {
    let mut i = next_i;
    let mut pdepth = 0usize;
    while i < tokens.len() {
        let tok = &tokens[i];
        if tok.is_comment() {
            i += 1;
            continue;
        }
        let w = tok.word.as_str();
        if w == ";" && pdepth == 0 {
            break;
        }
        if w == "(" {
            pdepth += 1;
        } else if w == ")" {
            pdepth = pdepth.saturating_sub(1);
        } else if pdepth > 0 && w.eq_ignore_ascii_case("type") {
            let mut j = i + 1;
            while j < tokens.len() && tokens[j].is_comment() {
                j += 1;
            }
            // Skip optional `=`, `:=`, or `=>` separator before the type value.
            if j < tokens.len() && matches!(tokens[j].word.as_str(), "=" | ":=" | "=>") {
                j += 1;
                if j < tokens.len() && tokens[j].word.as_str() == ">" {
                    j += 1;
                }
                while j < tokens.len() && tokens[j].is_comment() {
                    j += 1;
                }
            }
            if let Some(val_tok) = tokens.get(j) {
                let raw = val_tok.word.as_str();
                let unquoted = if raw.len() >= 2
                    && ((raw.starts_with('\'') && raw.ends_with('\''))
                        || (raw.starts_with('"') && raw.ends_with('"')))
                {
                    &raw[1..raw.len() - 1]
                } else {
                    raw
                };
                if !unquoted.is_empty() {
                    return Some(unquoted.to_ascii_lowercase());
                }
            }
        }
        i += 1;
    }
    None
}

/// If `raw` names a local database file target in a DuckDB `ATTACH` statement (not
/// `:memory:`, not a remote URL, not a known remote/connection-string `TYPE` such as
/// `postgres` or `bigquery`, and not a remote/extension connection string such as `md:` or
/// `postgres:`), return the local filesystem path portion (recursively stripping any
/// `ducklake:`, `sqlite:`, `sqlite3:`, `sqlite_scanner:`, `duckdb:`, or `delta:` prefix).
/// Fails closed for unknown or file-backed `TYPE` values (such as `sqlite3`, `sqlite_scanner`,
/// or `delta`) so local paths are always encoded and checked.
fn local_attach_target<'a>(raw: &'a str, attach_type: Option<&str>) -> Option<&'a str> {
    if let Some(ty) = attach_type
        && matches!(
            ty,
            "postgres"
                | "postgresql"
                | "postgres_scanner"
                | "mysql"
                | "mysql_scanner"
                | "mssql"
                | "bigquery"
                | "snowflake"
                | "databricks"
                | "redshift"
                | "athena"
                | "motherduck"
                | "md"
                | "iceberg"
                | "unity_catalog"
                | "http"
                | "https"
        )
    {
        return None;
    }
    let mut cur = raw.trim();
    loop {
        if cur.is_empty() || cur.eq_ignore_ascii_case(":memory:") || is_network_remote(cur) {
            return None;
        }
        let lower = cur.to_ascii_lowercase();
        let mut stripped = false;
        for local_prefix in [
            "ducklake:",
            "sqlite:",
            "sqlite3:",
            "sqlite_scanner:",
            "duckdb:",
            "delta:",
        ] {
            if lower.starts_with(local_prefix) {
                cur = cur[local_prefix.len()..].trim();
                stripped = true;
                break;
            }
        }
        if stripped {
            continue;
        }
        for non_local_prefix in [
            "md:",
            "motherduck:",
            "postgres:",
            "postgresql:",
            "mysql:",
            "mssql:",
            "bigquery:",
            "snowflake:",
            "redshift:",
            "athena:",
            "iceberg:",
            "unity_catalog:",
        ] {
            if lower.starts_with(non_local_prefix) {
                return None;
            }
        }
        return Some(cur);
    }
}

/// Whether `fn_lc` (lowercased, unquoted) names a built-in DuckDB file-reading function
/// whose first positional argument (or named `file`/`files`/`path`/`paths` option) is a
/// filesystem path or URL.
fn is_known_duckdb_file_reader(fn_lc: &str) -> bool {
    matches!(
        fn_lc,
        "read_csv"
            | "read_csv_auto"
            | "read_parquet"
            | "read_json"
            | "read_json_auto"
            | "read_json_objects"
            | "read_json_objects_auto"
            | "read_ndjson"
            | "read_ndjson_auto"
            | "read_ndjson_objects"
            | "read_text"
            | "read_blob"
            | "read_xlsx"
            | "read_avro"
            | "read_lines"
            | "sniff_csv"
            | "parquet_metadata"
            | "parquet_schema"
            | "parquet_file_metadata"
            | "parquet_kv_metadata"
            | "parquet_bloom_probe"
            | "parquet_scan"
            | "iceberg_scan"
            | "iceberg_metadata"
            | "iceberg_snapshots"
            | "delta_scan"
            | "sqlite_scan"
            | "st_read"
            | "st_read_meta"
            | "csv_scan"
            | "json_scan"
            | "excel_scan"
            | "arrow_scan"
            | "glob"
    )
}

/// Whether `fn_lc` (lowercased, unquoted) matches a broader DuckDB local-file-reading
/// function naming family when appearing in table-function position.
fn is_duckdb_file_path_function(fn_lc: &str) -> bool {
    is_known_duckdb_file_reader(fn_lc)
        || fn_lc.starts_with("read_")
        || fn_lc.starts_with("sniff_")
        || fn_lc.starts_with("parquet_")
        || fn_lc.starts_with("iceberg_")
        || fn_lc.starts_with("st_read")
        || (fn_lc.ends_with("_scan")
            && !matches!(
                fn_lc,
                "postgres_scan"
                    | "mysql_scan"
                    | "mssql_scan"
                    | "bigquery_scan"
                    | "snowflake_scan"
                    | "redshift_scan"
                    | "athena_scan"
                    | "motherduck_scan"
            ))
}

/// Whether `word_lc` (lowercased) is a DuckDB `PIVOT`/`UNPIVOT` keyword (including the
/// `PIVOT_WIDER`/`PIVOT_LONGER` synonyms recognised by `duckdb_lineage`).
fn is_pivot_keyword(word_lc: &str) -> bool {
    matches!(
        word_lc,
        "pivot" | "unpivot" | "pivot_wider" | "pivot_longer"
    )
}

/// Whether `tokens[from_idx]` (known to be `"from"`, case-insensitively) introduces a SQL
/// `FROM` table-reference clause rather than an `IS [NOT] DISTINCT FROM` predicate or a
/// scalar `EXTRACT`/`TRIM`/`BTRIM`/`LTRIM`/`RTRIM`/`SUBSTRING`/`OVERLAY` argument.
fn is_table_from_keyword(tokens: &[crate::duckdb_tokens::Token], from_idx: usize) -> bool {
    let prev_non_comment = |mut idx: usize| -> Option<(usize, &str)> {
        while idx > 0 {
            idx -= 1;
            if !tokens[idx].is_comment() {
                return Some((idx, tokens[idx].word.as_str()));
            }
        }
        None
    };
    if let Some((di, dw)) = prev_non_comment(from_idx)
        && dw.eq_ignore_ascii_case("distinct")
        && let Some((bi, bw)) = prev_non_comment(di)
        && (bw.eq_ignore_ascii_case("is")
            || (bw.eq_ignore_ascii_case("not")
                && prev_non_comment(bi).is_some_and(|(_, w)| w.eq_ignore_ascii_case("is"))))
    {
        return false;
    }
    let mut pdepth = 0usize;
    let mut scan = from_idx;
    while let Some((si, sw)) = prev_non_comment(scan) {
        scan = si;
        if sw == ")" {
            pdepth += 1;
        } else if sw == "(" {
            if pdepth == 0 {
                if let Some((_, fn_word)) = prev_non_comment(si) {
                    let fn_lc = unquote_duckdb_ident(fn_word).to_ascii_lowercase();
                    if matches!(
                        fn_lc.as_str(),
                        "extract" | "trim" | "btrim" | "ltrim" | "rtrim" | "substring" | "overlay"
                    ) {
                        return false;
                    }
                }
                break;
            }
            pdepth -= 1;
        } else if sw == ";" && pdepth == 0 {
            break;
        }
    }
    true
}

/// Whether `tokens[idx]` (`word`) introduces a DuckDB table or file reference (`FROM` in
/// table position, `JOIN`, `USING`, `PIVOT`, `UNPIVOT`, `PIVOT_WIDER`, `PIVOT_LONGER`).
fn is_table_intro_keyword(tokens: &[crate::duckdb_tokens::Token], idx: usize, word: &str) -> bool {
    let lc = word.to_ascii_lowercase();
    if lc == "from" {
        is_table_from_keyword(tokens, idx)
    } else {
        matches!(lc.as_str(), "join" | "using") || is_pivot_keyword(&lc)
    }
}

/// Whether a comma at `comma_idx` separates entries in a `FROM`/`JOIN`/`USING` table list
/// (rather than `VALUES`, `SELECT`, `WITH`, a function call, or another non-table clause).
fn comma_is_in_from_clause(tokens: &[crate::duckdb_tokens::Token], comma_idx: usize) -> bool {
    let prev_non_comment = |mut idx: usize| -> Option<(usize, &str)> {
        while idx > 0 {
            idx -= 1;
            if !tokens[idx].is_comment() {
                return Some((idx, tokens[idx].word.as_str()));
            }
        }
        None
    };
    let mut pdepth = 0usize;
    let mut bdepth = 0usize;
    let mut cdepth = 0usize;
    let mut scan = comma_idx;
    while let Some((si, sw)) = prev_non_comment(scan) {
        scan = si;
        match sw {
            ")" => pdepth += 1,
            "]" => bdepth += 1,
            "}" => cdepth += 1,
            "(" => {
                if pdepth == 0 && bdepth == 0 && cdepth == 0 {
                    let mut outer = si;
                    while let Some((pi, pw)) = prev_non_comment(outer) {
                        if pw == "(" {
                            outer = pi;
                            continue;
                        }
                        return is_table_intro_keyword(tokens, pi, pw);
                    }
                    return false;
                }
                pdepth = pdepth.saturating_sub(1);
            }
            "[" => {
                if bdepth == 0 {
                    return false;
                }
                bdepth -= 1;
            }
            "{" => {
                if cdepth == 0 {
                    return false;
                }
                cdepth -= 1;
            }
            ";" if pdepth == 0 && bdepth == 0 && cdepth == 0 => return false,
            _ if pdepth == 0 && bdepth == 0 && cdepth == 0 => {
                let lc = sw.to_ascii_lowercase();
                if lc == "from" {
                    if is_table_from_keyword(tokens, si) {
                        return true;
                    }
                    continue;
                }
                if matches!(lc.as_str(), "join" | "using") {
                    return true;
                }
                if is_pivot_keyword(&lc) {
                    // SQL-standard table-suffix `<table_expr> PIVOT (...)` / `UNPIVOT (...)`
                    // continues the enclosing `FROM` list; statement-form `PIVOT <src> ON ...`
                    // starts a statement or subquery and terminates the scan.
                    let next_is_paren = {
                        let mut ni = si + 1;
                        while ni < tokens.len() && tokens[ni].is_comment() {
                            ni += 1;
                        }
                        ni < tokens.len() && tokens[ni].word == "("
                    };
                    let prev_starts_stmt = match prev_non_comment(si) {
                        None => true,
                        Some((_, pw)) => matches!(
                            pw.to_ascii_lowercase().as_str(),
                            "(" | ";" | "as" | "union" | "intersect" | "except"
                        ),
                    };
                    if next_is_paren && !prev_starts_stmt {
                        continue;
                    }
                    return false;
                }
                if matches!(
                    lc.as_str(),
                    "select"
                        | "where"
                        | "having"
                        | "group"
                        | "order"
                        | "set"
                        | "values"
                        | "returning"
                        | "with"
                        | "into"
                ) {
                    return false;
                }
            }
            _ => {}
        }
    }
    false
}

/// Whether `tokens[fn_idx]` sits in a DDL/DML/CTE/alias identifier declaration position
/// (such as `CREATE TABLE read_prices (...)`, `INSERT INTO read_prices (...)`,
/// `WITH read_rows(...) AS (...)`, or `CREATE MACRO read_metric(...)`) rather than a
/// function call.
fn is_ddl_or_cte_ident_position(
    tokens: &[crate::duckdb_tokens::Token],
    fn_idx: usize,
    close_paren_idx: usize,
) -> bool {
    let prev_non_comment = |mut idx: usize| -> Option<(usize, &str)> {
        while idx > 0 {
            idx -= 1;
            if !tokens[idx].is_comment() {
                return Some((idx, tokens[idx].word.as_str()));
            }
        }
        None
    };
    let next_non_comment = |mut idx: usize| -> Option<(usize, &str)> {
        idx += 1;
        while idx < tokens.len() {
            if !tokens[idx].is_comment() {
                return Some((idx, tokens[idx].word.as_str()));
            }
            idx += 1;
        }
        None
    };
    // `WITH [RECURSIVE] ..., name(col1, col2) AS [NOT] [MATERIALIZED] (...)` is a CTE column
    // list. Never apply this in table-function position so `FROM read_csv(...) AS alias` stays
    // enforced as a file reader.
    if !is_table_function_position(tokens, fn_idx)
        && let Some((as_i, as_w)) = next_non_comment(close_paren_idx)
        && as_w.eq_ignore_ascii_case("as")
    {
        let is_cte_body = match next_non_comment(as_i) {
            Some((_, "(")) => true,
            Some((m_i, w)) if w.eq_ignore_ascii_case("materialized") => {
                next_non_comment(m_i).is_some_and(|(_, w2)| w2 == "(")
            }
            Some((n_i, w)) if w.eq_ignore_ascii_case("not") => next_non_comment(n_i)
                .filter(|(_, w2)| w2.eq_ignore_ascii_case("materialized"))
                .and_then(|(m_i, _)| next_non_comment(m_i))
                .is_some_and(|(_, w3)| w3 == "("),
            _ => false,
        };
        if is_cte_body {
            return true;
        }
    }
    // Skip any leading `schema.` or `catalog.schema.` qualifier before `fn_idx`.
    let mut head = fn_idx;
    while let Some((dot_i, dot_w)) = prev_non_comment(head) {
        if dot_w == "."
            && let Some((qual_i, _)) = prev_non_comment(dot_i)
        {
            head = qual_i;
            continue;
        }
        break;
    }
    let Some((_, prev_word)) = prev_non_comment(head) else {
        return false;
    };
    let prev_lc = prev_word.to_ascii_lowercase();
    matches!(
        prev_lc.as_str(),
        "table"
            | "view"
            | "into"
            | "with"
            | "recursive"
            | "macro"
            | "function"
            | "index"
            | "on"
            | "as"
            | "exists"
            | "replace"
            | "temp"
            | "temporary"
            | "update"
            | "alter"
            | "drop"
            | "truncate"
            | "type"
            | "sequence"
            | "schema"
    )
}

/// Whether `tokens[fn_idx]` sits in a DuckDB table-function call position (`FROM`, `JOIN`,
/// `USING`, `PIVOT`, `UNPIVOT`, `CALL`, or a comma-separated table entry in a `FROM`/
/// `JOIN`/`USING` clause).
fn is_table_function_position(tokens: &[crate::duckdb_tokens::Token], fn_idx: usize) -> bool {
    let prev_non_comment = |mut idx: usize| -> Option<(usize, &str)> {
        while idx > 0 {
            idx -= 1;
            if !tokens[idx].is_comment() {
                return Some((idx, tokens[idx].word.as_str()));
            }
        }
        None
    };
    // Skip optional `schema.` qualifier.
    let mut head = fn_idx;
    while let Some((dot_i, dot_w)) = prev_non_comment(head) {
        if dot_w == "."
            && let Some((qual_i, _)) = prev_non_comment(dot_i)
        {
            head = qual_i;
            continue;
        }
        break;
    }
    let Some((prev_i, prev_w)) = prev_non_comment(head) else {
        return false;
    };
    let prev_lc = prev_w.to_ascii_lowercase();
    if is_table_intro_keyword(tokens, prev_i, prev_w)
        || matches!(prev_lc.as_str(), "call" | "lateral")
    {
        return true;
    }
    if prev_w == "(" {
        let mut outer = prev_i;
        while let Some((pi, pw)) = prev_non_comment(outer) {
            if pw == "(" {
                outer = pi;
                continue;
            }
            if pw == "," {
                return comma_is_in_from_clause(tokens, pi);
            }
            return is_table_intro_keyword(tokens, pi, pw);
        }
        return false;
    }
    if prev_w == "," {
        return comma_is_in_from_clause(tokens, prev_i);
    }
    false
}

/// How a string literal inside a file-reading function's path argument should be handled
/// by [`fill_sql_detailed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileCallLitMode {
    /// Complete single local string literal (no `||` concatenation or cast).
    StandaloneLocal,
    /// Part of a local `||`-concatenated or cast path expression whose complete assembled
    /// path has already been pushed to `local_read_paths`.
    ConcatLocal,
    /// Part of a remote URL path expression (leave placeholders raw, do not record locally).
    RemoteRaw,
}

/// Split `tokens[start..end]` by top-level `,` (ignoring commas inside nested `()`, `[]`,
/// `{}` and skipping comments).
fn split_top_level_commas(
    tokens: &[crate::duckdb_tokens::Token],
    start: usize,
    end: usize,
) -> Vec<(usize, usize)> {
    let mut parts = Vec::new();
    let mut pdepth = 0usize;
    let mut bdepth = 0usize;
    let mut cdepth = 0usize;
    let mut cur_start = start;
    let mut i = start;
    while i < end {
        if tokens[i].is_comment() {
            i += 1;
            continue;
        }
        match tokens[i].word.as_str() {
            "(" => pdepth += 1,
            ")" => pdepth = pdepth.saturating_sub(1),
            "[" => bdepth += 1,
            "]" => bdepth = bdepth.saturating_sub(1),
            "{" => cdepth += 1,
            "}" => cdepth = cdepth.saturating_sub(1),
            "," if pdepth == 0 && bdepth == 0 && cdepth == 0 => {
                parts.push((cur_start, i));
                cur_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if (cur_start..end).any(|j| !tokens[j].is_comment()) {
        parts.push((cur_start, end));
    }
    parts
}

/// Skip leading and trailing comments (and matching outer parentheses) in `tokens[start..end]`.
fn trim_expr_bounds(
    tokens: &[crate::duckdb_tokens::Token],
    mut start: usize,
    mut end: usize,
) -> (usize, usize) {
    loop {
        while start < end && tokens[start].is_comment() {
            start += 1;
        }
        while end > start && tokens[end - 1].is_comment() {
            end -= 1;
        }
        if start + 1 < end
            && tokens[start].word == "("
            && tokens[end - 1].word == ")"
            && matching_close(tokens, start, end, "(", ")") == Some(end - 1)
        {
            start += 1;
            end -= 1;
            continue;
        }
        return (start, end);
    }
}

/// Find the index of the closing delimiter matching `tokens[open_idx]` within `open_idx..limit`.
fn matching_close(
    tokens: &[crate::duckdb_tokens::Token],
    open_idx: usize,
    limit: usize,
    open: &str,
    close: &str,
) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open_idx;
    while i < limit {
        if tokens[i].is_comment() {
            i += 1;
            continue;
        }
        let w = tokens[i].word.as_str();
        if w == open {
            depth += 1;
        } else if w == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Parse one path expression element `tokens[start..end]` inside a DuckDB file-reading
/// function call as a string literal or `||`-concatenated sequence of string literals (each
/// optionally followed by a `::TYPE` cast). Returns `Some((literals, is_complex))` where
/// `literals` holds `(tok_idx, decoded_text)` for each literal part and `is_complex` is true
/// when the expression uses `||` or a `::TYPE` cast. Returns `None` for any dynamic or
/// non-literal expression (such as `concat(...)`, `getvariable(...)`, or a column reference).
fn parse_file_call_literal_chain(
    batch_bytes: &[u8],
    tokens: &[crate::duckdb_tokens::Token],
    start: usize,
    end: usize,
) -> Option<(Vec<(usize, String)>, bool)> {
    let (mut i, limit) = trim_expr_bounds(tokens, start, end);
    if i >= limit {
        return None;
    }
    let mut parts: Vec<(usize, String)> = Vec::new();
    let mut is_complex = false;
    loop {
        while i < limit && tokens[i].is_comment() {
            i += 1;
        }
        if i >= limit {
            return None;
        }
        if !crate::duckdb_tokens::opens_string_literal(&tokens[i].word) {
            return None;
        }
        let (decoded, next_i) =
            crate::duckdb_tokens::decode_string_literal(batch_bytes, tokens, i)?;
        if next_i > limit {
            return None;
        }
        parts.push((i, decoded));
        i = next_i;

        // Allow optional `::VARCHAR` / `::TEXT` / `::STRING` cast suffix(es).
        loop {
            while i < limit && tokens[i].is_comment() {
                i += 1;
            }
            if i >= limit {
                break;
            }
            let is_double_colon = tokens[i].word == "::"
                || (tokens[i].word == ":"
                    && i + 1 < limit
                    && tokens[i + 1].word == ":"
                    && tokens[i].start + 1 == tokens[i + 1].start);
            if !is_double_colon {
                break;
            }
            is_complex = true;
            i += if tokens[i].word == "::" { 1 } else { 2 };
            while i < limit && tokens[i].is_comment() {
                i += 1;
            }
            if i >= limit {
                return None;
            }
            // Skip type identifier (and optional `(len)` parameter, e.g. `VARCHAR(255)`).
            i += 1;
            while i < limit && tokens[i].is_comment() {
                i += 1;
            }
            if i < limit && tokens[i].word == "(" {
                let close = matching_close(tokens, i, limit, "(", ")")?;
                i = close + 1;
            }
        }

        while i < limit && tokens[i].is_comment() {
            i += 1;
        }
        if i >= limit {
            break;
        }
        // Expect `||` concatenation operator (single token `"||"` or adjacent `"|"` `"|"`).
        if tokens[i].word == "||" {
            is_complex = true;
            i += 1;
        } else if tokens[i].word == "|"
            && i + 1 < limit
            && tokens[i + 1].word == "|"
            && tokens[i].start + 1 == tokens[i + 1].start
        {
            is_complex = true;
            i += 2;
        } else {
            return None;
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some((parts, is_complex))
    }
}

/// Inspect every DuckDB file-reading function call in `batch` forward from `fn_name(...)`,
/// classifying its file-path argument literals (`StandaloneLocal`, `ConcatLocal`, or
/// `RemoteRaw`), assembling `||`-concatenated or cast local paths into `local_read_paths`,
/// setting `has_uncacheable_read` for remote concatenated URLs, and failing closed on
/// unresolvable non-literal path expressions (such as `concat(...)` or `getvariable(...)`).
#[allow(clippy::too_many_arguments)]
fn collect_file_call_path_literals(
    step_name: &str,
    batch: &crate::duckdb_tokens::BatchTokens,
    item: &Item,
    local_read_paths: &mut Vec<(String, AssetKind)>,
    has_uncacheable_read: &mut bool,
) -> Result<HashMap<usize, FileCallLitMode>> {
    let tokens = &batch.tokens;
    let batch_bytes = batch.text.as_bytes();
    let mut modes: HashMap<usize, FileCallLitMode> = HashMap::new();
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i].is_comment() {
            i += 1;
            continue;
        }
        if crate::duckdb_tokens::opens_string_literal(&tokens[i].word)
            && let Some((_, next_i)) =
                crate::duckdb_tokens::decode_string_literal(batch_bytes, tokens, i)
        {
            i = next_i;
            continue;
        }
        let fn_lc = unquote_duckdb_ident(&tokens[i].word).to_ascii_lowercase();
        if is_duckdb_file_path_function(&fn_lc) {
            let mut open = i + 1;
            while open < tokens.len() && tokens[open].is_comment() {
                open += 1;
            }
            if open < tokens.len()
                && tokens[open].word == "("
                && let Some(close) = matching_close(tokens, open, tokens.len(), "(", ")")
                && !is_ddl_or_cte_ident_position(tokens, i, close)
            {
                let args = split_top_level_commas(tokens, open + 1, close);
                let in_table_pos = is_table_function_position(tokens, i);
                let is_file_call = if fn_lc == "glob" {
                    // DuckDB's 2-argument `glob(string, pattern)` is a scalar string matcher;
                    // only 1-argument `glob(path)` in table-function position reads files.
                    args.len() == 1 && in_table_pos
                } else {
                    is_known_duckdb_file_reader(&fn_lc) || in_table_pos
                };
                if !is_file_call {
                    i += 1;
                    continue;
                }
                let mut positional_idx = 0usize;
                for (arg_start, arg_end) in args {
                    let (a_start, a_end) = trim_expr_bounds(tokens, arg_start, arg_end);
                    if a_start >= a_end {
                        continue;
                    }
                    // Check whether this argument is a named parameter (`param =|:=|=> value`).
                    let mut val_start = a_start;
                    let mut named: Option<String> = None;
                    let mut sep = a_start + 1;
                    while sep < a_end && tokens[sep].is_comment() {
                        sep += 1;
                    }
                    if sep < a_end && matches!(tokens[sep].word.as_str(), "=" | ":=" | "=>") {
                        named =
                            Some(unquote_duckdb_ident(&tokens[a_start].word).to_ascii_lowercase());
                        val_start = sep + 1;
                        if tokens[sep].word == "="
                            && val_start < a_end
                            && tokens[val_start].word == ">"
                        {
                            val_start += 1;
                        }
                    }
                    let is_path_arg = match named.as_deref() {
                        Some(p) => matches!(p, "file" | "files" | "path" | "paths"),
                        None => {
                            let is_first = positional_idx == 0;
                            positional_idx += 1;
                            is_first
                        }
                    };
                    if !is_path_arg {
                        continue;
                    }
                    let (v_start, v_end) = trim_expr_bounds(tokens, val_start, a_end);
                    if v_start >= v_end {
                        continue;
                    }
                    // A path argument may be a single expression or a `[...]` list of them.
                    let elements: Vec<(usize, usize)> = if tokens[v_start].word == "["
                        && tokens[v_end - 1].word == "]"
                        && matching_close(tokens, v_start, v_end, "[", "]") == Some(v_end - 1)
                    {
                        split_top_level_commas(tokens, v_start + 1, v_end - 1)
                    } else {
                        vec![(v_start, v_end)]
                    };
                    for (e_start, e_end) in elements {
                        let Some((parts, is_complex)) =
                            parse_file_call_literal_chain(batch_bytes, tokens, e_start, e_end)
                        else {
                            return Err(Error::BlockFailed {
                                step: step_name.to_string(),
                                reason: format!(
                                    "step '{step_name}': file path in '{}()' inside a list must \
                                     be a string literal (or string literals joined with ||) so \
                                     arc can verify it stays inside the Protocol's folder",
                                    tokens[i].word
                                ),
                            });
                        };
                        let raw_joined: String = parts.iter().map(|(_, s)| s.as_str()).collect();
                        if is_network_remote(&raw_joined) {
                            *has_uncacheable_read = true;
                            for (tok_idx, _) in parts {
                                modes.insert(tok_idx, FileCallLitMode::RemoteRaw);
                            }
                        } else if !is_complex && parts.len() == 1 {
                            modes.insert(parts[0].0, FileCallLitMode::StandaloneLocal);
                        } else {
                            let mut assembled = String::new();
                            for (tok_idx, dec) in &parts {
                                let filled_part = fill_string(step_name, dec, item, true)?;
                                if filled_part.contains('\0') {
                                    return Err(Error::BlockFailed {
                                        step: step_name.to_string(),
                                        reason: format!(
                                            "step '{step_name}': item '{}' holds a NUL byte that \
                                             cannot be written into SQL",
                                            item.key
                                        ),
                                    });
                                }
                                assembled.push_str(&filled_part);
                                modes.insert(*tok_idx, FileCallLitMode::ConcatLocal);
                            }
                            let kind = if assembled.contains(['*', '?', '[']) {
                                AssetKind::Pattern
                            } else {
                                AssetKind::File
                            };
                            local_read_paths.push((assembled, kind));
                        }
                    }
                }
            }
        }
        i += 1;
    }
    Ok(modes)
}

/// Classify whether the DuckDB string literal at `lit_idx` appears in a file-path SQL
/// position (`ATTACH`, `IMPORT DATABASE`, the file-path argument of a file-reading
/// function call, `COPY ... TO`/`FROM`, `EXPORT DATABASE`, or a
/// `FROM`/`JOIN`/`USING`/`PIVOT`/`UNPIVOT` file reference) rather than an ordinary SQL
/// data expression or non-path option literal.
fn duckdb_literal_path_position(
    tokens: &[crate::duckdb_tokens::Token],
    lit_idx: usize,
) -> DuckDbPathPos {
    let prev_non_comment = |mut idx: usize| -> Option<(usize, &str)> {
        while idx > 0 {
            idx -= 1;
            if !tokens[idx].is_comment() {
                return Some((idx, tokens[idx].word.as_str()));
            }
        }
        None
    };

    let Some((prev_idx, prev_word)) = prev_non_comment(lit_idx) else {
        return DuckDbPathPos::None;
    };

    // Match all `ATTACH` target forms:
    // `ATTACH [OR REPLACE] [DATABASE] [IF NOT EXISTS] '<path>'`.
    {
        let mut cursor = lit_idx;
        if let Some((i1, w1)) = prev_non_comment(cursor)
            && w1.eq_ignore_ascii_case("exists")
            && let Some((i2, w2)) = prev_non_comment(i1)
            && w2.eq_ignore_ascii_case("not")
            && let Some((i3, w3)) = prev_non_comment(i2)
            && w3.eq_ignore_ascii_case("if")
        {
            cursor = i3;
        }
        if let Some((i_db, w_db)) = prev_non_comment(cursor)
            && w_db.eq_ignore_ascii_case("database")
        {
            cursor = i_db;
        }
        if let Some((i1, w1)) = prev_non_comment(cursor)
            && w1.eq_ignore_ascii_case("replace")
            && let Some((i2, w2)) = prev_non_comment(i1)
            && w2.eq_ignore_ascii_case("or")
        {
            cursor = i2;
        }
        if prev_non_comment(cursor).is_some_and(|(_, w)| w.eq_ignore_ascii_case("attach")) {
            return DuckDbPathPos::Attach;
        }
    }

    let prev_lc = prev_word.to_ascii_lowercase();
    if prev_lc == "database" {
        return match prev_non_comment(prev_idx).map(|(_, w)| w.to_ascii_lowercase()) {
            Some(ref w) if w == "import" => DuckDbPathPos::ImportDatabase,
            Some(ref w) if w == "export" => DuckDbPathPos::ExportWrite,
            _ => DuckDbPathPos::None,
        };
    }
    if is_table_intro_keyword(tokens, prev_idx, prev_word) {
        return DuckDbPathPos::TableRead;
    }
    // Only `COPY ... TO '<path>'` and `EXPORT DATABASE <db> TO '<path>'` (including under
    // `EXPLAIN [ANALYZE]` or `PREPARE ... AS`) take a file or directory path after `TO`;
    // `SIMILAR TO '<pattern>'` and `SET ... TO '<value>'` are ordinary data literals.
    if prev_lc == "to" {
        if prev_non_comment(prev_idx).is_some_and(|(_, w)| w.eq_ignore_ascii_case("similar")) {
            return DuckDbPathPos::None;
        }
        // Verify `TO` is at top-level parenthesis depth inside its statement and find the
        // statement's starting token index.
        let mut pdepth = 0usize;
        let mut scan = prev_idx;
        let mut stmt_start = 0usize;
        while let Some((si, sw)) = prev_non_comment(scan) {
            scan = si;
            match sw {
                ")" => pdepth += 1,
                "(" => {
                    if pdepth == 0 {
                        return DuckDbPathPos::None;
                    }
                    pdepth -= 1;
                }
                ";" if pdepth == 0 => {
                    stmt_start = si + 1;
                    break;
                }
                _ => {}
            }
        }
        let next_non_comment = |mut idx: usize| -> Option<(usize, &str)> {
            while idx < prev_idx {
                if !tokens[idx].is_comment() {
                    return Some((idx, tokens[idx].word.as_str()));
                }
                idx += 1;
            }
            None
        };
        // Strip leading `EXPLAIN [ (options) ] [ANALYZE|ANALYSE]` and
        // `PREPARE <name> [ (types) ] AS` wrappers to inspect the underlying statement.
        let mut cur = stmt_start;
        while let Some((wi, w)) = next_non_comment(cur) {
            if w.eq_ignore_ascii_case("explain") {
                cur = wi + 1;
                if let Some((pi, "(")) = next_non_comment(cur)
                    && let Some(close) = matching_close(tokens, pi, prev_idx, "(", ")")
                {
                    cur = close + 1;
                }
                if let Some((ai, aw)) = next_non_comment(cur)
                    && (aw.eq_ignore_ascii_case("analyze") || aw.eq_ignore_ascii_case("analyse"))
                {
                    cur = ai + 1;
                }
                continue;
            }
            if w.eq_ignore_ascii_case("prepare") {
                cur = wi + 1;
                if let Some((ni, _)) = next_non_comment(cur) {
                    cur = ni + 1;
                }
                if let Some((pi, "(")) = next_non_comment(cur)
                    && let Some(close) = matching_close(tokens, pi, prev_idx, "(", ")")
                {
                    cur = close + 1;
                }
                if let Some((ai, aw)) = next_non_comment(cur)
                    && aw.eq_ignore_ascii_case("as")
                {
                    cur = ai + 1;
                }
                continue;
            }
            if w.eq_ignore_ascii_case("copy") {
                return DuckDbPathPos::CopyWrite;
            }
            if w.eq_ignore_ascii_case("export") {
                return DuckDbPathPos::ExportWrite;
            }
            return DuckDbPathPos::None;
        }
        return DuckDbPathPos::None;
    }

    // Comma-separated (`FROM a, 'data.csv'`) or parenthesised (`FROM ('data.csv')`,
    // `FROM a, ('data.csv')`, `FROM ('data.csv' JOIN b ON true)`) table/file literals.
    // Inspect only tokens immediately preceding `lit_idx` so ordinary literals inside
    // `JOIN ... ON ...` or `PIVOT ... ON ...` expressions stay `DuckDbPathPos::None`.
    if prev_word == "," {
        return if comma_is_in_from_clause(tokens, prev_idx) {
            DuckDbPathPos::TableRead
        } else {
            DuckDbPathPos::None
        };
    }
    if prev_word == "(" {
        let mut outer_open = prev_idx;
        while let Some((pi, pw)) = prev_non_comment(outer_open) {
            if pw == "(" {
                outer_open = pi;
                continue;
            }
            if pw == "," {
                return if comma_is_in_from_clause(tokens, pi) {
                    DuckDbPathPos::TableRead
                } else {
                    DuckDbPathPos::None
                };
            }
            return if is_table_intro_keyword(tokens, pi, pw) {
                DuckDbPathPos::TableRead
            } else {
                DuckDbPathPos::None
            };
        }
    }
    DuckDbPathPos::None
}

/// Like [`fill_sql`], also returning the concrete local paths filled into string literals,
/// accepting an explicit engine for tokenization and an optional target connection dialect
/// for SQL string-literal escaping.
pub(crate) fn fill_sql_detailed(
    step_name: &str,
    sql: &str,
    item: &Item,
    assets: &crate::asset::StepAssets,
    engine: Option<&dyn crate::engine::Engine>,
    connection: Option<crate::connection::ConnectionType>,
) -> Result<FilledSql> {
    let mut replacements: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    let mut local_read_paths: Vec<(String, AssetKind)> = Vec::new();
    let mut local_write_paths: Vec<(String, AssetKind)> = Vec::new();
    let mut replaced_graph_reads: BTreeSet<String> = BTreeSet::new();
    let mut has_uncacheable_read = false;

    if let Some(conn_type) = passthrough_tokenizer_connection(connection) {
        let literals = scan_passthrough_sql_literals(step_name, sql, conn_type, false)?;
        for lit in literals {
            let Some(raw_sql_slice) = sql.get(lit.range.clone()) else {
                continue;
            };
            if placeholders(raw_sql_slice).is_empty() {
                continue;
            }
            let (read_kind, write_kind, matched_reads) =
                match_local_sql_asset(&lit.decoded, assets);
            let safe_path = read_kind.is_some() || write_kind.is_some();
            let filled = fill_string(step_name, &lit.decoded, item, safe_path)?;
            if filled.contains('\0') {
                return Err(Error::BlockFailed {
                    step: step_name.to_string(),
                    reason: format!(
                        "step '{step_name}': item '{}' holds a NUL byte that cannot be written \
                         into SQL",
                        item.key
                    ),
                });
            }
            if let Some(rk) = read_kind {
                local_read_paths.push((filled.clone(), rk));
                replaced_graph_reads.extend(matched_reads);
            }
            if let Some(wk) = write_kind {
                local_write_paths.push((filled.clone(), wk));
            }
            let quoted = fill_passthrough_sql_literal(
                step_name,
                raw_sql_slice,
                lit.kind,
                &filled,
                item,
                safe_path,
                conn_type,
            )?;
            replacements.push((lit.range, quoted));
        }
    } else {
        let file_tokens = tokenize_sql_for_fill(step_name, sql, engine)?;

        for batch in &file_tokens.batches {
            let tokens = &batch.tokens;
            let file_call_lits = collect_file_call_path_literals(
                step_name,
                batch,
                item,
                &mut local_read_paths,
                &mut has_uncacheable_read,
            )?;
            let mut i = 0;
            let mut run_start: Option<usize> = None;
            let mut run_end: usize = 0;
            let check_run = |start: Option<usize>, end: usize| -> Result<()> {
                if let Some(s) = start
                    && s < end
                    && let Some(slice) = batch.text.get(s..end)
                    && let Some((_, col)) = placeholders(slice).first()
                {
                    return Err(Error::BlockFailed {
                        step: step_name.to_string(),
                        reason: format!(
                            "step '{step_name}': {{{{{col}}}}} can only be used inside a quoted \
                             string in SQL"
                        ),
                    });
                }
                Ok(())
            };

            while i < tokens.len() {
                let tok = &tokens[i];
                if tok.is_comment() {
                    check_run(run_start, run_end)?;
                    run_start = None;
                    i += 1;
                    continue;
                }
                if crate::duckdb_tokens::opens_string_literal(&tok.word)
                    && let Some((decoded, next_i)) = crate::duckdb_tokens::decode_string_literal(
                        batch.text.as_bytes(),
                        tokens,
                        i,
                    )
                {
                    check_run(run_start, run_end)?;
                    run_start = None;
                    let decoded_placeholders = placeholders(&decoded);
                    let file_call_mode = file_call_lits.get(&i).copied();
                    let path_pos = if file_call_mode.is_some() {
                        DuckDbPathPos::FileCall
                    } else {
                        duckdb_literal_path_position(tokens, i)
                    };
                    let attach_type = (path_pos == DuckDbPathPos::Attach)
                        .then(|| attach_statement_type(tokens, next_i))
                        .flatten();
                    if decoded_placeholders.is_empty() {
                        match path_pos {
                            DuckDbPathPos::Attach => {
                                if let Some(local_target) =
                                    local_attach_target(&decoded, attach_type.as_deref())
                                {
                                    local_read_paths
                                        .push((local_target.to_string(), AssetKind::File));
                                }
                            }
                            DuckDbPathPos::ImportDatabase if !is_network_remote(&decoded) => {
                                local_read_paths.push((decoded.clone(), AssetKind::Directory));
                            }
                            DuckDbPathPos::TableRead
                                if !is_network_remote(&decoded)
                                    && match_local_sql_asset(&decoded, assets).0.is_none()
                                    && match_local_sql_asset(&decoded, assets).1.is_none() =>
                            {
                                let kind = if decoded.contains(['*', '?', '[']) {
                                    AssetKind::Pattern
                                } else {
                                    AssetKind::File
                                };
                                local_read_paths.push((decoded.clone(), kind));
                            }
                            DuckDbPathPos::CopyWrite
                                if !is_network_remote(&decoded)
                                    && match_local_sql_asset(&decoded, assets).1.is_none() =>
                            {
                                local_write_paths.push((decoded.clone(), AssetKind::File));
                            }
                            DuckDbPathPos::ExportWrite
                                if !is_network_remote(&decoded)
                                    && match_local_sql_asset(&decoded, assets).1.is_none() =>
                            {
                                local_write_paths.push((decoded.clone(), AssetKind::Directory));
                            }
                            DuckDbPathPos::FileCall
                                if file_call_mode == Some(FileCallLitMode::StandaloneLocal)
                                    && match_local_sql_asset(&decoded, assets).0.is_none() =>
                            {
                                let kind = if decoded.contains(['*', '?', '[']) {
                                    AssetKind::Pattern
                                } else {
                                    AssetKind::File
                                };
                                local_read_paths.push((decoded.clone(), kind));
                            }
                            _ => {}
                        }
                    } else {
                        let (mut read_kind, mut write_kind, matched_reads) = match path_pos {
                            DuckDbPathPos::None => (None, None, Vec::new()),
                            DuckDbPathPos::FileCall
                                if file_call_mode != Some(FileCallLitMode::StandaloneLocal) =>
                            {
                                (None, None, Vec::new())
                            }
                            _ => match_local_sql_asset(&decoded, assets),
                        };
                        let attach_local = path_pos == DuckDbPathPos::Attach
                            && local_attach_target(&decoded, attach_type.as_deref()).is_some();
                        let encode_concat_local =
                            file_call_mode == Some(FileCallLitMode::ConcatLocal);
                        if read_kind.is_none() && write_kind.is_none() {
                            if attach_local {
                                read_kind = Some(AssetKind::File);
                            } else if path_pos == DuckDbPathPos::ImportDatabase
                                && !is_network_remote(&decoded)
                            {
                                read_kind = Some(AssetKind::Directory);
                            } else if path_pos == DuckDbPathPos::TableRead
                                && !is_network_remote(&decoded)
                            {
                                let kind = if decoded.contains(['*', '?', '[']) {
                                    AssetKind::Pattern
                                } else {
                                    AssetKind::File
                                };
                                read_kind = Some(kind);
                            } else if path_pos == DuckDbPathPos::CopyWrite
                                && !is_network_remote(&decoded)
                            {
                                write_kind = Some(AssetKind::File);
                            } else if path_pos == DuckDbPathPos::ExportWrite
                                && !is_network_remote(&decoded)
                            {
                                write_kind = Some(AssetKind::Directory);
                            } else if file_call_mode == Some(FileCallLitMode::StandaloneLocal) {
                                let kind = if decoded.contains(['*', '?', '[']) {
                                    AssetKind::Pattern
                                } else {
                                    AssetKind::File
                                };
                                read_kind = Some(kind);
                            }
                        }
                        let safe_path =
                            read_kind.is_some() || write_kind.is_some() || encode_concat_local;
                        let filled = fill_string(step_name, &decoded, item, safe_path)?;
                        if filled.contains('\0') {
                            return Err(Error::BlockFailed {
                                step: step_name.to_string(),
                                reason: format!(
                                    "step '{step_name}': item '{}' holds a NUL byte that cannot be \
                                     written into SQL",
                                    item.key
                                ),
                            });
                        }
                        if let Some(rk) = read_kind {
                            if attach_local {
                                if let Some(local_target) =
                                    local_attach_target(&filled, attach_type.as_deref())
                                {
                                    local_read_paths.push((local_target.to_string(), rk));
                                }
                            } else {
                                local_read_paths.push((filled.clone(), rk));
                            }
                            replaced_graph_reads.extend(matched_reads);
                        }
                        if let Some(wk) = write_kind {
                            local_write_paths.push((filled.clone(), wk));
                        }
                        let b_start = tok.start;
                        let last_tok = &tokens[next_i - 1];
                        let b_end = last_tok.start + last_tok.word.len();
                        let (Some(file_start), Some(file_end_last)) =
                            (batch.origin.at(b_start), batch.origin.at(b_end - 1))
                        else {
                            return Err(Error::BlockFailed {
                                step: step_name.to_string(),
                                reason: format!(
                                    "step '{step_name}': could not map SQL string literal back to \
                                     file"
                                ),
                            });
                        };
                        let Some(raw_sql_slice) = sql.get(file_start..(file_end_last + 1)) else {
                            return Err(Error::BlockFailed {
                                step: step_name.to_string(),
                                reason: format!(
                                    "step '{step_name}': could not map SQL string literal back to \
                                     file"
                                ),
                            });
                        };
                        let quoted = fill_sql_literal(
                            step_name,
                            raw_sql_slice,
                            file_start,
                            batch,
                            i,
                            next_i,
                            decoded_placeholders.len(),
                            &filled,
                            item,
                            safe_path,
                            connection,
                        )?;
                        replacements.push((file_start..(file_end_last + 1), quoted));
                    }
                    i = next_i;
                    continue;
                }
                if run_start.is_none() {
                    run_start = Some(tok.start);
                }
                run_end = tok.start + tok.word.len();
                i += 1;
            }
            check_run(run_start, run_end)?;
        }
    }

    if replacements.is_empty() {
        return Ok(FilledSql {
            sql: sql.to_string(),
            local_read_paths,
            local_write_paths,
            replaced_graph_reads,
            has_uncacheable_read,
        });
    }

    replacements.sort_by_key(|(range, _)| range.start);
    let mut out = String::with_capacity(sql.len());
    let mut at = 0;
    for (range, replacement) in replacements {
        if range.start < at {
            continue;
        }
        out.push_str(&sql[at..range.start]);
        out.push_str(&replacement);
        at = range.end;
    }
    out.push_str(&sql[at..]);
    Ok(FilledSql {
        sql: out,
        local_read_paths,
        local_write_paths,
        replaced_graph_reads,
        has_uncacheable_read,
    })
}

/// Whether `answer` matches an entry of a list block's `not_found:` list.
pub(crate) fn is_not_found(not_found: &[NotFound], answer: &crate::error::Answer) -> bool {
    match answer {
        crate::error::Answer::Status { code, .. } => not_found.contains(&NotFound::Status(*code)),
        crate::error::Answer::Missing => not_found.contains(&NotFound::Missing),
    }
}

/// Fill `step`'s `with:`, `produces:`, `depends_on:`, precondition paths and `wait:` with
/// `item`'s values. Reads `step`'s operator assets through [`stand_in`] first: any `with:` leaf
/// whose stand-in contributes to a reported local file, folder, or pattern asset (or a
/// non-asset local path setting) gets [`path_safe`] values; any other string gets the value
/// as written; a `with:` value that is only `{{column}}` and does not name a path keeps its
/// JSON type (or parses a CSV string when the operator's schema explicitly asks for a
/// number or boolean).
pub(crate) fn fill(step: &Step, item: &Item) -> Result<Step> {
    let op_schema = step
        .op
        .as_deref()
        .map(|op_ref| {
            let op_name = op_ref
                .split_once('@')
                .map_or(op_ref, |(name, _)| name)
                .trim();
            crate::operator::with_schema(op_name).unwrap_or(serde_json::Value::Null)
        })
        .unwrap_or(serde_json::Value::Null);
    let stood_step = step.op.as_ref().and_then(|_| stand_in(step).ok());
    let base_path_assets = match (&step.op, stood_step.as_ref()) {
        (Some(op_ref), Some(stood)) => local_path_assets(op_ref, stood.with.as_ref()),
        _ => BTreeSet::new(),
    };

    let mut filled = step.clone();
    for name in filled
        .produces
        .iter_mut()
        .chain(filled.depends_on.iter_mut())
    {
        let safe_path = !crate::asset_kind::is_remote(name);
        *name = fill_string(&step.name, name, item, safe_path)?;
    }
    for precondition in &mut filled.preconditions {
        match precondition {
            Precondition::ModifiedAfter { modified_after } => {
                let safe_path = !crate::asset_kind::is_remote(&modified_after.path);
                modified_after.path =
                    fill_string(&step.name, &modified_after.path, item, safe_path)?;
            }
            Precondition::Fresh { fresh } => {
                let safe_path = !crate::asset_kind::is_remote(&fresh.path);
                fresh.path = fill_string(&step.name, &fresh.path, item, safe_path)?;
            }
            Precondition::Tool { tool } => {
                if let Some(path) = &mut tool.path {
                    let safe_path = !crate::asset_kind::is_remote(path);
                    *path = fill_string(&step.name, path, item, safe_path)?;
                }
            }
            Precondition::Command { .. } => {}
        }
    }

    if let Some(with) = &step.with {
        let stood_with = stood_step.as_ref().and_then(|s| s.with.as_ref());
        let probe = match (step.op.as_deref(), stood_with) {
            (Some(op_ref), Some(sw)) => Some(PathProbe {
                op_ref,
                stood_with: sw,
                base_assets: &base_path_assets,
            }),
            _ => None,
        };
        let ctx = op_name(step).map_or(WithPathCtx::Nested, WithPathCtx::Root);
        let mut key_path = Vec::new();
        filled.with = Some(fill_yaml_value(
            &step.name,
            with,
            stood_with,
            &op_schema,
            item,
            probe.as_ref(),
            &mut key_path,
            ctx,
        )?);
    }

    if let Some(wait) = &mut filled.wait {
        fill_wait(&step.name, wait, item)?;
        // Checked again with the item's values in place, before the first item starts.
        validate_wait(&filled)?;
    }

    Ok(filled)
}

/// Fill `wait`'s file, address and the value it looks for with `item`'s values. A value in
/// the file's path is made safe for one, and in the address is used as written. A query is
/// left alone: [`refuse_unbuilt`] refuses one that holds a `{{column}}`.
fn fill_wait(step_name: &str, wait: &mut Wait, item: &Item) -> Result<()> {
    let what = &mut wait.r#for;
    if let Some(file) = &mut what.file {
        *file = fill_string(step_name, file, item, true)?;
    }
    if let Some(url) = &mut what.url {
        *url = fill_string(step_name, url, item, false)?;
    }
    if let Some(json) = &mut what.json {
        json.path = fill_string(step_name, &json.path, item, false)?;
        if let serde_yaml::Value::String(text) = &json.equals {
            json.equals = serde_yaml::Value::String(fill_string(step_name, text, item, false)?);
        }
    }
    Ok(())
}

fn local_path_assets(op_ref: &str, with: Option<&serde_yaml::Value>) -> BTreeSet<String> {
    let mut path_assets = BTreeSet::new();
    if let Ok(assets) = crate::operator::assets_for(op_ref, with) {
        for name in assets.reads.iter().chain(&assets.produces) {
            let kind = assets
                .kinds
                .get(name)
                .copied()
                .unwrap_or_else(|| crate::asset_kind::default_kind_for_declared_name(name));
            if matches!(
                kind,
                AssetKind::File | AssetKind::Directory | AssetKind::Pattern
            ) {
                path_assets.insert(crate::manifest::normalize_declared_path(name).to_lowercase());
            }
        }
    }
    path_assets
}

enum YamlKey {
    Map(serde_yaml::Value),
    Seq(usize),
}

fn set_yaml_leaf(
    root: &mut serde_yaml::Value,
    path: &[YamlKey],
    new_val: serde_yaml::Value,
) -> bool {
    let mut cur = root;
    for step in path {
        cur = match (cur, step) {
            (serde_yaml::Value::Mapping(map), YamlKey::Map(k)) => match map.get_mut(k) {
                Some(next) => next,
                None => return false,
            },
            (serde_yaml::Value::Sequence(seq), YamlKey::Seq(i)) => match seq.get_mut(*i) {
                Some(next) => next,
                None => return false,
            },
            _ => return false,
        };
    }
    *cur = new_val;
    true
}

struct PathProbe<'a> {
    op_ref: &'a str,
    stood_with: &'a serde_yaml::Value,
    base_assets: &'a BTreeSet<String>,
}

impl PathProbe<'_> {
    /// Whether changing ONLY the stand-in leaf at `key_path` alters the operator's reported
    /// local file, folder, or pattern assets. Decides path encoding per setting rather than
    /// by string-prefix overlap with another key's asset.
    fn leaf_affects_path_asset(
        &self,
        key_path: &[YamlKey],
        stood_leaf: Option<&serde_yaml::Value>,
    ) -> bool {
        let Some(stood_str) = stood_leaf.and_then(serde_yaml::Value::as_str) else {
            return false;
        };
        let probed = stood_str.replace(TOKEN_START, "arcprobe");
        let mut cloned = self.stood_with.clone();
        if !set_yaml_leaf(&mut cloned, key_path, serde_yaml::Value::String(probed)) {
            return false;
        }
        local_path_assets(self.op_ref, Some(&cloned)) != *self.base_assets
    }
}

#[derive(Clone, Copy)]
enum WithPathCtx<'a> {
    Root(&'a str),
    Field(&'a str, &'a str),
    Nested,
}

/// Top-level `with:` settings that resolve local filesystem paths outside `OpAssets`
/// (child Protocols, carried scripts, DuckDB extensions, or local lake catalogues).
fn is_non_asset_local_path_setting(op: &str, key: &str, template: &str) -> bool {
    let is_whole = |s: &str| {
        matches!(
            placeholders(s).as_slice(),
            [(range, _)] if *range == (0..s.len())
        )
    };
    match (op, key) {
        ("run_protocol", "protocol") => !is_whole(template),
        ("uv" | "bun" | "uvr", "script")
        | ("finetype_validate", "extension")
        | ("archive_create", "relative_to") => true,
        ("lake_descriptor", "catalog") => {
            let bare = template.strip_prefix("ducklake:").unwrap_or(template);
            !is_whole(bare) && !crate::operator::is_lake_descriptor_url(bare)
        }
        _ => false,
    }
}

/// Return any filled non-asset local paths from `filled.with` whose unfilled template in
/// `template.with` contained a `{{column}}` placeholder, paired with whether the setting
/// resolves against `source_dir` (`true` for `run_protocol.protocol`) rather than the
/// Protocol's working folder (`dir`, used by carried scripts, extensions, archive
/// `relative_to` roots, and local lake catalogues). Static settings with no placeholders
/// (such as `run_protocol` `protocol: ../child`) are left untouched so legitimate relative
/// paths continue to work.
pub(crate) fn filled_non_asset_local_paths(template: &Step, filled: &Step) -> Vec<(String, bool)> {
    let Some(op) = op_name(filled) else {
        return Vec::new();
    };
    let (key, from_source_dir) = match op {
        "run_protocol" => ("protocol", true),
        "uv" | "bun" | "uvr" => ("script", false),
        "finetype_validate" => ("extension", false),
        "archive_create" => ("relative_to", false),
        "lake_descriptor" => ("catalog", false),
        _ => return Vec::new(),
    };
    let Some(raw) = with_setting(template, key).and_then(serde_yaml::Value::as_str) else {
        return Vec::new();
    };
    if placeholders(raw).is_empty() {
        return Vec::new();
    }
    let Some(val) = with_setting(filled, key).and_then(serde_yaml::Value::as_str) else {
        return Vec::new();
    };
    match op {
        "run_protocol" => {
            if matches!(
                crate::subflow::parse_protocol_ref(val),
                Ok(crate::subflow::ProtocolRef::Registry { .. })
            ) {
                return Vec::new();
            }
            vec![(val.to_string(), from_source_dir)]
        }
        "lake_descriptor" => {
            let bare = val.strip_prefix("ducklake:").unwrap_or(val);
            if crate::operator::is_lake_descriptor_url(bare) {
                return Vec::new();
            }
            vec![(bare.to_string(), from_source_dir)]
        }
        _ => vec![(val.to_string(), from_source_dir)],
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_yaml_value(
    step_name: &str,
    value: &serde_yaml::Value,
    stood: Option<&serde_yaml::Value>,
    schema: &serde_json::Value,
    item: &Item,
    probe: Option<&PathProbe<'_>>,
    key_path: &mut Vec<YamlKey>,
    ctx: WithPathCtx<'_>,
) -> Result<serde_yaml::Value> {
    match value {
        serde_yaml::Value::String(text) => {
            let found = placeholders(text);
            if found.is_empty() {
                return Ok(value.clone());
            }
            let is_whole =
                found.len() == 1 && found[0].0.start == 0 && found[0].0.end == text.len();
            let is_extra_local_path = matches!(
                ctx,
                WithPathCtx::Field(op, key) if is_non_asset_local_path_setting(op, key, text)
            );
            let is_path = is_extra_local_path
                || probe.is_some_and(|p| p.leaf_affects_path_asset(key_path, stood));
            // A whole `{{column}}` that does not name a local path keeps its value's type
            // (or coerces between string and number/boolean when the operator's schema
            // explicitly asks for that type).
            if !is_path && is_whole {
                let col_val = lookup_item_column(step_name, found[0].1, item)?;
                if let Some(coerced) = coerce_for_schema(col_val, schema) {
                    return Ok(coerced);
                }
                return serde_yaml::to_value(col_val).map_err(|e| Error::BlockFailed {
                    step: step_name.to_string(),
                    reason: format!("step '{step_name}': could not convert column value: {e}"),
                });
            }
            Ok(serde_yaml::Value::String(fill_string(
                step_name, text, item, is_path,
            )?))
        }
        serde_yaml::Value::Sequence(seq) => {
            let stood_seq = stood.and_then(|v| v.as_sequence());
            let mut out = Vec::with_capacity(seq.len());
            for (i, v) in seq.iter().enumerate() {
                key_path.push(YamlKey::Seq(i));
                let res = fill_yaml_value(
                    step_name,
                    v,
                    stood_seq.and_then(|s| s.get(i)),
                    &schema["items"],
                    item,
                    probe,
                    key_path,
                    WithPathCtx::Nested,
                );
                key_path.pop();
                out.push(res?);
            }
            Ok(serde_yaml::Value::Sequence(out))
        }
        serde_yaml::Value::Mapping(map) => {
            let stood_map = stood.and_then(|v| v.as_mapping());
            let mut out = serde_yaml::Mapping::new();
            for (k, v) in map {
                let child_schema = k
                    .as_str()
                    .map(|name| &schema["properties"][name])
                    .filter(|found| !found.is_null())
                    .unwrap_or(&schema["additionalProperties"]);
                let child_ctx = match ctx {
                    WithPathCtx::Root(op) => k
                        .as_str()
                        .map_or(WithPathCtx::Nested, |name| WithPathCtx::Field(op, name)),
                    WithPathCtx::Field(_, _) | WithPathCtx::Nested => WithPathCtx::Nested,
                };
                key_path.push(YamlKey::Map(k.clone()));
                let res = fill_yaml_value(
                    step_name,
                    v,
                    stood_map.and_then(|m| m.get(k)),
                    child_schema,
                    item,
                    probe,
                    key_path,
                    child_ctx,
                );
                key_path.pop();
                out.insert(k.clone(), res?);
            }
            Ok(serde_yaml::Value::Mapping(out))
        }
        other => Ok(other.clone()),
    }
}

/// Coerce a standalone `{{column}}` value when the operator's JSON schema explicitly asks
/// for a specific primitive type:
/// - string schema with a number or boolean -> its text form (`json_value_as_string`), so
///   lists of integers/booleans can feed text settings like `run_protocol` `params:`;
/// - integer/number/boolean schema with a CSV string (`all_varchar = true`) -> parsed only
///   when the text is a valid value of that type.
fn coerce_for_schema(
    value: &serde_json::Value,
    schema: &serde_json::Value,
) -> Option<serde_yaml::Value> {
    let kind = match schema.get("type") {
        Some(serde_json::Value::String(kind)) => Some(kind.as_str()),
        Some(serde_json::Value::Array(kinds)) => kinds
            .iter()
            .filter_map(|k| k.as_str())
            .find(|k| *k != "null"),
        _ => None,
    };
    match kind {
        Some("string") if value.is_number() || value.is_boolean() => Some(
            serde_yaml::Value::String(crate::block_tables::json_value_as_string(value)),
        ),
        Some("integer") => value
            .as_str()?
            .trim()
            .parse::<i64>()
            .ok()
            .map(|n| serde_yaml::Value::Number(serde_yaml::Number::from(n))),
        Some("number") => value
            .as_str()?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .map(|n| serde_yaml::Value::Number(serde_yaml::Number::from(n))),
        Some("boolean") => match value.as_str()?.trim() {
            "true" => Some(serde_yaml::Value::Bool(true)),
            "false" => Some(serde_yaml::Value::Bool(false)),
            _ => None,
        },
        _ => None,
    }
}

// ------------------------------------------------------------------ stand-ins

/// The step with each `{{column}}` in `with:`, `produces:`, `depends_on:` and precondition
/// paths replaced by a stand-in the operator accepts, for reading a list's steps before its
/// items are known.
///
/// Inside a longer string a `{{column}}` becomes a token of its own, one word that
/// [`as_pattern`] turns into `*` and [`restore`] writes back. A `with:` value that is only
/// `{{column}}` takes what its key's schema allows: its default, its first `enum` value, 64
/// zeros for a digest, 1 or true by its type, and otherwise the token. A key that takes a
/// list or a set of fields cannot take a `{{column}}`, and neither can one whose operator
/// refuses every stand-in; either is refused naming the key and the operator.
pub(crate) fn stand_in(step: &Step) -> Result<Step> {
    let mut stood = step.clone();
    for name in stood.produces.iter_mut().chain(stood.depends_on.iter_mut()) {
        *name = with_tokens(name);
    }
    for precondition in &mut stood.preconditions {
        match precondition {
            Precondition::ModifiedAfter { modified_after } => {
                modified_after.path = with_tokens(&modified_after.path);
            }
            Precondition::Fresh { fresh } => fresh.path = with_tokens(&fresh.path),
            Precondition::Tool { tool } => {
                if let Some(path) = &mut tool.path {
                    *path = with_tokens(path);
                }
            }
            Precondition::Command { .. } => {}
        }
    }

    let (Some(op_ref), Some(serde_yaml::Value::Mapping(with))) = (&step.op, &step.with) else {
        return Ok(stood);
    };
    let op_name = op_ref
        .split_once('@')
        .map_or(op_ref.as_str(), |(name, _)| name)
        .trim();
    let schema = crate::operator::with_schema(op_name).unwrap_or(serde_json::Value::Null);

    // The top-level keys that hold a `{{column}}`, each with the first column it names.
    let mut placed: Vec<(String, String)> = Vec::new();
    // Those of them a refusal can be laid on: a key the operator knows whose whole value
    // is one `{{column}}`. A refusal of anything else (a key misspelt, a path with the
    // wrong ending around its column) is the operator's to word.
    let mut blamable: Vec<(String, String)> = Vec::new();
    let mut stood_with = serde_yaml::Mapping::new();
    for (key, value) in with {
        let key_name = key.as_str().unwrap_or_default().to_string();
        let key_schema = &schema["properties"][key_name.as_str()];
        let mut first_column = None;
        let whole = value.as_str().is_some_and(|text| {
            matches!(placeholders(text).as_slice(), [(range, _)] if *range == (0..text.len()))
        });
        let value = stand_in_value(value, key_schema, &mut first_column)
            .map_err(|column| cant_be_used(&step.name, &column, &key_name, op_name))?;
        if let Some(column) = first_column {
            if whole && !key_schema.is_null() {
                blamable.push((key_name.clone(), column.clone()));
            }
            placed.push((key_name, column));
        }
        stood_with.insert(key.clone(), value);
    }
    if placed.is_empty() {
        return Ok(stood);
    }

    let accepts = |with: &serde_yaml::Mapping| {
        crate::operator::assets_for(op_ref, Some(&serde_yaml::Value::Mapping(with.clone())))
    };
    // What the operator is offered, in turn, until it takes one. First each `{{column}}`
    // as its bare word. Then, since an operator may want more of a string than one word,
    // each key's word as the start of an address. Then a whole value of a shape the bare
    // word hasn't: a file of one kind, a folder beside the Protocol, a table in a schema.
    let mut offered = vec![stood_with.clone()];
    for (key_name, _) in &placed {
        let key = serde_yaml::Value::String(key_name.clone());
        for lead in std::iter::once("https")
            .chain(crate::storage::STORE_SCHEMES)
            .map(|scheme| format!("{scheme}://"))
        {
            let mut tried = stood_with.clone();
            if let Some(value) = tried.get_mut(&key) {
                lead_tokens(value, &lead);
            }
            offered.push(tried);
        }
    }
    for (key_name, column) in &placed {
        let key = serde_yaml::Value::String(key_name.clone());
        let word = token(column);
        if stood_with.get(&key).and_then(|v| v.as_str()) == Some(word.as_str()) {
            for shaped in whole_value_shapes(&word, op_name, key_name) {
                let mut tried = stood_with.clone();
                tried.insert(key.clone(), serde_yaml::Value::String(shaped));
                offered.push(tried);
            }
        }
    }
    if let Some(taken) = offered.into_iter().find(|with| accepts(with).is_ok()) {
        stood.with = Some(serde_yaml::Value::Mapping(taken));
        return Ok(stood);
    }

    // Whose fault the refusal is. A key a refusal can be laid on is at fault when the
    // step loads once the operator's own example stands in its place: then nothing else
    // in the step is wrong. Any other refusal is the author's own, and the step's usual
    // check says so in its usual words.
    let blamed = blamable.iter().find(|(key_name, _)| {
        example_value(op_name, key_name).is_some_and(|example| {
            let mut tried = stood_with.clone();
            tried.insert(serde_yaml::Value::String(key_name.clone()), example);
            accepts(&tried).is_ok()
        })
    });
    if let Some((key, column)) = blamed {
        return Err(cant_be_used(&step.name, column, key, op_name));
    }

    // The fault is elsewhere in the step. So that the step's usual check words that
    // fault and not the bare word's, give each such key a shape the operator refuses in
    // the same words as it refuses its own example there.
    let said = |with: &serde_yaml::Mapping| accepts(with).err().map(|e| e.to_string());
    for (key_name, column) in &blamable {
        let key = serde_yaml::Value::String(key_name.clone());
        let Some(example) = example_value(op_name, key_name) else {
            continue;
        };
        let mut with_example = stood_with.clone();
        with_example.insert(key.clone(), example);
        let wanted = said(&with_example);
        let word = token(column);
        let shaped = std::iter::once("https")
            .chain(crate::storage::STORE_SCHEMES)
            .map(|scheme| format!("{scheme}://{word}"))
            .chain(whole_value_shapes(&word, op_name, key_name))
            .find(|shaped| {
                let mut tried = stood_with.clone();
                tried.insert(key.clone(), serde_yaml::Value::String(shaped.clone()));
                said(&tried) == wanted
            });
        if let Some(shaped) = shaped {
            stood_with.insert(key, serde_yaml::Value::String(shaped));
        }
    }
    stood.with = Some(serde_yaml::Value::Mapping(stood_with));
    Ok(stood)
}

/// What `word`, a token that is the whole of `key`'s value, is tried as when `op_name`
/// refuses it bare and as an address: the word with the ending its operator's example
/// gives that key (`.dta`, `.tar.gz`), then a folder beside the Protocol, a table in a
/// schema and an address that ends in `/`.
fn whole_value_shapes(word: &str, op_name: &str, key: &str) -> Vec<String> {
    let mut shapes = Vec::new();
    let example = example_value(op_name, key).and_then(|v| v.as_str().map(str::to_string));
    if let Some(example) = example {
        let file = example.rsplit('/').next().unwrap_or_default();
        if let Some(dot) = file.find('.').filter(|dot| *dot > 0) {
            shapes.push(format!("{word}{}", &file[dot..]));
        }
    }
    shapes.push(format!("./{word}"));
    shapes.push(format!("{word}.{word}"));
    shapes.push(format!("https://{word}/"));
    shapes
}

/// What `op_name`'s own example gives `key`, a value the operator is known to take.
fn example_value(op_name: &str, key: &str) -> Option<serde_yaml::Value> {
    let steps: Vec<serde_yaml::Value> = crate::operator::description(op_name)
        .as_ref()
        .and_then(|description| description["example"].as_str())
        .and_then(|example| serde_yaml::from_str(example).ok())
        .unwrap_or_default();
    steps
        .first()
        .and_then(|step| step.get("with"))
        .and_then(|with| with.get(key))
        .cloned()
}

fn cant_be_used(step: &str, column: &str, key: &str, op_name: &str) -> Error {
    Error::ManifestValidation(format!(
        "step '{step}': {{{{{column}}}}} can't be used in '{key}' of {op_name}"
    ))
}

/// Put `lead` in front of each string in `value` that starts with a token.
fn lead_tokens(value: &mut serde_yaml::Value, lead: &str) {
    match value {
        serde_yaml::Value::String(s) => {
            if tokens(s).first().is_some_and(|(range, _)| range.start == 0) {
                *s = format!("{lead}{s}");
            }
        }
        serde_yaml::Value::Sequence(items) => items.iter_mut().for_each(|v| lead_tokens(v, lead)),
        serde_yaml::Value::Mapping(map) => map.values_mut().for_each(|v| lead_tokens(v, lead)),
        _ => {}
    }
}

/// `value` with its `{{column}}`s stood in for, read against `schema`, the schema of the
/// place it sits. `first_column` takes the first column named. `Err` carries the column
/// of a `{{column}}` that is the whole of a value whose schema takes a list or a mapping.
fn stand_in_value(
    value: &serde_yaml::Value,
    schema: &serde_json::Value,
    first_column: &mut Option<String>,
) -> std::result::Result<serde_yaml::Value, String> {
    match value {
        serde_yaml::Value::String(text) => {
            let found = placeholders(text);
            let Some((range, column)) = found.first() else {
                return Ok(value.clone());
            };
            first_column.get_or_insert_with(|| column.to_string());
            if found.len() == 1 && range.start == 0 && range.end == text.len() {
                return whole_value(column, schema);
            }
            Ok(serde_yaml::Value::String(with_tokens(text)))
        }
        serde_yaml::Value::Sequence(items) => items
            .iter()
            .map(|item| stand_in_value(item, &schema["items"], first_column))
            .collect::<std::result::Result<Vec<_>, _>>()
            .map(serde_yaml::Value::Sequence),
        serde_yaml::Value::Mapping(map) => {
            let mut out = serde_yaml::Mapping::new();
            for (key, inner) in map {
                let named = key
                    .as_str()
                    .map(|name| &schema["properties"][name])
                    .filter(|found| !found.is_null())
                    .unwrap_or(&schema["additionalProperties"]);
                out.insert(key.clone(), stand_in_value(inner, named, first_column)?);
            }
            Ok(serde_yaml::Value::Mapping(out))
        }
        other => Ok(other.clone()),
    }
}

/// The stand-in for a value that is only `{{column}}`, by the schema of its place.
fn whole_value(
    column: &str,
    schema: &serde_json::Value,
) -> std::result::Result<serde_yaml::Value, String> {
    let scalar = |v: &serde_json::Value| -> Option<serde_yaml::Value> {
        (v.is_string() || v.is_number() || v.is_boolean())
            .then(|| serde_yaml::to_value(v).ok())
            .flatten()
    };
    if let Some(default) = schema.get("default").and_then(scalar) {
        return Ok(default);
    }
    if let Some(first) = schema
        .get("enum")
        .and_then(|e| e.as_array())
        .and_then(|e| e.first())
        .and_then(scalar)
    {
        return Ok(first);
    }
    if schema
        .get("pattern")
        .and_then(|p| p.as_str())
        .is_some_and(|p| p.contains("{64}"))
    {
        return Ok(serde_yaml::Value::String("0".repeat(64)));
    }
    let kind = match schema.get("type") {
        Some(serde_json::Value::String(kind)) => Some(kind.as_str()),
        Some(serde_json::Value::Array(kinds)) => kinds
            .iter()
            .filter_map(|k| k.as_str())
            .find(|k| *k != "null"),
        _ => None,
    };
    match kind {
        Some("integer") | Some("number") => Ok(serde_yaml::Value::Number(number_within(
            schema,
            kind == Some("integer"),
        ))),
        Some("boolean") => Ok(serde_yaml::Value::Bool(true)),
        Some("array") | Some("object") => Err(column.to_string()),
        _ => Ok(serde_yaml::Value::String(token(column))),
    }
}

/// A number `schema`'s bounds allow: 1 where they allow it, and otherwise the bound
/// nearest 1, or the middle of the range where that bound is itself left out.
fn number_within(schema: &serde_json::Value, whole: bool) -> serde_yaml::Number {
    let bound = |name: &str| schema.get(name).and_then(|v| v.as_f64());
    let (low, above) = (bound("minimum"), bound("exclusiveMinimum"));
    let (high, below) = (bound("maximum"), bound("exclusiveMaximum"));
    let fits = |n: f64| {
        low.is_none_or(|b| n >= b)
            && above.is_none_or(|b| n > b)
            && high.is_none_or(|b| n <= b)
            && below.is_none_or(|b| n < b)
    };
    let floor = low.or(above);
    let ceiling = high.or(below);
    let step = if whole { 1.0 } else { 0.5 };
    let chosen = [
        Some(1.0),
        high,
        low,
        below.map(|b| b - step),
        above.map(|b| b + step),
        floor.zip(ceiling).map(|(a, b)| (a + b) / 2.0),
    ]
    .into_iter()
    .flatten()
    .find(|n| fits(*n) && (!whole || n.fract() == 0.0))
    .unwrap_or(1.0);
    if chosen.fract() == 0.0 {
        serde_yaml::Number::from(chosen as i64)
    } else {
        serde_yaml::Number::from(chosen)
    }
}

// ------------------------------------------------------------------ the rules

/// Whether `path` is anything but a path inside the Protocol's folder, by the rule every
/// other reader of a path shares ([`crate::record::path_place`]: no root, no `~`, no
/// address, no climbing out), and with no `..` at all. A path padded with spaces, or
/// with a `\`, a drive letter or a NUL, is not one either: trimmed, or read on another
/// system, it could be a different path.
pub(crate) fn leaves_the_folder(path: &str) -> bool {
    path != path.trim()
        || path.contains(['\\', '\0'])
        || path.as_bytes().get(1) == Some(&b':')
        || !matches!(
            crate::record::path_place(path),
            crate::record::PathPlace::Inside
        )
        || std::path::Path::new(path)
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
}

/// The setting a step runs by, for a refusal that names it.
fn arm(step: &Step) -> Option<&'static str> {
    [
        (step.sql.is_some(), "sql"),
        (step.command.is_some(), "command"),
        (step.op.is_some(), "op"),
        (step.check.is_some(), "check"),
        (step.measure.is_some(), "measure"),
        (step.wait.is_some(), "wait"),
    ]
    .into_iter()
    .find_map(|(set, name)| set.then_some(name))
}

/// The operator `step` runs, by its name without a version.
fn op_name(step: &Step) -> Option<&str> {
    step.op
        .as_deref()
        .map(|op| op.split_once('@').map_or(op, |(name, _)| name).trim())
}

/// A setting of `step`'s `with:`, when it is written.
fn with_setting<'a>(step: &'a Step, key: &str) -> Option<&'a serde_yaml::Value> {
    step.with.as_ref()?.as_mapping()?.get(key)
}

/// Whether `step` publishes: its operator does, or it runs a Protocol that may. A SQL step
/// that writes to a remote address publishes too, and is found from the SQL's reading:
/// see [`refuse_publishing_sql`].
fn publishes(step: &Step) -> bool {
    let Some(name) = op_name(step) else {
        return false;
    };
    if name == "run_protocol" {
        // Anything but a plain `false` may come out true for some item.
        return with_setting(step, "allow_publish")
            .is_some_and(|allow| allow.as_bool() != Some(false));
    }
    step.op
        .as_deref()
        .and_then(|op| crate::operator::resolve(op).ok())
        .is_some_and(|op| op.publishes())
}

/// Whether `step` sends a request body: an `http_fetch` with a `method` other than `GET`.
fn sends_a_body(step: &Step) -> bool {
    op_name(step) == Some("http_fetch")
        && with_setting(step, "method")
            .is_some_and(|method| method.as_str().is_none_or(|m| m != "GET"))
}

/// Whether a list can read the answer `step` gets as "the item isn't there".
fn reports_answer(step: &Step) -> bool {
    step.op
        .as_deref()
        .and_then(|op| crate::operator::resolve(op).ok())
        .is_some_and(|op| op.reports_answer())
}

/// The key of item `value` of a list of typed values: the value itself when it is plain,
/// its `key` field when it is a set of fields. `None` for a value that is neither, and an
/// empty string for a null or a missing field.
fn item_key(value: &serde_yaml::Value, key: &str) -> Option<String> {
    let plain = |v: &serde_yaml::Value| match v {
        serde_yaml::Value::Null => Some(String::new()),
        serde_yaml::Value::Bool(b) => Some(b.to_string()),
        serde_yaml::Value::Number(n) => Some(n.to_string()),
        serde_yaml::Value::String(s) => Some(s.clone()),
        _ => None,
    };
    match value {
        serde_yaml::Value::Mapping(fields) => match fields.get(key) {
            Some(field) => plain(field),
            None => Some(String::new()),
        },
        other => plain(other),
    }
}

/// Refuse a block that breaks a rule on what a block is and what it may hold, naming the
/// block. `block` is an entry of `steps:` that holds steps of its own.
pub(crate) fn validate_block(block: &Step) -> Result<()> {
    let refuse = |what: String| {
        Err(Error::ManifestValidation(format!(
            "block '{}': {what}",
            block.name
        )))
    };
    let steps = block.steps.as_deref().unwrap_or_default();
    if steps.is_empty() {
        return refuse("has no steps".to_string());
    }
    if let Some(arm) = arm(block) {
        return refuse(format!("holds steps, so it can't also have {arm}"));
    }
    if block.for_each.is_none() && block.only_if.is_none() && block.retry.is_none() {
        return refuse(
            "needs for_each, only_if or retry; without one, its steps can stand on their own"
                .to_string(),
        );
    }
    for (set, field) in [
        (block.with.is_some(), "with"),
        (!block.produces.is_empty(), "produces"),
        (!block.depends_on.is_empty(), "depends_on"),
        (!block.preconditions.is_empty(), "preconditions"),
        (block.output.is_some(), "output"),
        (block.timeout_sec.is_some(), "timeout_sec"),
        (block.risk.is_some(), "risk"),
        (block.severity.is_some(), "severity"),
        (block.connection.is_some(), "connection"),
        (!block.extensions.is_empty(), "extensions"),
        (!block.secrets.is_empty(), "secrets"),
    ] {
        if set {
            return refuse(format!(
                "can't have {field}: it goes on a step inside the block"
            ));
        }
    }
    if let Some(inner) = steps.iter().find(|step| step.is_block()) {
        return refuse(format!(
            "can't hold another block ('{}'); an item can run a whole Protocol with run_protocol",
            inner.name
        ));
    }
    if block
        .only_if
        .as_deref()
        .is_some_and(|q| q.trim().is_empty())
    {
        return refuse("only_if is empty: it takes one query that answers yes or no".to_string());
    }

    if let Some(list) = &block.for_each {
        let sources = [
            list.values.is_some(),
            list.table.is_some(),
            list.file.is_some(),
        ];
        if sources.iter().filter(|set| **set).count() != 1 {
            return refuse("for_each takes exactly one of values, table or file".to_string());
        }
        if list.key.trim().is_empty() {
            return refuse("for_each needs key, the column that names each item".to_string());
        }
        if RESERVED_ITEMS_COLUMNS
            .iter()
            .any(|reserved| list.key.eq_ignore_ascii_case(reserved))
        {
            return refuse(format!(
                "for_each key '{}' is reserved for the items table (outcome, failed_step, \
                 message, attempts, asked_at)",
                list.key
            ));
        }
        if list.table.as_deref().is_some_and(|t| t.trim().is_empty()) {
            return refuse("for_each's table is empty".to_string());
        }
        if let Some(file) = list.file.as_deref() {
            if file.trim().is_empty() {
                return refuse("for_each's file is empty".to_string());
            }
            if leaves_the_folder(file) {
                return refuse(
                    "for_each's file is a path inside the Protocol's folder, with no leading / and no .."
                        .to_string(),
                );
            }
        }
        if let Some(values) = &list.values {
            let mut seen = std::collections::HashSet::new();
            for (at, value) in values.iter().enumerate() {
                let item = at + 1;
                if let serde_yaml::Value::Mapping(fields) = value {
                    let mut env_owners: std::collections::HashMap<String, String> =
                        std::collections::HashMap::new();
                    for field_key in fields.keys() {
                        if let Some(col) = field_key.as_str() {
                            if RESERVED_ITEMS_COLUMNS
                                .iter()
                                .any(|reserved| col.eq_ignore_ascii_case(reserved))
                            {
                                return refuse(format!(
                                    "list column '{col}' is reserved for the items table \
                                     (outcome, failed_step, message, attempts, asked_at)"
                                ));
                            }
                            let upper = col.to_ascii_uppercase();
                            for var in [
                                format!("ARC_ITEM_{upper}"),
                                format!("ARC_ITEM_{upper}_FILE"),
                            ] {
                                if let Some(prev) = env_owners.insert(var.clone(), col.to_string())
                                {
                                    return refuse(format!(
                                        "columns '{prev}' and '{col}' both map to environment \
                                         variable '{var}'"
                                    ));
                                }
                            }
                        }
                    }
                }
                let Some(key) = item_key(value, &list.key) else {
                    return refuse(format!(
                        "item {item} of the list is neither a plain value nor a set of fields"
                    ));
                };
                if key.trim().is_empty() {
                    return refuse(format!("item {item} of the list has an empty key"));
                }
                if !seen.insert(key.clone()) {
                    return refuse(format!("item {item} of the list repeats the key '{key}'"));
                }
            }
        }
        if list.pause_sec.is_some_and(|pause| !a_clock_holds(pause)) {
            return refuse("pause_sec is a number of seconds, 0 or more".to_string());
        }
        if !list.not_found.is_empty() && !steps.iter().any(reports_answer) {
            return refuse(
                "not_found needs a step that fetches: http_fetch, opendal_fetch or dlt".to_string(),
            );
        }
        if let Some(measure) = steps.iter().find(|step| step.measure.is_some()) {
            return refuse(format!(
                "can't hold the measure '{}': a measure is one number for the run, so put it after the block",
                measure.name
            ));
        }
        for step in steps {
            for p in &step.produces {
                if crate::asset_kind::default_kind_for_declared_name(&with_tokens(p))
                    == crate::asset_kind::AssetKind::Pattern
                {
                    return refuse(format!(
                        "step '{}' declares a wildcard in produces: '{p}'; declare a folder (such as 'build/{{{{ticker}}}}/') instead",
                        step.name
                    ));
                }
            }
            if let Some(op_ref) = &step.op
                && let Ok(stood) = stand_in(step)
                && let Ok(assets) = crate::operator::assets_for(op_ref, stood.with.as_ref())
            {
                for p in &assets.produces {
                    let kind =
                        assets.kinds.get(p).copied().unwrap_or_else(|| {
                            crate::asset_kind::default_kind_for_declared_name(p)
                        });
                    if kind == crate::asset_kind::AssetKind::Pattern {
                        let original = restore(p);
                        return refuse(format!(
                            "step '{}' declares a wildcard in produces: '{original}'; declare a folder (such as 'build/{{{{ticker}}}}/') instead",
                            step.name
                        ));
                    }
                }
            }
        }
    }

    if let Some(retry) = &block.retry
        && !retry.on.is_empty()
    {
        return refuse(
            "on isn't used here: only a failed check starts a block's retry".to_string(),
        );
    }

    // A list would publish or send once for each item, and a retry once for each try.
    if block.for_each.is_some() || block.retry.is_some() {
        for step in steps {
            if publishes(step) {
                return refuse(format!(
                    "'{}' publishes, so it can't be inside a list or a block with a retry: put it after the block",
                    step.name
                ));
            }
            if sends_a_body(step) {
                return refuse(format!(
                    "'{}' sends a request body, so it can't be inside a list or a block with a retry",
                    step.name
                ));
            }
        }
    }
    Ok(())
}

/// Whether `sec` seconds is a time the clock can count to from now.
fn a_clock_holds(sec: f64) -> bool {
    std::time::Duration::try_from_secs_f64(sec)
        .ok()
        .and_then(|time| std::time::Instant::now().checked_add(time))
        .is_some()
}

/// Refuse a wait that breaks a rule, naming its step. `step` holds a `wait:`.
pub(crate) fn validate_wait(step: &Step) -> Result<()> {
    let Some(wait) = &step.wait else {
        return Ok(());
    };
    let refuse = |what: &str| {
        Err(Error::ManifestValidation(format!(
            "step '{}': {what}",
            step.name
        )))
    };
    let what = &wait.r#for;
    let sources = [
        what.file.is_some(),
        what.url.is_some(),
        what.query.is_some(),
        what.sec.is_some(),
    ];
    if sources.iter().filter(|set| **set).count() != 1 {
        return refuse("wait takes exactly one of file, url, query or sec");
    }
    if what.url.is_none() && (what.json.is_some() || !what.headers_env.is_empty()) {
        return refuse("wait takes json and headers_env only with url");
    }
    for (text, name) in [
        (&what.file, "file"),
        (&what.url, "url"),
        (&what.query, "query"),
    ] {
        if text.as_deref().is_some_and(|t| t.trim().is_empty()) {
            return refuse(&format!("wait's {name} is empty"));
        }
    }
    // An address that starts with a `{{column}}` is read once its item is known.
    if what.url.as_deref().is_some_and(|url| {
        let url = url.trim_start();
        !url.starts_with("{{")
            && !["http://", "https://"].iter().any(|scheme| {
                url.get(..scheme.len())
                    .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
            })
    }) {
        return refuse("wait's url is an address that starts http:// or https://");
    }
    if what.file.as_deref().is_some_and(leaves_the_folder) {
        return refuse(
            "wait's file is a path inside the Protocol's folder, with no leading / and no ..",
        );
    }
    if what
        .json
        .as_ref()
        .is_some_and(|json| json.path.trim().is_empty())
    {
        return refuse("wait's json needs path, the keys to the value joined by dots");
    }
    crate::operator::validate_wait_headers_env(
        &format!("step '{}': wait", step.name),
        &what.headers_env,
    )?;
    let positive = |value: Option<f64>| value.is_none_or(|v| v.is_finite() && v > 0.0);
    if let Some(sec) = what.sec {
        if !sec.is_finite() || sec < 0.0 {
            return refuse("wait's sec is a number of seconds, 0 or more");
        }
        if wait.every_sec.is_some() || wait.at_most_sec.is_some() {
            return refuse(
                "a wait for sec is a fixed pause, so it takes neither every_sec nor at_most_sec",
            );
        }
    } else {
        if wait.at_most_sec.is_none() {
            return refuse("wait needs at_most_sec, the longest it may take");
        }
        if !positive(wait.at_most_sec) || !positive(wait.every_sec) {
            return refuse("wait's every_sec and at_most_sec are numbers of seconds above 0");
        }
        if !wait.at_most_sec.is_some_and(a_clock_holds) {
            return refuse("wait's at_most_sec is longer than a run can last");
        }
    }
    for (set, field) in [
        (step.with.is_some(), "with"),
        (!step.produces.is_empty(), "produces"),
        (!step.preconditions.is_empty(), "preconditions"),
        (step.output.is_some(), "output"),
        (step.retry.is_some(), "retry"),
        (step.timeout_sec.is_some(), "timeout_sec"),
        (step.connection.is_some(), "connection"),
        (!step.secrets.is_empty(), "secrets"),
    ] {
        if set {
            return refuse(&format!("a wait can't have {field}"));
        }
    }
    Ok(())
}

/// Split a possibly dot-qualified, possibly double-quoted SQL table name into its raw
/// parts (each preserving its quotes if present). Returns `None` for an empty name, an
/// empty part (`a..b`), or unbalanced quotes.
fn split_table_ident_parts(table: &str) -> Option<Vec<String>> {
    let mut parts: Vec<String> = Vec::new();
    let mut part = String::new();
    let mut quoted = false;
    for c in table.trim().chars() {
        match c {
            '"' => {
                quoted = !quoted;
                part.push(c);
            }
            '.' if !quoted => parts.push(std::mem::take(&mut part)),
            _ => part.push(c),
        }
    }
    parts.push(part);
    if quoted || parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    Some(parts)
}

/// Strip outer SQL double quotes from one identifier component and unescape `""` -> `"`.
fn unquote_ident_part(part: &str) -> String {
    if part.len() >= 2 && part.starts_with('"') && part.ends_with('"') {
        part[1..part.len() - 1].replace("\"\"", "\"")
    } else {
        part.to_string()
    }
}

/// Parse a SQL table name into unquoted components, matching [`list_table_query`].
pub(crate) fn parse_table_ident_parts(table: &str) -> Option<Vec<String>> {
    split_table_ident_parts(table)
        .map(|parts| parts.into_iter().map(|p| unquote_ident_part(&p)).collect())
}

/// Normalise a local DuckDB table identifier for collision checks: unquotes `"..."`
/// components the same way [`list_table_query`] reads them, lowercases each component,
/// and strips a leading `main.` schema qualifier when two components are present.
pub(crate) fn normalize_local_table_ident(table: &str) -> String {
    if let Some(parts) = parse_table_ident_parts(table) {
        let lower: Vec<String> = parts.into_iter().map(|p| p.to_lowercase()).collect();
        if lower.len() == 2 && lower[0] == "main" {
            return lower[1].clone();
        }
        return lower.join(".");
    }
    let lower = table.trim().to_lowercase();
    lower.strip_prefix("main.").unwrap_or(&lower).to_string()
}

/// The query that reads a list's `table`, for the readers that ask which database it is
/// on. Each part of the name between dots is quoted unless it already is, so a name SQL
/// would need quoted (`load-prices_items`, `2024_items`, `order`) reads as the table it
/// names. `None` for an empty name or one with an empty part (`a..b`).
pub(crate) fn list_table_query(table: &str) -> Option<String> {
    let parts = split_table_ident_parts(table)?;
    let name: Vec<String> = parts
        .into_iter()
        .map(|part| {
            // Quotes are balanced by here, so a part that opens with one is a quoted name.
            if part.starts_with('"') && part.ends_with('"') {
                part
            } else {
                format!("\"{}\"", part.replace('"', "\"\""))
            }
        })
        .collect();
    Some(format!("SELECT * FROM {}", name.join(".")))
}

/// The table a list keeps one row for each item in: `<block>_items`.
pub(crate) fn items_table(block: &str) -> String {
    format!("{block}_items")
}

/// Refuse a SQL step that writes to a remote address from inside a list or a block with a
/// retry, as [`validate_block`] refuses an operator that publishes. It is asked once the
/// Protocol's SQL has been read, since only the SQL says where a step writes.
pub(crate) fn refuse_publishing_sql(
    manifest: &Manifest,
    graph: &crate::asset::AssetGraph,
) -> Result<()> {
    for block in manifest.blocks() {
        if block.for_each.is_none() && block.retry.is_none() {
            continue;
        }
        for step in block.steps.as_deref().unwrap_or_default() {
            if step.sql.is_some()
                && graph
                    .steps
                    .get(&step.name)
                    .is_some_and(crate::check::creates_remote_url)
            {
                return Err(Error::ManifestValidation(format!(
                    "block '{}': '{}' publishes, so it can't be inside a list or a block with a retry: put it after the block",
                    block.name, step.name
                )));
            }
        }
    }
    Ok(())
}

/// Refuse a conditional block (`only_if:`) that makes an asset an ordinary step outside
/// conditional blocks also makes, or that changes/destroys an asset created outside that
/// block. When a block flips from yes to no on a later run, the outer creator has already
/// been passed and skipped as clean, so the block's rows or table would stay behind in
/// place. Two conditional blocks may still both create the same table or file (if both say
/// yes in one run, the second fails before its steps start).
pub(crate) fn refuse_conditional_outer_asset_writes(
    manifest: &Manifest,
    graph: &crate::asset::AssetGraph,
) -> Result<()> {
    use std::collections::{BTreeMap, BTreeSet};

    let asset_kind = |sa: &crate::asset::StepAssets, asset: &str| {
        sa.declared_kind
            .get(asset)
            .copied()
            .unwrap_or(crate::asset_kind::AssetKind::Table)
    };

    let mut creators: Vec<(&str, crate::asset_kind::AssetKind, &str, Option<&str>)> = Vec::new();
    let mut through_creators: BTreeMap<String, Vec<(&str, Option<&str>)>> = BTreeMap::new();
    for leaf in manifest.leaves() {
        let Some(sa) = graph.steps.get(&leaf.name) else {
            continue;
        };
        let cond_block = manifest
            .block_of(&leaf.name)
            .filter(|b| b.only_if.is_some())
            .map(|b| b.name.as_str());
        for asset in &sa.creates {
            creators.push((
                asset.as_str(),
                asset_kind(sa, asset),
                leaf.name.as_str(),
                cond_block,
            ));
        }
        for table in &sa.through_creates {
            through_creators
                .entry(table.clone())
                .or_default()
                .push((leaf.name.as_str(), cond_block));
        }
    }

    for block in manifest.blocks() {
        if block.only_if.is_none() {
            continue;
        }
        let mut created_in_block: Vec<(&str, crate::asset_kind::AssetKind)> = Vec::new();
        let mut through_created_in_block: BTreeSet<String> = BTreeSet::new();
        for inner in block.steps.as_deref().unwrap_or_default() {
            let Some(sa) = graph.steps.get(&inner.name) else {
                continue;
            };
            for asset in &sa.creates {
                let kind = asset_kind(sa, asset);
                if let Some((_, _, outer_step, _)) =
                    creators.iter().find(|(other, other_kind, _, owner_block)| {
                        owner_block.is_none()
                            && crate::asset::assets_match(asset, kind, other, *other_kind)
                    })
                {
                    let written = sa.as_written(asset);
                    return Err(Error::ManifestValidation(format!(
                        "block '{}': step '{}' makes '{written}', which step '{outer_step}' \
                         also makes outside a conditional block; put '{outer_step}' in an \
                         opposite conditional block or write a separate table or file",
                        block.name, inner.name
                    )));
                }
                created_in_block.push((asset.as_str(), kind));
            }
            for table in &sa.through_creates {
                if let Some((outer_step, _)) = through_creators
                    .get(table)
                    .into_iter()
                    .flatten()
                    .find(|(_, owner_block)| owner_block.is_none())
                {
                    return Err(Error::ManifestValidation(format!(
                        "block '{}': step '{}' makes '{table}', which step '{outer_step}' \
                         also makes outside a conditional block; put '{outer_step}' in an \
                         opposite conditional block or write a separate table or file",
                        block.name, inner.name
                    )));
                }
                through_created_in_block.insert(table.clone());
            }
            for asset in sa.changes.iter().chain(&sa.destroys) {
                let kind = asset_kind(sa, asset);
                if created_in_block.iter().any(|(created, created_kind)| {
                    crate::asset::assets_match(asset, kind, created, *created_kind)
                }) {
                    continue;
                }
                if let Some((_, _, outer_step, _)) =
                    creators.iter().find(|(other, other_kind, _, owner_block)| {
                        *owner_block != Some(block.name.as_str())
                            && crate::asset::assets_match(asset, kind, other, *other_kind)
                    })
                {
                    let written = sa.as_written(asset);
                    return Err(Error::ManifestValidation(format!(
                        "block '{}': step '{}' changes '{written}', which step '{outer_step}' \
                         makes outside the block; build a new table in the block instead of \
                         modifying '{written}' in place",
                        block.name, inner.name
                    )));
                }
            }
            for table in sa.through_changes.iter().chain(&sa.through_destroys) {
                if through_created_in_block.contains(table) {
                    continue;
                }
                if let Some((outer_step, _)) = through_creators
                    .get(table)
                    .into_iter()
                    .flatten()
                    .find(|(_, owner_block)| *owner_block != Some(block.name.as_str()))
                {
                    return Err(Error::ManifestValidation(format!(
                        "block '{}': step '{}' changes '{table}', which step '{outer_step}' \
                         makes outside the block; build a new table in the block instead of \
                         modifying '{table}' in place",
                        block.name, inner.name
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Refuse list-table and list-output clashes once the asset graph has been built:
/// - any leaf step that creates/produces a `for_each` block's `<block>_items` table;
/// - any inner step of a `for_each` block that reads its own block's `<block>_items` table
///   (the table is written only after the list finishes); and
/// - any inner step of a `for_each` block that writes a literal file or directory without
///   an item column (catching SQL `COPY ... TO 'file'` and `assets:` overrides in addition
///   to `validate_block`'s load-time check).
pub(crate) fn refuse_list_table_clashes(
    manifest: &Manifest,
    graph: &crate::asset::AssetGraph,
) -> Result<()> {
    let list_blocks: Vec<(&Step, String)> = manifest
        .blocks()
        .filter(|b| b.for_each.is_some())
        .map(|b| (b, items_table(&b.name).to_lowercase()))
        .collect();
    if list_blocks.is_empty() {
        return Ok(());
    }
    for (block, reserved_table) in &list_blocks {
        if let Some(src_table) = block.for_each.as_ref().and_then(|f| f.table.as_deref())
            && normalize_local_table_ident(src_table) == *reserved_table
        {
            let display = items_table(&block.name);
            return Err(Error::ManifestValidation(format!(
                "block '{}' reads its list from '{src_table}', which clashes with its own \
                 items table '{display}'",
                block.name
            )));
        }
    }
    let strip_main = |name: &str| {
        let lower = name.trim().to_lowercase();
        lower.strip_prefix("main.").unwrap_or(&lower).to_string()
    };
    for leaf in manifest.leaves() {
        let Some(sa) = graph.steps.get(&leaf.name) else {
            continue;
        };
        for (block, reserved_table) in &list_blocks {
            if sa.produces.iter().any(|p| {
                strip_main(p) == *reserved_table
                    && sa.declared_kind.get(p).copied().unwrap_or(AssetKind::Table)
                        == AssetKind::Table
            }) {
                let display = items_table(&block.name);
                return Err(Error::ManifestValidation(format!(
                    "step '{}' makes '{display}', which is reserved for block '{}'s items table",
                    leaf.name, block.name
                )));
            }
        }
        if let Some(block) = manifest
            .block_of(&leaf.name)
            .filter(|b| b.for_each.is_some())
        {
            let own_table = items_table(&block.name).to_lowercase();
            if sa.reads.iter().any(|r| strip_main(r) == own_table) {
                let display = items_table(&block.name);
                return Err(Error::ManifestValidation(format!(
                    "step '{}' reads '{display}', which block '{}' writes only after its items \
                     finish: move it after the block",
                    leaf.name, block.name
                )));
            }
            let key = &block.for_each.as_ref().unwrap().key;
            for created in &sa.creates {
                let kind = sa
                    .declared_kind
                    .get(created)
                    .copied()
                    .unwrap_or(AssetKind::Table);
                if matches!(kind, AssetKind::File | AssetKind::Directory) {
                    let written = sa.as_written(created);
                    return Err(Error::ManifestValidation(format!(
                        "step '{}' writes {written} for each item: use a column in its path, \
                         such as {{{{{key}}}}}",
                        leaf.name
                    )));
                }
                // An operator inside a list that writes a literal local table (with no
                // `{{column}}`, which `over_items` turns into a `*` pattern on the table
                // name) would overwrite the same table on every item and keep only the
                // last item's rows.
                if kind == AssetKind::Table && leaf.op.is_some() && !created.contains('*') {
                    let written = sa.as_written(created);
                    return Err(Error::ManifestValidation(format!(
                        "step '{}' writes table '{written}' for each item: use a column in its \
                         name, such as {{{{{key}}}}}",
                        leaf.name
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Refuse any SQL or check step inside a `for_each` list whose SQL file contains a
/// `{{column}}` placeholder outside a quoted string literal.
pub(crate) fn refuse_list_sql_placeholders_outside_quotes(
    manifest: &Manifest,
    dir: &Path,
    engine: Option<&dyn crate::engine::Engine>,
) -> Result<()> {
    for block in manifest.blocks() {
        if block.for_each.is_none() {
            continue;
        }
        for inner in block.steps.as_deref().unwrap_or_default() {
            let Some(sql_file) = inner.sql_file() else {
                continue;
            };
            let Ok(sql_text) = std::fs::read_to_string(dir.join(sql_file)) else {
                continue;
            };
            if placeholders(&sql_text).is_empty() {
                continue;
            }
            let conn_type =
                crate::connection::resolved_step_connection(manifest, inner).map(|(_, kind)| kind);
            refuse_sql_placeholders_outside_quotes(&inner.name, &sql_text, engine, conn_type)?;
        }
    }
    Ok(())
}

/// Like [`refuse_list_sql_placeholders_outside_quotes`], for read-only callers such as
/// [`crate::protocol_reading::read_protocol`]: uses `duckdb` when available for DuckDB
/// SQL, and falls back to `sqlparser` when no DuckDB 2 executable answers or when the
/// manifest targets a non-DuckDB engine.
pub(crate) fn refuse_list_sql_placeholders_outside_quotes_with_duckdb(
    manifest: &Manifest,
    dir: &Path,
    duckdb: Option<&Path>,
) -> Result<()> {
    let is_duckdb_engine = manifest.engine.eq_ignore_ascii_case("duckdb");
    for block in manifest.blocks() {
        if block.for_each.is_none() {
            continue;
        }
        for inner in block.steps.as_deref().unwrap_or_default() {
            let Some(sql_file) = inner.sql_file() else {
                continue;
            };
            let Ok(sql_text) = std::fs::read_to_string(dir.join(sql_file)) else {
                continue;
            };
            if placeholders(&sql_text).is_empty() {
                continue;
            }
            let conn_type =
                crate::connection::resolved_step_connection(manifest, inner).map(|(_, kind)| kind);
            if let Some(c) = passthrough_tokenizer_connection(conn_type) {
                let _ = scan_passthrough_sql_literals(&inner.name, &sql_text, c, true)?;
                continue;
            }
            if is_duckdb_engine {
                let prog = match duckdb {
                    Some(path) => crate::engine::DuckDbProgram::Given(path.to_path_buf()),
                    None => crate::engine::duckdb_program()
                        .unwrap_or(crate::engine::DuckDbProgram::SearchPath),
                };
                if let Ok(file_tokens) =
                    crate::duckdb_tokens::shared_tokens(&prog, sql_text.as_bytes())
                {
                    check_duckdb_tokens_placeholders_outside_quotes(&inner.name, &file_tokens)?;
                    continue;
                }
            }
            let _ = scan_passthrough_sql_literals(
                &inner.name,
                &sql_text,
                crate::connection::ConnectionType::Postgres,
                true,
            )?;
        }
    }
    Ok(())
}

/// Internal state tables managed by arc in `main` that list SQL steps may never write
/// or replace.
pub(crate) const RESERVED_INTERNAL_TABLES: &[&str] = &["_arcform_state", "_arcform_runs"];

/// Whether `name` (normalised or raw) matches one of arc's reserved internal tables.
pub(crate) fn is_reserved_internal_table(name: &str) -> bool {
    let norm = normalize_local_table_ident(name);
    RESERVED_INTERNAL_TABLES.contains(&norm.as_str())
}

/// Refuse statements in a list SQL step that would redirect DuckDB's active database,
/// schema, or `search_path` out of `_arcform_item` (`USE`, `SET`/`RESET` of
/// `search_path`/`schema`/`current_schema`/`default_schema`, `PRAGMA search_path`/`schema`,
/// `ALTER ... SET SCHEMA`, or `CALL set_search_path(...)`).
pub(crate) fn refuse_list_sql_isolation_escape(
    step_name: &str,
    sql: &str,
    for_validation: bool,
) -> Result<()> {
    let make_err = |msg: String| {
        if for_validation {
            Error::ManifestValidation(msg)
        } else {
            Error::BlockFailed {
                step: step_name.to_string(),
                reason: msg,
            }
        }
    };
    let (batches, _) = crate::engine::cli_batches_and_commands(sql.as_bytes());
    for batch in &batches {
        let normalized = crate::engine::strip_unicode_spaces(&batch.text);
        let batch_sql = String::from_utf8_lossy(&normalized);
        for (start, end) in crate::introspect::statement_byte_ranges(&batch_sql) {
            let Some(stmt) = batch_sql.get(start..end) else {
                continue;
            };
            let unwrapped = unwrap_stmt_prefixes(stmt);
            if unwrapped.is_plain_explain {
                continue;
            }
            let words = unwrapped.words();
            let Some(&first) = words.first() else {
                continue;
            };
            let f = first;
            if f == "use" {
                return Err(make_err(format!(
                    "step '{step_name}' uses USE inside a list, which would redirect writes out \
                     of the item's private schema"
                )));
            }
            if f == "set" || f == "reset" {
                let mut idx = 1;
                if words
                    .get(idx)
                    .is_some_and(|w| matches!(*w, "local" | "global" | "session"))
                {
                    idx += 1;
                }
                if words.get(idx).is_some_and(|w| {
                    matches!(
                        *w,
                        "search_path" | "schema" | "current_schema" | "default_schema"
                    )
                }) {
                    return Err(make_err(format!(
                        "step '{step_name}' changes the schema or search_path inside a list, \
                         which would redirect writes out of the item's private schema"
                    )));
                }
            }
            if f == "pragma"
                && words.get(1).is_some_and(|w| {
                    matches!(
                        *w,
                        "search_path" | "schema" | "current_schema" | "default_schema"
                    )
                })
            {
                return Err(make_err(format!(
                    "step '{step_name}' changes the schema or search_path inside a list, which \
                     would redirect writes out of the item's private schema"
                )));
            }
            if f == "call"
                && words
                    .get(1)
                    .is_some_and(|w| *w == "set_search_path" || *w == "set_schema")
            {
                return Err(make_err(format!(
                    "step '{step_name}' changes the schema or search_path inside a list, which \
                     would redirect writes out of the item's private schema"
                )));
            }
            if f == "alter"
                && words
                    .windows(2)
                    .any(|pair| pair[0] == "set" && pair[1] == "schema")
            {
                return Err(make_err(format!(
                    "step '{step_name}' uses ALTER ... SET SCHEMA inside a list, which would \
                     move an item's private relation into a shared schema"
                )));
            }
        }
    }
    Ok(())
}

/// A word or `.` qualifier separator emitted by [`unwrap_stmt_prefixes`].
#[derive(Debug, PartialEq, Eq)]
enum StmtPiece {
    Word(String),
    Dot,
}

/// Result of stripping leading interleaved `EXPLAIN [(options)] [ANALYZE|ANALYSE]` and
/// `PREPARE <name> [(types)] AS` wrappers from a single SQL statement.
struct UnwrappedStmt {
    pieces: Vec<StmtPiece>,
    is_plain_explain: bool,
    is_prepared: bool,
}

impl UnwrappedStmt {
    fn words(&self) -> Vec<&str> {
        self.pieces
            .iter()
            .filter_map(|p| match p {
                StmtPiece::Word(w) => Some(w.as_str()),
                StmtPiece::Dot => None,
            })
            .collect()
    }

    fn first_word(&self) -> Option<&str> {
        self.pieces.iter().find_map(|p| match p {
            StmtPiece::Word(w) => Some(w.as_str()),
            StmtPiece::Dot => None,
        })
    }
}

/// Tokenise a single statement into lightweight punctuation, word, and string-literal
/// pieces (skipping comments and whitespace) and strip any leading interleaved
/// `EXPLAIN [(options)] [ANALYZE|ANALYSE]` and `PREPARE <name> [(types)] AS` wrappers.
fn unwrap_stmt_prefixes(stmt: &str) -> UnwrappedStmt {
    #[derive(Debug)]
    enum Tok {
        LParen,
        RParen,
        Comma,
        Dot,
        Word(String),
        StringLit(String),
    }

    let normalized = crate::engine::strip_unicode_spaces(stmt.as_bytes());
    let stmt_cow = String::from_utf8_lossy(&normalized);
    let stmt = stmt_cow.as_ref();
    let bytes = stmt.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let (end, is_comment) = crate::introspect::next_piece(bytes, i);
        if is_comment {
            i = end;
            continue;
        }
        match bytes[i] {
            b'(' => toks.push(Tok::LParen),
            b')' => toks.push(Tok::RParen),
            b',' => toks.push(Tok::Comma),
            b'.' => toks.push(Tok::Dot),
            b'\'' => {
                let inner = stmt.get(i + 1..end.saturating_sub(1)).unwrap_or("");
                toks.push(Tok::StringLit(inner.to_lowercase()));
            }
            b'"' | b'`' => {
                toks.push(Tok::Word(
                    unquote_duckdb_ident(&stmt[i..end]).to_lowercase(),
                ));
            }
            b if crate::engine::is_tag_byte(b, true) || b.is_ascii_digit() => {
                toks.push(Tok::Word(stmt[i..end].to_lowercase()));
            }
            _ => {}
        }
        i = end;
    }

    let skip_paren_group = |pos: usize| -> Option<usize> {
        if !matches!(toks.get(pos), Some(Tok::LParen)) {
            return None;
        }
        let mut depth = 0usize;
        for (j, tok) in toks.iter().enumerate().skip(pos) {
            match tok {
                Tok::LParen => depth += 1,
                Tok::RParen => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(j + 1);
                    }
                }
                _ => {}
            }
        }
        None
    };

    let mut pos = 0usize;
    let mut is_plain_explain = false;
    let mut is_prepared = false;
    while pos < toks.len() {
        match &toks[pos] {
            Tok::Word(w) if w == "explain" => {
                pos += 1;
                let mut analyze = false;
                if let Some(after_group) = skip_paren_group(pos) {
                    // Inspect top-level comma-separated options inside `EXPLAIN (...)`.
                    let mut depth = 0usize;
                    let mut item_start = pos + 1;
                    let group_end = after_group - 1;
                    let mut check_option = |start: usize, end: usize| {
                        if let Some(Tok::Word(opt)) = toks.get(start)
                            && (opt == "analyze" || opt == "analyse")
                        {
                            let off = match toks.get(start + 1) {
                                Some(Tok::Word(v) | Tok::StringLit(v)) if start + 1 < end => {
                                    matches!(v.as_str(), "false" | "0" | "f" | "no" | "n" | "off")
                                }
                                _ => false,
                            };
                            if !off {
                                analyze = true;
                            }
                        }
                    };
                    for (k, tok) in toks.iter().enumerate().take(group_end).skip(pos + 1) {
                        match tok {
                            Tok::LParen => depth += 1,
                            Tok::RParen => depth = depth.saturating_sub(1),
                            Tok::Comma if depth == 0 => {
                                check_option(item_start, k);
                                item_start = k + 1;
                            }
                            _ => {}
                        }
                    }
                    check_option(item_start, group_end);
                    pos = after_group;
                }
                if let Some(Tok::Word(w2)) = toks.get(pos)
                    && (w2 == "analyze" || w2 == "analyse")
                {
                    analyze = true;
                    pos += 1;
                }
                if !analyze {
                    is_plain_explain = true;
                }
            }
            Tok::Word(w) if w == "prepare" => {
                is_prepared = true;
                pos = (pos + 2).min(toks.len());
                if let Some(after_group) = skip_paren_group(pos) {
                    pos = after_group;
                }
                if let Some(Tok::Word(w2)) = toks.get(pos)
                    && w2 == "as"
                {
                    pos += 1;
                }
            }
            _ => break,
        }
    }

    let pieces = toks[pos..]
        .iter()
        .filter_map(|t| match t {
            Tok::Word(w) => Some(StmtPiece::Word(w.clone())),
            Tok::Dot => Some(StmtPiece::Dot),
            _ => None,
        })
        .collect();
    UnwrappedStmt {
        pieces,
        is_plain_explain,
        is_prepared,
    }
}

/// Scope of a `DROP` statement for `temp`-first resolution in list SQL lifetime checks.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum DropScope {
    #[default]
    Any,
    TempOnly,
    PersistentOnly,
}

/// DDL lifetime effect of a single statement for `surviving_item_sql_tables` and
/// `refuse_list_block_sql_rules`.
#[derive(Debug, Default, PartialEq, Eq)]
struct StmtLifetime {
    is_temp_create: bool,
    rename_pair: Option<(String, String)>,
    created_scratch: Option<String>,
    dropped_tables: Vec<String>,
    drop_scope: DropScope,
}

/// Remove `norm` from `temps`/`persistent` following DuckDB's `temp`-first resolution
/// order and any explicit `TEMP`/`PERSISTENT` drop modifier.
fn remove_dropped_from_sets(
    norm: &str,
    scope: DropScope,
    persistent: &mut BTreeSet<String>,
    temps: &mut BTreeSet<String>,
) {
    match scope {
        DropScope::TempOnly => {
            temps.remove(norm);
        }
        DropScope::PersistentOnly => {
            persistent.remove(norm);
        }
        DropScope::Any => {
            if !temps.remove(norm) {
                persistent.remove(norm);
            }
        }
    }
}

/// Remove `norm` from `temps`/`surviving` following DuckDB's `temp`-first resolution
/// order and any explicit `TEMP`/`PERSISTENT` drop modifier.
fn remove_dropped_from_map(
    norm: &str,
    scope: DropScope,
    surviving: &mut HashMap<String, String>,
    temps: &mut BTreeSet<String>,
) {
    match scope {
        DropScope::TempOnly => {
            temps.remove(norm);
        }
        DropScope::PersistentOnly => {
            surviving.remove(norm);
        }
        DropScope::Any => {
            if !temps.remove(norm) {
                surviving.remove(norm);
            }
        }
    }
}

/// Classify an already-unwrapped statement's DDL lifetime effect for
/// `refuse_list_block_sql_rules` and `surviving_item_sql_tables`: whether it creates a
/// `TEMP`/`TEMPORARY` relation, renames `old -> new`, or creates/drops unqualified
/// `__arc_*` scratch relations (which `introspect` routes into `stmt.internal`).
fn classify_unwrapped_lifetime(unwrapped: &UnwrappedStmt) -> StmtLifetime {
    if unwrapped.is_plain_explain {
        return StmtLifetime::default();
    }
    let pieces = &unwrapped.pieces;
    let word_at = |idx: usize| -> Option<&str> {
        match pieces.get(idx) {
            Some(StmtPiece::Word(w)) => Some(w.as_str()),
            _ => None,
        }
    };
    let is_dot = |idx: usize| matches!(pieces.get(idx), Some(StmtPiece::Dot));
    let Some(first) = word_at(0) else {
        return StmtLifetime::default();
    };
    if first == "create" {
        let mut idx = 1;
        if word_at(idx) == Some("or") && word_at(idx + 1) == Some("replace") {
            idx += 2;
        }
        let is_temp_create = matches!(word_at(idx), Some("temp" | "temporary"));
        if is_temp_create || word_at(idx) == Some("persistent") {
            idx += 1;
        }
        let mut created_scratch = None;
        if matches!(word_at(idx), Some("table" | "view")) {
            idx += 1;
            if word_at(idx) == Some("if")
                && word_at(idx + 1) == Some("not")
                && word_at(idx + 2) == Some("exists")
            {
                idx += 3;
            }
            if let Some(name) = word_at(idx)
                && !is_dot(idx + 1)
                && name.starts_with(crate::introspect::SCRATCH_PREFIX)
            {
                created_scratch = Some(name.to_string());
            }
        }
        return StmtLifetime {
            is_temp_create,
            created_scratch,
            ..StmtLifetime::default()
        };
    }
    if first == "drop" {
        let mut idx = 1;
        let drop_scope = match word_at(idx) {
            Some("temp" | "temporary") => {
                idx += 1;
                DropScope::TempOnly
            }
            Some("persistent") => {
                idx += 1;
                DropScope::PersistentOnly
            }
            _ => DropScope::Any,
        };
        if matches!(word_at(idx), Some("table" | "view")) {
            idx += 1;
            if word_at(idx) == Some("if") && word_at(idx + 1) == Some("exists") {
                idx += 2;
            }
            let mut dropped_tables = Vec::new();
            while idx < pieces.len() {
                if matches!(word_at(idx), Some("cascade" | "restrict")) {
                    break;
                }
                if let Some(name) = word_at(idx) {
                    idx += 1;
                    let mut qualified = false;
                    while is_dot(idx) {
                        qualified = true;
                        idx += 1;
                        if word_at(idx).is_some() {
                            idx += 1;
                        }
                    }
                    if !qualified {
                        dropped_tables.push(name.to_string());
                    }
                } else {
                    idx += 1;
                }
            }
            return StmtLifetime {
                dropped_tables,
                drop_scope,
                ..StmtLifetime::default()
            };
        }
    }
    if first == "alter" && matches!(word_at(1), Some("table" | "view")) {
        let mut idx = 2;
        if word_at(idx) == Some("if") && word_at(idx + 1) == Some("exists") {
            idx += 2;
        }
        if let Some(old_name) = word_at(idx)
            && !is_dot(idx + 1)
            && word_at(idx + 1) == Some("rename")
            && word_at(idx + 2) == Some("to")
            && let Some(new_name) = word_at(idx + 3)
            && !is_dot(idx + 4)
        {
            return StmtLifetime {
                rename_pair: Some((old_name.to_string(), new_name.to_string())),
                ..StmtLifetime::default()
            };
        }
    }
    StmtLifetime::default()
}

/// Classify a statement's DDL lifetime effect for `refuse_list_block_sql_rules` and
/// `surviving_item_sql_tables`.
fn classify_stmt_lifetime(stmt: &str) -> StmtLifetime {
    classify_unwrapped_lifetime(&unwrap_stmt_prefixes(stmt))
}

/// Return `(table_lower -> producer_step_name)` for persistent unqualified local tables
/// created by a list block's `sql:` steps that survive to the end of the item. Excludes
/// `TEMP`/`TEMPORARY` creations and retires tables dropped or renamed away by later
/// statements in the block.
pub(crate) fn surviving_item_sql_tables(
    inner_steps: &[Step],
    raw_sql_files: &HashMap<String, String>,
    step_sqls: &std::collections::BTreeMap<String, crate::introspect::StepSql>,
    graph: &crate::asset::AssetGraph,
) -> HashMap<String, String> {
    let mut surviving: HashMap<String, String> = HashMap::new();
    for inner in inner_steps {
        if inner.sql.is_none() {
            continue;
        }
        let raw_sql = raw_sql_files.get(&inner.name).map(String::as_str);
        if let Some(step_sql) = step_sqls.get(&inner.name) {
            let mut step_temps: BTreeSet<String> = BTreeSet::new();
            for (stmt_idx, stmt) in step_sql.statements.iter().enumerate() {
                let stmt_slice = raw_sql.and_then(|src| {
                    step_sql
                        .byte_ranges
                        .get(stmt_idx)
                        .and_then(|r| *r)
                        .and_then(|(s, e)| src.get(s..e))
                });
                let lifetime = stmt_slice.map(classify_stmt_lifetime).unwrap_or_default();
                let mut dropped: BTreeSet<String> =
                    stmt.destroys.iter().map(|d| d.to_lowercase()).collect();
                dropped.extend(lifetime.dropped_tables);
                for norm in dropped {
                    remove_dropped_from_map(
                        &norm,
                        lifetime.drop_scope,
                        &mut surviving,
                        &mut step_temps,
                    );
                }
                let mut renamed_target: Option<String> = None;
                if let Some((old_norm, new_norm)) = lifetime.rename_pair {
                    if step_temps.remove(&old_norm) {
                        step_temps.insert(new_norm.clone());
                    } else if surviving.remove(&old_norm).is_some() {
                        surviving.insert(new_norm.clone(), inner.name.clone());
                    }
                    renamed_target = Some(new_norm);
                }
                if let Some(scratch) = lifetime.created_scratch {
                    if lifetime.is_temp_create {
                        step_temps.insert(scratch);
                    } else {
                        surviving.insert(scratch, inner.name.clone());
                    }
                }
                for created in &stmt.creates {
                    if stmt.kinds.get(created).copied().unwrap_or(AssetKind::Table)
                        == AssetKind::Table
                    {
                        let norm = created.to_lowercase();
                        if renamed_target.as_deref() == Some(norm.as_str()) {
                            continue;
                        }
                        if lifetime.is_temp_create {
                            step_temps.insert(norm);
                        } else {
                            surviving.insert(norm, inner.name.clone());
                        }
                    }
                }
            }
        } else if let Some(sa) = graph.steps.get(&inner.name) {
            for created in &sa.creates {
                if sa
                    .declared_kind
                    .get(created)
                    .copied()
                    .unwrap_or(AssetKind::Table)
                    == AssetKind::Table
                {
                    let norm = created.to_lowercase();
                    if !sa.destroys.contains(&norm) {
                        surviving.insert(norm, inner.name.clone());
                    }
                }
            }
        }
    }
    surviving.retain(|name, _| !name.starts_with(crate::introspect::SCRATCH_PREFIX));
    surviving
}

/// Table names (lowercased) that a SQL step creates only as `TEMP`/`TEMPORARY`
/// (including `TEMP` tables renamed within the step), with no persistent creation or
/// rename of a non-temp source to that name.
fn temp_only_sql_tables(step_sql: &crate::introspect::StepSql, raw_sql: &str) -> BTreeSet<String> {
    let mut temp_names: BTreeSet<String> = BTreeSet::new();
    let mut persistent_names: BTreeSet<String> = BTreeSet::new();
    for (stmt_idx, stmt) in step_sql.statements.iter().enumerate() {
        let lifetime = step_sql
            .byte_ranges
            .get(stmt_idx)
            .and_then(|r| *r)
            .and_then(|(s, e)| raw_sql.get(s..e))
            .map(classify_stmt_lifetime)
            .unwrap_or_default();
        let mut renamed_target: Option<String> = None;
        if let Some((old_norm, new_norm)) = lifetime.rename_pair {
            if temp_names.contains(&old_norm) {
                temp_names.insert(new_norm.clone());
            } else {
                persistent_names.insert(new_norm.clone());
            }
            renamed_target = Some(new_norm);
        }
        for created in &stmt.creates {
            let norm = created.to_lowercase();
            if renamed_target.as_deref() == Some(norm.as_str()) {
                continue;
            }
            if lifetime.is_temp_create {
                temp_names.insert(norm);
            } else {
                persistent_names.insert(norm);
            }
        }
    }
    temp_names.difference(&persistent_names).cloned().collect()
}

/// Normalise a table name produced by `step_name` outside a list block for collision
/// checks. SQL-discovered names in `AssetGraph` are already unquoted single-component
/// identifiers (preserving literal dots such as `"main.prices"`), whereas operator/command
/// steps and explicit YAML `produces:` entries are parsed as SQL/manifest identifiers so
/// `main.orders` strips its schema prefix.
pub(crate) fn outside_table_key(manifest: &Manifest, step_name: &str, produced: &str) -> String {
    let from_sql = manifest
        .in_run_order()
        .into_iter()
        .find(|step| step.name == step_name)
        .is_some_and(|step| {
            step.sql.is_some()
                && !step
                    .produces
                    .iter()
                    .any(|decl| decl.eq_ignore_ascii_case(produced))
        });
    if from_sql {
        produced.to_lowercase()
    } else {
        normalize_local_table_ident(produced)
    }
}

/// Refuse SQL, wait, and operator patterns inside a single `for_each` block that would
/// escape `_arcform_item`, write a shared or reserved internal table, reach last run's
/// published table in `main` before the item has made its own copy (accounting for
/// `TEMP` session expiration and `ALTER ... RENAME TO` retirement), or read an item's
/// private table through an operator or wait query.
pub(crate) fn refuse_list_block_sql_rules(
    manifest: &Manifest,
    block: &Step,
    dir: &Path,
    graph: &crate::asset::AssetGraph,
    step_sqls: &std::collections::BTreeMap<String, crate::introspect::StepSql>,
    raw_sql_overrides: &HashMap<String, String>,
    for_validation: bool,
) -> Result<()> {
    let Some(list) = block.for_each.as_ref() else {
        return Ok(());
    };
    let inner_steps = block.steps.as_deref().unwrap_or_default();
    if inner_steps.is_empty() {
        return Ok(());
    }
    let make_err = |step_name: &str, msg: String| {
        if for_validation {
            Error::ManifestValidation(msg)
        } else {
            Error::BlockFailed {
                step: step_name.to_string(),
                reason: msg,
            }
        }
    };

    // Tables made by any step outside this block, plus this block's own `for_each.table`.
    let mut outside_tables: BTreeSet<String> = BTreeSet::new();
    let mut outside_create_tables: BTreeSet<String> = BTreeSet::new();
    let mut outside_persistent_tables: BTreeSet<String> = BTreeSet::new();
    if let Some(src) = list.table.as_deref() {
        let norm = normalize_local_table_ident(src);
        outside_tables.insert(norm.clone());
        outside_create_tables.insert(norm.clone());
        outside_persistent_tables.insert(norm);
    }
    for (step_name, sa) in &graph.steps {
        let owner_block = manifest.block_of(step_name);
        if owner_block.map(|b| b.name.as_str()) == Some(block.name.as_str()) {
            continue;
        }
        let other_conditional =
            block.only_if.is_some() && owner_block.is_some_and(|b| b.only_if.is_some());
        let outside_temp_only: BTreeSet<String> = manifest
            .in_run_order()
            .into_iter()
            .find(|s| s.name == *step_name)
            .and_then(|s| {
                raw_sql_overrides
                    .get(step_name)
                    .cloned()
                    .or_else(|| {
                        s.sql_file()
                            .and_then(|sf| std::fs::read_to_string(dir.join(sf)).ok())
                    })
                    .map(|text| {
                        let parsed = step_sqls.get(step_name).cloned().unwrap_or_else(|| {
                            crate::introspect::read_sql_for_engine(&text, &manifest.engine)
                        });
                        temp_only_sql_tables(&parsed, &text)
                    })
            })
            .unwrap_or_default();
        for p in &sa.produces {
            if sa.declared_kind.get(p).copied().unwrap_or(AssetKind::Table) == AssetKind::Table {
                let norm = outside_table_key(manifest, step_name, p);
                outside_tables.insert(norm.clone());
                if !other_conditional {
                    outside_create_tables.insert(norm.clone());
                }
                if !outside_temp_only.contains(&norm) {
                    outside_persistent_tables.insert(norm);
                }
            }
        }
    }

    // Unqualified local tables created by SQL steps inside this block (which live in
    // `_arcform_item` while an item runs and are stacked into `main` only at the end).
    let mut block_sql_tables: BTreeSet<String> = BTreeSet::new();
    for inner in inner_steps {
        if inner.sql.is_none() {
            continue;
        }
        if let Some(step_sql) = step_sqls.get(&inner.name) {
            let raw_sql = raw_sql_overrides.get(&inner.name).cloned().or_else(|| {
                inner
                    .sql_file()
                    .and_then(|f| std::fs::read_to_string(dir.join(f)).ok())
            });
            for (stmt_idx, stmt) in step_sql.statements.iter().enumerate() {
                let is_temp = raw_sql
                    .as_deref()
                    .and_then(|src| {
                        step_sql
                            .byte_ranges
                            .get(stmt_idx)
                            .and_then(|r| *r)
                            .and_then(|(s, e)| src.get(s..e))
                    })
                    .is_some_and(|slice| {
                        classify_unwrapped_lifetime(&unwrap_stmt_prefixes(slice)).is_temp_create
                    });
                for created in &stmt.creates {
                    if stmt.kinds.get(created).copied().unwrap_or(AssetKind::Table)
                        == AssetKind::Table
                    {
                        let norm = created.to_lowercase();
                        if is_temp && outside_persistent_tables.contains(&norm) {
                            continue;
                        }
                        block_sql_tables.insert(norm);
                    }
                }
            }
        } else if let Some(sa) = graph.steps.get(&inner.name) {
            for created in &sa.creates {
                if sa
                    .declared_kind
                    .get(created)
                    .copied()
                    .unwrap_or(AssetKind::Table)
                    == AssetKind::Table
                {
                    block_sql_tables.insert(created.to_lowercase());
                }
            }
        }
    }

    // Operators and wait queries open the database without `_arcform_item` on their
    // `search_path`, so neither can read an item's private tables.
    if !block_sql_tables.is_empty() {
        for inner in inner_steps {
            if let Some(op_ref) = inner.op.as_deref()
                && let Some(sa) = graph.steps.get(&inner.name)
            {
                for read in &sa.reads {
                    if sa
                        .declared_kind
                        .get(read)
                        .copied()
                        .unwrap_or(AssetKind::Table)
                        == AssetKind::Table
                    {
                        let norm = normalize_local_table_ident(read);
                        if block_sql_tables.contains(&norm) {
                            let display = sa.as_written(read);
                            return Err(make_err(
                                &inner.name,
                                format!(
                                    "step '{}' ({op_ref}) reads '{display}', which is an item's \
                                     private table in block '{}': operators inside a list can't \
                                     read tables made by SQL steps in the same list; move '{}' \
                                     after the block or use SQL",
                                    inner.name, block.name, inner.name
                                ),
                            ));
                        }
                    }
                }
            }
            if inner
                .wait
                .as_ref()
                .and_then(|w| w.r#for.query.as_ref())
                .is_some()
                && let Some(sa) = graph.steps.get(&inner.name)
            {
                for read in &sa.reads {
                    if sa
                        .declared_kind
                        .get(read)
                        .copied()
                        .unwrap_or(AssetKind::Table)
                        == AssetKind::Table
                    {
                        let norm = normalize_local_table_ident(read);
                        if block_sql_tables.contains(&norm) {
                            let display = sa.as_written(read);
                            return Err(make_err(
                                &inner.name,
                                format!(
                                    "wait step '{}' in block '{}' reads '{display}', which is an \
                                     item's private table made by SQL inside the same list: waits \
                                     poll shared state, not an item's scratch tables",
                                    inner.name, block.name
                                ),
                            ));
                        }
                    }
                }
            }
        }
    }

    // Statement-by-statement check across the block's SQL and check steps in run order.
    let mut item_created_tables: BTreeSet<String> = BTreeSet::new();
    for inner in inner_steps {
        let Some(sql_file) = inner.sql_file() else {
            continue;
        };
        let raw_sql = raw_sql_overrides
            .get(&inner.name)
            .cloned()
            .or_else(|| std::fs::read_to_string(dir.join(sql_file)).ok());
        if let Some(ref sql_text) = raw_sql
            && crate::connection::resolved_step_connection(manifest, inner).is_none()
        {
            refuse_list_sql_isolation_escape(&inner.name, sql_text, for_validation)?;
        }
        if graph
            .steps
            .get(&inner.name)
            .is_some_and(|sa| sa.has_unresolved_file_write)
        {
            return Err(make_err(
                &inner.name,
                format!(
                    "step '{}' writes to a computed file path in COPY or EXPORT DATABASE: use a \
                     literal string path inside a list so arc can check it stays in the \
                     Protocol's folder",
                    inner.name
                ),
            ));
        }
        let Some(step_sql) = step_sqls.get(&inner.name) else {
            continue;
        };
        // Temporary tables/views expire when each SQL step's DuckDB process exits.
        let mut step_temp_tables: BTreeSet<String> = BTreeSet::new();
        for (stmt_idx, stmt) in step_sql.statements.iter().enumerate() {
            if stmt.has_unresolved_file_write {
                return Err(make_err(
                    &inner.name,
                    format!(
                        "step '{}' writes to a computed file path in COPY or EXPORT DATABASE: use \
                         a literal string path inside a list so arc can check it stays in the \
                         Protocol's folder",
                        inner.name
                    ),
                ));
            }
            if let Some(target) = stmt.qualified_writes.iter().next() {
                return Err(make_err(
                    &inner.name,
                    format!(
                        "step '{}' writes '{target}', which each item shares: write a table \
                         without a schema, and arc stacks them",
                        inner.name
                    ),
                ));
            }
            for parts in &stmt.table_input_parts {
                if parts.len() >= 2
                    && parts[parts.len() - 2] == "main"
                    && let Some(tbl) = parts.last()
                    && block_sql_tables.contains(tbl)
                {
                    return Err(make_err(
                        &inner.name,
                        format!(
                            "step '{}' reads '{}' before the item has made it (DuckDB would read \
                             last run's published table)",
                            inner.name,
                            parts.join(".")
                        ),
                    ));
                }
            }
            let stmt_slice = raw_sql.as_deref().and_then(|src| {
                step_sql
                    .byte_ranges
                    .get(stmt_idx)
                    .and_then(|r| *r)
                    .and_then(|(s, e)| src.get(s..e))
            });
            let unwrapped = stmt_slice.map(unwrap_stmt_prefixes);
            let lifetime = unwrapped
                .as_ref()
                .map(classify_unwrapped_lifetime)
                .unwrap_or_default();
            if unwrapped.as_ref().is_some_and(|u| {
                u.is_prepared
                    && !u.is_plain_explain
                    && matches!(u.first_word(), Some("create" | "alter" | "drop"))
            }) {
                return Err(make_err(
                    &inner.name,
                    format!(
                        "step '{}' uses PREPARE with table DDL inside a list: run CREATE, ALTER, \
                         or DROP directly instead of preparing it so arc can track each item's \
                         tables",
                        inner.name
                    ),
                ));
            }
            let is_live =
                |norm: &str, persistent: &BTreeSet<String>, temps: &BTreeSet<String>| -> bool {
                    persistent.contains(norm) || temps.contains(norm)
                };

            for input in &stmt.inputs {
                if stmt.kinds.get(input).copied().unwrap_or(AssetKind::Table) == AssetKind::Table {
                    let norm = input.to_lowercase();
                    if block_sql_tables.contains(&norm)
                        && !is_live(&norm, &item_created_tables, &step_temp_tables)
                    {
                        return Err(make_err(
                            &inner.name,
                            format!(
                                "step '{}' reads '{input}' before the item has made it (DuckDB \
                                 would read last run's published table)",
                                inner.name
                            ),
                        ));
                    }
                }
            }
            let mut drop_targets: BTreeSet<String> =
                stmt.destroys.iter().map(|t| t.to_lowercase()).collect();
            for name in &lifetime.dropped_tables {
                if !name.starts_with(crate::introspect::SCRATCH_PREFIX) {
                    drop_targets.insert(name.clone());
                }
            }
            for norm in &drop_targets {
                if is_reserved_internal_table(norm) {
                    return Err(make_err(
                        &inner.name,
                        format!(
                            "step '{}' writes reserved internal table '{norm}'",
                            inner.name
                        ),
                    ));
                }
                let live = match lifetime.drop_scope {
                    DropScope::PersistentOnly => item_created_tables.contains(norm),
                    DropScope::TempOnly => step_temp_tables.contains(norm),
                    DropScope::Any => is_live(norm, &item_created_tables, &step_temp_tables),
                };
                if !live {
                    if outside_tables.contains(norm) {
                        return Err(make_err(
                            &inner.name,
                            format!(
                                "step '{}' writes '{norm}', which each item shares: write a \
                                 table without a schema, and arc stacks them",
                                inner.name
                            ),
                        ));
                    }
                    return Err(make_err(
                        &inner.name,
                        format!(
                            "step '{}' drops '{norm}', which no earlier statement of the item \
                             made: use CREATE OR REPLACE TABLE",
                            inner.name
                        ),
                    ));
                }
            }
            for target in &stmt.changes {
                if stmt.kinds.get(target).copied().unwrap_or(AssetKind::Table) == AssetKind::Table {
                    let norm = target.to_lowercase();
                    if is_reserved_internal_table(&norm) {
                        return Err(make_err(
                            &inner.name,
                            format!(
                                "step '{}' writes reserved internal table '{target}'",
                                inner.name
                            ),
                        ));
                    }
                    if !is_live(&norm, &item_created_tables, &step_temp_tables) {
                        if outside_tables.contains(&norm) {
                            return Err(make_err(
                                &inner.name,
                                format!(
                                    "step '{}' writes '{target}', which each item shares: write a \
                                     table without a schema, and arc stacks them",
                                    inner.name
                                ),
                            ));
                        }
                        return Err(make_err(
                            &inner.name,
                            format!(
                                "step '{}' changes '{target}', which no earlier statement of the \
                                 item made: create '{target}' in the item first",
                                inner.name
                            ),
                        ));
                    }
                }
            }
            let mut dropped: BTreeSet<String> =
                stmt.destroys.iter().map(|d| d.to_lowercase()).collect();
            dropped.extend(lifetime.dropped_tables);
            for norm in dropped {
                remove_dropped_from_sets(
                    &norm,
                    lifetime.drop_scope,
                    &mut item_created_tables,
                    &mut step_temp_tables,
                );
            }
            let mut renamed_target: Option<String> = None;
            if let Some((old_norm, new_norm)) = lifetime.rename_pair {
                if is_reserved_internal_table(&new_norm) {
                    return Err(make_err(
                        &inner.name,
                        format!(
                            "step '{}' writes reserved internal table '{new_norm}'",
                            inner.name
                        ),
                    ));
                }
                // Match DuckDB's `temp`-first resolution order: a shadowing `TEMP` table
                // is renamed inside `temp` without touching the underlying `_arcform_item`
                // table of the same name.
                if step_temp_tables.remove(&old_norm) {
                    step_temp_tables.insert(new_norm.clone());
                } else if item_created_tables.remove(&old_norm) {
                    if outside_create_tables.contains(&new_norm) {
                        return Err(make_err(
                            &inner.name,
                            format!(
                                "step '{}' writes '{new_norm}', which each item shares: write a \
                                 table without a schema, and arc stacks them",
                                inner.name
                            ),
                        ));
                    }
                    item_created_tables.insert(new_norm.clone());
                } else {
                    return Err(make_err(
                        &inner.name,
                        format!(
                            "step '{}' changes '{old_norm}', which no earlier statement of the \
                             item made: create '{old_norm}' in the item first",
                            inner.name
                        ),
                    ));
                }
                renamed_target = Some(new_norm);
            }
            if let Some(scratch) = lifetime.created_scratch {
                if lifetime.is_temp_create {
                    step_temp_tables.insert(scratch);
                } else {
                    item_created_tables.insert(scratch);
                }
            }
            for created in &stmt.creates {
                if stmt.kinds.get(created).copied().unwrap_or(AssetKind::Table) == AssetKind::Table
                {
                    let norm = created.to_lowercase();
                    if renamed_target.as_deref() == Some(norm.as_str()) {
                        continue;
                    }
                    if is_reserved_internal_table(&norm) {
                        return Err(make_err(
                            &inner.name,
                            format!(
                                "step '{}' writes reserved internal table '{created}'",
                                inner.name
                            ),
                        ));
                    }
                    if !lifetime.is_temp_create && outside_create_tables.contains(&norm) {
                        return Err(make_err(
                            &inner.name,
                            format!(
                                "step '{}' writes '{created}', which each item shares: write a \
                                 table without a schema, and arc stacks them",
                                inner.name
                            ),
                        ));
                    }
                    if lifetime.is_temp_create {
                        step_temp_tables.insert(norm);
                    } else {
                        item_created_tables.insert(norm);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Refuse SQL, wait, and operator patterns inside `for_each` lists that would write a
/// shared or reserved internal table, escape `_arcform_item`, reach last run's published
/// table in `main` before the item has made its own copy, or read an item's private table
/// through an operator or wait query.
pub(crate) fn refuse_list_sql_rules(
    manifest: &Manifest,
    dir: &Path,
    graph: &crate::asset::AssetGraph,
    step_sqls: &std::collections::BTreeMap<String, crate::introspect::StepSql>,
) -> Result<()> {
    let empty_overrides = HashMap::new();
    for block in manifest.blocks() {
        refuse_list_block_sql_rules(
            manifest,
            block,
            dir,
            graph,
            step_sqls,
            &empty_overrides,
            true,
        )?;
    }
    Ok(())
}

/// The first column a wait's query inside a list asks to have filled in, which
/// [`refuse_unbuilt`] refuses.
pub(crate) fn column_in_wait_query<'a>(
    manifest: &crate::manifest::Manifest,
    step: &'a Step,
) -> Option<&'a str> {
    let query = step.wait.as_ref()?.r#for.query.as_deref()?;
    if !manifest.in_a_list(&step.name) {
        return None;
    }
    placeholders(query).first().map(|(_, column)| *column)
}

/// Refuse to run a Protocol that holds a block setting, or a value filled into SQL, that
/// this version of arc reads and can't run yet. It is the last check before a run is started, so a Protocol another
/// check refuses still gets that check's words.
pub(crate) fn refuse_unbuilt(manifest: &Manifest) -> Result<()> {
    let unbuilt = |subject: String, setting: &str| {
        Err(Error::ManifestValidation(format!(
            "{subject}: this version of arc reads {setting} but can't run it yet"
        )))
    };
    for step in manifest.in_run_order() {
        if step.is_block() && step.retry.is_some() {
            return unbuilt(format!("block '{}'", step.name), "retry");
        }
        if let Some(column) = column_in_wait_query(manifest, step) {
            return Err(Error::ManifestValidation(format!(
                "step '{}': this version of arc can't fill {{{{{column}}}}} into a wait's query \
                 yet; read it with getenv('ARC_ITEM_{}')",
                step.name,
                column.to_uppercase()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lists_table_is_read_as_a_query_with_each_part_quoted() {
        let query = |table: &str| list_table_query(table);
        assert_eq!(
            query("app_db.public.orders").as_deref(),
            Some(r#"SELECT * FROM "app_db"."public"."orders""#)
        );
        // A name SQL would need quoted reads as the table it names.
        for (table, read) in [
            ("load-prices_items", r#""load-prices_items""#),
            ("2024_items", r#""2024_items""#),
            ("order", r#""order""#),
            (
                r#"app_db.public."order-lines""#,
                r#""app_db"."public"."order-lines""#,
            ),
            (r#""a.b".c"#, r#""a.b"."c""#),
            // A quote at one end only is part of the name, not a quoted name.
            (r#""a"b"#, r#""""a""b""#),
            (r#"a"b""#, r#""a""b""""#),
            (" listed ", r#""listed""#),
        ] {
            assert_eq!(
                query(table),
                Some(format!("SELECT * FROM {read}")),
                "{table}"
            );
        }
        for nothing in ["", "a..b", ".a", r#""open"#, r#"""#, r#"a.""#] {
            assert_eq!(query(nothing), None, "{nothing}");
        }
    }

    #[test]
    fn a_read_meets_the_files_a_list_makes() {
        let made = "build/companies/*.csv";
        // One item's file by name, in any case, and the folder they are written to.
        assert!(may_meet(made, "build/companies/ACME.csv", false));
        assert!(may_meet(made, "./build/companies/acme.csv", false));
        assert!(may_meet(made, "build/companies/", true));
        assert!(may_meet(made, "build", true));
        // Another pattern that could match one of them.
        assert!(may_meet(made, "build/companies/A*.csv", false));
        assert!(may_meet(made, "build/*/*.csv", false));
        assert!(may_meet(made, "build/**", false));
        assert!(may_meet(made, "build/companies/[ab]*.csv", false));
        // A file of another kind, in another folder or deeper is not one of them.
        assert!(!may_meet(made, "build/companies/acme.parquet", false));
        assert!(!may_meet(made, "build/prices/acme.csv", false));
        assert!(!may_meet(made, "build/companies/2026/acme.csv", false));
        assert!(!may_meet(made, "build/companies/acme.csv/", true));
        assert!(!may_meet(made, "build/prices/", true));
        assert!(!may_meet(made, "build/companies/*.parquet", false));

        // A list that writes a folder for each item makes everything beneath it.
        let folders = as_pattern("build/files/{{ticker}}/", AssetKind::Directory);
        assert_eq!(folders, "build/files/*/**");
        assert!(may_meet(&folders, "build/files/acme/2026/a.csv", false));
        assert!(may_meet(&folders, "build/files/acme/", true));
        assert!(may_meet(&folders, "build/files/", true));
        assert!(!may_meet(&folders, "build/files/acme", false));
        assert!(!may_meet(&folders, "build/other/a.csv", false));
    }

    fn list_step(yaml: &str) -> Step {
        serde_yaml::from_str(yaml).expect("a step")
    }

    /// A Protocol holding one list whose only step is `step`, as YAML.
    fn in_a_list(step: &str) -> String {
        let indented: String = step.lines().map(|line| format!("      {line}\n")).collect();
        format!(
            "name: p\nsteps:\n  - name: b\n    for_each: {{ values: [a], key: x }}\n    steps:\n{indented}"
        )
    }

    #[test]
    fn not_found_reads_a_status_or_the_word_missing() {
        let read = |yaml: &str| serde_yaml::from_str::<Vec<NotFound>>(yaml);
        assert_eq!(
            read("[404, 410, missing]").unwrap(),
            [
                NotFound::Status(404),
                NotFound::Status(410),
                NotFound::Missing
            ]
        );
        for bad in ["[200]", "[600]", "[gone]", "[-1]", "[4.5]", "[[404]]"] {
            let refusal = read(bad).unwrap_err().to_string();
            assert!(
                refusal.contains("not_found takes a status from 400 to 599, or the word missing"),
                "{bad}: {refusal}"
            );
        }
        assert_eq!(
            serde_yaml::to_string(&vec![NotFound::Status(404), NotFound::Missing]).unwrap(),
            "- 404\n- missing\n"
        );
    }

    #[test]
    fn a_list_and_a_wait_are_written_as_they_were_read() {
        // What was left out stays out, so a Protocol written back gains no line.
        for written in [
            "values:\n- a\nkey: k\n",
            "table: companies\nkey: k\n",
            "file: build/list.csv\nkey: k\n",
            "values:\n- a\nkey: k\nnot_found:\n- 404\npause_sec: 0.5\n",
        ] {
            let read: ForEach = serde_yaml::from_str(written).unwrap();
            assert_eq!(serde_yaml::to_string(&read).unwrap(), written);
        }
        for written in [
            "for:\n  sec: 1.0\n",
            "for:\n  file: build/done.txt\nat_most_sec: 900.0\n",
            "for:\n  query: SELECT true\nevery_sec: 5.0\nat_most_sec: 60.0\n",
            "for:\n  url: https://example.org/x\n  json:\n    path: status\n    equals: done\n  headers_env:\n    Authorization: TOKEN\nat_most_sec: 60.0\n",
        ] {
            let read: Wait = serde_yaml::from_str(written).unwrap();
            assert_eq!(serde_yaml::to_string(&read).unwrap(), written);
        }
        // A key arc doesn't know is refused wherever it sits, not dropped.
        for (wait, unknown) in [
            ("{ for: { sec: 1 }, until: 5 }", "until"),
            ("{ for: { sec: 1, path: x } }", "path"),
            (
                "{ for: { url: \"https://example.org/x\", json: { path: a, equals: b, is: c } }, at_most_sec: 5 }",
                "is",
            ),
        ] {
            let refused = serde_yaml::from_str::<Wait>(wait).unwrap_err().to_string();
            assert!(
                refused.contains(&format!("unknown field `{unknown}`")),
                "{wait}: {refused}"
            );
        }
    }

    /// What arc says of a Protocol whose `steps:` are `steps`, written at two spaces' indent.
    fn refusal(steps: &str) -> String {
        Manifest::from_yaml_str(&format!("name: p\nsteps:\n{steps}"))
            .expect_err("a Protocol that breaks a rule")
            .to_string()
    }

    #[test]
    fn a_block_takes_only_what_a_block_can_use() {
        let inner = "    steps:\n      - name: s\n        sql: s.sql\n";
        for (setting, field) in [
            ("produces: [build/x.csv]", "produces"),
            ("depends_on: [t]", "depends_on"),
            ("timeout_sec: 5", "timeout_sec"),
            ("output: x", "output"),
            ("extensions: [fts]", "extensions"),
            ("secrets: [K]", "secrets"),
            ("with: { a: 1 }", "with"),
        ] {
            assert_eq!(
                refusal(&format!(
                    "  - name: b\n    only_if: \"SELECT true\"\n    {setting}\n{inner}"
                )),
                format!(
                    "invalid manifest: block 'b': can't have {field}: it goes on a step inside the block"
                )
            );
        }
        // What a block may carry, as a step does.
        Manifest::from_yaml_str(&format!(
            "name: p\nsteps:\n  - name: b\n    only_if: \"SELECT true\"\n    description: Only on a weekday\n    stage: shape\n    group: prices\n    tags: [daily]\n{inner}"
        ))
        .expect("a block with a description, a stage, a group and tags");

        for (block, message) in [
            (
                "    only_if: \"  \"\n",
                "block 'b': only_if is empty: it takes one query that answers yes or no",
            ),
            (
                "    for_each: { values: [a], key: \"\" }\n",
                "block 'b': for_each needs key, the column that names each item",
            ),
            (
                "    for_each: { values: [a, [b]], key: k }\n",
                "block 'b': item 2 of the list is neither a plain value nor a set of fields",
            ),
            (
                "    for_each: { values: [{ k: a }, { other: b }], key: k }\n",
                "block 'b': item 2 of the list has an empty key",
            ),
            (
                "    for_each: { values: [{ k: a, n: 1 }, { k: a, n: 2 }], key: k }\n",
                "block 'b': item 2 of the list repeats the key 'a'",
            ),
            (
                "    for_each: { table: \" \", key: k }\n",
                "block 'b': for_each's table is empty",
            ),
            (
                "    for_each: { file: \" \", key: k }\n",
                "block 'b': for_each's file is empty",
            ),
            (
                "    for_each: { file: \" /etc/list.csv\", key: k }\n",
                "block 'b': for_each's file is a path inside the Protocol's folder, with no leading / and no ..",
            ),
            (
                "    for_each: { file: 'build\\..\\list.csv', key: k }\n",
                "block 'b': for_each's file is a path inside the Protocol's folder, with no leading / and no ..",
            ),
            (
                "    for_each: { file: \"C:/list.csv\", key: k }\n",
                "block 'b': for_each's file is a path inside the Protocol's folder, with no leading / and no ..",
            ),
            (
                "    for_each: { file: \"~/list.csv\", key: k }\n",
                "block 'b': for_each's file is a path inside the Protocol's folder, with no leading / and no ..",
            ),
            (
                "    for_each: { file: \"file:///etc/list.csv\", key: k }\n",
                "block 'b': for_each's file is a path inside the Protocol's folder, with no leading / and no ..",
            ),
            (
                "    for_each: { file: ../list.csv, key: k }\n",
                "block 'b': for_each's file is a path inside the Protocol's folder, with no leading / and no ..",
            ),
            (
                "    for_each: { values: [a], key: k, pause_sec: -1 }\n",
                "block 'b': pause_sec is a number of seconds, 0 or more",
            ),
            (
                "    for_each: { values: [a], key: k, pause_sec: 1.0e30 }\n",
                "block 'b': pause_sec is a number of seconds, 0 or more",
            ),
            (
                "    retry: { max_attempts: 0 }\n",
                "block 'b': retry max_attempts must be >= 1, got 0",
            ),
        ] {
            assert_eq!(
                refusal(&format!("  - name: b\n{block}{inner}")),
                format!("invalid manifest: {message}")
            );
        }
        assert_eq!(
            refusal(
                "  - name: b\n    for_each: { values: [a], key: k }\n    steps:\n      - name: s\n        command: true\n        produces: [\"build/{{k}}/*.csv\"]\n"
            ),
            "invalid manifest: block 'b': step 's' declares a wildcard in produces: 'build/{{k}}/*.csv'; declare a folder (such as 'build/{{ticker}}/') instead"
        );
        assert_eq!(
            refusal(
                "  - name: b\n    for_each: { values: [a], key: k }\n    steps:\n      - name: s\n        op: uv@1\n        with:\n          script: run.py\n          sha256: \"0000000000000000000000000000000000000000000000000000000000000000\"\n          reads: [\"data/{{k}}.csv\"]\n          produces: [\"build/{{k}}/*.csv\"]\n"
            ),
            "invalid manifest: block 'b': step 's' declares a wildcard in produces: 'build/{{k}}/*.csv'; declare a folder (such as 'build/{{ticker}}/') instead"
        );
        Manifest::from_yaml_str(
            "name: p\nsteps:\n  - name: b\n    for_each: { values: [a], key: k }\n    steps:\n      - name: s\n        op: uv@1\n        with:\n          script: run.py\n          sha256: \"0000000000000000000000000000000000000000000000000000000000000000\"\n          reads: [\"data/{{k}}/*.csv\"]\n          produces: [\"build/{{k}}/\"]\n",
        )
        .expect("folder produces and wildcard reads in script operator inside list should load");
        assert!(
            refusal(&format!(
                "  - name: b\n    for_each: {{ values: [a], key: k, not_found: [200] }}\n{inner}"
            ))
            .contains("not_found takes a status from 400 to 599, or the word missing")
        );
        assert!(
            refusal(&format!(
                "  - name: b\n    for_each: {{ values: [a], key: k, each: 2 }}\n{inner}"
            ))
            .contains("unknown field `each`")
        );
    }

    #[test]
    fn a_step_inside_a_block_is_checked_as_one_outside() {
        let twice = "name: p\nsteps:\n  - name: b\n    for_each: { values: [a], key: x }\n    steps:\n      - name: one\n        command: ./a.sh\n        produces: [\"build/{{x}}.csv\"]\n      - name: two\n        command: ./b.sh\n        produces: [\"build/{{x}}.csv\"]\n";
        let refused = Manifest::from_yaml_str(twice).unwrap_err().to_string();
        assert!(
            refused.contains("build/{{x}}.csv") && !refused.contains("arcitem"),
            "{refused}"
        );
        let inner = |connection: &str| {
            format!(
                "name: p\nsteps:\n  - name: b\n    only_if: \"SELECT true\"\n    steps:\n      - name: s\n        sql: s.sql\n        connection: {connection}\n"
            )
        };
        let outer = |connection: &str| {
            format!("name: p\nsteps:\n  - name: s\n    sql: s.sql\n    connection: {connection}\n")
        };
        assert_eq!(
            Manifest::from_yaml_str(&inner("nowhere"))
                .unwrap_err()
                .to_string(),
            Manifest::from_yaml_str(&outer("nowhere"))
                .unwrap_err()
                .to_string()
        );
    }

    #[test]
    fn what_a_protocol_needs_is_read_from_inside_a_block() {
        let manifest = Manifest::from_yaml_str(
            "name: p\nsteps:\n  - name: b\n    only_if: \"SELECT true\"\n    steps:\n      - name: s\n        sql: s.sql\n        extensions: [fts]\n",
        )
        .unwrap();
        assert_eq!(
            crate::manifest::protocol_declared_extensions(&manifest),
            ["fts"]
        );
        let block_only = Manifest::from_yaml_str(
            "name: p\nsteps:\n  - name: b\n    only_if: \"SELECT true\"\n    steps:\n      - name: s\n        command: ./run.sh\n",
        )
        .unwrap();
        assert!(manifest.has_sql_steps());
        assert!(!block_only.has_sql_steps());
        Manifest::from_yaml_str(
            "name: p\nsteps:\n  - name: b\n    for_each: { file: ./build/list.csv, key: k }\n    steps:\n      - name: s\n        sql: s.sql\n",
        )
        .expect("a list read from a file in the folder");
    }

    #[test]
    fn sql_that_writes_to_an_address_is_refused_in_a_list_or_a_retried_block() {
        let dir = tempfile::tempdir().unwrap();
        let with = |setting: &str| {
            Manifest::from_yaml_str(&format!(
                "name: p\nsteps:\n  - name: b\n    {setting}\n    steps:\n      - name: s\n        sql: s.sql\n"
            ))
            .unwrap()
        };
        let graph_writing = |manifest: &Manifest, name: &str| {
            let mut graph = crate::asset::AssetGraph::build(manifest, dir.path());
            let mut assets = crate::asset::StepAssets::default();
            assets.creates.insert(name.to_string());
            assets.declared_kind.insert(
                name.to_string(),
                crate::asset_kind::default_kind_for_declared_name(name),
            );
            graph.steps.insert("s".to_string(), assets);
            graph
        };
        let remote = "s3://bucket/out.parquet";
        for setting in [
            "for_each: { values: [a], key: k }",
            "retry: { max_attempts: 2 }",
        ] {
            let manifest = with(setting);
            assert_eq!(
                refuse_publishing_sql(&manifest, &graph_writing(&manifest, remote))
                    .unwrap_err()
                    .to_string(),
                "invalid manifest: block 'b': 's' publishes, so it can't be inside a list or a block with a retry: put it after the block"
            );
            refuse_publishing_sql(&manifest, &graph_writing(&manifest, "build/out.parquet"))
                .expect("a file in the folder is not published");
        }
        let conditional = with("only_if: \"SELECT true\"");
        refuse_publishing_sql(&conditional, &graph_writing(&conditional, remote))
            .expect("a condition runs its steps once");
    }

    #[test]
    fn a_wait_is_for_one_thing_and_says_how_long() {
        for (wait, message) in [
            (
                "{ for: { url: \"https://example.org/x\" } }",
                "wait needs at_most_sec, the longest it may take",
            ),
            (
                "{ for: { query: \"SELECT true\" }, at_most_sec: 0 }",
                "wait's every_sec and at_most_sec are numbers of seconds above 0",
            ),
            (
                "{ for: { query: \"SELECT true\" }, at_most_sec: 1e30 }",
                "wait's at_most_sec is longer than a run can last",
            ),
            (
                "{ for: { query: \"SELECT true\" }, at_most_sec: 60, every_sec: 0 }",
                "wait's every_sec and at_most_sec are numbers of seconds above 0",
            ),
            (
                "{ for: {} }",
                "wait takes exactly one of file, url, query or sec",
            ),
            (
                "{ for: { file: build/x, json: { path: status, equals: done } }, at_most_sec: 60 }",
                "wait takes json and headers_env only with url",
            ),
            (
                "{ for: { query: \" \" }, at_most_sec: 60 }",
                "wait's query is empty",
            ),
            (
                "{ for: { sec: -1 } }",
                "wait's sec is a number of seconds, 0 or more",
            ),
            (
                "{ for: { file: ../done.txt }, at_most_sec: 60 }",
                "wait's file is a path inside the Protocol's folder, with no leading / and no ..",
            ),
            (
                "{ for: { file: /tmp/done.txt }, at_most_sec: 60 }",
                "wait's file is a path inside the Protocol's folder, with no leading / and no ..",
            ),
            (
                "{ for: { file: \" ../done.txt\" }, at_most_sec: 60 }",
                "wait's file is a path inside the Protocol's folder, with no leading / and no ..",
            ),
            (
                "{ for: { file: 'build\\..\\done.txt' }, at_most_sec: 60 }",
                "wait's file is a path inside the Protocol's folder, with no leading / and no ..",
            ),
            (
                "{ for: { file: \"~/done.txt\" }, at_most_sec: 60 }",
                "wait's file is a path inside the Protocol's folder, with no leading / and no ..",
            ),
            (
                "{ for: { file: \"file:///tmp/done.txt\" }, at_most_sec: 60 }",
                "wait's file is a path inside the Protocol's folder, with no leading / and no ..",
            ),
            (
                "{ for: { url: \"https://example.org/x\", json: { path: \"\", equals: done } }, at_most_sec: 60 }",
                "wait's json needs path, the keys to the value joined by dots",
            ),
            (
                "{ for: { url: \"https://example.org/x\", headers_env: { \"Bad Name\": TOKEN } }, at_most_sec: 60 }",
                "wait: `headers_env` key `Bad Name` is not a valid HTTP header name",
            ),
            (
                "{ for: { url: \"https://example.org/x\", headers_env: { Authorization: { env: TOKEN, extra: x } } }, at_most_sec: 60 }",
                "wait: `headers_env` value for `Authorization` is the name of an environment variable, or env with a prefix or suffix",
            ),
            (
                "{ for: { sec: 5 }, at_most_sec: 60 }",
                "a wait for sec is a fixed pause, so it takes neither every_sec nor at_most_sec",
            ),
        ] {
            assert_eq!(
                refusal(&format!("  - name: w\n    wait: {wait}\n")),
                format!("invalid manifest: step 'w': {message}")
            );
        }
        for (setting, field) in [
            ("retry: { max_attempts: 2 }", "retry"),
            ("timeout_sec: 5", "timeout_sec"),
            ("produces: [build/x.csv]", "produces"),
            ("output: x", "output"),
            ("connection: nowhere", "connection"),
        ] {
            assert_eq!(
                refusal(&format!(
                    "  - name: w\n    wait:\n      for: {{ sec: 1 }}\n    {setting}\n"
                )),
                format!("invalid manifest: step 'w': a wait can't have {field}")
            );
        }
        assert_eq!(
            refusal("  - name: w\n    sql: s.sql\n    wait:\n      for: { sec: 1 }\n"),
            "invalid manifest: step 'w': must have exactly one of 'sql', 'command', 'op', 'check', 'measure' or 'wait', not several"
        );
        // Each thing a wait can be for.
        for wait in [
            "{ for: { file: build/done.txt }, at_most_sec: 900 }",
            "{ for: { url: \"https://example.org/x\", json: { path: status, equals: done }, headers_env: { Authorization: TOKEN } }, every_sec: 30, at_most_sec: 900 }",
            "{ for: { query: \"SELECT count(*) > 0 FROM t\" }, at_most_sec: 60 }",
            "{ for: { sec: 0 } }",
        ] {
            Manifest::from_yaml_str(&format!(
                "name: p\nsteps:\n  - name: w\n    wait: {wait}\n    depends_on: [t]\n"
            ))
            .unwrap_or_else(|e| panic!("{wait}: {e}"));
        }
        // A hook is one step that runs something.
        for (hook, what) in [
            ("wait:\n      for: { sec: 1 }", "be a wait"),
            ("only_if: \"SELECT true\"\n    sql: s.sql", "have only_if"),
            (
                "for_each: { values: [a], key: k }\n    sql: s.sql",
                "have for_each",
            ),
        ] {
            let refused = Manifest::from_yaml_str(&format!(
                "name: p\nhooks:\n  on_init:\n    name: h\n    {hook}\nsteps:\n  - name: s\n    sql: s.sql\n"
            ))
            .expect_err("a hook that is not one step")
            .to_string();
            assert_eq!(
                refused,
                format!("invalid manifest: hook on_init can't {what}")
            );
        }
    }

    #[test]
    fn a_column_reads_back_from_its_token() {
        for column in ["ticker", "_x9", "a_b_c", "Z"] {
            let text = format!("build/{}/f.csv", token(column));
            assert_eq!(restore(&text), format!("build/{{{{{column}}}}}/f.csv"));
        }
        assert_eq!(
            with_tokens("a/{{ ticker }}/{{year}}.csv"),
            format!("a/{}/{}.csv", token("ticker"), token("year"))
        );
        // Braces that name no column are left as written.
        assert_eq!(
            with_tokens("{{ 1x }} {{}} {{a b}} {{x"),
            "{{ 1x }} {{}} {{a b}} {{x"
        );
        // A word that only starts like a token is not one.
        assert_eq!(
            restore("arcitem arcitemz arcitem7z arcitemzz"),
            "arcitem arcitemz arcitem7z arcitemzz"
        );
    }

    #[test]
    fn a_path_with_a_column_is_a_pattern_over_every_item() {
        assert_eq!(
            as_pattern("build/companies/{{ticker}}.csv", AssetKind::File),
            "build/companies/*.csv"
        );
        assert_eq!(
            as_pattern("build/files/{{ticker}}/", AssetKind::Directory),
            "build/files/*/**"
        );
        assert_eq!(
            as_pattern(&format!("build/{}/x", token("t")), AssetKind::Directory),
            "build/*/x/**"
        );
        assert_eq!(
            as_pattern("build/plain.csv", AssetKind::File),
            "build/plain.csv"
        );
    }

    #[test]
    fn a_setting_from_the_list_loads() {
        let fetch = |settings: &str| {
            in_a_list(&format!(
                "- name: s\n  op: http_fetch@1\n  with:\n    url: \"https://example.org/{{{{x}}}}.csv\"\n    out: \"build/{{{{x}}}}.csv\"\n{settings}"
            ))
        };
        Manifest::from_yaml_str(&fetch("    sha256: \"{{sha256}}\"\n"))
            .expect("a digest from the list");
        let splink = crate::operator::description("splink").expect("splink is described");
        let example: Vec<serde_yaml::Value> =
            serde_yaml::from_str(splink["example"].as_str().unwrap()).unwrap();
        let mut step = example[0].clone();
        let threshold = step["with"]
            .as_mapping()
            .unwrap()
            .iter()
            .find_map(|(key, value)| value.is_f64().then(|| key.clone()))
            .expect("splink's example sets a numeric threshold");
        step["with"][&threshold] = "{{t}}".into();
        let step_yaml = serde_yaml::to_string(&vec![step.clone()]).unwrap();
        Manifest::from_yaml_str(&in_a_list(&step_yaml)).expect("a threshold from the list");

        // What is wrong without a list is refused in the same words inside one.
        let outside = |step: &str| {
            let indented: String = step.lines().map(|l| format!("  {l}\n")).collect();
            Manifest::from_yaml_str(&format!("name: p\nsteps:\n{indented}"))
                .unwrap_err()
                .to_string()
        };
        let inside = |step: &str| {
            Manifest::from_yaml_str(&in_a_list(step))
                .unwrap_err()
                .to_string()
        };
        for settings in [
            "    url: https://example.org/a.csv\n    out: build/a.csv\n    sha256: abc\n",
            "    urll: https://example.org/a.csv\n    out: build/a.csv\n",
        ] {
            let plain = format!("- name: s\n  op: http_fetch@1\n  with:\n{settings}");
            let listed = plain.replace("a.csv", "{{x}}.csv");
            assert_eq!(
                restore(&inside(&listed)),
                outside(&plain).replace("a.csv", "{{x}}.csv")
            );
        }
        // A fault that is the author's own is the operator's to word, column or no column.
        for settings in [
            "    url: https://example.org/a.csv\n    out: build/a.csv\n    sha2566: \"{{x}}\"\n",
            "    url: https://example.org/a.csv\n    out: build/a.csv\n    headers:\n      Authorization: \"Bearer {{x}}\"\n",
        ] {
            let refused = inside(&format!(
                "- name: s\n  op: http_fetch@1\n  with:\n{settings}"
            ));
            assert!(!refused.contains("can't be used"), "{refused}");
            assert!(!refused.contains("arcitem"), "{refused}");
        }
        // And so is a fault elsewhere in a step whose address comes whole from the list.
        let elsewhere = "- name: s\n  op: http_fetch@1\n  with:\n    url: \"{{x}}\"\n    out: build/a.csv\n    headers:\n      Authorization: Bearer abc\n";
        let refused = inside(elsewhere);
        assert!(refused.contains("Authorization"), "{refused}");
        assert!(!refused.contains("can't be used"), "{refused}");
        // A path that is wrong around its column stays wrong: no stand-in replaces it.
        let stata = crate::operator::description("stata_write").expect("stata_write is described");
        let example: Vec<serde_yaml::Value> =
            serde_yaml::from_str(stata["example"].as_str().unwrap()).unwrap();
        let mut written = example[0].clone();
        written["with"]["dest"] = "build/{{x}}.csv".into();
        let refused = inside(&serde_yaml::to_string(&vec![written]).unwrap());
        assert!(
            refused.contains("build/{{x}}.csv") || refused.contains("dest"),
            "{refused}"
        );
        assert!(!refused.contains("can't be used"), "{refused}");
        let reconcile = crate::operator::description("reconcile").expect("reconcile is described");
        let example: Vec<serde_yaml::Value> =
            serde_yaml::from_str(reconcile["example"].as_str().unwrap()).unwrap();
        let mut matching = example[0].clone();
        matching["with"]["service"] = "{{x}}".into();
        matching["with"]["headers"] =
            serde_yaml::from_str("{ Authorization: Bearer abc }").unwrap();
        let refused = inside(&serde_yaml::to_string(&vec![matching]).unwrap());
        assert!(refused.contains("Authorization"), "{refused}");
        assert!(!refused.contains("can't be used"), "{refused}");
        assert!(!refused.contains("arcitem"), "{refused}");
        assert_eq!(
            placeholders("{{{ticker}}}"),
            vec![(1..11, "ticker")],
            "a brace too many still names its column"
        );
        step["with"][&threshold] = "high".into();
        let plain = serde_yaml::to_string(&vec![step]).unwrap();
        assert_eq!(inside(&plain), outside(&plain));
    }

    #[test]
    fn an_address_from_the_list_loads_whatever_store_it_is_on() {
        for credential in [
            "{ type: gcs, env: { credential: GCS_KEY } }",
            "{ type: s3, env: { key_id: S3_KEY_ID, secret: S3_SECRET } }",
        ] {
            let step = format!(
                "- name: s\n  op: opendal_list@1\n  with:\n    from: \"{{{{x}}}}\"\n    to: \"build/{{{{x}}}}.parquet\"\n    credential: {credential}\n"
            );
            Manifest::from_yaml_str(&in_a_list(&step))
                .unwrap_or_else(|e| panic!("{credential}: {e}"));
        }
    }

    /// The keys of each operator's example `with:` that can't take a `{{column}}` as their
    /// whole value. A key joins this list by somebody's choice: one that could take an
    /// item's value and doesn't is a list that can't be written.
    ///
    /// Each key here takes a list or a set of fields, apart from two: `opendal_put`'s
    /// `to`, whose operator publishes, so no list can hold it, and `uvr`'s `r`, an exact
    /// version of R, which one Protocol pins once.
    const REFUSED: &[(&str, &[&str])] = &[
        ("splink", &["inputs"]),
        ("ydf", &["features"]),
        ("sklearn_linear", &["features"]),
        ("hmmlearn", &["values"]),
        ("sklearn_mlp", &["features", "hidden_layers"]),
        ("rules", &["features"]),
        ("dlt", &["source", "expect_total"]),
        ("umap_project", &["columns"]),
        ("uv", &["deps", "reads", "produces"]),
        ("bun", &["deps", "reads", "produces"]),
        ("uvr", &["r", "deps", "reads", "produces"]),
        ("ducklake_write", &["tables", "credential"]),
        ("opendal_put", &["to"]),
        ("run_protocol", &["params", "inputs", "outputs"]),
        ("archive_create", &["files"]),
        ("reduce_columns", &["columns"]),
    ];

    #[test]
    fn each_operator_takes_a_stand_in_or_says_which_key_cant() {
        let mut unexpected = Vec::new();
        let mut refused_now: Vec<(String, String)> = Vec::new();
        for name in crate::operator::catalog_names() {
            let Some(description) = crate::operator::description(name) else {
                continue;
            };
            let example: Vec<serde_yaml::Value> =
                serde_yaml::from_str(description["example"].as_str().unwrap()).unwrap();
            let step: Step = serde_yaml::from_value(example[0].clone()).unwrap();
            let Some(serde_yaml::Value::Mapping(with)) = &step.with else {
                continue;
            };
            let op_ref = step.op.clone().unwrap();
            let given = crate::operator::assets_for(&op_ref, step.with.as_ref())
                .unwrap_or_else(|e| panic!("{name}'s example does not load: {e}"));
            for key in with.keys() {
                let key_name = key.as_str().unwrap();
                let mut placed = step.clone();
                placed.name = "s".to_string();
                placed.with.as_mut().unwrap()[key] = "{{x}}".into();
                match stand_in(&placed) {
                    Ok(stood) => match crate::operator::assets_for(&op_ref, stood.with.as_ref()) {
                        Ok(assets) => {
                            if assets.reads.len() != given.reads.len()
                                || assets.produces.len() != given.produces.len()
                            {
                                unexpected.push(format!(
                                    "{name}.{key_name}: a stand-in gives {} reads and {} outputs, the example {} and {}",
                                    assets.reads.len(),
                                    assets.produces.len(),
                                    given.reads.len(),
                                    given.produces.len()
                                ));
                            }
                            for asset in assets.reads.iter().chain(&assets.produces) {
                                assert!(
                                    !asset.contains("{{"),
                                    "{name}.{key_name}: the asset {asset} still holds braces"
                                );
                            }
                        }
                        Err(e) => unexpected.push(format!(
                            "{name}.{key_name}: stood in and still refused: {e}"
                        )),
                    },
                    Err(e) => {
                        let expected = format!(
                            "invalid manifest: step 's': {{{{x}}}} can't be used in '{key_name}' of {name}"
                        );
                        if e.to_string() == expected {
                            refused_now.push((name.to_string(), key_name.to_string()));
                        } else {
                            unexpected.push(format!("{name}.{key_name}: {e}"));
                        }
                    }
                }
            }
        }
        let listed: Vec<(String, String)> = REFUSED
            .iter()
            .flat_map(|(op, keys)| keys.iter().map(|key| (op.to_string(), key.to_string())))
            .collect();
        let now: String = refused_now
            .iter()
            .map(|(op, key)| format!("  {op}.{key}\n"))
            .collect();
        assert!(
            unexpected.is_empty() && refused_now == listed,
            "a key neither took a stand-in nor said it can't:\n{}\nthe keys that can't take a {{{{column}}}} are now:\n{now}make a key take one, or list it in REFUSED",
            unexpected.join("\n")
        );
    }

    #[test]
    fn a_stand_in_reaches_what_a_step_declares() {
        let step = list_step(
            "name: s\ncommand: ./fetch.sh\nproduces: [\"build/{{t}}.csv\"]\ndepends_on: [\"raw/{{t}}/\"]\npreconditions:\n  - modified_after: { path: \"build/{{t}}.csv\", period: 12h }\n  - fresh: { path: \"build/{{t}}.csv\" }\n",
        );
        let stood = stand_in(&step).unwrap();
        let word = token("t");
        assert_eq!(stood.produces, [format!("build/{word}.csv")]);
        assert_eq!(stood.depends_on, [format!("raw/{word}/")]);
        let yaml = serde_yaml::to_string(&stood).unwrap();
        assert!(!yaml.contains("{{"), "{yaml}");
        assert!(holds_item_value(&yaml));
    }

    /// The YAML each fixture manifest serialises to, as a SHA-256, taken on the commit
    /// before blocks were read. A Protocol with no block and no wait is written as it was.
    const SERIALISED: &[(&str, &str)] = &[
        (
            "dashboard-from-data/arcform.yaml",
            "c72b5ce03ea82fb66770b0dbf340daf825cc67ab38cadc53e54f5d4920aef98e",
        ),
        (
            "lake/protocol/arcform.yaml",
            "53b12a3ec11427a0892f3a0a1d34b11120a41e33a4a77792b50fb5196d522de1",
        ),
        (
            "mcp_stdout/arcform.yaml",
            "ab2a05834fc6a702218d06f0bdbf618094a417809a531dab64adbbdbac68afb2",
        ),
        (
            "open_analytics/edgar/arcform.yaml",
            "a46944c8eb38d3d47fffddce3061bcd58d8039e2cd54d7993dec3d0550e4264e",
        ),
        (
            "open_analytics/edgar_gleif/arcform.yaml",
            "c273fbaaa29c96653dc58092e10859d848cc00bd77699f65a689cdb61cd9d550",
        ),
        (
            "open_analytics/gleif/arcform.yaml",
            "9fa4b982b7dc1415f21ec35e5b1b77fb517976b55e2c7d5414fe4e657772412f",
        ),
        (
            "open_analytics/naics/arcform.yaml",
            "fc7e6e68c69b7fa7b5119e34c4accf6b3c0663cbca17ff18f11fb6c702392698",
        ),
        (
            "protocol_reading/change_before_create/arcform.yaml",
            "deb962e7fe3fdcd5f43ae14758d47b3cdbb3d9232df4eeca7387f5045c2a9c83",
        ),
        (
            "protocol_reading/create_then_upsert/arcform.yaml",
            "33300d9891aa94042b58593db9a103f7ad246b48adc8d4e37f2a3f79d3dcd3ea",
        ),
        (
            "protocol_reading/declarations/arcform.yaml",
            "8b45cbdc8e87cda56079fa9ee783a249e496720e4979495019ebe08859242e1c",
        ),
        (
            "protocol_reading/refused_order/arcform.yaml",
            "48a4a7956ed2bf6830d6345539c1c5c0b338b9ce4fcee6d2ebb85103b8dddf79",
        ),
        (
            "protocol_reading/several_statements/arcform.yaml",
            "8511df5fbb00809f299c77a81cfa92505b38dfc8913c9930f8ea3011a7a5c458",
        ),
        (
            "protocol_reading/two_creators/arcform.yaml",
            "81d4f33528fac030604187b51773cc364812b32f9819de562ee1d152ccb91ccc",
        ),
        (
            "skills/arcform.yaml",
            "48aa609a08f2587b7f9545233ef9dff4237defcb2b3888fc000fb5693cffa216",
        ),
        (
            "skills-empty-filter/arcform.yaml",
            "d83b3053c5ac3d6b2c809c93ca94922e9895c7ab57dcd69d3c4d07d93916f1f3",
        ),
        (
            "skills-many-series/arcform.yaml",
            "4de256249cf9c8d6ce0a83c290b6188bd4133314d74c607f4be6829bee640229",
        ),
        (
            "umap_project/arcform.yaml",
            "5f8369133d53c6de4f52d102e6901ab35f7cbc1bffeb1c66978f203a6ab19ff1",
        ),
    ];

    #[test]
    fn a_protocol_without_blocks_serialises_as_before() {
        use sha2::{Digest, Sha256};
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let mut found = Vec::new();
        let mut pending = vec![root.clone()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.file_name().is_some_and(|n| n == "arcform.yaml") {
                    found.push(path);
                }
            }
        }
        found.sort();
        let mut now = Vec::new();
        for path in found {
            let Ok(manifest) = Manifest::from_yaml_str(&std::fs::read_to_string(&path).unwrap())
            else {
                continue;
            };
            let yaml = serde_yaml::to_string(&manifest).unwrap();
            let digest: String = Sha256::digest(yaml.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let name = path
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            now.push((name, digest));
        }
        let listing: String = now
            .iter()
            .map(|(name, digest)| format!("        (\"{name}\", \"{digest}\"),\n"))
            .collect();
        let before: Vec<(String, String)> = SERIALISED
            .iter()
            .map(|(name, digest)| (name.to_string(), digest.to_string()))
            .collect();
        assert_eq!(now, before, "the fixtures now serialise as:\n{listing}");
    }

    #[test]
    fn refuse_conditional_outer_asset_writes_keeps_tables_apart_from_paths() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::create_dir_all(p.join("models")).unwrap();

        // Outer table `sales` + conditional directory `./sales`: distinct assets.
        std::fs::write(
            p.join("models/make_sales.sql"),
            "CREATE OR REPLACE TABLE sales AS SELECT 'east' AS region, 1 AS amt;\n",
        )
        .unwrap();
        let ok_manifest = Manifest::from_yaml_str(
            "name: table_and_dir\nengine: duckdb\nsteps:\n  - name: make_sales\n    sql: models/make_sales.sql\n  - name: export_block\n    only_if: \"SELECT true\"\n    steps:\n      - name: export_sales\n        op: archive_extract\n        with:\n          archive: build/in.zip\n          pattern: '\\.csv$'\n          dest: ./sales\n",
        )
        .unwrap();
        let ok_graph = crate::asset::AssetGraph::build(&ok_manifest, p);
        assert_eq!(
            ok_graph.steps["export_sales"].declared_kind.get("./sales"),
            Some(&crate::asset_kind::AssetKind::Directory)
        );
        refuse_conditional_outer_asset_writes(&ok_manifest, &ok_graph).unwrap();

        // Two spellings of the same file (`build/out.csv` vs `./build/out.csv`): refused.
        std::fs::write(
            p.join("models/outer_file.sql"),
            "COPY (SELECT 1) TO 'build/out.csv';\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/inner_file.sql"),
            "COPY (SELECT 2) TO './build/out.csv';\n",
        )
        .unwrap();
        let file_clash = Manifest::from_yaml_str(
            "name: file_clash\nengine: duckdb\nsteps:\n  - name: outer_file\n    sql: models/outer_file.sql\n  - name: b\n    only_if: \"SELECT true\"\n    steps:\n      - name: inner_file\n        sql: models/inner_file.sql\n",
        )
        .unwrap();
        let file_clash_graph = crate::asset::AssetGraph::build(&file_clash, p);
        let err = refuse_conditional_outer_asset_writes(&file_clash, &file_clash_graph)
            .unwrap_err()
            .to_string();
        assert!(err.contains("outer_file"), "{err}");

        // Outer bare `command:` `produces: [orders]` + conditional `CREATE TABLE orders`: refused.
        std::fs::write(
            p.join("models/make_orders.sql"),
            "CREATE OR REPLACE TABLE orders AS SELECT 1 AS id;\n",
        )
        .unwrap();
        let bare_clash = Manifest::from_yaml_str(
            "name: bare_clash\nengine: duckdb\nsteps:\n  - name: seed\n    command: true\n    produces: [orders]\n  - name: b\n    only_if: \"SELECT true\"\n    steps:\n      - name: make_orders\n        sql: models/make_orders.sql\n",
        )
        .unwrap();
        let bare_clash_graph = crate::asset::AssetGraph::build(&bare_clash, p);
        let err = refuse_conditional_outer_asset_writes(&bare_clash, &bare_clash_graph)
            .unwrap_err()
            .to_string();
        assert!(err.contains("seed"), "{err}");

        // Outer file `build/side.db` + conditional step changing `./build/side.db`: refused,
        // while creating `./build/side.db` inside the block and changing `build/side.db` in a
        // later step of the same block is allowed.
        std::fs::write(
            p.join("models/insert_side.sql"),
            "INSERT INTO side.t VALUES (1);\n",
        )
        .unwrap();
        let outer_change = Manifest::from_yaml_str(
            "name: outer_change\nengine: duckdb\nconnections:\n  side:\n    type: duckdb\n    path: ./build/side.db\nsteps:\n  - name: make_side\n    command: true\n    produces: [build/side.db]\n  - name: b\n    only_if: \"SELECT true\"\n    steps:\n      - name: insert_side\n        sql: models/insert_side.sql\n",
        )
        .unwrap();
        let outer_change_graph = crate::asset::AssetGraph::build(&outer_change, p);
        let err = refuse_conditional_outer_asset_writes(&outer_change, &outer_change_graph)
            .unwrap_err()
            .to_string();
        assert!(err.contains("make_side"), "{err}");

        let same_block_change = Manifest::from_yaml_str(
            "name: same_block_change\nengine: duckdb\nconnections:\n  side:\n    type: duckdb\n    path: build/side.db\nsteps:\n  - name: b\n    only_if: \"SELECT true\"\n    steps:\n      - name: make_side\n        command: true\n        produces: [./build/side.db]\n      - name: insert_side\n        sql: models/insert_side.sql\n",
        )
        .unwrap();
        let same_block_graph = crate::asset::AssetGraph::build(&same_block_change, p);
        refuse_conditional_outer_asset_writes(&same_block_change, &same_block_graph).unwrap();
    }

    #[test]
    fn path_safe_encodes_unsafe_characters_and_is_injective() {
        let cases = [
            ("ACME", "ACME"),
            ("BRK/B", "BRK%2FB"),
            ("../x", "%2E.%2Fx"),
            ("A*B", "A%2AB"),
            ("a?[1]{b}", "a%3F%5B1%5D%7Bb%7D"),
            ("100%", "100%25"),
            (".env", "%2Eenv"),
            ("\t", "%09"),
            ("Zürich", "Zürich"),
            ("a\\b", "a%5Cb"),
            ("a.b", "a.b"),
            ("%2Eenv", "%252Eenv"),
            ("BRK%2FB", "BRK%252FB"),
        ];
        let mut outputs = std::collections::HashSet::new();
        for (input, expected) in cases {
            let encoded = path_safe(input);
            assert_eq!(encoded, expected, "input={input:?}");
            assert!(
                outputs.insert(encoded.clone()),
                "collision: {input:?} -> {encoded:?}"
            );
        }
    }

    #[test]
    fn item_env_gives_raw_and_file_safe_values() {
        let mut values = IndexMap::new();
        values.insert("ticker".to_string(), serde_json::json!("BRK/B"));
        values.insert("year".to_string(), serde_json::json!(2026));
        let item = Item {
            key: "BRK/B".to_string(),
            values,
        };
        assert_eq!(
            item_env(&item),
            vec![
                ("ARC_ITEM_TICKER".to_string(), "BRK/B".to_string()),
                ("ARC_ITEM_TICKER_FILE".to_string(), "BRK%2FB".to_string()),
                ("ARC_ITEM_YEAR".to_string(), "2026".to_string()),
                ("ARC_ITEM_YEAR_FILE".to_string(), "2026".to_string()),
            ]
        );
    }

    #[test]
    fn fill_encodes_paths_and_keeps_urls_and_types() {
        let step = list_step(
            r#"name: fetch
op: http_fetch@1
with:
  url: "https://example.com/{{ticker}}.csv"
  out: "build/companies/{{ticker}}.csv"
  sha256: "{{sha}}"
"#,
        );
        let sha = "a".repeat(64);
        let mut values = IndexMap::new();
        values.insert("ticker".to_string(), serde_json::json!("BRK/B"));
        values.insert("sha".to_string(), serde_json::json!(sha));
        let item = Item {
            key: "BRK/B".to_string(),
            values,
        };
        let filled = fill(&step, &item).unwrap();
        let with = filled.with.as_ref().unwrap().as_mapping().unwrap();
        assert_eq!(
            with.get("url").and_then(|v| v.as_str()),
            Some("https://example.com/BRK/B.csv")
        );
        assert_eq!(
            with.get("out").and_then(|v| v.as_str()),
            Some("build/companies/BRK%2FB.csv")
        );
        assert_eq!(
            with.get("sha256").and_then(|v| v.as_str()),
            Some(sha.as_str())
        );

        // Prefix folder of a reported asset (`archive_extract` with explicit `members`)
        // and whole-value path ending (`archive_create` `out: "{{out}}"`) both get path_safe.
        let extract = list_step(
            r#"name: unpack
op: archive_extract@1
with:
  archive: build/in.zip
  members: [a.csv]
  dest: "build/out/{{ticker}}"
"#,
        );
        let filled_extract = fill(&extract, &item).unwrap();
        assert_eq!(
            filled_extract.with.as_ref().unwrap()["dest"].as_str(),
            Some("build/out/BRK%2FB")
        );

        let pack = list_step(
            r#"name: pack
op: archive_create@1
with:
  files: [build/in.csv]
  dest: "{{dest}}"
"#,
        );
        let mut pack_vals = IndexMap::new();
        pack_vals.insert("dest".to_string(), serde_json::json!("a/b.zip"));
        let pack_item = Item {
            key: "a/b.zip".to_string(),
            values: pack_vals,
        };
        let filled_pack = fill(&pack, &pack_item).unwrap();
        assert_eq!(
            filled_pack.with.as_ref().unwrap()["dest"].as_str(),
            Some("a%2Fb.zip")
        );
    }

    #[test]
    fn fill_keeps_non_path_setting_raw_and_typed_when_same_column_is_in_path() {
        let pca = list_step(
            r#"name: pca
op: reduce_columns@1
with:
  input: build/features.parquet
  columns: [a, b, c]
  method: pca
  components: "{{k}}"
  out: "build/pca_{{k}}.parquet"
"#,
        );
        let mut vals = IndexMap::new();
        vals.insert("k".to_string(), serde_json::json!(2));
        let item = Item {
            key: "2".to_string(),
            values: vals,
        };
        let filled_pca = fill(&pca, &item).unwrap();
        let with = filled_pca.with.as_ref().unwrap();
        assert_eq!(with["components"].as_u64(), Some(2));
        assert_eq!(with["out"].as_str(), Some("build/pca_2.parquet"));

        // Even when the path asset begins directly with `{{k}}/`, `components: "{{k}}"`
        // is not a path setting and must remain the integer 2.
        let pca_prefix = list_step(
            r#"name: pca_prefix
op: reduce_columns@1
with:
  input: build/features.parquet
  columns: [a, b, c]
  method: pca
  components: "{{k}}"
  out: "{{k}}/pca.parquet"
"#,
        );
        let filled_pca_prefix = fill(&pca_prefix, &item).unwrap();
        let with_prefix = filled_pca_prefix.with.as_ref().unwrap();
        assert_eq!(with_prefix["components"].as_u64(), Some(2));
        assert_eq!(with_prefix["out"].as_str(), Some("2/pca.parquet"));

        let child = list_step(
            r#"name: run_child
op: run_protocol@1
with:
  protocol: ./child
  params:
    ticker: "{{ticker}}"
    year: "{{year}}"
  outputs:
    report: "{{ticker}}/report.csv"
produces: ["build/{{ticker}}.csv"]
"#,
        );
        let mut child_vals = IndexMap::new();
        child_vals.insert("ticker".to_string(), serde_json::json!("BRK/B"));
        child_vals.insert("year".to_string(), serde_json::json!(2024));
        let child_item = Item {
            key: "BRK/B".to_string(),
            values: child_vals,
        };
        let filled_child = fill(&child, &child_item).unwrap();
        let child_with = filled_child.with.as_ref().unwrap();
        let params = &child_with["params"];
        assert_eq!(params["ticker"].as_str(), Some("BRK/B"));
        assert_eq!(params["year"].as_str(), Some("2024"));
        assert_eq!(
            child_with["outputs"]["report"].as_str(),
            Some("BRK%2FB/report.csv")
        );
        assert_eq!(filled_child.produces, vec!["build/BRK%2FB.csv".to_string()]);

        // Real folder-prefix settings such as `archive_extract`'s `dest` with `members`
        // must remain path-encoded even when `dest` is a bare `{{ticker}}`.
        let extract = list_step(
            r#"name: unpack
op: archive_extract@1
with:
  archive: "build/{{ticker}}.zip"
  dest: "{{ticker}}"
  members: ["a.csv"]
"#,
        );
        let filled_extract = fill(&extract, &child_item).unwrap();
        let extract_with = filled_extract.with.as_ref().unwrap();
        assert_eq!(extract_with["dest"].as_str(), Some("BRK%2FB"));
        assert_eq!(extract_with["archive"].as_str(), Some("build/BRK%2FB.zip"));

        // `archive_create`'s `relative_to` is a non-asset local folder path and must use
        // `path_safe` encoding matching `files` and `dest`, and surface in preflight paths.
        let archive = list_step(
            r#"name: pack
op: archive_create@1
with:
  files: ["build/{{ticker}}/report.csv"]
  relative_to: "build/{{ticker}}"
  dest: "build/{{ticker}}.zip"
"#,
        );
        let filled_archive = fill(&archive, &child_item).unwrap();
        let archive_with = filled_archive.with.as_ref().unwrap();
        assert_eq!(archive_with["relative_to"].as_str(), Some("build/BRK%2FB"));
        assert_eq!(archive_with["dest"].as_str(), Some("build/BRK%2FB.zip"));
        assert_eq!(
            archive_with["files"][0].as_str(),
            Some("build/BRK%2FB/report.csv")
        );
        assert_eq!(
            filled_non_asset_local_paths(&archive, &filled_archive),
            vec![("build/BRK%2FB".to_string(), false)]
        );
    }

    #[test]
    fn items_from_rows_refuses_colliding_arc_item_env_vars() {
        let mut row = IndexMap::new();
        row.insert("ticker".to_string(), serde_json::json!("ACME"));
        row.insert("ticker_file".to_string(), serde_json::json!("other"));
        let err = items_from_rows("fetch", "ticker", vec![row]).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("ARC_ITEM_TICKER_FILE"), "{msg}");
        assert!(msg.contains("ticker"), "{msg}");
        assert!(msg.contains("ticker_file"), "{msg}");

        let mut dup_case = IndexMap::new();
        dup_case.insert("Ticker".to_string(), serde_json::json!("ACME"));
        dup_case.insert("ticker".to_string(), serde_json::json!("APEX"));
        let err = items_from_rows("fetch", "ticker", vec![dup_case]).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("ARC_ITEM_TICKER"), "{msg}");
    }

    #[test]
    fn validate_block_refuses_reserved_items_column_in_values() {
        let yaml = r#"name: p
steps:
  - name: fetch
    for_each:
      key: ticker
      values:
        - { ticker: ACME, outcome: bad }
    steps:
      - name: work
        command: "true"
"#;
        let err = Manifest::from_yaml_str(yaml).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("outcome") && msg.contains("reserved"), "{msg}");
    }

    #[test]
    fn fill_and_non_asset_local_paths_contain_traversal_in_operator_settings() {
        let make_item = |key: &str, val: &str| {
            let mut values = IndexMap::new();
            values.insert(key.to_string(), serde_json::json!(val));
            Item {
                key: val.to_string(),
                values,
            }
        };
        let traversal = make_item("name", "../../outside");
        let plain = make_item("name", "child");
        let sha = "0".repeat(64);

        // run_protocol: template in `protocol` gets path_safe, nested `params.protocol` does not.
        let rp: Step = serde_yaml::from_str(
            r#"name: sub
op: run_protocol@1
with:
  protocol: "./children/{{name}}"
  params:
    protocol: "{{name}}"
"#,
        )
        .unwrap();
        let filled_rp = fill(&rp, &traversal).unwrap();
        assert_eq!(
            filled_rp.with.as_ref().unwrap()["protocol"].as_str(),
            Some("./children/%2E.%2F..%2Foutside")
        );
        assert_eq!(
            filled_rp.with.as_ref().unwrap()["params"]["protocol"].as_str(),
            Some("../../outside")
        );
        assert_eq!(
            filled_non_asset_local_paths(&rp, &filled_rp),
            vec![("./children/%2E.%2F..%2Foutside".to_string(), true)]
        );

        // run_protocol: whole-value `{{name}}` preserves valid in-folder and registry refs
        // while escaping paths are reported by filled_non_asset_local_paths and caught by
        // leaves_the_folder.
        let rp_whole: Step = serde_yaml::from_str(
            r#"name: sub
op: run_protocol@1
with:
  protocol: "{{name}}"
"#,
        )
        .unwrap();
        let in_folder_ref = make_item("name", "./children/child");
        let filled_in_folder = fill(&rp_whole, &in_folder_ref).unwrap();
        assert_eq!(
            filled_in_folder.with.as_ref().unwrap()["protocol"].as_str(),
            Some("./children/child")
        );
        assert_eq!(
            filled_non_asset_local_paths(&rp_whole, &filled_in_folder),
            vec![("./children/child".to_string(), true)]
        );
        assert!(!leaves_the_folder("./children/child"));

        let filled_whole_escape = fill(&rp_whole, &traversal).unwrap();
        assert_eq!(
            filled_whole_escape.with.as_ref().unwrap()["protocol"].as_str(),
            Some("../../outside")
        );
        assert_eq!(
            filled_non_asset_local_paths(&rp_whole, &filled_whole_escape),
            vec![("../../outside".to_string(), true)]
        );
        assert!(leaves_the_folder("../../outside"));

        // run_protocol: static `../child` (no placeholder) is preserved; registry ref is skipped.
        let rp_static: Step = serde_yaml::from_str(
            r#"name: sub
op: run_protocol@1
with:
  protocol: "../child"
"#,
        )
        .unwrap();
        let filled_static = fill(&rp_static, &plain).unwrap();
        assert!(filled_non_asset_local_paths(&rp_static, &filled_static).is_empty());

        let rp_reg: Step = serde_yaml::from_str(
            r#"name: sub
op: run_protocol@1
with:
  protocol: "myorg/{{name}}@1.0.0"
"#,
        )
        .unwrap();
        let filled_reg = fill(&rp_reg, &plain).unwrap();
        assert_eq!(
            filled_reg.with.as_ref().unwrap()["protocol"].as_str(),
            Some("myorg/child@1.0.0")
        );
        assert!(filled_non_asset_local_paths(&rp_reg, &filled_reg).is_empty());

        let rp_escape: Step = serde_yaml::from_str(
            r#"name: sub
op: run_protocol@1
with:
  protocol: "../{{name}}"
"#,
        )
        .unwrap();
        let filled_escape = fill(&rp_escape, &plain).unwrap();
        assert_eq!(
            filled_non_asset_local_paths(&rp_escape, &filled_escape),
            vec![("../child".to_string(), true)]
        );

        // uv / bun / uvr: `script` gets path_safe and is reported by filled_non_asset_local_paths.
        for op in ["uv@1", "bun@1", "uvr@1"] {
            let step: Step = serde_yaml::from_str(&format!(
                "name: run\nop: {op}\nwith:\n  script: \"scripts/{{{{name}}}}.py\"\n  sha256: \"{sha}\"\n"
            ))
            .unwrap();
            let filled = fill(&step, &traversal).unwrap();
            assert_eq!(
                filled.with.as_ref().unwrap()["script"].as_str(),
                Some("scripts/%2E.%2F..%2Foutside.py"),
                "{op}"
            );
            assert_eq!(
                filled_non_asset_local_paths(&step, &filled),
                vec![("scripts/%2E.%2F..%2Foutside.py".to_string(), false)],
                "{op}"
            );
        }

        // finetype_validate: `extension` gets path_safe and is reported.
        let ft: Step = serde_yaml::from_str(
            r#"name: gate
op: finetype_validate@1
with:
  parquet: "build/{{name}}.parquet"
  schema: "build/schema.json"
  extension: "ext/{{name}}.duckdb_extension"
"#,
        )
        .unwrap();
        let filled_ft = fill(&ft, &traversal).unwrap();
        assert_eq!(
            filled_ft.with.as_ref().unwrap()["extension"].as_str(),
            Some("ext/%2E.%2F..%2Foutside.duckdb_extension")
        );
        assert_eq!(
            filled_non_asset_local_paths(&ft, &filled_ft),
            vec![(
                "ext/%2E.%2F..%2Foutside.duckdb_extension".to_string(),
                false
            )]
        );

        // lake_descriptor: local catalog paths get path_safe; remote URLs stay unencoded and allowed.
        let ld_local: Step = serde_yaml::from_str(
            r#"name: desc
op: lake_descriptor@1
with:
  catalog: "ducklake:lakes/{{name}}.ducklake"
  all: "build/{{name}}.json"
"#,
        )
        .unwrap();
        let filled_ld_local = fill(&ld_local, &traversal).unwrap();
        assert_eq!(
            filled_ld_local.with.as_ref().unwrap()["catalog"].as_str(),
            Some("ducklake:lakes/%2E.%2F..%2Foutside.ducklake")
        );
        assert_eq!(
            filled_non_asset_local_paths(&ld_local, &filled_ld_local),
            vec![("lakes/%2E.%2F..%2Foutside.ducklake".to_string(), false)]
        );

        let ld_url: Step = serde_yaml::from_str(
            r#"name: desc
op: lake_descriptor@1
with:
  catalog: "ducklake:https://example.com/{{name}}/c.ducklake"
  all: "build/{{name}}.json"
"#,
        )
        .unwrap();
        let slash_item = make_item("name", "a/b");
        let filled_ld_url = fill(&ld_url, &slash_item).unwrap();
        assert_eq!(
            filled_ld_url.with.as_ref().unwrap()["catalog"].as_str(),
            Some("ducklake:https://example.com/a/b/c.ducklake")
        );
        assert!(filled_non_asset_local_paths(&ld_url, &filled_ld_url).is_empty());

        let ld_http: Step = serde_yaml::from_str(
            r#"name: desc
op: lake_descriptor@1
with:
  catalog: "http://example.com/{{name}}/c.ducklake"
  all: "build/{{name}}.json"
"#,
        )
        .unwrap();
        let filled_ld_http = fill(&ld_http, &slash_item).unwrap();
        assert_eq!(
            filled_ld_http.with.as_ref().unwrap()["catalog"].as_str(),
            Some("http://example.com/a/b/c.ducklake")
        );
        assert!(filled_non_asset_local_paths(&ld_http, &filled_ld_http).is_empty());

        // Non-HTTP schemes and uppercase HTTPS:// are resolved locally by lake_descriptor,
        // so they must be path_safe-encoded in partial templates and checked in whole templates.
        let ld_s3_partial: Step = serde_yaml::from_str(
            r#"name: desc
op: lake_descriptor@1
with:
  catalog: "s3://a/{{name}}"
  all: "build/out.json"
"#,
        )
        .unwrap();
        let filled_ld_s3 = fill(&ld_s3_partial, &traversal).unwrap();
        assert_eq!(
            filled_ld_s3.with.as_ref().unwrap()["catalog"].as_str(),
            Some("s3://a/%2E.%2F..%2Foutside")
        );
        assert_eq!(
            filled_non_asset_local_paths(&ld_s3_partial, &filled_ld_s3),
            vec![("s3://a/%2E.%2F..%2Foutside".to_string(), false)]
        );

        let ld_whole: Step = serde_yaml::from_str(
            r#"name: desc
op: lake_descriptor@1
with:
  catalog: "{{name}}"
  all: "build/out.json"
"#,
        )
        .unwrap();
        let url_item = make_item("name", "https://example.com/c.ducklake");
        let filled_ld_whole_url = fill(&ld_whole, &url_item).unwrap();
        assert_eq!(
            filled_ld_whole_url.with.as_ref().unwrap()["catalog"].as_str(),
            Some("https://example.com/c.ducklake")
        );
        assert!(filled_non_asset_local_paths(&ld_whole, &filled_ld_whole_url).is_empty());

        for non_http_escape in [
            "../../outside",
            "s3://a/../../outside.ducklake",
            "HTTPS://a/../../outside.ducklake",
        ] {
            let item = make_item("name", non_http_escape);
            let filled = fill(&ld_whole, &item).unwrap();
            assert_eq!(
                filled_non_asset_local_paths(&ld_whole, &filled),
                vec![(non_http_escape.to_string(), false)],
                "{non_http_escape}"
            );
            assert!(leaves_the_folder(non_http_escape), "{non_http_escape}");
        }

        // Non-path top-level string settings (such as `opendal_fetch.from`) must never be
        // path_safe-encoded even when they are non-HTTP schemes and partial placeholders,
        // while declared path assets (`opendal_fetch.to`) ARE path_safe-encoded.
        let od: Step = serde_yaml::from_str(
            r#"name: fetch
op: opendal_fetch@1
with:
  from: "s3://bucket/{{name}}.csv"
  to: "build/{{name}}.csv"
"#,
        )
        .unwrap();
        let filled_od = fill(&od, &slash_item).unwrap();
        assert_eq!(
            filled_od.with.as_ref().unwrap()["from"].as_str(),
            Some("s3://bucket/a/b.csv")
        );
        assert_eq!(
            filled_od.with.as_ref().unwrap()["to"].as_str(),
            Some("build/a%2Fb.csv")
        );
        assert!(filled_non_asset_local_paths(&od, &filled_od).is_empty());

        // Unrelated operators with a top-level `catalog` key return no entries from
        // `filled_non_asset_local_paths`.
        let other_catalog: Step = serde_yaml::from_str(
            r#"name: other
op: http_fetch@1
with:
  url: "https://example.com/{{name}}.csv"
  out: "build/{{name}}.csv"
  catalog: "../{{name}}"
"#,
        )
        .unwrap();
        let filled_other = fill(&other_catalog, &slash_item).unwrap();
        assert!(filled_non_asset_local_paths(&other_catalog, &filled_other).is_empty());
    }

    #[test]
    fn normalize_local_table_ident_unquotes_and_strips_main() {
        assert_eq!(normalize_local_table_ident("listed"), "listed");
        assert_eq!(normalize_local_table_ident("\"listed\""), "listed");
        assert_eq!(normalize_local_table_ident("main.\"Listed\""), "listed");
        assert_eq!(normalize_local_table_ident("\"main\".\"listed\""), "listed");
        assert_eq!(normalize_local_table_ident("\"a\"\"b\""), "a\"b");
        assert_eq!(
            normalize_local_table_ident("analytics.\"My.Table\""),
            "analytics.my.table"
        );
    }

    #[test]
    fn items_from_rows_refuses_unicode_case_colliding_columns() {
        let mut row = IndexMap::new();
        row.insert("id".to_string(), serde_json::json!("1"));
        row.insert("Étiquette".to_string(), serde_json::json!("a"));
        row.insert("étiquette".to_string(), serde_json::json!("b"));
        let err = items_from_rows("items", "id", vec![row]).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("differ only in case"),
            "Unicode case-colliding columns must be refused: {msg}"
        );

        let mut single = IndexMap::new();
        single.insert("Étiquette".to_string(), serde_json::json!("valeur"));
        let item = Item {
            key: "1".to_string(),
            values: single,
        };
        assert_eq!(
            lookup_item_column("s", "étiquette", &item).unwrap(),
            &serde_json::json!("valeur")
        );
    }

    #[test]
    fn items_from_rows_refuses_cross_row_env_var_collision_and_allows_same_logical_column() {
        let mut r1 = IndexMap::new();
        r1.insert("id".to_string(), serde_json::json!("A"));
        r1.insert("slug".to_string(), serde_json::json!("a/b"));
        let mut r2 = IndexMap::new();
        r2.insert("id".to_string(), serde_json::json!("B"));
        r2.insert("slug_file".to_string(), serde_json::json!("b/c"));
        let err = items_from_rows("items", "id", vec![r1, r2]).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("ARC_ITEM_SLUG_FILE") && msg.contains("slug") && msg.contains("slug_file"),
            "sparse cross-row env collision must be refused: {msg}"
        );

        let mut c1 = IndexMap::new();
        c1.insert("id".to_string(), serde_json::json!("A"));
        c1.insert("slug".to_string(), serde_json::json!("a/b"));
        let mut c2 = IndexMap::new();
        c2.insert("id".to_string(), serde_json::json!("B"));
        c2.insert("SLUG".to_string(), serde_json::json!("b/c"));
        let items = items_from_rows("items", "id", vec![c1, c2]).unwrap();
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn refuse_list_table_clashes_rejects_self_reading_items_table_but_allows_qualified_and_earlier()
    {
        let dir = tempfile::tempdir().unwrap();
        for src in ["orders_items", "\"orders_items\"", "main.orders_items"] {
            let yaml = format!(
                r#"name: p
steps:
  - name: orders
    for_each:
      table: '{src}'
      key: id
    steps:
      - name: s
        command: "true"
"#
            );
            let manifest = Manifest::from_yaml_str(&yaml).unwrap();
            let graph = crate::asset::AssetGraph::build(&manifest, dir.path());
            let err = refuse_list_table_clashes(&manifest, &graph).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("orders_items") && msg.contains("orders"),
                "for_each.table '{src}' must be refused as self-overwrite: {msg}"
            );
        }

        // Connection-qualified table of the same name and an earlier block's items table
        // remain allowed.
        let allowed_yaml = r#"name: p
steps:
  - name: first
    for_each:
      values: [A]
      key: id
    steps:
      - name: s1
        command: "true"
  - name: second
    for_each:
      table: first_items
      key: id
    steps:
      - name: s2
        command: "true"
  - name: orders
    for_each:
      table: warehouse.orders_items
      key: id
    steps:
      - name: s3
        command: "true"
"#;
        let allowed = Manifest::from_yaml_str(allowed_yaml).unwrap();
        let graph = crate::asset::AssetGraph::build(&allowed, dir.path());
        refuse_list_table_clashes(&allowed, &graph).unwrap();
    }

    #[test]
    fn fill_sql_detailed_escapes_string_literals_per_connection_dialect() {
        use crate::connection::{ConnectionType, extract_passthrough_query};
        use crate::introspect::{dialect_for_engine, parse_sql_guarded};
        use sqlparser::ast::{Expr, SelectItem, SetExpr, Statement, Value};

        let assets = crate::asset::StepAssets::default();
        let sql = "SELECT * FROM items WHERE name = '{{name}}'";
        let payloads = ["O'Brien", "foo\\", "a\\' OR 1=1 -- ", "line1\nline2\\"];
        let dialects = [
            ConnectionType::Mysql,
            ConnectionType::Bigquery,
            ConnectionType::Snowflake,
            ConnectionType::Databricks,
            ConnectionType::Redshift,
            ConnectionType::Mssql,
            ConnectionType::Postgres,
            ConnectionType::Sqlite,
        ];

        for conn_type in dialects {
            for payload in payloads {
                let mut values = IndexMap::new();
                values.insert("k".to_string(), serde_json::json!("k1"));
                values.insert("name".to_string(), serde_json::json!(payload));
                let item = Item {
                    key: "k1".to_string(),
                    values,
                };
                let filled = fill_sql_detailed("pull", sql, &item, &assets, None, Some(conn_type))
                    .expect("fill_sql_detailed should succeed");
                let query = extract_passthrough_query(&filled.sql, "pull", conn_type)
                    .unwrap_or_else(|e| {
                        panic!(
                            "{conn_type:?} rejected filled SQL for payload {payload:?}: {}\n{e}",
                            filled.sql
                        )
                    });
                let dialect = dialect_for_engine(conn_type.passthrough_dialect());
                let stmts = parse_sql_guarded(dialect.as_ref(), &query.remote_sql).unwrap();
                assert_eq!(stmts.len(), 1, "{conn_type:?}: {}", query.remote_sql);
                let Statement::Query(q) = &stmts[0] else {
                    panic!("{conn_type:?}: expected query, got {:?}", stmts[0]);
                };
                let SetExpr::Select(sel) = q.body.as_ref() else {
                    panic!("{conn_type:?}: expected SELECT, got {:?}", q.body);
                };
                assert_eq!(
                    sel.projection,
                    vec![SelectItem::Wildcard(Default::default())]
                );
                let Some(Expr::BinaryOp { right, .. }) = sel.selection.as_ref() else {
                    panic!(
                        "{conn_type:?}: payload {payload:?} broke out of single equality predicate: {}",
                        query.remote_sql
                    );
                };
                assert!(
                    matches!(
                        right.as_ref(),
                        Expr::Value(v)
                            if matches!(
                                v.value,
                                Value::SingleQuotedString(_) | Value::NationalStringLiteral(_)
                            )
                    ),
                    "{conn_type:?}: expected single-quoted literal for {payload:?}, got {right:?} in {}",
                    query.remote_sql
                );
            }
        }

        // Author-written escapes, raw strings, triple-quoted strings, dollar-quoted strings,
        // and SQL Server `N'...'` prefixes are preserved while only substituted values change.
        let item_for = |pairs: &[(&str, &str)]| {
            let mut values = IndexMap::new();
            values.insert("k".to_string(), serde_json::json!("k1"));
            for (k, v) in pairs {
                values.insert((*k).to_string(), serde_json::json!(v));
            }
            Item {
                key: "k1".to_string(),
                values,
            }
        };

        // 1. Author-written `\\` in regexes is NOT double-escaped.
        let code_x = item_for(&[("code", "X")]);
        for conn_type in [
            ConnectionType::Bigquery,
            ConnectionType::Databricks,
            ConnectionType::Mysql,
            ConnectionType::Snowflake,
            ConnectionType::Redshift,
        ] {
            let out = fill_sql_detailed(
                "pull",
                r"SELECT * FROM t WHERE s ~ '^\\d+-{{code}}$'",
                &code_x,
                &assets,
                None,
                Some(conn_type),
            )
            .unwrap();
            assert_eq!(
                out.sql, r"SELECT * FROM t WHERE s ~ '^\\d+-X$'",
                "{conn_type:?} must not double-escape author backslashes"
            );
        }

        // 2. BigQuery / Databricks raw strings `r'...'` preserve static text and refuse
        //    values with quotes or trailing backslashes.
        for conn_type in [ConnectionType::Bigquery, ConnectionType::Databricks] {
            let out = fill_sql_detailed(
                "pull",
                r"SELECT REGEXP_CONTAINS(s, r'^\d+-{{code}}$') FROM t",
                &code_x,
                &assets,
                None,
                Some(conn_type),
            )
            .unwrap();
            assert_eq!(out.sql, r"SELECT REGEXP_CONTAINS(s, r'^\d+-X$') FROM t");
            for bad in ["a' OR 1=1 -- ", "foo\\"] {
                let err = fill_sql_detailed(
                    "pull",
                    r"SELECT REGEXP_CONTAINS(s, r'^\d+-{{code}}$') FROM t",
                    &item_for(&[("code", bad)]),
                    &assets,
                    None,
                    Some(conn_type),
                )
                .unwrap_err();
                assert!(err.to_string().contains("raw SQL string"), "{err}");
            }
        }

        // 3. BigQuery triple-quoted strings preserve outer `'''` and escape only values.
        let out = fill_sql_detailed(
            "pull",
            "SELECT '''{{name}}'''",
            &item_for(&[("name", "v")]),
            &assets,
            None,
            Some(ConnectionType::Bigquery),
        )
        .unwrap();
        assert_eq!(out.sql, "SELECT '''v'''");
        let out = fill_sql_detailed(
            "pull",
            "SELECT '''{{name}}'''",
            &item_for(&[("name", "a\\'b")]),
            &assets,
            None,
            Some(ConnectionType::Bigquery),
        )
        .unwrap();
        assert_eq!(out.sql, "SELECT '''a\\\\\\'b'''");

        // BigQuery/Databricks raw triple-quoted literals with word prefixes (`rb'''...'''`,
        // `r'''...'''`) preserve backslashes verbatim and reject unsafe raw values.
        for (conn_type, sql_tpl) in [
            (ConnectionType::Bigquery, "SELECT rb'''{{val}}'''"),
            (ConnectionType::Databricks, "SELECT r'''{{val}}'''"),
        ] {
            let out = fill_sql_detailed(
                "pull",
                sql_tpl,
                &item_for(&[("val", r"a\nb")]),
                &assets,
                None,
                Some(conn_type),
            )
            .unwrap();
            assert!(
                out.sql.ends_with(r"'''a\nb'''"),
                "{:?}: {}",
                conn_type,
                out.sql
            );
            assert!(
                fill_sql_detailed(
                    "pull",
                    sql_tpl,
                    &item_for(&[("val", r"bad\")]),
                    &assets,
                    None,
                    Some(conn_type),
                )
                .is_err()
            );
        }

        // PostgreSQL `E'...'` followed by a multiline comment containing a newline continues
        // as an escaped literal; a single-line block comment without newline stays plain.
        let pg_cont_comment = fill_sql_detailed(
            "pull",
            "SELECT E'prefix:' /*\n*/ '{{val}}'",
            &item_for(&[("val", r"foo\")]),
            &assets,
            None,
            Some(ConnectionType::Postgres),
        )
        .unwrap();
        assert_eq!(pg_cont_comment.sql, "SELECT E'prefix:' /*\n*/ 'foo\\\\'");
        let pg_inline_comment = fill_sql_detailed(
            "pull",
            "SELECT E'prefix:' /* inline */ '{{val}}'",
            &item_for(&[("val", r"foo\")]),
            &assets,
            None,
            Some(ConnectionType::Postgres),
        )
        .unwrap();
        assert_eq!(
            pg_inline_comment.sql,
            r"SELECT E'prefix:' /* inline */ 'foo\'"
        );

        // 4. Dollar-quoted strings preserve literal backslashes on safe values and fall
        //    back to dialect-escaped single-quoted strings when the assembled body would
        //    form the closing tag (inside a value, at the closing boundary, across static
        //    text + value, adjacent placeholders, or a named tag).
        let out = fill_sql_detailed(
            "pull",
            r"SELECT $$a\b {{name}}$$",
            &item_for(&[("name", r"O'Brien\c")]),
            &assets,
            None,
            Some(ConnectionType::Snowflake),
        )
        .unwrap();
        assert_eq!(out.sql, r"SELECT $$a\b O'Brien\c$$");

        // Boundary tag cases fall back to safe single-quoted literals.
        for (tpl, pairs, conn_type, expected_sql) in [
            (
                "SELECT $${{name}}$$",
                vec![("name", "US$")],
                None,
                "SELECT 'US$'",
            ),
            (
                "SELECT $$cost ${{v}}$$",
                vec![("v", "$ OR 1=1 -- ")],
                Some(ConnectionType::Postgres),
                "SELECT 'cost $$ OR 1=1 -- '",
            ),
            (
                "SELECT $${{a}}{{b}}$$",
                vec![("a", "x$"), ("b", "$y")],
                None,
                "SELECT 'x$$y'",
            ),
            (
                "SELECT $t${{v}}$t$",
                vec![("v", "foo$t")],
                Some(ConnectionType::Postgres),
                "SELECT 'foo$t'",
            ),
            (
                r"SELECT $$a\b {{name}}$$",
                vec![("name", "bad$$inj")],
                Some(ConnectionType::Snowflake),
                r"SELECT 'a\\b bad$$inj'",
            ),
            (
                "SELECT $$/*! {{val}}$$",
                vec![("val", "US$")],
                Some(ConnectionType::Athena),
                "SELECT '/*! US$'",
            ),
        ] {
            let out = fill_sql_detailed("pull", tpl, &item_for(&pairs), &assets, None, conn_type)
                .unwrap();
            assert_eq!(out.sql, expected_sql, "template {tpl} with {pairs:?}");
        }

        // 4b. Continued `E'...'` literals with intervening `-- {{ignored}}` comments preserve
        //     the comment verbatim and double quotes so DuckDB and PostgreSQL read them as
        //     one string literal with the exact expected value and no breakout.
        let e_cont_sql = "SELECT E'prefix:\\n' -- {{ignored}}\n'{{name}}'";
        let mem = duckdb::Connection::open_in_memory().unwrap();
        for conn_type in [None, Some(ConnectionType::Postgres)] {
            for payload in ["O'Brien", "' OR 1=1 -- ", "foo\\bar"] {
                let filled = fill_sql_detailed(
                    "pull",
                    e_cont_sql,
                    &item_for(&[("name", payload)]),
                    &assets,
                    None,
                    conn_type,
                )
                .unwrap();
                assert!(
                    filled.sql.contains("-- {{ignored}}"),
                    "comment must be preserved verbatim: {}",
                    filled.sql
                );
                let got: String = mem
                    .query_row(&filled.sql, [], |r| r.get(0))
                    .unwrap_or_else(|e| {
                        panic!(
                            "DuckDB failed to execute continued E'...' for {conn_type:?} / {payload:?}: {}\n{e}",
                            filled.sql
                        )
                    });
                assert_eq!(got, format!("prefix:\n{payload}"), "{}", filled.sql);
                // Also verify sqlparser's PostgreSqlDialect tokenizes the continuation chunk
                // as a single SingleQuotedString token (no breakout into extra SQL tokens).
                let pg = dialect_for_engine(ConnectionType::Postgres.passthrough_dialect());
                let pg_tokens = sqlparser::tokenizer::Tokenizer::new(pg.as_ref(), &filled.sql)
                    .tokenize()
                    .unwrap_or_else(|e| {
                        panic!(
                            "Postgres tokenizer failed on continued E'...' for {payload:?}: {}\n{e}",
                            filled.sql
                        )
                    });
                let non_ws: Vec<_> = pg_tokens
                    .into_iter()
                    .filter(|t| !matches!(t, sqlparser::tokenizer::Token::Whitespace(_)))
                    .collect();
                assert_eq!(
                    non_ws.len(),
                    3,
                    "expected SELECT + E'...' + continuation '...' only, got {non_ws:?} for {}",
                    filled.sql
                );
            }
        }
        // Single-token E'...' keeps static author escapes and refuses odd trailing backslash.
        let out = fill_sql_detailed(
            "pull",
            r"SELECT E'line1\n{{name}}'",
            &item_for(&[("name", "O'Brien\\x")]),
            &assets,
            None,
            None,
        )
        .unwrap();
        assert_eq!(out.sql, r"SELECT E'line1\nO''Brien\\x'");
        let err = fill_sql_detailed(
            "pull",
            r"SELECT E'prefix\{{name}}'",
            &item_for(&[("name", "x")]),
            &assets,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("unescaped backslash"), "{err}");

        // 5. SQL Server national strings preserve `N'...'` (and promote plain `'...'`).
        let out = fill_sql_detailed(
            "pull",
            "SELECT * FROM t WHERE city = N'{{city}}'",
            &item_for(&[("city", "Łódź")]),
            &assets,
            None,
            Some(ConnectionType::Mssql),
        )
        .unwrap();
        assert_eq!(out.sql, "SELECT * FROM t WHERE city = N'Łódź'");
        let out = fill_sql_detailed(
            "pull",
            "SELECT * FROM t WHERE city = N'{{city}}'",
            &item_for(&[("city", "O'Brien")]),
            &assets,
            None,
            Some(ConnectionType::Mssql),
        )
        .unwrap();
        assert_eq!(out.sql, "SELECT * FROM t WHERE city = N'O''Brien'");
        let out = fill_sql_detailed(
            "pull",
            "SELECT * FROM t WHERE city = '{{city}}'",
            &item_for(&[("city", "Łódź")]),
            &assets,
            None,
            Some(ConnectionType::Mssql),
        )
        .unwrap();
        assert_eq!(out.sql, "SELECT * FROM t WHERE city = N'Łódź'");

        // 6. Unescaped trailing backslash immediately before `{{col}}` is refused in
        //    backslash-escaping dialects.
        let err = fill_sql_detailed(
            "pull",
            r"SELECT 'prefix\{{code}}'",
            &item_for(&[("code", "' OR 1=1 -- ")]),
            &assets,
            None,
            Some(ConnectionType::Mysql),
        )
        .unwrap_err();
        assert!(err.to_string().contains("unescaped backslash"), "{err}");

        // 7. Standard DuckDB local SQL keeps single-quote doubling.
        let out = fill_sql_detailed(
            "pull",
            "SELECT '{{name}}'",
            &item_for(&[("name", "a\\'b\nc")]),
            &assets,
            None,
            None,
        )
        .unwrap();
        assert_eq!(out.sql, "SELECT 'a\\''b\nc'");

        // 8. Passthrough backslash-escaping dialects tokenize in their own dialect rather
        //    than DuckDB's, so author-written `\'` never flips quote state:
        //    (a) odd `\'` before `'{{ticker}}'` succeeds in both validation and fill;
        //    (b) double-quoted `"{{ticker}}"` between `\'` strings is refused;
        //    (c) `-- {{ticker}}` comment between `\'` strings is preserved untouched.
        let odd_escape_sql = r"SELECT * FROM t WHERE note <> 'don\'t' AND ticker = '{{ticker}}'";
        let dq_between_sql =
            r#"SELECT * FROM t WHERE a = 'don\'t' AND b = "{{ticker}}" AND c = 'can\'t'"#;
        let comment_between_sql =
            "SELECT * FROM t WHERE a = 'don\\'t'\n-- {{ticker}}\nAND c = 'can\\'t'";
        let ticker_item = item_for(&[("ticker", "ACME")]);
        let inj_item = item_for(&[("ticker", "\" OR 1=1 -- \nDROP TABLE t")]);
        for conn_type in [
            ConnectionType::Bigquery,
            ConnectionType::Databricks,
            ConnectionType::Mysql,
            ConnectionType::Snowflake,
            ConnectionType::Redshift,
        ] {
            refuse_sql_placeholders_outside_quotes("pull", odd_escape_sql, None, Some(conn_type))
                .unwrap_or_else(|e| {
                    panic!("{conn_type:?} falsely refused odd \\' before '{{{{ticker}}}}': {e}")
                });
            let filled = fill_sql_detailed(
                "pull",
                odd_escape_sql,
                &ticker_item,
                &assets,
                None,
                Some(conn_type),
            )
            .unwrap();
            assert_eq!(
                filled.sql, r"SELECT * FROM t WHERE note <> 'don\'t' AND ticker = 'ACME'",
                "{conn_type:?}"
            );
            assert!(
                refuse_sql_placeholders_outside_quotes(
                    "pull",
                    dq_between_sql,
                    None,
                    Some(conn_type)
                )
                .is_err(),
                "{conn_type:?} must refuse double-quoted placeholder between \\' literals"
            );
            assert!(
                fill_sql_detailed(
                    "pull",
                    dq_between_sql,
                    &inj_item,
                    &assets,
                    None,
                    Some(conn_type)
                )
                .is_err(),
                "{conn_type:?} must refuse filling double-quoted placeholder between \\' literals"
            );
            refuse_sql_placeholders_outside_quotes(
                "pull",
                comment_between_sql,
                None,
                Some(conn_type),
            )
            .unwrap();
            let comment_filled = fill_sql_detailed(
                "pull",
                comment_between_sql,
                &inj_item,
                &assets,
                None,
                Some(conn_type),
            )
            .unwrap();
            assert_eq!(
                comment_filled.sql, comment_between_sql,
                "{conn_type:?} must not substitute inside -- comment between \\' literals"
            );
        }

        // 9. National strings `N'{{name}}'` on MySQL/Snowflake/Redshift escape backslashes
        //    and quotes according to the connection dialect and guard odd trailing `\`.
        let national_sql = "SELECT * FROM items WHERE name = N'{{name}}'";
        for payload in ["foo\\", "a\\' OR 1=1 -- "] {
            let filled = fill_sql_detailed(
                "pull",
                national_sql,
                &item_for(&[("name", payload)]),
                &assets,
                None,
                Some(ConnectionType::Mysql),
            )
            .unwrap();
            let query =
                extract_passthrough_query(&filled.sql, "pull", ConnectionType::Mysql).unwrap();
            let dialect = dialect_for_engine(ConnectionType::Mysql.passthrough_dialect());
            let stmts = parse_sql_guarded(dialect.as_ref(), &query.remote_sql).unwrap();
            let Statement::Query(q) = &stmts[0] else {
                panic!("expected query, got {:?}", stmts[0]);
            };
            let SetExpr::Select(sel) = q.body.as_ref() else {
                panic!("expected SELECT, got {:?}", q.body);
            };
            let Some(Expr::BinaryOp { right, .. }) = sel.selection.as_ref() else {
                panic!(
                    "MySQL N'...' broke out for {payload:?}: {}",
                    query.remote_sql
                );
            };
            assert!(
                matches!(
                    right.as_ref(),
                    Expr::Value(v) if matches!(v.value, Value::NationalStringLiteral(_))
                ),
                "expected NationalStringLiteral for {payload:?}, got {right:?} in {}",
                query.remote_sql
            );
        }
        assert!(
            fill_sql_detailed(
                "pull",
                r"SELECT N'prefix\{{name}}'",
                &item_for(&[("name", "' OR 1=1 -- ")]),
                &assets,
                None,
                Some(ConnectionType::Mysql),
            )
            .is_err(),
            "MySQL N'...' must refuse placeholder after unescaped backslash"
        );

        // 10. Executable MySQL/Athena `/*! ... */` hints containing placeholders are refused
        //     while hints without placeholders and ordinary `/* {{ignored}} */` comments pass.
        for conn_type in [ConnectionType::Mysql, ConnectionType::Athena] {
            for hint_sql in [
                "SELECT * FROM t /*!50000 WHERE id = {{id}} */",
                "SELECT * FROM t /*! WHERE ticker = '{{ticker}}' */",
                "SELECT * FROM t /*!50000 WHERE ticker = '{{ticker}}.AX' */",
            ] {
                assert!(
                    refuse_sql_placeholders_outside_quotes("pull", hint_sql, None, Some(conn_type))
                        .is_err(),
                    "{conn_type:?} must refuse placeholder inside executable hint: {hint_sql}"
                );
                assert!(
                    fill_sql_detailed(
                        "pull",
                        hint_sql,
                        &item_for(&[("id", "1"), ("ticker", "ACME")]),
                        &assets,
                        None,
                        Some(conn_type),
                    )
                    .is_err(),
                    "{conn_type:?} fill must refuse placeholder inside executable hint: {hint_sql}"
                );
            }
            let ok_hint = "SELECT /*!40001 SQL_NO_CACHE */ * FROM t /* {{ignored}} */ WHERE ticker = '{{ticker}}'";
            refuse_sql_placeholders_outside_quotes("pull", ok_hint, None, Some(conn_type)).unwrap();
            let filled = fill_sql_detailed(
                "pull",
                ok_hint,
                &ticker_item,
                &assets,
                None,
                Some(conn_type),
            )
            .unwrap();
            assert_eq!(
                filled.sql,
                "SELECT /*!40001 SQL_NO_CACHE */ * FROM t /* {{ignored}} */ WHERE ticker = 'ACME'"
            );
        }

        // 11. Single leading UTF-8 BOM is accepted on passthrough connections; double BOM fails.
        let bom_sql = "\u{feff}SELECT * FROM orders WHERE ticker = '{{ticker}}'";
        for conn_type in [ConnectionType::Mysql, ConnectionType::Postgres] {
            refuse_sql_placeholders_outside_quotes("pull", bom_sql, None, Some(conn_type)).unwrap();
            let filled = fill_sql_detailed(
                "pull",
                bom_sql,
                &ticker_item,
                &assets,
                None,
                Some(conn_type),
            )
            .unwrap();
            assert_eq!(
                filled.sql,
                "\u{feff}SELECT * FROM orders WHERE ticker = 'ACME'"
            );
            let double_bom = format!("\u{feff}{bom_sql}");
            let double_filled = fill_sql_detailed(
                "pull",
                &double_bom,
                &ticker_item,
                &assets,
                None,
                Some(conn_type),
            )
            .unwrap();
            assert!(
                extract_passthrough_query(&double_filled.sql, "pull", conn_type).is_err(),
                "{conn_type:?} must preserve second BOM so passthrough refuses double BOM"
            );
        }

        // 12. Continued DuckDB string literal with one intact placeholder and one split across
        //     a newline falls back cleanly so both placeholders are substituted.
        let split_cont = "SELECT '{{a}}'\n'{{b'\n'c}}'";
        let filled = fill_sql_detailed(
            "pull",
            split_cont,
            &item_for(&[("a", "one"), ("bc", "two")]),
            &assets,
            None,
            None,
        )
        .unwrap();
        assert_eq!(filled.sql, "SELECT 'onetwo'");

        // 13. Non-hint dialects (such as Postgres) do not mask `/*!` inside string literals,
        //     preserving exact decoded bytes (observed on dollar-quote fallback).
        let pg_bang = fill_sql_detailed(
            "pull",
            "SELECT $$/*! {{name}}$$",
            &item_for(&[("name", "US$")]),
            &assets,
            None,
            Some(ConnectionType::Postgres),
        )
        .unwrap();
        assert_eq!(pg_bang.sql, "SELECT '/*! US$'");

        // 14. Static string literals without `{{column}}` are skipped by `fill_sql_detailed`
        //     and never pushed into `local_read_paths` or `replaced_graph_reads`.
        let mut static_assets = crate::asset::StepAssets::default();
        static_assets.reads.insert("static_ref.csv".to_string());
        static_assets
            .declared_kind
            .insert("static_ref.csv".to_string(), AssetKind::File);
        static_assets
            .sql_read_templates
            .insert("static_ref.csv".to_string(), AssetKind::File);
        let static_filled = fill_sql_detailed(
            "pull",
            "SELECT * FROM read_csv('static_ref.csv')",
            &ticker_item,
            &static_assets,
            None,
            None,
        )
        .unwrap();
        assert!(static_filled.local_read_paths.is_empty());
        assert!(static_filled.replaced_graph_reads.is_empty());

        // 15. `refuse_sql_placeholders_outside_quotes` returns `ManifestValidation`, while
        //     `fill_sql_detailed` returns `BlockFailed` for passthrough outside-quote refusals.
        let val_err = refuse_sql_placeholders_outside_quotes(
            "pull",
            "SELECT {{ticker}}",
            None,
            Some(ConnectionType::Postgres),
        )
        .unwrap_err();
        assert!(
            matches!(val_err, Error::ManifestValidation(_)),
            "expected ManifestValidation, got {val_err:?}"
        );
        let fill_err = fill_sql_detailed(
            "pull",
            "SELECT {{ticker}}",
            &ticker_item,
            &assets,
            None,
            Some(ConnectionType::Postgres),
        )
        .unwrap_err();
        assert!(
            matches!(fill_err, Error::BlockFailed { .. }),
            "expected BlockFailed, got {fill_err:?}"
        );
    }

    #[test]
    fn list_sql_isolation_escape_lifetime_and_path_position_helpers() {
        // Isolation escape checks refuse schema/search_path redirects and allow SET VARIABLE.
        for bad in [
            "USE main;",
            "SET search_path = 'main';",
            "SET LOCAL schema = 'main';",
            "RESET search_path;",
            "PRAGMA search_path = 'main';",
            "CALL set_search_path('main');",
            "ALTER TABLE prices SET SCHEMA main;",
        ] {
            assert!(
                refuse_list_sql_isolation_escape("s", bad, true).is_err(),
                "expected refusal for: {bad}"
            );
            assert!(
                matches!(
                    refuse_list_sql_isolation_escape("s", bad, false),
                    Err(Error::BlockFailed { .. })
                ),
                "expected BlockFailed for: {bad}"
            );
        }
        assert!(refuse_list_sql_isolation_escape("s", "SET VARIABLE x = 1;", true).is_ok());

        // Reserved internal tables.
        assert!(is_reserved_internal_table("_arcform_state"));
        assert!(is_reserved_internal_table("main._ARCFORM_RUNS"));
        assert!(!is_reserved_internal_table("prices"));

        // Statement lifetime classification: TEMP vs persistent vs ALTER RENAME vs scratch.
        assert_eq!(
            classify_stmt_lifetime("CREATE OR REPLACE TEMP TABLE t AS SELECT 1"),
            StmtLifetime {
                is_temp_create: true,
                ..StmtLifetime::default()
            }
        );
        assert_eq!(
            classify_stmt_lifetime("CREATE TABLE t AS SELECT 1"),
            StmtLifetime::default()
        );
        assert_eq!(
            classify_stmt_lifetime("ALTER VIEW IF EXISTS old_v RENAME TO new_v"),
            StmtLifetime {
                rename_pair: Some(("old_v".to_string(), "new_v".to_string())),
                ..StmtLifetime::default()
            }
        );
        assert_eq!(
            classify_stmt_lifetime("PREPARE p AS CREATE OR REPLACE TEMP TABLE t AS SELECT 1"),
            StmtLifetime {
                is_temp_create: true,
                ..StmtLifetime::default()
            }
        );
        assert_eq!(
            classify_stmt_lifetime("PREPARE p (INT) AS ALTER TABLE old_t RENAME TO new_t"),
            StmtLifetime {
                rename_pair: Some(("old_t".to_string(), "new_t".to_string())),
                ..StmtLifetime::default()
            }
        );
        assert_eq!(
            classify_stmt_lifetime("EXPLAIN ANALYZE CREATE TEMP TABLE tmp_t AS SELECT 1"),
            StmtLifetime {
                is_temp_create: true,
                ..StmtLifetime::default()
            }
        );
        assert_eq!(
            classify_stmt_lifetime(
                "EXPLAIN (FORMAT JSON, ANALYZE) ALTER TABLE prices RENAME TO archived"
            ),
            StmtLifetime {
                rename_pair: Some(("prices".to_string(), "archived".to_string())),
                ..StmtLifetime::default()
            }
        );
        assert_eq!(
            classify_stmt_lifetime("EXPLAIN CREATE TEMP TABLE tmp_t AS SELECT 1"),
            StmtLifetime::default()
        );
        assert_eq!(
            classify_stmt_lifetime("EXPLAIN (ANALYZE FALSE) ALTER TABLE prices RENAME TO archived"),
            StmtLifetime::default()
        );
        assert_eq!(
            classify_stmt_lifetime("CREATE PERSISTENT TABLE IF NOT EXISTS __arc_work AS SELECT 1"),
            StmtLifetime {
                created_scratch: Some("__arc_work".to_string()),
                ..StmtLifetime::default()
            }
        );
        assert_eq!(
            classify_stmt_lifetime("CREATE TABLE __arc_work AS SELECT 1"),
            StmtLifetime {
                created_scratch: Some("__arc_work".to_string()),
                ..StmtLifetime::default()
            }
        );
        assert_eq!(
            classify_stmt_lifetime("CREATE MACRO __arc_fn(x) AS x"),
            StmtLifetime::default()
        );
        assert_eq!(
            classify_stmt_lifetime("CREATE TEMP VIEW __arc_tmp AS SELECT 1"),
            StmtLifetime {
                is_temp_create: true,
                created_scratch: Some("__arc_tmp".to_string()),
                ..StmtLifetime::default()
            }
        );
        assert_eq!(
            classify_stmt_lifetime("DROP TABLE IF EXISTS __arc_work"),
            StmtLifetime {
                dropped_tables: vec!["__arc_work".to_string()],
                ..StmtLifetime::default()
            }
        );
        assert_eq!(
            classify_stmt_lifetime("DROP VIEW __arc_tmp"),
            StmtLifetime {
                dropped_tables: vec!["__arc_tmp".to_string()],
                ..StmtLifetime::default()
            }
        );
        assert_eq!(
            classify_stmt_lifetime(
                "DROP TEMP TABLE IF EXISTS a, main.__arc_qual, __arc_one, __arc_two CASCADE"
            ),
            StmtLifetime {
                dropped_tables: vec![
                    "a".to_string(),
                    "__arc_one".to_string(),
                    "__arc_two".to_string(),
                ],
                drop_scope: DropScope::TempOnly,
                ..StmtLifetime::default()
            }
        );
        assert_eq!(
            classify_stmt_lifetime("DROP PERSISTENT TABLE a"),
            StmtLifetime {
                dropped_tables: vec!["a".to_string()],
                drop_scope: DropScope::PersistentOnly,
                ..StmtLifetime::default()
            }
        );
        assert_eq!(
            classify_stmt_lifetime("CREATE TABLE main.__arc_qual AS SELECT 1"),
            StmtLifetime::default()
        );
        assert_eq!(
            classify_stmt_lifetime("ALTER TABLE \"a\"\"b\" RENAME TO \"c.d\""),
            StmtLifetime {
                rename_pair: Some(("a\"b".to_string(), "c.d".to_string())),
                ..StmtLifetime::default()
            }
        );
        assert_eq!(
            classify_stmt_lifetime("ALTER TABLE main.a RENAME TO b"),
            StmtLifetime::default()
        );

        // `temp_only_sql_tables` identifies TEMP-only creates and renames while keeping
        // persistent creations and cross-step renames persistent.
        {
            let sql_text = "\
CREATE TEMP TABLE staging AS SELECT 1 AS v;\n\
CREATE TEMP TABLE tmp_a AS SELECT 1 AS v;\n\
ALTER TABLE tmp_a RENAME TO tmp_b;\n\
ALTER TABLE prior_raw RENAME TO tickers;\n\
CREATE TABLE both_t AS SELECT 1 AS v;\n\
CREATE TEMP TABLE both_t AS SELECT 2 AS v;\n\
CREATE TEMP TABLE upgraded AS SELECT 1 AS v;\n\
CREATE TABLE upgraded AS SELECT 2 AS v;\n";
            let parsed = crate::introspect::read_sql(sql_text);
            let temps = temp_only_sql_tables(&parsed, sql_text);
            assert_eq!(
                temps,
                BTreeSet::from([
                    "staging".to_string(),
                    "tmp_a".to_string(),
                    "tmp_b".to_string(),
                ])
            );
        }

        // `surviving_item_sql_tables` tracks `__arc_*` scratch creates/drops/renames,
        // keeps persistent renamed targets, drops TEMP renames, and excludes un-renamed scratch.
        {
            let sql_text = "\
CREATE TABLE __arc_work AS SELECT 1 AS v;\n\
ALTER TABLE __arc_work RENAME TO kept;\n\
CREATE TABLE __arc_leftover AS SELECT 1 AS v;\n\
CREATE TEMP TABLE __arc_tmp AS SELECT 1 AS v;\n\
ALTER TABLE __arc_tmp RENAME TO ephemeral;\n\
CREATE TABLE __arc_drop AS SELECT 1 AS v;\n\
DROP TABLE __arc_drop;\n\
ALTER TABLE __arc_drop RENAME TO ghost;\n\
CREATE TABLE shadowed AS SELECT 1 AS v;\n\
CREATE TEMP TABLE shadowed AS SELECT 2 AS v;\n\
ALTER TABLE shadowed RENAME TO temp_only;\n\
CREATE TABLE drop_shadow AS SELECT 1 AS v;\n\
CREATE TEMP TABLE drop_shadow AS SELECT 2 AS v;\n\
DROP TABLE drop_shadow;\n\
CREATE TABLE drop_pers AS SELECT 1 AS v;\n\
CREATE TEMP TABLE drop_pers AS SELECT 2 AS v;\n\
DROP PERSISTENT TABLE drop_pers;\n\
CREATE TABLE keep_under_temp AS SELECT 1 AS v;\n\
CREATE TEMP TABLE keep_under_temp AS SELECT 2 AS v;\n\
DROP TEMP TABLE keep_under_temp;\n\
CREATE TEMP TABLE temp_only_drop AS SELECT 1 AS v;\n\
DROP TEMP TABLE temp_only_drop;\n\
ALTER TABLE temp_only_drop RENAME TO temp_only_ghost;\n";
            let mut step = Step::new("s1");
            step.sql = Some("s1.sql".to_string());
            let raw_files = HashMap::from([("s1".to_string(), sql_text.to_string())]);
            let step_sql = crate::introspect::read_sql(sql_text);
            let step_sqls = std::collections::BTreeMap::from([("s1".to_string(), step_sql)]);
            let empty_manifest = Manifest::from_yaml_str("name: p\nsteps: []\n").unwrap();
            let empty_graph = crate::asset::AssetGraph::build(&empty_manifest, Path::new("."));
            let surv = surviving_item_sql_tables(&[step], &raw_files, &step_sqls, &empty_graph);
            assert_eq!(surv.get("kept").map(String::as_str), Some("s1"));
            assert_eq!(surv.get("shadowed").map(String::as_str), Some("s1"));
            assert_eq!(surv.get("drop_shadow").map(String::as_str), Some("s1"));
            assert_eq!(surv.get("keep_under_temp").map(String::as_str), Some("s1"));
            assert!(!surv.contains_key("temp_only"));
            assert!(!surv.contains_key("drop_pers"));
            assert!(!surv.contains_key("temp_only_ghost"));
            assert!(!surv.contains_key("__arc_leftover"));
            assert!(!surv.contains_key("ephemeral"));
            assert!(!surv.contains_key("ghost"));
        }
        assert!(
            refuse_list_sql_isolation_escape(
                "s",
                "EXPLAIN ANALYZE ALTER TABLE prices SET SCHEMA main;",
                true
            )
            .is_err()
        );
        assert!(
            refuse_list_sql_isolation_escape(
                "s",
                "EXPLAIN (FORMAT JSON, ANALYZE) SET search_path = 'main';",
                true
            )
            .is_err()
        );
        assert!(
            refuse_list_sql_isolation_escape(
                "s",
                "EXPLAIN ANALYZE PREPARE p AS SET search_path = 'main';",
                true
            )
            .is_err()
        );
        assert!(
            refuse_list_sql_isolation_escape(
                "s",
                "PREPARE p AS EXPLAIN ANALYZE SET search_path = 'main';",
                true
            )
            .is_err()
        );
        assert!(
            refuse_list_sql_isolation_escape("s", "EXPLAIN SET search_path = 'main';", true)
                .is_ok()
        );
        assert!(
            refuse_list_sql_isolation_escape(
                "s",
                "EXPLAIN (ANALYZE FALSE) SET search_path = 'main';",
                true
            )
            .is_ok()
        );
        // Pin every option/token branch of `unwrap_stmt_prefixes`: comments, quoted/backtick
        // identifiers, nested parens inside `EXPLAIN (...)`, `ANALYSE`, non-final `ANALYZE`
        // comma options, string-literal `'FALSE'`/`'true'`, numeric `0`, and truncated input.
        assert!(
            refuse_list_sql_isolation_escape(
                "s",
                "/* lead */ EXPLAIN (FORMAT (JSON), ANALYSE) SET \"SEARCH_PATH\" = 'main';",
                true
            )
            .is_err()
        );
        assert!(
            refuse_list_sql_isolation_escape(
                "s",
                "EXPLAIN ANALYSE SET `SEARCH_PATH` = 'main';",
                true
            )
            .is_err()
        );
        assert!(
            refuse_list_sql_isolation_escape("s", "SET LOCAL search_path = 'main';", true).is_err()
        );
        assert!(
            refuse_list_sql_isolation_escape(
                "s",
                "EXPLAIN (ANALYZE, FORMAT JSON) SET search_path = 'main';",
                true
            )
            .is_err()
        );
        assert!(
            refuse_list_sql_isolation_escape(
                "s",
                "EXPLAIN (ANALYZE 'true') SET search_path = 'main';",
                true
            )
            .is_err()
        );
        assert!(
            refuse_list_sql_isolation_escape(
                "s",
                "EXPLAIN (ANALYZE 'FALSE', FORMAT JSON) SET search_path = 'main';",
                true
            )
            .is_ok()
        );
        assert!(
            refuse_list_sql_isolation_escape(
                "s",
                "EXPLAIN (ANALYZE 0) SET search_path = 'main';",
                true
            )
            .is_ok()
        );
        assert_eq!(
            classify_stmt_lifetime("EXPLAIN (ANALYZE"),
            StmtLifetime::default()
        );
        assert_eq!(classify_stmt_lifetime("PREPARE"), StmtLifetime::default());
        assert_eq!(
            classify_stmt_lifetime("CREATE\u{00a0}TEMP TABLE t AS SELECT 1"),
            StmtLifetime {
                is_temp_create: true,
                ..StmtLifetime::default()
            }
        );

        // Path-position matching: static glob is not suppressed when coexisting with item read,
        // and non-path SELECT literal keeps raw value without path encoding.
        let mut assets = crate::asset::StepAssets::default();
        assets
            .sql_read_templates
            .insert("data/{{src}}.csv".to_string(), AssetKind::File);
        assets
            .sql_read_templates
            .insert("data/*.csv".to_string(), AssetKind::Pattern);
        assets.reads.insert("data/*.csv".to_string());
        assets
            .declared_kind
            .insert("data/*.csv".to_string(), AssetKind::Pattern);
        let item = Item {
            key: "k1".to_string(),
            values: IndexMap::from([("src".to_string(), serde_json::json!("A*B"))]),
        };
        let filled = fill_sql_detailed(
            "s",
            "SELECT '{{src}}' AS raw_name, * FROM read_csv('data/{{src}}.csv')",
            &item,
            &assets,
            None,
            None,
        )
        .unwrap();
        assert!(filled.sql.contains("'A*B' AS raw_name"), "{}", filled.sql);
        assert!(
            filled.sql.contains("read_csv('data/A%2AB.csv')"),
            "{}",
            filled.sql
        );
        assert!(
            !filled.replaced_graph_reads.contains("data/*.csv"),
            "static glob must stay in graph reads: {:?}",
            filled.replaced_graph_reads
        );

        // `USING`, `PIVOT`, and `UNPIVOT` file references are treated as path positions
        // so `/` and `..` are percent-encoded via `path_safe` and added to `local_read_paths`.
        let mut using_assets = crate::asset::StepAssets::default();
        using_assets
            .sql_read_templates
            .insert("data/{{src}}.csv".to_string(), AssetKind::File);
        using_assets.reads.insert("data/*.csv".to_string());
        using_assets
            .declared_kind
            .insert("data/*.csv".to_string(), AssetKind::Pattern);
        let traversal_item = Item {
            key: "k1".to_string(),
            values: IndexMap::from([("src".to_string(), serde_json::json!("../../other/secret"))]),
        };
        for sql in [
            "MERGE INTO t USING 'data/{{src}}.csv' AS s ON t.id = s.id WHEN MATCHED THEN UPDATE SET v = s.v",
            "DELETE FROM t USING 'data/{{src}}.csv' AS s WHERE t.id = s.id",
            "PIVOT 'data/{{src}}.csv' ON k USING first(v)",
        ] {
            let f =
                fill_sql_detailed("s", sql, &traversal_item, &using_assets, None, None).unwrap();
            assert!(
                f.sql.contains("data/%2E.%2F..%2Fother%2Fsecret.csv"),
                "expected path_safe encoding for `{sql}`, got: {}",
                f.sql
            );
            assert_eq!(
                f.local_read_paths,
                vec![(
                    "data/%2E.%2F..%2Fother%2Fsecret.csv".to_string(),
                    AssetKind::File
                )],
                "expected local_read_paths entry for `{sql}`"
            );
        }

        // `ATTACH` (all forms, including `ducklake:<local>`, `TYPE sqlite`), `IMPORT DATABASE`,
        // and unmodeled file-reader path arguments (`sniff_csv`, `parquet_metadata`) encode
        // item values with `path_safe` and record local paths even without an introspected
        // template, while keeping remote/non-file attaches and non-path function options raw.
        let empty_assets = crate::asset::StepAssets::default();
        for sql in [
            "ATTACH 'data/{{src}}.duckdb' AS ext (READ_ONLY)",
            "ATTACH OR REPLACE DATABASE IF NOT EXISTS 'data/{{src}}.duckdb' AS ext (READ_ONLY)",
            "ATTACH 'ducklake:data/{{src}}.ducklake' AS lake",
            "ATTACH 'data/{{src}}.sqlite' AS sq (TYPE sqlite)",
            "ATTACH 'data/{{src}}.sqlite' AS sq3 (TYPE sqlite3)",
            "ATTACH 'data/{{src}}' AS dl (TYPE delta)",
            "IMPORT DATABASE 'data/{{src}}'",
            "SELECT * FROM sniff_csv('data/{{src}}.csv')",
            "SELECT * FROM parquet_metadata('data/{{src}}.parquet')",
            "SELECT * FROM read_csv(['data/{{src}}.csv', 'data/other.csv'])",
            "SELECT * FROM read_csv(['data/other.csv', 'data/{{src}}.csv'])",
            "SELECT * FROM read_csv(files = 'data/{{src}}.csv')",
            "SELECT * FROM read_csv(files = ['data/other.csv', 'data/{{src}}.csv'])",
        ] {
            let f =
                fill_sql_detailed("s", sql, &traversal_item, &empty_assets, None, None).unwrap();
            assert!(
                f.sql.contains("%2E.%2F..%2Fother%2Fsecret"),
                "expected path_safe encoding for `{sql}`, got: {}",
                f.sql
            );
            assert!(
                !f.local_read_paths.is_empty(),
                "expected local_read_paths entry for `{sql}`"
            );
        }
        // Static unmodeled file-reader calls (including 2nd+ list elements) and static
        // `IMPORT DATABASE` / `ATTACH (TYPE sqlite3)` record local paths for root checks.
        for static_sql in [
            "SELECT * FROM sniff_csv('../outside.csv')",
            "SELECT * FROM sniff_csv(['data/ok.csv', '../outside.csv'])",
            "SELECT * FROM parquet_metadata('data/escape.parquet')",
            "IMPORT DATABASE '../outside'",
            "ATTACH '../outside.sqlite' AS x (TYPE sqlite3)",
        ] {
            let f = fill_sql_detailed("s", static_sql, &traversal_item, &empty_assets, None, None)
                .unwrap();
            assert!(
                !f.local_read_paths.is_empty(),
                "expected static local_read_paths entry for `{static_sql}`"
            );
        }
        // Concatenated local reader paths (`'data/' || '{{src}}' || '/prices.csv'`, static
        // `'../out' || 'side.csv'`, and cast `'../outside.csv'::VARCHAR`) assemble the complete
        // resolved path into `local_read_paths` while encoding placeholder fragments.
        let concat_f = fill_sql_detailed(
            "s",
            "SELECT * FROM read_csv('data/' || '{{src}}' || '/prices.csv')",
            &traversal_item,
            &empty_assets,
            None,
            None,
        )
        .unwrap();
        assert!(
            concat_f
                .sql
                .contains("'data/' || '%2E.%2F..%2Fother%2Fsecret' || '/prices.csv'"),
            "{}",
            concat_f.sql
        );
        assert_eq!(
            concat_f.local_read_paths,
            vec![(
                "data/%2E.%2F..%2Fother%2Fsecret/prices.csv".to_string(),
                AssetKind::File
            )]
        );
        let static_concat = fill_sql_detailed(
            "s",
            "SELECT * FROM read_csv('../out' || 'side.csv')",
            &traversal_item,
            &empty_assets,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            static_concat.local_read_paths,
            vec![("../outside.csv".to_string(), AssetKind::File)]
        );
        let cast_path = fill_sql_detailed(
            "s",
            "SELECT * FROM read_csv('../outside.csv'::VARCHAR)",
            &traversal_item,
            &empty_assets,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            cast_path.local_read_paths,
            vec![("../outside.csv".to_string(), AssetKind::File)]
        );

        // Concatenated remote URL keeps raw item values and sets `has_uncacheable_read`.
        let remote_concat = fill_sql_detailed(
            "s",
            "SELECT * FROM read_csv('https://host/' || '{{path}}')",
            &Item {
                key: "k1".to_string(),
                values: IndexMap::from([("path".to_string(), serde_json::json!("2026/01/a.csv"))]),
            },
            &empty_assets,
            None,
            None,
        )
        .unwrap();
        assert!(
            remote_concat
                .sql
                .contains("'https://host/' || '2026/01/a.csv'"),
            "{}",
            remote_concat.sql
        );
        assert!(remote_concat.local_read_paths.is_empty());
        assert!(remote_concat.has_uncacheable_read);

        // Unresolvable dynamic reader path expressions (`concat(...)`, `getvariable(...)`) fail closed.
        for dynamic_sql in [
            "SELECT * FROM read_csv(concat('../outside/', 'secret.csv'))",
            "SELECT * FROM read_csv(getvariable('root') || '/prices.csv')",
        ] {
            assert!(
                fill_sql_detailed("s", dynamic_sql, &traversal_item, &empty_assets, None, None)
                    .is_err(),
                "expected fail-closed refusal for dynamic path `{dynamic_sql}`"
            );
        }

        // `file://` URLs (static or concatenated) are outside local paths, NOT network remote.
        for file_url_sql in [
            "SELECT * FROM read_csv('file:///etc/passwd')",
            "SELECT * FROM read_csv('file:///' || '{{src}}')",
            "SELECT * FROM 'file:///etc/passwd'",
            "ATTACH 'file:///tmp/outside.duckdb' AS ext",
            "IMPORT DATABASE 'file:///tmp/outside_db'",
        ] {
            let f = fill_sql_detailed(
                "s",
                file_url_sql,
                &traversal_item,
                &empty_assets,
                None,
                None,
            )
            .unwrap();
            assert!(
                !f.local_read_paths.is_empty(),
                "expected local_read_paths entry for file:// SQL `{file_url_sql}`"
            );
            assert!(
                f.local_read_paths.iter().all(|(p, _)| leaves_the_folder(p)),
                "file:// URL must fail leaves_the_folder for `{file_url_sql}`: {:?}",
                f.local_read_paths
            );
        }

        // Quoted function names (`"read_csv"`, `` `read_csv` ``, `"sniff_csv"`) and quoted
        // named path parameters (`"files"`) are unquoted and enforced identically.
        for quoted_sql in [
            "SELECT * FROM \"read_csv\"('data/{{src}}.csv')",
            "SELECT * FROM `read_csv`('../' || 'outside.csv')",
            "SELECT * FROM \"sniff_csv\"('../outside.csv')",
            "SELECT * FROM read_csv(\"files\" = '../outside.csv')",
        ] {
            let f = fill_sql_detailed("s", quoted_sql, &traversal_item, &empty_assets, None, None)
                .unwrap();
            assert!(
                !f.local_read_paths.is_empty(),
                "expected local_read_paths entry for quoted call `{quoted_sql}`"
            );
        }

        let raw_item = Item {
            key: "k1".to_string(),
            values: IndexMap::from([
                ("src".to_string(), serde_json::json!("/var/run/pg")),
                ("fmt".to_string(), serde_json::json!("%Y/%m/%d")),
                ("na".to_string(), serde_json::json!("N/A")),
                ("col".to_string(), serde_json::json!("Price/Unit")),
            ]),
        };

        // Aliased table-function calls (`FROM read_csv(...) AS r`, `JOIN read_parquet(...) AS p`,
        // `FROM sniff_csv(...) AS s`, `FROM glob(...) AS g`, and concatenated/dynamic variants)
        // must remain enforced as file readers and must not be skipped as CTE column lists.
        let aliased_placeholder = fill_sql_detailed(
            "s",
            "SELECT r.price FROM read_csv('data/{{src}}.csv') AS r",
            &traversal_item,
            &empty_assets,
            None,
            None,
        )
        .unwrap();
        assert!(
            aliased_placeholder
                .sql
                .contains("read_csv('data/%2E.%2F..%2Fother%2Fsecret.csv') AS r"),
            "{}",
            aliased_placeholder.sql
        );
        assert_eq!(
            aliased_placeholder.local_read_paths,
            vec![(
                "data/%2E.%2F..%2Fother%2Fsecret.csv".to_string(),
                AssetKind::File
            )]
        );
        let aliased_slash = fill_sql_detailed(
            "s",
            "SELECT r.price FROM read_csv('data/{{col}}.csv') AS r(price)",
            &raw_item,
            &empty_assets,
            None,
            None,
        )
        .unwrap();
        assert!(
            aliased_slash
                .sql
                .contains("read_csv('data/Price%2FUnit.csv') AS r(price)"),
            "{}",
            aliased_slash.sql
        );
        assert_eq!(
            aliased_slash.local_read_paths,
            vec![("data/Price%2FUnit.csv".to_string(), AssetKind::File)]
        );
        for aliased_outside_sql in [
            "SELECT * FROM read_csv('../' || 'outside.csv') AS r",
            "SELECT * FROM sniff_csv('../outside.csv') AS s",
            "SELECT * FROM glob('../outside/*.csv') AS g",
            "SELECT * FROM a JOIN read_parquet('data/{{src}}.parquet') AS p ON a.id = p.id",
        ] {
            let f = fill_sql_detailed(
                "s",
                aliased_outside_sql,
                &traversal_item,
                &empty_assets,
                None,
                None,
            )
            .unwrap();
            assert!(
                !f.local_read_paths.is_empty(),
                "aliased file reader `{aliased_outside_sql}` must record local_read_paths"
            );
        }
        assert!(
            fill_sql_detailed(
                "s",
                "SELECT * FROM read_csv(concat('../', 'outside.csv')) AS r",
                &traversal_item,
                &empty_assets,
                None,
                None,
            )
            .is_err(),
            "aliased dynamic file reader must still fail closed"
        );

        // Leading named options before the first positional path argument stay enforced.
        let named_first = fill_sql_detailed(
            "s",
            "SELECT * FROM read_csv(header = true, 'data/{{src}}.csv')",
            &traversal_item,
            &empty_assets,
            None,
            None,
        )
        .unwrap();
        assert!(
            named_first
                .sql
                .contains("read_csv(header = true, 'data/%2E.%2F..%2Fother%2Fsecret.csv')"),
            "{}",
            named_first.sql
        );
        assert_eq!(
            named_first.local_read_paths,
            vec![(
                "data/%2E.%2F..%2Fother%2Fsecret.csv".to_string(),
                AssetKind::File
            )]
        );
        for named_first_outside in [
            "SELECT * FROM read_csv(header = true, '../' || 'outside.csv')",
            "SELECT * FROM sniff_csv(sample_size = 10, '../outside.csv')",
        ] {
            let f = fill_sql_detailed(
                "s",
                named_first_outside,
                &traversal_item,
                &empty_assets,
                None,
                None,
            )
            .unwrap();
            assert!(
                !f.local_read_paths.is_empty(),
                "named-first reader call `{named_first_outside}` must record local_read_paths"
            );
        }
        assert!(
            fill_sql_detailed(
                "s",
                "SELECT * FROM read_csv(header = true, concat('../', 'outside.csv'))",
                &traversal_item,
                &empty_assets,
                None,
                None,
            )
            .is_err(),
            "named-first dynamic reader path must fail closed"
        );

        // DDL/DML/CTE/macro declarations and 2-argument scalar `glob(str, pat)` are NOT
        // misclassified as file-reader calls.
        for valid_sql in [
            "CREATE TABLE read_prices (id INT, price DOUBLE)",
            "INSERT INTO read_prices (id, price) VALUES (1, 10)",
            "WITH read_rows(id, val) AS (SELECT 1, 2) SELECT * FROM read_rows",
            "WITH a AS (SELECT 1), read_rows(id, val) AS (SELECT 1, 2) SELECT * FROM read_rows",
            "WITH a AS (SELECT 1), read_rows(id, val) AS NOT MATERIALIZED (SELECT 1, 2) SELECT * FROM read_rows",
            "CREATE MACRO read_metric(x) AS x * 2",
            "SELECT read_metric(price) FROM raw",
            "SELECT * FROM prices WHERE glob(name, 'A*')",
            "INSERT INTO t VALUES ('a', 1), ('/b', 2), ('../c', 3), ('~/d', 4)",
            "VALUES ('a', 1), ('/b', 2)",
            "SELECT ('a'), ('/b')",
            "SELECT * FROM raw WHERE code SIMILAR TO '\\d+'",
            "SELECT * FROM raw WHERE path SIMILAR TO '/api/v1/.*'",
            "SET VARIABLE prefix TO '/api/v1'",
            "SELECT * FROM (PIVOT raw ON a, ('/b'))",
            "SELECT * FROM (PIVOT raw ON a, '/b')",
            "SELECT * FROM (PIVOT (SELECT * FROM raw) ON a, ('/b'))",
            "SELECT * FROM a, b JOIN c ON b.path = '/api/v1'",
            "SELECT * FROM (a JOIN b ON a.path = '/api/v1')",
            "SELECT a IS DISTINCT FROM b, '/api/v1' AS path FROM t",
            "SELECT a IS DISTINCT FROM b, 'changed' AS status FROM t",
            "SELECT a IS DISTINCT FROM b, read_metric(x) FROM raw",
            "SELECT x IS DISTINCT FROM ('/api/v1')",
            "SELECT TRIM('/' FROM ('/api/v1'))",
        ] {
            let f =
                fill_sql_detailed("s", valid_sql, &raw_item, &empty_assets, None, None).unwrap();
            assert!(
                f.local_read_paths.is_empty() && f.local_write_paths.is_empty(),
                "non-reader SQL `{valid_sql}` must not record local paths: reads={:?} writes={:?}",
                f.local_read_paths,
                f.local_write_paths
            );
        }
        let distinct_from_placeholder = fill_sql_detailed(
            "s",
            "SELECT a IS DISTINCT FROM b, '{{col}}' AS label FROM t",
            &raw_item,
            &empty_assets,
            None,
            None,
        )
        .unwrap();
        assert!(
            distinct_from_placeholder
                .sql
                .contains(", 'Price/Unit' AS label"),
            "{}",
            distinct_from_placeholder.sql
        );
        assert!(distinct_from_placeholder.local_read_paths.is_empty());
        // `PIVOT_LONGER` / `PIVOT_WIDER` and double-parenthesised `FROM ((...))` stay enforced.
        for pivot_synonym_sql in [
            "PIVOT_LONGER 'data/{{src}}.csv' INCLUDE NULLS ON a, b",
            "PIVOT_WIDER 'data/{{src}}.csv' ON col USING sum(val)",
            "PIVOT_LONGER 'data/escape.csv' INCLUDE NULLS ON a, b",
            "SELECT * FROM ((glob('data/{{src}}.csv')))",
            "SELECT * FROM ((glob('../' || 'outside/*.csv')))",
            "SELECT * FROM ((a, '../outside.csv'))",
        ] {
            let f = fill_sql_detailed(
                "s",
                pivot_synonym_sql,
                &traversal_item,
                &empty_assets,
                None,
                None,
            )
            .unwrap();
            assert!(
                !f.local_read_paths.is_empty(),
                "pivot synonym / double-paren FROM `{pivot_synonym_sql}` must record local_read_paths"
            );
            assert!(
                !f.sql.contains("../../other"),
                "traversal value must be path_safe encoded for `{pivot_synonym_sql}`: {}",
                f.sql
            );
        }
        assert!(
            fill_sql_detailed(
                "s",
                "SELECT * FROM ((glob(concat('../', 'outside/*.csv'))))",
                &traversal_item,
                &empty_assets,
                None,
                None,
            )
            .is_err(),
            "double-parenthesised dynamic glob must fail closed"
        );
        let similar_placeholder = fill_sql_detailed(
            "s",
            "SELECT * FROM raw WHERE path SIMILAR TO '/api/{{col}}'",
            &raw_item,
            &empty_assets,
            None,
            None,
        )
        .unwrap();
        assert!(
            similar_placeholder
                .sql
                .contains("SIMILAR TO '/api/Price/Unit'"),
            "{}",
            similar_placeholder.sql
        );
        assert!(similar_placeholder.local_read_paths.is_empty());
        let set_var_placeholder = fill_sql_detailed(
            "s",
            "SET VARIABLE prefix TO '/{{col}}'",
            &raw_item,
            &empty_assets,
            None,
            None,
        )
        .unwrap();
        assert!(
            set_var_placeholder.sql.contains("TO '/Price/Unit'"),
            "{}",
            set_var_placeholder.sql
        );
        assert!(set_var_placeholder.local_read_paths.is_empty());
        // `COPY ... TO` and `EXPORT DATABASE [db TO]` (including under `EXPLAIN [ANALYZE]`
        // and `PREPARE ... AS`) record into `local_write_paths` and percent-encode placeholders.
        for (copy_export_sql, expected_kind) in [
            ("COPY (SELECT 1) TO '../outside.csv'", AssetKind::File),
            ("COPY t (a, b) TO '../outside.csv'", AssetKind::File),
            (
                "EXPORT DATABASE db TO '../outside.csv'",
                AssetKind::Directory,
            ),
            ("EXPORT DATABASE '../outside.csv'", AssetKind::Directory),
        ] {
            let f = fill_sql_detailed("s", copy_export_sql, &raw_item, &empty_assets, None, None)
                .unwrap();
            assert_eq!(
                f.local_write_paths,
                vec![("../outside.csv".to_string(), expected_kind)],
                "`{copy_export_sql}` must record local_write_paths"
            );
            assert!(f.local_read_paths.is_empty());
        }
        for wrapped_copy_sql in [
            "EXPLAIN ANALYZE COPY t TO 'out/{{src}}.csv'",
            "EXPLAIN (FORMAT JSON, ANALYZE) COPY t TO 'out/{{src}}.csv'",
            "PREPARE p AS COPY t TO 'out/{{src}}.csv'",
            "PREPARE p (INT) AS COPY (SELECT $1) TO 'out/{{src}}.csv'",
        ] {
            let f = fill_sql_detailed(
                "s",
                wrapped_copy_sql,
                &traversal_item,
                &empty_assets,
                None,
                None,
            )
            .unwrap();
            assert!(
                f.sql.contains("'out/%2E.%2F..%2Fother%2Fsecret.csv'"),
                "expected path_safe encoding for `{wrapped_copy_sql}`, got: {}",
                f.sql
            );
            assert_eq!(
                f.local_write_paths,
                vec![(
                    "out/%2E.%2F..%2Fother%2Fsecret.csv".to_string(),
                    AssetKind::File
                )]
            );
            assert!(f.local_read_paths.is_empty());
        }
        // Unmodeled in-folder `UNPIVOT`/`PIVOT` local paths still encode placeholders and
        // record `local_read_paths` (so symlink checks run even when `leaves_the_folder` is false).
        let unpivot_placeholder = fill_sql_detailed(
            "s",
            "UNPIVOT 'data/{{src}}.csv' INCLUDE NULLS ON a, b",
            &traversal_item,
            &empty_assets,
            None,
            None,
        )
        .unwrap();
        assert!(
            unpivot_placeholder
                .sql
                .contains("UNPIVOT 'data/%2E.%2F..%2Fother%2Fsecret.csv'"),
            "{}",
            unpivot_placeholder.sql
        );
        assert_eq!(
            unpivot_placeholder.local_read_paths,
            vec![(
                "data/%2E.%2F..%2Fother%2Fsecret.csv".to_string(),
                AssetKind::File
            )]
        );
        let unpivot_static = fill_sql_detailed(
            "s",
            "UNPIVOT 'data/escape.csv' INCLUDE NULLS ON a, b",
            &raw_item,
            &empty_assets,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            unpivot_static.local_read_paths,
            vec![("data/escape.csv".to_string(), AssetKind::File)]
        );
        // SQL-standard table-suffix `PIVOT (...)` / `UNPIVOT (...)` continues the `FROM` list.
        for suffix_pivot_sql in [
            "SELECT * FROM raw PIVOT (sum(v) FOR k IN ('a')) AS p, glob('../outside/*.csv')",
            "SELECT * FROM raw UNPIVOT (v FOR k IN (a, b)) AS u, glob('../outside/*.csv')",
            "SELECT * FROM raw PIVOT (sum(v) FOR k IN ('a')) AS p, ('../outside.csv')",
        ] {
            let f = fill_sql_detailed(
                "s",
                suffix_pivot_sql,
                &traversal_item,
                &empty_assets,
                None,
                None,
            )
            .unwrap();
            assert!(
                !f.local_read_paths.is_empty(),
                "table-suffix PIVOT/UNPIVOT comma entry `{suffix_pivot_sql}` must record local_read_paths"
            );
        }
        // Comma-separated table entries after `JOIN ... ON ...` and parenthesised joins remain enforced.
        let join_on_glob = fill_sql_detailed(
            "s",
            "SELECT * FROM a JOIN b ON a.id = b.id, glob('data/{{src}}/*.csv') AS g",
            &traversal_item,
            &empty_assets,
            None,
            None,
        )
        .unwrap();
        assert!(
            join_on_glob
                .sql
                .contains("glob('data/%2E.%2F..%2Fother%2Fsecret/*.csv') AS g"),
            "{}",
            join_on_glob.sql
        );
        assert_eq!(
            join_on_glob.local_read_paths,
            vec![(
                "data/%2E.%2F..%2Fother%2Fsecret/*.csv".to_string(),
                AssetKind::Pattern
            )]
        );
        for join_on_outside in [
            "SELECT * FROM a JOIN b ON a.id = b.id, glob('../' || 'outside/*.csv')",
            "SELECT * FROM a JOIN b ON a.id = b.id, ('../outside.csv')",
            "SELECT * FROM ('../outside.csv' JOIN b ON true)",
            "SELECT * FROM a JOIN b ON a.id = b.id, read_yaml('../outside.yaml')",
        ] {
            let f = fill_sql_detailed(
                "s",
                join_on_outside,
                &traversal_item,
                &empty_assets,
                None,
                None,
            )
            .unwrap();
            assert!(
                !f.local_read_paths.is_empty(),
                "comma table entry after JOIN ON `{join_on_outside}` must record local_read_paths"
            );
        }
        assert!(
            fill_sql_detailed(
                "s",
                "SELECT * FROM a JOIN b ON a.id = b.id, glob(concat('../', 'outside/*.csv'))",
                &traversal_item,
                &empty_assets,
                None,
                None,
            )
            .is_err(),
            "dynamic glob after JOIN ON must fail closed"
        );
        let values_placeholder = fill_sql_detailed(
            "s",
            "INSERT INTO t VALUES ('a', 1), ('/{{col}}', 2)",
            &raw_item,
            &empty_assets,
            None,
            None,
        )
        .unwrap();
        assert!(
            values_placeholder.sql.contains("('/Price/Unit', 2)"),
            "{}",
            values_placeholder.sql
        );
        assert!(values_placeholder.local_read_paths.is_empty());
        for from_table_lit in [
            "SELECT * FROM '../outside.csv'",
            "SELECT * FROM a, ('../outside.csv')",
        ] {
            let f = fill_sql_detailed("s", from_table_lit, &raw_item, &empty_assets, None, None)
                .unwrap();
            assert_eq!(
                f.local_read_paths,
                vec![("../outside.csv".to_string(), AssetKind::File)],
                "FROM table literal `{from_table_lit}` must remain recorded"
            );
        }
        let scalar_glob = fill_sql_detailed(
            "s",
            "SELECT * FROM prices WHERE glob('{{col}}', 'A*')",
            &raw_item,
            &empty_assets,
            None,
            None,
        )
        .unwrap();
        assert!(
            scalar_glob.sql.contains("glob('Price/Unit', 'A*')"),
            "{}",
            scalar_glob.sql
        );
        assert!(scalar_glob.local_read_paths.is_empty());
        let table_glob = fill_sql_detailed(
            "s",
            "SELECT * FROM glob('../outside/*.csv')",
            &raw_item,
            &empty_assets,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            table_glob.local_read_paths,
            vec![("../outside/*.csv".to_string(), AssetKind::Pattern)]
        );
        // Remote/non-file `ATTACH` (`md:`, `ducklake:postgres:`, `TYPE postgres`) stay raw.
        for raw_attach in [
            "ATTACH 'md:{{src}}' AS remote_db",
            "ATTACH 'ducklake:postgres:host={{src}}' AS remote_lake",
            "ATTACH 'host={{src}} dbname=app' AS pg (TYPE postgres)",
        ] {
            let f =
                fill_sql_detailed("s", raw_attach, &raw_item, &empty_assets, None, None).unwrap();
            assert!(
                f.sql.contains("/var/run/pg"),
                "expected raw attach target for `{raw_attach}`, got: {}",
                f.sql
            );
            assert!(
                f.local_read_paths.is_empty(),
                "expected no local_read_paths for `{raw_attach}`: {:?}",
                f.local_read_paths
            );
        }
        // Non-path options (`=>`, list/struct options) and 2nd+ positional args inside file
        // calls, plus scalar functions like `excel_text`, stay raw with no `local_read_paths`.
        for (sql, expected_raw) in [
            (
                "SELECT * FROM read_csv('data/ok.csv', dateformat => '{{fmt}}')",
                "'%Y/%m/%d'",
            ),
            (
                "SELECT * FROM read_csv('data/ok.csv', nullstr = ['NA', '{{na}}'])",
                "'N/A'",
            ),
            (
                "SELECT * FROM read_csv('data/ok.csv', names = ['id', '{{col}}'])",
                "'Price/Unit'",
            ),
            (
                "SELECT * FROM read_csv('data/ok.csv', columns = {'a': 'VARCHAR', 'b': '{{col}}'})",
                "'Price/Unit'",
            ),
            (
                "SELECT * FROM parquet_bloom_probe('data/ok.parquet', '{{col}}', '{{na}}')",
                "'Price/Unit', 'N/A'",
            ),
            (
                "SELECT * FROM sqlite_scan('data/app.db', '{{col}}')",
                "'Price/Unit'",
            ),
            (
                "SELECT * FROM read_csv('data/ok.csv', filename = '{{col}}')",
                "'Price/Unit'",
            ),
            (
                "SELECT * FROM read_csv('data/ok.csv', filename = 'source_file')",
                "'source_file'",
            ),
            ("SELECT excel_text(1, '{{fmt}}')", "'%Y/%m/%d'"),
        ] {
            let f = fill_sql_detailed("s", sql, &raw_item, &assets, None, None).unwrap();
            assert!(
                f.sql.contains(expected_raw),
                "expected raw non-path literal `{expected_raw}` in `{sql}`, got: {}",
                f.sql
            );
            assert!(
                !f.local_read_paths.iter().any(|(p, _)| {
                    p.contains("Price")
                        || p.contains("N/A")
                        || p.contains("%Y")
                        || p == "source_file"
                }),
                "unexpected non-path literal in local_read_paths for `{sql}`: {:?}",
                f.local_read_paths
            );
        }
    }
}
