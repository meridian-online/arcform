//! `describe_write@1`: write what a table holds and where a Protocol's data comes from.
//!
//! Three outputs, each written only when the step names a file for it: a data dictionary
//! and a JSON Schema of one table, both from a single FineType profile, and the
//! Protocol's lineage, from the reading `arc protocol read` prints. The Data Package
//! descriptor is `datapackage_describe`'s.
//!
//! FineType types a column from a sample of its values, so its schema can refuse a value
//! further down the table. The step therefore checks the schema against every row before
//! writing it, and takes out the rules a column breaks, saying so (see [`hold`]).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use serde_yaml::Value;
use sha2::{Digest, Sha256};

use super::finetype_validate::{DRIFT_MESSAGE_WIDTH, elide};
use super::process::{OutputMode, run_process};
use super::{ExtraConfigHash, OpAssets, OpContext, Operator};
use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::inspect::{self, ScratchDir};
use crate::manifest::{MANIFEST_FILENAME, Manifest, normalize_declared_path};
use crate::operator::column_transform::validate_table_ref;
use crate::protocol_files::{
    ReplaceFault, replace_fault, replace_file, resolves_inside_for_replace, stays_inside_by_name,
};
use crate::protocol_reading::{ProtocolReading, ReadOptions, read_protocol};

const NAME: &str = "describe_write";
const LABEL_KEY: &str = "x-finetype-label";
/// The key a column's schema carries when [`hold`] took rules out of it: how many of the
/// table's rows broke them, and FineType's label when that had to go as well.
const DROPPED_KEY: &str = "x-arc-rules-dropped";

/// Typed `with:` configuration for `describe_write@1`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DescribeWriteConfig {
    /// Table or view in the pipeline database the dictionary and the schema describe.
    input: Option<String>,
    /// Data dictionary to write; the file's ending picks CSV, JSON or Markdown.
    dictionary: Option<String>,
    /// JSON Schema to write.
    schema: Option<String>,
    /// Lineage to write, as JSON.
    lineage: Option<String>,
    /// A description for each column named, used before any other.
    #[serde(default)]
    descriptions: BTreeMap<String, String>,
}

fn invalid(message: String) -> Error {
    Error::ManifestValidation(format!("{NAME}: {message}"))
}

fn failed(message: impl std::fmt::Display) -> Error {
    Error::StepFailed {
        step: String::new(), // the runner puts the step's name in
        code: 1,
        stderr: format!("{NAME}: {message}"),
    }
}

impl DescribeWriteConfig {
    pub(crate) fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone())
            .map_err(|e| invalid(format!("invalid `with:` config: {e}")))?;
        let outputs = cfg.outputs();
        if outputs.is_empty() {
            return Err(invalid(
                "name at least one file to write: `dictionary`, `schema` or `lineage`".into(),
            ));
        }
        let mut seen = BTreeMap::new();
        for (key, path) in &outputs {
            let endings: &[&str] = match *key {
                "dictionary" => &[".csv", ".json", ".md"],
                _ => &[".json"],
            };
            if !endings.iter().any(|ending| path.ends_with(ending)) {
                return Err(invalid(format!(
                    "`{key}` must end in {}, not {path}",
                    endings.join(" or ")
                )));
            }
            if !stays_inside_by_name(Path::new(path)) {
                return Err(invalid(format!(
                    "`{key}` must name a file inside the Protocol folder, not {path}"
                )));
            }
            let same = normalize_declared_path(path).to_lowercase();
            if let Some(other) = seen.insert(same, key) {
                return Err(invalid(format!("`{other}` and `{key}` both name {path}")));
            }
        }
        let describes_table = cfg.dictionary.is_some() || cfg.schema.is_some();
        match &cfg.input {
            Some(input) => validate_table_ref(NAME, "input", input)?,
            None if describes_table => {
                return Err(invalid(
                    "`dictionary` and `schema` need `input`, the table they describe".into(),
                ));
            }
            None => {}
        }
        if cfg.input.is_some() && !describes_table {
            return Err(invalid(
                "`input` needs `dictionary` or `schema`; `lineage` covers the whole Protocol"
                    .into(),
            ));
        }
        if !cfg.descriptions.is_empty() && cfg.dictionary.is_none() {
            return Err(invalid(
                "`descriptions` needs `dictionary`, the file they go into".into(),
            ));
        }
        Ok(cfg)
    }

    /// Each file the step writes, with the key that names it.
    fn outputs(&self) -> Vec<(&'static str, &str)> {
        [
            ("dictionary", &self.dictionary),
            ("schema", &self.schema),
            ("lineage", &self.lineage),
        ]
        .into_iter()
        .filter_map(|(key, path)| Some((key, path.as_deref()?)))
        .collect()
    }
}

/// Operator `describe_write@1`.
pub(crate) struct DescribeWrite;

impl Operator for DescribeWrite {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = DescribeWriteConfig::parse(with)?;
        let mut assets = OpAssets::default();
        if let Some(input) = &cfg.input {
            assets.record_reads(input, AssetKind::Table);
        }
        for (_, path) in cfg.outputs() {
            assets.record_produces(path, AssetKind::File);
        }
        Ok(assets)
    }

    /// Lineage is read from `arcform.yaml` and the SQL files it names, and a dictionary's
    /// descriptions can come from `COMMENT ON` steps that change no asset in the graph, so
    /// changes to those files make the step stale here. The arc version is in lineage's
    /// digest because the reading is arc's own.
    fn extra_config_hash(&self, with: &Value, source_dir: &Path) -> ExtraConfigHash {
        let Ok(cfg) = DescribeWriteConfig::parse(with) else {
            return ExtraConfigHash::AlwaysStale;
        };
        let lineage = if cfg.lineage.is_some() {
            match protocol_digest(source_dir) {
                Some(digest) => Some(digest),
                None => return ExtraConfigHash::AlwaysStale,
            }
        } else {
            None
        };
        let comments = if cfg.dictionary.is_some() {
            match comment_digest(source_dir) {
                Some(digest) => Some(digest),
                None => return ExtraConfigHash::AlwaysStale,
            }
        } else {
            None
        };
        match (lineage, comments) {
            (Some(l), Some(c)) => ExtraConfigHash::Digest(format!("{l}+{c}")),
            (Some(d), None) | (None, Some(d)) => ExtraConfigHash::Digest(d),
            (None, None) => ExtraConfigHash::None,
        }
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = DescribeWriteConfig::parse(with)?;
        for (key, path) in cfg.outputs() {
            let at = ctx.dir.join(path);
            if !resolves_inside_for_replace(ctx.dir, &at).map_err(failed)? {
                return Err(failed(format!(
                    "`{key}` {path} resolves outside the Protocol folder"
                )));
            }
            if let Some(ReplaceFault::Protected(own)) = replace_fault(ctx.dir, &at) {
                return Err(failed(format!(
                    "`{key}` {path} is a Protocol's {own}; the step does not write over a spec \
                     or a version log"
                )));
            }
        }

        // Everything is worked out before anything is written, so a step that fails
        // leaves the last run's files as they were.
        let mut files: Vec<(&str, String)> = Vec::new();
        let mut said = String::new();
        if let Some(path) = &cfg.lineage {
            let reading = read_protocol(ctx.dir, &ReadOptions::default()).map_err(failed)?;
            files.push((path, json_text(&lineage(&reading))));
        }
        if let Some(input) = &cfg.input {
            let table = profile(input, cfg.schema.is_some(), ctx)?;
            if let Some(path) = &cfg.dictionary {
                let rows = dictionary(&table, &cfg.descriptions, ctx)?;
                files.push((path, dictionary_text(path, input, &rows)));
            }
            if let Some(path) = &cfg.schema {
                let (schema, dropped) = hold(table.schema, |candidate| {
                    let scratch = ScratchDir::new().map_err(failed)?;
                    let file = scratch.path().join("schema.json");
                    std::fs::write(&file, json_text(candidate)).map_err(failed)?;
                    let (schema, name) = &table.located;
                    inspect::table_report(ctx.db_path, schema, name, &file).map_err(failed)
                })?;
                for line in dropped {
                    said.push_str(&format!("{NAME}: WARNING {input}: {line}\n"));
                }
                files.push((path, json_text(&schema)));
            }
        }

        for (path, text) in files {
            replace_file(ctx.dir, &ctx.dir.join(path), text.as_bytes())
                .map_err(|e| failed(format!("write {path}: {e}")))?;
        }
        Ok(StepOutput {
            stderr: said,
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}

/// Read a manifest-referenced SQL file after checking that it stays inside `dir`.
fn read_checked_sql(dir: &Path, path: &str) -> Option<Vec<u8>> {
    crate::protocol_files::checked_sql_path(dir, path)
        .ok()
        .and_then(|full| std::fs::read(full).ok())
}

/// A digest of what the Protocol's lineage is read from, or `None` when it cannot be read.
fn protocol_digest(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).ok()?;
    let manifest = Manifest::from_yaml_str(&text).ok()?;
    let hooks = [
        manifest.hooks.on_init.as_ref(),
        manifest.hooks.on_success.as_ref(),
        manifest.hooks.on_failure.as_ref(),
        manifest.hooks.on_exit.as_ref(),
    ];
    let sql: BTreeSet<&str> = manifest
        .leaves()
        .into_iter()
        .chain(hooks.into_iter().flatten())
        .filter_map(|s| s.sql_file())
        .collect();
    let mut digest = Sha256::new();
    let mut add = |bytes: &[u8]| {
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    };
    add(env!("CARGO_PKG_VERSION").as_bytes());
    add(text.as_bytes());
    for path in sql {
        add(path.as_bytes());
        add(&read_checked_sql(dir, path)?);
    }
    Some(format!("lineage:{:x}", digest.finalize()))
}

/// Whether a SQL file may set a database comment (`COMMENT ON` outside SQL comments and
/// strings), or uses a DuckDB shell `.read` command whose target cannot be seen here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SqlCommentPresence {
    None,
    HasCommentOn,
    Opaque,
}

fn sql_comment_presence(file: &[u8]) -> SqlCommentPresence {
    let (batches, commands) = crate::engine::cli_batches_and_commands(file);
    let mut has_comment = false;
    for cmd in &commands {
        let trimmed = cmd.trim_ascii_start();
        if trimmed.len() >= 5
            && trimmed[..5].eq_ignore_ascii_case(b".read")
            && trimmed
                .get(5)
                .is_none_or(|b| b.is_ascii_whitespace() || *b == b'"' || *b == b'\'')
        {
            return SqlCommentPresence::Opaque;
        }
        if command_may_comment(&String::from_utf8_lossy(cmd)) {
            has_comment = true;
        }
    }
    if has_comment
        || batches
            .iter()
            .any(|batch| batch_has_comment_on(&batch.text))
    {
        SqlCommentPresence::HasCommentOn
    } else {
        SqlCommentPresence::None
    }
}

/// Whether one SQL batch contains adjacent `COMMENT` and `ON` tokens outside SQL comments
/// and string literals.
fn batch_has_comment_on(batch: &[u8]) -> bool {
    let sql = crate::engine::strip_unicode_spaces(batch);
    let mut i = 0;
    let mut saw_comment = false;
    while i < sql.len() {
        let (end, is_comment) = crate::introspect::next_piece(&sql, i);
        if !is_comment {
            let piece = &sql[i..end];
            if !piece.iter().all(|b| b.is_ascii_whitespace()) {
                if saw_comment && piece.eq_ignore_ascii_case(b"on") {
                    return true;
                }
                saw_comment = piece.eq_ignore_ascii_case(b"comment");
            }
        }
        i = end;
    }
    false
}

/// Whether a shell command text contains adjacent `comment` and `on` words.
fn command_may_comment(cmd: &str) -> bool {
    let mut saw_comment = false;
    for word in cmd
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
    {
        if saw_comment && word.eq_ignore_ascii_case("on") {
            return true;
        }
        saw_comment = word.eq_ignore_ascii_case("comment");
    }
    false
}

/// A digest of every step (and `on_init` hook) in the Protocol that can set a database
/// comment outside the asset graph (`COMMENT ON` changes no table asset), or `None` when
/// the Protocol, a SQL file, a `.read` target, or a dynamic block around such a step
/// cannot be checked statically.
fn comment_digest(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).ok()?;
    let manifest = Manifest::from_yaml_str(&text).ok()?;
    let mut digest = Sha256::new();
    let mut add = |bytes: &[u8]| {
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    };
    let steps = manifest
        .hooks
        .on_init
        .iter()
        .map(|s| (true, 0usize, s))
        .chain(
            manifest
                .leaves()
                .into_iter()
                .enumerate()
                .map(|(idx, s)| (false, idx, s)),
        );
    for (is_hook, index, step) in steps {
        let mut include = |kind: &[u8], extra: &[u8], payload: &[u8]| -> Option<()> {
            if !is_hook
                && let Some(block) = manifest.block_of(&step.name)
                && (block.only_if.is_some() || block.for_each.is_some())
            {
                return None;
            }
            add(kind);
            add(&[u8::from(is_hook)]);
            add(&(index as u64).to_le_bytes());
            add(step.name.as_bytes());
            add(extra);
            add(payload);
            Some(())
        };
        if let Some(path) = step.sql_file() {
            let bytes = read_checked_sql(dir, path)?;
            match sql_comment_presence(&bytes) {
                SqlCommentPresence::None => {}
                SqlCommentPresence::Opaque => return None,
                SqlCommentPresence::HasCommentOn => include(b"sql", path.as_bytes(), &bytes)?,
            }
        } else if let Some(cmd) = &step.command
            && command_may_comment(cmd)
        {
            include(b"cmd", b"", cmd.as_bytes())?;
        }
    }
    Some(format!("dictionary:{:x}", digest.finalize()))
}

/// The lineage file: each step's reads, creates, changes and web sources, and each asset
/// with the steps that make it, as `arc protocol read --json` gives them. `warnings`
/// holds what arc could not read, so an incomplete lineage says so.
fn lineage(reading: &ProtocolReading) -> Json {
    let steps: Vec<Json> = reading
        .steps
        .iter()
        .map(|step| {
            json!({
                "name": step.name,
                "kind": step.kind,
                "reads": step.reads,
                "creates": step.creates,
                "changes": step.changes,
                "sources": step.sources,
            })
        })
        .collect();
    json!({
        "protocol": reading.name,
        "steps": steps,
        "assets": reading.assets,
        "warnings": reading.warnings,
    })
}

fn json_text(value: &Json) -> String {
    format!("{value:#}\n")
}

/// A column as the database holds it.
struct Column {
    name: String,
    storage_type: String,
    /// The comment set on it in the database.
    comment: Option<String>,
}

/// A table's columns and FineType's schema of its rows.
struct Table {
    /// Its schema and name in the database.
    located: (String, String),
    columns: Vec<Column>,
    /// FineType's JSON Schema; an empty object for a table with no rows.
    schema: Json,
}

/// Read `input`'s columns and have FineType profile all its rows. A table with no rows
/// has nothing to type: a schema of it is refused, and its dictionary has no labels.
fn profile(input: &str, needs_schema: bool, ctx: &OpContext) -> Result<Table> {
    let conn = crate::scratch_duckdb::open(ctx.db_path)
        .map_err(|e| failed(format!("open db {}: {e}", ctx.db_path.display())))?;
    let located = inspect::locate_table(&conn, input, ctx.db_path).map_err(failed)?;
    let columns = columns(&conn, &located).map_err(failed)?;
    let quoted = format!(
        "{}.{}",
        inspect::quote(&located.0),
        inspect::quote(&located.1)
    );
    let any: bool = conn
        .query_row(
            &format!("SELECT count(*) > 0 FROM (SELECT 1 FROM {quoted} LIMIT 1)"),
            [],
            |r| r.get(0),
        )
        .map_err(failed)?;
    if !any {
        if needs_schema {
            return Err(failed(format!(
                "{input} has no rows to infer a schema from; load some, or leave `schema` out"
            )));
        }
        return Ok(Table {
            located,
            columns,
            schema: json!({}),
        });
    }

    let scratch = ScratchDir::new().map_err(failed)?;
    let csv = scratch.path().join("table.csv");
    conn.execute_batch(&format!(
        "COPY (SELECT * FROM {quoted}) TO '{}' (FORMAT csv, HEADER)",
        csv.display().to_string().replace('\'', "''")
    ))
    .map_err(failed)?;
    drop(conn);

    let version = crate::finetype_cli::parse_version(&finetype(&["--version"], ctx)?)
        .ok_or_else(|| failed("could not parse a version from `finetype --version`"))?;
    crate::finetype_cli::check_min_version(version).map_err(failed)?;
    let csv = csv.display().to_string();
    let mut schema = finetype_json(
        &[
            "profile",
            "--file",
            &csv,
            "--delimiter",
            ",",
            "--output",
            "json-schema",
        ],
        ctx,
    )?;
    let Some(root) = schema.as_object_mut() else {
        return Err(failed("finetype profile did not give a JSON object"));
    };
    // FineType names both after the scratch file.
    root.insert("$id".into(), json!(format!("finetype://{input}")));
    root.insert("title".into(), json!(input));
    Ok(Table {
        located,
        columns,
        schema,
    })
}

fn columns(conn: &duckdb::Connection, table: &(String, String)) -> duckdb::Result<Vec<Column>> {
    let mut stmt = conn.prepare(
        "SELECT column_name, data_type, comment FROM duckdb_columns() \
         WHERE database_name = current_database() AND schema_name = ? AND table_name = ? \
         ORDER BY column_index",
    )?;
    stmt.query_map([&table.0, &table.1], |r| {
        Ok(Column {
            name: r.get(0)?,
            storage_type: r.get(1)?,
            comment: r.get(2)?,
        })
    })?
    .collect()
}

/// What `finetype <args…>` prints, run as every operator's subprocess is: without the
/// Protocol's secrets in its environment.
fn finetype(args: &[&str], ctx: &OpContext) -> Result<String> {
    let bin = crate::finetype_cli::finetype_bin();
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    run_process(&bin, &args, ctx, OutputMode::Capture, NAME)
        .map(|out| out.stdout.unwrap_or_default())
}

fn finetype_json(args: &[&str], ctx: &OpContext) -> Result<Json> {
    serde_json::from_str(&finetype(args, ctx)?)
        .map_err(|e| failed(format!("finetype {} did not give JSON: {e}", args[0])))
}

/// One row of the data dictionary.
#[derive(Debug, PartialEq)]
struct Entry {
    name: String,
    storage_type: String,
    label: Option<String>,
    description: Option<String>,
}

const DICTIONARY_COLUMNS: [&str; 4] = ["name", "storage_type", "finetype_label", "description"];

/// The dictionary's rows, in the table's column order. A column's description is the
/// step's own, else the comment on the column, else what FineType says of its label.
fn dictionary(
    table: &Table,
    given: &BTreeMap<String, String>,
    ctx: &OpContext,
) -> Result<Vec<Entry>> {
    let unknown: Vec<&str> = given
        .keys()
        .filter(|name| !table.columns.iter().any(|c| c.name == **name))
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        let names: Vec<&str> = table.columns.iter().map(|c| c.name.as_str()).collect();
        return Err(failed(format!(
            "`descriptions` names {}, which the table does not have; its columns are: {}",
            unknown.join(", "),
            names.join(", ")
        )));
    }

    let mut entries: Vec<Entry> = table
        .columns
        .iter()
        .map(|column| Entry {
            name: column.name.clone(),
            storage_type: column.storage_type.clone(),
            label: table.schema["properties"][&column.name][LABEL_KEY]
                .as_str()
                .map(str::to_string),
            description: given
                .get(&column.name)
                .map(|text| text.trim())
                .filter(|text| !text.is_empty())
                .map(str::to_string)
                .or_else(|| column.comment.as_deref().and_then(comment_description)),
        })
        .collect();
    if entries
        .iter()
        .any(|e| e.description.is_none() && e.label.is_some())
    {
        let types = finetype_json(&["taxonomy", "--output", "json", "--full"], ctx)?;
        for entry in entries.iter_mut().filter(|e| e.description.is_none()) {
            entry.description = entry
                .label
                .as_deref()
                .and_then(|label| type_description(&types, label));
        }
    }
    Ok(entries)
}

/// The description carried by a database column comment: the `description` string when
/// the comment is a JSON object (as `set-column-metadata` writes), or the trimmed comment
/// text otherwise. Blank text, and a JSON object with no non-empty string `description`,
/// return `None` so the dictionary falls back to FineType's description.
fn comment_description(comment: &str) -> Option<String> {
    let text = comment.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(Json::Object(map)) = serde_json::from_str::<Json>(text) {
        return map
            .get("description")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
    }
    Some(text.to_string())
}

/// The first line of what FineType's taxonomy says of `label`; the lines after it are
/// notes on the format.
fn type_description(types: &Json, label: &str) -> Option<String> {
    let entry = types.as_array()?.iter().find(|t| t["key"] == label)?;
    let line = entry["description"].as_str()?.trim().lines().next()?.trim();
    (!line.is_empty()).then(|| line.to_string())
}

/// The dictionary in the format `path`'s ending names.
fn dictionary_text(path: &str, table: &str, entries: &[Entry]) -> String {
    let cells = |e: &Entry| -> [String; 4] {
        [
            e.name.clone(),
            e.storage_type.clone(),
            e.label.clone().unwrap_or_default(),
            e.description.clone().unwrap_or_default(),
        ]
    };
    if path.ends_with(".json") {
        let columns: Vec<Json> = entries
            .iter()
            .map(|e| {
                json!({
                    "name": e.name,
                    "storage_type": e.storage_type,
                    "finetype_label": e.label,
                    "description": e.description,
                })
            })
            .collect();
        return json_text(&json!({ "table": table, "columns": columns }));
    }
    if path.ends_with(".md") {
        let row = |cells: &[String]| format!("| {} |\n", cells.join(" | "));
        let mut text = format!("# {}\n\n", markdown_cell(table));
        text.push_str(&row(&[
            "Name".into(),
            "Storage type".into(),
            "FineType label".into(),
            "Description".into(),
        ]));
        text.push_str("|---|---|---|---|\n");
        for entry in entries {
            text.push_str(&row(&cells(entry).map(|c| markdown_cell(&c))));
        }
        return text;
    }
    let mut text = format!("{}\n", DICTIONARY_COLUMNS.join(","));
    for entry in entries {
        text.push_str(&format!(
            "{}\n",
            cells(entry).map(|c| csv_cell(&c)).join(",")
        ));
    }
    text
}

fn csv_cell(text: &str) -> String {
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}

/// `text` as it reads inside one cell of a Markdown table.
fn markdown_cell(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace('<', "&lt;")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether a column's schema keeps `key` once the rules on its values are taken out: what
/// says something of the column and refuses no value.
fn describes(key: &str) -> bool {
    key.starts_with("x-") || matches!(key, "title" | "description" | "$comment" | "examples")
}

/// `schema` with every rule the table breaks taken out, and a line saying so for each
/// column that lost any. `report` checks a schema against the whole table.
///
/// The rules go in two passes. The first takes out the column's value rules (its pattern,
/// lengths and listed values) and keeps its FineType label. The label is itself a rule
/// where its type has a check digit, so it goes in the second if rows still break it.
fn hold(
    mut schema: Json,
    report: impl Fn(&Json) -> Result<Vec<crate::table_validate::FtColumnReport>>,
) -> Result<(Json, Vec<String>)> {
    let mut dropped: BTreeMap<String, String> = BTreeMap::new();
    for keep_label in [true, false] {
        let broken: Vec<_> = report(&schema)?
            .into_iter()
            .filter(|column| column.rejects > 0)
            .collect();
        if broken.is_empty() {
            return Ok((schema, dropped.into_values().collect()));
        }
        for column in broken {
            let Some(rules) = schema["properties"][&column.column].as_object_mut() else {
                return Err(failed(format!(
                    "FineType's extension rejects {}, which the schema does not describe: {}",
                    column.column, column.message
                )));
            };
            let label = rules.get(LABEL_KEY).cloned();
            let kept: Map<String, Json> = std::mem::take(rules)
                .into_iter()
                .filter(|(key, _)| describes(key) && (keep_label || key != LABEL_KEY))
                .collect();
            *rules = kept;
            // The first pass counts every row that broke a rule; the second, only those
            // that still do.
            if !dropped.contains_key(&column.column) {
                rules.insert(
                    DROPPED_KEY.into(),
                    json!({ "rejected_rows": column.rejects, "rows": column.total }),
                );
                dropped.insert(
                    column.column.clone(),
                    format!(
                        "{} of {} values in {} break the rules of the type FineType gave the \
                         column, so the schema leaves those rules out ({})",
                        column.rejects,
                        column.total,
                        column.column,
                        elide(&column.message, DRIFT_MESSAGE_WIDTH)
                    ),
                );
            }
            // Under a key that is no rule, so the schema still says what the dictionary does.
            if !keep_label && let Some(label) = label {
                rules[DROPPED_KEY]["finetype_label"] = label;
            }
        }
    }
    let left: Vec<String> = report(&schema)?
        .into_iter()
        .filter(|column| column.rejects > 0)
        .map(|column| format!("{}: {}", column.column, column.message))
        .collect();
    if left.is_empty() {
        Ok((schema, dropped.into_values().collect()))
    } else {
        Err(failed(format!(
            "the table does not pass its own schema: {}",
            left.join("; ")
        )))
    }
}

/// What a step from `with` acts on for each of its keys, for the catalogue's tests.
#[cfg(test)]
pub(crate) fn plan(with: &Value) -> Result<Json> {
    let cfg = DescribeWriteConfig::parse(with)?;
    Ok(json!({
        "input": cfg.input,
        "outputs": cfg.outputs().into_iter().collect::<BTreeMap<_, _>>(),
        "descriptions": cfg.descriptions,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table_validate::FtColumnReport;
    use std::cell::RefCell;

    fn parse(yaml: &str) -> std::result::Result<DescribeWriteConfig, String> {
        DescribeWriteConfig::parse(&serde_yaml::from_str(yaml).unwrap()).map_err(|e| e.to_string())
    }

    #[test]
    fn a_step_that_does_not_hang_together_is_refused() {
        for (with, why) in [
            ("{}", "at least one file"),
            ("{input: t}", "at least one file"),
            ("{dictionary: d.csv}", "need `input`"),
            ("{schema: s.json}", "need `input`"),
            ("{input: t, lineage: l.json}", "`input` needs"),
            (
                "{lineage: l.json, descriptions: {a: b}}",
                "`descriptions` needs",
            ),
            (
                "{input: t, dictionary: d.txt}",
                "must end in .csv or .json or .md",
            ),
            ("{input: t, schema: s.yaml}", "must end in .json"),
            ("{lineage: arcform.yaml}", "must end in .json"),
            ("{lineage: ../l.json}", "inside the Protocol folder"),
            ("{lineage: /tmp/l.json}", "inside the Protocol folder"),
            ("{input: t, schema: a.json, lineage: ./A.json}", "both name"),
        ] {
            let refusal = parse(with).unwrap_err();
            assert!(refusal.contains(why), "{with}: {refusal}");
        }
        parse("{lineage: l.json}").unwrap();
        parse("{input: main.t, dictionary: d.md, schema: s.json, lineage: l.json}").unwrap();
    }

    #[test]
    fn a_dictionary_cell_cannot_break_its_row() {
        let entries = [Entry {
            name: "a|b".into(),
            storage_type: "DECIMAL(9,2)".into(),
            label: None,
            description: Some("Says \"hi\",\nthen <stops>".into()),
        }];
        assert_eq!(
            dictionary_text("d.csv", "t", &entries),
            "name,storage_type,finetype_label,description\n\
             a|b,\"DECIMAL(9,2)\",,\"Says \"\"hi\"\",\nthen <stops>\"\n"
        );
        let markdown = dictionary_text("d.md", "t", &entries);
        assert!(
            markdown.ends_with("| a\\|b | DECIMAL(9,2) |  | Says \"hi\", then &lt;stops> |\n"),
            "{markdown}"
        );
        let parsed: Json = serde_json::from_str(&dictionary_text("d.json", "t", &entries)).unwrap();
        assert_eq!(parsed["columns"][0]["finetype_label"], Json::Null);
        assert_eq!(
            parsed["columns"][0]["description"],
            "Says \"hi\",\nthen <stops>"
        );
    }

    fn rejects(column: &str, rejects: i64) -> FtColumnReport {
        FtColumnReport {
            column: column.into(),
            total: 10,
            rejects,
            message: "no match".into(),
        }
    }

    /// Reports that answer in turn, the last one repeating.
    fn reports(answers: Vec<Vec<FtColumnReport>>) -> impl Fn(&Json) -> Result<Vec<FtColumnReport>> {
        let answers = RefCell::new(answers.into_iter());
        move |_| Ok(answers.borrow_mut().next().unwrap_or_default())
    }

    fn two_columns() -> Json {
        json!({ "properties": {
            "ok": { "type": "string", "pattern": "^a$", "x-finetype-label": "l" },
            "bad": { "type": "string", "pattern": "^b$", "x-finetype-label": "m" },
        }})
    }

    #[test]
    fn a_schema_the_table_keeps_is_left_as_finetype_wrote_it() {
        let (schema, dropped) = hold(two_columns(), reports(vec![vec![rejects("ok", 0)]])).unwrap();
        assert_eq!(schema, two_columns());
        assert!(dropped.is_empty());
    }

    #[test]
    fn a_broken_column_loses_its_value_rules_and_then_its_label() {
        let (schema, dropped) =
            hold(two_columns(), reports(vec![vec![rejects("bad", 3)]])).unwrap();
        assert_eq!(
            schema["properties"]["ok"],
            two_columns()["properties"]["ok"]
        );
        let told = json!({ "rejected_rows": 3, "rows": 10 });
        assert_eq!(
            schema["properties"]["bad"],
            json!({ "x-finetype-label": "m", "x-arc-rules-dropped": told })
        );
        assert_eq!(dropped.len(), 1);
        assert!(dropped[0].contains("3 of 10 values in bad"), "{dropped:?}");

        let (schema, dropped) = hold(
            two_columns(),
            reports(vec![vec![rejects("bad", 3)], vec![rejects("bad", 1)]]),
        )
        .unwrap();
        assert_eq!(
            schema["properties"]["bad"],
            json!({ "x-arc-rules-dropped":
                { "rejected_rows": 3, "rows": 10, "finetype_label": "m" } }),
            "the label moves to where it is no rule, and the count is of the rows that broke any rule"
        );
        assert_eq!(dropped.len(), 1);
    }

    #[test]
    fn a_table_no_schema_fits_is_refused() {
        let still = || vec![rejects("bad", 1)];
        let err = hold(two_columns(), reports(vec![still(), still(), still()])).unwrap_err();
        assert!(err.to_string().contains("does not pass its own schema"));
    }

    #[test]
    fn a_label_is_described_by_the_first_line_of_the_taxonomy() {
        let types = json!([{ "key": "a.b.c", "description": "What it is.\nFormat notes.\n" }]);
        assert_eq!(type_description(&types, "a.b.c").unwrap(), "What it is.");
        assert_eq!(type_description(&types, "unknown"), None);
    }

    /// What the runner is told when a step writing its lineage to `path` in `dir` fails.
    fn failure(dir: &Path, path: &str) -> String {
        let env = std::collections::HashMap::new();
        let with = serde_yaml::from_str(&format!("{{lineage: {path}}}")).unwrap();
        let ctx = crate::operator::tests::test_ctx(dir, &env);
        match DescribeWrite.run(&with, &ctx) {
            Err(Error::StepFailed {
                code: 1, stderr, ..
            }) => stderr,
            other => panic!("not the step's own failure: {other:?}"),
        }
    }

    #[test]
    fn a_file_that_cannot_be_written_fails_the_step() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("arcform.yaml"),
            "name: p\nengine: duckdb\nsteps:\n  - name: a\n    command: echo ok\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("docs"), "a file, not a folder").unwrap();
        std::fs::create_dir(dir.path().join("l.json")).unwrap();
        for (path, why) in [
            ("docs/l.json", "describe_write: write docs/l.json: "),
            ("l.json", "describe_write: write l.json: "),
        ] {
            let said = failure(dir.path(), path);
            assert!(said.starts_with(why), "{said}");
        }
        let said = failure(&dir.path().join("gone"), "l.json");
        assert!(
            said.starts_with("describe_write: ") && !said.contains("outside"),
            "a folder that cannot be read is not one the path leaves: {said}"
        );
    }

    /// Asked of every file before the step does any work, so one that leaves the folder
    /// keeps the others from being written.
    #[cfg(unix)]
    #[test]
    fn a_file_outside_the_folder_is_refused_before_any_is_written() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("p");
        std::fs::create_dir(&dir).unwrap();
        std::fs::create_dir(root.path().join("away")).unwrap();
        std::fs::write(
            dir.join("arcform.yaml"),
            "name: p\nengine: duckdb\nsteps: []\n",
        )
        .unwrap();
        std::os::unix::fs::symlink("../away", dir.join("docs")).unwrap();
        let env = std::collections::HashMap::new();
        let ctx = crate::operator::tests::test_ctx(&dir, &env);
        let with = "{input: t, lineage: l.json, dictionary: docs/d.csv}";
        let with = serde_yaml::from_str(with).unwrap();
        let said = DescribeWrite.run(&with, &ctx).unwrap_err().to_string();
        let why = "`dictionary` docs/d.csv resolves outside the Protocol folder";
        assert!(said.contains(why), "{said}");
        assert!(!dir.join("l.json").exists());
        assert!(!root.path().join("away/d.csv").exists());
    }

    /// A spec kept as a link to a `.json` file is read through it, so a step that
    /// wrote its lineage there would replace the Protocol's own spec.
    #[cfg(unix)]
    #[test]
    fn a_file_the_spec_links_to_is_not_written_over() {
        let dir = tempfile::tempdir().unwrap();
        let spec = "name: p\nengine: duckdb\nsteps: []\n";
        std::fs::write(dir.path().join("spec.json"), spec).unwrap();
        std::os::unix::fs::symlink("spec.json", dir.path().join("arcform.yaml")).unwrap();
        let env = std::collections::HashMap::new();
        let ctx = crate::operator::tests::test_ctx(dir.path(), &env);
        let with = serde_yaml::from_str("{lineage: spec.json}").unwrap();
        let said = DescribeWrite.run(&with, &ctx).unwrap_err().to_string();
        assert!(said.contains("is a Protocol's arcform.yaml"), "{said}");
        let kept = std::fs::read_to_string(dir.path().join("spec.json")).unwrap();
        assert_eq!(kept, spec);
    }

    #[test]
    fn column_comment_description_unwraps_json_metadata_and_leaves_plain_text() {
        assert_eq!(
            comment_description(r#"{"description":"Order total","role":"measure"}"#).as_deref(),
            Some("Order total")
        );
        assert_eq!(
            comment_description(
                r#"  {"description":"  Order's total  ","format":"currency","role":"measure","unit":"USD"}  "#
            )
            .as_deref(),
            Some("Order's total")
        );
        // JSON object without a non-empty string description returns None so FineType's
        // taxonomy description is not blocked.
        for empty_json in [
            r#"{"role":"measure","unit":"USD"}"#,
            r#"{"description":"","role":"measure"}"#,
            r#"{"description":"   ","role":"measure"}"#,
            r#"{"description":null,"role":"measure"}"#,
            r#"{"description":123,"role":"measure"}"#,
            r#"{}"#,
        ] {
            assert_eq!(comment_description(empty_json), None, "{empty_json}");
        }
        assert_eq!(
            comment_description("  When they signed up.  ").as_deref(),
            Some("When they signed up.")
        );
        assert_eq!(
            comment_description("{USD} amount").as_deref(),
            Some("{USD} amount")
        );
        assert_eq!(comment_description("   "), None);
    }

    #[test]
    fn dictionary_extracts_json_comment_and_falls_back_when_blank_or_absent() {
        let dir = tempfile::tempdir().unwrap();
        let env = std::collections::HashMap::new();
        let ctx = crate::operator::tests::test_ctx(dir.path(), &env);
        let table = Table {
            located: ("main".into(), "orders".into()),
            columns: vec![
                Column {
                    name: "amount".into(),
                    storage_type: "DOUBLE".into(),
                    comment: Some(r#"{"description":"Order total","role":"measure"}"#.into()),
                },
                Column {
                    name: "role_only".into(),
                    storage_type: "VARCHAR".into(),
                    comment: Some(r#"{"role":"dimension","unit":"code"}"#.into()),
                },
                Column {
                    name: "overridden".into(),
                    storage_type: "BIGINT".into(),
                    comment: Some(r#"{"description":"From DB","role":"identifier"}"#.into()),
                },
                Column {
                    name: "blank_override".into(),
                    storage_type: "VARCHAR".into(),
                    comment: Some(r#"{"description":"From DB","role":"dimension"}"#.into()),
                },
            ],
            schema: json!({}),
        };
        let given = BTreeMap::from([
            ("overridden".into(), "From step".into()),
            ("blank_override".into(), "   ".into()),
        ]);
        let entries = dictionary(&table, &given, &ctx).unwrap();
        assert_eq!(entries[0].description.as_deref(), Some("Order total"));
        assert_eq!(entries[1].description, None);
        assert_eq!(entries[2].description.as_deref(), Some("From step"));
        assert_eq!(entries[3].description.as_deref(), Some("From DB"));
    }

    #[test]
    fn only_lineage_and_dictionary_go_stale_with_the_protocols_own_files() {
        let dir = tempfile::tempdir().unwrap();
        let write = |file: &str, text: &str| std::fs::write(dir.path().join(file), text).unwrap();
        write(
            "arcform.yaml",
            "name: p\nengine: duckdb\nsteps:\n  - name: a\n    sql: a.sql\n  \
             - name: note\n    sql: note.sql\n\
             hooks:\n  \
             on_init:\n    name: init\n    sql: init.sql\n  \
             on_success:\n    name: ok\n    sql: ok.sql\n  \
             on_failure:\n    name: fail\n    sql: fail.sql\n  \
             on_exit:\n    name: done\n    sql: done.sql\n",
        );
        write("a.sql", "CREATE TABLE a AS SELECT 1 AS x;");
        write("note.sql", "COMMENT ON COLUMN a.x IS 'First';");
        write("init.sql", "CREATE TABLE init_tbl AS SELECT 1 AS x;");
        write("ok.sql", "SELECT * FROM a;");
        write("fail.sql", "SELECT * FROM a;");
        write("done.sql", "SELECT * FROM a;");
        let hash = |yaml: &str| {
            DescribeWrite.extra_config_hash(&serde_yaml::from_str(yaml).unwrap(), dir.path())
        };
        assert_eq!(hash("{input: a, schema: s.json}"), ExtraConfigHash::None);

        let dict_first = hash("{input: a, dictionary: d.json}");
        assert!(matches!(dict_first, ExtraConfigHash::Digest(_)));
        assert_eq!(dict_first, hash("{input: a, dictionary: d.json}"));

        // Editing an unrelated SQL step (no `COMMENT ON`) leaves the dictionary digest alone.
        write("a.sql", "CREATE TABLE a AS SELECT 2 AS x;");
        assert_eq!(dict_first, hash("{input: a, dictionary: d.json}"));

        // Editing a `COMMENT ON` SQL step moves the dictionary digest.
        write(
            "note.sql",
            "COMMENT /* inline */ ON COLUMN a.x IS 'Second';",
        );
        let dict_second = hash("{input: a, dictionary: d.json}");
        assert_ne!(dict_first, dict_second);

        // Removing `COMMENT ON` from that file moves the dictionary digest again.
        write(
            "note.sql",
            "-- COMMENT ON COLUMN a.x IS 'just a comment';\nSELECT 'COMMENT ON';",
        );
        let dict_third = hash("{input: a, dictionary: d.json}");
        assert_ne!(dict_second, dict_third);

        // A `.read` command fails closed to AlwaysStale.
        write("note.sql", ".read other.sql\n");
        assert_eq!(
            hash("{input: a, dictionary: d.json}"),
            ExtraConfigHash::AlwaysStale
        );
        write("note.sql", "COMMENT ON COLUMN a.x IS 'Second';");

        // Lineage still tracks the whole Protocol, including lifecycle hook SQL files.
        let first = hash("{lineage: l.json}");
        assert!(matches!(first, ExtraConfigHash::Digest(_)));
        assert_eq!(first, hash("{lineage: l.json}"));
        write("a.sql", "CREATE TABLE a AS SELECT * FROM b;");
        let mut prev = hash("{lineage: l.json}");
        assert_ne!(first, prev);
        for hook_file in ["init.sql", "ok.sql", "fail.sql", "done.sql"] {
            write(hook_file, "CREATE TABLE changed_hook AS SELECT * FROM a;");
            let next = hash("{lineage: l.json}");
            assert_ne!(prev, next, "editing {hook_file} should move lineage digest");
            prev = next;
        }
        std::fs::remove_file(dir.path().join("done.sql")).unwrap();
        assert_eq!(
            hash("{lineage: l.json}"),
            ExtraConfigHash::AlwaysStale,
            "missing hook SQL file should make lineage AlwaysStale"
        );
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            let escaped = outside.path().join("outside.sql");
            std::fs::write(&escaped, "SELECT 1;").unwrap();
            std::os::unix::fs::symlink(&escaped, dir.path().join("done.sql")).unwrap();
            assert_eq!(
                hash("{lineage: l.json}"),
                ExtraConfigHash::AlwaysStale,
                "symlinked hook SQL escaping the Protocol folder must not be hashed"
            );
            std::fs::remove_file(dir.path().join("done.sql")).unwrap();

            let orig_init = std::fs::read_to_string(dir.path().join("init.sql")).unwrap();
            std::fs::remove_file(dir.path().join("init.sql")).unwrap();
            std::os::unix::fs::symlink(&escaped, dir.path().join("init.sql")).unwrap();
            assert_eq!(
                hash("{input: a, dictionary: d.json}"),
                ExtraConfigHash::AlwaysStale,
                "symlinked on_init SQL escaping the Protocol folder must not be hashed"
            );
            std::fs::remove_file(dir.path().join("init.sql")).unwrap();
            write("init.sql", &orig_init);
        }
        write("done.sql", "SELECT * FROM a;");
        prev = hash("{lineage: l.json}");
        assert!(matches!(prev, ExtraConfigHash::Digest(_)));
        write(
            "arcform.yaml",
            "name: q\nengine: duckdb\nsteps:\n  - name: a\n    sql: a.sql\n  \
             - name: note\n    sql: note.sql\n\
             hooks:\n  \
             on_init:\n    name: init\n    sql: init.sql\n  \
             on_success:\n    name: ok\n    sql: ok.sql\n  \
             on_failure:\n    name: fail\n    sql: fail.sql\n  \
             on_exit:\n    name: done\n    sql: done.sql\n",
        );
        assert_ne!(prev, hash("{lineage: l.json}"));
        std::fs::remove_file(dir.path().join("a.sql")).unwrap();
        assert_eq!(hash("{lineage: l.json}"), ExtraConfigHash::AlwaysStale);
        assert_eq!(
            hash("{input: a, dictionary: d.json}"),
            ExtraConfigHash::AlwaysStale
        );
    }
}
