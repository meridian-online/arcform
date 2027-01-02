//! Reading a Protocol without running it: each step's kind, statements, reads,
//! creates and changes, its declared dependencies, and the assets in the graph.
//!
//! Never executes any step, never opens a Protocol database, and never writes to
//! the Protocol directory.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::asset::{AssetGraph, StepAssets};
use crate::asset_kind::{AssetKind, default_kind_for_declared_name};
use crate::connection::{
    ConnectionCatalog, ConnectionDescriptor, PreludeMode, PreludeOptions, connection_catalog,
    connection_prelude, engine_is_runnable, resolved_step_connection,
};
use crate::error::{Error, Result};
use crate::introspect::{ReadBy, StepSql, UnreadStatement, unread_warning, unreadable_refusal};
use crate::manifest::{MANIFEST_FILENAME, Manifest, Step};

/// Options controlling how [`read_protocol`] inspects a Protocol.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ReadOptions {
    /// Path to the DuckDB CLI used to parse SQL steps. When `None`, arc looks
    /// up `ARC_DUCKDB_BIN` and then `duckdb` on `PATH`, falling back to
    /// sqlparser-rs when no DuckDB 2 executable answers.
    pub duckdb: Option<PathBuf>,
}

/// Arc's complete reading of a validated Protocol without running it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProtocolReading {
    pub name: String,
    /// Steps in run order: `on_init` hook (if any), pipeline `steps`, then `on_success`,
    /// `on_failure`, and `on_exit` hooks. SQL hooks carry their parsed statements and
    /// asset references; `command:` hooks leave them empty. Hooks do not enter
    /// [`ProtocolReading::assets`].
    pub steps: Vec<StepReading>,
    /// Assets touched by the pipeline, sorted by lowercased name.
    pub assets: Vec<AssetReading>,
    /// Warnings emitted while building the asset graph.
    pub warnings: Vec<String>,
    /// The Protocol's connections, by their non-secret settings, as a run records them:
    /// each declared one in manifest order, then the implicit one a top-level
    /// non-DuckDB `engine:` stands for, when a step runs on it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub connections: Vec<ConnectionDescriptor>,
}

/// Arc's reading of a single step (or lifecycle hook) in a Protocol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StepReading {
    pub name: String,
    pub kind: StepKind,
    /// The block that holds this step, for a step inside one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block: Option<String>,
    /// Resolved operator details for `op:` steps.
    pub operator: Option<OperatorRef>,
    /// Per-statement lineage for `sql:`, `check:`, and `measure:` pipeline steps and
    /// `sql:` lifecycle hooks; empty for `command:` hooks, `op:`, and `command:` steps.
    pub statements: Vec<StatementReading>,
    /// Assets read by this step, lowercased and sorted.
    pub reads: Vec<String>,
    /// Assets created or replaced by this step, lowercased and sorted.
    pub creates: Vec<String>,
    /// Existing assets modified by this step, lowercased and sorted.
    pub changes: Vec<String>,
    /// Remote web origins (URLs) fetched by this step, sorted and deduplicated.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    /// Raw `depends_on:` declaration as written in `arcform.yaml`.
    pub depends_on: Declared,
    /// Raw `produces:` declaration as written in `arcform.yaml`.
    pub produces: Declared,
    /// The connection the step's query runs on: its own `connection:`, or, for a `sql:`
    /// step under a non-DuckDB `engine:`, the connection that engine stands for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    /// The step's analytical stage: its `stage:` (one of the five stages lower-cased,
    /// any other as written), else for an `op:` step its operator's
    /// [`default_stage_for_operator`], else none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    /// Whether `stage` is the step's own `stage:` rather than its operator's default.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stage_authored: bool,
    /// The step's `group:`, as written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// The step's `tags:`, each once, in the order first given.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// The kind of step as arc classifies it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StepKind {
    /// A `sql:` pipeline step.
    Sql,
    /// An `op:` pipeline step.
    Op,
    /// A `command:` pipeline step.
    Command,
    /// A `check:` pipeline step.
    Check,
    /// A `measure:` pipeline step.
    Measure,
    /// A block: an entry of `steps:` that holds steps of its own, listed just before
    /// them. Its `reads` are what its list and its condition read, and a list `creates`
    /// its items table.
    Block,
    /// A `wait:` step. Its `reads` are the tables its `query` reads, when it has one.
    Wait,
    /// A lifecycle hook (`on_init`, `on_success`, `on_failure`, or `on_exit`), listed in
    /// run order. A `sql:` hook carries its parsed `statements`, `reads`, `creates`, and
    /// `changes`; a `command:` hook leaves them empty. Hooks always carry `Declared::Absent`
    /// and do not enter [`ProtocolReading::assets`], consistent with `AssetGraph::build`.
    Hook,
}

/// Operator metadata resolved from the pinned arc catalogue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OperatorRef {
    pub name: String,
    pub version: String,
    pub known: bool,
}

/// One role an operator reads or writes through its `with:` block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OperatorRole {
    /// The `with:` key (or dotted path into a list or object, such as `inputs.path`
    /// or `tables.from`).
    pub name: String,
    /// Asset kind: `"file"`, `"directory"`, `"pattern"`, `"table"`, `"remote"`,
    /// `"column"`, or `"any"`. A `"remote"` role's value may be a short form of the
    /// asset's name, as a spreadsheet's id is: [`check_operator_with`] gives the name.
    pub kind: String,
    /// Whether the role takes a list rather than a single value.
    pub list: bool,
    /// Whether the role is required by the operator's `with:` schema.
    pub required: bool,
    /// For a `"column"` role, the read role whose table or file the column belongs to.
    pub of: Option<String>,
    /// Minimum number of items when `list` is true, if the schema sets one.
    pub min_items: Option<u64>,
    /// Arc's one-sentence description of the role.
    pub description: String,
}

/// The roles an operator reads, writes, and fetches from, as arc describes it.
///
/// Answers for every operator arc describes, including operators whose execution
/// sits behind an optional transport feature (such as `opendal_fetch`), so a reader
/// can draw the operator's edges without linking its runtime dependencies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OperatorRoles {
    /// The operator's bare name (e.g. `"uv"`, `"opendal_fetch"`).
    pub name: String,
    /// Assets the operator reads from its `with:` keys.
    pub reads: Vec<OperatorRole>,
    /// Assets the operator writes through its `with:` keys.
    pub writes: Vec<OperatorRole>,
    /// `with:` keys (or dotted paths, such as `source.client.base_url`) carrying
    /// remote web origins (URLs) the operator fetches from.
    pub sources: Vec<String>,
}

/// Look up the roles and web source keys arc describes for the operator named
/// by `op_ref` (either a bare name such as `"uv"` or a versioned reference such
/// as `"uv@1"`).
///
/// Returns `None` when `op_ref` does not name an operator arc describes.
/// Answers even for operators whose execution sits behind an optional transport
/// feature (such as `opendal_fetch`), so a graph reader can wire their edges
/// accurately.
pub fn operator_roles(op_ref: &str) -> Option<OperatorRoles> {
    let resolved = crate::operator::roles_in_any_build(op_ref)?;
    let convert = |roles: Vec<crate::record::Role>| -> Vec<OperatorRole> {
        roles
            .into_iter()
            .map(|r| OperatorRole {
                name: r.name.to_string(),
                kind: r.kind.to_string(),
                list: r.list,
                required: r.required,
                of: r.of.map(str::to_string),
                min_items: r.min_items,
                description: r.description.to_string(),
            })
            .collect()
    };
    Some(OperatorRoles {
        name: resolved.name.to_string(),
        reads: convert(resolved.reads),
        writes: convert(resolved.writes),
        sources: resolved.sources.iter().map(|s| (*s).to_string()).collect(),
    })
}

/// One structural or semantic validation fault on an operator step's `with:` block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WithFault {
    /// Field path inside `with:` (for example `"with.dest"` or `"with.inputs[0].role"`),
    /// or `None` for a cross-field or whole-block semantic refusal.
    pub path: Option<String>,
    /// Plain-language description of what failed validation.
    pub message: String,
}

/// One resolved asset an operator step reads or produces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OperatorStepAsset {
    pub name: String,
    /// Asset kind: `"file"`, `"directory"`, `"pattern"`, `"table"`, or `"remote"`.
    pub kind: String,
}

/// Resolved assets an operator step reads and produces when its `with:` block is valid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OperatorStepAssets {
    pub reads: Vec<OperatorStepAsset>,
    pub produces: Vec<OperatorStepAsset>,
}

/// Outcome of checking an operator step's `with:` block against both its JSON Schema
/// and its typed config parser.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckWithResult {
    pub valid: bool,
    pub faults: Vec<WithFault>,
    pub assets: Option<OperatorStepAssets>,
}

/// Validate a candidate `with:` JSON value for the operator named by `op_ref`
/// (`name` or `name@<semver-req>`), without reading disk, opening a database,
/// or running the operator.
///
/// Returns `Err` when `op_ref` names an unknown operator or an invalid or
/// unsatisfied version constraint. Otherwise returns `Ok(CheckWithResult)` with
/// structural JSON Schema faults (or, when structurally clean, semantic
/// config-parse/validation faults) and resolved typed assets on success.
pub fn check_operator_with(op_ref: &str, with: &serde_json::Value) -> Result<CheckWithResult> {
    crate::operator::check_with_full(op_ref, with)
}

/// One read-only `SELECT` giving what a step of the operator `op_ref` would write, so a
/// tool can show it before anything is written: the input table's rows for an operator
/// that writes a table out, or the name and size of each file one would pack. `None` for
/// an operator with no such query.
///
/// Reads the Protocol's folder `dir` only to list files, and its spec to follow the links
/// `arc run --input` made, and writes nothing. The query
/// reads no file and no network, so it runs on a connection with external access off.
/// Returns `Err` for an unknown operator, a `with:` that [`check_operator_with`] faults,
/// or a named file that is not there.
pub fn operator_preview_sql(
    dir: &Path,
    op_ref: &str,
    with: &serde_json::Value,
) -> Result<Option<String>> {
    crate::operator::preview_sql(op_ref, with, dir)
}

/// Every operator name in the built-in operator catalogue, in catalogue order.
pub fn operator_catalog_names() -> Vec<&'static str> {
    crate::operator::catalog_names()
}

/// The analytical stage an `op:` step of the operator `op_ref` (`name` or
/// `name@<semver-req>`) takes when it carries no `stage:` of its own: `acquire`,
/// `shape`, `model` or `publish`, or `None` for an operator whose step could be any
/// stage (`run_protocol`) and for a name not in the catalogue. No operator defaults
/// to `join`, and a `sql:`, `command:`, `check:` or `measure:` step has no default:
/// arc does not guess what a step of the author's own SQL or commands is for.
pub fn default_stage_for_operator(op_ref: &str) -> Option<&'static str> {
    crate::operator::default_stage(op_ref)
}

/// How a SQL statement acts on the database and filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StatementForm {
    /// A read-only query (`SELECT`, `FROM`, `VALUES`, `PIVOT`, `DESCRIBE`, `SUMMARIZE`, `SHOW`).
    Query,
    /// A session or transaction control statement (`SET`, `SET VARIABLE`, `RESET`, `LOAD`,
    /// `INSTALL`, `FORCE INSTALL`, `PRAGMA`, `USE`, `ATTACH`, `DETACH`, `BEGIN`,
    /// `START TRANSACTION`, `COMMIT`, `ROLLBACK`, `ABORT`, plain `EXPLAIN`,
    /// `COPY ... TO STDOUT`).
    Session,
    /// `CREATE TABLE`, `CREATE VIEW`, or another `CREATE` without `OR REPLACE`.
    Create,
    /// `CREATE OR REPLACE TABLE`, `CREATE OR REPLACE VIEW`, or another `CREATE OR REPLACE`.
    CreateOrReplace,
    /// An in-place database mutation (`INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`, `MERGE`,
    /// `ALTER`, `DROP`, `COPY ... FROM`, `CREATE INDEX`, `COMMENT ON`, `CALL`, `CHECKPOINT`).
    Mutate,
    /// `COPY ... TO` writing to a file, directory, or URL (literal or dynamic destination).
    CopyTo,
    /// `EXPORT DATABASE` writing the database to a directory.
    ExportDatabase,
    /// A statement arc could not classify (unread or unparsed).
    Other,
}

/// Arc's reading of a single SQL statement within a step or SQL hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatementReading {
    /// 1-based statement index within the step's SQL file.
    pub index: usize,
    /// 1-based starting line number in the SQL file. Falls back to `1` when the
    /// statement's start cannot be placed in the file (`byte_range` is `None`).
    pub line: usize,
    /// `[start, end)` byte offsets in the SQL file, if placeable.
    pub byte_range: Option<(usize, usize)>,
    /// How this statement acts on the database and filesystem.
    pub form: StatementForm,
    pub reads: Vec<String>,
    pub creates: Vec<String>,
    pub changes: Vec<String>,
    /// Assets dropped by this statement (`DROP TABLE`, `DROP VIEW`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub destroys: Vec<String>,
    pub internal: Vec<String>,
    /// Case-preserved literal file or directory destination for `CopyTo` and
    /// `ExportDatabase` statements; `None` for dynamic destinations or statements that
    /// do not write files.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_destination: Option<String>,
    /// Whether this statement calls a dynamic table function (`query`, `query_table`,
    /// or `json_execute_serialized_sql`) whose targets cannot be determined statically.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dynamic_table_calls: bool,
    /// Which reader produced this reading: `"duckdb"`, `"sqlparser"`, or `"nothing"`.
    pub read_by: String,
    /// Warning text when `read_by` is `"nothing"`.
    pub unread: Option<String>,
}

/// How `depends_on:` or `produces:` was written in `arcform.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Declared {
    /// The key was omitted or given a YAML null value.
    Absent,
    /// The key was explicitly written as an empty list (`[]`).
    Empty,
    /// The key listed one or more asset names as written.
    Names(Vec<String>),
}

/// A pipeline asset and the steps that create or modify it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AssetReading {
    /// Lowercased asset name used as graph identity across steps and statements.
    pub name: String,
    /// Case-preserved name as written in SQL or `arcform.yaml` (for example
    /// `"Build/Report.csv"` or `"s3://MyBucket/Key.parquet"`), when a single spelling
    /// differs from `name`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub as_written: Option<String>,
    pub kind: String,
    pub created_by: Vec<String>,
    pub changed_by: Vec<String>,
}

/// Parse the SQL statements of `sql` without executing them or opening the Protocol
/// database.
///
/// `engine` selects the SQL dialect: `"duckdb"` resolves and launches the configured
/// DuckDB CLI (`options.duckdb`, or `ARC_DUCKDB_BIN`/`duckdb` on `PATH`) against an
/// in-memory database to tokenise and serialise the statements, falling back to
/// sqlparser-rs when no DuckDB 2 executable answers; any other engine name reads through
/// sqlparser-rs in that engine's dialect without launching DuckDB.
///
/// Returns an error only when a DuckDB 2 executable answered for `sql` with an answer
/// arc could not read.
pub fn read_sql_statements(
    sql: &str,
    engine: &str,
    options: &ReadOptions,
) -> Result<Vec<StatementReading>> {
    let step_sql =
        crate::introspect::read_sql_for_engine_with(sql, engine, options.duckdb.as_deref());
    if let Some(reason) = step_sql.unreadable {
        return Err(Error::SqlReader(reason));
    }
    Ok(build_statement_readings_for(&step_sql, false, |entry| {
        format!(
            "could not read statement {} (line {}) \u{2014} treating it as reading nothing",
            entry.statement, entry.line
        )
    }))
}

/// Read and validate the Protocol in `dir` without executing any step or writing
/// to the folder.
///
/// Refuses the same manifests and graph defects that `arc run` refuses before
/// running: missing or invalid `arcform.yaml`, unknown operators,
/// unreadable DuckDB parses, invalid check/measure shapes or
/// publish-before-check order, case collisions, and dependency order violations.
/// A step whose query runs on a connection is read in that connection's dialect, and a
/// check or measure of a runnable Protocol as DuckDB SQL; a Protocol whose `engine:` arc
/// cannot run is read in its engine's dialect. It also refuses a step on a connection
/// whose SQL is not one query arc can send there. Connections are listed by their
/// non-secret settings, without credentials or a database.
pub fn read_protocol(dir: &Path, options: &ReadOptions) -> Result<ProtocolReading> {
    let path = dir.join(MANIFEST_FILENAME);
    if !path.exists() {
        return Err(Error::ManifestNotFound);
    }
    let contents = std::fs::read_to_string(&path).map_err(|e| Error::FileRead {
        path: path.clone(),
        source: e,
    })?;
    let manifest = Manifest::from_yaml_str(&contents)?;

    let raw_yaml: serde_yaml::Value = serde_yaml::from_str(&contents)?;
    let raw_steps = raw_yaml
        .get("steps")
        .and_then(serde_yaml::Value::as_sequence);

    let built = AssetGraph::build_with_sql(&manifest, dir, options.duckdb.as_deref());
    let graph = built.graph;

    if !graph.unreadable.is_empty() {
        let refusals: Vec<String> = graph.unreadable.iter().map(|u| u.refusal()).collect();
        return Err(Error::SqlReader(refusals.join("\n")));
    }
    crate::block::refuse_list_sql_placeholders_outside_quotes_with_duckdb(
        &manifest,
        dir,
        options.duckdb.as_deref(),
    )?;
    if !graph.passthrough_refusals.is_empty() {
        return Err(Error::SqlReader(graph.passthrough_refusals.join("\n")));
    }
    crate::check::refuse_check_shapes_with_sql(
        &manifest,
        dir,
        &graph,
        Some(&built.sql_steps),
        Some(&built.condition_sqls),
    )?;
    crate::check::refuse_publish_before_error_check(&manifest, &graph)?;
    crate::check::refuse_conditional_check_reads_outer(&manifest, dir, &graph)?;
    crate::block::refuse_conditional_outer_asset_writes(&manifest, &graph)?;
    crate::block::refuse_publishing_sql(&manifest, &graph)?;
    crate::block::refuse_list_table_clashes(&manifest, &graph)?;
    crate::block::refuse_list_sql_rules(&manifest, dir, &graph, &built.sql_steps)?;
    graph.validate_no_input_writes(&manifest, dir, options.duckdb.as_deref())?;
    graph.validate_no_case_collisions()?;
    let in_order = manifest.in_run_order();
    let step_order: Vec<String> = in_order.iter().map(|s| s.name.clone()).collect();
    graph.validate_order(&step_order)?;

    // Each entry as written, by its name: a step inside a block is not at the place in
    // `steps:` that its place in the run would suggest.
    let mut raw_by_name: BTreeMap<&str, &serde_yaml::Value> = BTreeMap::new();
    for entry in raw_steps.into_iter().flatten() {
        let inner = entry.get("steps").and_then(serde_yaml::Value::as_sequence);
        for raw in std::iter::once(entry).chain(inner.into_iter().flatten()) {
            if let Some(name) = raw.get("name").and_then(serde_yaml::Value::as_str) {
                raw_by_name.entry(name).or_insert(raw);
            }
        }
    }

    let hook_catalog = connection_catalog(&manifest);
    let mut warnings = graph.warnings.clone();
    let mut steps = Vec::with_capacity(in_order.len() + 4);
    if let Some(ref hook) = manifest.hooks.on_init {
        steps.push(hook_reading(
            hook,
            &manifest,
            dir,
            options.duckdb.as_deref(),
            &hook_catalog,
            &mut warnings,
        )?);
    }
    for step in in_order {
        let raw_step = raw_by_name.get(step.name.as_str()).copied();
        let step_sql = built.sql_steps.get(&step.name);
        let step_assets = graph.steps.get(&step.name);
        let mut reading = build_step_reading(step, raw_step, step_sql, step_assets);
        reading.block = manifest.block_of(&step.name).map(|b| b.name.clone());
        reading.connection =
            resolved_step_connection(&manifest, step).map(|(alias, _)| alias.to_string());
        steps.push(reading);
    }
    for hook in [
        &manifest.hooks.on_success,
        &manifest.hooks.on_failure,
        &manifest.hooks.on_exit,
    ]
    .into_iter()
    .flatten()
    {
        steps.push(hook_reading(
            hook,
            &manifest,
            dir,
            options.duckdb.as_deref(),
            &hook_catalog,
            &mut warnings,
        )?);
    }

    let assets = build_asset_readings(&manifest, &graph);
    let connections = connection_descriptors(&manifest, dir)?;

    Ok(ProtocolReading {
        name: manifest.name,
        steps,
        assets,
        warnings,
        connections,
    })
}

/// The Protocol's raw `arcform.yaml`, its parsed manifest (when valid), and optionally
/// the SQL files referenced by its steps and hooks.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct ProtocolSpec {
    /// Always `"arcform.yaml"`.
    pub path: String,
    /// Exact text of `arcform.yaml` as read from disk.
    pub yaml: String,
    /// Parsed manifest as JSON when `arcform.yaml` loads cleanly; `None` when it fails
    /// to parse or validate.
    pub spec: Option<serde_json::Value>,
    /// Parse or validation error when `spec` is `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// SQL text of each model, check, measure and hook file referenced by `arcform.yaml`,
    /// keyed by its manifest path, when `include_models` is true and the manifest parsed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<BTreeMap<String, String>>,
    /// Any referenced SQL file that could not be read when `include_models` is true.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub model_errors: BTreeMap<String, String>,
}

/// Read a Protocol's `arcform.yaml` (and optionally its referenced SQL files) without
/// opening a database, running any step, or writing anything.
///
/// Works even before a Protocol has ever run and even when `arcform.yaml` fails
/// validation or graph-order checks (returning `yaml` alongside `error` when parsing or
/// validation fails). Refuses a missing `arcform.yaml` or any manifest/model path that
/// resolves outside `dir`.
pub(crate) fn read_protocol_spec(dir: &Path, include_models: bool) -> Result<ProtocolSpec> {
    let path = dir.join(MANIFEST_FILENAME);
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::ManifestNotFound);
        }
        Err(e) => return Err(Error::FileRead { path, source: e }),
    }
    if !crate::protocol_files::resolves_inside(dir, &path)? {
        return Err(Error::ManifestValidation(format!(
            "{MANIFEST_FILENAME} resolves outside the Protocol directory"
        )));
    }
    let yaml = std::fs::read_to_string(&path).map_err(|e| Error::FileRead {
        path: path.clone(),
        source: e,
    })?;

    match Manifest::from_yaml_str(&yaml) {
        Ok(manifest) => {
            let spec = serde_json::to_value(&manifest)
                .map_err(|e| Error::ManifestValidation(e.to_string()))?;
            let (models, model_errors) = if include_models {
                let mut paths = BTreeSet::new();
                for step in manifest.leaves() {
                    if let Some(sql) = step.sql_file() {
                        paths.insert(sql.to_string());
                    }
                }
                for hook in [
                    &manifest.hooks.on_init,
                    &manifest.hooks.on_success,
                    &manifest.hooks.on_failure,
                    &manifest.hooks.on_exit,
                ]
                .into_iter()
                .flatten()
                {
                    if let Some(ref sql) = hook.sql {
                        paths.insert(sql.clone());
                    }
                }
                let mut models = BTreeMap::new();
                let mut errors = BTreeMap::new();
                for rel in paths {
                    let full = crate::protocol_files::checked_sql_path(dir, &rel)?;
                    match std::fs::read_to_string(&full) {
                        Ok(content) => {
                            models.insert(rel, content);
                        }
                        Err(e) => {
                            errors.insert(rel, e.to_string());
                        }
                    }
                }
                (Some(models), errors)
            } else {
                (None, BTreeMap::new())
            };
            Ok(ProtocolSpec {
                path: MANIFEST_FILENAME.to_string(),
                yaml,
                spec: Some(spec),
                error: None,
                models,
                model_errors,
            })
        }
        Err(err) => Ok(ProtocolSpec {
            path: MANIFEST_FILENAME.to_string(),
            yaml,
            spec: None,
            error: Some(err.to_string()),
            models: None,
            model_errors: BTreeMap::new(),
        }),
    }
}

/// Every connection's non-secret descriptor. Built from the prelude with no environment
/// and nothing installed, so it needs no credential, database or network, and lists each
/// connection whether or not it could be attached.
fn connection_descriptors(manifest: &Manifest, dir: &Path) -> Result<Vec<ConnectionDescriptor>> {
    let options = PreludeOptions {
        mode: PreludeMode::BestEffort,
        force_read_only: false,
        include_install: false,
        statically_linked: BTreeSet::new(),
        installed_extensions: None,
    };
    let prelude = connection_prelude(manifest, dir, &std::collections::HashMap::new(), &options)?;
    Ok(prelude.descriptors)
}

fn hook_reading(
    hook: &Step,
    manifest: &Manifest,
    dir: &Path,
    duckdb: Option<&Path>,
    connections: &ConnectionCatalog,
    warnings: &mut Vec<String>,
) -> Result<StepReading> {
    let (stage, stage_authored) = hook.resolved_stage();
    let (statements, reads, creates, changes) = if let Some(sql_path) = hook.sql.as_deref() {
        let full = crate::protocol_files::checked_sql_path(dir, sql_path)?;
        match std::fs::read_to_string(&full) {
            Ok(sql_content) => {
                // Lifecycle hooks run on the Protocol's own DuckDB database even when `engine:`
                // is a non-DuckDB runnable engine; on an unrunnable engine keep its dialect.
                let step_sql = if engine_is_runnable(&manifest.engine) {
                    crate::introspect::read_sql_with_connections(
                        &sql_content,
                        "duckdb",
                        duckdb,
                        connections,
                    )
                } else {
                    crate::introspect::read_sql_for_engine_with(
                        &sql_content,
                        &manifest.engine,
                        duckdb,
                    )
                };
                if let Some(reason) = &step_sql.unreadable {
                    return Err(Error::SqlReader(unreadable_refusal(
                        &hook.name, sql_path, reason,
                    )));
                }
                for unread in &step_sql.unread {
                    warnings.push(unread_warning(&hook.name, sql_path, unread));
                }
                let statements = build_statement_readings(hook, &step_sql);
                let merged = step_sql.merged();
                let lower_sorted = |names: &BTreeSet<String>| -> Vec<String> {
                    names
                        .iter()
                        .map(|name| name.to_lowercase())
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect()
                };
                (
                    statements,
                    lower_sorted(&merged.inputs),
                    lower_sorted(&merged.creates),
                    lower_sorted(&merged.changes),
                )
            }
            Err(e) => {
                warnings.push(format!(
                    "could not read {sql_path}: {e} \u{2014} treating as opaque hook"
                ));
                (Vec::new(), Vec::new(), Vec::new(), Vec::new())
            }
        }
    } else {
        (Vec::new(), Vec::new(), Vec::new(), Vec::new())
    };
    Ok(StepReading {
        name: hook.name.clone(),
        kind: StepKind::Hook,
        block: None,
        operator: None,
        statements,
        reads,
        creates,
        changes,
        sources: Vec::new(),
        depends_on: Declared::Absent,
        produces: Declared::Absent,
        connection: None,
        stage,
        stage_authored,
        group: hook.group.clone(),
        tags: hook.tags.clone(),
    })
}

fn build_step_reading(
    step: &Step,
    raw_step: Option<&serde_yaml::Value>,
    step_sql: Option<&StepSql>,
    step_assets: Option<&StepAssets>,
) -> StepReading {
    let kind = if step.is_block() {
        StepKind::Block
    } else if step.wait.is_some() {
        StepKind::Wait
    } else if step.sql.is_some() {
        StepKind::Sql
    } else if step.is_check() {
        StepKind::Check
    } else if step.is_measure() {
        StepKind::Measure
    } else if step.op.is_some() {
        StepKind::Op
    } else {
        StepKind::Command
    };

    let operator = step.op.as_deref().map(operator_ref);
    let (stage, stage_authored) = step.resolved_stage();
    let statements = step_sql
        .map(|sql| build_statement_readings(step, sql))
        .unwrap_or_default();

    let (reads, creates, changes) = match step_assets {
        Some(sa) => (
            sa.reads.iter().cloned().collect(),
            sa.creates.iter().cloned().collect(),
            sa.changes.iter().cloned().collect(),
        ),
        None => (Vec::new(), Vec::new(), Vec::new()),
    };

    let sources = step
        .op
        .as_deref()
        .map(|op_ref| crate::operator::remote_sources_for(op_ref, step.with.as_ref()))
        .unwrap_or_default();

    StepReading {
        name: step.name.clone(),
        kind,
        block: None,
        operator,
        statements,
        reads,
        creates,
        changes,
        sources,
        depends_on: declared_field(raw_step, "depends_on"),
        produces: declared_field(raw_step, "produces"),
        connection: None,
        stage,
        stage_authored,
        group: step.group.clone(),
        tags: step.tags.clone(),
    }
}

fn operator_ref(reference: &str) -> OperatorRef {
    let (raw_name, constraint) = match reference.split_once('@') {
        Some((n, c)) => (n.trim(), Some(c.trim())),
        None => (reference.trim(), None),
    };
    match crate::operator::resolve(reference) {
        Ok(op) => OperatorRef {
            name: op.name().to_string(),
            version: op.version().to_string(),
            known: true,
        },
        Err(_) => OperatorRef {
            name: raw_name.to_string(),
            version: constraint.unwrap_or_default().to_string(),
            known: false,
        },
    }
}

fn build_statement_readings(step: &Step, step_sql: &StepSql) -> Vec<StatementReading> {
    let file = step.sql_file().unwrap_or_default();
    let filter_reserved = step.is_check() || step.is_measure();
    build_statement_readings_for(step_sql, filter_reserved, |entry| {
        unread_warning(&step.name, file, entry)
    })
}

fn build_statement_readings_for(
    step_sql: &StepSql,
    filter_reserved: bool,
    format_unread: impl Fn(&UnreadStatement) -> String,
) -> Vec<StatementReading> {
    step_sql
        .statements
        .iter()
        .enumerate()
        .map(|(i, assets)| {
            let index = i + 1;
            let line = step_sql.lines.get(i).copied().unwrap_or(1);
            let byte_range = step_sql.byte_ranges.get(i).copied().flatten();
            let read_by_kind = step_sql.read_by.get(i).copied().unwrap_or(ReadBy::Nothing);
            let unread = if read_by_kind == ReadBy::Nothing {
                let entry = step_sql
                    .unread
                    .iter()
                    .find(|u| u.statement == index)
                    .cloned()
                    .unwrap_or(UnreadStatement {
                        statement: index,
                        line,
                    });
                Some(format_unread(&entry))
            } else {
                None
            };
            let reads = assets
                .inputs
                .iter()
                .filter(|name| !(filter_reserved && crate::check::is_reserved_table(name)));
            let mut stmt_creates = through_tables(assets, &assets.creates, &assets.through_creates);
            for tables in assets.through_creates.values() {
                stmt_creates.extend(tables.iter().cloned());
            }
            let stmt_creates: Vec<String> = stmt_creates.into_iter().collect();
            let mut stmt_destroys =
                through_tables(assets, &assets.destroys, &assets.through_destroys);
            for tables in assets.through_destroys.values() {
                stmt_destroys.extend(tables.iter().cloned());
            }
            let stmt_destroys: Vec<String> = stmt_destroys.into_iter().collect();
            StatementReading {
                index,
                line,
                byte_range,
                form: assets.form,
                reads: through_tables(assets, reads, &assets.through_reads)
                    .into_iter()
                    .collect(),
                creates: stmt_creates,
                changes: through_tables(assets, &assets.changes, &assets.through_changes)
                    .into_iter()
                    .collect(),
                destroys: stmt_destroys,
                internal: assets.internal.iter().cloned().collect(),
                file_destination: assets.file_destination.clone(),
                dynamic_table_calls: assets.dynamic_table_calls,
                read_by: read_by_kind.as_str().to_string(),
                unread,
            }
        })
        .collect()
}

/// `names` with each local connection's database file replaced by the tables this
/// statement touched for that verb (`local_crm.customers`), so a statement keeps its
/// per-verb table-level reading while the graph tracks the file.
fn through_tables<'a>(
    assets: &'a crate::introspect::SqlAssets,
    names: impl IntoIterator<Item = &'a String>,
    verb_through: &'a BTreeMap<String, BTreeSet<String>>,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for name in names {
        if assets.through_connections.contains_key(name) {
            if let Some(tables) = verb_through.get(name) {
                out.extend(tables.iter().cloned());
            }
        } else {
            out.insert(name.clone());
        }
    }
    out
}

fn declared_field(raw_step: Option<&serde_yaml::Value>, key: &str) -> Declared {
    let Some(mapping) = raw_step.and_then(serde_yaml::Value::as_mapping) else {
        return Declared::Absent;
    };
    let Some(value) = mapping.get(serde_yaml::Value::String(key.to_string())) else {
        return Declared::Absent;
    };
    match value {
        serde_yaml::Value::Null => Declared::Absent,
        serde_yaml::Value::Sequence(items) if items.is_empty() => Declared::Empty,
        serde_yaml::Value::Sequence(items) => Declared::Names(
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect(),
        ),
        _ => Declared::Absent,
    }
}

fn build_asset_readings(manifest: &Manifest, graph: &AssetGraph) -> Vec<AssetReading> {
    let mut created_by: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut changed_by: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut consumed_by: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut universe: BTreeSet<String> = BTreeSet::new();

    for step in manifest.in_run_order() {
        let Some(sa) = graph.steps.get(&step.name) else {
            continue;
        };
        for name in &sa.creates {
            universe.insert(name.clone());
            created_by
                .entry(name.clone())
                .or_default()
                .push(step.name.clone());
        }
        for name in &sa.changes {
            universe.insert(name.clone());
            changed_by
                .entry(name.clone())
                .or_default()
                .push(step.name.clone());
        }
        for name in &sa.reads {
            universe.insert(name.clone());
            consumed_by
                .entry(name.clone())
                .or_default()
                .push(step.name.clone());
        }
    }

    universe
        .into_iter()
        .map(|name| {
            let creators = created_by.remove(&name).unwrap_or_default();
            let changers = changed_by.remove(&name).unwrap_or_default();
            let readers = consumed_by.remove(&name).unwrap_or_default();

            let asset_kind = creators
                .iter()
                .chain(&changers)
                .chain(&readers)
                .find_map(|step_name| {
                    graph
                        .steps
                        .get(step_name)
                        .and_then(|sa| sa.declared_kind.get(&name))
                        .copied()
                })
                .unwrap_or_else(|| default_kind_for_declared_name(&name));

            let kind = match asset_kind {
                AssetKind::File | AssetKind::Directory | AssetKind::Remote => asset_kind.as_str(),
                // The files a list's step writes, one for each item, under the pattern
                // over every item.
                AssetKind::Pattern if creators.iter().any(|step| manifest.in_a_list(step)) => {
                    AssetKind::File.as_str()
                }
                AssetKind::Pattern | AssetKind::Table => {
                    if creators.is_empty() && changers.is_empty() {
                        "source"
                    } else {
                        AssetKind::Table.as_str()
                    }
                }
            };

            // Mirror `AssetGraph::validate_no_case_collisions`: producer spelling is
            // authoritative on disk even when a downstream reader spells the name in a
            // different case; fall back to readers only for external sources with no producer.
            let mut spellings = BTreeSet::new();
            for step_name in creators.iter().chain(&changers) {
                if let Some(raws) = graph
                    .steps
                    .get(step_name)
                    .and_then(|sa| sa.declared_case.get(&name))
                {
                    spellings.extend(raws.iter().cloned());
                }
            }
            if spellings.is_empty() {
                for step_name in &readers {
                    if let Some(raws) = graph
                        .steps
                        .get(step_name)
                        .and_then(|sa| sa.declared_case.get(&name))
                    {
                        spellings.extend(raws.iter().cloned());
                    }
                }
            }
            let as_written = if spellings.len() == 1 {
                spellings.into_iter().next().filter(|raw| raw != &name)
            } else {
                None
            };

            AssetReading {
                name,
                as_written,
                kind: kind.to_string(),
                created_by: creators,
                changed_by: changers,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;
    use crate::connection::ConnectionType;
    use crate::duckdb_lineage::{self, Form, Relation, Statement, TableName};
    use crate::introspect::test_reading;

    fn write(dir: &Path, yaml: &str, files: &[(&str, &str)]) {
        std::fs::write(dir.join(MANIFEST_FILENAME), yaml).unwrap();
        for (path, content) in files {
            let full = dir.join(path);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(full, content).unwrap();
        }
    }

    /// DuckDB's reading of a query reading `table`, as a DuckDB 2 would give it.
    fn duckdb_reads(sql: &str, table: &str) -> duckdb_lineage::StepReading {
        duckdb_lineage::StepReading {
            duckdb_version: "v2.0.1".to_string(),
            statements: vec![Statement {
                text: sql.trim().trim_end_matches(';').to_string(),
                line: 1,
                byte_range: Some((0, sql.trim_end().len())),
                form: Form::Query,
                reads: vec![Relation::Table(TableName {
                    catalog: None,
                    schema: None,
                    name: table.to_string(),
                })],
                produces: Vec::new(),
                destroys: Vec::new(),
                calls: Vec::new(),
                with: Vec::new(),
                options: Vec::new(),
                explained: false,
                prepared: false,
                is_create: false,
                or_replace: false,
                session_only: true,
                writes_file: false,
                file_destination: None,
                export_database: None,
            }],
        }
    }

    // `arc protocol read` lists the Protocol's connections and the one each step runs
    // on, without credentials. On a runnable engine a check is DuckDB SQL, read by DuckDB
    // as `arc run` runs it; a step on a connection is read in that connection's dialect.
    #[test]
    fn read_protocol_exposes_connections_and_runnable_check_dialect_parity() {
        let dir = tempfile::tempdir().unwrap();
        let check = "SELECT * FROM recent WHERE id IS NULL;\n";
        write(
            dir.path(),
            "name: shop\nengine: postgres\nconnections:\n  app_db:\n    type: postgres\n    \
             host: db.example.com\n    credentials:\n      password: PG_PASSWORD\n\
             steps:\n  \
             - name: recent\n    sql: recent.sql\n    connection: app_db\n  \
             - name: c\n    check: c.sql\n    risk: an order has no id\n  \
             - name: m\n    measure: m.sql\n    connection: app_db\n",
            &[
                (
                    "recent.sql",
                    "SELECT DISTINCT ON (id) id, placed::date FROM orders;\n",
                ),
                ("c.sql", check),
                ("m.sql", "SELECT count(*) AS n FROM public.orders;\n"),
            ],
        );
        let asked = Rc::new(RefCell::new(Vec::new()));
        let seen = asked.clone();
        let reading = test_reading::with(
            move |sql| {
                seen.borrow_mut().push(sql.to_string());
                Ok(duckdb_reads(sql, "recent"))
            },
            || read_protocol(dir.path(), &ReadOptions::default()),
        )
        .unwrap();

        assert_eq!(asked.borrow().as_slice(), [check.to_string()]);
        assert_eq!(reading.connections.len(), 1);
        let app_db = &reading.connections[0];
        assert_eq!(app_db.name, "app_db");
        assert_eq!(app_db.r#type, ConnectionType::Postgres);
        assert_eq!(app_db.host.as_deref(), Some("db.example.com"));
        assert!(app_db.read_only);

        let step = |name: &str| reading.steps.iter().find(|s| s.name == name).unwrap();
        assert_eq!(step("recent").connection.as_deref(), Some("app_db"));
        assert_eq!(step("recent").reads, ["app_db.orders"]);
        assert_eq!(step("recent").creates, ["recent"]);
        assert_eq!(step("c").connection, None);
        assert_eq!(step("c").reads, ["recent"]);
        assert_eq!(step("c").statements[0].read_by, "duckdb");
        assert_eq!(step("m").connection.as_deref(), Some("app_db"));
        assert_eq!(step("m").reads, ["app_db.public.orders"]);
    }

    // On an engine arc cannot run, every step keeps that engine's dialect and DuckDB is not
    // asked, as before arc ran other engines.
    #[test]
    fn an_unrunnable_engines_check_keeps_its_dialect() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "name: shop\nengine: custom\nsteps:\n  \
             - name: load\n    sql: load.sql\n  \
             - name: c\n    check: c.sql\n    risk: an order has no id\n",
            &[
                ("load.sql", "CREATE TABLE recent AS SELECT * FROM orders;\n"),
                ("c.sql", "SELECT * FROM recent WHERE id IS NULL;\n"),
            ],
        );
        let reading = test_reading::with(
            |_| panic!("a step of an engine arc cannot run must not be read by DuckDB"),
            || read_protocol(dir.path(), &ReadOptions::default()),
        )
        .unwrap();
        assert!(reading.connections.is_empty());
        let check = reading.steps.iter().find(|s| s.name == "c").unwrap();
        assert_eq!(check.connection, None);
        assert_eq!(check.reads, ["recent"]);
        assert_eq!(check.statements[0].read_by, "sqlparser");
    }

    // A statement reading a table through a local database file's connection keeps the
    // table, while the step's reads, which the graph tracks, hold the file.
    #[test]
    fn a_statement_keeps_the_table_a_local_connection_reads() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "name: shop\nconnections:\n  local_crm:\n    type: sqlite\n    path: data/crm.sqlite\n\
             steps:\n  - name: load\n    sql: load.sql\n",
            &[(
                "load.sql",
                "CREATE TABLE customers AS SELECT * FROM local_crm.customers;\n",
            )],
        );
        let reading = read_protocol(dir.path(), &ReadOptions::default()).unwrap();
        let load = &reading.steps[0];
        assert_eq!(load.reads, ["data/crm.sqlite"]);
        assert_eq!(load.statements[0].reads, ["local_crm.customers"]);
        assert_eq!(
            reading.connections[0].path.as_deref(),
            Some("data/crm.sqlite")
        );
        let file = reading
            .assets
            .iter()
            .find(|a| a.name == "data/crm.sqlite")
            .unwrap();
        assert_eq!(file.kind, "file");
    }

    // A step on a connection holding SQL arc cannot send there is refused by name.
    #[test]
    fn read_protocol_refuses_a_passthrough_step_holding_a_write() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "name: shop\nconnections:\n  app_db:\n    type: postgres\n\
             steps:\n  - name: wipe\n    sql: wipe.sql\n    connection: app_db\n",
            &[("wipe.sql", "DELETE FROM orders;\n")],
        );
        let refused = read_protocol(dir.path(), &ReadOptions::default())
            .unwrap_err()
            .to_string();
        assert!(refused.starts_with("step 'wipe':"), "{refused}");
    }

    #[test]
    fn read_protocol_refuses_sql_writes_into_declared_inputs() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "name: shop\ninputs:\n  parts:\n    path: build/parts/\n    kind: directory\n\
             steps:\n  - name: overwrite\n    sql: overwrite.sql\n",
            &[(
                "overwrite.sql",
                "COPY (SELECT 1 AS x) TO 'build/parts/summary.csv';\n",
            )],
        );
        let refused = read_protocol(dir.path(), &ReadOptions::default())
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("overwrite")
                && refused.contains("build/parts/summary.csv")
                && refused.contains("inputs.parts"),
            "{refused}"
        );

        let hook_dir = tempfile::tempdir().unwrap();
        write(
            hook_dir.path(),
            "\
name: shop_hook
inputs:
  parts:
    path: build/parts/
    kind: directory
hooks:
  on_success:
    name: hook_write
    sql: hook_write.sql
steps:
  - name: ok
    command: echo ok
",
            &[(
                "hook_write.sql",
                "COPY (SELECT 1 AS x) TO 'build/parts/summary.csv';\n",
            )],
        );
        let refused = read_protocol(hook_dir.path(), &ReadOptions::default())
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("on_success")
                && refused.contains("hook_write")
                && refused.contains("build/parts/summary.csv")
                && refused.contains("inputs.parts"),
            "{refused}"
        );
    }

    #[test]
    fn read_protocol_spec_returns_raw_yaml_and_parsed_spec() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "\
# leading comment preserved
name: shop
params:
  month:
    default: \"2026-01\"
steps:
  - name: load
    description: Load raw sales
    sql: models/load.sql
";
        write(
            dir.path(),
            yaml,
            &[("models/load.sql", "CREATE TABLE load AS SELECT 1 AS id;\n")],
        );
        let spec = read_protocol_spec(dir.path(), false).unwrap();
        assert_eq!(spec.path, "arcform.yaml");
        assert_eq!(spec.yaml, yaml);
        assert!(spec.error.is_none());
        assert!(spec.models.is_none());
        assert!(spec.model_errors.is_empty());
        let parsed = spec.spec.expect("valid manifest parses");
        assert_eq!(parsed["name"], "shop");
        assert_eq!(parsed["steps"][0]["name"], "load");
        assert_eq!(parsed["steps"][0]["description"], "Load raw sales");
    }

    #[test]
    fn read_protocol_spec_includes_models_and_reports_missing_models() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "\
name: shop
hooks:
  on_init:
    name: init_sql
    sql: hooks/init.sql
steps:
  - name: load
    sql: models/load.sql
  - name: check_ok
    check: checks/ok.sql
    risk: bad data
  - name: missing_step
    sql: models/missing.sql
";
        write(
            dir.path(),
            yaml,
            &[
                ("hooks/init.sql", "SELECT 1;\n"),
                ("models/load.sql", "CREATE TABLE load AS SELECT 1 AS id;\n"),
                ("checks/ok.sql", "SELECT * FROM load WHERE id IS NULL;\n"),
            ],
        );
        let spec = read_protocol_spec(dir.path(), true).unwrap();
        let models = spec.models.expect("models requested");
        assert_eq!(
            models.get("hooks/init.sql").map(String::as_str),
            Some("SELECT 1;\n")
        );
        assert_eq!(
            models.get("models/load.sql").map(String::as_str),
            Some("CREATE TABLE load AS SELECT 1 AS id;\n")
        );
        assert_eq!(
            models.get("checks/ok.sql").map(String::as_str),
            Some("SELECT * FROM load WHERE id IS NULL;\n")
        );
        assert!(spec.model_errors.contains_key("models/missing.sql"));
    }

    #[test]
    fn read_protocol_spec_returns_yaml_and_error_when_manifest_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let bad_yaml = "name: shop\nsteps:\n  - name: a\n    sql: models/a.sql\n  - name: a\n    sql: models/b.sql\n";
        write(dir.path(), bad_yaml, &[]);
        let spec = read_protocol_spec(dir.path(), true).unwrap();
        assert_eq!(spec.yaml, bad_yaml);
        assert!(spec.spec.is_none());
        assert!(spec.models.is_none());
        let err = spec.error.expect("invalid manifest records error");
        assert!(err.contains("duplicate step name"), "{err}");
    }

    #[test]
    fn read_protocol_spec_refuses_missing_manifest_and_escaping_paths() {
        let empty = tempfile::tempdir().unwrap();
        assert!(matches!(
            read_protocol_spec(empty.path(), false),
            Err(Error::ManifestNotFound)
        ));

        let escape_dir = tempfile::tempdir().unwrap();
        write(
            escape_dir.path(),
            "name: shop\nsteps:\n  - name: bad\n    sql: ../outside.sql\n",
            &[],
        );
        let err = read_protocol_spec(escape_dir.path(), true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("outside"), "{err}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = tempfile::tempdir().unwrap();
            let secret = outside.path().join("outside.yaml");
            std::fs::write(&secret, "name: secret\nsteps: []\n").unwrap();
            let link_dir = tempfile::tempdir().unwrap();
            symlink(&secret, link_dir.path().join("arcform.yaml")).unwrap();
            let err = read_protocol_spec(link_dir.path(), false)
                .unwrap_err()
                .to_string();
            assert!(err.contains("outside"), "{err}");

            let model_outside = outside.path().join("outside.sql");
            std::fs::write(&model_outside, "SELECT 1;\n").unwrap();
            let model_link_dir = tempfile::tempdir().unwrap();
            write(
                model_link_dir.path(),
                "name: shop\nsteps:\n  - name: leak\n    sql: models/leak.sql\n",
                &[],
            );
            std::fs::create_dir_all(model_link_dir.path().join("models")).unwrap();
            symlink(
                &model_outside,
                model_link_dir.path().join("models/leak.sql"),
            )
            .unwrap();
            let err = read_protocol_spec(model_link_dir.path(), true)
                .unwrap_err()
                .to_string();
            assert!(err.contains("outside"), "{err}");
        }
    }

    #[test]
    fn read_protocol_refuses_list_sql_rules_and_unquoted_placeholders() {
        let yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: s
        sql: s.sql
"#;
        for (label, sql, expected_substr) in [
            (
                "qualified_write",
                "CREATE TABLE main.x AS SELECT 1 AS v;",
                "main.x",
            ),
            (
                "search_path_escape",
                "SET search_path = 'main';\nCREATE TABLE x AS SELECT 1 AS v;",
                "search_path",
            ),
            (
                "unquoted_placeholder",
                "CREATE TABLE x AS SELECT {{ticker}} AS k;",
                "inside a quoted string",
            ),
            (
                "unresolved_copy_target",
                "COPY (SELECT 1) TO PROGRAM 'cat';",
                "computed file path",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            write(dir.path(), yaml, &[("s.sql", sql)]);
            let err = read_protocol(dir.path(), &ReadOptions::default())
                .expect_err(&format!("case '{label}' should be refused"))
                .to_string();
            assert!(
                err.contains(expected_substr),
                "case '{label}' expected '{expected_substr}', got: {err}"
            );
        }

        // Plan-only `EXPLAIN PREPARE` does not execute DDL and is accepted, while
        // `EXPLAIN ANALYZE PREPARE` with table DDL is refused.
        let explain_prepare_ok_dir = tempfile::tempdir().unwrap();
        write(
            explain_prepare_ok_dir.path(),
            yaml,
            &[("s.sql", "EXPLAIN PREPARE p AS DROP TABLE prices;")],
        );
        read_protocol(explain_prepare_ok_dir.path(), &ReadOptions::default())
            .expect("plan-only EXPLAIN PREPARE must not be refused as prepared table DDL");
        let explain_analyze_prepare_dir = tempfile::tempdir().unwrap();
        write(
            explain_analyze_prepare_dir.path(),
            yaml,
            &[("s.sql", "EXPLAIN ANALYZE PREPARE p AS DROP TABLE prices;")],
        );
        let err = read_protocol(explain_analyze_prepare_dir.path(), &ReadOptions::default())
            .expect_err("EXPLAIN ANALYZE PREPARE with table DDL must be refused")
            .to_string();
        assert!(err.contains("uses PREPARE with table DDL"), "{err}");

        // Rename lifetime rules: persistent rename stays live in step 2; temp rename stays
        // live within the same step but expires before step 2.
        let two_step_yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: s1
        sql: s1.sql
      - name: s2
        sql: s2.sql
"#;
        let persistent_rename_dir = tempfile::tempdir().unwrap();
        write(
            persistent_rename_dir.path(),
            two_step_yaml,
            &[
                (
                    "s1.sql",
                    "CREATE TABLE a AS SELECT 1 AS v;\nALTER TABLE a RENAME TO b;",
                ),
                ("s2.sql", "DELETE FROM b;"),
            ],
        );
        read_protocol(persistent_rename_dir.path(), &ReadOptions::default())
            .expect("persistent renamed table must stay live in step 2");

        let temp_rename_same_step_dir = tempfile::tempdir().unwrap();
        write(
            temp_rename_same_step_dir.path(),
            yaml,
            &[(
                "s.sql",
                "CREATE TEMP TABLE a AS SELECT 1 AS v;\nALTER TABLE a RENAME TO b;\nDELETE FROM b;",
            )],
        );
        read_protocol(temp_rename_same_step_dir.path(), &ReadOptions::default())
            .expect("temp renamed table must stay live within the same step");

        let temp_rename_next_step_dir = tempfile::tempdir().unwrap();
        write(
            temp_rename_next_step_dir.path(),
            two_step_yaml,
            &[
                (
                    "s1.sql",
                    "CREATE TEMP TABLE a AS SELECT 1 AS v;\nALTER TABLE a RENAME TO b;",
                ),
                ("s2.sql", "DELETE FROM b;"),
            ],
        );
        let err = read_protocol(temp_rename_next_step_dir.path(), &ReadOptions::default())
            .expect_err("temp renamed table must expire before step 2")
            .to_string();
        assert!(err.contains("changes 'b'"), "{err}");

        let scratch_rename_dir = tempfile::tempdir().unwrap();
        write(
            scratch_rename_dir.path(),
            yaml,
            &[(
                "s.sql",
                "ALTER TABLE IF EXISTS __arc_missing RENAME TO prices;\nDELETE FROM prices;",
            )],
        );
        let err = read_protocol(scratch_rename_dir.path(), &ReadOptions::default())
            .expect_err("renaming an uncreated __arc_* scratch table must be refused fail-closed")
            .to_string();
        assert!(err.contains("changes '__arc_missing'"), "{err}");

        // Created `__arc_*` scratch tables can be renamed (persistent or TEMP), while
        // dropping a scratch table retires it before any later rename.
        let scratch_created_rename_dir = tempfile::tempdir().unwrap();
        write(
            scratch_created_rename_dir.path(),
            two_step_yaml,
            &[
                (
                    "s1.sql",
                    "CREATE TABLE __arc_work AS SELECT 1 AS v;\nALTER TABLE __arc_work RENAME TO prices;",
                ),
                ("s2.sql", "DELETE FROM prices;"),
            ],
        );
        read_protocol(scratch_created_rename_dir.path(), &ReadOptions::default())
            .expect("persistent __arc_* table renamed to prices must stay live in step 2");

        let scratch_temp_rename_dir = tempfile::tempdir().unwrap();
        write(
            scratch_temp_rename_dir.path(),
            yaml,
            &[(
                "s.sql",
                "CREATE TEMP TABLE __arc_work AS SELECT 1 AS v;\nALTER TABLE __arc_work RENAME TO prices;\nDELETE FROM prices;",
            )],
        );
        read_protocol(scratch_temp_rename_dir.path(), &ReadOptions::default())
            .expect("TEMP __arc_* table renamed to prices must stay live within the same step");

        let scratch_temp_rename_next_step_dir = tempfile::tempdir().unwrap();
        write(
            scratch_temp_rename_next_step_dir.path(),
            two_step_yaml,
            &[
                (
                    "s1.sql",
                    "CREATE TEMP TABLE __arc_work AS SELECT 1 AS v;\nALTER TABLE __arc_work RENAME TO prices;",
                ),
                ("s2.sql", "DELETE FROM prices;"),
            ],
        );
        let err = read_protocol(
            scratch_temp_rename_next_step_dir.path(),
            &ReadOptions::default(),
        )
        .expect_err("TEMP __arc_* table renamed to prices must expire before step 2")
        .to_string();
        assert!(err.contains("changes 'prices'"), "{err}");

        let scratch_dropped_rename_dir = tempfile::tempdir().unwrap();
        write(
            scratch_dropped_rename_dir.path(),
            yaml,
            &[(
                "s.sql",
                "CREATE TABLE __arc_work AS SELECT 1 AS v;\nDROP TABLE __arc_work;\nALTER TABLE IF EXISTS __arc_work RENAME TO prices;",
            )],
        );
        let err = read_protocol(scratch_dropped_rename_dir.path(), &ReadOptions::default())
            .expect_err("renaming a dropped __arc_* scratch table must be refused")
            .to_string();
        assert!(err.contains("changes '__arc_work'"), "{err}");

        // Multi-table DROP retires `__arc_*` scratch tables too, and quoted identifiers
        // with dots (`"main.prices"`) or doubled quotes (`"a""b"`) are matched literally.
        let multi_drop_scratch_dir = tempfile::tempdir().unwrap();
        write(
            multi_drop_scratch_dir.path(),
            yaml,
            &[(
                "s.sql",
                "CREATE TABLE a AS SELECT 1 AS v;\n\
                 CREATE TABLE __arc_work AS SELECT 1 AS v;\n\
                 DROP TABLE a, __arc_work;\n\
                 ALTER TABLE IF EXISTS __arc_work RENAME TO prices;\n\
                 DELETE FROM prices;",
            )],
        );
        let err = read_protocol(multi_drop_scratch_dir.path(), &ReadOptions::default())
            .expect_err("multi-table DROP must retire __arc_work before rename")
            .to_string();
        assert!(err.contains("changes '__arc_work'"), "{err}");

        let dotted_ident_dir = tempfile::tempdir().unwrap();
        write(
            dotted_ident_dir.path(),
            yaml,
            &[(
                "s.sql",
                "CREATE TABLE \"main.prices\" AS SELECT 1 AS v;\nDELETE FROM prices;",
            )],
        );
        let err = read_protocol(dotted_ident_dir.path(), &ReadOptions::default())
            .expect_err("quoted \"main.prices\" must not make unqualified prices live")
            .to_string();
        assert!(err.contains("changes 'prices'"), "{err}");

        let escaped_quote_rename_dir = tempfile::tempdir().unwrap();
        write(
            escaped_quote_rename_dir.path(),
            yaml,
            &[(
                "s.sql",
                "CREATE TABLE \"a\"\"b\" AS SELECT 1 AS v;\n\
                 ALTER TABLE \"a\"\"b\" RENAME TO c;\n\
                 DELETE FROM c;",
            )],
        );
        read_protocol(escaped_quote_rename_dir.path(), &ReadOptions::default())
            .expect("escaped double-quote table rename must match its created name");

        let read_before_make_dir = tempfile::tempdir().unwrap();
        write(
            read_before_make_dir.path(),
            two_step_yaml,
            &[
                ("s1.sql", "CREATE TABLE early AS SELECT * FROM later_t;"),
                ("s2.sql", "CREATE TABLE later_t AS SELECT 1 AS v;"),
            ],
        );
        let err = read_protocol(read_before_make_dir.path(), &ReadOptions::default())
            .expect_err("reading a block table before creating it must be refused")
            .to_string();
        assert!(err.contains("reads 'later_t' before the item"), "{err}");

        // Outside SQL `"main.prices"` collides with list `"main.prices"` (not plain `prices`),
        // while an outside operator's `main.prices` still collides with plain `prices`.
        let outside_and_list_yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: setup
    sql: setup.sql
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: s1
        sql: s1.sql
      - name: s2
        sql: s2.sql
"#;
        let dotted_collision_dir = tempfile::tempdir().unwrap();
        write(
            dotted_collision_dir.path(),
            r#"name: p
db: build/p.duckdb
steps:
  - name: setup
    sql: setup.sql
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: s
        sql: s.sql
"#,
            &[
                (
                    "setup.sql",
                    "CREATE TABLE \"main.prices\" AS SELECT 1 AS v;",
                ),
                ("s.sql", "CREATE TABLE \"main.prices\" AS SELECT 2 AS v;"),
            ],
        );
        let err = read_protocol(dotted_collision_dir.path(), &ReadOptions::default())
            .expect_err("outside and list SQL both creating \"main.prices\" must collide")
            .to_string();
        assert!(err.contains("which each item shares"), "{err}");

        let dotted_distinct_dir = tempfile::tempdir().unwrap();
        write(
            dotted_distinct_dir.path(),
            r#"name: p
db: build/p.duckdb
steps:
  - name: setup
    sql: setup.sql
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: s
        sql: s.sql
"#,
            &[
                (
                    "setup.sql",
                    "CREATE TABLE \"main.prices\" AS SELECT 1 AS v;",
                ),
                ("s.sql", "CREATE TABLE prices AS SELECT 2 AS v;"),
            ],
        );
        read_protocol(dotted_distinct_dir.path(), &ReadOptions::default())
            .expect("outside \"main.prices\" and list plain prices are distinct tables");

        // DuckDB `temp`-first precedence: shadowing `CREATE TEMP TABLE a` renamed to
        // `shared_out` renames only `temp.a`, so step 2's `DROP TABLE shared_out` must fail;
        // and `DROP TABLE a` drops only `temp.a`, leaving `_arcform_item.a` live in step 2.
        let shadow_rename_dir = tempfile::tempdir().unwrap();
        write(
            shadow_rename_dir.path(),
            outside_and_list_yaml,
            &[
                ("setup.sql", "CREATE TABLE shared_out AS SELECT 1 AS v;"),
                (
                    "s1.sql",
                    "CREATE TABLE a AS SELECT 1 AS v;\n\
                     CREATE TEMP TABLE a AS SELECT 2 AS v;\n\
                     ALTER TABLE a RENAME TO shared_out;",
                ),
                ("s2.sql", "DROP TABLE shared_out;"),
            ],
        );
        let err = read_protocol(shadow_rename_dir.path(), &ReadOptions::default())
            .expect_err("shadowing TEMP rename must not make shared_out live in step 2")
            .to_string();
        assert!(
            err.contains("writes 'shared_out', which each item shares"),
            "{err}"
        );

        let shadow_drop_keeps_persistent_dir = tempfile::tempdir().unwrap();
        write(
            shadow_drop_keeps_persistent_dir.path(),
            two_step_yaml,
            &[
                (
                    "s1.sql",
                    "CREATE TABLE a AS SELECT 1 AS v;\n\
                     CREATE TEMP TABLE a AS SELECT 2 AS v;\n\
                     DROP TABLE a;",
                ),
                ("s2.sql", "DELETE FROM a;"),
            ],
        );
        read_protocol(
            shadow_drop_keeps_persistent_dir.path(),
            &ReadOptions::default(),
        )
        .expect("unqualified DROP of shadowing TEMP table must leave persistent a live in step 2");

        let drop_persistent_retires_dir = tempfile::tempdir().unwrap();
        write(
            drop_persistent_retires_dir.path(),
            two_step_yaml,
            &[
                (
                    "s1.sql",
                    "CREATE TABLE a AS SELECT 1 AS v;\n\
                     CREATE TEMP TABLE a AS SELECT 2 AS v;\n\
                     DROP PERSISTENT TABLE a;",
                ),
                ("s2.sql", "DELETE FROM a;"),
            ],
        );
        let err = read_protocol(drop_persistent_retires_dir.path(), &ReadOptions::default())
            .expect_err("DROP PERSISTENT TABLE must retire persistent a before step 2")
            .to_string();
        assert!(err.contains("changes 'a'"), "{err}");

        let drop_temp_retires_dir = tempfile::tempdir().unwrap();
        write(
            drop_temp_retires_dir.path(),
            yaml,
            &[(
                "s.sql",
                "CREATE TEMP TABLE t AS SELECT 1 AS v;\nDROP TEMP TABLE t;\nDELETE FROM t;",
            )],
        );
        let err = read_protocol(drop_temp_retires_dir.path(), &ReadOptions::default())
            .expect_err("DROP TEMP TABLE must retire t in the same step")
            .to_string();
        assert!(err.contains("changes 't'"), "{err}");

        // Scoped DROP liveness checks:
        // - `CREATE TEMP TABLE shared_out; DROP PERSISTENT TABLE shared_out;` must be refused
        //   because `DROP PERSISTENT` skips `temp` and would drop `main.shared_out`.
        // - `CREATE TEMP TABLE local_only; DROP PERSISTENT TABLE local_only;` must be refused.
        // - `CREATE TABLE a; DROP TEMP TABLE a;` must be refused (`a` is not a temp table).
        // - `CREATE TEMP TABLE shared_out; DROP TABLE shared_out;` and
        //   `CREATE TEMP TABLE shared_out; DROP TEMP TABLE shared_out;` are allowed.
        // - `DROP TABLE IF EXISTS __arc_scratch;` is allowed (scratch tables are exempt).
        let drop_pers_escape_dir = tempfile::tempdir().unwrap();
        write(
            drop_pers_escape_dir.path(),
            outside_and_list_yaml,
            &[
                ("setup.sql", "CREATE TABLE shared_out AS SELECT 1 AS v;"),
                (
                    "s1.sql",
                    "CREATE TEMP TABLE shared_out AS SELECT 2 AS v;\n\
                     DROP PERSISTENT TABLE shared_out;",
                ),
                ("s2.sql", "CREATE TABLE out_t AS SELECT 1 AS v;"),
            ],
        );
        let err = read_protocol(drop_pers_escape_dir.path(), &ReadOptions::default())
            .expect_err("DROP PERSISTENT TABLE on a TEMP-shadowed outside table must be refused")
            .to_string();
        assert!(
            err.contains("writes 'shared_out', which each item shares"),
            "{err}"
        );

        let drop_pers_temp_only_dir = tempfile::tempdir().unwrap();
        write(
            drop_pers_temp_only_dir.path(),
            yaml,
            &[(
                "s.sql",
                "CREATE TEMP TABLE local_only AS SELECT 2 AS v;\nDROP PERSISTENT TABLE local_only;",
            )],
        );
        let err = read_protocol(drop_pers_temp_only_dir.path(), &ReadOptions::default())
            .expect_err("DROP PERSISTENT TABLE without a persistent item table must be refused")
            .to_string();
        assert!(err.contains("drops 'local_only'"), "{err}");

        let drop_temp_persistent_only_dir = tempfile::tempdir().unwrap();
        write(
            drop_temp_persistent_only_dir.path(),
            yaml,
            &[(
                "s.sql",
                "CREATE TABLE a AS SELECT 1 AS v;\nDROP TEMP TABLE a;",
            )],
        );
        let err = read_protocol(
            drop_temp_persistent_only_dir.path(),
            &ReadOptions::default(),
        )
        .expect_err("DROP TEMP TABLE without a temp table must be refused")
        .to_string();
        assert!(err.contains("drops 'a'"), "{err}");

        let drop_temp_shadow_ok_dir = tempfile::tempdir().unwrap();
        write(
            drop_temp_shadow_ok_dir.path(),
            outside_and_list_yaml,
            &[
                ("setup.sql", "CREATE TABLE shared_out AS SELECT 1 AS v;"),
                (
                    "s1.sql",
                    "CREATE TEMP TABLE shared_out AS SELECT 2 AS v;\n\
                     DROP TABLE shared_out;\n\
                     CREATE TEMP TABLE shared_out AS SELECT 3 AS v;\n\
                     DROP TEMP TABLE shared_out;\n\
                     DROP TABLE IF EXISTS __arc_scratch;",
                ),
                ("s2.sql", "CREATE TABLE out_t AS SELECT v FROM shared_out;"),
            ],
        );
        read_protocol(drop_temp_shadow_ok_dir.path(), &ReadOptions::default())
            .expect("dropping a TEMP-shadowed table via unqualified or TEMP DROP is allowed");

        // A TEMP-only table with no persistent outside producer stays in `block_sql_tables`
        // (even when an outside SQL step also runs `CREATE TEMP TABLE staging`) so a later
        // step reading the expired TEMP table is still refused (preventing stale reads from
        // last run's published table).
        let expired_temp_dir = tempfile::tempdir().unwrap();
        write(
            expired_temp_dir.path(),
            outside_and_list_yaml,
            &[
                ("setup.sql", "CREATE TEMP TABLE staging AS SELECT 0 AS v;"),
                ("s1.sql", "CREATE TEMP TABLE staging AS SELECT 1 AS v;"),
                ("s2.sql", "CREATE TABLE out_t AS SELECT v FROM staging;"),
            ],
        );
        let err = read_protocol(expired_temp_dir.path(), &ReadOptions::default())
            .expect_err("later step reading an expired TEMP-only table must be refused")
            .to_string();
        assert!(
            err.contains("reads 'staging' before the item has made it"),
            "{err}"
        );

        // Shadowing a persistent outside table produced by a non-SQL step (and used as
        // `for_each.table`) with a TEMP table in s1 still allows s2 to read it.
        let shadow_list_table_yaml = r#"name: p
steps:
  - name: seed_tickers
    command: "true"
    produces: [tickers]
  - name: items
    for_each: { table: tickers, key: ticker }
    steps:
      - name: s1
        sql: s1.sql
      - name: s2
        sql: s2.sql
"#;
        let shadow_list_table_dir = tempfile::tempdir().unwrap();
        write(
            shadow_list_table_dir.path(),
            shadow_list_table_yaml,
            &[
                (
                    "s1.sql",
                    "CREATE TEMP TABLE tickers AS SELECT 'X' AS ticker;",
                ),
                (
                    "s2.sql",
                    "CREATE TABLE out_t AS SELECT ticker FROM tickers;",
                ),
            ],
        );
        read_protocol(shadow_list_table_dir.path(), &ReadOptions::default())
            .expect("TEMP shadow of for_each.table must still allow s2 to read for_each.table");

        // An outside table produced by a two-step rename (`load.sql` + `rename.sql`) is
        // persistent, so shadowing it with TEMP in s1 still allows s2 to read it.
        let outside_rename_yaml = r#"name: p
steps:
  - name: load
    sql: load.sql
  - name: rename
    sql: rename.sql
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: s1
        sql: s1.sql
      - name: s2
        sql: s2.sql
"#;
        let outside_rename_dir = tempfile::tempdir().unwrap();
        write(
            outside_rename_dir.path(),
            outside_rename_yaml,
            &[
                ("load.sql", "CREATE TABLE raw AS SELECT 1 AS v;"),
                ("rename.sql", "ALTER TABLE raw RENAME TO tickers;"),
                ("s1.sql", "CREATE TEMP TABLE tickers AS SELECT 2 AS v;"),
                ("s2.sql", "CREATE TABLE out_t AS SELECT v FROM tickers;"),
            ],
        );
        read_protocol(outside_rename_dir.path(), &ReadOptions::default())
            .expect("two-step outside rename must remain persistent when shadowed by TEMP in s1");

        // DuckDB-less `read_protocol` callers still refuse unquoted placeholders via fallback.
        let no_duckdb_dir = tempfile::tempdir().unwrap();
        write(
            no_duckdb_dir.path(),
            yaml,
            &[("s.sql", "CREATE TABLE x AS SELECT {{ticker}} AS k;")],
        );
        let opts = ReadOptions {
            duckdb: Some(std::path::PathBuf::from("/nonexistent/duckdb-binary")),
        };
        let err = read_protocol(no_duckdb_dir.path(), &opts)
            .expect_err("unquoted placeholder must be refused even without DuckDB")
            .to_string();
        assert!(err.contains("inside a quoted string"), "{err}");
    }
}
