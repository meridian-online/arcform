//! Asset graph construction and dependency validation.
//!
//! Builds a graph of data assets from three sources:
//! 1. **Inferred** — sqlparser-rs parses SQL files to discover outputs/inputs
//! 2. **Declared** — command steps' `produces`/`depends_on` fields
//! 3. **Overrides** — the manifest's top-level `assets:` section
//!
//! The merged graph is validated against step declaration order before execution.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::asset_kind::{AssetKind, default_kind_for_declared_name};
use crate::connection::{
    ConnectionAssetTarget, ConnectionCatalog, ConnectionType, IMPLICIT_ENGINE_ALIAS,
    connection_catalog, databricks_write_refusal, engine_is_runnable, extract_passthrough_query,
    mongodb_sql_refusal, resolved_step_connection, snowflake_write_refusal,
};
use crate::error::{Error, Result};
use crate::introspect;
use crate::manifest::{Manifest, Step};

/// The assets associated with a single step.
#[derive(Debug, Clone, Default)]
pub struct StepAssets {
    /// Asset names this step produces (creates/writes/modifies) — lowercased. A
    /// DuckDB table identifier is case-insensitive, so two spellings of the same
    /// table have to land on one graph node; this is the identity every other
    /// consumer (propagation, `all_produced`, the printed graph) matches on.
    pub produces: BTreeSet<String>,
    /// Asset names this step creates (`CREATE ...`, `COPY ... TO`, operator/declared
    /// `produces:`), lowercased.
    pub(crate) creates: BTreeSet<String>,
    /// Asset names this step modifies (`INSERT`, `UPDATE`, `DELETE`, `MERGE`, `ALTER`,
    /// `COPY ... FROM`), lowercased.
    pub(crate) changes: BTreeSet<String>,
    /// Asset names this step reads data from (external dependencies) — lowercased,
    /// same reasoning as `produces`.
    pub reads: BTreeSet<String>,
    /// CTE names — step-internal assets visible in lineage but not cross-step dependencies.
    pub internal: BTreeSet<String>,
    /// Asset names this step destroys (DROP operations).
    pub destroys: BTreeSet<String>,
    /// Asset names whose earlier creators (`creates`) this step tracks without
    /// reading row data or producing the table (such as `CREATE [UNIQUE] INDEX`
    /// and a `manage-ddl` `drop_index` linked to a `target` table).
    pub(crate) tracks_creates: BTreeSet<String>,
    /// For every lowercased name in `produces` or `reads`, every RAW (case-preserved,
    /// exactly as declared) spelling that lowercased to it — almost always exactly
    /// one. More than one means two declarations collapsed onto the same graph node
    /// purely by case, which `AssetGraph::validate_no_case_collisions` refuses at
    /// load for BOTH `produces:` and `depends_on:`. That gate is what a manifest
    /// author sees; it does not make this field a singleton by construction — a
    /// caller reaching this map without having gone through `AssetGraph::build` plus
    /// that validation (or a future insertion site the gate does not yet cover) can
    /// still see 2+ entries here, so `produced_artifact_hash` treats that count, not
    /// this doc comment, as the source of truth and refuses to pick one by iteration
    /// order. This is what `produced_artifact_hash` reads bytes from — the lowercased
    /// name is graph identity, never a filesystem path; no amount of scanning a
    /// directory recovers a real file's case once this is thrown away, so it has to
    /// be carried, not reconstructed.
    pub declared_case: BTreeMap<String, BTreeSet<String>>,
    /// For every lowercased name in `produces` or `reads`, what it actually is —
    /// carried from wherever it was declared (SQL introspection already knows a
    /// `COPY … PARTITION_BY` target is a directory; an operator's typed config
    /// already knows `dest:` is a file; only `produces:`/`depends_on:`/`assets:`
    /// entries with no operator or parser to consult fall back to a guess). Never
    /// reconstructed later from the string or the filesystem — this is what
    /// `produced_artifact_hash` reads to decide HOW to hash a produced asset, not
    /// WHETHER to hash it at all.
    pub declared_kind: BTreeMap<String, AssetKind>,
    /// For a step whose query runs on a connection, the connection and each table the
    /// query names there, lowercased and as written without the connection's alias
    /// (`orders`, `public.orders`): what [`AssetGraph::validate_passthrough_refs`] checks.
    pub(crate) connection_reads: Option<(String, BTreeSet<String>)>,
    /// Whether this step reads the whole local Protocol database without naming
    /// individual tables (such as `EXPORT DATABASE 'dir'`), so it depends on earlier
    /// steps that can mutate the local database.
    pub(crate) reads_whole_database: bool,
    /// Whether this step can mutate the local Protocol database (tables, macros,
    /// indexes, types, sequences, schemas, `CALL`, unread SQL, or `command:` steps
    /// receiving `ARC_DB_PATH`).
    pub(crate) mutates_local_database: bool,
    /// Whether this step writes to a filesystem destination that could not be resolved
    /// to a literal path (for example `COPY t TO (getvariable('p'))` or
    /// `EXPORT DATABASE dir_var`).
    pub(crate) has_unresolved_file_write: bool,
    /// Qualified tables (`<alias>.<table>`, lowercased) read through each local
    /// file-backed connection database file (lowercased file path -> tables). Keeps
    /// table-level identity for conditional-block rules alongside the file-level `reads`.
    pub(crate) through_reads: BTreeMap<String, BTreeSet<String>>,
    /// Qualified tables (`<alias>.<table>`, lowercased) created, changed, or destroyed
    /// through a local file-backed connection.
    pub(crate) through_creates: BTreeSet<String>,
    /// Subset of `through_creates` whose contents this step replaces when it runs
    /// (`CREATE OR REPLACE`, `DROP` + `CREATE` in the same step or an earlier step, or
    /// `database_write` with `mode: replace`). Used for mutation staleness propagation so
    /// non-replacing creates (`CREATE TABLE IF NOT EXISTS`, `database_write` `mode: add_new`)
    /// do not force later mutators to repeat on unchanged re-runs.
    pub(crate) through_replaces: BTreeSet<String>,
    pub(crate) through_changes: BTreeSet<String>,
    pub(crate) through_destroys: BTreeSet<String>,
    /// Structured `(alias, schema, table)` keys (unquoted, lowercased) read through each
    /// local file-backed connection database file (lowercased file path -> keys), avoiding
    /// dot-splitting ambiguity for quoted identifiers with embedded dots or spaces.
    pub(crate) through_read_keys: BTreeMap<String, BTreeSet<(String, String, String)>>,
    /// Structured `(alias, schema, table)` keys (unquoted, lowercased) created, changed,
    /// or destroyed through a local file-backed connection.
    pub(crate) through_write_keys: BTreeSet<(String, String, String)>,
    /// Whether this check or measure step's parsed SQL reads arc's reserved `measures` or
    /// `measure_history` tables (which are left out of `reads` because no step makes them).
    pub(crate) reads_measures: bool,
    /// Whether this SQL step contains unread statements, unread table-valued functions, or
    /// dynamic SQL table calls (`query()`, `query_table()`, etc.), so its table-level reads
    /// and writes on local database files are not complete.
    pub(crate) has_opaque_sql: bool,
    /// SHA-256 digest of the `sql:` file read when this `StepAssets` was built, if any.
    /// Used at runtime to verify that a SQL file was not generated or rewritten mid-run
    /// before trusting the graph's table-disjointness keys for re-baselining.
    pub(crate) sql_file_digest: Option<[u8; 32]>,
    /// Raw local file, directory, or pattern literals read by a list step's SQL before
    /// `over_items` collapses `{{column}}` placeholders to `*`, normalized as declared
    /// paths and mapped to their exact `AssetKind` from SQL introspection.
    pub(crate) sql_read_templates: BTreeMap<String, AssetKind>,
    /// Raw local file, directory, or pattern literals written by a list step's SQL before
    /// `over_items` collapses `{{column}}` placeholders to `*`, normalized as declared
    /// paths and mapped to their exact `AssetKind` from SQL introspection.
    pub(crate) sql_write_templates: BTreeMap<String, AssetKind>,
}

impl StepAssets {
    /// Insert `raw` (a name exactly as declared — a SQL-introspected path, an
    /// operator's config value, an explicit `produces:`/`depends_on:` entry, or an
    /// `assets:` override) into `set`, lowercased for graph identity, while recording
    /// `raw` itself in `declared_case` under that same lowercased key and `kind` in
    /// `declared_kind` under the same key. The one path every insertion into
    /// `produces`/`reads` goes through, so the three can never drift apart.
    ///
    /// `declared_kind` keeps the FIRST kind recorded for a given lowered name within
    /// a step (`or_insert`, not overwrite): Phase 1 (SQL introspection) and Phase 1b
    /// (operator config) carry real, source-derived kind; Phase 2/3's declaration
    /// sites have no parser or operator to consult and fall back to a guess
    /// (`default_kind_for_declared_name`). Running phases in that fixed order means
    /// a later guess can never downgrade an earlier, better-informed answer for the
    /// same step.
    fn record(
        set: &mut BTreeSet<String>,
        declared_case: &mut BTreeMap<String, BTreeSet<String>>,
        declared_kind: &mut BTreeMap<String, AssetKind>,
        raw: &str,
        kind: AssetKind,
    ) {
        let lowered = raw.to_lowercase();
        declared_case
            .entry(lowered.clone())
            .or_default()
            .insert(raw.to_string());
        declared_kind.entry(lowered.clone()).or_insert(kind);
        set.insert(lowered);
    }

    /// `name`, one of this step's assets in lower case, as the step writes it: the name its
    /// file has on disk. Lower case when two spellings share it, or none is known.
    pub(crate) fn as_written<'a>(&'a self, name: &'a str) -> &'a str {
        match self.declared_case.get(name) {
            Some(raws) if raws.len() == 1 => raws.first().map_or(name, String::as_str),
            _ => name,
        }
    }

    fn record_output(&mut self, raw: &str, kind: AssetKind, is_change: bool) {
        let target = if is_change {
            &mut self.changes
        } else {
            &mut self.creates
        };
        Self::record(
            target,
            &mut self.declared_case,
            &mut self.declared_kind,
            raw,
            kind,
        );
        self.produces.insert(raw.to_lowercase());
    }

    pub(crate) fn record_created(&mut self, raw: &str, kind: AssetKind) {
        self.record_output(raw, kind, false);
    }

    fn record_changed(&mut self, raw: &str, kind: AssetKind) {
        self.record_output(raw, kind, true);
    }

    /// Whether this step only mutates (`changes`, not `creates`) an existing `File`
    /// asset named `asset`. Such a step does not create the file, so earlier steps may
    /// read the pre-write file (hashing it as an external input) while later steps
    /// depend on the writer.
    pub(crate) fn mutates_existing_file(&self, asset: &str) -> bool {
        self.produces.contains(asset)
            && !self.creates.contains(asset)
            && self.declared_kind.get(asset).copied() == Some(AssetKind::File)
    }
}

/// The list step that makes a per-item table pattern, and the block and table its list
/// is read from.
struct ListTableProducer {
    writer: String,
    read_table: Option<String>,
    block_name: String,
}

/// The asset graph together with the per-step SQL readings computed while building it.
pub(crate) struct BuiltAssetGraph {
    pub(crate) graph: AssetGraph,
    pub(crate) sql_steps: BTreeMap<String, introspect::StepSql>,
    pub(crate) condition_sqls: BTreeMap<String, introspect::StepSql>,
}

/// Read one step's SQL file, `sql`, the way the step runs.
///
/// - A step whose query runs on a connection (its own `connection:`, or a `sql:` step
///   under a runnable non-DuckDB `engine:`) is read by sqlparser-rs in that connection's
///   passthrough dialect, without DuckDB, and its tables are placed on the connection
///   (see [`introspect::read_sql_on_connection`]). A `sql:` step's result lands as the
///   table [`extract_passthrough_query`] finds, and SQL that is not one query it can send
///   is refused, naming the step.
/// - Any other step of a runnable Protocol is DuckDB SQL: read as DuckDB reads it, with
///   `connections` naming the tables on attached connections. A check or measure is
///   DuckDB SQL whatever the `engine:`, as it runs on the Protocol's own database.
/// - A Protocol whose `engine:` arc cannot run is read as it always was: in its engine's
///   dialect, without DuckDB, and without its connections.
pub(crate) fn read_step_sql(
    manifest: &Manifest,
    step: &Step,
    sql: &str,
    duckdb: Option<&Path>,
    connections: &ConnectionCatalog,
) -> Result<introspect::StepSql> {
    if !engine_is_runnable(&manifest.engine) {
        return Ok(introspect::read_sql_for_engine_with(
            sql,
            &manifest.engine,
            duckdb,
        ));
    }
    if let Some((alias, kind)) = resolved_step_connection(manifest, step) {
        if kind == ConnectionType::Mongodb {
            return Err(Error::ManifestValidation(format!(
                "step '{}': {}",
                step.name,
                mongodb_sql_refusal(alias)
            )));
        }
        let lands_as = match step.sql {
            Some(_) => Some(extract_passthrough_query(sql, &step.name, kind)?.target_table),
            None => None,
        };
        let target = connections
            .get(&alias.to_ascii_lowercase())
            .cloned()
            .unwrap_or(ConnectionAssetTarget::Remote);
        return Ok(introspect::read_sql_on_connection(
            sql,
            kind.passthrough_dialect(),
            alias,
            &target,
            lands_as.as_deref(),
        ));
    }
    let step_sql = introspect::read_sql_with_connections(sql, "duckdb", duckdb, connections);
    if let Some(alias) = named_mongodb_connection(manifest, sql, &step_sql) {
        return Err(Error::ManifestValidation(format!(
            "step '{}': {}",
            step.name,
            mongodb_sql_refusal(&alias)
        )));
    }
    if let Some(reason) = databricks_write_refusal(&manifest.connections, sql) {
        return Err(Error::ManifestValidation(format!(
            "step '{}': {reason}",
            step.name
        )));
    }
    if let Some(reason) = snowflake_write_refusal(&manifest.connections, &manifest.engine, sql) {
        return Err(Error::ManifestValidation(format!(
            "step '{}': {reason}",
            step.name
        )));
    }
    Ok(step_sql)
}

/// First declared MongoDB connection explicitly named in `sql` or its parsed `step_sql`,
/// if any. SQL cannot read a MongoDB connection; callers refuse pointing at `mongodb_read`.
fn named_mongodb_connection(
    manifest: &Manifest,
    sql: &str,
    step_sql: &introspect::StepSql,
) -> Option<String> {
    let mongo_names: BTreeSet<String> = manifest
        .connections
        .iter()
        .filter(|(_, conn)| conn.r#type == ConnectionType::Mongodb)
        .map(|(name, _)| name.to_ascii_lowercase())
        .collect();
    if mongo_names.is_empty() {
        return None;
    }
    let merged = step_sql.merged();
    for asset in merged
        .inputs
        .iter()
        .chain(&merged.outputs)
        .chain(&merged.destroys)
        .chain(&merged.tracks_creates)
    {
        if merged.kinds.get(asset) == Some(&AssetKind::Remote)
            && let Some((alias, _)) = asset.split_once('.')
            && mongo_names.contains(alias)
            && let Some((declared, _)) = manifest
                .connections
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(alias))
        {
            return Some(declared.clone());
        }
    }
    let needs = crate::connection::needed(
        sql,
        Some(step_sql),
        &mongo_names,
        &crate::connection::Definitions::default(),
    );
    crate::connection::mongodb_connections_named(manifest, &needs)
        .into_iter()
        .next()
}

/// The complete asset graph for a pipeline.
#[derive(Debug, Clone)]
pub struct AssetGraph {
    /// Per-step asset information, keyed by step name.
    pub steps: BTreeMap<String, StepAssets>,
    /// Declared order of steps in the manifest, used to propagate staleness
    /// from producers to later steps that change or destroy the same table.
    pub(crate) step_order: Vec<String>,
    /// Normalised lowercased paths of declared local SQLite and DuckDB database file
    /// connections (excluding DuckLake catalogues), for which in-place mutations
    /// (`changes` without `creates`) allow earlier readers and support post-write
    /// catalogue verification and re-baselining.
    pub(crate) in_place_db_files: BTreeSet<String>,
    /// Warnings generated during graph construction (e.g. parse failures).
    pub warnings: Vec<String>,
    /// Each SQL step a DuckDB 2 answered for with an answer arc could not read, which
    /// sqlparser-rs read instead: `arc run` refuses it, and any other command warns.
    pub unreadable: Vec<UnreadableStep>,
    /// Each step on a connection whose SQL is not one query arc can send there, with why
    /// (naming the step), in manifest order. Such a step is graphed as reading and
    /// producing nothing from its SQL, so every command that runs it refuses it first.
    pub passthrough_refusals: Vec<String>,
}

/// Per-file static eligibility details returned by [`AssetGraph::rebaseline_check`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileRebaselinePlan {
    /// Raw lowercased spellings in `earlier.reads` matching this file (used to look up
    /// `read\x1f<spelling>` in `recorded.before`).
    pub(crate) reader_spellings: BTreeSet<String>,
    /// Canonical `(schema, relation)` names read by `earlier` in this file (empty for a
    /// write-only earlier mutator).
    pub(crate) read_tables: BTreeSet<(String, String)>,
    /// Canonical `(schema, table)` names written by `writer` in this file.
    pub(crate) writer_tables: BTreeSet<(String, String)>,
}

/// A SQL step DuckDB's answer could not be read for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableStep {
    pub step: String,
    pub file: String,
    /// DuckDB's answer, and why it could not be read.
    pub reason: String,
}

impl UnreadableStep {
    /// The warning a command that reads the graph without running it prints.
    pub fn warning(&self) -> String {
        introspect::unreadable_warning(&self.step, &self.file, &self.reason)
    }

    /// The refusal `arc run` gives.
    pub fn refusal(&self) -> String {
        introspect::unreadable_refusal(&self.step, &self.file, &self.reason)
    }
}

/// SHA-256 digest of `bytes` matching [`StepAssets::sql_file_digest`].
pub(crate) fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Re-parse a list SQL or check step from its current on-disk SQL text at runtime, returning
/// both the fresh [`introspect::StepSql`] reading and a populated [`StepAssets`] (with
/// `sql_file_digest`, `sql_read_templates`, `sql_write_templates`, `creates`, `changes`,
/// `reads`, and `mutates_local_database`). Used when a SQL file was generated or modified
/// after [`AssetGraph::build`].
pub(crate) fn refresh_list_sql_step_assets(
    manifest: &Manifest,
    step: &Step,
    raw_sql: &str,
    duckdb: Option<&Path>,
    connections: &ConnectionCatalog,
) -> Result<(introspect::StepSql, StepAssets)> {
    let mut step_assets = StepAssets {
        sql_file_digest: Some(sha256_bytes(raw_sql.as_bytes())),
        ..StepAssets::default()
    };
    let step_sql = read_step_sql(manifest, step, raw_sql, duckdb, connections).map_err(|e| {
        Error::BlockFailed {
            step: step.name.clone(),
            reason: e.to_string(),
        }
    })?;
    if let Some(reason) = &step_sql.unreadable {
        return Err(Error::BlockFailed {
            step: step.name.clone(),
            reason: format!("step '{}': unreadable SQL: {reason}", step.name),
        });
    }
    let declared_input_kinds: HashMap<String, AssetKind> = manifest
        .inputs
        .values()
        .map(|spec| {
            let key = crate::manifest::normalize_declared_path(&spec.path).to_lowercase();
            let kind = match spec.kind {
                crate::manifest::InputKind::File => AssetKind::File,
                crate::manifest::InputKind::Directory => AssetKind::Directory,
            };
            (key, kind)
        })
        .collect();
    let resolve_read_kind = |raw: &str, base_kind: AssetKind| -> AssetKind {
        if base_kind == AssetKind::File {
            let key = crate::manifest::normalize_declared_path(raw).to_lowercase();
            declared_input_kinds.get(&key).copied().unwrap_or(base_kind)
        } else {
            base_kind
        }
    };
    let over_items = |raw: &str, kind: AssetKind| -> (String, AssetKind) {
        if crate::block::holds_item_value(raw) {
            let pattern = crate::block::as_pattern(raw, kind);
            match kind {
                AssetKind::File | AssetKind::Directory => (pattern, AssetKind::Pattern),
                other => (pattern, other),
            }
        } else {
            (raw.to_string(), kind)
        }
    };

    let is_network_remote = |p: &str| {
        matches!(
            crate::record::path_place(p),
            crate::record::PathPlace::Remote(_)
        )
    };
    let sql_assets = step_sql.merged();
    if let Some((alias, _)) = resolved_step_connection(manifest, step) {
        step_assets.connection_reads = Some((alias.to_string(), tables_on(alias, &sql_assets)));
    }
    for asset in &sql_assets.creates {
        let kind = sql_assets
            .kinds
            .get(asset)
            .copied()
            .unwrap_or(AssetKind::Table);
        if !is_network_remote(asset) {
            if matches!(
                kind,
                AssetKind::File | AssetKind::Directory | AssetKind::Pattern
            ) {
                step_assets
                    .sql_write_templates
                    .insert(crate::manifest::normalize_declared_path(asset), kind);
            } else if kind == AssetKind::Remote {
                step_assets
                    .sql_write_templates
                    .insert(asset.to_string(), AssetKind::File);
            }
        }
        let (asset, kind) = over_items(asset, kind);
        step_assets.record_created(&asset, kind);
    }
    for asset in &sql_assets.changes {
        let kind = sql_assets
            .kinds
            .get(asset)
            .copied()
            .unwrap_or(AssetKind::Table);
        if !is_network_remote(asset) {
            if matches!(
                kind,
                AssetKind::File | AssetKind::Directory | AssetKind::Pattern
            ) {
                step_assets
                    .sql_write_templates
                    .insert(crate::manifest::normalize_declared_path(asset), kind);
            } else if kind == AssetKind::Remote {
                step_assets
                    .sql_write_templates
                    .insert(asset.to_string(), AssetKind::File);
            }
        }
        let (asset, kind) = over_items(asset, kind);
        step_assets.record_changed(&asset, kind);
    }
    for asset in &sql_assets.inputs {
        if (step.is_check() || step.is_measure()) && crate::check::is_reserved_table(asset) {
            step_assets.reads_measures = true;
            continue;
        }
        let base_kind = sql_assets
            .kinds
            .get(asset)
            .copied()
            .unwrap_or(AssetKind::Table);
        let resolved_kind = resolve_read_kind(asset, base_kind);
        if !is_network_remote(asset) {
            if matches!(
                resolved_kind,
                AssetKind::File | AssetKind::Directory | AssetKind::Pattern
            ) {
                step_assets.sql_read_templates.insert(
                    crate::manifest::normalize_declared_path(asset),
                    resolved_kind,
                );
            } else if resolved_kind == AssetKind::Remote {
                step_assets
                    .sql_read_templates
                    .insert(asset.to_string(), AssetKind::File);
            }
        }
        let (asset, kind) = over_items(asset, resolved_kind);
        StepAssets::record(
            &mut step_assets.reads,
            &mut step_assets.declared_case,
            &mut step_assets.declared_kind,
            &asset,
            kind,
        );
    }
    for (file, tables) in &sql_assets.through_reads {
        if !is_network_remote(file) {
            step_assets
                .sql_read_templates
                .entry(crate::manifest::normalize_declared_path(file))
                .or_insert(AssetKind::File);
        }
        step_assets
            .through_reads
            .entry(file.to_lowercase())
            .or_default()
            .extend(tables.iter().cloned());
    }
    step_assets
        .through_creates
        .extend(sql_assets.through_creates.values().flatten().cloned());
    for stmt in &step_sql.statements {
        if stmt.form == crate::protocol_reading::StatementForm::CreateOrReplace {
            step_assets
                .through_replaces
                .extend(stmt.through_creates.values().flatten().cloned());
        }
    }
    step_assets
        .through_changes
        .extend(sql_assets.through_changes.values().flatten().cloned());
    step_assets
        .through_destroys
        .extend(sql_assets.through_destroys.values().flatten().cloned());
    for (file, keys) in &sql_assets.through_read_keys {
        step_assets
            .through_read_keys
            .entry(file.to_lowercase())
            .or_default()
            .extend(keys.iter().cloned());
    }
    step_assets
        .through_write_keys
        .extend(sql_assets.through_write_keys.iter().cloned());
    step_assets.internal.extend(sql_assets.internal);
    step_assets.destroys.extend(sql_assets.destroys);
    step_assets.tracks_creates.extend(sql_assets.tracks_creates);
    step_assets.reads_whole_database |= sql_assets.reads_whole_database;
    step_assets.has_unresolved_file_write |= sql_assets.has_unresolved_file_write;
    step_assets.has_opaque_sql |= !step_sql.unread.is_empty()
        || !sql_assets.unread_table_functions.is_empty()
        || sql_assets.has_unread_table_functions
        || sql_assets.has_ambiguous_through_table
        || sql_assets.touches_session_or_catalog
        || sql_assets.has_unhandled_query_node
        || step_sql.statements.iter().any(|stmt| {
            stmt.dynamic_table_calls || stmt.form == crate::protocol_reading::StatementForm::Other
        });
    step_assets.mutates_local_database |= !step_sql.unread.is_empty()
        || step_sql.statements.iter().any(|stmt| {
            stmt.dynamic_table_calls
                || matches!(
                    stmt.form,
                    crate::protocol_reading::StatementForm::Create
                        | crate::protocol_reading::StatementForm::CreateOrReplace
                        | crate::protocol_reading::StatementForm::Mutate
                        | crate::protocol_reading::StatementForm::Other
                )
        });
    for p in &step.produces {
        let base_kind = default_kind_for_declared_name(p);
        let (asset, kind) = over_items(p, base_kind);
        step_assets.record_created(&asset, kind);
    }
    for d in &step.depends_on {
        let base_kind = resolve_read_kind(d, default_kind_for_declared_name(d));
        let (asset, kind) = over_items(d, base_kind);
        StepAssets::record(
            &mut step_assets.reads,
            &mut step_assets.declared_case,
            &mut step_assets.declared_kind,
            &asset,
            kind,
        );
    }
    Ok((step_sql, step_assets))
}

/// Read a query written in the Protocol itself, a block's `only_if` or a wait's `query`,
/// and record the tables it reads as `step_assets`' reads. It runs on the Protocol's own
/// database, as a check does. `setting` names it where a statement can't be read.
#[allow(clippy::too_many_arguments)]
fn read_inline_query(
    manifest: &Manifest,
    step: &Step,
    setting: &str,
    query: &str,
    duckdb: Option<&Path>,
    connections: &ConnectionCatalog,
    graph: &mut AssetGraph,
    step_assets: &mut StepAssets,
) -> introspect::StepSql {
    let reading = if engine_is_runnable(&manifest.engine) {
        introspect::read_sql_with_connections(query, "duckdb", duckdb, connections)
    } else {
        introspect::read_sql_for_engine_with(query, &manifest.engine, duckdb)
    };
    if engine_is_runnable(&manifest.engine)
        && let Some(alias) = named_mongodb_connection(manifest, query, &reading)
    {
        graph.passthrough_refusals.push(format!(
            "step '{}' ({setting}): {}",
            step.name,
            mongodb_sql_refusal(&alias)
        ));
    }
    if let Some(reason) = &reading.unreadable {
        graph.unreadable.push(UnreadableStep {
            step: step.name.clone(),
            file: setting.to_string(),
            reason: reason.clone(),
        });
    }
    for unread in &reading.unread {
        graph
            .warnings
            .push(introspect::unread_warning(&step.name, setting, unread));
    }
    let has_checks = manifest
        .leaves()
        .into_iter()
        .any(|s| s.is_check() || s.is_measure());
    let assets = reading.merged();
    for asset in &assets.inputs {
        if has_checks && crate::check::is_reserved_table(asset) {
            step_assets.reads_measures = true;
            continue;
        }
        let kind = assets.kinds.get(asset).copied().unwrap_or(AssetKind::Table);
        StepAssets::record(
            &mut step_assets.reads,
            &mut step_assets.declared_case,
            &mut step_assets.declared_kind,
            asset,
            kind,
        );
    }
    for (file, tables) in &assets.through_reads {
        step_assets
            .through_reads
            .entry(file.to_lowercase())
            .or_default()
            .extend(tables.iter().cloned());
    }
    for (file, keys) in &assets.through_read_keys {
        step_assets
            .through_read_keys
            .entry(file.to_lowercase())
            .or_default()
            .extend(keys.iter().cloned());
    }
    step_assets.has_opaque_sql |= assets.has_ambiguous_through_table
        || assets.touches_session_or_catalog
        || assets.has_unhandled_query_node;
    reading
}

/// The tables a query on connection `alias` names there, without the alias: the remote
/// tables it reads, or the tables it reads in a local connection's database file.
fn tables_on(alias: &str, assets: &introspect::SqlAssets) -> BTreeSet<String> {
    let prefix = format!("{}.", alias.to_lowercase());
    let remote = assets
        .inputs
        .iter()
        .filter(|name| assets.kinds.get(*name) == Some(&AssetKind::Remote));
    let local = assets.through_connections.values().flatten();
    remote
        .chain(local)
        .filter_map(|name| name.strip_prefix(&prefix).map(str::to_string))
        .collect()
}

impl AssetGraph {
    /// Return a clone of this graph with local file-backed connections discovered through
    /// connection planning added to each consumer step's `reads`.
    pub(crate) fn with_local_connection_reads(
        &self,
        manifest: &Manifest,
        step_needs: &HashMap<String, crate::connection::Needs>,
    ) -> Self {
        let mut graph = AssetGraph {
            steps: self.steps.clone(),
            step_order: self.step_order.clone(),
            in_place_db_files: self.in_place_db_files.clone(),
            warnings: self.warnings.clone(),
            unreadable: self.unreadable.clone(),
            passthrough_refusals: self.passthrough_refusals.clone(),
        };
        graph.record_local_connection_reads(manifest, step_needs);
        graph
    }

    /// Return a clone of this graph with connection reads for `step_name` updated to match
    /// its runtime `needs` (adding newly needed local database files and dropping stale
    /// connection reads from a rewritten SQL file unless explicitly declared in `depends_on:`).
    pub(crate) fn with_step_local_connection_reads(
        &self,
        manifest: &Manifest,
        step_name: &str,
        needs: &crate::connection::Needs,
    ) -> Self {
        let single = HashMap::from([(step_name.to_string(), needs.clone())]);
        let mut graph = self.with_local_connection_reads(manifest, &single);
        if let Some(step_assets) = graph.steps.get_mut(step_name) {
            let declared_depends: BTreeSet<String> = manifest
                .leaves()
                .into_iter()
                .find(|s| s.name == step_name)
                .into_iter()
                .flat_map(|s| s.depends_on.iter())
                .map(|d| crate::manifest::normalize_declared_path(d).to_lowercase())
                .collect();
            let mut used_local_files: BTreeSet<String> = BTreeSet::new();
            let mut unused = Vec::new();
            for (alias, target) in connection_catalog(manifest) {
                if needs.includes(&alias) {
                    if let ConnectionAssetTarget::LocalFile(path) = target {
                        used_local_files
                            .insert(crate::manifest::normalize_declared_path(&path).to_lowercase());
                    }
                } else {
                    unused.push((alias, target));
                }
            }
            step_assets.reads.retain(|name| {
                let norm_name = crate::manifest::normalize_declared_path(name).to_lowercase();
                declared_depends.contains(&norm_name)
                    || used_local_files.contains(&norm_name)
                    || !unused.iter().any(|(alias, target)| {
                        name.strip_prefix(alias.as_str())
                            .is_some_and(|rest| rest.starts_with('.') || rest.starts_with(':'))
                            || matches!(target, ConnectionAssetTarget::LocalFile(path)
                                if crate::manifest::normalize_declared_path(path).to_lowercase()
                                    == norm_name)
                    })
            });
        }
        graph
    }

    /// Add local file-backed connections discovered through connection planning (for example
    /// via a stored view or macro) to each step's `reads` so artifact hashing, upstream
    /// input tracking, and downstream staleness treat them identically to direct table reads.
    /// Steps that already produce the database file are skipped so write-only steps do not
    /// gain spurious read edges.
    pub(crate) fn record_local_connection_reads(
        &mut self,
        manifest: &Manifest,
        step_needs: &HashMap<String, crate::connection::Needs>,
    ) {
        let catalog = connection_catalog(manifest);
        let local_files: Vec<(&str, &str)> = catalog
            .iter()
            .filter_map(|(alias, target)| match target {
                ConnectionAssetTarget::LocalFile(path) => Some((alias.as_str(), path.as_str())),
                ConnectionAssetTarget::Remote => None,
            })
            .collect();
        if local_files.is_empty() {
            return;
        }
        for (step_name, needs) in step_needs {
            let Some(step_assets) = self.steps.get_mut(step_name) else {
                continue;
            };
            for &(alias, path) in &local_files {
                let writes_connection = step_assets.produces.contains(&path.to_lowercase())
                    || step_assets
                        .through_creates
                        .iter()
                        .chain(&step_assets.through_changes)
                        .chain(&step_assets.through_destroys)
                        .any(|t| t.split_once('.').is_some_and(|(a, _)| a == alias));
                if needs.includes(alias) && !writes_connection {
                    StepAssets::record(
                        &mut step_assets.reads,
                        &mut step_assets.declared_case,
                        &mut step_assets.declared_kind,
                        path,
                        AssetKind::File,
                    );
                }
            }
        }
    }

    /// Build the asset graph from a manifest.
    ///
    /// For each step:
    /// 1. If it's a SQL step, parse the SQL file to discover assets
    /// 2. If it has explicit produces/depends_on, add those
    /// 3. Apply any overrides from the top-level assets: section
    ///
    /// `manifest_dir` is the directory containing arcform.yaml, used to
    /// resolve relative SQL file paths.
    pub fn build(manifest: &Manifest, manifest_dir: &Path) -> Self {
        Self::build_with_sql(manifest, manifest_dir, None).graph
    }

    /// Build the asset graph and retain each SQL step's introspection reading, using
    /// `duckdb` when given instead of `ARC_DUCKDB_BIN`/PATH.
    pub(crate) fn build_with_sql(
        manifest: &Manifest,
        manifest_dir: &Path,
        duckdb: Option<&Path>,
    ) -> BuiltAssetGraph {
        let in_place_db_files: BTreeSet<String> = manifest
            .connections
            .values()
            .filter(|conn| {
                matches!(
                    conn.r#type,
                    crate::connection::ConnectionType::Duckdb
                        | crate::connection::ConnectionType::Sqlite
                )
            })
            .filter_map(|conn| {
                let path = conn.path.as_deref()?;
                conn.r#type
                    .is_local_file(Some(path))
                    .then(|| normalize_fs_key(path))
            })
            .collect();
        let mut graph = AssetGraph {
            steps: BTreeMap::new(),
            step_order: manifest
                .in_run_order()
                .iter()
                .map(|s| s.name.clone())
                .collect(),
            in_place_db_files,
            warnings: Vec::new(),
            unreadable: Vec::new(),
            passthrough_refusals: Vec::new(),
        };
        let mut sql_steps = BTreeMap::new();
        let mut condition_sqls = BTreeMap::new();
        let connections = connection_catalog(manifest);

        // Map declared top-level `inputs:` paths (normalised and lowercased) to their
        // declared `AssetKind` so external input directories without a trailing slash keep
        // `Directory` kind in `StepAssets::declared_kind`.
        let declared_input_kinds: HashMap<String, AssetKind> = manifest
            .inputs
            .values()
            .map(|spec| {
                let key = crate::manifest::normalize_declared_path(&spec.path).to_lowercase();
                let kind = match spec.kind {
                    crate::manifest::InputKind::File => AssetKind::File,
                    crate::manifest::InputKind::Directory => AssetKind::Directory,
                };
                (key, kind)
            })
            .collect();
        let resolve_read_kind = |raw: &str, base_kind: AssetKind| -> AssetKind {
            if base_kind == AssetKind::File {
                let key = crate::manifest::normalize_declared_path(raw).to_lowercase();
                declared_input_kinds.get(&key).copied().unwrap_or(base_kind)
            } else {
                base_kind
            }
        };

        // Each (step, table function) pair where a SQL step calls a function with
        // arguments arc does not read — warned about after Phase 3, once everything the
        // step declares is known.
        let mut unread_calls: Vec<(&str, String)> = Vec::new();

        // The files and per-item tables a list's steps write, each as the pattern over
        // every item, lowercased, paired with its producer metadata.
        let mut list_made: BTreeMap<String, (String, Option<String>, String)> = BTreeMap::new();
        let mut list_made_tables: BTreeMap<String, ListTableProducer> = BTreeMap::new();

        // Phase 1 & 2: Infer from SQL + merge declared fields. A block has a node of its
        // own, just before its steps', holding what its list and its condition read and
        // the items table a list makes; each step inside has a node holding what it reads
        // and makes, so each thing has one maker.
        for written in manifest.in_run_order() {
            let mut step_assets = StepAssets::default();

            if written.is_block() {
                if let Some(list) = &written.for_each {
                    // The list's table is read as a query on it is, so one on a
                    // connection is that connection's and not a table of the Protocol's.
                    if let Some(table) = &list.table {
                        match crate::block::list_table_query(table) {
                            Some(query) => {
                                read_inline_query(
                                    manifest,
                                    written,
                                    "for_each",
                                    &query,
                                    duckdb,
                                    &connections,
                                    &mut graph,
                                    &mut step_assets,
                                );
                            }
                            None => StepAssets::record(
                                &mut step_assets.reads,
                                &mut step_assets.declared_case,
                                &mut step_assets.declared_kind,
                                table,
                                AssetKind::Table,
                            ),
                        }
                    }
                    if let Some(file) = &list.file {
                        StepAssets::record(
                            &mut step_assets.reads,
                            &mut step_assets.declared_case,
                            &mut step_assets.declared_kind,
                            file,
                            resolve_read_kind(file, AssetKind::File),
                        );
                    }
                    step_assets.record_created(
                        &crate::block::items_table(&written.name),
                        AssetKind::Table,
                    );
                }
                if let Some(query) = &written.only_if {
                    let reading = read_inline_query(
                        manifest,
                        written,
                        "only_if",
                        query,
                        duckdb,
                        &connections,
                        &mut graph,
                        &mut step_assets,
                    );
                    condition_sqls.insert(written.name.clone(), reading);
                }
                graph.steps.insert(written.name.clone(), step_assets);
                continue;
            }
            if let Some(query) = written.wait.as_ref().and_then(|w| w.r#for.query.as_deref()) {
                read_inline_query(
                    manifest,
                    written,
                    "wait",
                    query,
                    duckdb,
                    &connections,
                    &mut graph,
                    &mut step_assets,
                );
            }

            // A list's step is read before its items are known: each `{{column}}` in its
            // settings is stood in for, and a name that holds one is the pattern over
            // every item, so a file the step writes links to whatever reads it.
            let in_list = manifest.in_a_list(&written.name);
            let stood = in_list
                .then(|| crate::block::stand_in(written).ok())
                .flatten();
            let step = stood.as_ref().unwrap_or(written);
            let over_items = |raw: &str, kind: AssetKind| -> (String, AssetKind) {
                if in_list && crate::block::holds_item_value(raw) {
                    let pattern = crate::block::as_pattern(raw, kind);
                    match kind {
                        AssetKind::File | AssetKind::Directory => (pattern, AssetKind::Pattern),
                        other => (pattern, other),
                    }
                } else {
                    (raw.to_string(), kind)
                }
            };

            // Phase 1: SQL introspection. Already case-preserved — a path embedded
            // in SQL text (e.g. `read_csv('build/ncen/2026q2/REGISTRANT.tsv')`) is
            // captured verbatim by the parser, never lowercased here, so its graph
            // node IS its real on-disk spelling; `record` still runs so
            // `declared_case` holds a uniform entry regardless of provenance.
            if let Some(sql_path) = step.sql_file() {
                let full_path = manifest_dir.join(sql_path);
                match std::fs::read_to_string(&full_path) {
                    Ok(sql_content) => 'read: {
                        step_assets.sql_file_digest =
                            Some(Sha256::digest(sql_content.as_bytes()).into());
                        let step_sql =
                            match read_step_sql(manifest, step, &sql_content, duckdb, &connections)
                            {
                                Ok(step_sql) => step_sql,
                                Err(refused) => {
                                    graph.passthrough_refusals.push(refused.to_string());
                                    break 'read;
                                }
                            };
                        if let Some(reason) = &step_sql.unreadable {
                            graph.unreadable.push(UnreadableStep {
                                step: step.name.clone(),
                                file: sql_path.to_string(),
                                reason: reason.clone(),
                            });
                        }
                        // A statement no reader could read reads nothing, and says so.
                        for unread in &step_sql.unread {
                            graph
                                .warnings
                                .push(introspect::unread_warning(&step.name, sql_path, unread));
                        }
                        let sql_assets = step_sql.merged();
                        if let Some((alias, _)) = resolved_step_connection(manifest, step) {
                            step_assets.connection_reads =
                                Some((alias.to_string(), tables_on(alias, &sql_assets)));
                        }
                        let is_network_remote = |p: &str| {
                            matches!(
                                crate::record::path_place(p),
                                crate::record::PathPlace::Remote(_)
                            )
                        };
                        for asset in &sql_assets.creates {
                            let kind = sql_assets
                                .kinds
                                .get(asset)
                                .copied()
                                .unwrap_or(AssetKind::Table);
                            if in_list && !is_network_remote(asset) {
                                if matches!(
                                    kind,
                                    AssetKind::File | AssetKind::Directory | AssetKind::Pattern
                                ) {
                                    step_assets.sql_write_templates.insert(
                                        crate::manifest::normalize_declared_path(asset),
                                        kind,
                                    );
                                } else if kind == AssetKind::Remote {
                                    step_assets
                                        .sql_write_templates
                                        .insert(asset.to_string(), AssetKind::File);
                                }
                            }
                            let (asset, kind) = over_items(asset, kind);
                            step_assets.record_created(&asset, kind);
                        }
                        for asset in &sql_assets.changes {
                            let kind = sql_assets
                                .kinds
                                .get(asset)
                                .copied()
                                .unwrap_or(AssetKind::Table);
                            if in_list && !is_network_remote(asset) {
                                if matches!(
                                    kind,
                                    AssetKind::File | AssetKind::Directory | AssetKind::Pattern
                                ) {
                                    step_assets.sql_write_templates.insert(
                                        crate::manifest::normalize_declared_path(asset),
                                        kind,
                                    );
                                } else if kind == AssetKind::Remote {
                                    step_assets
                                        .sql_write_templates
                                        .insert(asset.to_string(), AssetKind::File);
                                }
                            }
                            let (asset, kind) = over_items(asset, kind);
                            step_assets.record_changed(&asset, kind);
                        }
                        for asset in &sql_assets.inputs {
                            // The tables a run's checks and measures read of arc's own
                            // are not graph assets: a step cannot make them.
                            if (step.is_check() || step.is_measure())
                                && crate::check::is_reserved_table(asset)
                            {
                                step_assets.reads_measures = true;
                                continue;
                            }
                            let base_kind = sql_assets
                                .kinds
                                .get(asset)
                                .copied()
                                .unwrap_or(AssetKind::Table);
                            let resolved_kind = resolve_read_kind(asset, base_kind);
                            if in_list && !is_network_remote(asset) {
                                if matches!(
                                    resolved_kind,
                                    AssetKind::File | AssetKind::Directory | AssetKind::Pattern
                                ) {
                                    step_assets.sql_read_templates.insert(
                                        crate::manifest::normalize_declared_path(asset),
                                        resolved_kind,
                                    );
                                } else if resolved_kind == AssetKind::Remote {
                                    step_assets
                                        .sql_read_templates
                                        .insert(asset.to_string(), AssetKind::File);
                                }
                            }
                            let (asset, kind) = over_items(asset, resolved_kind);
                            StepAssets::record(
                                &mut step_assets.reads,
                                &mut step_assets.declared_case,
                                &mut step_assets.declared_kind,
                                &asset,
                                kind,
                            );
                        }
                        for (file, tables) in &sql_assets.through_reads {
                            if in_list && !is_network_remote(file) {
                                step_assets
                                    .sql_read_templates
                                    .entry(crate::manifest::normalize_declared_path(file))
                                    .or_insert(AssetKind::File);
                            }
                            step_assets
                                .through_reads
                                .entry(file.to_lowercase())
                                .or_default()
                                .extend(tables.iter().cloned());
                        }
                        step_assets
                            .through_creates
                            .extend(sql_assets.through_creates.values().flatten().cloned());
                        for stmt in &step_sql.statements {
                            if stmt.form == crate::protocol_reading::StatementForm::CreateOrReplace
                            {
                                step_assets
                                    .through_replaces
                                    .extend(stmt.through_creates.values().flatten().cloned());
                            }
                        }
                        step_assets
                            .through_changes
                            .extend(sql_assets.through_changes.values().flatten().cloned());
                        step_assets
                            .through_destroys
                            .extend(sql_assets.through_destroys.values().flatten().cloned());
                        for (file, keys) in &sql_assets.through_read_keys {
                            step_assets
                                .through_read_keys
                                .entry(file.to_lowercase())
                                .or_default()
                                .extend(keys.iter().cloned());
                        }
                        step_assets
                            .through_write_keys
                            .extend(sql_assets.through_write_keys.iter().cloned());
                        step_assets.internal.extend(sql_assets.internal);
                        step_assets.destroys.extend(sql_assets.destroys);
                        step_assets.tracks_creates.extend(sql_assets.tracks_creates);
                        step_assets.reads_whole_database |= sql_assets.reads_whole_database;
                        step_assets.has_unresolved_file_write |=
                            sql_assets.has_unresolved_file_write;
                        step_assets.has_opaque_sql |= !step_sql.unread.is_empty()
                            || !sql_assets.unread_table_functions.is_empty()
                            || sql_assets.has_unread_table_functions
                            || sql_assets.has_ambiguous_through_table
                            || sql_assets.touches_session_or_catalog
                            || sql_assets.has_unhandled_query_node
                            || step_sql.statements.iter().any(|stmt| {
                                stmt.dynamic_table_calls
                                    || stmt.form == crate::protocol_reading::StatementForm::Other
                            });
                        step_assets.mutates_local_database |= !step_sql.unread.is_empty()
                            || step_sql.statements.iter().any(|stmt| {
                                stmt.dynamic_table_calls
                                    || matches!(
                                        stmt.form,
                                        crate::protocol_reading::StatementForm::Create
                                            | crate::protocol_reading::StatementForm::CreateOrReplace
                                            | crate::protocol_reading::StatementForm::Mutate
                                            | crate::protocol_reading::StatementForm::Other
                                    )
                            });
                        if let Some(target) =
                            crate::record::manage_ddl_drop_index_target(&sql_content)
                        {
                            step_assets.tracks_creates.insert(target.to_lowercase());
                        }
                        unread_calls.extend(
                            sql_assets
                                .unread_table_functions
                                .into_iter()
                                .map(|function| (written.name.as_str(), function)),
                        );
                        sql_steps.insert(step.name.clone(), step_sql);
                    }
                    Err(e) => {
                        // File read errors are not asset graph errors — the
                        // runner will catch missing files during execution.
                        graph.warnings.push(format!(
                            "could not read {}: {} — treating as opaque step",
                            sql_path, e
                        ));
                    }
                }
            }

            // Phase 1b: Operator asset declaration. An `op:` step declares its
            // reads/produces from its typed config, so lineage + stale-propagation hold
            // at its boundary exactly as SQL introspection does — no manual depends_on.
            if let Some(ref op_ref) = step.op {
                match crate::operator::assets_for(op_ref, step.with.as_ref()) {
                    Ok(op_assets) => {
                        for asset in &op_assets.produces {
                            let kind = op_assets
                                .kinds
                                .get(asset)
                                .copied()
                                .unwrap_or_else(|| default_kind_for_declared_name(asset));
                            let (asset, kind) = over_items(asset, kind);
                            if kind == AssetKind::Remote
                                && let Some((alias, into_raw)) = asset.split_once('.')
                                && let Some(ConnectionAssetTarget::LocalFile(path)) =
                                    connections.get(&alias.to_lowercase())
                            {
                                let alias_lower = alias.to_lowercase();
                                // Prefer the raw `into` from `step.with` (preserving SQL
                                // quotes around identifiers containing dots such as `"a.b"`)
                                // before falling back to the operator's unquoted `into_raw`.
                                let parse_src = step
                                    .with
                                    .as_ref()
                                    .and_then(|w| w.get("into"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or(into_raw);
                                let table = match parse_src
                                    .parse::<crate::database::types::TableRef>()
                                {
                                    Ok(tref) => {
                                        let schema =
                                            tref.schema.as_deref().unwrap_or("main").to_lowercase();
                                        let name = tref.name.to_lowercase();
                                        step_assets.through_write_keys.insert((
                                            alias_lower.clone(),
                                            schema.clone(),
                                            name.clone(),
                                        ));
                                        if tref.schema.is_some() {
                                            format!("{alias_lower}.{schema}.{name}")
                                        } else {
                                            format!("{alias_lower}.{name}")
                                        }
                                    }
                                    Err(_) => {
                                        step_assets.has_opaque_sql = true;
                                        asset.to_lowercase()
                                    }
                                };
                                step_assets.through_creates.insert(table.clone());
                                let is_add_new = step
                                    .with
                                    .as_ref()
                                    .and_then(|w| w.get("mode"))
                                    .and_then(|v| v.as_str())
                                    == Some("add_new");
                                if !is_add_new {
                                    step_assets.through_replaces.insert(table);
                                }
                                let (file_asset, file_kind) = over_items(path, AssetKind::File);
                                step_assets.record_changed(&file_asset, file_kind);
                            } else {
                                step_assets.record_created(&asset, kind);
                            }
                        }
                        let conn_read_table =
                            crate::operator::step_connection(step).and_then(|u| u.reads);
                        for asset in &op_assets.reads {
                            let base_kind = op_assets
                                .kinds
                                .get(asset)
                                .copied()
                                .unwrap_or_else(|| default_kind_for_declared_name(asset));
                            if base_kind == AssetKind::Table
                                && conn_read_table.is_some_and(|r| r.eq_ignore_ascii_case(asset))
                                && let Some((prefix, _)) = asset.split_once('.')
                                && let Some(target) = connections.get(&prefix.to_lowercase())
                            {
                                match target {
                                    ConnectionAssetTarget::Remote => {
                                        let (asset, kind) = over_items(asset, AssetKind::Remote);
                                        StepAssets::record(
                                            &mut step_assets.reads,
                                            &mut step_assets.declared_case,
                                            &mut step_assets.declared_kind,
                                            &asset,
                                            kind,
                                        );
                                    }
                                    ConnectionAssetTarget::LocalFile(file) => {
                                        let (file_asset, kind) = over_items(file, AssetKind::File);
                                        StepAssets::record(
                                            &mut step_assets.reads,
                                            &mut step_assets.declared_case,
                                            &mut step_assets.declared_kind,
                                            &file_asset,
                                            kind,
                                        );
                                        let file_lower = file_asset.to_lowercase();
                                        step_assets
                                            .through_reads
                                            .entry(file_lower.clone())
                                            .or_default()
                                            .insert(asset.to_lowercase());
                                        if let Some((alias, rest)) = asset.split_once('.')
                                            && let Ok(tref) =
                                                rest.parse::<crate::database::types::TableRef>()
                                        {
                                            let schema = tref
                                                .schema
                                                .as_deref()
                                                .unwrap_or("main")
                                                .to_lowercase();
                                            step_assets
                                                .through_read_keys
                                                .entry(file_lower)
                                                .or_default()
                                                .insert((
                                                    alias.to_lowercase(),
                                                    schema,
                                                    tref.name.to_lowercase(),
                                                ));
                                        } else {
                                            step_assets.has_opaque_sql = true;
                                        }
                                    }
                                }
                                continue;
                            }
                            let (asset, kind) =
                                over_items(asset, resolve_read_kind(asset, base_kind));
                            StepAssets::record(
                                &mut step_assets.reads,
                                &mut step_assets.declared_case,
                                &mut step_assets.declared_kind,
                                &asset,
                                kind,
                            );
                        }
                    }
                    Err(e) => {
                        // Manifest validation already rejects bad op steps; this is
                        // defensive (treat as opaque rather than panic).
                        graph.warnings.push(format!(
                            "operator step '{}': {} — treating as opaque",
                            step.name, e
                        ));
                    }
                }
            }

            // Phase 2: Explicit declarations (primarily for command steps). Both
            // sides take the same default — see `default_kind_for_declared_name`
            // for what a separator-free `produces:` token costs and why that cost
            // is the one taken.
            if step.command.is_some()
                || step.op.as_deref().is_some_and(|op_ref| {
                    op_ref
                        .split('@')
                        .next()
                        .is_some_and(crate::operator::pinned_script::runs_a_carried_script)
                })
            {
                step_assets.mutates_local_database = true;
            }
            for asset in &step.produces {
                let (asset, kind) = over_items(asset, default_kind_for_declared_name(asset));
                step_assets.record_created(&asset, kind);
            }
            for asset in &step.depends_on {
                let (asset, kind) = over_items(
                    asset,
                    resolve_read_kind(asset, default_kind_for_declared_name(asset)),
                );
                StepAssets::record(
                    &mut step_assets.reads,
                    &mut step_assets.declared_case,
                    &mut step_assets.declared_kind,
                    &asset,
                    kind,
                );
            }

            if in_list {
                let block = manifest.block_of(&written.name);
                let block_name = block.map(|b| b.name.clone()).unwrap_or_default();
                let read_from = block
                    .and_then(|block| block.for_each.as_ref())
                    .and_then(|list| list.file.as_deref())
                    .map(|file| crate::manifest::normalize_declared_path(file).to_lowercase());
                let read_table = block
                    .and_then(|block| block.for_each.as_ref())
                    .and_then(|list| list.table.as_deref())
                    .map(|table| {
                        let lower = table.trim().to_lowercase();
                        lower.strip_prefix("main.").unwrap_or(&lower).to_string()
                    });
                let is_carried = written
                    .op
                    .as_deref()
                    .and_then(|op| op.split('@').next())
                    .map(str::trim)
                    .is_some_and(crate::operator::pinned_script::runs_a_carried_script);
                let mut bare_untyped_patterns: BTreeSet<String> = BTreeSet::new();
                let mut note_bare_pattern = |raw: &str| {
                    let trimmed = raw.trim();
                    if !trimmed.is_empty()
                        && !trimmed.contains(['/', '\\'])
                        && crate::block::holds_item_value(trimmed)
                    {
                        let pat = crate::block::as_pattern(trimmed, AssetKind::File).to_lowercase();
                        if pat.contains('*') {
                            bare_untyped_patterns.insert(pat);
                        }
                    }
                };
                for raw in &written.produces {
                    note_bare_pattern(raw);
                }
                if is_carried
                    && let Some(seq) = written
                        .with
                        .as_ref()
                        .and_then(|v| v.as_mapping())
                        .and_then(|m| m.get("produces"))
                        .and_then(|v| v.as_sequence())
                {
                    for item in seq {
                        if let Some(raw) = item.as_str() {
                            note_bare_pattern(raw);
                        }
                    }
                }
                for name in &step_assets.produces {
                    match step_assets.declared_kind.get(name) {
                        Some(AssetKind::Pattern) => {
                            list_made.entry(name.clone()).or_insert_with(|| {
                                (written.name.clone(), read_from.clone(), block_name.clone())
                            });
                            if bare_untyped_patterns.contains(name) {
                                list_made_tables.entry(name.clone()).or_insert_with(|| {
                                    ListTableProducer {
                                        writer: written.name.clone(),
                                        read_table: read_table.clone(),
                                        block_name: block_name.clone(),
                                    }
                                });
                            }
                        }
                        Some(AssetKind::Table) if name.contains('*') => {
                            list_made_tables.entry(name.clone()).or_insert_with(|| {
                                ListTableProducer {
                                    writer: written.name.clone(),
                                    read_table: read_table.clone(),
                                    block_name: block_name.clone(),
                                }
                            });
                        }
                        _ => {}
                    }
                }
            }
            graph.steps.insert(written.name.clone(), step_assets);
        }

        // Phase 3: Apply overrides from the top-level assets: section.
        for (asset_name, override_entry) in &manifest.assets {
            if let Some(step_assets) = graph.steps.get_mut(&override_entry.produced_by) {
                // Override: ensure this step produces the asset.
                step_assets.record_created(asset_name, default_kind_for_declared_name(asset_name));

                // Add override dependencies as reads for the producing step.
                for dep in &override_entry.depends_on {
                    StepAssets::record(
                        &mut step_assets.reads,
                        &mut step_assets.declared_case,
                        &mut step_assets.declared_kind,
                        dep,
                        resolve_read_kind(dep, default_kind_for_declared_name(dep)),
                    );
                }
            } else {
                graph.warnings.push(format!(
                    "asset '{}' references step '{}' which does not exist",
                    asset_name, override_entry.produced_by
                ));
            }
        }

        graph.link_reads_to_lists(manifest, &list_made, &list_made_tables);

        // For `database_write`, a schema-qualified local table (`main.orders` or
        // `staging.orders`) keeps its schema when an earlier step produces that exact
        // qualified name (or when only a later step produces it and no earlier step
        // produces the bare name, so an out-of-order operator is still refused), and
        // otherwise falls back to the bare table name a SQL step or check records.
        // (`refuse_publish_before_error_check` expands qualified local tables to their
        // bare names when matching SQL checks, without adding a false ordering dependency.)
        let leaves = manifest.leaves();
        let step_produces: Vec<BTreeSet<String>> = leaves
            .iter()
            .map(|s| {
                graph
                    .steps
                    .get(&s.name)
                    .map(|sa| sa.produces.clone())
                    .unwrap_or_default()
            })
            .collect();
        for (idx, written) in leaves.iter().enumerate() {
            if written.op.as_deref().and_then(|op| op.split('@').next()) != Some("database_write") {
                continue;
            }
            let Some(step_assets) = graph.steps.get_mut(&written.name) else {
                continue;
            };
            let to_bare: Vec<(String, String)> = step_assets
                .reads
                .iter()
                .filter_map(|key| {
                    if step_assets.declared_kind.get(key) != Some(&AssetKind::Table) {
                        return None;
                    }
                    let (schema_lower, bare_lower) = key.split_once('.')?;
                    let produced_before = step_produces[..idx].iter().any(|p| p.contains(key));
                    let produced_after = step_produces[idx + 1..].iter().any(|p| p.contains(key));
                    let bare_produced_before =
                        step_produces[..idx].iter().any(|p| p.contains(bare_lower));
                    let bare_produced = step_produces.iter().any(|p| p.contains(bare_lower));
                    if produced_before
                        || (produced_after && !bare_produced_before)
                        || (schema_lower != "main" && !bare_produced)
                    {
                        return None;
                    }
                    let bare_case = step_assets
                        .declared_case
                        .get(key)
                        .and_then(|set| set.iter().next())
                        .and_then(|raw| raw.split_once('.').map(|(_, t)| t.to_string()))
                        .unwrap_or_else(|| bare_lower.to_string());
                    Some((key.clone(), bare_case))
                })
                .collect();
            for (old_key, bare_case) in to_bare {
                step_assets.reads.remove(&old_key);
                if !step_assets.produces.contains(&old_key) {
                    step_assets.declared_case.remove(&old_key);
                    step_assets.declared_kind.remove(&old_key);
                }
                StepAssets::record(
                    &mut step_assets.reads,
                    &mut step_assets.declared_case,
                    &mut step_assets.declared_kind,
                    &bare_case,
                    AssetKind::Table,
                );
            }
        }

        // A step that creates a local-connection table after it was dropped (in the same
        // step or an earlier step) replaces the table's contents.
        let mut destroyed_through: BTreeSet<String> = BTreeSet::new();
        for step_name in &graph.step_order {
            if let Some(sa) = graph.steps.get_mut(step_name) {
                destroyed_through.extend(sa.through_destroys.iter().cloned());
                for table in &sa.through_creates {
                    if destroyed_through.remove(table) {
                        sa.through_replaces.insert(table.clone());
                    }
                }
            }
        }

        // A table function called with a string or a quoted identifier records no input
        // (see `SqlAssets::unread_table_functions`), so arc cannot tell what the step
        // reads or writes. It asks for a declaration rather than inferring one: which
        // arguments are tables is the function's signature, and arc does not carry
        // extension signatures. A step that declares anything — `depends_on:`,
        // `produces:`, or a top-level `assets:` entry it produces — has answered.
        for (step_name, function) in unread_calls {
            let declares = manifest
                .leaves()
                .into_iter()
                .find(|step| step.name == step_name)
                .is_some_and(|step| !step.depends_on.is_empty() || !step.produces.is_empty())
                || manifest
                    .assets
                    .values()
                    .any(|entry| entry.produced_by == step_name);
            if !declares {
                graph.warnings.push(format!(
                    "step '{step_name}' calls the table function '{function}', whose arguments arc does not read, \
                     so what the step reads and writes is unknown — `depends_on:` and `produces:` declare what the step reads and writes"
                ));
            }
        }

        BuiltAssetGraph {
            graph,
            sql_steps,
            condition_sqls,
        }
    }

    /// Link each read that no step makes by that name and that meets a pattern (file,
    /// folder, or per-item table) an inner step of a `for_each` block makes.
    ///
    /// - A file read or table read is replaced by the list's pattern.
    /// - A pattern read inside the same list block (for example `build/files/*/data.csv`
    ///   where an earlier step of the list writes `build/files/*/**`) is replaced by the
    ///   list's pattern.
    /// - Any other folder or pattern read keeps its own name alongside the list's pattern,
    ///   since it can hold files the list did not make.
    /// - The file a list is read from is never linked to that list's own outputs, and paths
    ///   leaving the Protocol folder keep their own name so containment checks still see them.
    fn link_reads_to_lists(
        &mut self,
        manifest: &Manifest,
        list_made: &BTreeMap<String, (String, Option<String>, String)>,
        list_made_tables: &BTreeMap<String, ListTableProducer>,
    ) {
        if list_made.is_empty() && list_made_tables.is_empty() {
            return;
        }
        let strip_main = |name: &str| {
            let lower = name.to_lowercase();
            lower.strip_prefix("main.").unwrap_or(&lower).to_string()
        };
        let mut untyped_reads: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut untyped_produces: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let record_untyped =
            |map: &mut BTreeMap<String, BTreeSet<String>>, step: &str, raw: &str| {
                let trimmed = raw.trim();
                if !trimmed.is_empty() && !trimmed.contains(['/', '\\']) {
                    map.entry(step.to_string())
                        .or_default()
                        .insert(trimmed.to_lowercase());
                }
            };
        for step in manifest.leaves() {
            for dep in &step.depends_on {
                record_untyped(&mut untyped_reads, &step.name, dep);
            }
            for prod in &step.produces {
                record_untyped(&mut untyped_produces, &step.name, prod);
            }
            let is_carried = step
                .op
                .as_deref()
                .and_then(|op| op.split('@').next())
                .map(str::trim)
                .is_some_and(crate::operator::pinned_script::runs_a_carried_script);
            if is_carried && let Some(with) = step.with.as_ref().and_then(|v| v.as_mapping()) {
                for (field, target) in [
                    ("reads", &mut untyped_reads),
                    ("produces", &mut untyped_produces),
                ] {
                    if let Some(seq) = with.get(field).and_then(|v| v.as_sequence()) {
                        for item in seq {
                            if let Some(raw) = item.as_str() {
                                record_untyped(target, &step.name, raw);
                            }
                        }
                    }
                }
            }
        }
        for (asset_name, entry) in &manifest.assets {
            record_untyped(&mut untyped_produces, &entry.produced_by, asset_name);
            for dep in &entry.depends_on {
                record_untyped(&mut untyped_reads, &entry.produced_by, dep);
            }
        }
        let made_by_name: BTreeSet<String> = self
            .steps
            .values()
            .flat_map(|assets| assets.produces.iter())
            .flat_map(|name| {
                let norm = crate::manifest::normalize_declared_path(name).to_lowercase();
                [name.clone(), norm]
            })
            .collect();
        let made_tables_lower: BTreeSet<String> = self
            .steps
            .iter()
            .flat_map(|(step_name, assets)| {
                let step_untyped = untyped_produces.get(step_name);
                assets
                    .produces
                    .iter()
                    .filter(move |name| {
                        assets.declared_kind.get(*name) == Some(&AssetKind::Table)
                            || (assets.declared_kind.get(*name) == Some(&AssetKind::File)
                                && step_untyped.is_some_and(|set| set.contains(*name)))
                    })
                    .map(|name| strip_main(name))
            })
            .collect();
        let reader_blocks: BTreeMap<&str, &str> = manifest
            .leaves()
            .into_iter()
            .filter_map(|step| {
                manifest
                    .block_of(&step.name)
                    .map(|block| (step.name.as_str(), block.name.as_str()))
            })
            .collect();
        let dw_steps: BTreeSet<&str> = manifest
            .leaves()
            .into_iter()
            .filter(|step| {
                step.op.as_deref().and_then(|op| op.split('@').next()) == Some("database_write")
            })
            .map(|step| step.name.as_str())
            .collect();

        let step_pos: BTreeMap<&str, usize> = self
            .step_order
            .iter()
            .enumerate()
            .map(|(idx, name)| (name.as_str(), idx))
            .collect();
        let mut earliest_bare_table_pos: BTreeMap<String, usize> = BTreeMap::new();
        for (idx, step_name) in self.step_order.iter().enumerate() {
            if let Some(sa) = self.steps.get(step_name) {
                for p in &sa.produces {
                    if sa.declared_kind.get(p) == Some(&AssetKind::Table) {
                        let key = strip_main(p);
                        if !key.contains('.') {
                            earliest_bare_table_pos.entry(key).or_insert(idx);
                        }
                    }
                }
            }
        }

        struct LinkedRead {
            read: String,
            replace: bool,
            patterns: Vec<(String, AssetKind)>,
        }
        for (reader, assets) in self.steps.iter_mut() {
            let reader_block = reader_blocks.get(reader.as_str()).copied();
            let reader_pos = step_pos.get(reader.as_str()).copied();
            let is_dw = dw_steps.contains(reader.as_str());
            let match_table_patterns = |read_key: &str| -> Vec<(String, AssetKind)> {
                let dw_has_earlier_bare = is_dw
                    && read_key.split_once('.').is_some_and(|(_, bare)| {
                        earliest_bare_table_pos
                            .get(bare)
                            .zip(reader_pos)
                            .is_some_and(|(&bare_pos, rp)| bare_pos < rp)
                    });
                list_made_tables
                    .iter()
                    .filter(|(made, producer)| {
                        let made_key = strip_main(made);
                        // Keep unqualified/main table patterns (no schema dot) from
                        // matching non-main schema-qualified reads (e.g. `staging.foo`).
                        let same_schema_scope = made_key.contains('.') || !read_key.contains('.');
                        // Any table pattern whose table-name segment is solely `*`
                        // (such as `*`, `**`, `staging.*`, or `*.*`) matches every
                        // table in scope, so only link it to readers after the writer
                        // rather than rejecting earlier reads of pre-existing tables.
                        let unbounded_table = made_key
                            .rsplit('.')
                            .next()
                            .is_some_and(|seg| seg.bytes().all(|b| b == b'*'));
                        let writer_pos = step_pos.get(producer.writer.as_str()).copied();
                        let allowed_order = !unbounded_table
                            || reader_pos.zip(writer_pos).is_some_and(|(r, w)| r > w);
                        // Preserve `database_write` bare-SQL fallback when an earlier
                        // step already produces the bare table name: skip later patterns
                        // and earlier unbounded patterns so normalization resolves to
                        // the earlier SQL producer instead.
                        let defer_to_earlier_bare = dw_has_earlier_bare
                            && (unbounded_table
                                || writer_pos.zip(reader_pos).is_some_and(|(w, r)| w > r));
                        producer.writer != *reader
                            && *reader != producer.block_name
                            && producer.read_table.as_deref() != Some(read_key)
                            && same_schema_scope
                            && allowed_order
                            && !defer_to_earlier_bare
                            && crate::asset_kind::component_patterns_meet(&made_key, read_key)
                    })
                    .map(|(made, _)| (made.clone(), AssetKind::Table))
                    .collect()
            };
            let found: Vec<LinkedRead> = assets
                .reads
                .iter()
                .filter_map(|read| {
                    let kind = assets.declared_kind.get(read).copied()?;
                    if kind == AssetKind::Table {
                        let read_key = strip_main(read);
                        if made_tables_lower.contains(&read_key) {
                            return None;
                        }
                        let matched = match_table_patterns(&read_key);
                        if matched.is_empty() {
                            return None;
                        }
                        return Some(LinkedRead {
                            read: read.clone(),
                            replace: true,
                            patterns: matched,
                        });
                    }
                    let norm = crate::manifest::normalize_declared_path(read).to_lowercase();
                    if made_by_name.contains(read) || made_by_name.contains(&norm) {
                        return None;
                    }
                    // Bare untyped human declarations (e.g. `command:` `depends_on: [clean_a]`
                    // or carried-script `reads: [clean_a]`, never proven filesystem reads
                    // like SQL `read_csv('staging.csv')` or typed file operators) can name a
                    // per-item table; link them to matching `list_made_tables` patterns
                    // before falling through to file-pattern linking.
                    if kind == AssetKind::File
                        && untyped_reads
                            .get(reader)
                            .is_some_and(|set| set.contains(read))
                    {
                        let read_key = strip_main(read);
                        if !made_tables_lower.contains(&read_key) {
                            let matched = match_table_patterns(&read_key);
                            if !matched.is_empty() {
                                return Some(LinkedRead {
                                    read: read.clone(),
                                    replace: true,
                                    patterns: matched,
                                });
                            }
                        }
                    }
                    // A path that leaves the folder is never one of a list's files, and
                    // keeps its name so the checks on such paths still see it.
                    let written = assets.declared_case.get(read);
                    if crate::record::leaves_the_folder(read)
                        || written.is_some_and(|raws| {
                            raws.iter().any(|raw| crate::record::leaves_the_folder(raw))
                        })
                    {
                        return None;
                    }
                    let folder = match kind {
                        AssetKind::File | AssetKind::Pattern => false,
                        AssetKind::Directory => true,
                        _ => return None,
                    };
                    let matched: Vec<(&String, &String)> = list_made
                        .iter()
                        .filter(|(made, (writer, read_from, block_name))| {
                            writer != reader
                                && reader != block_name
                                && read_from.as_deref() != Some(norm.as_str())
                                && crate::block::may_meet(made, read, folder)
                        })
                        .map(|(made, (_, _, block_name))| (made, block_name))
                        .collect();
                    if matched.is_empty() {
                        return None;
                    }
                    let same_list_pattern = kind == AssetKind::Pattern
                        && reader_block.is_some_and(|rb| {
                            matched
                                .iter()
                                .any(|(_, block_name)| block_name.as_str() == rb)
                        });
                    let replace = kind == AssetKind::File || same_list_pattern;
                    let patterns: Vec<(String, AssetKind)> = matched
                        .into_iter()
                        .map(|(made, _)| (made.clone(), AssetKind::Pattern))
                        .collect();
                    Some(LinkedRead {
                        read: read.clone(),
                        replace,
                        patterns,
                    })
                })
                .collect();
            for LinkedRead {
                read,
                replace,
                patterns,
            } in found
            {
                if replace {
                    assets.reads.remove(&read);
                    assets.declared_case.remove(&read);
                    assets.declared_kind.remove(&read);
                }
                for (pattern, kind) in patterns {
                    StepAssets::record(
                        &mut assets.reads,
                        &mut assets.declared_case,
                        &mut assets.declared_kind,
                        &pattern,
                        kind,
                    );
                }
            }
        }
    }

    /// Refuse a step whose query runs on a connection and names, unqualified, a table an
    /// earlier step lands in the Protocol's own DuckDB database. The query runs on the
    /// connection and cannot see local tables, so the name is ambiguous: it may mean the
    /// connection's own table of that name, or the local one by mistake. A qualified name
    /// (`public.orders`) is not refused. Table names are matched in any case, as DuckDB
    /// resolves them.
    pub(crate) fn validate_passthrough_refs(&self, manifest: &Manifest) -> Result<()> {
        // Each local table made so far, lowercased, and the first step that made it.
        let mut local_tables: BTreeMap<String, &str> = BTreeMap::new();
        // A block is walked too: a list makes its items table on the block's node.
        for step in manifest.in_run_order() {
            let Some(assets) = self.steps.get(&step.name) else {
                continue;
            };
            if let Some((alias, tables)) = &assets.connection_reads
                && let Some((table, producer)) = tables.iter().find_map(|table| {
                    local_tables
                        .get(&table.to_lowercase())
                        .map(|producer| (table, *producer))
                })
            {
                // No connection can be declared as the implicit alias, so its advice names
                // the connection the engine would be declared as.
                let read_as = match resolved_step_connection(manifest, step) {
                    Some((IMPLICIT_ENGINE_ALIAS, kind)) => format!(
                        "with the connection declared under connections: (for example \
                         connections.{name}), which reads its tables as {name}.<table>",
                        name = kind.canonical_name()
                    ),
                    _ => format!(
                        "with the connection under connections:, which reads its tables as \
                         {alias}.<table>"
                    ),
                };
                return Err(Error::ManifestValidation(format!(
                    "step '{}' runs its query on connection '{alias}' and names the table \
                     '{table}', which step '{producer}' lands in the Protocol's own DuckDB \
                     database; a step on a connection runs there and cannot see local tables. \
                     If you mean the connection's own table, qualify it (for example \
                     public.{table}) or rename the landing step; if you mean the local table, \
                     read it from a DuckDB SQL step under engine: duckdb {read_as}",
                    step.name
                )));
            }
            for produced in &assets.produces {
                if assets.declared_kind.get(produced) == Some(&AssetKind::Table) {
                    local_tables.entry(produced.clone()).or_insert(&step.name);
                }
            }
        }
        Ok(())
    }

    /// Refuse any step or SQL lifecycle hook whose SQL path escapes the Protocol root,
    /// or whose written file, directory, pattern, or unresolved dynamic file write
    /// overlaps (or cannot be verified outside) a declared top-level `inputs:` path
    /// (reads under an input remain allowed).
    pub(crate) fn validate_no_input_writes(
        &self,
        manifest: &Manifest,
        dir: &Path,
        duckdb: Option<&Path>,
    ) -> Result<()> {
        validate_hook_sql_paths(manifest, dir)?;
        if manifest.inputs.is_empty() {
            return Ok(());
        }
        let normalized_inputs: Vec<(&str, String)> = manifest
            .inputs
            .iter()
            .map(|(slot, spec)| {
                (
                    slot.as_str(),
                    crate::manifest::normalize_declared_path(&spec.path),
                )
            })
            .collect();

        for step in manifest.leaves() {
            let Some(step_assets) = self.steps.get(&step.name) else {
                continue;
            };
            let who = format!("step '{}'", step.name);
            if step_assets.has_unresolved_file_write {
                return Err(Error::ManifestValidation(format!(
                    "{who}: writes a file whose destination cannot be determined statically, \
                     so arc cannot verify it stays outside declared inputs"
                )));
            }
            for asset in &step_assets.produces {
                let Some(kind) = step_assets.declared_kind.get(asset).copied() else {
                    continue;
                };
                let raw_paths: Vec<&str> = step_assets
                    .declared_case
                    .get(asset)
                    .map(|raws| raws.iter().map(String::as_str).collect())
                    .unwrap_or_else(|| vec![asset.as_str()]);
                for raw in raw_paths {
                    check_written_path_against_inputs(&who, raw, kind, &normalized_inputs)?;
                }
            }
        }

        validate_hook_input_writes(manifest, dir, duckdb, &normalized_inputs)
    }

    /// Refuse a manifest where two declarations collapse onto the same graph node
    /// purely because they differ only by case, **and there is no single producer to
    /// arbitrate between them**. `asset.rs`'s lowercasing is what makes that collapse
    /// happen at all (needed so a case-insensitive DuckDB table lands on one node).
    ///
    /// **Exempt: a step's `produces:` and another step's `depends_on:` naming the
    /// same asset with different case.** That is the ordinary shape of a
    /// producer→consumer edge, not a collision — the real edgar_gleif manifest has
    /// exactly this, eight times over (`archive_extract` preserves `REGISTRANT.tsv`'s
    /// real case in each quarter's `produces:`; `load`'s hand-written `depends_on:`
    /// spells all eight lowercase), and refusing it would make the gate reject the
    /// flagship manifest it exists to protect. The exemption is keyed on the ASSET,
    /// not the step: any number of readers, in any steps, may spell it however they
    /// like as long as exactly one producer spelling exists, because
    /// `produced_artifact_hash` never consults a reader's own spelling for an asset
    /// something else produces in the first place (`all_produced` filters it out
    /// before `declared_case` is ever reached for it; propagation carries the
    /// staleness instead) — so a reader's case variance was never going to be read
    /// from disk under its own name regardless of what this gate decided.
    ///
    /// **Refused: two or more DISTINCT producer spellings** (`build/Report.csv` and
    /// `build/report.csv` each declared as `produces:` — probe2's shape) — **or two
    /// or more distinct spellings with no producer at all** (two `depends_on:`
    /// entries and nothing that creates either file — an external input's declared
    /// case is the only identity it has, so disagreement there is exactly as real as
    /// disagreement between producers). This is a manifest defect independent of
    /// anything happening on disk, caught here at load rather than left for a
    /// staleness check to discover only once both files are already written.
    ///
    /// It is a complement to, not a replacement for, `produced_artifact_hash`'s own
    /// read-time refusal to pick a raw spelling by iteration order — that refusal is
    /// the backstop for a `declared_case` entry this gate did not (or could not yet)
    /// inspect; it is not covering a *different kind* of collision. Nothing here
    /// inspects the filesystem, so a coincidental, undeclared file sharing a
    /// case-folded name with something real is not this gate's concern — no
    /// declaration collides with it, and `produced_artifact_hash` never looks it up
    /// at all.
    pub fn validate_no_case_collisions(&self) -> Result<()> {
        // (kind, step, raw), grouped by lowered name — kind labels the error with the
        // manifest key a reader would actually go fix, since a `produces:` and a
        // `depends_on:` entry can collide with each other, not just with their own kind.
        let mut by_lowered: BTreeMap<&str, BTreeSet<(&str, &str, &str)>> = BTreeMap::new();
        for (step_name, assets) in &self.steps {
            for (kind, names) in [
                ("produces:", &assets.produces),
                ("depends_on:", &assets.reads),
            ] {
                for lowered in names {
                    let Some(raws) = assets.declared_case.get(lowered) else {
                        continue;
                    };
                    for raw in raws {
                        by_lowered.entry(lowered.as_str()).or_default().insert((
                            kind,
                            step_name.as_str(),
                            raw.as_str(),
                        ));
                    }
                }
            }
        }

        for (lowered, entries) in &by_lowered {
            // A SINGLE producer spelling makes any number of differently-cased
            // READERS harmless, regardless of which step reads them — this is not a
            // narrower "same step" exemption, because the shape it exists for is
            // cross-step: the real edgar_gleif manifest has `archive_extract`
            // preserve `REGISTRANT.tsv`'s real case in `extract_ncen_2025q3`'s
            // `produces:`, while `load`'s hand-written `depends_on:` spells the same
            // file lowercase eight times over (four quarters × two members). That is
            // one asset referenced twice, not two assets colliding — and
            // `produced_artifact_hash` already treats it that way structurally: a
            // reader's own `reads` entry for an asset something else produces is
            // filtered out by `all_produced` before `declared_case` is ever
            // consulted for it (propagation carries the staleness instead), so the
            // reader's spelling was never going to be read from disk under its own
            // name regardless of what this gate decided.
            let produces_raw: BTreeSet<&str> = entries
                .iter()
                .filter(|(kind, _, _)| *kind == "produces:")
                .map(|(_, _, raw)| *raw)
                .collect();
            if produces_raw.len() == 1 {
                continue;
            }

            // Otherwise: two or more PRODUCER spellings disagree (the genuine
            // collision this gate exists for), or nothing produces this asset at all
            // and two or more READERS disagree with no producer to arbitrate between
            // them — an external input's own case is then the only identity it has,
            // so ambiguity there is exactly as real as ambiguity between producers.
            let distinct_raw: BTreeSet<&str> = entries.iter().map(|(_, _, raw)| *raw).collect();
            if distinct_raw.len() > 1 {
                let detail: Vec<String> = entries
                    .iter()
                    .map(|(kind, step, raw)| format!("'{raw}' ({kind} step '{step}')"))
                    .collect();
                return Err(Error::ManifestValidation(format!(
                    "case collision — {} all collapse to the same asset '{}' by case alone; rename one so the spellings are genuinely distinct, or declare it once",
                    detail.join(", "),
                    lowered
                )));
            }
        }

        Ok(())
    }

    /// Whether `sa` mutates an existing local SQLite or DuckDB database file in place
    /// (`changes` without `creates`, `AssetKind::File`, and belonging to a declared local
    /// SQLite or DuckDB connection rather than a DuckLake catalogue).
    pub(crate) fn mutates_existing_file(&self, sa: &StepAssets, asset: &str) -> bool {
        sa.mutates_existing_file(asset) && self.in_place_db_files.contains(&normalize_fs_key(asset))
    }

    /// Validate that the declared step order is consistent with the
    /// dependency graph.
    ///
    /// For each step, check that every asset it reads has been produced
    /// by a step that runs before it in the declared order. A step that
    /// only mutates (`changes`, not `creates`) an existing local SQLite or
    /// DuckDB database file does not create the file, so earlier steps may
    /// read the pre-write file while later steps depend on the writer.
    ///
    /// Returns `Ok(())` if ordering is valid, or the first dependency
    /// violation found.
    pub fn validate_order(&self, step_order: &[String]) -> Result<()> {
        let requires_before_read = |sa: &StepAssets, asset: &str| -> bool {
            sa.produces.contains(asset) && !self.mutates_existing_file(sa, asset)
        };

        // Build a set of assets produced so far by steps that must precede
        // readers, tracking which step produced each one.
        let mut produced: HashMap<String, String> = HashMap::new();

        for step_name in step_order {
            let Some(step_assets) = self.steps.get(step_name) else {
                continue;
            };

            // Check: does this step read or track any asset that hasn't been produced yet?
            for read_asset in step_assets.reads.iter().chain(&step_assets.tracks_creates) {
                // Skip self-references: a step that reads and writes the same
                // table (e.g. INSERT INTO t SELECT * FROM t) is a self-contained
                // operation, not a cross-step dependency violation.
                if step_assets.produces.contains(read_asset) {
                    continue;
                }

                // Skip assets not in our graph (external tables, CTEs, etc.)
                // and existing files that later steps only mutate in place.
                let producer = step_order.iter().find(|s| {
                    self.steps
                        .get(*s)
                        .is_some_and(|sa| requires_before_read(sa, read_asset))
                });

                if let Some(producer) = producer
                    && !produced.contains_key(read_asset)
                {
                    return Err(Error::DependencyOrder {
                        reader: step_name.clone(),
                        asset: read_asset.clone(),
                        producer: producer.clone(),
                    });
                }
            }

            // Record all assets this step produces that must precede readers.
            for produced_asset in &step_assets.produces {
                if requires_before_read(step_assets, produced_asset) {
                    produced.insert(produced_asset.clone(), step_name.clone());
                }
            }
        }

        Ok(())
    }

    /// Compute the transitive set of downstream steps affected when the
    /// given steps are stale. A step is downstream if it reads an asset
    /// produced by an affected step (directly or transitively), or if it
    /// appears later in `step_order` and changes, destroys, or tracks
    /// (`tracks_creates`) an asset that an earlier affected step creates or
    /// rebuilds (`creates`). In-place mutators (`changes` only) do not
    /// propagate through that second rule to later mutators or index steps.
    ///
    /// Returns step names in arbitrary order (callers should not rely on ordering).
    pub fn downstream_steps(&self, stale_steps: &[String]) -> Vec<String> {
        let mut affected: std::collections::HashSet<String> = stale_steps.iter().cloned().collect();
        let index_of: HashMap<&str, usize> = self
            .step_order
            .iter()
            .enumerate()
            .map(|(i, name)| (name.as_str(), i))
            .collect();
        let mut changed = true;

        // Iterate until no new steps are added (fixed-point).
        while changed {
            changed = false;
            for (step_name, step_assets) in &self.steps {
                if affected.contains(step_name) {
                    continue;
                }
                // Check if this step reads any asset produced by an affected step (directly,
                // as a file inside an earlier produced directory or pattern, or via a
                // glob/directory read covering an earlier created asset).
                let reads_affected = step_assets.reads.iter().any(|read_asset| {
                    let read_kind = step_assets
                        .declared_kind
                        .get(read_asset)
                        .copied()
                        .unwrap_or(AssetKind::Table);
                    affected.iter().any(|s| {
                        self.steps.get(s).is_some_and(|sa| {
                            let ordered = index_of
                                .get(step_name.as_str())
                                .zip(index_of.get(s.as_str()));
                            let earlier = ordered.is_some_and(|(&step_pos, &p)| p < step_pos);
                            let not_later = ordered.is_none_or(|(&step_pos, &p)| p < step_pos);
                            (sa.produces.contains(read_asset)
                                && (not_later || !self.mutates_existing_file(sa, read_asset)))
                                || (earlier && sa.feeds_read(read_asset, read_kind))
                        })
                    })
                });
                // Or if it exports the whole local database and an earlier affected step
                // can mutate the local database (tables, macros, indexes, CALL, commands).
                let whole_db_affected = step_assets.reads_whole_database
                    && index_of.get(step_name.as_str()).is_some_and(|&step_pos| {
                        affected.iter().any(|s| {
                            index_of.get(s.as_str()).is_some_and(|&p| p < step_pos)
                                && self
                                    .steps
                                    .get(s)
                                    .is_some_and(StepAssets::mutates_local_database)
                        })
                    });
                // Or if it runs later and mutates, destroys, or tracks an asset created/rebuilt
                // by an earlier affected step (matching filesystem path spellings via
                // `creates_matching`, and replacing local-connection table creates via
                // `through_replaces`).
                let mutates_earlier_affected =
                    index_of.get(step_name.as_str()).is_some_and(|&step_pos| {
                        let direct = step_assets
                            .changes
                            .iter()
                            .chain(&step_assets.destroys)
                            .chain(&step_assets.tracks_creates)
                            .any(|mutated| {
                                let kind = step_assets
                                    .declared_kind
                                    .get(mutated)
                                    .copied()
                                    .unwrap_or(AssetKind::Table);
                                affected.iter().any(|s| {
                                    index_of.get(s.as_str()).is_some_and(|&p| p < step_pos)
                                        && self
                                            .steps
                                            .get(s)
                                            .is_some_and(|sa| sa.creates_matching(mutated, kind))
                                })
                            });
                        let through = step_assets
                            .through_changes
                            .iter()
                            .chain(&step_assets.through_destroys)
                            .any(|table| {
                                affected.iter().any(|s| {
                                    index_of.get(s.as_str()).is_some_and(|&p| p < step_pos)
                                        && self
                                            .steps
                                            .get(s)
                                            .is_some_and(|sa| sa.through_replaces.contains(table))
                                })
                            });
                        direct || through
                    });
                if reads_affected || whole_db_affected || mutates_earlier_affected {
                    affected.insert(step_name.clone());
                    changed = true;
                }
            }
        }

        // Remove the original stale steps — return only newly-affected downstream steps.
        for s in stale_steps {
            affected.remove(s);
        }

        affected.into_iter().collect()
    }

    /// Whether a strictly earlier step in `self.step_order` produces a `Directory` asset
    /// containing (or naming the same folder as) `read_asset` (for example `EXPORT DATABASE
    /// 'dir'` producing `dir` while a later step reads `dir/t.csv`, or `produces: [dir/]`
    /// read as `depends_on: [dir]`). Scoped to earlier steps so a file read before a later
    /// step overwrites its directory still hashes as an external input.
    pub(crate) fn is_under_earlier_produced_directory(
        &self,
        step_name: &str,
        read_asset: &str,
        read_kind: AssetKind,
    ) -> bool {
        self.step_order
            .iter()
            .position(|s| s == step_name)
            .is_some_and(|step_pos| {
                self.step_order[..step_pos].iter().any(|earlier| {
                    self.steps
                        .get(earlier)
                        .is_some_and(|sa| sa.produces_containing_directory(read_asset, read_kind))
                })
            })
    }

    /// The given assets plus every asset any producer of one of them reads, to a fixed
    /// point: everything the given assets are built from. Names are lowercased, as the
    /// graph's are.
    pub fn upstream_assets(&self, assets: &BTreeSet<String>) -> BTreeSet<String> {
        let mut found = assets.clone();
        let mut changed = true;
        while changed {
            changed = false;
            for step_assets in self.steps.values() {
                if step_assets.produces.iter().any(|a| found.contains(a)) {
                    for read in &step_assets.reads {
                        changed |= found.insert(read.clone());
                    }
                }
            }
        }
        found
    }

    /// Like [`Self::upstream_assets`], restricted to steps that run strictly before
    /// `step_name` in `self.step_order` (falling back to all steps when `step_name` is
    /// absent from `self.step_order`). Keeps a later step that mutates an existing file
    /// from pulling its own unrelated reads into an earlier step's upstream set.
    pub(crate) fn upstream_assets_before(
        &self,
        step_name: &str,
        assets: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        let Some(limit) = self.step_order.iter().position(|s| s == step_name) else {
            return self.upstream_assets(assets);
        };
        let earlier = &self.step_order[..limit];
        let mut found = assets.clone();
        let mut changed = true;
        while changed {
            changed = false;
            for name in earlier {
                let Some(step_assets) = self.steps.get(name) else {
                    continue;
                };
                if step_assets.produces.iter().any(|a| found.contains(a)) {
                    for read in &step_assets.reads {
                        changed |= found.insert(read.clone());
                    }
                }
            }
        }
        found
    }

    /// Check whether `earlier` (running strictly before `writer` in `self.step_order`) is
    /// statically eligible to have its recorded file hashes (`artifact_hash` and/or
    /// `input_hash`) advanced after `writer` mutates one or more existing local SQLite or
    /// DuckDB database files in place.
    ///
    /// Matches `earlier`'s reads, changes, and `through_reads` against each mutated file by
    /// normalised path (`normalize_fs_key`) so two connection aliases pointing to the same
    /// file under different spellings (such as `./data/app.duckdb` and `data/app.duckdb`)
    /// share one disjointness check while keeping `earlier`'s own spellings in
    /// `FileRebaselinePlan::reader_spellings`.
    ///
    /// Returns `Some(plans)` keyed by normalised file path. Callers must verify at runtime
    /// against the local database catalogue that `read_tables` (expanding stored views) are
    /// disjoint from `writer_tables`, no written table carries a trigger, and neither a read
    /// view nor `earlier` calls a user macro stored in the database.
    ///
    /// Returns `None` if either step has opaque SQL, `earlier` reaches any alias for an
    /// affected file indirectly through a stored Protocol view or macro (`indirect_needs`),
    /// `earlier` declares an explicit whole-file `depends_on:`, `writer`'s target tables are
    /// unknown, or any directly read relation overlaps a written table.
    pub(crate) fn rebaseline_check(
        &self,
        writer: &Step,
        earlier: &Step,
        manifest: &Manifest,
        indirect_needs: &crate::connection::Needs,
    ) -> Option<BTreeMap<String, FileRebaselinePlan>> {
        let (Some(writer_pos), Some(earlier_pos)) = (
            self.step_order.iter().position(|s| s == &writer.name),
            self.step_order.iter().position(|s| s == &earlier.name),
        ) else {
            return None;
        };
        if earlier_pos >= writer_pos {
            return None;
        }
        let (Some(wa), Some(ea)) = (self.steps.get(&writer.name), self.steps.get(&earlier.name))
        else {
            return None;
        };
        if wa.has_opaque_sql || ea.has_opaque_sql || wa.has_unresolved_file_write {
            return None;
        }
        let mutated_files_norm: BTreeSet<String> = wa
            .changes
            .iter()
            .filter(|asset| self.mutates_existing_file(wa, asset))
            .map(|asset| normalize_fs_key(asset))
            .collect();
        if mutated_files_norm.is_empty() {
            return None;
        }

        // Refuse re-baselining if `writer` writes any filesystem asset (other than the
        // eligible in-place local database files checked table-by-table below) that
        // overlaps an earlier step's hashed filesystem reads or produces (for example a
        // glob, directory, or differently spelled file), so post-write re-baselining can
        // never silently absorb another file change into `earlier`'s `artifact_hash`.
        let is_fs_kind = |kind: AssetKind| {
            matches!(
                kind,
                AssetKind::File | AssetKind::Directory | AssetKind::Pattern
            )
        };
        let writer_has_non_db_fs_write = wa.produces.iter().any(|prod| {
            let kind = wa
                .declared_kind
                .get(prod)
                .copied()
                .unwrap_or(AssetKind::Table);
            is_fs_kind(kind) && !self.mutates_existing_file(wa, prod)
        });
        if writer_has_non_db_fs_write {
            let overlaps_non_db = |asset: &String| {
                let kind = ea
                    .declared_kind
                    .get(asset)
                    .copied()
                    .unwrap_or(AssetKind::Table);
                if !is_fs_kind(kind) {
                    return false;
                }
                if kind == AssetKind::File && mutated_files_norm.contains(&normalize_fs_key(asset))
                {
                    return false;
                }
                wa.feeds_read(asset, kind)
            };
            if ea.reads.iter().any(&overlaps_non_db) || ea.produces.iter().any(&overlaps_non_db) {
                return None;
            }
        }

        // Map each normalised local SQLite/DuckDB connection file path to every alias
        // pointing at it.
        let mut file_aliases: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (alias, target) in connection_catalog(manifest) {
            if let ConnectionAssetTarget::LocalFile(path) = target {
                file_aliases
                    .entry(normalize_fs_key(&path))
                    .or_default()
                    .insert(alias);
            }
        }

        let explicit_depends: BTreeSet<String> = earlier
            .depends_on
            .iter()
            .map(|d| normalize_fs_key(d))
            .collect();

        let mut plans: BTreeMap<String, FileRebaselinePlan> = BTreeMap::new();
        for file_norm in mutated_files_norm {
            let reader_spellings: BTreeSet<String> = ea
                .reads
                .iter()
                .filter(|r| normalize_fs_key(r) == file_norm)
                .cloned()
                .collect();
            let earlier_reads = !reader_spellings.is_empty();
            let earlier_creates = ea.creates.iter().any(|c| normalize_fs_key(c) == file_norm);
            let earlier_changes = ea.changes.iter().any(|c| normalize_fs_key(c) == file_norm);
            if !earlier_reads && !earlier_creates && !earlier_changes {
                continue;
            }
            if earlier_creates {
                return None;
            }

            let aliases = file_aliases.get(&file_norm)?;
            if aliases.iter().any(|alias| indirect_needs.includes(alias)) {
                return None;
            }
            let writer_tables: BTreeSet<(String, String)> = wa
                .through_write_keys
                .iter()
                .filter(|(alias, _, _)| aliases.contains(alias))
                .map(|(_, s, t)| (s.clone(), t.clone()))
                .collect();
            if writer_tables.is_empty() {
                return None;
            }
            if earlier_changes {
                if !ea
                    .changes
                    .iter()
                    .filter(|c| normalize_fs_key(c) == file_norm)
                    .all(|c| self.mutates_existing_file(ea, c))
                {
                    return None;
                }
                let earlier_written: BTreeSet<(String, String)> = ea
                    .through_write_keys
                    .iter()
                    .filter(|(alias, _, _)| aliases.contains(alias))
                    .map(|(_, s, t)| (s.clone(), t.clone()))
                    .collect();
                if earlier_written.is_empty() || !earlier_written.is_disjoint(&writer_tables) {
                    return None;
                }
            }

            // When `earlier` reads `file_norm`, it is only safe to re-baseline if it is a
            // fully parsed SQL step with no whole-file `depends_on:` and provably disjoint
            // table reads across every spelling/alias of that file.
            let read_tables = if earlier_reads {
                if earlier.sql_file().is_none() || explicit_depends.contains(&file_norm) {
                    return None;
                }
                let read_tables: BTreeSet<(String, String)> = ea
                    .through_read_keys
                    .iter()
                    .filter(|(k, _)| normalize_fs_key(k) == file_norm)
                    .flat_map(|(_, keys)| keys.iter())
                    .filter(|(alias, _, _)| aliases.contains(alias))
                    .map(|(_, s, t)| (s.clone(), t.clone()))
                    .collect();
                if read_tables.is_empty() || !read_tables.is_disjoint(&writer_tables) {
                    return None;
                }
                read_tables
            } else {
                BTreeSet::new()
            };
            plans.insert(
                file_norm,
                FileRebaselinePlan {
                    reader_spellings,
                    read_tables,
                    writer_tables,
                },
            );
        }

        (!plans.is_empty()).then_some(plans)
    }
}

/// Whether a normalised written path `norm` of `kind` overlaps a declared normalised input path.
///
/// For `Pattern` writes, the static directory prefix is taken at the last `/` before the first
/// glob metacharacter (`*`, `?`, `[`) so a glob in the middle of a segment (such as
/// `build/part*/summary.csv`) checks its parent directory (`build`) rather than a truncated
/// segment (`build/part`). A pattern with no `/` before its first glob character (such as
/// `*.csv` or `part*/x`) has the Protocol root as its prefix and overlaps every relative input.
fn written_path_overlaps_input(norm: &str, kind: AssetKind, input_norm: &str) -> bool {
    if crate::manifest::normalized_paths_overlap(norm, input_norm) {
        return true;
    }
    if kind != AssetKind::Pattern {
        return false;
    }
    let Some(glob_idx) = norm.find(['*', '?', '[']) else {
        return false;
    };
    let before_glob = &norm[..glob_idx];
    match before_glob.rfind('/') {
        Some(0) => input_norm.starts_with('/'),
        Some(last_slash) => {
            crate::manifest::normalized_paths_overlap(&before_glob[..last_slash], input_norm)
        }
        None => !input_norm.starts_with('/'),
    }
}

fn check_written_path_against_inputs(
    who: &str,
    raw: &str,
    kind: AssetKind,
    normalized_inputs: &[(&str, String)],
) -> Result<()> {
    if !matches!(
        kind,
        AssetKind::File | AssetKind::Directory | AssetKind::Pattern
    ) {
        return Ok(());
    }
    let norm = crate::manifest::normalize_declared_path(raw);
    for (slot, input_norm) in normalized_inputs {
        if written_path_overlaps_input(&norm, kind, input_norm) {
            return Err(Error::ManifestValidation(format!(
                "{who}: written path '{raw}' conflicts with declared input \
                 inputs.{slot} ('{input_norm}') (an input comes from outside \
                 the Protocol)"
            )));
        }
    }
    Ok(())
}

pub(crate) fn normalize_fs_key(name: &str) -> String {
    crate::manifest::normalize_declared_path(name).to_lowercase()
}

/// Whether `(a, a_kind)` and `(b, b_kind)` name the same asset.
///
/// Two filesystem assets (`File`, `Directory`, `Pattern`) compare by normalised
/// lowercased path so `./build/out.csv` matches `build/out.csv` and `./sales` matches
/// `sales/`. Two non-filesystem assets (`Table`, `Remote`) compare by lowercased name.
/// A `Table` and a `File` match only when their raw lowercased names are identical, so a
/// `command:` step's bare `produces: [orders]` (classified as `File`) matches SQL table
/// `orders`, while an explicitly path-shaped `./orders` or a `Directory` like `./sales`
/// stays distinct from table `orders` / `sales`.
pub(crate) fn assets_match(a: &str, a_kind: AssetKind, b: &str, b_kind: AssetKind) -> bool {
    let is_fs = |k: AssetKind| {
        matches!(
            k,
            AssetKind::File | AssetKind::Directory | AssetKind::Pattern
        )
    };
    if is_fs(a_kind) && is_fs(b_kind) {
        normalize_fs_key(a) == normalize_fs_key(b)
    } else if a_kind == b_kind
        || matches!(
            (a_kind, b_kind),
            (AssetKind::Table, AssetKind::File)
                | (AssetKind::File, AssetKind::Table)
                | (AssetKind::Table, AssetKind::Pattern)
                | (AssetKind::Pattern, AssetKind::Table)
        )
    {
        a.to_lowercase() == b.to_lowercase()
    } else {
        false
    }
}

impl StepAssets {
    /// Whether this step creates an asset matching `(asset, kind)` by [`assets_match`].
    pub(crate) fn creates_matching(&self, asset: &str, kind: AssetKind) -> bool {
        self.creates.iter().any(|made| {
            let made_kind = self
                .declared_kind
                .get(made)
                .copied()
                .unwrap_or(AssetKind::Table);
            assets_match(made, made_kind, asset, kind)
        })
    }

    /// The entry in `self.produces` matching `(asset, kind)` by [`assets_match`], if any.
    pub(crate) fn produces_matching(&self, asset: &str, kind: AssetKind) -> Option<&String> {
        self.produces.iter().find(|produced| {
            let prod_kind = self
                .declared_kind
                .get(*produced)
                .copied()
                .unwrap_or(AssetKind::Table);
            assets_match(produced, prod_kind, asset, kind)
        })
    }

    /// Whether this step produces a `Directory` asset containing (or equal to) `read_asset`.
    pub(crate) fn produces_containing_directory(
        &self,
        read_asset: &str,
        read_kind: AssetKind,
    ) -> bool {
        if !matches!(
            read_kind,
            AssetKind::File | AssetKind::Directory | AssetKind::Pattern
        ) {
            return false;
        }
        let read_norm = normalize_fs_key(read_asset);
        self.produces.iter().any(|made| {
            self.declared_kind.get(made) == Some(&AssetKind::Directory)
                && asset_under_directory(&read_norm, &normalize_fs_key(made))
        })
    }

    /// Whether this step (running earlier than the reader) feeds `read_asset`:
    /// produces/contains it directly (`produces_or_contains`), creates a `Pattern`
    /// matching a `File` read (`creates_or_contains`), or creates an asset covered by a
    /// `Pattern` or `Directory` read (`creates_covered_by`).
    pub(crate) fn feeds_read(&self, read_asset: &str, read_kind: AssetKind) -> bool {
        self.produces_or_contains(read_asset, read_kind)
            || self.creates_or_contains(read_asset, read_kind)
            || !self.creates_covered_by(read_asset, read_kind).is_empty()
    }

    /// Whether this step produces `read_asset` directly (normalising filesystem paths so
    /// `./build/out.csv` and `build/out.csv` match), or produces a `Directory` asset
    /// containing `read_asset`.
    pub(crate) fn produces_or_contains(&self, read_asset: &str, read_kind: AssetKind) -> bool {
        self.set_or_contains(&self.produces, read_asset, read_kind)
    }

    /// Whether this step creates `read_asset` directly (normalising filesystem paths so
    /// `./build/out.csv` and `build/out.csv` match), creates a `Directory` asset containing
    /// `read_asset`, creates a `Pattern` asset matching a `File` read, or creates a wildcard
    /// `Table` pattern (from a `for_each` list block) matching a `Table` read (excluding
    /// in-place `changes`).
    pub(crate) fn creates_or_contains(&self, read_asset: &str, read_kind: AssetKind) -> bool {
        if self.set_or_contains(&self.creates, read_asset, read_kind) {
            return true;
        }
        if read_kind == AssetKind::File {
            let read_norm = normalize_fs_key(read_asset);
            let read_parts: Vec<&str> = read_norm.split('/').collect();
            if self.creates.iter().any(|made| {
                if self.declared_kind.get(made).copied() != Some(AssetKind::Pattern) {
                    return false;
                }
                let made_norm = normalize_fs_key(made);
                let pat_parts: Vec<&str> = made_norm.split('/').collect();
                crate::runner::pattern_matches(&pat_parts, &read_parts)
            }) {
                return true;
            }
        }
        let bare_table_like = read_kind == AssetKind::File
            && !read_asset.contains(['/', '\\'])
            && !read_asset.contains('.');
        if read_kind == AssetKind::Table || bare_table_like {
            let strip_main = |name: &str| {
                let lower = name.to_lowercase();
                lower.strip_prefix("main.").unwrap_or(&lower).to_string()
            };
            let read_key = strip_main(read_asset);
            return self.creates.iter().any(|made| {
                if !made.contains('*') {
                    return false;
                }
                let made_kind = self.declared_kind.get(made).copied();
                let is_table_pattern = made_kind == Some(AssetKind::Table)
                    || (read_kind == AssetKind::Table
                        && made_kind == Some(AssetKind::Pattern)
                        && !made.contains(['/', '\\']));
                if !is_table_pattern {
                    return false;
                }
                let made_key = strip_main(made);
                (made_key.contains('.') || !read_key.contains('.'))
                    && crate::asset_kind::component_patterns_meet(&made_key, &read_key)
            });
        }
        false
    }

    /// Created file/directory/pattern assets of this step that fall inside or overlap a
    /// `Pattern` or `Directory` read (`read_asset`) without matching the whole read via
    /// [`Self::creates_or_contains`].
    pub(crate) fn creates_covered_by(
        &self,
        read_asset: &str,
        read_kind: AssetKind,
    ) -> Vec<(String, AssetKind)> {
        let mut covered = Vec::new();
        match read_kind {
            AssetKind::Directory => {
                let read_norm = crate::manifest::normalize_declared_path(read_asset);
                for made in &self.creates {
                    let Some(made_kind) = self.declared_kind.get(made).copied() else {
                        continue;
                    };
                    let made_norm = crate::manifest::normalize_declared_path(made);
                    let matches = match made_kind {
                        AssetKind::File | AssetKind::Directory => {
                            asset_under_directory(made, read_asset)
                        }
                        AssetKind::Pattern => {
                            asset_under_directory(made, read_asset)
                                || crate::contract::pattern_can_match_under(&made_norm, &read_norm)
                        }
                        AssetKind::Table | AssetKind::Remote => false,
                    };
                    if matches {
                        covered.push((made_norm, made_kind));
                    }
                }
            }
            AssetKind::Pattern => {
                let read_norm = crate::manifest::normalize_declared_path(read_asset);
                let pat_parts: Vec<&str> = read_norm.split('/').collect();
                for made in &self.creates {
                    let made_kind = self
                        .declared_kind
                        .get(made)
                        .copied()
                        .unwrap_or(AssetKind::Table);
                    let made_norm = crate::manifest::normalize_declared_path(made);
                    match made_kind {
                        AssetKind::File => {
                            let path_parts: Vec<&str> = made_norm.split('/').collect();
                            if crate::runner::pattern_matches(&pat_parts, &path_parts) {
                                covered.push((made_norm, made_kind));
                            }
                        }
                        AssetKind::Directory => {
                            let path_parts: Vec<&str> = made_norm.split('/').collect();
                            if crate::runner::pattern_matches(&pat_parts, &path_parts)
                                || crate::contract::pattern_can_match_under(&read_norm, &made_norm)
                            {
                                covered.push((made_norm, made_kind));
                            }
                        }
                        AssetKind::Pattern => {
                            if crate::block::may_meet(&made_norm, &read_norm, false) {
                                covered.push((made_norm, made_kind));
                            }
                        }
                        AssetKind::Table | AssetKind::Remote => {}
                    }
                }
            }
            _ => {}
        }
        covered
    }

    fn set_or_contains(
        &self,
        set: &BTreeSet<String>,
        read_asset: &str,
        read_kind: AssetKind,
    ) -> bool {
        if set.contains(read_asset) {
            return true;
        }
        if !matches!(
            read_kind,
            AssetKind::File | AssetKind::Directory | AssetKind::Pattern
        ) {
            return false;
        }
        let read_norm = normalize_fs_key(read_asset);
        set.iter().any(|made| {
            let made_kind = self
                .declared_kind
                .get(made)
                .copied()
                .unwrap_or(AssetKind::Table);
            if !matches!(
                made_kind,
                AssetKind::File | AssetKind::Directory | AssetKind::Pattern
            ) {
                return false;
            }
            let made_norm = normalize_fs_key(made);
            made_norm == read_norm
                || (made_kind == AssetKind::Directory
                    && asset_under_directory(&read_norm, &made_norm))
        })
    }

    /// Whether this step can mutate the local Protocol database (tables, macros,
    /// indexes, types, sequences, schemas, `CALL`, unread SQL, or `command:` steps).
    pub(crate) fn mutates_local_database(&self) -> bool {
        self.mutates_local_database
            || !self.tracks_creates.is_empty()
            || self
                .creates
                .iter()
                .chain(&self.changes)
                .chain(&self.destroys)
                .any(|asset| {
                    self.declared_kind
                        .get(asset)
                        .copied()
                        .unwrap_or(AssetKind::Table)
                        == AssetKind::Table
                })
    }
}

/// Whether `read_asset` is located inside directory `dir_asset` (for example
/// `build/exported/t.csv` inside `build/exported`).
fn asset_under_directory(read_asset: &str, dir_asset: &str) -> bool {
    let read_norm = crate::manifest::normalize_declared_path(read_asset);
    let dir_norm = crate::manifest::normalize_declared_path(dir_asset);
    let dir_prefix = dir_norm.trim_end_matches('/');
    !dir_prefix.is_empty()
        && (read_norm == dir_prefix
            || read_norm
                .strip_prefix(dir_prefix)
                .is_some_and(|rest| rest.starts_with('/')))
}

/// Refuse any `sql:` lifecycle hook whose SQL path escapes the Protocol folder.
pub(crate) fn validate_hook_sql_paths(manifest: &Manifest, dir: &Path) -> Result<()> {
    for hook in [
        &manifest.hooks.on_init,
        &manifest.hooks.on_success,
        &manifest.hooks.on_failure,
        &manifest.hooks.on_exit,
    ]
    .into_iter()
    .flatten()
    {
        if let Some(sql_path) = hook.sql.as_deref() {
            crate::protocol_files::checked_sql_path(dir, sql_path)?;
        }
    }
    Ok(())
}

/// Refuse any `sql:` lifecycle hook (`on_init`, `on_success`, `on_failure`, `on_exit`) whose
/// written file, directory, pattern, or unresolved dynamic file write overlaps a declared
/// top-level `inputs:` path.
fn validate_hook_input_writes(
    manifest: &Manifest,
    dir: &Path,
    duckdb: Option<&Path>,
    normalized_inputs: &[(&str, String)],
) -> Result<()> {
    let hooks = [
        ("on_init", &manifest.hooks.on_init),
        ("on_success", &manifest.hooks.on_success),
        ("on_failure", &manifest.hooks.on_failure),
        ("on_exit", &manifest.hooks.on_exit),
    ];
    let mut connections: Option<ConnectionCatalog> = None;

    for (slot, hook_opt) in hooks {
        let Some(hook) = hook_opt else {
            continue;
        };
        let Some(sql_path) = hook.sql.as_deref() else {
            continue;
        };
        let full = crate::protocol_files::checked_sql_path(dir, sql_path)?;
        let Ok(sql_content) = std::fs::read_to_string(&full) else {
            continue;
        };
        let catalog = connections.get_or_insert_with(|| connection_catalog(manifest));
        // Lifecycle hooks run on the Protocol's own DuckDB database even when `engine:` is a
        // non-DuckDB runnable engine; keep `read_step_sql` only if an unvalidated manifest sets
        // `hook.connection`.
        let step_sql = if hook.connection.is_some() {
            match read_step_sql(manifest, hook, &sql_content, duckdb, catalog) {
                Ok(step_sql) => step_sql,
                Err(_) => continue,
            }
        } else if engine_is_runnable(&manifest.engine) {
            introspect::read_sql_with_connections(&sql_content, "duckdb", duckdb, catalog)
        } else {
            introspect::read_sql_for_engine_with(&sql_content, &manifest.engine, duckdb)
        };
        let assets = step_sql.merged();
        let written: BTreeSet<&str> = assets
            .outputs
            .iter()
            .chain(&assets.creates)
            .chain(&assets.changes)
            .map(String::as_str)
            .collect();
        let who = format!("hook {slot} '{}'", hook.name);
        if assets.has_unresolved_file_write {
            return Err(Error::ManifestValidation(format!(
                "{who}: writes a file whose destination cannot be determined statically, \
                 so arc cannot verify it stays outside declared inputs"
            )));
        }
        for raw in written {
            let kind = assets.kinds.get(raw).copied().unwrap_or(AssetKind::Table);
            check_written_path_against_inputs(&who, raw, kind, normalized_inputs)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{AssetOverride, Manifest, Step};
    use std::fs;

    /// Helper: create a SQL step.
    fn sql_step(name: &str, sql: &str) -> Step {
        Step {
            name: name.to_string(),
            sql: Some(sql.to_string()),
            description: None,
            stage: None,
            group: None,
            tags: Vec::new(),
            command: None,
            produces: vec![],
            depends_on: vec![],
            preconditions: vec![],
            op: None,
            with: None,
            output: None,
            retry: None,
            timeout_sec: None,
            check: None,
            measure: None,
            risk: None,
            severity: None,
            connection: None,
            extensions: vec![],
            secrets: vec![],
            steps: None,
            for_each: None,
            only_if: None,
            wait: None,
        }
    }

    /// Helper: create a command step with asset declarations.
    fn cmd_step_with_assets(
        name: &str,
        command: &str,
        produces: Vec<&str>,
        depends_on: Vec<&str>,
    ) -> Step {
        Step {
            name: name.to_string(),
            sql: None,
            description: None,
            stage: None,
            group: None,
            tags: Vec::new(),
            command: Some(command.to_string()),
            produces: produces.into_iter().map(String::from).collect(),
            depends_on: depends_on.into_iter().map(String::from).collect(),
            preconditions: vec![],
            op: None,
            with: None,
            output: None,
            retry: None,
            timeout_sec: None,
            check: None,
            measure: None,
            risk: None,
            severity: None,
            connection: None,
            extensions: vec![],
            secrets: vec![],
            steps: None,
            for_each: None,
            only_if: None,
            wait: None,
        }
    }

    /// Helper: create a bare command step (no assets).
    fn cmd_step(name: &str, command: &str) -> Step {
        Step {
            name: name.to_string(),
            sql: None,
            description: None,
            stage: None,
            group: None,
            tags: Vec::new(),
            command: Some(command.to_string()),
            produces: vec![],
            depends_on: vec![],
            preconditions: vec![],
            op: None,
            with: None,
            output: None,
            retry: None,
            timeout_sec: None,
            check: None,
            measure: None,
            risk: None,
            severity: None,
            connection: None,
            extensions: vec![],
            secrets: vec![],
            steps: None,
            for_each: None,
            only_if: None,
            wait: None,
        }
    }

    /// Helper: create an `op:` step with a typed `with:` config.
    fn op_step(name: &str, op_ref: &str, with: serde_yaml::Value) -> Step {
        Step {
            name: name.to_string(),
            sql: None,
            description: None,
            stage: None,
            group: None,
            tags: Vec::new(),
            command: None,
            produces: vec![],
            depends_on: vec![],
            preconditions: vec![],
            op: Some(op_ref.to_string()),
            with: Some(with),
            output: None,
            retry: None,
            timeout_sec: None,
            check: None,
            measure: None,
            risk: None,
            severity: None,
            connection: None,
            extensions: vec![],
            secrets: vec![],
            steps: None,
            for_each: None,
            only_if: None,
            wait: None,
        }
    }

    /// Helper: set up a project directory with SQL files and build the graph.
    fn build_graph(
        dir: &Path,
        steps: Vec<Step>,
        assets: HashMap<String, AssetOverride>,
        sql_files: &[(&str, &str)],
    ) -> AssetGraph {
        build_graph_for_engine("duckdb", dir, steps, assets, sql_files)
    }

    /// [`build_graph`] for a manifest whose `engine:` is `engine`.
    fn build_graph_for_engine(
        engine: &str,
        dir: &Path,
        steps: Vec<Step>,
        assets: HashMap<String, AssetOverride>,
        sql_files: &[(&str, &str)],
    ) -> AssetGraph {
        for (path, content) in sql_files {
            let full = dir.join(path);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(full, content).unwrap();
        }

        let mut manifest = Manifest::new_project("test");
        manifest.engine = engine.to_string();
        manifest.engine_version = None;
        *manifest.top_level_steps_mut() = steps;
        manifest.assets = assets;

        AssetGraph::build(&manifest, dir)
    }

    // A Protocol of an engine arc cannot run is read in that engine's dialect, by
    // sqlparser-rs alone: DuckDB is not asked, and the graph still joins the steps on what
    // they read and produce. (Before arc ran other engines this was any non-DuckDB engine;
    // a runnable one's `sql:` steps now run on its connection, read below.)
    #[test]
    fn an_unrunnable_engines_manifest_is_read_in_its_engines_dialect_without_duckdb() {
        let dir = tempfile::tempdir().unwrap();
        let graph = introspect::test_reading::with(
            |_| panic!("a step of an engine arc cannot run must not be read by DuckDB"),
            || {
                build_graph_for_engine(
                    "custom",
                    dir.path(),
                    vec![
                        sql_step("latest", "models/latest.sql"),
                        sql_step("paths", "models/paths.sql"),
                    ],
                    HashMap::new(),
                    &[
                        (
                            "models/latest.sql",
                            "CREATE TABLE latest AS\n\
                             SELECT DISTINCT k, CAST(v AS TEXT) AS v FROM raw_events;\n",
                        ),
                        (
                            "models/paths.sql",
                            "CREATE TABLE paths AS\nSELECT data AS p FROM latest;\n",
                        ),
                    ],
                )
            },
        );

        assert!(graph.unreadable.is_empty(), "{:?}", graph.unreadable);
        assert_eq!(
            graph.steps["latest"].produces,
            BTreeSet::from(["latest".to_string()])
        );
        assert_eq!(
            graph.steps["latest"].reads,
            BTreeSet::from(["raw_events".to_string()])
        );
        assert_eq!(
            graph.steps["paths"].produces,
            BTreeSet::from(["paths".to_string()])
        );
        assert_eq!(
            graph.steps["paths"].reads,
            BTreeSet::from(["latest".to_string()])
        );
    }

    // A runnable non-DuckDB engine's `sql:` steps run on its connection: each is read in
    // that engine's dialect without DuckDB, its tables are the connection's, and a step
    // reading a table an earlier step landed locally is refused.
    #[test]
    fn a_runnable_engines_sql_steps_are_read_in_its_dialect_on_its_connection() {
        let (_dir, manifest, built) = introspect::test_reading::with(
            |_| panic!("a passthrough step must not be read by DuckDB"),
            || {
                built_graph(
                    "name: t\nengine: postgres\nsteps:\n  \
                     - name: latest\n    sql: models/latest.sql\n  \
                     - name: paths\n    sql: models/paths.sql\n",
                    &[
                        (
                            "models/latest.sql",
                            "CREATE TABLE latest AS\n\
                             SELECT DISTINCT ON (k) k, v::text FROM raw_events;\n",
                        ),
                        (
                            "models/paths.sql",
                            "CREATE TABLE paths AS\n\
                             SELECT data\n#>> '{a,b}' AS p FROM latest;\n",
                        ),
                    ],
                )
            },
        );
        let graph = &built.graph;
        assert_eq!(built.graph.passthrough_refusals, Vec::<String>::new());
        assert_eq!(graph.steps["latest"].produces, names(&["latest"]));
        assert_eq!(graph.steps["latest"].reads, names(&["_engine.raw_events"]));
        assert_eq!(
            graph.steps["latest"].declared_kind["_engine.raw_events"],
            AssetKind::Remote
        );
        assert_eq!(
            graph.steps["latest"].declared_kind["latest"],
            AssetKind::Table
        );
        assert_eq!(graph.steps["paths"].reads, names(&["_engine.latest"]));

        let refused = graph
            .validate_passthrough_refs(&manifest)
            .unwrap_err()
            .to_string();
        for named in ["'paths'", "'latest'", "engine: duckdb", "connections:"] {
            assert!(refused.contains(named), "{named} missing: {refused}");
        }
    }

    // A list makes its items table on the block's node, and it is a local table like any
    // other: a later step on the connection that names it unqualified is refused.
    #[test]
    fn a_lists_items_table_is_a_local_table_to_a_passthrough_step() {
        let read = |sql: &str| {
            introspect::test_reading::with(
                |_| panic!("a passthrough step must not be read by DuckDB"),
                || {
                    built_graph(
                        "name: t\nengine: postgres\nsteps:\n  \
                         - name: b\n    for_each: { values: [x, y], key: k }\n    steps:\n      \
                         - name: inner\n        command: \"true\"\n  \
                         - name: after\n    sql: models/after.sql\n",
                        &[("models/after.sql", sql)],
                    )
                },
            )
        };
        let (_dir, manifest, built) = read("CREATE TABLE after AS SELECT * FROM b_items;\n");
        let refused = built
            .graph
            .validate_passthrough_refs(&manifest)
            .unwrap_err()
            .to_string();
        for named in ["'after'", "b_items", "'b'"] {
            assert!(refused.contains(named), "{named} missing: {refused}");
        }
        let (_dir, manifest, built) = read("CREATE TABLE after AS SELECT * FROM public.b_items;\n");
        built.graph.validate_passthrough_refs(&manifest).unwrap();
    }

    // The tables arc keeps its measures in are not graph assets for a check or a measure,
    // but a plain SQL step that reads one still reads it.
    #[test]
    fn a_checks_and_measures_reads_leave_out_arcs_own_tables() {
        let dir = tempfile::tempdir().unwrap();
        let mut check = sql_step("c", "");
        check.sql = None;
        check.check = Some("checks/c.sql".to_string());
        let mut measure = sql_step("m", "");
        measure.sql = None;
        measure.measure = Some("measures/m.sql".to_string());
        let plain = sql_step("p", "models/p.sql");
        let graph = build_graph(
            dir.path(),
            vec![check, measure, plain],
            HashMap::new(),
            &[
                ("checks/c.sql", "SELECT * FROM measures JOIN t ON true;"),
                (
                    "measures/m.sql",
                    "SELECT * FROM measure_history JOIN t ON true;",
                ),
                ("models/p.sql", "SELECT * FROM measures JOIN t ON true;"),
            ],
        );

        let c = &graph.steps["c"].reads;
        assert!(c.contains("t") && !c.contains("measures"), "{c:?}");
        let m = &graph.steps["m"].reads;
        assert!(m.contains("t") && !m.contains("measure_history"), "{m:?}");
        let p = &graph.steps["p"].reads;
        assert!(p.contains("t") && p.contains("measures"), "{p:?}");
    }

    // Inline queries (`only_if`, `wait`, `for_each`) separate arc's reserved check and
    // measure tables from ordinary tables only when the Protocol declares a check or a
    // measure: otherwise `measures` is an ordinary table of the Protocol's own.
    #[test]
    fn an_inline_querys_reads_separate_reserved_and_ordinary_tables_when_checks_exist() {
        let build = |extra_step: &str, only_if: &str| {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir_all(dir.path().join("models")).unwrap();
            fs::write(
                dir.path().join("models/inner.sql"),
                "CREATE TABLE out_t AS SELECT 1 AS id;\n",
            )
            .unwrap();
            fs::write(dir.path().join("models/extra.sql"), "SELECT 1 AS n;\n").unwrap();
            let yaml = format!(
                "name: inline_reserved\n\
                 engine: duckdb\n\
                 steps:\n\
                 {extra_step}\
                 {s2}- name: gate\n\
                 {s4}only_if: \"{only_if}\"\n\
                 {s4}steps:\n\
                 {s6}- name: inner\n\
                 {s8}sql: models/inner.sql\n",
                s2 = "  ",
                s4 = "    ",
                s6 = "      ",
                s8 = "        ",
            );
            let manifest = Manifest::from_yaml_str(&yaml).unwrap();
            AssetGraph::build(&manifest, dir.path())
        };

        // Protocol with a check (and no measure): reserved `measures` is tracked via
        // `reads_measures` and kept out of `reads`, while ordinary `orders` stays in `reads`.
        let with_check = build(
            "  - name: c\n    check: models/extra.sql\n    risk: check failed\n",
            "SELECT count(*) > 0 FROM measures JOIN orders ON true",
        );
        let gate = &with_check.steps["gate"];
        assert!(gate.reads_measures, "expected reads_measures with check");
        assert!(
            gate.reads.contains("orders") && !gate.reads.contains("measures"),
            "{:?}",
            gate.reads
        );

        // Protocol with a measure (and no check): `measure_history` is likewise kept apart
        // from ordinary `orders`.
        let with_measure = build(
            "  - name: m\n    measure: models/extra.sql\n",
            "SELECT count(*) > 0 FROM measure_history JOIN orders ON true",
        );
        let gate = &with_measure.steps["gate"];
        assert!(gate.reads_measures, "expected reads_measures with measure");
        assert!(
            gate.reads.contains("orders") && !gate.reads.contains("measure_history"),
            "{:?}",
            gate.reads
        );

        // Protocol with a check whose inline query reads only an ordinary table:
        // `reads_measures` stays false and the ordinary table is recorded in `reads`.
        let check_ordinary_only = build(
            "  - name: c\n    check: models/extra.sql\n    risk: check failed\n",
            "SELECT count(*) > 0 FROM orders",
        );
        let gate = &check_ordinary_only.steps["gate"];
        assert!(
            !gate.reads_measures,
            "ordinary table must not set reads_measures"
        );
        assert!(gate.reads.contains("orders"), "{:?}", gate.reads);

        // Protocol with neither check nor measure: `measures` is an ordinary table, not
        // treated as arc's reserved table.
        let without_checks = build("", "SELECT count(*) > 0 FROM measures JOIN orders ON true");
        let gate = &without_checks.steps["gate"];
        assert!(
            !gate.reads_measures,
            "without checks or measures, `measures` must not set reads_measures"
        );
        assert!(
            gate.reads.contains("orders") && gate.reads.contains("measures"),
            "{:?}",
            gate.reads
        );
    }

    // SQL steps auto-discover produced assets.
    #[test]
    fn test_sql_discovers_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![sql_step("load", "models/load.sql")],
            HashMap::new(),
            &[(
                "models/load.sql",
                "CREATE TABLE customers (id INT, name TEXT);",
            )],
        );

        let step = graph.steps.get("load").unwrap();
        assert!(step.produces.contains("customers"));
        assert!(graph.warnings.is_empty());
        // A bare CREATE TABLE target carries Table, not guessed from the name later.
        assert_eq!(step.declared_kind.get("customers"), Some(&AssetKind::Table));
    }

    // SQL introspection's kind survives into `declared_kind` end to end — a
    // `COPY … PARTITION_BY` target is a directory by the time it reaches the graph,
    // not by the time something later stats the filesystem.
    #[test]
    fn test_sql_copy_partition_by_kind_reaches_declared_kind() {
        // A `COPY`'s options are DuckDB's to parse: read from its recorded answers.
        use crate::introspect::test_reading;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_reading::with(test_reading::recorded, || {
            build_graph(
                dir.path(),
                vec![sql_step("export", "models/export.sql")],
                HashMap::new(),
                &[(
                    "models/export.sql",
                    "COPY orders TO 'build/orders' (FORMAT parquet, PARTITION_BY (year));",
                )],
            )
        });

        let step = graph.steps.get("export").unwrap();
        assert!(step.produces.contains("build/orders"));
        assert_eq!(
            step.declared_kind.get("build/orders"),
            Some(&AssetKind::Directory)
        );
    }

    // An operator's typed config carries kind into the graph exactly as SQL
    // introspection does — `archive_extract`'s pattern-only `dest:` lands as a
    // Directory, not guessed later from whether the path has a `/` in it.
    #[test]
    fn test_op_declared_kind_reaches_declared_kind() {
        let dir = tempfile::tempdir().unwrap();
        let with: serde_yaml::Value =
            serde_yaml::from_str("archive: build/in.zip\npattern: '\\.tsv$'\ndest: build/out")
                .unwrap();
        let graph = build_graph(
            dir.path(),
            vec![op_step("extract", "archive_extract", with)],
            HashMap::new(),
            &[],
        );

        let step = graph.steps.get("extract").unwrap();
        assert!(step.produces.contains("build/out"));
        assert_eq!(
            step.declared_kind.get("build/out"),
            Some(&AssetKind::Directory)
        );
        assert_eq!(
            step.declared_kind.get("build/in.zip"),
            Some(&AssetKind::File)
        );
    }

    // An explicit `produces:` entry with no operator or parser to consult falls
    // back to `default_kind_for_declared_name`: File, unless it's a glob.
    #[test]
    fn test_explicit_produces_falls_back_to_default_kind() {
        let dir = tempfile::tempdir().unwrap();
        let mut step = cmd_step("build", "make build");
        step.produces = vec!["build/out.bin".to_string(), "build/*.tmp".to_string()];
        let graph = build_graph(dir.path(), vec![step], HashMap::new(), &[]);

        let sa = graph.steps.get("build").unwrap();
        assert_eq!(
            sa.declared_kind.get("build/out.bin"),
            Some(&AssetKind::File)
        );
        assert_eq!(
            sa.declared_kind.get("build/*.tmp"),
            Some(&AssetKind::Pattern)
        );
    }

    // SQL steps auto-discover consumed assets.
    #[test]
    fn test_sql_discovers_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![sql_step("summary", "models/summary.sql")],
            HashMap::new(),
            &[(
                "models/summary.sql",
                "CREATE TABLE summary AS SELECT count(*) FROM customers JOIN orders ON customers.id = orders.cid;",
            )],
        );

        let step = graph.steps.get("summary").unwrap();
        assert!(step.produces.contains("summary"));
        assert!(step.reads.contains("customers"));
        assert!(step.reads.contains("orders"));
    }

    // INSERT INTO is recognised as an output.
    #[test]
    fn test_insert_into_output() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![sql_step("append", "models/append.sql")],
            HashMap::new(),
            &[(
                "models/append.sql",
                "INSERT INTO summary SELECT count(*) FROM customers;",
            )],
        );

        let step = graph.steps.get("append").unwrap();
        assert!(step.produces.contains("summary"));
        assert!(step.reads.contains("customers"));
    }

    // Command steps with produces/depends_on are included in graph.
    #[test]
    fn test_command_step_declared_assets() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![cmd_step_with_assets(
                "export",
                "duckdb db -c \"COPY ...\"",
                vec!["customers_csv"],
                vec!["customers"],
            )],
            HashMap::new(),
            &[],
        );

        let step = graph.steps.get("export").unwrap();
        assert!(step.produces.contains("customers_csv"));
        assert!(step.reads.contains("customers"));
    }

    // Top-level assets: section overrides inferred graph.
    #[test]
    fn test_override_adds_dependency() {
        let dir = tempfile::tempdir().unwrap();
        let mut assets = HashMap::new();
        assets.insert(
            "customers".to_string(),
            AssetOverride {
                produced_by: "load".to_string(),
                depends_on: vec!["raw_data".to_string(), "lookups".to_string()],
            },
        );

        let graph = build_graph(
            dir.path(),
            vec![sql_step("load", "models/load.sql")],
            assets,
            &[("models/load.sql", "CREATE TABLE customers (id INT);")],
        );

        let step = graph.steps.get("load").unwrap();
        assert!(step.produces.contains("customers"));
        // Override added these dependencies.
        assert!(step.reads.contains("raw_data"));
        assert!(step.reads.contains("lookups"));
    }

    // Dependency order violation is detected.
    #[test]
    fn test_dependency_order_violation() {
        let dir = tempfile::tempdir().unwrap();
        // Step order: summary runs BEFORE load-customers.
        // summary reads from customers, which load-customers creates.
        let graph = build_graph(
            dir.path(),
            vec![
                sql_step("summary", "models/summary.sql"),
                sql_step("load-customers", "models/load.sql"),
            ],
            HashMap::new(),
            &[
                (
                    "models/summary.sql",
                    "CREATE TABLE summary AS SELECT count(*) FROM customers;",
                ),
                (
                    "models/load.sql",
                    "CREATE TABLE customers (id INT, name TEXT);",
                ),
            ],
        );

        let step_order: Vec<String> = vec!["summary".into(), "load-customers".into()];
        let err = graph.validate_order(&step_order).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("summary"), "should name reader: {msg}");
        assert!(msg.contains("customers"), "should name asset: {msg}");
        assert!(
            msg.contains("load-customers"),
            "should name producer: {msg}"
        );
    }

    // A table function called with quoted identifiers records no input under its own
    // name, and the step is asked — once, naming the step and the function — for a
    // `depends_on:` and a `produces:`.
    #[test]
    fn test_unread_table_function_warns_once_naming_step_and_function() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![sql_step("train", "models/train.sql")],
            HashMap::new(),
            &[(
                "models/train.sql",
                // Two statements call the same function: still one warning.
                r#"CREATE TABLE fitted AS SELECT * FROM mlpack_random_forest_train("X", "Y", "params", "model");
                   CREATE TABLE refit AS SELECT * FROM mlpack_random_forest_train("X2", "Y", "params", "model");"#,
            )],
        );

        let step = graph.steps.get("train").unwrap();
        assert!(!step.reads.contains("mlpack_random_forest_train"));
        assert!(step.reads.is_empty(), "reads: {:?}", step.reads);
        assert!(step.produces.contains("fitted") && step.produces.contains("refit"));
        assert_eq!(graph.warnings.len(), 1, "warnings: {:?}", graph.warnings);
        let warning = &graph.warnings[0];
        assert!(
            warning.contains("step 'train'"),
            "names the step: {warning}"
        );
        assert!(
            warning.contains("'mlpack_random_forest_train'"),
            "names the function: {warning}"
        );
        assert!(
            warning
                .contains("`depends_on:` and `produces:` declare what the step reads and writes"),
            "asks for the declarations: {warning}"
        );
    }

    // With `depends_on:` and `produces:` declared, the step reads what it declared,
    // produces what it declared and what the SQL creates, and there is no warning.
    #[test]
    fn test_unread_table_function_with_declarations_reads_them_and_does_not_warn() {
        let dir = tempfile::tempdir().unwrap();
        let mut step = sql_step("train", "models/train.sql");
        step.depends_on = vec!["x".into(), "y".into(), "params".into()];
        step.produces = vec!["model".into()];
        let graph = build_graph(
            dir.path(),
            vec![step],
            HashMap::new(),
            &[(
                "models/train.sql",
                r#"CREATE TABLE fitted AS SELECT * FROM mlpack_random_forest_train("X", "Y", "params", "model");"#,
            )],
        );

        let step = graph.steps.get("train").unwrap();
        let reads: Vec<&str> = step.reads.iter().map(String::as_str).collect();
        assert_eq!(reads, ["params", "x", "y"]);
        let produces: Vec<&str> = step.produces.iter().map(String::as_str).collect();
        assert_eq!(produces, ["fitted", "model"]);
        assert!(graph.warnings.is_empty(), "warnings: {:?}", graph.warnings);
    }

    // Declaring one of the two, or an `assets:` entry the step produces, is an answer
    // too: arc asks, and does not keep asking once the step has been told anything.
    #[test]
    fn test_unread_table_function_with_any_declaration_does_not_warn() {
        let sql = r#"CREATE TABLE fitted AS SELECT * FROM mlpack_random_forest_train("X", "Y", "params", "model");"#;
        let mut depends_only = sql_step("train", "models/train.sql");
        depends_only.depends_on = vec!["x".into()];
        let mut produces_only = sql_step("train", "models/train.sql");
        produces_only.produces = vec!["model".into()];
        let by_assets_entry = sql_step("train", "models/train.sql");

        for (label, step, assets) in [
            ("depends_on only", depends_only, HashMap::new()),
            ("produces only", produces_only, HashMap::new()),
            (
                "assets: entry",
                by_assets_entry,
                HashMap::from([(
                    "model".to_string(),
                    AssetOverride {
                        produced_by: "train".to_string(),
                        depends_on: vec![],
                    },
                )]),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let graph = build_graph(dir.path(), vec![step], assets, &[("models/train.sql", sql)]);
            assert!(
                graph.warnings.is_empty(),
                "{label}: warnings {:?}",
                graph.warnings
            );
        }
    }

    // The declaration that silences the warning is the step's own: an `assets:` entry
    // another step produces, and a declaration on another step, leave this one asked.
    #[test]
    fn test_unread_table_function_warning_is_not_silenced_by_another_steps_declaration() {
        let dir = tempfile::tempdir().unwrap();
        let mut other = sql_step("other", "models/other.sql");
        other.produces = vec!["model".into()];
        other.depends_on = vec!["x".into()];
        let graph = build_graph(
            dir.path(),
            vec![other, sql_step("train", "models/train.sql")],
            HashMap::from([(
                "elsewhere".to_string(),
                AssetOverride {
                    produced_by: "other".to_string(),
                    depends_on: vec![],
                },
            )]),
            &[
                ("models/other.sql", "CREATE TABLE t AS SELECT 1;"),
                (
                    "models/train.sql",
                    r#"CREATE TABLE fitted AS SELECT * FROM mlpack_random_forest_train("X", "Y", "params", "model");"#,
                ),
            ],
        );

        assert_eq!(graph.warnings.len(), 1, "warnings: {:?}", graph.warnings);
        assert!(graph.warnings[0].contains("step 'train'"));
    }

    // Valid order passes validation.
    #[test]
    fn test_valid_order_passes() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![
                sql_step("load-customers", "models/load.sql"),
                sql_step("summary", "models/summary.sql"),
            ],
            HashMap::new(),
            &[
                (
                    "models/load.sql",
                    "CREATE TABLE customers (id INT, name TEXT);",
                ),
                (
                    "models/summary.sql",
                    "CREATE TABLE summary AS SELECT count(*) FROM customers;",
                ),
            ],
        );

        let step_order: Vec<String> = vec!["load-customers".into(), "summary".into()];
        graph.validate_order(&step_order).unwrap();
    }

    // The graph's own tests read with sqlparser-rs; these read DuckDB v2.0.1's parse, from
    // its recorded answers, as `arc run` reads a step by default.
    #[test]
    fn the_default_graph_reads_duckdbs_parse() {
        use crate::introspect::test_reading;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_reading::with(test_reading::recorded, || {
            build_graph(
                dir.path(),
                vec![sql_step("asof", "models/asof.sql")],
                HashMap::new(),
                &[(
                    "models/asof.sql",
                    "CREATE TABLE r AS SELECT * EXCLUDE (a) FROM t ASOF LEFT JOIN u USING (k);",
                )],
            )
        });
        let step = graph.steps.get("asof").unwrap();
        assert_eq!(step.produces, BTreeSet::from(["r".to_string()]));
        assert_eq!(
            step.reads,
            BTreeSet::from(["t".to_string(), "u".to_string()]),
            "DuckDB reads the ASOF join sqlparser-rs cannot parse"
        );
        assert_eq!(graph.warnings, [] as [String; 0]);
        assert_eq!(graph.unreadable, []);
    }

    #[test]
    fn a_step_duckdbs_answer_cannot_be_read_for_is_named() {
        use crate::duckdb_lineage::Refusal;
        use crate::introspect::test_reading;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_reading::with(
            |_| Err(Refusal::Unreadable("binder: m".to_string())),
            || {
                build_graph(
                    dir.path(),
                    vec![sql_step("load", "models/load.sql")],
                    HashMap::new(),
                    &[("models/load.sql", "CREATE TABLE r AS SELECT * FROM t;")],
                )
            },
        );
        assert_eq!(
            graph.unreadable,
            [UnreadableStep {
                step: "load".to_string(),
                file: "models/load.sql".to_string(),
                reason: "binder: m".to_string(),
            }]
        );
        assert_eq!(
            graph.unreadable[0].warning(),
            "arc read models/load.sql of step 'load' with its own parser, because DuckDB's \
             answer for it could not be read: binder: m"
        );
        let step = graph.steps.get("load").unwrap();
        assert!(
            step.reads.contains("t"),
            "sqlparser-rs read the step: {step:?}"
        );
    }

    // SQL no reader can read produces a warning naming the statement, and reads nothing.
    #[test]
    fn test_unparseable_sql_warns() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![sql_step("pivot", "models/pivot.sql")],
            HashMap::new(),
            &[("models/pivot.sql", "THIS IS NOT VALID SQL %%%")],
        );

        let step = graph.steps.get("pivot").unwrap();
        assert!(step.produces.is_empty(), "opaque step has no outputs");
        assert!(step.reads.is_empty(), "opaque step has no inputs");
        assert!(!graph.warnings.is_empty(), "should have a warning");
        assert_eq!(
            graph.warnings,
            [
                "could not read statement 1 of pivot (models/pivot.sql:1) \u{2014} treating it as \
              reading nothing"
            ],
            "the warning names the statement no reader could read"
        );
    }

    // Multi-step chain validates correctly.
    #[test]
    fn test_multi_step_chain() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![
                sql_step("step-a", "models/a.sql"),
                sql_step("step-b", "models/b.sql"),
                sql_step("step-c", "models/c.sql"),
            ],
            HashMap::new(),
            &[
                ("models/a.sql", "CREATE TABLE x (id INT);"),
                ("models/b.sql", "CREATE TABLE y AS SELECT * FROM x;"),
                ("models/c.sql", "CREATE TABLE z AS SELECT * FROM y;"),
            ],
        );

        // Correct order: a → b → c.
        let order: Vec<String> = vec!["step-a".into(), "step-b".into(), "step-c".into()];
        graph.validate_order(&order).unwrap();

        // Reversed B and C — C reads y before B produces it.
        let bad_order: Vec<String> = vec!["step-a".into(), "step-c".into(), "step-b".into()];
        let err = graph.validate_order(&bad_order).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("step-c"), "should name reader: {msg}");
        assert!(msg.contains("y"), "should name asset: {msg}");
    }

    // Bare command steps are opaque in the graph.
    #[test]
    fn test_opaque_command_step() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![
                sql_step("load", "models/load.sql"),
                cmd_step("notify", "echo done"),
                sql_step("summary", "models/summary.sql"),
            ],
            HashMap::new(),
            &[
                ("models/load.sql", "CREATE TABLE customers (id INT);"),
                (
                    "models/summary.sql",
                    "CREATE TABLE summary AS SELECT count(*) FROM customers;",
                ),
            ],
        );

        let notify = graph.steps.get("notify").unwrap();
        assert!(notify.produces.is_empty(), "opaque step has no outputs");
        assert!(notify.reads.is_empty(), "opaque step has no inputs");

        // The pipeline should still validate fine — the opaque step
        // doesn't participate in dependency checking.
        let order: Vec<String> = vec!["load".into(), "notify".into(), "summary".into()];
        graph.validate_order(&order).unwrap();
    }

    // Edge case: self-referencing step (reads and writes same table) is not a violation.
    #[test]
    fn test_self_reference_not_a_violation() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![sql_step("update-summary", "models/update.sql")],
            HashMap::new(),
            &[(
                "models/update.sql",
                "INSERT INTO summary SELECT count(*) FROM summary WHERE date > '2026-01-01';",
            )],
        );

        let step = graph.steps.get("update-summary").unwrap();
        assert!(step.produces.contains("summary"), "should produce summary");
        assert!(step.reads.contains("summary"), "should read summary");

        // Should NOT be flagged as a violation — self-reference is fine.
        let order: Vec<String> = vec!["update-summary".into()];
        graph.validate_order(&order).unwrap();
    }

    // A bare command step gives the graph no assets, and its order is valid.
    #[test]
    fn test_no_assets_graph() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![cmd_step("greet", "echo hello")],
            HashMap::new(),
            &[],
        );

        assert!(
            graph
                .steps
                .values()
                .all(|sa| sa.produces.is_empty() && sa.reads.is_empty()),
            "bare command step has no assets"
        );
        graph.validate_order(&["greet".to_string()]).unwrap();
    }

    // upstream_assets walks producers' reads to a fixed point, and stops on a cycle.
    #[test]
    fn test_upstream_assets_chain_and_cycle() {
        let set =
            |names: &[&str]| -> BTreeSet<String> { names.iter().map(|n| n.to_string()).collect() };
        let empty = || AssetGraph {
            steps: BTreeMap::new(),
            step_order: vec![],
            in_place_db_files: BTreeSet::new(),
            warnings: vec![],
            unreadable: vec![],
            passthrough_refusals: vec![],
        };
        let step = |produces: &[&str], reads: &[&str]| StepAssets {
            produces: set(produces),
            reads: set(reads),
            ..Default::default()
        };
        let mut graph = empty();
        graph.steps.insert("a".into(), step(&["x"], &[]));
        graph.steps.insert("b".into(), step(&["y"], &["x"]));
        graph.steps.insert("c".into(), step(&["z"], &["y"]));
        assert_eq!(graph.upstream_assets(&set(&["z"])), set(&["x", "y", "z"]));
        assert_eq!(graph.upstream_assets(&set(&["x"])), set(&["x"]));

        let mut cyclic = empty();
        cyclic.steps.insert("a".into(), step(&["p"], &["q"]));
        cyclic.steps.insert("b".into(), step(&["q"], &["p"]));
        assert_eq!(cyclic.upstream_assets(&set(&["p"])), set(&["p", "q"]));
    }

    // downstream_steps computes transitive downstream.
    #[test]
    fn test_v03_downstream_steps() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![
                sql_step("step-a", "models/a.sql"),
                sql_step("step-b", "models/b.sql"),
                sql_step("step-c", "models/c.sql"),
            ],
            HashMap::new(),
            &[
                ("models/a.sql", "CREATE TABLE x (id INT);"),
                ("models/b.sql", "CREATE TABLE y AS SELECT * FROM x;"),
                ("models/c.sql", "CREATE TABLE z AS SELECT * FROM y;"),
            ],
        );

        let downstream = graph.downstream_steps(&["step-a".into()]);
        assert!(
            downstream.contains(&"step-b".to_string()),
            "step-b depends on step-a's output"
        );
        assert!(
            downstream.contains(&"step-c".to_string()),
            "step-c transitively depends on step-a"
        );
    }

    // downstream_steps with opaque middle step — chain breaks.
    #[test]
    fn test_v03_downstream_opaque_breaks_chain() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![
                sql_step("step-a", "models/a.sql"),
                cmd_step("step-b", "echo transform"),
                sql_step("step-c", "models/c.sql"),
            ],
            HashMap::new(),
            &[
                ("models/a.sql", "CREATE TABLE x (id INT);"),
                ("models/c.sql", "CREATE TABLE z AS SELECT * FROM y;"),
            ],
        );

        // step-b is opaque (no produces/reads), so step-c doesn't transitively
        // depend on step-a through step-b.
        let downstream = graph.downstream_steps(&["step-a".into()]);
        // step-c reads 'y' which is not produced by step-a (step-a produces 'x'),
        // so step-c is NOT downstream of step-a in this graph.
        assert!(
            !downstream.contains(&"step-c".to_string()),
            "opaque middle step breaks propagation"
        );
    }

    // StepAssets gains internal and destroys, populated from SqlAssets.
    #[test]
    fn test_v03_step_assets_internal_from_cte() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![sql_step("transform", "models/transform.sql")],
            HashMap::new(),
            &[(
                "models/transform.sql",
                "WITH recent AS (SELECT * FROM orders WHERE date > '2026-01-01') SELECT * FROM recent;",
            )],
        );

        let step = graph.steps.get("transform").unwrap();
        assert!(
            step.internal.contains("recent"),
            "CTE name should be in step's internal set"
        );
        assert!(
            step.reads.contains("orders"),
            "real table should be in reads"
        );
        assert!(
            !step.reads.contains("recent"),
            "CTE name should NOT be in reads"
        );
    }

    // StepAssets destroys populated from DROP TABLE.
    #[test]
    fn test_v03_step_assets_destroys_from_drop() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![sql_step("cleanup", "models/cleanup.sql")],
            HashMap::new(),
            &[("models/cleanup.sql", "DROP TABLE old_data;")],
        );

        let step = graph.steps.get("cleanup").unwrap();
        assert!(
            step.destroys.contains("old_data"),
            "dropped table should be in step's destroys set"
        );
    }

    // validate_order ignores internal — CTE names don't cause false violations.
    #[test]
    fn test_v03_cte_name_no_false_violation() {
        let dir = tempfile::tempdir().unwrap();
        // step-A creates table `recent`, step-B uses WITH recent AS (...) which shadows the name.
        // validate_order should NOT flag this as a dependency violation.
        let graph = build_graph(
            dir.path(),
            vec![
                sql_step("step-b", "models/b.sql"),
                sql_step("step-a", "models/a.sql"),
            ],
            HashMap::new(),
            &[
                (
                    "models/b.sql",
                    "WITH recent AS (SELECT * FROM raw_data) CREATE TABLE summary AS SELECT * FROM recent;",
                ),
                ("models/a.sql", "CREATE TABLE recent (id INT);"),
            ],
        );

        // step-B runs before step-A. step-B's SQL has a CTE named 'recent' —
        // this should NOT trigger a violation even though step-A creates a table named 'recent'.
        let order: Vec<String> = vec!["step-b".into(), "step-a".into()];
        graph.validate_order(&order).unwrap();
    }

    // Round 6, ground 1's second requirement: no test anywhere in this repo loaded a
    // real shipping manifest through the case-collision gate before this one, which
    // is exactly why the gate could refuse one (the real edgar_gleif manifest — see
    // `validate_no_case_collisions`'s doc for the eight-collision shape it used to
    // trip) and nothing here would have gone red. Vendored copies of four manifests
    // from `open-analytics` live under `tests/fixtures/open_analytics/` (see `SOURCE.md`
    // for the sync commit and documented adjustments) so this is self-contained on CI,
    // which checks out only this repo. A future manifest edit — or a future narrowing of
    // this gate — that starts refusing a shape one of these four actually uses
    // reddens here.
    #[test]
    fn all_open_analytics_manifests_load_and_pass_the_case_collision_gate() {
        // (dataset name, arcform.yaml content, [(relative sql path, sql content)])
        type Fixture<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);
        let fixtures: &[Fixture] = &[
            (
                "gleif",
                include_str!("../tests/fixtures/open_analytics/gleif/arcform.yaml"),
                &[
                    (
                        "models/load.sql",
                        include_str!("../tests/fixtures/open_analytics/gleif/models/load.sql"),
                    ),
                    (
                        "models/package.sql",
                        include_str!("../tests/fixtures/open_analytics/gleif/models/package.sql"),
                    ),
                    (
                        "models/search.sql",
                        include_str!("../tests/fixtures/open_analytics/gleif/models/search.sql"),
                    ),
                ],
            ),
            (
                "naics",
                include_str!("../tests/fixtures/open_analytics/naics/arcform.yaml"),
                &[
                    (
                        "models/load.sql",
                        include_str!("../tests/fixtures/open_analytics/naics/models/load.sql"),
                    ),
                    (
                        "models/package.sql",
                        include_str!("../tests/fixtures/open_analytics/naics/models/package.sql"),
                    ),
                ],
            ),
            (
                "edgar",
                include_str!("../tests/fixtures/open_analytics/edgar/arcform.yaml"),
                &[
                    (
                        "models/load.sql",
                        include_str!("../tests/fixtures/open_analytics/edgar/models/load.sql"),
                    ),
                    (
                        "models/package.sql",
                        include_str!("../tests/fixtures/open_analytics/edgar/models/package.sql"),
                    ),
                ],
            ),
            (
                "edgar_gleif",
                include_str!("../tests/fixtures/open_analytics/edgar_gleif/arcform.yaml"),
                &[
                    (
                        "models/sec_entities.sql",
                        include_str!(
                            "../tests/fixtures/open_analytics/edgar_gleif/models/sec_entities.sql"
                        ),
                    ),
                    (
                        "models/load.sql",
                        include_str!(
                            "../tests/fixtures/open_analytics/edgar_gleif/models/load.sql"
                        ),
                    ),
                    (
                        "models/tier.sql",
                        include_str!(
                            "../tests/fixtures/open_analytics/edgar_gleif/models/tier.sql"
                        ),
                    ),
                    (
                        "models/splink_inputs.sql",
                        include_str!(
                            "../tests/fixtures/open_analytics/edgar_gleif/models/splink_inputs.sql"
                        ),
                    ),
                    (
                        "models/resolved.sql",
                        include_str!(
                            "../tests/fixtures/open_analytics/edgar_gleif/models/resolved.sql"
                        ),
                    ),
                    (
                        "models/package.sql",
                        include_str!(
                            "../tests/fixtures/open_analytics/edgar_gleif/models/package.sql"
                        ),
                    ),
                ],
            ),
        ];

        for (name, yaml, sql_files) in fixtures {
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join("arcform.yaml"), yaml).unwrap();
            for (path, content) in *sql_files {
                let full = dir.path().join(path);
                fs::create_dir_all(full.parent().unwrap()).unwrap();
                fs::write(full, content).unwrap();
            }

            let manifest = Manifest::load(dir.path())
                .unwrap_or_else(|e| panic!("{name}: manifest failed to load: {e}"));
            let graph = AssetGraph::build(&manifest, dir.path());
            assert!(
                graph.warnings.is_empty(),
                "{name}: unexpected asset-graph warnings (a step likely became opaque \
                 because a referenced SQL file did not vendor cleanly): {:?}",
                graph.warnings
            );
            graph.validate_no_case_collisions().unwrap_or_else(|e| {
                panic!("{name}: case-collision gate refused a real shipping manifest: {e}")
            });
        }
    }

    #[test]
    fn all_open_analytics_manifests_have_not_drifted_from_their_vendored_checksums() {
        let fixtures: &[(&str, &str, &str)] = &[
            (
                "gleif/arcform.yaml",
                include_str!("../tests/fixtures/open_analytics/gleif/arcform.yaml"),
                "70c6f717070a4fa57606c29c5d54d29c2eed1e6e58260ae5bbbe13773d716db6",
            ),
            (
                "gleif/models/load.sql",
                include_str!("../tests/fixtures/open_analytics/gleif/models/load.sql"),
                "2f454ada74311a92c430c0bc355d0db79ff8b62b3bd3af51b8b294757b4450a6",
            ),
            (
                "gleif/models/package.sql",
                include_str!("../tests/fixtures/open_analytics/gleif/models/package.sql"),
                "359276a8bb87c39636ae74703815b00b28e7da2be506c9da1526379beabef4f4",
            ),
            (
                "gleif/models/search.sql",
                include_str!("../tests/fixtures/open_analytics/gleif/models/search.sql"),
                "342e3a53dc6c94822786c2dde9cb698b8172d1d5097332120a09b8868adf162e",
            ),
            (
                "naics/arcform.yaml",
                include_str!("../tests/fixtures/open_analytics/naics/arcform.yaml"),
                "eb210f50a3bc5d2cf86cefad0e22eac314224aafa95e864c9d52e989ad0fc9e3",
            ),
            (
                "naics/models/load.sql",
                include_str!("../tests/fixtures/open_analytics/naics/models/load.sql"),
                "d0381b1c7ff893e726b25280f49e563c3306db11a2985874bc803622ca5625b7",
            ),
            (
                "naics/models/package.sql",
                include_str!("../tests/fixtures/open_analytics/naics/models/package.sql"),
                "46a70be4ad7ed9ba4f22490aae8c16af7021c68bc3101c9a01b1624b585e9965",
            ),
            (
                "edgar/arcform.yaml",
                include_str!("../tests/fixtures/open_analytics/edgar/arcform.yaml"),
                "b1d81abdcc574ddd5410d32f96897449e8c3b2eb311d7dbe243cc7fef9bbe5b8",
            ),
            (
                "edgar/models/load.sql",
                include_str!("../tests/fixtures/open_analytics/edgar/models/load.sql"),
                "5f46bb84a3ff3a7873cf4a02b09198c7c0b0621050606b1c90c8bef83ee48bd9",
            ),
            (
                "edgar/models/package.sql",
                include_str!("../tests/fixtures/open_analytics/edgar/models/package.sql"),
                "b5fff7c311ac52e5c74d4602ae230af79c37f15f7d1e6925efac143070069975",
            ),
            (
                "edgar_gleif/arcform.yaml",
                include_str!("../tests/fixtures/open_analytics/edgar_gleif/arcform.yaml"),
                "4fc9ddbdf09b324500eb10e35e99657d1fca2bd682b7a624cc8db28f694c16f2",
            ),
            (
                "edgar_gleif/models/sec_entities.sql",
                include_str!(
                    "../tests/fixtures/open_analytics/edgar_gleif/models/sec_entities.sql"
                ),
                "296223049072b164383aa6aa8278b1adfb98cb3ac63b178eaf9a5b4fe1f39efe",
            ),
            (
                "edgar_gleif/models/load.sql",
                include_str!("../tests/fixtures/open_analytics/edgar_gleif/models/load.sql"),
                "ca253d0a59e3b5db42ce569d7821aa95b178943e618075576a236bb8aa73b5f9",
            ),
            (
                "edgar_gleif/models/tier.sql",
                include_str!("../tests/fixtures/open_analytics/edgar_gleif/models/tier.sql"),
                "b4f9aedafa4a2d624b329e60569a05f42a76e10f6b6c272ba71d366df09786dd",
            ),
            (
                "edgar_gleif/models/splink_inputs.sql",
                include_str!(
                    "../tests/fixtures/open_analytics/edgar_gleif/models/splink_inputs.sql"
                ),
                "c07d4b99879c70da37e842ae1333c0c47e5636ac8a50b83c37e56a7ee600eb83",
            ),
            (
                "edgar_gleif/models/resolved.sql",
                include_str!("../tests/fixtures/open_analytics/edgar_gleif/models/resolved.sql"),
                "21b2c3a3bca4da44707727280b5188b0d86d7afcc3932c8bdb51952a0e03f9f1",
            ),
            (
                "edgar_gleif/models/edgar_gleif_model.json",
                include_str!(
                    "../tests/fixtures/open_analytics/edgar_gleif/models/edgar_gleif_model.json"
                ),
                "f4711a91c00a7595ad8b9898d098451188a3da74bd8a2d756947bd7ab59a1276",
            ),
            (
                "edgar_gleif/models/package.sql",
                include_str!("../tests/fixtures/open_analytics/edgar_gleif/models/package.sql"),
                "1bf34dc4da5eb055b2f5eee3da86e154e1e20c5bca85c280e2baefe1bde1ab38",
            ),
        ];

        for (path, content, expected_sha256) in fixtures {
            let actual = crate::state::content_hash(content.as_bytes());
            assert_eq!(
                &actual, expected_sha256,
                "{path}: vendored fixture content does not match its recorded SHA-256 — \
                 either the copy was edited directly (revert it and re-sync from \
                 open-analytics deliberately) or this assertion needs updating as part \
                 of a documented re-sync (see SOURCE.md)"
            );
        }
    }

    #[test]
    fn asset_graph_recognises_manifest_inputs_as_external_with_declared_kind() {
        let dir = tempfile::tempdir().unwrap();
        let sql_dir = dir.path().join("models");
        fs::create_dir_all(&sql_dir).unwrap();
        fs::write(
            sql_dir.join("load.sql"),
            "CREATE TABLE items AS SELECT * FROM read_parquet('build/parts');\n",
        )
        .unwrap();

        let yaml = "\
name: child
inputs:
  raw:
    path: build/raw.csv
  parts:
    path: build/parts
    kind: directory
steps:
  - name: prep
    command: echo ok
    depends_on: [build/raw.csv, build/parts]
    produces: [build/prepped.parquet]
  - name: load
    sql: models/load.sql
";
        let manifest = Manifest::from_yaml_str(yaml).unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());

        let prep = &graph.steps["prep"];
        assert!(prep.reads.contains("build/raw.csv"));
        assert!(prep.reads.contains("build/parts"));
        assert_eq!(
            prep.declared_kind.get("build/raw.csv"),
            Some(&AssetKind::File)
        );
        assert_eq!(
            prep.declared_kind.get("build/parts"),
            Some(&AssetKind::Directory)
        );

        let load = &graph.steps["load"];
        assert!(load.reads.contains("build/parts"));
        assert_eq!(
            load.declared_kind.get("build/parts"),
            Some(&AssetKind::Directory)
        );

        let step_order: Vec<String> = manifest
            .top_level_steps()
            .iter()
            .map(|s| s.name.clone())
            .collect();
        graph
            .validate_order(&step_order)
            .expect("manifest inputs must be accepted as external inputs");
    }

    /// The set of `names`, as a step's assets hold them.
    fn names(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    /// Write `files` and the manifest `yaml` into a new folder, and build its graph.
    fn built_graph(
        yaml: &str,
        files: &[(&str, &str)],
    ) -> (tempfile::TempDir, Manifest, BuiltAssetGraph) {
        let dir = tempfile::tempdir().unwrap();
        for (path, content) in files {
            let full = dir.path().join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, content).unwrap();
        }
        let manifest = Manifest::from_yaml_str(yaml).unwrap();
        let built = AssetGraph::build_with_sql(&manifest, dir.path(), None);
        (dir, manifest, built)
    }

    const TWO_REMOTES: &str = "connections:\n  \
         app_db:\n    type: postgres\n    host: db.example.com\n  \
         warehouse:\n    type: bigquery\n    database: analytics\n";

    // A DuckDB step joining one bare table name on the Protocol's database and on two
    // attached connections keeps the three apart: two remote assets and one local table,
    // with no case collision and no false dependency.
    #[test]
    fn same_bare_table_name_across_local_and_two_remote_connections() {
        let yaml = format!(
            "name: shop\n{TWO_REMOTES}steps:\n  \
             - name: load\n    sql: load.sql\n  \
             - name: joined\n    sql: joined.sql\n"
        );
        let (_dir, _, built) = built_graph(
            &yaml,
            &[
                ("load.sql", "CREATE TABLE orders AS SELECT 1 AS id;\n"),
                (
                    "joined.sql",
                    "CREATE TABLE joined AS SELECT * FROM App_Db.public.orders \
                     JOIN warehouse.raw.orders USING (id) JOIN orders USING (id);\n",
                ),
            ],
        );
        let graph = &built.graph;
        let joined = &graph.steps["joined"];
        assert_eq!(
            joined.reads,
            names(&["app_db.public.orders", "orders", "warehouse.raw.orders"])
        );
        assert_eq!(
            joined.declared_kind["app_db.public.orders"],
            AssetKind::Remote
        );
        assert_eq!(
            joined.declared_kind["warehouse.raw.orders"],
            AssetKind::Remote
        );
        assert_eq!(joined.declared_kind["orders"], AssetKind::Table);
        graph.validate_no_case_collisions().unwrap();
        let order: Vec<String> = vec!["load".into(), "joined".into()];
        graph.validate_order(&order).unwrap();
        // The local `orders` is the only edge: reordering the steps is refused on it.
        let reversed: Vec<String> = vec!["joined".into(), "load".into()];
        let refused = graph.validate_order(&reversed).unwrap_err().to_string();
        assert!(refused.contains("'orders'"), "{refused}");
    }

    // A DuckDB step writing to a read-write connection keeps the connection in the name
    // and records a remote asset, while what it reads locally stays a local table.
    #[test]
    fn remote_write_on_attached_catalog_preserves_qualifier_and_remote_kind() {
        let (_dir, _, built) = built_graph(
            "name: shop\nconnections:\n  app_db:\n    type: postgres\n    \
             read_only: false\nsteps:\n  - name: push\n    sql: push.sql\n",
            &[(
                "push.sql",
                "CREATE TABLE app_db.summary AS SELECT * FROM local_t;\n",
            )],
        );
        let push = &built.graph.steps["push"];
        assert_eq!(push.creates, names(&["app_db.summary"]));
        assert_eq!(push.declared_kind["app_db.summary"], AssetKind::Remote);
        assert_eq!(push.reads, names(&["local_t"]));
        assert_eq!(push.declared_kind["local_t"], AssetKind::Table);
    }

    // A table read through a local SQLite connection is that database file in the graph,
    // so the step that writes the file comes first and its rerun reaches the reader; the
    // statement still names the table it read.
    #[test]
    fn local_sqlite_connection_maps_read_to_file_asset_and_wires_upstream() {
        let (_dir, _, built) = built_graph(
            "name: shop\nconnections:\n  local_crm:\n    type: sqlite\n    \
             path: data/crm.sqlite\nsteps:\n  \
             - name: fetch\n    command: \"true\"\n    produces: [data/crm.sqlite]\n  \
             - name: load\n    sql: load.sql\n",
            &[(
                "load.sql",
                "CREATE TABLE customers AS SELECT * FROM local_crm.customers;\n",
            )],
        );
        let graph = &built.graph;
        let load = &graph.steps["load"];
        assert_eq!(load.reads, names(&["data/crm.sqlite"]));
        assert_eq!(load.declared_kind["data/crm.sqlite"], AssetKind::File);
        assert_eq!(load.creates, names(&["customers"]));
        assert_eq!(graph.downstream_steps(&["fetch".to_string()]), vec!["load"]);
        let refused = graph
            .validate_order(&["load".to_string(), "fetch".to_string()])
            .unwrap_err()
            .to_string();
        assert!(refused.contains("data/crm.sqlite"), "{refused}");
        let statement = &built.sql_steps["load"].statements[0];
        assert_eq!(
            statement.through_connections["data/crm.sqlite"],
            names(&["local_crm.customers"])
        );
    }

    // A DuckDB step calling a connection's passthrough function reads that connection,
    // and the call is not reported as a table function arc cannot read.
    #[test]
    fn direct_postgres_query_call_records_remote_asset_without_unread_warning() {
        let yaml = format!(
            "name: shop\n{TWO_REMOTES}  wh:\n    type: snowflake\n    host: acct\nsteps:\n  \
             - name: t\n    sql: t.sql\n  - name: s\n    sql: s.sql\n  - name: u\n    sql: u.sql\n"
        );
        let (_dir, _, built) = built_graph(
            &yaml,
            &[
                (
                    "t.sql",
                    "CREATE TABLE t AS SELECT * FROM postgres_query('app_db', 'SELECT 1');\n",
                ),
                (
                    "s.sql",
                    "CREATE TABLE s AS SELECT * FROM \
                     snowflake_query('SELECT 1', '__arc_conn_wh');\n",
                ),
                (
                    "u.sql",
                    "CREATE TABLE u AS SELECT * FROM postgres_query('elsewhere', 'SELECT 1');\n",
                ),
            ],
        );
        let graph = &built.graph;
        assert_eq!(graph.steps["t"].reads, names(&["app_db:"]));
        assert_eq!(graph.steps["t"].declared_kind["app_db:"], AssetKind::Remote);
        assert_eq!(graph.steps["s"].reads, names(&["wh:"]));
        // A connection the Protocol does not declare is still a call arc cannot read.
        assert!(graph.steps["u"].reads.is_empty());
        let unread: Vec<&String> = graph
            .warnings
            .iter()
            .filter(|w| w.contains("calls the table function"))
            .collect();
        assert_eq!(unread.len(), 1, "{:?}", graph.warnings);
        assert!(unread[0].contains("step 'u'"), "{unread:?}");
    }

    // A step on a connection lands its query's result as a local table: the step's name
    // for a bare query, the CREATE TABLE target otherwise. What it reads is on the
    // connection, and a query naming no table still reads the connection.
    #[test]
    fn passthrough_step_graph_outputs_local_table_and_prefixed_remote_reads() {
        let yaml = format!(
            "name: shop\n{TWO_REMOTES}  local_crm:\n    type: sqlite\n    path: data/crm.sqlite\n\
             steps:\n  \
             - name: recent_orders\n    sql: recent.sql\n    connection: app_db\n  \
             - name: one\n    sql: one.sql\n    connection: app_db\n  \
             - name: copied\n    sql: copied.sql\n    connection: app_db\n  \
             - name: crm\n    sql: crm.sql\n    connection: local_crm\n"
        );
        let (_dir, _, built) = introspect::test_reading::with(
            |_| panic!("a passthrough step must not be read by DuckDB"),
            || {
                built_graph(
                    &yaml,
                    &[
                        ("recent.sql", "SELECT * FROM orders;\n"),
                        ("one.sql", "SELECT 1\n"),
                        (
                            "copied.sql",
                            "-- comment\nCREATE OR REPLACE TABLE analytics.Recent_Copy AS \
                             WITH base AS (SELECT * FROM public.orders) SELECT * FROM base;\n",
                        ),
                        ("crm.sql", "SELECT * FROM customers;\n"),
                    ],
                )
            },
        );
        assert_eq!(built.graph.passthrough_refusals, Vec::<String>::new());
        let graph = &built.graph;
        let recent = &graph.steps["recent_orders"];
        assert_eq!(recent.produces, names(&["recent_orders"]));
        assert_eq!(recent.declared_kind["recent_orders"], AssetKind::Table);
        assert_eq!(recent.reads, names(&["app_db.orders"]));
        assert_eq!(recent.declared_kind["app_db.orders"], AssetKind::Remote);

        assert_eq!(graph.steps["one"].produces, names(&["one"]));
        assert_eq!(graph.steps["one"].reads, names(&["app_db:"]));
        assert_eq!(
            graph.steps["one"].declared_kind["app_db:"],
            AssetKind::Remote
        );

        let copied = &graph.steps["copied"];
        assert_eq!(copied.produces, names(&["recent_copy"]));
        assert_eq!(copied.declared_case["recent_copy"], names(&["Recent_Copy"]));
        assert_eq!(copied.reads, names(&["app_db.public.orders"]));

        let crm = &graph.steps["crm"];
        assert_eq!(crm.reads, names(&["data/crm.sqlite"]));
        assert_eq!(crm.declared_kind["data/crm.sqlite"], AssetKind::File);
        assert_eq!(
            built.sql_steps["crm"].statements[0].through_connections["data/crm.sqlite"],
            names(&["local_crm.customers"])
        );
    }

    // A MySQL passthrough step whose file combines a leading UTF-8 BOM and an opening
    // version hint still lands its table and records its remote table read.
    #[test]
    fn mysql_passthrough_step_with_bom_and_version_hint_keeps_lineage() {
        let yaml = "name: orders_pipeline\nconnections:\n  shop:\n    type: mysql\n    host: db.internal\n\
                    steps:\n  \
                    - name: whole_hint\n    sql: whole.sql\n    connection: shop\n  \
                    - name: open_hint\n    sql: open.sql\n    connection: shop\n";
        let (_dir, _, built) = introspect::test_reading::with(
            |_| panic!("a passthrough step must not be read by DuckDB"),
            || {
                built_graph(
                    yaml,
                    &[
                        ("whole.sql", "\u{feff}/*!50000 SELECT id FROM orders */"),
                        ("open.sql", "\u{feff}/*! SELECT */ id FROM orders"),
                    ],
                )
            },
        );
        assert!(built.graph.passthrough_refusals.is_empty());
        assert!(built.graph.warnings.is_empty());
        for step in ["whole_hint", "open_hint"] {
            let assets = &built.graph.steps[step];
            assert_eq!(assets.produces, names(&[step]), "{step}");
            assert_eq!(assets.reads, names(&["shop.orders"]), "{step}");
            assert_eq!(
                assets.declared_kind.get("shop.orders"),
                Some(&AssetKind::Remote),
                "{step}"
            );
            assert_eq!(built.sql_steps[step].statements.len(), 1, "{step}");
            assert!(built.sql_steps[step].unread.is_empty(), "{step}");
        }
    }

    // A step on a connection whose SQL is not one query arc can send there is refused by
    // name when the graph is built, not graphed as reading nothing.
    #[test]
    fn a_passthrough_step_holding_a_write_is_refused_by_name() {
        let yaml = format!(
            "name: shop\n{TWO_REMOTES}steps:\n  \
             - name: wipe\n    sql: wipe.sql\n    connection: app_db\n"
        );
        let (dir, manifest, built) = built_graph(&yaml, &[("wipe.sql", "DELETE FROM orders;\n")]);
        assert!(!built.sql_steps.contains_key("wipe"));
        // Every command builds the graph through `build`, and the refusal travels with it.
        let graph = AssetGraph::build(&manifest, dir.path());
        assert_eq!(graph.passthrough_refusals.len(), 1);
        assert!(
            graph.passthrough_refusals[0].starts_with("step 'wipe':"),
            "{:?}",
            graph.passthrough_refusals
        );
        assert!(graph.steps["wipe"].produces.is_empty());
    }

    // Under a top-level non-DuckDB engine, a later step reading a table an earlier step
    // landed locally is refused, whatever its case: it runs on the remote engine, where
    // that table does not exist.
    #[test]
    fn top_level_non_duckdb_multi_step_referencing_local_table_is_refused() {
        let (_dir, manifest, built) = built_graph(
            "name: shop\nengine: postgres\nsteps:\n  \
             - name: raw_orders\n    sql: raw.sql\n  \
             - name: totals\n    sql: totals.sql\n",
            &[
                ("raw.sql", "SELECT * FROM orders;\n"),
                ("totals.sql", "SELECT count(*) FROM RAW_ORDERS;\n"),
            ],
        );
        let refused = built
            .graph
            .validate_passthrough_refs(&manifest)
            .unwrap_err()
            .to_string();
        assert_eq!(
            refused,
            "invalid manifest: step 'totals' runs its query on connection '_engine' and \
             names the table 'raw_orders', which step 'raw_orders' lands in the Protocol's \
             own DuckDB database; a step on a connection runs there and cannot see local \
             tables. If you mean the connection's own table, qualify it (for example \
             public.raw_orders) or rename the landing step; if you mean the local table, \
             read it from a DuckDB SQL step under engine: duckdb with the connection \
             declared under connections: (for example connections.postgres), which reads \
             its tables as postgres.<table>"
        );
    }

    // On a declared connection the advice names that connection; a schema-qualified name
    // is the connection's own table and passes where the bare name is refused.
    #[test]
    fn a_bare_name_is_refused_on_a_declared_connection_and_a_qualified_one_passes() {
        let yaml = format!(
            "name: shop\n{TWO_REMOTES}steps:\n  \
             - name: orders\n    sql: orders.sql\n    connection: app_db\n  \
             - name: totals\n    sql: totals.sql\n    connection: app_db\n"
        );
        let guard = |totals: &str| {
            let (_dir, manifest, built) = built_graph(
                &yaml,
                &[
                    ("orders.sql", "SELECT * FROM orders;\n"),
                    ("totals.sql", totals),
                ],
            );
            built.graph.validate_passthrough_refs(&manifest)
        };
        let refused = guard("SELECT count(*) FROM orders;\n")
            .unwrap_err()
            .to_string();
        assert!(
            refused.ends_with(
                "with the connection under connections:, which reads its tables as \
                 app_db.<table>"
            ),
            "{refused}"
        );
        assert!(refused.contains("step 'totals'") && refused.contains("step 'orders'"));
        guard("SELECT count(*) FROM public.orders;\n").unwrap();
    }

    // Independent extracts pass the guard, and so does a DuckDB step reading what a step
    // on a connection landed: only a query sent to a connection is held to it.
    #[test]
    fn independent_extracts_and_local_transforms_pass_the_passthrough_guard() {
        let yaml = format!(
            "name: shop\n{TWO_REMOTES}steps:\n  \
             - name: raw_orders\n    sql: raw.sql\n    connection: app_db\n  \
             - name: raw_items\n    sql: items.sql\n    connection: app_db\n  \
             - name: totals\n    sql: totals.sql\n"
        );
        let (_dir, manifest, built) = built_graph(
            &yaml,
            &[
                ("raw.sql", "SELECT * FROM orders;\n"),
                ("items.sql", "SELECT * FROM public.raw_orders;\n"),
                (
                    "totals.sql",
                    "CREATE TABLE totals AS SELECT count(*) FROM raw_orders;\n",
                ),
            ],
        );
        built.graph.validate_passthrough_refs(&manifest).unwrap();
        assert_eq!(built.graph.steps["totals"].reads, names(&["raw_orders"]));
    }

    // A check or measure is DuckDB SQL on a runnable Protocol, whatever its engine, so it
    // is read by DuckDB; on an engine arc cannot run it keeps that engine's dialect.
    #[test]
    fn a_check_is_read_as_duckdb_sql_on_a_runnable_engine_only() {
        let yaml = |engine: &str| {
            format!(
                "name: shop\nengine: {engine}\nsteps:\n  \
                 - name: c\n    check: c.sql\n    risk: none missing\n"
            )
        };
        let files = [("c.sql", "SELECT * FROM orders WHERE id IS NULL;\n")];
        let asked = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = asked.clone();
        introspect::test_reading::with(
            move |_| {
                seen.set(seen.get() + 1);
                Err(crate::duckdb_lineage::Refusal::Unreadable("asked".into()))
            },
            || {
                let (_dir, _, built) = built_graph(&yaml("postgres"), &files);
                assert_eq!(built.graph.unreadable.len(), 1, "DuckDB was not asked");
                let (_dir, _, built) = built_graph(&yaml("custom"), &files);
                assert!(built.graph.unreadable.is_empty());
                assert_eq!(built.graph.steps["c"].reads, names(&["orders"]));
            },
        );
        assert_eq!(asked.get(), 1);
    }

    #[test]
    fn validate_no_input_writes_refuses_sql_and_pattern_overlaps_but_allows_reads_and_tables() {
        // 1. SQL COPY writing a file inside a directory input is refused.
        let (dir, manifest, built) = built_graph(
            "name: sql_dir_write\ninputs:\n  parts:\n    path: build/parts\n    kind: directory\nsteps:\n  - name: write_inside\n    sql: models/write.sql\n",
            &[(
                "models/write.sql",
                "COPY (SELECT 1 AS x) TO 'build/parts/summary.csv';\n",
            )],
        );
        let err = built
            .graph
            .validate_no_input_writes(&manifest, dir.path(), None)
            .expect_err("SQL COPY into input directory must be refused");
        assert!(
            matches!(err, Error::ManifestValidation(_)),
            "expected ManifestValidation, got {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("write_inside")
                && msg.contains("build/parts/summary.csv")
                && msg.contains("inputs.parts"),
            "{msg}"
        );

        // 2. SQL partitioned directory write targeting the exact input directory is refused.
        let (dir, manifest, built) = introspect::test_reading::with(
            introspect::test_reading::recorded,
            || {
                built_graph(
                    "name: sql_partition_write\ninputs:\n  orders:\n    path: build/orders/\n    kind: directory\nsteps:\n  - name: write_dir\n    sql: models/write.sql\n",
                    &[(
                        "models/write.sql",
                        "COPY orders TO 'build/orders' (FORMAT parquet, PARTITION_BY (year));",
                    )],
                )
            },
        );
        assert_eq!(
            built.graph.steps["write_dir"]
                .declared_kind
                .get("build/orders"),
            Some(&AssetKind::Directory)
        );
        let msg = built
            .graph
            .validate_no_input_writes(&manifest, dir.path(), None)
            .expect_err("SQL PARTITION_BY onto input directory must be refused")
            .to_string();
        assert!(
            msg.contains("write_dir")
                && msg.contains("build/orders")
                && msg.contains("inputs.orders"),
            "{msg}"
        );

        // 2b. Non-normalised SQL write path (./ and ..) overlapping an input is refused.
        let (dir, manifest, built) = built_graph(
            "name: sql_unnorm_write\ninputs:\n  parts:\n    path: build/parts\n    kind: directory\nsteps:\n  - name: write_unnorm\n    sql: models/write.sql\n",
            &[(
                "models/write.sql",
                "COPY (SELECT 1 AS x) TO './build/parts/sub/../summary.csv';\n",
            )],
        );
        let msg = built
            .graph
            .validate_no_input_writes(&manifest, dir.path(), None)
            .expect_err("unnormalised SQL write into input directory must be refused")
            .to_string();
        assert!(
            msg.contains("write_unnorm")
                && msg.contains("./build/parts/sub/../summary.csv")
                && msg.contains("inputs.parts"),
            "{msg}"
        );

        // 3. Pattern produces overlapping a directory input or a file inside its static prefix is refused.
        let (dir, manifest, built) = built_graph(
            "name: pattern_write\ninputs:\n  part_a:\n    path: build/parts/a.csv\nsteps:\n  - name: emit_glob\n    command: echo ok\n    produces: [build/parts/*.csv]\n",
            &[],
        );
        let msg = built
            .graph
            .validate_no_input_writes(&manifest, dir.path(), None)
            .expect_err("pattern write whose static prefix covers an input file must be refused")
            .to_string();
        assert!(
            msg.contains("emit_glob")
                && msg.contains("build/parts/*.csv")
                && msg.contains("inputs.part_a"),
            "{msg}"
        );

        // 3b. Pattern with glob mid-segment cuts prefix at the preceding '/' so `build/part*/summary.csv`
        // conflicts with `build/parts`, while an unrelated prefix (`build/other/*.csv`) stays allowed.
        let (dir, manifest, built) = built_graph(
            "name: pattern_mid_segment\ninputs:\n  parts:\n    path: build/parts\n    kind: directory\nsteps:\n  - name: emit_mid_glob\n    command: echo ok\n    produces: [build/part*/summary.csv]\n",
            &[],
        );
        let msg = built
            .graph
            .validate_no_input_writes(&manifest, dir.path(), None)
            .expect_err("pattern mid-segment prefix must conflict with build/parts")
            .to_string();
        assert!(
            msg.contains("emit_mid_glob")
                && msg.contains("build/part*/summary.csv")
                && msg.contains("inputs.parts"),
            "{msg}"
        );

        let (dir, manifest, built) = built_graph(
            "name: pattern_root_glob\ninputs:\n  raw:\n    path: data.csv\nsteps:\n  - name: emit_root_glob\n    command: echo ok\n    produces: ['*.csv']\n",
            &[],
        );
        let msg = built
            .graph
            .validate_no_input_writes(&manifest, dir.path(), None)
            .expect_err("root-level glob pattern must conflict with root-level input")
            .to_string();
        assert!(
            msg.contains("emit_root_glob") && msg.contains("*.csv") && msg.contains("inputs.raw"),
            "{msg}"
        );

        let (dir, manifest, built) = built_graph(
            "name: pattern_first_seg_glob\ninputs:\n  raw:\n    path: data.csv\nsteps:\n  - name: emit_first_seg_glob\n    command: echo ok\n    produces: ['part*/x.csv']\n",
            &[],
        );
        let msg = built
            .graph
            .validate_no_input_writes(&manifest, dir.path(), None)
            .expect_err("first-segment glob pattern must conflict with relative input")
            .to_string();
        assert!(
            msg.contains("emit_first_seg_glob")
                && msg.contains("part*/x.csv")
                && msg.contains("inputs.raw"),
            "{msg}"
        );

        let (dir, manifest, built) = built_graph(
            "name: pattern_disjoint\ninputs:\n  parts:\n    path: build/parts\n    kind: directory\nsteps:\n  - name: emit_other\n    command: echo ok\n    produces: [build/other/*.csv]\n",
            &[],
        );
        built
            .graph
            .validate_no_input_writes(&manifest, dir.path(), None)
            .expect("disjoint pattern write must be allowed");

        // 4. SQL reading from an input directory (and writing elsewhere) and SQL tables stay allowed.
        let (dir, manifest, built) = built_graph(
            "name: allowed_reads\ninputs:\n  parts:\n    path: build/parts/\n    kind: directory\nsteps:\n  - name: read_and_export\n    sql: models/read.sql\n",
            &[(
                "models/read.sql",
                "CREATE OR REPLACE TABLE parts AS SELECT * FROM read_csv('build/parts/*.csv');\n\
                 COPY (SELECT * FROM parts) TO 'build/out.parquet' (FORMAT parquet);\n",
            )],
        );
        built
            .graph
            .validate_no_input_writes(&manifest, dir.path(), None)
            .expect("reading under an input directory and writing elsewhere must be allowed");
    }

    #[test]
    fn validate_no_input_writes_checks_sql_lifecycle_hooks_and_allows_hook_reads() {
        for slot in ["on_init", "on_success", "on_failure", "on_exit"] {
            let yaml = format!(
                "\
name: hook_write_{slot}
inputs:
  parts:
    path: build/parts
    kind: directory
hooks:
  {slot}:
    name: hook_step
    sql: hooks/write.sql
steps:
  - name: ok
    command: echo ok
"
            );
            let (dir, manifest, built) = built_graph(
                &yaml,
                &[(
                    "hooks/write.sql",
                    "COPY (SELECT 1 AS x) TO 'build/parts/summary.csv';\n",
                )],
            );
            let msg = built
                .graph
                .validate_no_input_writes(&manifest, dir.path(), None)
                .expect_err("SQL hook writing into input directory must be refused")
                .to_string();
            assert!(
                msg.contains(slot)
                    && msg.contains("hook_step")
                    && msg.contains("build/parts/summary.csv")
                    && msg.contains("inputs.parts"),
                "{msg}"
            );
        }

        // Hook reading under an input directory and writing elsewhere stays allowed.
        let (dir, manifest, built) = built_graph(
            "\
name: hook_read_ok
inputs:
  parts:
    path: build/parts/
    kind: directory
hooks:
  on_success:
    name: summarize
    sql: hooks/summarize.sql
steps:
  - name: ok
    command: echo ok
",
            &[(
                "hooks/summarize.sql",
                "CREATE OR REPLACE TABLE seen AS SELECT * FROM read_csv('build/parts/*.csv');\n\
                 COPY (SELECT count(*) AS n FROM seen) TO 'build/summary.parquet' (FORMAT parquet);\n",
            )],
        );
        built
            .graph
            .validate_no_input_writes(&manifest, dir.path(), None)
            .expect("SQL hook reading under an input and writing elsewhere must be allowed");

        // Escaping hook SQL path is refused even when `inputs:` is empty.
        let (dir, manifest, built) = built_graph(
            "\
name: hook_escape_no_inputs
hooks:
  on_init:
    name: init_hook
    sql: ../outside.sql
steps:
  - name: ok
    command: echo ok
",
            &[],
        );
        let err = built
            .graph
            .validate_no_input_writes(&manifest, dir.path(), None)
            .expect_err("escaping hook SQL path must be refused even without inputs:")
            .to_string();
        assert!(err.contains("outside"), "{err}");

        // Unresolved dynamic file write inside a SQL hook is refused when `inputs:` is set.
        let (dir, manifest, built) = built_graph(
            "\
name: hook_unresolved_write
inputs:
  raw:
    path: raw/
    kind: directory
hooks:
  on_success:
    name: bad_hook
    sql: hooks/bad.sql
steps:
  - name: ok
    command: echo ok
",
            &[("hooks/bad.sql", "COPY orders TO PROGRAM 'cat';\n")],
        );
        let err = built
            .graph
            .validate_no_input_writes(&manifest, dir.path(), None)
            .expect_err("unresolved file write in SQL hook must be refused with inputs:")
            .to_string();
        assert!(
            err.contains("bad_hook") && err.contains("statically"),
            "{err}"
        );
    }

    #[test]
    fn downstream_steps_propagates_through_whole_database_and_produced_directory() {
        let mut graph = AssetGraph {
            steps: BTreeMap::new(),
            step_order: vec![
                "make_t".to_string(),
                "export_db".to_string(),
                "consume_csv".to_string(),
            ],
            in_place_db_files: BTreeSet::new(),
            warnings: Vec::new(),
            unreadable: Vec::new(),
            passthrough_refusals: Vec::new(),
        };

        let mut make_t = StepAssets::default();
        make_t.record_created("t", AssetKind::Table);
        graph.steps.insert("make_t".to_string(), make_t);

        let mut export_db = StepAssets {
            reads_whole_database: true,
            ..StepAssets::default()
        };
        export_db.record_created("build/exported", AssetKind::Directory);
        graph.steps.insert("export_db".to_string(), export_db);

        let mut consume_csv = StepAssets::default();
        StepAssets::record(
            &mut consume_csv.reads,
            &mut consume_csv.declared_case,
            &mut consume_csv.declared_kind,
            "build/exported/t.csv",
            AssetKind::File,
        );
        graph.steps.insert("consume_csv".to_string(), consume_csv);

        assert!(graph.is_under_earlier_produced_directory(
            "consume_csv",
            "build/exported/t.csv",
            AssetKind::File
        ));
        assert!(!graph.is_under_earlier_produced_directory(
            "make_t",
            "build/exported/t.csv",
            AssetKind::File
        ));
        assert!(!graph.is_under_earlier_produced_directory(
            "consume_csv",
            "build/other/t.csv",
            AssetKind::File
        ));

        let ds: BTreeSet<String> = graph
            .downstream_steps(&["make_t".to_string()])
            .into_iter()
            .collect();
        assert!(ds.contains("export_db"), "{ds:?}");
        assert!(ds.contains("consume_csv"), "{ds:?}");

        // Carried-script operators (`uv@1`, `bun@1`, `uvr@1`) and `command:` steps receive
        // `ARC_DB_PATH` and therefore invalidate downstream `EXPORT DATABASE` steps, whereas
        // non-DB typed operators such as `http_fetch@1` do not.
        let (dir, manifest, built) = built_graph(
            "\
name: export_op_mutations
steps:
  - name: fetch_file
    op: http_fetch@1
    with:
      url: https://example.org/a.csv
      out: build/a.csv
  - name: run_script
    op: uv@1
    with:
      script: scripts/mutate.py
      sha256: 0000000000000000000000000000000000000000000000000000000000000000
      reads: [data/seed.csv]
      produces: [build/script.out]
  - name: run_cmd
    command: echo ok
  - name: export_db
    sql: models/export_db.sql
",
            &[("models/export_db.sql", "SELECT 1;\n")],
        );
        let mut op_graph = built.graph;
        op_graph
            .steps
            .get_mut("export_db")
            .unwrap()
            .reads_whole_database = true;
        assert!(
            !op_graph.steps["fetch_file"].mutates_local_database(),
            "http_fetch must not mark mutates_local_database"
        );
        assert!(
            op_graph.steps["run_script"].mutates_local_database(),
            "uv@1 carried-script operator must mark mutates_local_database"
        );
        assert!(
            op_graph.steps["run_cmd"].mutates_local_database(),
            "command step must mark mutates_local_database"
        );
        assert!(
            !op_graph
                .downstream_steps(&["fetch_file".to_string()])
                .contains(&"export_db".to_string())
        );
        assert!(
            op_graph
                .downstream_steps(&["run_script".to_string()])
                .contains(&"export_db".to_string())
        );
        assert!(
            op_graph
                .downstream_steps(&["run_cmd".to_string()])
                .contains(&"export_db".to_string())
        );
        let _ = (dir, manifest);
    }

    #[test]
    fn assets_match_and_step_assets_normalise_paths_without_colliding_tables() {
        assert!(assets_match(
            "./build/Out.csv",
            AssetKind::File,
            "build/out.csv",
            AssetKind::File
        ));
        assert!(assets_match(
            "./out.csv",
            AssetKind::File,
            "out.csv",
            AssetKind::File
        ));
        assert!(assets_match(
            "./sales",
            AssetKind::Directory,
            "sales/",
            AssetKind::Directory
        ));
        assert!(assets_match(
            "Sales",
            AssetKind::Table,
            "sales",
            AssetKind::Table
        ));
        assert!(assets_match(
            "https://Example.com/a",
            AssetKind::Remote,
            "https://example.com/a",
            AssetKind::Remote
        ));
        // Bare `command:` `produces: [orders]` (File) matches SQL table `orders`, while
        // explicitly path-shaped `./orders` or directory `./sales` / `sales` stays distinct.
        assert!(assets_match(
            "orders",
            AssetKind::File,
            "orders",
            AssetKind::Table
        ));
        assert!(assets_match(
            "orders",
            AssetKind::Table,
            "orders",
            AssetKind::File
        ));
        assert!(!assets_match(
            "./orders",
            AssetKind::File,
            "orders",
            AssetKind::Table
        ));
        assert!(!assets_match(
            "./sales",
            AssetKind::Directory,
            "sales",
            AssetKind::Table
        ));
        assert!(!assets_match(
            "sales",
            AssetKind::Directory,
            "sales",
            AssetKind::Table
        ));
        assert!(!assets_match(
            "orders",
            AssetKind::Table,
            "orders",
            AssetKind::Remote
        ));
        assert!(!assets_match(
            "https://example.com/a",
            AssetKind::Remote,
            "https://example.com/a",
            AssetKind::File
        ));

        let mut sa = StepAssets::default();
        sa.record_created("./build/out.csv", AssetKind::File);
        sa.record_created("./build/dir/", AssetKind::Directory);
        sa.record_created("./build/raw/*.csv", AssetKind::Pattern);
        sa.record_created("tbl", AssetKind::Table);

        assert!(sa.creates_matching("build/out.csv", AssetKind::File));
        assert!(sa.creates_matching("build/dir", AssetKind::Directory));
        assert!(sa.creates_matching("tbl", AssetKind::Table));
        assert!(sa.creates_matching("tbl", AssetKind::File));
        assert!(!sa.creates_matching("./tbl", AssetKind::File));
        assert!(!sa.creates_matching("tbl", AssetKind::Directory));

        assert!(sa.produces_or_contains("build/out.csv", AssetKind::File));
        assert_eq!(
            sa.produces_matching("build/out.csv", AssetKind::File)
                .map(String::as_str),
            Some("./build/out.csv")
        );
        assert_eq!(
            sa.produces_matching("build/dir/sub.csv", AssetKind::File),
            None
        );
        assert!(sa.creates_or_contains("build/out.csv", AssetKind::File));
        assert!(sa.creates_or_contains("build/dir/sub.csv", AssetKind::File));
        assert!(sa.creates_or_contains("build/raw/a.csv", AssetKind::File));
        assert!(!sa.creates_or_contains("./tbl", AssetKind::File));
        assert!(!sa.creates_or_contains("build/other.csv", AssetKind::File));
        assert!(!sa.creates_or_contains("missing_tbl", AssetKind::Table));

        // Wildcard table patterns created by `for_each` blocks match concrete tables in
        // the same schema scope (and bare untyped `depends_on:` names) without matching
        // other schemas or filesystem paths.
        let mut tbl_pat = StepAssets::default();
        tbl_pat.record_created("clean_*", AssetKind::Table);
        tbl_pat.record_created("staging.part_*", AssetKind::Table);
        tbl_pat.record_created("cmd_*", AssetKind::Pattern);
        tbl_pat.record_created("build/cmd_*", AssetKind::Pattern);
        assert!(tbl_pat.creates_or_contains("clean_a", AssetKind::Table));
        assert!(tbl_pat.creates_or_contains("main.clean_a", AssetKind::Table));
        assert!(tbl_pat.creates_or_contains("clean_a", AssetKind::File));
        assert!(tbl_pat.creates_or_contains("cmd_a", AssetKind::Table));
        assert!(!tbl_pat.creates_or_contains("build/cmd_a", AssetKind::Table));
        assert!(!tbl_pat.creates_or_contains("staging.clean_a", AssetKind::Table));
        assert!(!tbl_pat.creates_or_contains("other_a", AssetKind::Table));
        assert!(!tbl_pat.creates_or_contains("./clean_a", AssetKind::File));
        assert!(!tbl_pat.creates_or_contains("clean_a.csv", AssetKind::File));
        assert!(tbl_pat.creates_or_contains("staging.part_x", AssetKind::Table));
        assert!(!tbl_pat.creates_or_contains("part_x", AssetKind::Table));
    }

    #[test]
    fn downstream_steps_propagates_mutations_across_path_spellings_and_through_creates() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::create_dir_all(p.join("models")).unwrap();
        std::fs::write(
            p.join("models/init_if_absent.sql"),
            "CREATE TABLE IF NOT EXISTS side.t (id INT);\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/drop_and_create.sql"),
            "DROP TABLE IF EXISTS side.u;\nCREATE TABLE side.u (id INT);\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/insert_u.sql"),
            "INSERT INTO side.u VALUES (1);\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/drop_v.sql"),
            "DROP TABLE IF EXISTS side.v;\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/create_v.sql"),
            "CREATE TABLE side.v (id INT);\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/insert_v.sql"),
            "INSERT INTO side.v VALUES (1);\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/make_t.sql"),
            "CREATE OR REPLACE TABLE side.t AS SELECT 1 AS id;\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/bump_t.sql"),
            "INSERT INTO side.t VALUES (2);\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/insert_t.sql"),
            "INSERT INTO side.t VALUES (3);\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/write_part.sql"),
            "COPY (SELECT 1 AS id) TO 'build/raw/a.parquet' (FORMAT PARQUET);\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/read_glob.sql"),
            "CREATE OR REPLACE TABLE summary AS SELECT * FROM read_parquet('build/raw/*.parquet');\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/read_csv_file.sql"),
            "CREATE OR REPLACE TABLE csv_summary AS SELECT * FROM read_csv('build/glob/a.csv');\n",
        )
        .unwrap();

        let manifest = Manifest::from_yaml_str(
            "name: mut_prop\nengine: duckdb\nconnections:\n  side:\n    type: duckdb\n    path: ./build/side.db\nsteps:\n  - name: make_side\n    command: true\n    produces: [build/side.db]\n  - name: init_if_absent\n    sql: models/init_if_absent.sql\n  - name: make_t\n    sql: models/make_t.sql\n  - name: bump_t\n    sql: models/bump_t.sql\n  - name: insert_t\n    sql: models/insert_t.sql\n  - name: drop_and_create\n    sql: models/drop_and_create.sql\n  - name: insert_u\n    sql: models/insert_u.sql\n  - name: drop_v\n    sql: models/drop_v.sql\n  - name: create_v\n    sql: models/create_v.sql\n  - name: insert_v\n    sql: models/insert_v.sql\n  - name: write_part\n    sql: models/write_part.sql\n  - name: read_glob\n    sql: models/read_glob.sql\n  - name: write_glob\n    command: true\n    produces: [build/glob/*.csv]\n  - name: read_csv_file\n    sql: models/read_csv_file.sql\n  - name: dw_replace\n    op: database_write@1\n    with:\n      table: summary\n      connection: side\n      into: r\n      mode: replace\n  - name: dw_add_new\n    op: database_write@1\n    with:\n      table: summary\n      connection: side\n      into: a\n      mode: add_new\n      key: [id]\n",
        )
        .unwrap();
        let graph = AssetGraph::build(&manifest, p);

        let from_file = graph.downstream_steps(&["make_side".to_string()]);
        assert!(from_file.contains(&"insert_t".to_string()), "{from_file:?}");

        let from_table = graph.downstream_steps(&["make_t".to_string()]);
        assert!(
            from_table.contains(&"bump_t".to_string())
                && from_table.contains(&"insert_t".to_string()),
            "{from_table:?}"
        );

        // `DROP` + `CREATE` in one step or split across steps replaces the table.
        let from_drop_create = graph.downstream_steps(&["drop_and_create".to_string()]);
        assert!(
            from_drop_create.contains(&"insert_u".to_string()),
            "{from_drop_create:?}"
        );
        let from_split_create = graph.downstream_steps(&["create_v".to_string()]);
        assert!(
            from_split_create.contains(&"insert_v".to_string()),
            "{from_split_create:?}"
        );

        // `CREATE TABLE IF NOT EXISTS` does not replace existing rows, so it does not
        // force `bump_t` / `insert_t` to repeat.
        let from_if_absent = graph.downstream_steps(&["init_if_absent".to_string()]);
        assert!(
            !from_if_absent.contains(&"insert_t".to_string()),
            "{from_if_absent:?}"
        );

        // An earlier in-place mutator (`bump_t`) does not force a later mutator (`insert_t`).
        let from_bump = graph.downstream_steps(&["bump_t".to_string()]);
        assert!(
            !from_bump.contains(&"insert_t".to_string()),
            "{from_bump:?}"
        );

        // `database_write` mode `replace` records `through_replaces`, while `add_new` does not.
        assert!(
            graph.steps["dw_replace"]
                .through_replaces
                .contains("side.r")
        );
        assert!(
            !graph.steps["dw_add_new"]
                .through_replaces
                .contains("side.a")
        );
        assert!(graph.steps["dw_add_new"].through_creates.contains("side.a"));

        // Glob reader links to file maker, and file reader links to glob maker.
        assert!(
            graph
                .downstream_steps(&["write_part".to_string()])
                .contains(&"read_glob".to_string())
        );
        assert!(
            graph
                .downstream_steps(&["write_glob".to_string()])
                .contains(&"read_csv_file".to_string())
        );

        // A file produced under another spelling (`build/side.db` vs `./build/side.db`)
        // is not "under an earlier produced directory", while a folder produced with a
        // trailing slash (`build/raw_dir/`) IS a containing directory for `build/raw_dir`.
        assert!(!graph.is_under_earlier_produced_directory(
            "insert_t",
            "./build/side.db",
            AssetKind::File
        ));
        let mut dir_sa = StepAssets::default();
        dir_sa.record_created("build/raw_dir/", AssetKind::Directory);
        assert!(dir_sa.produces_containing_directory("build/raw_dir", AssetKind::File));
        assert!(dir_sa.produces_containing_directory("build/raw_dir/*.csv", AssetKind::Pattern));
        assert!(!dir_sa.produces_containing_directory("build/raw_dir", AssetKind::Table));
    }

    #[test]
    fn link_reads_to_lists_excludes_list_table_block_node_and_other_schemas() {
        let build_graph = |yaml: &str, sql_files: &[(&str, &str)]| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("arcform.yaml"), yaml).unwrap();
            for (name, body) in sql_files {
                std::fs::write(dir.path().join(name), body).unwrap();
            }
            let manifest = Manifest::load(dir.path()).unwrap();
            AssetGraph::build(&manifest, dir.path())
        };

        // 1. Pre-existing `for_each.table` (read by both the block and an earlier step)
        //    is not linked to the list's own per-item table pattern (`clean_*`).
        let graph1 = build_graph(
            r#"name: p
steps:
  - name: inspect_list
    sql: inspect.sql
  - name: clean_parts
    for_each: { table: main.clean_list, key: part }
    steps:
      - name: clean
        op: convert_charset@1
        with:
          input: raw
          output: "clean_{{part}}"
          column: txt
  - name: after
    sql: after.sql
"#,
            &[
                (
                    "inspect.sql",
                    "CREATE OR REPLACE TABLE seen AS SELECT * FROM clean_list;",
                ),
                (
                    "after.sql",
                    "CREATE OR REPLACE TABLE combined AS SELECT * FROM clean_a;",
                ),
            ],
        );
        graph1
            .validate_order(&graph1.step_order)
            .expect("pre-existing for_each.table must not self-link");
        assert!(
            graph1
                .downstream_steps(&["clean".to_string()])
                .contains(&"after".to_string()),
            "downstream reader of clean_a must still link to clean_*"
        );

        // 2. Bare `*` table pattern (`output: "{{tbl}}"`) does not match a pre-existing
        //    `for_each.table`, an earlier pre-existing SQL read, or a non-main
        //    schema-qualified read (`staging.bar`), while still linking later main reads.
        let graph2 = build_graph(
            r#"name: p
steps:
  - name: read_earlier
    sql: earlier.sql
  - name: run_listed
    for_each: { table: listed, key: tbl }
    steps:
      - name: make
        op: convert_charset@1
        with:
          input: raw
          output: "{{tbl}}"
          column: txt
  - name: after_staging
    op: convert_charset@1
    with:
      input: staging.bar
      output: bar_copy
      column: txt
  - name: after_main
    sql: after_main.sql
"#,
            &[
                (
                    "earlier.sql",
                    "CREATE OR REPLACE TABLE out AS SELECT * FROM preexisting;",
                ),
                (
                    "after_main.sql",
                    "CREATE OR REPLACE TABLE final_out AS SELECT * FROM made_a;",
                ),
            ],
        );
        graph2
            .validate_order(&graph2.step_order)
            .expect("bare * must not match for_each.table or earlier pre-existing reads");
        let after_make = graph2.downstream_steps(&["make".to_string()]);
        assert!(
            !after_make.contains(&"after_staging".to_string()),
            "unqualified * must not link non-main schema read staging.bar: {after_make:?}"
        );
        assert!(
            after_make.contains(&"after_main".to_string()),
            "downstream main read must still link to bare *: {after_make:?}"
        );

        // 3. The block's own `only_if:` reading a pre-existing table matching `clean_*`
        //    is not linked to its own inner step's table pattern.
        let graph3 = build_graph(
            r#"name: p
steps:
  - name: gated_list
    only_if: "SELECT count(*) > 0 FROM clean_flag"
    for_each: { values: [a], key: part }
    steps:
      - name: clean
        op: convert_charset@1
        with:
          input: raw
          output: "clean_{{part}}"
          column: txt
"#,
            &[],
        );
        graph3
            .validate_order(&graph3.step_order)
            .expect("block's own only_if read must not link to its inner step");

        // 4. Schema-qualified pattern (`staging.clean_*`) links to `staging.clean_a`.
        let graph4 = build_graph(
            r#"name: p
steps:
  - name: run_staging
    for_each: { values: [a], key: part }
    steps:
      - name: clean
        op: convert_charset@1
        with:
          input: raw
          output: "staging.clean_{{part}}"
          column: txt
  - name: after
    op: convert_charset@1
    with:
      input: staging.clean_a
      output: final_clean
      column: txt
"#,
            &[],
        );
        graph4.validate_order(&graph4.step_order).unwrap();
        assert!(
            graph4
                .downstream_steps(&["clean".to_string()])
                .contains(&"after".to_string()),
            "schema-qualified pattern must still link matching schema reads"
        );

        // 5. Schema-qualified unbounded wildcard (`staging.{{tbl}}` -> `staging.*`)
        //    does not reject an earlier read of `staging.preexisting`, while linking
        //    downstream reads of `staging.made_a`.
        let graph_schema_wild = build_graph(
            r#"name: p
steps:
  - name: read_earlier_staging
    op: convert_charset@1
    with:
      input: staging.preexisting
      output: earlier_copy
      column: txt
  - name: run_staging_wild
    for_each: { values: [made_a], key: tbl }
    steps:
      - name: make
        op: convert_charset@1
        with:
          input: raw
          output: "staging.{{tbl}}"
          column: txt
  - name: after_staging_wild
    op: convert_charset@1
    with:
      input: staging.made_a
      output: final_staging
      column: txt
"#,
            &[],
        );
        graph_schema_wild
            .validate_order(&graph_schema_wild.step_order)
            .expect("staging.* must not reject earlier read of staging.preexisting");
        assert!(
            graph_schema_wild
                .downstream_steps(&["make".to_string()])
                .contains(&"after_staging_wild".to_string()),
            "downstream reader of staging.made_a must link to staging.*"
        );

        // 6. The block's own `only_if:` reading a file matching its inner step's file
        //    pattern (`build/clean_*.csv`) is not linked to its own inner step.
        let graph_only_if_file = build_graph(
            r#"name: p
steps:
  - name: gated_files
    only_if: "SELECT count(*) > 0 FROM read_csv('build/clean_flag.csv')"
    for_each: { values: [a], key: part }
    steps:
      - name: write_clean
        command: 'echo "$ARC_ITEM_PART" > "build/clean_$ARC_ITEM_PART_FILE.csv"'
        produces: ["build/clean_{{part}}.csv"]
"#,
            &[],
        );
        graph_only_if_file
            .validate_order(&graph_only_if_file.step_order)
            .expect("block's own only_if file read must not link to its inner step");

        // 7. Out-of-order step BEFORE the block reading `clean_a` remains refused.
        let graph5 = build_graph(
            r#"name: p
steps:
  - name: too_early
    sql: early.sql
  - name: run_parts
    for_each: { values: [a], key: part }
    steps:
      - name: clean
        op: convert_charset@1
        with:
          input: raw
          output: "clean_{{part}}"
          column: txt
"#,
            &[(
                "early.sql",
                "CREATE OR REPLACE TABLE out AS SELECT * FROM clean_a;",
            )],
        );
        let err = graph5.validate_order(&graph5.step_order).unwrap_err();
        assert!(
            matches!(err, crate::error::Error::DependencyOrder { .. }),
            "expected DependencyOrder, got {err}"
        );

        // 8. `database_write` reading `staging.clean_a` links to a list producing
        //    `staging.clean_{{part}}` (both downstream and out-of-order), and does NOT
        //    link to a list producing unqualified `clean_{{part}}`.
        let graph_dw_after = build_graph(
            r#"name: p
connections:
  app_db:
    type: duckdb
    path: data/app.duckdb
    read_only: false
steps:
  - name: run_staging
    for_each: { values: [a], key: part }
    steps:
      - name: clean
        op: convert_charset@1
        with:
          input: raw
          output: "staging.clean_{{part}}"
          column: txt
  - name: send
    op: database_write@1
    with:
      table: staging.clean_a
      connection: app_db
      into: clean_a
      mode: replace
"#,
            &[],
        );
        graph_dw_after
            .validate_order(&graph_dw_after.step_order)
            .unwrap();
        assert!(
            graph_dw_after
                .downstream_steps(&["clean".to_string()])
                .contains(&"send".to_string()),
            "database_write reading staging.clean_a must link downstream of staging.clean_*"
        );

        let graph_dw_before = build_graph(
            r#"name: p
connections:
  app_db:
    type: duckdb
    path: data/app.duckdb
    read_only: false
steps:
  - name: send
    op: database_write@1
    with:
      table: staging.clean_a
      connection: app_db
      into: clean_a
      mode: replace
  - name: run_staging
    for_each: { values: [a], key: part }
    steps:
      - name: clean
        op: convert_charset@1
        with:
          input: raw
          output: "staging.clean_{{part}}"
          column: txt
"#,
            &[],
        );
        assert!(matches!(
            graph_dw_before.validate_order(&graph_dw_before.step_order),
            Err(crate::error::Error::DependencyOrder { .. })
        ));

        let graph_dw_other_schema = build_graph(
            r#"name: p
connections:
  app_db:
    type: duckdb
    path: data/app.duckdb
    read_only: false
steps:
  - name: run_main
    for_each: { values: [a], key: part }
    steps:
      - name: clean
        op: convert_charset@1
        with:
          input: raw
          output: "clean_{{part}}"
          column: txt
  - name: send
    op: database_write@1
    with:
      table: staging.clean_a
      connection: app_db
      into: clean_a
      mode: replace
"#,
            &[],
        );
        assert!(
            !graph_dw_other_schema
                .downstream_steps(&["clean".to_string()])
                .contains(&"send".to_string()),
            "database_write reading staging.clean_a must not link to unqualified clean_*"
        );

        // 9. `database_write` bare-SQL fallback: when an earlier SQL step creates
        //    `staging.customers` (recorded bare as `customers`), an earlier unbounded
        //    `staging.{{tbl}}` list must not sever `send`'s link to `make_sql`, and a
        //    later `staging.cust{{suffix}}` list must not falsely trigger DependencyOrder.
        let graph_dw_earlier_unbounded = build_graph(
            r#"name: p
connections:
  app_db:
    type: duckdb
    path: data/app.duckdb
    read_only: false
steps:
  - name: make_sql
    sql: make_sql.sql
  - name: run_other
    for_each: { values: [other], key: tbl }
    steps:
      - name: make_other
        op: convert_charset@1
        with:
          input: raw
          output: "staging.{{tbl}}"
          column: txt
  - name: send
    op: database_write@1
    with:
      table: staging.customers
      connection: app_db
      into: customers
      mode: replace
"#,
            &[(
                "make_sql.sql",
                "CREATE OR REPLACE TABLE staging.customers AS SELECT 'a' AS name;",
            )],
        );
        graph_dw_earlier_unbounded
            .validate_order(&graph_dw_earlier_unbounded.step_order)
            .unwrap();
        assert!(
            graph_dw_earlier_unbounded
                .downstream_steps(&["make_sql".to_string()])
                .contains(&"send".to_string()),
            "earlier unbounded staging.* list must not sever send from make_sql"
        );

        let graph_dw_later_bounded = build_graph(
            r#"name: p
connections:
  app_db:
    type: duckdb
    path: data/app.duckdb
    read_only: false
steps:
  - name: make_sql
    sql: make_sql.sql
  - name: send
    op: database_write@1
    with:
      table: staging.customers
      connection: app_db
      into: customers
      mode: replace
  - name: run_later
    for_each: { values: [omers], key: suffix }
    steps:
      - name: make_later
        op: convert_charset@1
        with:
          input: raw
          output: "staging.cust{{suffix}}"
          column: txt
"#,
            &[(
                "make_sql.sql",
                "CREATE OR REPLACE TABLE staging.customers AS SELECT 'a' AS name;",
            )],
        );
        graph_dw_later_bounded
            .validate_order(&graph_dw_later_bounded.step_order)
            .expect("earlier SQL producer must satisfy send despite later staging.cust* list");
        assert!(
            graph_dw_later_bounded.steps["send"]
                .reads
                .contains("customers")
        );

        // 10. Bare `command:` `depends_on:`/`produces:` integrate with `list_made_tables`:
        //     - `depends_on: [clean_a]` links before (refused) and after (downstream),
        //       while path-shaped `depends_on: ["./clean_a"]` stays a file read;
        //     - earlier `command:` `produces: [clean_a]` prevents a later `clean_{{part}}`
        //       list from hijacking an intermediate SQL read of `clean_a`.
        let graph_cmd_before = build_graph(
            r#"name: p
steps:
  - name: early_cmd
    command: "true"
    depends_on: [clean_a]
  - name: run_parts
    for_each: { values: [a], key: part }
    steps:
      - name: clean
        op: convert_charset@1
        with:
          input: raw
          output: "clean_{{part}}"
          column: txt
"#,
            &[],
        );
        assert!(matches!(
            graph_cmd_before.validate_order(&graph_cmd_before.step_order),
            Err(crate::error::Error::DependencyOrder { .. })
        ));

        let graph_cmd_after_and_path = build_graph(
            r#"name: p
steps:
  - name: early_file_cmd
    command: "true"
    depends_on: ["./clean_a"]
  - name: run_parts
    for_each: { values: [a], key: part }
    steps:
      - name: clean
        op: convert_charset@1
        with:
          input: raw
          output: "clean_{{part}}"
          column: txt
  - name: late_cmd
    command: "true"
    depends_on: [clean_a]
"#,
            &[],
        );
        graph_cmd_after_and_path
            .validate_order(&graph_cmd_after_and_path.step_order)
            .expect("path-shaped ./clean_a must not link to table pattern clean_*");
        assert!(
            graph_cmd_after_and_path
                .downstream_steps(&["clean".to_string()])
                .contains(&"late_cmd".to_string()),
            "bare command depends_on:[clean_a] must link downstream of clean_*"
        );

        let graph_cmd_produces = build_graph(
            r#"name: p
steps:
  - name: seed_cmd
    command: "true"
    produces: [clean_a]
  - name: read_clean_a
    sql: read_clean_a.sql
  - name: run_parts
    for_each: { values: [b], key: part }
    steps:
      - name: clean
        op: convert_charset@1
        with:
          input: raw
          output: "clean_{{part}}"
          column: txt
"#,
            &[(
                "read_clean_a.sql",
                "CREATE OR REPLACE TABLE out AS SELECT * FROM clean_a;",
            )],
        );
        graph_cmd_produces
            .validate_order(&graph_cmd_produces.step_order)
            .expect("earlier command produces:[clean_a] must protect SQL read from later list");

        // 11. Proven filesystem reads (such as SQL `read_csv('staging.csv')`) stay
        //     `AssetKind::File` and are never rewritten to `list_made_tables` patterns
        //     even when a list writes `staging.{{tbl}}` or `staging.c{{suffix}}`.
        let graph_sql_file_after = build_graph(
            r#"name: p
steps:
  - name: run_staging
    for_each: { values: [a], key: tbl }
    steps:
      - name: make
        op: convert_charset@1
        with:
          input: raw
          output: "staging.{{tbl}}"
          column: txt
  - name: load_csv
    sql: load_csv.sql
"#,
            &[(
                "load_csv.sql",
                "CREATE OR REPLACE TABLE loaded AS SELECT * FROM read_csv('staging.csv');",
            )],
        );
        assert!(
            graph_sql_file_after.steps["load_csv"]
                .reads
                .contains("staging.csv"),
            "SQL read_csv('staging.csv') must remain a file read"
        );
        assert_eq!(
            graph_sql_file_after.steps["load_csv"]
                .declared_kind
                .get("staging.csv"),
            Some(&AssetKind::File)
        );

        let graph_sql_file_before = build_graph(
            r#"name: p
steps:
  - name: load_csv
    sql: load_csv.sql
  - name: run_staging
    for_each: { values: [sv], key: suffix }
    steps:
      - name: make
        op: convert_charset@1
        with:
          input: raw
          output: "staging.c{{suffix}}"
          column: txt
"#,
            &[(
                "load_csv.sql",
                "CREATE OR REPLACE TABLE loaded AS SELECT * FROM read_csv('staging.csv');",
            )],
        );
        graph_sql_file_before
            .validate_order(&graph_sql_file_before.step_order)
            .expect("SQL read_csv('staging.csv') before staging.c* list must stay a file read");

        // 12. Bare untyped `command:` `produces: ["clean_{{part}}"]` links to SQL reads
        //     of `clean_a` both downstream and out-of-order.
        let graph_cmd_pattern_after = build_graph(
            r#"name: p
steps:
  - name: run_cmd
    for_each: { values: [a], key: part }
    steps:
      - name: make_cmd
        command: "true"
        produces: ["clean_{{part}}"]
  - name: read_clean
    sql: read_clean.sql
"#,
            &[(
                "read_clean.sql",
                "CREATE OR REPLACE TABLE out AS SELECT * FROM clean_a;",
            )],
        );
        graph_cmd_pattern_after
            .validate_order(&graph_cmd_pattern_after.step_order)
            .unwrap();
        assert!(
            graph_cmd_pattern_after
                .downstream_steps(&["make_cmd".to_string()])
                .contains(&"read_clean".to_string()),
            "SQL reading clean_a must link downstream of command produces:[clean_{{{{part}}}}]"
        );

        let graph_cmd_pattern_before = build_graph(
            r#"name: p
steps:
  - name: read_clean
    sql: read_clean.sql
  - name: run_cmd
    for_each: { values: [a], key: part }
    steps:
      - name: make_cmd
        command: "true"
        produces: ["clean_{{part}}"]
"#,
            &[(
                "read_clean.sql",
                "CREATE OR REPLACE TABLE out AS SELECT * FROM clean_a;",
            )],
        );
        assert!(matches!(
            graph_cmd_pattern_before.validate_order(&graph_cmd_pattern_before.step_order),
            Err(crate::error::Error::DependencyOrder { .. })
        ));
    }

    #[test]
    fn file_mutation_allows_earlier_readers_and_wires_later_readers() {
        // Both a SQL step writing to a local database file connection and
        // `database_write@1` record the file as a `File` change (not a creation), so an
        // earlier reader of the file passes `validate_order` while a later reader is
        // downstream of the write.
        let sql_yaml = "\
name: rw_sql
engine: duckdb
connections:
  app_db:
    type: duckdb
    path: data/app.duckdb
    read_only: false
steps:
  - name: read_orders
    sql: read_orders.sql
  - name: send
    sql: send.sql
  - name: after
    sql: after.sql
";
        let (_dir_sql, manifest_sql, built_sql) = built_graph(
            sql_yaml,
            &[
                (
                    "read_orders.sql",
                    "CREATE OR REPLACE TABLE region_summary AS SELECT * FROM app_db.main.orders;\n",
                ),
                (
                    "send.sql",
                    "CREATE OR REPLACE TABLE app_db.main.summary AS SELECT * FROM region_summary;\n",
                ),
                (
                    "after.sql",
                    "CREATE OR REPLACE TABLE after_summary AS SELECT * FROM app_db.main.summary;\n",
                ),
            ],
        );
        let dw_yaml = "\
name: rw_dw
engine: duckdb
connections:
  app_db:
    type: duckdb
    path: data/app.duckdb
    read_only: false
steps:
  - name: read_orders
    sql: read_orders.sql
  - name: send
    op: database_write@1
    with:
      table: region_summary
      connection: app_db
      into: main.summary
      mode: replace
  - name: after
    sql: after.sql
";
        let (_dir_dw, manifest_dw, built_dw) = built_graph(
            dw_yaml,
            &[
                (
                    "read_orders.sql",
                    "CREATE OR REPLACE TABLE region_summary AS SELECT * FROM app_db.main.orders;\n",
                ),
                (
                    "after.sql",
                    "CREATE OR REPLACE TABLE after_summary AS SELECT * FROM app_db.main.summary;\n",
                ),
            ],
        );

        for (label, manifest, graph) in [
            ("sql", &manifest_sql, &built_sql.graph),
            ("database_write", &manifest_dw, &built_dw.graph),
        ] {
            let send = &graph.steps["send"];
            assert!(
                send.changes.contains("data/app.duckdb"),
                "{label}: changes={:?}",
                send.changes
            );
            assert!(
                !send.creates.contains("data/app.duckdb"),
                "{label}: creates={:?}",
                send.creates
            );
            assert_eq!(
                send.declared_kind.get("data/app.duckdb"),
                Some(&AssetKind::File),
                "{label}: kinds={:?}",
                send.declared_kind
            );
            assert!(
                send.mutates_existing_file("data/app.duckdb"),
                "{label}: should be classified as mutating an existing file"
            );
            assert!(
                !send.produces.contains("app_db.main.summary"),
                "{label}: local file write must not also record a Remote asset: {:?}",
                send.produces
            );

            let order: Vec<String> = manifest
                .in_run_order()
                .into_iter()
                .map(|s| s.name.clone())
                .collect();
            graph
                .validate_order(&order)
                .unwrap_or_else(|e| panic!("{label}: expected valid order, got {e}"));

            let ds = graph.downstream_steps(&["send".to_string()]);
            assert!(
                ds.contains(&"after".to_string()),
                "{label}: later reader must be downstream: {ds:?}"
            );
            assert!(
                !ds.contains(&"read_orders".to_string()),
                "{label}: earlier reader must not be downstream of file mutation: {ds:?}"
            );
        }

        // A remote connection still records `<connection>.<into>` as a `Remote` creation.
        let (_dir_rem, _, built_rem) = built_graph(
            "\
name: remote_dw
engine: duckdb
connections:
  pg:
    type: postgres
    host: db.example.com
    database: app
    read_only: false
steps:
  - name: send
    op: database_write@1
    with:
      table: region_summary
      connection: pg
      into: public.summary
      mode: replace
",
            &[],
        );
        let remote_send = &built_rem.graph.steps["send"];
        assert_eq!(remote_send.creates, names(&["pg.public.summary"]));
        assert_eq!(
            remote_send.declared_kind.get("pg.public.summary"),
            Some(&AssetKind::Remote)
        );

        // Creating a file AFTER an earlier reader is still refused, even when a
        // mutation-only step sits in between.
        let (_dir_create, _, built_create) = built_graph(
            "\
name: late_create
engine: duckdb
connections:
  app_db:
    type: duckdb
    path: data/app.duckdb
    read_only: false
steps:
  - name: mutate
    op: database_write@1
    with:
      table: region_summary
      connection: app_db
      into: summary
      mode: replace
  - name: read_early
    sql: read_early.sql
  - name: make_file
    command: true
    produces: [data/app.duckdb]
",
            &[(
                "read_early.sql",
                "CREATE TABLE out_t AS SELECT * FROM app_db.main.orders;\n",
            )],
        );
        let refused = built_create
            .graph
            .validate_order(&[
                "mutate".to_string(),
                "read_early".to_string(),
                "make_file".to_string(),
            ])
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("make_file") && refused.contains("data/app.duckdb"),
            "{refused}"
        );

        // Reading a local table before a step that mutates it with no earlier creator is
        // still refused.
        let (_dir_tbl, _, built_tbl) = built_graph(
            "\
name: late_table_change
engine: duckdb
steps:
  - name: read_t
    sql: read_t.sql
  - name: update_t
    sql: update_t.sql
",
            &[
                ("read_t.sql", "CREATE TABLE u AS SELECT * FROM t;\n"),
                ("update_t.sql", "UPDATE t SET x = 1;\n"),
            ],
        );
        let refused_tbl = built_tbl
            .graph
            .validate_order(&["read_t".to_string(), "update_t".to_string()])
            .unwrap_err()
            .to_string();
        assert!(
            refused_tbl.contains("update_t") && refused_tbl.contains("'t'"),
            "{refused_tbl}"
        );

        // `upstream_assets_before` stops at the step's position so a later writer to the
        // same database file does not pull its unrelated reads into an earlier publish
        // step's guarded set.
        let (_dir_pub, manifest_pub, built_pub) = built_graph(
            "\
name: two_writes
engine: duckdb
connections:
  app_db:
    type: duckdb
    path: data/app.duckdb
    read_only: false
steps:
  - name: read_orders
    sql: read_orders.sql
  - name: send_one
    op: database_write@1
    with:
      table: t1
      connection: app_db
      into: s1
      mode: replace
  - name: make_two
    sql: make_two.sql
  - name: check_two
    check: check_two.sql
    risk: bad t2
  - name: send_two
    op: database_write@1
    with:
      table: t2
      connection: app_db
      into: s2
      mode: replace
",
            &[
                (
                    "read_orders.sql",
                    "CREATE TABLE t1 AS SELECT * FROM app_db.main.orders;\n",
                ),
                ("make_two.sql", "CREATE TABLE t2 AS SELECT 1 AS id;\n"),
                ("check_two.sql", "SELECT * FROM t2 WHERE id < 0;\n"),
            ],
        );
        let guarded_one = built_pub
            .graph
            .upstream_assets_before("send_one", &built_pub.graph.steps["send_one"].reads);
        assert!(guarded_one.contains("t1"), "{guarded_one:?}");
        assert!(!guarded_one.contains("t2"), "{guarded_one:?}");
        crate::check::refuse_publish_before_error_check(&manifest_pub, &built_pub.graph).unwrap();

        // Table-disjointness for post-write re-baselining (including different path
        // spellings `./data/app.duckdb` vs `data/app.duckdb` for the same file):
        // - disjoint tables (`orders` vs `summary`) -> eligible, preserving reader spelling
        // - same table with and without `main.` (`app_rw.main.summary` vs `app_rw.summary`) -> None
        // - same table across two aliases with different path spellings -> None
        // - explicit whole-file `depends_on:` -> None
        // - earlier write-only step with dynamic `query(...)` (`has_opaque_sql`) -> None
        // - indirect view/macro needs touching the file's connection -> None
        let (_dir_rb, manifest_rb, built_rb) = built_graph(
            "\
name: rebaseline_check
engine: duckdb
connections:
  app_ro:
    type: duckdb
    path: ./data/app.duckdb
  app_rw:
    type: duckdb
    path: data/app.duckdb
    read_only: false
steps:
  - name: read_orders
    sql: read_orders.sql
  - name: read_same_alias_diff_schema
    sql: read_same_alias_diff_schema.sql
  - name: read_same_other_alias
    sql: read_same_other_alias.sql
  - name: read_whole_file
    sql: read_whole_file.sql
    depends_on: [data/app.duckdb]
  - name: write_plain
    sql: write_plain.sql
  - name: write_dynamic
    sql: write_dynamic.sql
  - name: send
    op: database_write@1
    with:
      table: region_summary
      connection: app_rw
      into: summary
      mode: replace
",
            &[
                (
                    "read_orders.sql",
                    "CREATE TABLE region_summary AS SELECT * FROM app_ro.main.orders;\n",
                ),
                (
                    "read_same_alias_diff_schema.sql",
                    "CREATE TABLE s1 AS SELECT * FROM app_rw.main.summary;\n",
                ),
                (
                    "read_same_other_alias.sql",
                    "CREATE TABLE s2 AS SELECT * FROM app_ro.main.summary;\n",
                ),
                (
                    "read_whole_file.sql",
                    "CREATE TABLE s3 AS SELECT * FROM app_ro.main.orders;\n",
                ),
                (
                    "write_plain.sql",
                    "INSERT INTO app_rw.main.log SELECT * FROM region_summary;\n",
                ),
                (
                    "write_dynamic.sql",
                    "INSERT INTO app_rw.main.log SELECT * FROM query('SELECT * FROM app_rw.main.summary');\n",
                ),
            ],
        );
        let leaves_rb = manifest_rb.leaves();
        let step_by_name = |n: &str| leaves_rb.iter().copied().find(|s| s.name == n).unwrap();
        let send_rb = step_by_name("send");
        let no_indirect = crate::connection::Needs::none();
        let mut indirect_ro = crate::connection::Needs::none();
        indirect_ro.insert("app_ro");

        let plan = built_rb
            .graph
            .rebaseline_check(
                send_rb,
                step_by_name("read_orders"),
                &manifest_rb,
                &no_indirect,
            )
            .expect(
                "disjoint reader across ./data/app.duckdb and data/app.duckdb should be eligible",
            );
        let file_plan = plan.get("data/app.duckdb").expect("normalised file key");
        assert_eq!(
            file_plan.reader_spellings,
            BTreeSet::from(["./data/app.duckdb".to_string()])
        );
        assert_eq!(
            file_plan.read_tables,
            BTreeSet::from([("main".to_string(), "orders".to_string())])
        );
        assert_eq!(
            file_plan.writer_tables,
            BTreeSet::from([("main".to_string(), "summary".to_string())])
        );
        assert!(
            built_rb
                .graph
                .rebaseline_check(
                    send_rb,
                    step_by_name("read_orders"),
                    &manifest_rb,
                    &indirect_ro,
                )
                .is_none(),
            "indirect Protocol view/macro over the file must block re-baselining"
        );
        assert!(
            built_rb
                .graph
                .rebaseline_check(
                    send_rb,
                    step_by_name("read_same_alias_diff_schema"),
                    &manifest_rb,
                    &no_indirect,
                )
                .is_none()
        );
        assert!(
            built_rb
                .graph
                .rebaseline_check(
                    send_rb,
                    step_by_name("read_same_other_alias"),
                    &manifest_rb,
                    &no_indirect,
                )
                .is_none()
        );
        assert!(
            built_rb
                .graph
                .rebaseline_check(
                    send_rb,
                    step_by_name("read_whole_file"),
                    &manifest_rb,
                    &no_indirect,
                )
                .is_none()
        );
        let write_plan = built_rb
            .graph
            .rebaseline_check(
                send_rb,
                step_by_name("write_plain"),
                &manifest_rb,
                &no_indirect,
            )
            .expect("plain write-only mutator should be eligible");
        assert!(write_plan["data/app.duckdb"].read_tables.is_empty());
        assert!(
            built_rb
                .graph
                .rebaseline_check(
                    send_rb,
                    step_by_name("write_plain"),
                    &manifest_rb,
                    &indirect_ro,
                )
                .is_none(),
            "write-only mutator reaching the file via a Protocol view must not be re-baselined"
        );
        assert!(
            built_rb
                .graph
                .rebaseline_check(
                    send_rb,
                    step_by_name("write_dynamic"),
                    &manifest_rb,
                    &no_indirect,
                )
                .is_none(),
            "write-only mutator with query(...) must not be re-baselined"
        );

        // Local DuckLake catalogues are not eligible for in-place read-then-write order
        // exemption: reading before writing is still refused by `validate_order`.
        let (_dir_dl, manifest_dl, built_dl) = built_graph(
            "\
name: ducklake_order
engine: duckdb
connections:
  lake:
    type: ducklake
    path: data/meta.ducklake
    read_only: false
steps:
  - name: read_orders
    sql: read_orders.sql
  - name: send
    sql: send.sql
",
            &[
                (
                    "read_orders.sql",
                    "CREATE TABLE region_summary AS SELECT * FROM lake.main.orders;\n",
                ),
                (
                    "send.sql",
                    "INSERT INTO lake.main.history SELECT * FROM region_summary;\n",
                ),
            ],
        );
        let dl_order: Vec<String> = manifest_dl
            .in_run_order()
            .into_iter()
            .map(|s| s.name.clone())
            .collect();
        let dl_refused = built_dl
            .graph
            .validate_order(&dl_order)
            .unwrap_err()
            .to_string();
        assert!(
            dl_refused.contains("data/meta.ducklake") && dl_refused.contains("send"),
            "{dl_refused}"
        );

        // An earlier step that BOTH reads one table (`orders`) and writes another
        // (`summary`) in the same local database file must not be re-baselined when a
        // later step writes or drops `summary`, even though `read_tables` (`orders`) is
        // disjoint from `writer_tables` (`summary`). It stays eligible when the later
        // step writes a third disjoint table (`audit`).
        let (_dir_rw, manifest_rw, built_rw) = built_graph(
            "\
name: read_and_write_same_db
engine: duckdb
connections:
  app_db:
    type: duckdb
    path: data/app.duckdb
    read_only: false
steps:
  - name: build_summary
    sql: build_summary.sql
  - name: passthrough_plain
    connection: app_db
    sql: passthrough_plain.sql
    as: local_orders
  - name: passthrough_unread
    connection: app_db
    sql: passthrough_unread.sql
    as: local_unread
  - name: mutate_summary
    sql: mutate_summary.sql
  - name: write_audit
    sql: write_audit.sql
",
            &[
                (
                    "build_summary.sql",
                    "CREATE OR REPLACE TABLE app_db.main.summary AS \
                     SELECT region, sum(amount) AS total FROM app_db.main.orders GROUP BY 1;\n",
                ),
                ("passthrough_plain.sql", "SELECT * FROM orders;\n"),
                (
                    "passthrough_unread.sql",
                    "SELECT o.region, h.total FROM orders o \
                     JOIN sqlite_query('app_db', 'SELECT * FROM history') h ON true;\n",
                ),
                (
                    "mutate_summary.sql",
                    "UPDATE app_db.main.summary SET total = total + 1;\n",
                ),
                (
                    "write_audit.sql",
                    "INSERT INTO app_db.main.audit VALUES (1);\n",
                ),
            ],
        );
        let rw_step = |name: &str| {
            manifest_rw
                .leaves()
                .into_iter()
                .find(|s| s.name == name)
                .unwrap()
        };
        assert!(
            built_rw
                .graph
                .rebaseline_check(
                    rw_step("mutate_summary"),
                    rw_step("build_summary"),
                    &manifest_rw,
                    &no_indirect,
                )
                .is_none(),
            "earlier read+write step must not be re-baselined when writer mutates its output table"
        );
        let rw_disjoint = built_rw
            .graph
            .rebaseline_check(
                rw_step("write_audit"),
                rw_step("build_summary"),
                &manifest_rw,
                &no_indirect,
            )
            .expect("earlier read+write step disjoint from write_audit should be eligible");
        assert_eq!(
            rw_disjoint["data/app.duckdb"].read_tables,
            BTreeSet::from([("main".to_string(), "orders".to_string())])
        );
        // Passthrough step on a local connection with an unread table function stays
        // opaque for re-baselining without emitting manifest warnings, while a plain
        // passthrough step over disjoint tables remains eligible.
        assert!(
            built_rw.graph.warnings.is_empty(),
            "passthrough queries must not emit manifest unread_table_functions warnings: {:?}",
            built_rw.graph.warnings
        );
        assert!(built_rw.graph.steps["passthrough_unread"].has_opaque_sql);
        assert!(
            built_rw
                .graph
                .rebaseline_check(
                    rw_step("write_audit"),
                    rw_step("passthrough_unread"),
                    &manifest_rw,
                    &no_indirect,
                )
                .is_none(),
            "local-connection passthrough step with unread table function must not be re-baselined"
        );
        assert!(
            built_rw
                .graph
                .rebaseline_check(
                    rw_step("write_audit"),
                    rw_step("passthrough_plain"),
                    &manifest_rw,
                    &no_indirect,
                )
                .is_some(),
            "plain local-connection passthrough step over disjoint table should remain eligible"
        );
    }

    #[test]
    fn non_connection_operator_keeps_local_schema_even_when_connection_shares_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("models")).unwrap();
        std::fs::write(
            root.join("models/summary.sql"),
            "CREATE OR REPLACE TABLE region_summary AS SELECT 'north' AS region, 10 AS amount;\n",
        )
        .unwrap();
        let yaml = "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
            connections:\n  staging:\n    type: duckdb\n    path: data/staging.duckdb\n\n\
            steps:\n  - name: summary\n    sql: models/summary.sql\n  \
            - name: make_clean\n    op: encrypt_column@1\n    with:\n      \
            input: region_summary\n      output: staging.clean_regions\n      \
            column: region\n      key_env: ARC_ENC_KEY\n  \
            - name: touch_clean\n    op: encrypt_column@1\n    with:\n      \
            input: staging.clean_regions\n      output: staging.final_regions\n      \
            column: region\n      key_env: ARC_ENC_KEY\n";
        let manifest = crate::manifest::Manifest::from_yaml_str(yaml).unwrap();
        let graph = AssetGraph::build(&manifest, root);
        // `touch_clean` is not a connection operator, so `staging.clean_regions` stays a
        // local table even though a connection named `staging` exists.
        assert!(
            graph.steps["touch_clean"]
                .reads
                .contains("staging.clean_regions")
        );
        assert_eq!(
            graph.steps["touch_clean"]
                .declared_kind
                .get("staging.clean_regions"),
            Some(&AssetKind::Table)
        );
    }

    #[test]
    fn database_write_qualified_operator_read_does_not_collide_with_later_bare_sql_table() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("models")).unwrap();
        std::fs::write(
            root.join("models/summary.sql"),
            "CREATE OR REPLACE TABLE region_summary AS SELECT 'north' AS region, 10 AS amount;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("models/later.sql"),
            "CREATE OR REPLACE TABLE final_regions AS SELECT * FROM staging.final_regions;\n",
        )
        .unwrap();
        let yaml = "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
            connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
            read_only: false\n\n\
            steps:\n  - name: summary\n    sql: models/summary.sql\n  \
            - name: make_clean\n    op: encrypt_column@1\n    with:\n      \
            input: region_summary\n      output: staging.final_regions\n      \
            column: region\n      key_env: ARC_ENC_KEY\n  \
            - name: send\n    op: database_write@1\n    with:\n      \
            table: staging.final_regions\n      connection: app_db\n      \
            into: region_summary\n      mode: replace\n  \
            - name: later\n    sql: models/later.sql\n";
        let manifest = crate::manifest::Manifest::from_yaml_str(yaml).unwrap();
        let graph = AssetGraph::build(&manifest, root);
        // With no connection named `staging`, `send` keeps `staging.final_regions` as its
        // sole table read (never adding bare `final_regions`), so a later SQL table
        // sharing the bare name causes neither an order violation nor a staleness link.
        assert!(graph.steps["send"].reads.contains("staging.final_regions"));
        assert!(!graph.steps["send"].reads.contains("final_regions"));
        graph
            .validate_order(&graph.step_order)
            .expect("qualified operator table must not collide with a later SQL table");
        assert!(
            !graph
                .downstream_steps(&["later".to_string()])
                .contains(&"send".to_string())
        );
    }

    #[test]
    fn database_write_falls_back_to_bare_sql_producer_when_qualified_operator_runs_later() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("models")).unwrap();
        std::fs::write(
            root.join("models/make_sql.sql"),
            "CREATE OR REPLACE TABLE staging.customers AS SELECT 'a' AS name;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("models/copy_raw.sql"),
            "CREATE OR REPLACE TABLE raw_customers AS SELECT * FROM staging.customers;\n",
        )
        .unwrap();
        let yaml = "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
            connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
            read_only: false\n\n\
            steps:\n  - name: make_sql\n    sql: models/make_sql.sql\n  \
            - name: send\n    op: database_write@1\n    with:\n      \
            table: staging.customers\n      connection: app_db\n      \
            into: customers\n      mode: replace\n  \
            - name: copy_raw\n    sql: models/copy_raw.sql\n  \
            - name: later_op\n    op: encrypt_column@1\n    with:\n      \
            input: raw_customers\n      output: staging.customers\n      \
            column: name\n      key_env: ARC_ENC_KEY\n";
        let manifest = crate::manifest::Manifest::from_yaml_str(yaml).unwrap();
        let graph = AssetGraph::build(&manifest, root);
        assert!(graph.steps["send"].reads.contains("customers"));
        assert!(!graph.steps["send"].reads.contains("staging.customers"));
        graph
            .validate_order(&graph.step_order)
            .expect("earlier SQL producer must satisfy send despite later operator output");
    }

    #[test]
    fn inline_query_marks_step_opaque_for_each_opacity_signal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("models")).unwrap();
        std::fs::write(
            root.join("models/out.sql"),
            "CREATE OR REPLACE TABLE out AS SELECT 1 AS n;\n",
        )
        .unwrap();
        let build_with_only_if = |only_if: &str| {
            let yaml = format!(
                "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
                connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n\n\
                steps:\n  - name: gate_block\n    only_if: \"{only_if}\"\n    steps:\n      \
                - name: gated\n        sql: models/out.sql\n"
            );
            let manifest = crate::manifest::Manifest::from_yaml_str(&yaml).unwrap();
            AssetGraph::build(&manifest, root)
        };

        assert!(
            !build_with_only_if("SELECT 1 FROM app_db.main.orders").steps["gate_block"]
                .has_opaque_sql,
            "clean local-connection inline query must stay non-opaque"
        );
        assert!(
            build_with_only_if("SELECT 1 FROM app_db.a.b.c").steps["gate_block"].has_opaque_sql,
            "4-part local-connection table in inline query must mark step opaque"
        );
        assert!(
            build_with_only_if("SELECT 1 FROM duckdb_tables()").steps["gate_block"].has_opaque_sql,
            "catalogue metadata query in inline query must mark step opaque"
        );
        assert!(
            build_with_only_if(
                "SELECT 1 FROM JSON_TABLE('{}', '$' COLUMNS (a INT PATH '$.a')) AS jt"
            )
            .steps["gate_block"]
                .has_opaque_sql,
            "unhandled query node in inline query must mark step opaque"
        );

        // `PREPARE` / `EXECUTE` parses as `StatementForm::Other` under sqlparser and
        // must mark the SQL step opaque so re-baselining fails closed.
        std::fs::write(
            root.join("models/prepared.sql"),
            "PREPARE p AS INSERT INTO app_db.main.orders VALUES (1);\nEXECUTE p;\n",
        )
        .unwrap();
        let prep_yaml = "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
            connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n\n\
            steps:\n  - name: prepared\n    sql: models/prepared.sql\n";
        let prep_manifest = crate::manifest::Manifest::from_yaml_str(prep_yaml).unwrap();
        let prep_graph = AssetGraph::build(&prep_manifest, root);
        assert!(
            prep_graph.steps["prepared"].has_opaque_sql,
            "StatementForm::Other (PREPARE/EXECUTE) must mark step opaque"
        );
    }
}
