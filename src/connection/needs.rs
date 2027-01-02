//! Per-step connection planning: which declared connections a SQL step, check, measure, or
//! hook needs attached, plus the view/macro definition table that lets views and macros
//! carry their underlying connections across DuckDB processes.
//!
//! Each SQL step runs in its own DuckDB process, so `ATTACH` state does not survive across
//! steps. Attaching only the connections a step uses keeps an unrelated down database from
//! breaking local steps and stops a step from seeing credentials it does not need. When arc
//! cannot read a file's SQL fully (unread statements, unread table functions, dynamic SQL
//! calls such as `query()` / `query_table()` / `json_execute_serialized_sql()`, SQL-running
//! dot commands such as `.read`, or an unreadable catalogue), the planner falls back to
//! [`Needs::All`].

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::Path;

use duckdb::{AccessMode, Config};

use crate::asset_kind::AssetKind;
use crate::connection::{
    ConnectionPrelude, ConnectionType, IMPLICIT_ENGINE_ALIAS, PreludeOptions, connection_prelude,
    resolved_step_connection,
};
use crate::engine::{cli_batches_and_commands, is_tag_byte, strip_unicode_spaces};
use crate::error::Result;
use crate::introspect::{ReadBy, StepSql, next_piece, statement_byte_ranges};
use crate::manifest::{Manifest, Step};

/// Which connections a single SQL step, check, measure, or hook needs attached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Needs {
    /// Attach every connection declared by the Protocol (plus `_engine` if implied).
    /// Used when arc could not read the SQL fully or could not read the catalogue.
    All,
    /// Attach only these lowercased connection names.
    Only(BTreeSet<String>),
}

impl Needs {
    pub(crate) fn none() -> Self {
        Needs::Only(BTreeSet::new())
    }

    pub(crate) fn is_empty(&self) -> bool {
        matches!(self, Needs::Only(set) if set.is_empty())
    }

    pub(crate) fn insert(&mut self, name: &str) {
        if let Needs::Only(set) = self {
            set.insert(name.to_ascii_lowercase());
        }
    }

    pub(crate) fn merge(&mut self, other: Needs) {
        match (&mut *self, other) {
            (Needs::All, _) => {}
            (_, Needs::All) => *self = Needs::All,
            (Needs::Only(dst), Needs::Only(src)) => dst.extend(src),
        }
    }

    pub(crate) fn includes(&self, name: &str) -> bool {
        match self {
            Needs::All => true,
            Needs::Only(set) => set.contains(&name.to_ascii_lowercase()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DefKind {
    View,
    Macro,
}

/// Qualified identity of a persistent view or macro in the Protocol's DuckDB database.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct DefKey {
    kind: DefKind,
    /// Schema name lowercased with Unicode awareness (`"main"` when unqualified).
    schema: String,
    /// Unquoted object name lowercased with Unicode awareness.
    name: String,
}

/// A reference from SQL to a view or macro, optionally schema-qualified.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ObjectRef {
    kind: DefKind,
    schema: Option<String>,
    name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct DefEntry {
    connections: BTreeSet<String>,
    refs: BTreeSet<ObjectRef>,
    dynamic: bool,
}

/// Persistent view and macro definitions known for a Protocol's DuckDB database, keyed by
/// `(kind, schema, name)` so schema-qualified objects never overwrite or cross-contaminate
/// one another while ambiguous unqualified names conservatively resolve across schemas.
#[derive(Debug, Clone, Default)]
pub(crate) struct Definitions {
    entries: BTreeMap<DefKey, DefEntry>,
    /// Set when an existing database catalogue could not be read or when an earlier step ran
    /// a dot command (such as `.read`) whose DDL effects could not be tracked.
    unknown: bool,
}

struct RawDef {
    kind: DefKind,
    schema: String,
    name: String,
    body_sql: String,
}

impl Definitions {
    /// Conservative state returned when an existing catalogue cannot be read or tracked.
    pub(crate) fn unknown() -> Self {
        Self {
            entries: BTreeMap::new(),
            unknown: true,
        }
    }

    pub(crate) fn is_unknown(&self) -> bool {
        self.unknown
    }

    /// Load persistent views and macros from an existing DuckDB database file using a
    /// read-only connection, dropping the handle before returning so callers can later open
    /// the database read-write.
    ///
    /// Only a genuinely absent database (`NotFound`) yields an empty catalogue. Any open,
    /// prepare, query, row, or metadata failure fails closed by returning [`Self::unknown`].
    pub(crate) fn from_database(db_path: &Path, conn_names: &BTreeSet<String>) -> Self {
        match std::fs::metadata(db_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(_) => return Self::unknown(),
            Ok(_) => {}
        }
        match load_database_entries(db_path) {
            Ok(raw) => Self::from_raw_entries(raw, conn_names),
            Err(_) => Self::unknown(),
        }
    }

    fn from_raw_entries(entries: Vec<RawDef>, conn_names: &BTreeSet<String>) -> Self {
        let mut defs = Definitions::default();
        for item in entries {
            let key = DefKey {
                kind: item.kind,
                schema: item.schema.to_lowercase(),
                name: item.name.to_lowercase(),
            };
            // `duckdb_views().sql` stores the full `CREATE VIEW ... AS ...` statement; strip
            // the `CREATE VIEW <name>` prefix so the view's own name is not scanned as a ref.
            let body = if item.kind == DefKind::View {
                parse_definition_stmt(&item.body_sql, conn_names)
                    .and_then(|stmt| match stmt {
                        DefStmt::Create { body, .. } => Some(body),
                        DefStmt::Drop { .. } | DefStmt::Rename { .. } => None,
                    })
                    .unwrap_or(&item.body_sql)
            } else {
                &item.body_sql
            };
            let entry = extract_body_entry(body, &key, conn_names);
            // Overloaded macros share one `(Macro, schema, name)` key; union their needs.
            let slot = defs.entries.entry(key).or_default();
            slot.connections.extend(entry.connections);
            slot.refs.extend(entry.refs);
            slot.dynamic |= entry.dynamic;
        }
        defs
    }

    /// Record persistent views, macros, or functions created or dropped by `sql`, updating
    /// this map in place. Session-local `TEMP`/`TEMPORARY` objects are ignored because each
    /// SQL step runs in its own DuckDB process. `CREATE ... IF NOT EXISTS` preserves an
    /// existing definition. SQL-executing dot commands (such as `.read`) mark definitions
    /// unknown so subsequent steps conservatively attach all connections.
    pub(crate) fn record_sql(&mut self, sql: &str, conn_names: &BTreeSet<String>) {
        let (batches, commands) = cli_batches_and_commands(sql.as_bytes());
        if commands
            .iter()
            .any(|cmd| dot_command_mutates_or_runs_sql(cmd))
        {
            self.unknown = true;
            return;
        }
        for batch in &batches {
            if batch.text.is_empty() {
                continue;
            }
            let normalized = strip_unicode_spaces(&batch.text);
            let batch_sql = String::from_utf8_lossy(&normalized);
            for (start, end) in statement_byte_ranges(&batch_sql) {
                let Some(stmt) = batch_sql.get(start..end) else {
                    continue;
                };
                match parse_definition_stmt(stmt, conn_names) {
                    Some(DefStmt::Create {
                        key,
                        body,
                        if_not_exists,
                    }) => {
                        let entry = extract_body_entry(body, &key, conn_names);
                        if if_not_exists {
                            self.entries.entry(key).or_insert(entry);
                        } else {
                            self.entries.insert(key, entry);
                        }
                    }
                    Some(DefStmt::Drop { key }) => {
                        self.entries.remove(&key);
                    }
                    Some(DefStmt::Rename { old, new }) => {
                        if let Some(entry) = self.entries.remove(&old) {
                            self.entries.insert(new, entry);
                        }
                    }
                    None => {}
                }
            }
        }
    }

    fn resolve_ref<'a>(&'a self, r: &ObjectRef) -> Vec<(&'a DefKey, &'a DefEntry)> {
        if let Some(ref schema) = r.schema {
            let key = DefKey {
                kind: r.kind,
                schema: schema.clone(),
                name: r.name.clone(),
            };
            self.entries.get_key_value(&key).into_iter().collect()
        } else {
            self.entries
                .iter()
                .filter(|(k, _)| k.kind == r.kind && k.name == r.name)
                .collect()
        }
    }
}

fn load_database_entries(db_path: &Path) -> std::result::Result<Vec<RawDef>, duckdb::Error> {
    let config = Config::default().access_mode(AccessMode::ReadOnly)?;
    let conn = crate::scratch_duckdb::open_with_flags(db_path, config)?;
    let mut raw = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT schema_name, view_name, sql FROM duckdb_views() \
             WHERE NOT internal AND NOT temporary AND sql IS NOT NULL \
             AND NOT starts_with(schema_name, '_arcform_')",
        )?;
        let rows = stmt.query_map([], |row| {
            match (
                row.get::<_, String>(0),
                row.get::<_, String>(1),
                row.get::<_, String>(2),
            ) {
                (Ok(schema), Ok(name), Ok(body_sql)) => Ok(RawDef {
                    kind: DefKind::View,
                    schema,
                    name,
                    body_sql,
                }),
                (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => Err(e),
            }
        })?;
        for row in rows {
            raw.push(row?);
        }
    }
    {
        let mut stmt = conn.prepare(
            "SELECT schema_name, function_name, macro_definition FROM duckdb_functions() \
             WHERE NOT internal AND database_name != 'temp' AND macro_definition IS NOT NULL \
             AND NOT starts_with(schema_name, '_arcform_')",
        )?;
        let rows = stmt.query_map([], |row| {
            match (
                row.get::<_, String>(0),
                row.get::<_, String>(1),
                row.get::<_, String>(2),
            ) {
                (Ok(schema), Ok(name), Ok(body_sql)) => Ok(RawDef {
                    kind: DefKind::Macro,
                    schema,
                    name,
                    body_sql,
                }),
                (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => Err(e),
            }
        })?;
        for row in rows {
            raw.push(row?);
        }
    }
    drop(conn);
    Ok(raw)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewScope {
    /// SQL runs against the Protocol's own DuckDB catalogue, so bare table names can refer
    /// to persistent views stored there.
    Local,
    /// SQL runs after `USE "<external>";` (a DuckDB-executed `connection:` step), so bare
    /// table names resolve on that connection rather than the Protocol's stored views.
    ExternalConnection,
}

/// Which connections `sql` needs attached, given its introspection reading (`assets`, if
/// available), the Protocol's declared connection names (`names`, lowercased), and known
/// view/macro definitions (`defs`).
pub(crate) fn needed(
    sql: &str,
    assets: Option<&StepSql>,
    names: &BTreeSet<String>,
    defs: &Definitions,
) -> Needs {
    needed_in_scope(sql, assets, names, defs, ViewScope::Local, true)
}

fn needed_in_scope(
    sql: &str,
    assets: Option<&StepSql>,
    names: &BTreeSet<String>,
    defs: &Definitions,
    scope: ViewScope,
    include_direct: bool,
) -> Needs {
    if defs.unknown {
        return Needs::All;
    }
    if let Some(step_sql) = assets {
        let incomplete = step_sql.unreadable.is_some()
            || !step_sql.unread.is_empty()
            || step_sql.read_by.contains(&ReadBy::Nothing)
            || step_sql
                .statements
                .iter()
                .any(|s| !s.unread_table_functions.is_empty());
        if incomplete {
            return Needs::All;
        }
    }
    if names.is_empty() {
        return Needs::none();
    }

    let (batches, commands) = cli_batches_and_commands(sql.as_bytes());
    if commands
        .iter()
        .any(|cmd| dot_command_can_touch_connections(cmd))
    {
        return Needs::All;
    }

    let mut found = BTreeSet::new();
    let mut refs = BTreeSet::new();
    let mut qualified_views = BTreeSet::new();
    let mut unqualified_views = BTreeSet::new();

    for batch in &batches {
        let normalized = strip_unicode_spaces(&batch.text);
        let batch_sql = String::from_utf8_lossy(&normalized);
        let tokens = tokenize_sql(&batch_sql);
        let extracted = extract_refs_from_tokens(&tokens, names);
        if extracted.dynamic {
            return Needs::All;
        }
        if include_direct {
            found.extend(extracted.connections);
        }
        for r in extracted.refs {
            if scope == ViewScope::ExternalConnection
                && r.kind == DefKind::View
                && r.schema.is_none()
            {
                continue;
            }
            if r.kind == DefKind::View {
                if r.schema.is_some() {
                    qualified_views.insert(r.name.clone());
                } else {
                    unqualified_views.insert(r.name.clone());
                }
            }
            refs.insert(r);
        }
    }

    if let Some(step_sql) = assets {
        let mut ignored_direct = BTreeSet::new();
        let target_found = if include_direct {
            &mut found
        } else {
            &mut ignored_direct
        };
        collect_step_sql_refs(
            step_sql,
            names,
            scope,
            &qualified_views,
            &unqualified_views,
            target_found,
            &mut refs,
        );
    }

    let mut queue: VecDeque<ObjectRef> = refs.into_iter().collect();
    let mut visited_keys: BTreeSet<DefKey> = BTreeSet::new();

    while let Some(obj_ref) = queue.pop_front() {
        for (key, entry) in defs.resolve_ref(&obj_ref) {
            if !visited_keys.insert(key.clone()) {
                continue;
            }
            if entry.dynamic {
                return Needs::All;
            }
            found.extend(entry.connections.iter().cloned());
            for next_ref in &entry.refs {
                queue.push_back(next_ref.clone());
            }
        }
    }

    Needs::Only(found)
}

/// Which connections `step` (a SQL step, check, measure, or hook) needs attached when running
/// `sql`.
///
/// - A passthrough step on a remote server (`postgres`, `mysql`, `bigquery`, `snowflake`,
///   `athena`, `redshift`) runs its query inside that server, so DuckDB needs only that one
///   connection attached (even if sqlparser-rs could not read vendor-specific syntax).
/// - A passthrough step on a DuckDB-executed connection (`sqlite`, `duckdb`, `ducklake`,
///   `motherduck`) runs after `USE "<alias>";`, so bare table names resolve on that
///   connection rather than the Protocol's stored views; it still attaches any explicitly
///   referenced connection or falls back to [`Needs::All`] on dynamic SQL.
/// - Any other SQL step, check, measure, or hook uses [`needed`].
pub(crate) fn step_needs(
    manifest: &Manifest,
    step: &Step,
    sql: &str,
    assets: Option<&StepSql>,
    names: &BTreeSet<String>,
    defs: &Definitions,
) -> Needs {
    if let Some((alias, kind)) = resolved_step_connection(manifest, step) {
        let mut out = match kind {
            ConnectionType::Sqlite
            | ConnectionType::Duckdb
            | ConnectionType::Ducklake
            | ConnectionType::Motherduck => needed_in_scope(
                sql,
                assets,
                names,
                defs,
                ViewScope::ExternalConnection,
                true,
            ),
            ConnectionType::Postgres
            | ConnectionType::Mysql
            | ConnectionType::Mssql
            | ConnectionType::Bigquery
            | ConnectionType::Databricks
            | ConnectionType::Snowflake
            | ConnectionType::Athena
            | ConnectionType::Redshift
            | ConnectionType::Mongodb => Needs::none(),
        };
        out.insert(alias);
        return out;
    }
    needed(sql, assets, names, defs)
}

/// Which declared connections `step` reaches *indirectly* through stored Protocol views or
/// macros (leaving out direct connection references in `sql`), or [`Needs::All`] when
/// `defs` is unknown, `sql` has dynamic SQL or connection-touching dot commands, or any
/// referenced view or macro is dynamic.
pub(crate) fn step_reaches_via_definitions(
    manifest: &Manifest,
    step: &Step,
    sql: &str,
    assets: Option<&StepSql>,
    names: &BTreeSet<String>,
    defs: &Definitions,
) -> Needs {
    if let Some((_, kind)) = resolved_step_connection(manifest, step) {
        return match kind {
            ConnectionType::Sqlite
            | ConnectionType::Duckdb
            | ConnectionType::Ducklake
            | ConnectionType::Motherduck => needed_in_scope(
                sql,
                assets,
                names,
                defs,
                ViewScope::ExternalConnection,
                false,
            ),
            ConnectionType::Postgres
            | ConnectionType::Mysql
            | ConnectionType::Mssql
            | ConnectionType::Bigquery
            | ConnectionType::Databricks
            | ConnectionType::Snowflake
            | ConnectionType::Athena
            | ConnectionType::Redshift
            | ConnectionType::Mongodb => Needs::none(),
        };
    }
    needed_in_scope(sql, assets, names, defs, ViewScope::Local, false)
}

/// Every connection name a Protocol can attach (declared `connections:` plus
/// [`IMPLICIT_ENGINE_ALIAS`] when any `sql:` step resolves to it), lowercased.
pub(crate) fn all_connection_names(manifest: &Manifest) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = manifest
        .connections
        .keys()
        .map(|k| k.to_ascii_lowercase())
        .collect();
    if implies_engine_connection(manifest) {
        names.insert(IMPLICIT_ENGINE_ALIAS.to_string());
    }
    names
}

/// Whether any step of `manifest`, inside a block or out, resolves to the implicit [`IMPLICIT_ENGINE_ALIAS`]
/// connection.
fn implies_engine_connection(manifest: &Manifest) -> bool {
    manifest.leaves().into_iter().any(|step| {
        matches!(
            resolved_step_connection(manifest, step),
            Some((IMPLICIT_ENGINE_ALIAS, _))
        )
    })
}

/// Declared MongoDB connections explicitly named in `needs` (never triggered by
/// [`Needs::All`], which is a fallback for unreadable DuckDB SQL that cannot attach MongoDB).
pub(crate) fn mongodb_connections_named(manifest: &Manifest, needs: &Needs) -> Vec<String> {
    let Needs::Only(set) = needs else {
        return Vec::new();
    };
    manifest
        .connections
        .iter()
        .filter(|(name, conn)| {
            conn.r#type == ConnectionType::Mongodb && set.contains(&name.to_ascii_lowercase())
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// Build the connection prelude attaching only the connections named by `needs`, cloning
/// `manifest` with only those connections and delegating to [`connection_prelude`] so the
/// public API stays unchanged.
pub(crate) fn prelude_for(
    manifest: &Manifest,
    needs: &Needs,
    protocol_dir: &Path,
    env: &HashMap<String, String>,
    options: &PreludeOptions,
) -> Result<ConnectionPrelude> {
    match needs {
        Needs::All => {
            // `Needs::All` is only used for SQL steps whose SQL could not be fully read;
            // DuckDB never attaches MongoDB, so leave MongoDB connections out so an
            // unrelated MongoDB connection's credentials do not block SQL steps.
            if manifest
                .connections
                .values()
                .any(|c| c.r#type == ConnectionType::Mongodb)
            {
                let mut filtered = manifest.clone();
                filtered
                    .connections
                    .retain(|_, conn| conn.r#type != ConnectionType::Mongodb);
                connection_prelude(&filtered, protocol_dir, env, options)
            } else {
                connection_prelude(manifest, protocol_dir, env, options)
            }
        }
        Needs::Only(set) if set.is_empty() => Ok(ConnectionPrelude {
            install_statements: Vec::new(),
            attach_statements: Vec::new(),
            env_vars: BTreeMap::new(),
            temp_files: Vec::new(),
            required_extensions: Vec::new(),
            secret_values: Vec::new(),
            descriptors: Vec::new(),
            skipped: Vec::new(),
        }),
        Needs::Only(set) => {
            let mut filtered = manifest.clone();
            filtered
                .connections
                .retain(|name, _| set.contains(&name.to_ascii_lowercase()));
            // Keep top-level steps only when `_engine` is both requested and actually implied
            // by the original manifest; clearing them prevents `connection_prelude` from
            // synthesising `_engine` after filtering out a declared `connections.<engine>`.
            let want_implicit =
                set.contains(IMPLICIT_ENGINE_ALIAS) && implies_engine_connection(manifest);
            if !want_implicit {
                // top level: every entry is cleared, a block with the steps inside it.
                filtered.top_level_steps_mut().clear();
            }
            connection_prelude(&filtered, protocol_dir, env, options)
        }
    }
}

/// Extract connection aliases and view names discovered by the AST reader (`StepSql`).
fn collect_step_sql_refs(
    step_sql: &StepSql,
    conn_names: &BTreeSet<String>,
    scope: ViewScope,
    qualified_views: &BTreeSet<String>,
    unqualified_views: &BTreeSet<String>,
    connections: &mut BTreeSet<String>,
    refs: &mut BTreeSet<ObjectRef>,
) {
    for stmt in &step_sql.statements {
        for name in stmt
            .inputs
            .iter()
            .chain(&stmt.outputs)
            .chain(&stmt.destroys)
            .chain(&stmt.tracks_creates)
        {
            if stmt.kinds.get(name) == Some(&AssetKind::Remote)
                && let Some(alias) = name.split(['.', ':']).next()
                && conn_names.contains(alias)
            {
                connections.insert(alias.to_string());
            }
        }
        // Only tables/views being READ (`inputs`) in a local catalogue resolve against stored
        // view definitions; `CREATE OR REPLACE VIEW v` or `DROP VIEW v` defines or drops `v`
        // without reading any prior definition, and external `USE "<conn>"` steps resolve bare
        // table names on `<conn>` rather than the Protocol's stored views.
        if scope == ViewScope::Local {
            for name in &stmt.inputs {
                if matches!(stmt.kinds.get(name), Some(AssetKind::Table) | None)
                    && (!qualified_views.contains(name) || unqualified_views.contains(name))
                {
                    refs.insert(ObjectRef {
                        kind: DefKind::View,
                        schema: None,
                        name: name.clone(),
                    });
                }
            }
        }
        for qualified in stmt.through_connections.values().flatten() {
            if let Some(alias) = qualified.split('.').next()
                && conn_names.contains(alias)
            {
                connections.insert(alias.to_string());
            }
        }
    }
}

/// Extract direct connection references, view/macro references, and dynamic-SQL flag from a
/// view or macro body.
fn extract_body_entry(body: &str, self_key: &DefKey, conn_names: &BTreeSet<String>) -> DefEntry {
    let normalized = strip_unicode_spaces(body.as_bytes());
    let body_sql = String::from_utf8_lossy(&normalized);
    let tokens = tokenize_sql(&body_sql);
    let mut entry = extract_refs_from_tokens(&tokens, conn_names);
    entry.refs.retain(|r| {
        !(r.kind == self_key.kind
            && r.name == self_key.name
            && r.schema.as_deref().is_none_or(|s| s == self_key.schema))
    });
    entry
}

/// Name of a CLI dot command (the word immediately following `.`, lowercased).
fn dot_command_name(cmd: &[u8]) -> Option<String> {
    let rest = cmd.strip_prefix(b".")?;
    let trimmed = rest
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map_or(&[][..], |i| &rest[i..]);
    let end = trimmed
        .iter()
        .position(|b| b.is_ascii_whitespace())
        .unwrap_or(trimmed.len());
    if end == 0 {
        return None;
    }
    Some(String::from_utf8_lossy(&trimmed[..end]).to_ascii_lowercase())
}

/// Whether a DuckDB CLI dot command can read/execute unseen SQL or inspect attached databases.
fn dot_command_can_touch_connections(cmd: &[u8]) -> bool {
    dot_command_name(cmd).is_some_and(|name| {
        matches!(
            name.as_str(),
            "read"
                | "open"
                | "shell"
                | "system"
                | "import"
                | "dump"
                | "schema"
                | "tables"
                | "databases"
                | "excel"
                | "clone"
                | "backup"
                | "restore"
        )
    })
}

/// Whether a DuckDB CLI dot command can execute unseen DDL that creates or drops views/macros.
fn dot_command_mutates_or_runs_sql(cmd: &[u8]) -> bool {
    dot_command_name(cmd).is_some_and(|name| {
        matches!(
            name.as_str(),
            "read" | "open" | "shell" | "system" | "import" | "restore"
        )
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SqlTok {
    /// Unquoted or quoted identifier, unquoted and lowercased (Unicode-aware).
    Ident { text: String, quoted: bool },
    /// Single-quoted, `E'...'`, or dollar-quoted string literal (unquoted text).
    Str(String),
    /// Punctuation or non-identifier single byte (`.`, `(`, `)`, `,`, `;`, …).
    Punct(u8),
}

impl SqlTok {
    fn is_kw(&self, kw: &str) -> bool {
        matches!(self, SqlTok::Ident { text, quoted: false } if text == kw)
    }

    fn as_ident(&self) -> Option<&str> {
        match self {
            SqlTok::Ident { text, .. } => Some(text.as_str()),
            _ => None,
        }
    }
}

/// Lex a single normalized SQL batch into tokens, skipping whitespace and SQL comments.
fn tokenize_sql(sql: &str) -> Vec<SqlTok> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let (end, is_comment) = next_piece(bytes, i);
        if is_comment {
            i = end;
            continue;
        }
        match bytes[i] {
            quote @ (b'"' | b'`') => {
                tokens.push(SqlTok::Ident {
                    text: unquote_ident(&sql[i..end], quote).to_lowercase(),
                    quoted: true,
                });
            }
            b'\'' => {
                tokens.push(SqlTok::Str(unquote_ident(&sql[i..end], b'\'')));
            }
            b'$' if end > i + 1 => {
                tokens.push(SqlTok::Str(unquote_dollar_str(&sql[i..end])));
            }
            b if is_tag_byte(b, true) => {
                let is_escape_str =
                    end - i >= 2 && bytes[i].eq_ignore_ascii_case(&b'e') && bytes[i + 1] == b'\'';
                if is_escape_str {
                    tokens.push(SqlTok::Str(unquote_ident(&sql[i + 1..end], b'\'')));
                } else {
                    tokens.push(SqlTok::Ident {
                        text: sql[i..end].to_lowercase(),
                        quoted: false,
                    });
                }
            }
            b => {
                tokens.push(SqlTok::Punct(b));
            }
        }
        i = end;
    }
    tokens
}

/// Unquote a quoted identifier or string piece (`"..."`, `` `...` ``, or `'...'`) returned by
/// [`next_piece`], handling unclosed quotes at EOF without panicking or slicing mid-UTF-8.
fn unquote_ident(piece: &str, quote: u8) -> String {
    let inner = piece.get(1..).unwrap_or("");
    let body = if inner.as_bytes().last() == Some(&quote) {
        &inner[..inner.len() - 1]
    } else {
        inner
    };
    let q = quote as char;
    let doubled = format!("{q}{q}");
    body.replace(&doubled, &q.to_string())
}

/// Unquote a dollar-quoted string `$tag$...$tag$` returned by [`next_piece`].
fn unquote_dollar_str(piece: &str) -> String {
    let Some(rest) = piece.strip_prefix('$') else {
        return String::new();
    };
    let Some(close_open) = rest.find('$') else {
        return String::new();
    };
    let tag = &piece[..close_open + 2];
    let after_open = &piece[close_open + 2..];
    after_open
        .strip_suffix(tag)
        .unwrap_or(after_open)
        .to_string()
}

/// Parse a dot-separated identifier chain starting at `tokens[idx]`, returning `(parts, next_idx)`.
fn read_ident_chain(tokens: &[SqlTok], idx: usize) -> Option<(Vec<&str>, usize)> {
    let first = tokens.get(idx)?.as_ident()?;
    let mut parts = vec![first];
    let mut i = idx + 1;
    while matches!(tokens.get(i), Some(SqlTok::Punct(b'.')))
        && let Some(next) = tokens.get(i + 1).and_then(SqlTok::as_ident)
    {
        parts.push(next);
        i += 2;
    }
    Some((parts, i))
}

/// Slice the tokens of argument `arg_index` (0-based) of a parenthesised call whose `(` is
/// at `tokens[open_paren]`.
fn call_arg_slice(tokens: &[SqlTok], open_paren: usize, arg_index: usize) -> Option<&[SqlTok]> {
    if !matches!(tokens.get(open_paren), Some(SqlTok::Punct(b'('))) {
        return None;
    }
    let mut depth = 0usize;
    let mut current_arg = 0usize;
    let mut start = open_paren + 1;
    let mut i = open_paren + 1;
    while i < tokens.len() {
        match tokens[i] {
            SqlTok::Punct(b'(') => depth += 1,
            SqlTok::Punct(b')') => {
                if depth == 0 {
                    return (current_arg == arg_index).then_some(&tokens[start..i]);
                }
                depth -= 1;
            }
            SqlTok::Punct(b',') if depth == 0 => {
                if current_arg == arg_index {
                    return Some(&tokens[start..i]);
                }
                current_arg += 1;
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn is_dynamic_fn(name: &str) -> bool {
    matches!(
        name,
        "query" | "json_execute_serialized_sql" | "query_table"
    )
}

fn is_distinct_from(tokens: &[SqlTok], idx: usize) -> bool {
    idx >= 2
        && tokens[idx - 1].is_kw("distinct")
        && (tokens[idx - 2].is_kw("is")
            || (idx >= 3 && tokens[idx - 2].is_kw("not") && tokens[idx - 3].is_kw("is")))
}

/// Whether `tokens[idx]` (a DDL object keyword such as `table`, `schema`, `macro`, `index`)
/// is immediately preceded by `CREATE`, `DROP`, or `ALTER` plus zero or more DDL modifiers
/// (`OR`, `REPLACE`, `TEMP`, `TEMPORARY`, `UNIQUE`, …), never crossing `;` or `AS`.
fn preceded_by_ddl_verb(tokens: &[SqlTok], idx: usize) -> bool {
    if idx >= 2 && tokens[idx - 1].is_kw("on") && tokens[idx - 2].is_kw("comment") {
        return true;
    }
    let mut j = idx;
    while j > 0 {
        j -= 1;
        let SqlTok::Ident {
            ref text,
            quoted: false,
        } = tokens[j]
        else {
            return false;
        };
        match text.as_str() {
            "create" | "drop" | "alter" => return true,
            "or" | "replace" | "temp" | "temporary" | "persistent" | "scoped" | "local"
            | "global" | "unique" | "external" | "materialized" => continue,
            _ => return false,
        }
    }
    false
}

/// SQL special-syntax functions whose parenthesised argument list uses `FROM` as an
/// expression separator (never a relation clause): `EXTRACT(YEAR FROM col)`,
/// `TRIM(' ' FROM col)`, `SUBSTRING(s FROM 1 FOR 3)`, `OVERLAY(s PLACING x FROM 1)`, …
fn is_expr_from_fn(name: &str) -> bool {
    matches!(
        name,
        "extract" | "trim" | "substring" | "substr" | "overlay" | "position"
    )
}

/// DuckDB metadata table functions that inspect all attached catalogues unless filtered by
/// `database_name = '<alias>'`.
fn is_catalog_metadata_fn(name: &str) -> bool {
    matches!(
        name,
        "duckdb_tables"
            | "duckdb_views"
            | "duckdb_columns"
            | "duckdb_schemas"
            | "duckdb_databases"
            | "duckdb_indexes"
            | "duckdb_sequences"
            | "duckdb_types"
            | "duckdb_constraints"
            | "duckdb_functions"
    )
}

/// Inspect the `WHERE` clause belonging to a metadata-query reference (`duckdb_tables()`,
/// `information_schema.*`, …) ending at `tokens[ref_end]` for a top-level conjunctive
/// `database_name = '<alias>'` or `table_catalog = '<alias>'` equality.
///
/// Only scans tokens after `ref_end` at the same parenthesis depth up to the end of that
/// `SELECT` branch (`;`, `)`, `UNION`/`INTERSECT`/`EXCEPT`, `GROUP`, `ORDER`, `HAVING`,
/// `LIMIT`, `OFFSET`, `QUALIFY`, `WINDOW`, `RETURNING`), so `OR` in `CREATE OR REPLACE`
/// and `database_name` in a `SELECT` projection list are ignored, while `NOT (...)`,
/// `IS FALSE`, top-level `OR`, conflicting equalities, or an unfiltered `UNION` branch
/// return `None` (falling back to `Needs::All`).
fn catalog_filter_connection(
    tokens: &[SqlTok],
    ref_end: usize,
    conn_names: &BTreeSet<String>,
) -> Option<Option<String>> {
    let is_branch_end = |t: &SqlTok| {
        matches!(t, SqlTok::Punct(b';'))
            || matches!(
                t,
                SqlTok::Ident { text, quoted: false }
                    if matches!(
                        text.as_str(),
                        "union"
                            | "intersect"
                            | "except"
                            | "group"
                            | "order"
                            | "having"
                            | "limit"
                            | "offset"
                            | "qualify"
                            | "window"
                            | "returning"
                    )
            )
    };

    // Locate the `WHERE` clause attached to this `FROM` item at relative paren depth 0.
    let mut depth: usize = 0;
    let mut j = ref_end;
    let mut where_start = None;
    while j < tokens.len() {
        match tokens[j] {
            SqlTok::Punct(b'(') => depth += 1,
            SqlTok::Punct(b')') => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            }
            _ if depth == 0 && tokens[j].is_kw("where") => {
                where_start = Some(j + 1);
                break;
            }
            _ if depth == 0 && is_branch_end(&tokens[j]) => break,
            _ => {}
        }
        j += 1;
    }
    let where_start = where_start?;

    // Slice the `WHERE` predicate up to the next clause/branch boundary at depth 0.
    depth = 0;
    let mut where_end = where_start;
    while where_end < tokens.len() {
        match tokens[where_end] {
            SqlTok::Punct(b'(') => depth += 1,
            SqlTok::Punct(b')') => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            }
            _ if depth == 0 && is_branch_end(&tokens[where_end]) => break,
            _ => {}
        }
        where_end += 1;
    }
    let where_slice = &tokens[where_start..where_end];

    // Split `where_slice` into top-level `AND`-separated conjuncts; any top-level `OR`
    // prevents safe narrowing.
    let mut conjuncts: Vec<&[SqlTok]> = Vec::new();
    let mut seg_start = 0;
    depth = 0;
    for (idx, tok) in where_slice.iter().enumerate() {
        match tok {
            SqlTok::Punct(b'(') => depth += 1,
            SqlTok::Punct(b')') => depth = depth.saturating_sub(1),
            _ if depth == 0 && tok.is_kw("or") => return None,
            _ if depth == 0 && tok.is_kw("and") => {
                conjuncts.push(&where_slice[seg_start..idx]);
                seg_start = idx + 1;
            }
            _ => {}
        }
    }
    conjuncts.push(&where_slice[seg_start..]);

    let is_cat_col = |t: &SqlTok| {
        t.as_ident()
            .is_some_and(|w| matches!(w, "database_name" | "table_catalog"))
    };
    let mut matched: Option<String> = None;
    for conj in conjuncts {
        let lit = match conj {
            [col, SqlTok::Punct(b'='), SqlTok::Str(s)] if is_cat_col(col) => Some(s.to_lowercase()),
            [SqlTok::Str(s), SqlTok::Punct(b'='), col] if is_cat_col(col) => Some(s.to_lowercase()),
            _ => None,
        };
        if let Some(val) = lit {
            match &matched {
                Some(prev) if prev != &val => return None,
                None => matched = Some(val),
                _ => {}
            }
        }
    }
    matched.map(|val| conn_names.contains(&val).then_some(val))
}

/// Skip a balanced `(...)` group starting at `tokens[open]`, returning the index right after
/// its matching `)`.
fn skip_balanced_parens(tokens: &[SqlTok], open: usize) -> Option<usize> {
    if !matches!(tokens.get(open), Some(SqlTok::Punct(b'('))) {
        return None;
    }
    let mut depth = 0usize;
    let mut i = open;
    while i < tokens.len() {
        match tokens[i] {
            SqlTok::Punct(b'(') => depth += 1,
            SqlTok::Punct(b')') => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Collect CTE activations `(activate_at_idx, name)` for a
/// `WITH [RECURSIVE] name [(cols)] AS [(...)] [, ...]` clause starting at `tokens[with_idx]`.
///
/// Non-recursive CTEs become visible only after their own body `(...)` closes (`after_body`),
/// so a self-shadowing CTE (`WITH v AS (SELECT * FROM v)`) or forward reference (`WITH a AS
/// (SELECT * FROM b), b AS (...)`) still resolves persistent views inside the earlier body.
/// `WITH RECURSIVE` activates each CTE at the opening `(` of its own body so self-recursion
/// stays local.
fn collect_cte_activations_at_with(tokens: &[SqlTok], with_idx: usize) -> Vec<(usize, String)> {
    let mut activations = Vec::new();
    let mut j = with_idx + 1;
    let is_recursive = tokens.get(j).is_some_and(|t| t.is_kw("recursive"));
    if is_recursive {
        j += 1;
    }
    loop {
        let Some(name) = tokens.get(j).and_then(SqlTok::as_ident) else {
            break;
        };
        let mut k = j + 1;
        if matches!(tokens.get(k), Some(SqlTok::Punct(b'('))) {
            let Some(after_cols) = skip_balanced_parens(tokens, k) else {
                break;
            };
            k = after_cols;
        }
        if !tokens.get(k).is_some_and(|t| t.is_kw("as")) {
            break;
        }
        k += 1;
        if tokens.get(k).is_some_and(|t| t.is_kw("not")) {
            k += 1;
        }
        if tokens.get(k).is_some_and(|t| t.is_kw("materialized")) {
            k += 1;
        }
        let Some(after_body) = skip_balanced_parens(tokens, k) else {
            break;
        };
        let activate_at = if is_recursive { k } else { after_body };
        activations.push((activate_at, name.to_string()));
        if matches!(tokens.get(after_body), Some(SqlTok::Punct(b','))) {
            j = after_body + 1;
        } else {
            break;
        }
    }
    activations
}

/// Position and optional string prefix of the connection argument for a DuckDB extension
/// function that takes a connection alias (or internal secret name) as a string argument.
fn connection_arg_spec(name: &str) -> Option<(usize, &'static str)> {
    match name {
        "postgres_query"
        | "mysql_query"
        | "mssql_scan"
        | "bigquery_query"
        | "databricks_query"
        | "redshift_query"
        | "athena_query"
        | "sqlite_query"
        | "postgres_execute"
        | "mysql_execute"
        | "mssql_exec"
        | "bigquery_execute"
        | "databricks_execute"
        | "redshift_execute"
        | "athena_execute"
        | "sqlite_execute"
        | "ducklake_snapshots"
        | "ducklake_table_info"
        | "ducklake_table_changes"
        | "ducklake_table_insertions"
        | "ducklake_table_deletions"
        | "ducklake_list_files"
        | "ducklake_options"
        | "ducklake_merge_adjacent_files"
        | "ducklake_expire_snapshots"
        | "ducklake_cleanup_old_files"
        | "ducklake_flush_inlined_data"
        | "ducklake_set_option"
        | "ducklake_current_snapshot"
        | "ducklake_last_committed_snapshot" => Some((0, "")),
        "snowflake_query" => Some((1, "__arc_conn_")),
        _ => None,
    }
}

/// Extract connection dependencies, view/macro references, and dynamic SQL calls from a
/// tokenised SQL batch.
///
/// Direct connection references come from relation positions (`FROM`, `JOIN`, `INTO`,
/// `UPDATE`, `TABLE`, `COPY`, `DESCRIBE`, …), database-targeting commands (`USE`, `DETACH`,
/// `CHECKPOINT`, `SHOW TABLES FROM`), connection-taking functions (`postgres_query`,
/// `snowflake_query`, …), and connection-qualified function calls. Incidental column names,
/// aliases, comments, and plain string literals are ignored.
fn extract_refs_from_tokens(tokens: &[SqlTok], conn_names: &BTreeSet<String>) -> DefEntry {
    let mut entry = DefEntry::default();
    let mut expect_relation = false;
    let mut in_from_list = false;
    let mut from_paren_depth: Vec<usize> = Vec::new();
    let mut expr_from_depths: Vec<usize> = Vec::new();
    let mut cte_scopes: Vec<(usize, String)> = Vec::new();
    let mut pending_ctes: Vec<(usize, usize, String)> = Vec::new();
    let mut paren_depth: usize = 0;

    let mut i = 0;
    while i < tokens.len() {
        while let Some(pos) = pending_ctes.iter().position(|(at, _, _)| *at == i) {
            let (_, depth, name) = pending_ctes.remove(pos);
            cte_scopes.push((depth, name));
        }
        // Track parentheses so commas inside function calls or subqueries don't trigger
        // outer FROM-list relation scanning.
        if let SqlTok::Punct(b) = tokens[i] {
            match b {
                b'(' => {
                    // Keep `expect_relation` across `(` so parenthesised joins such as
                    // `FROM (up.t JOIN b USING (id))` scan `up.t`; subquery openers
                    // (`SELECT`, `WITH`, `VALUES`) clear `expect_relation` immediately.
                    paren_depth += 1;
                }
                b')' => {
                    if expr_from_depths.last() == Some(&paren_depth) {
                        expr_from_depths.pop();
                    }
                    if from_paren_depth.last() == Some(&paren_depth) {
                        from_paren_depth.pop();
                        in_from_list = !from_paren_depth.is_empty();
                    }
                    while cte_scopes.last().is_some_and(|(d, _)| *d == paren_depth) {
                        cte_scopes.pop();
                    }
                    paren_depth = paren_depth.saturating_sub(1);
                    expect_relation = false;
                }
                b',' => {
                    expect_relation = in_from_list && from_paren_depth.last() == Some(&paren_depth);
                }
                b';' => {
                    expect_relation = false;
                    in_from_list = false;
                    from_paren_depth.clear();
                    expr_from_depths.clear();
                    cte_scopes.clear();
                    pending_ctes.clear();
                }
                _ => {}
            }
            i += 1;
            continue;
        }

        // Database-targeting commands that name a connection without a dot:
        // `USE <conn>`, `DETACH [DATABASE] [IF EXISTS] <conn>`, `[FORCE] CHECKPOINT <conn>`,
        // `SHOW [ALL] TABLES (FROM | IN) <conn>`.
        if tokens[i].is_kw("use")
            && let Some((parts, next)) = read_ident_chain(tokens, i + 1)
        {
            if conn_names.contains(parts[0]) {
                entry.connections.insert(parts[0].to_string());
            }
            i = next;
            continue;
        }
        if tokens[i].is_kw("detach") {
            let mut j = i + 1;
            if tokens.get(j).is_some_and(|t| t.is_kw("database")) {
                j += 1;
            }
            if tokens.get(j).is_some_and(|t| t.is_kw("if"))
                && tokens.get(j + 1).is_some_and(|t| t.is_kw("exists"))
            {
                j += 2;
            }
            if let Some((parts, next)) = read_ident_chain(tokens, j) {
                if conn_names.contains(parts[0]) {
                    entry.connections.insert(parts[0].to_string());
                }
                i = next;
                continue;
            }
        }
        if tokens[i].is_kw("checkpoint")
            && let Some((parts, next)) = read_ident_chain(tokens, i + 1)
        {
            if conn_names.contains(parts[0]) {
                entry.connections.insert(parts[0].to_string());
            }
            i = next;
            continue;
        }
        if tokens[i].is_kw("export")
            && tokens.get(i + 1).is_some_and(|t| t.is_kw("database"))
            && let Some((parts, next)) = read_ident_chain(tokens, i + 2)
            && tokens.get(next).is_some_and(|t| t.is_kw("to"))
        {
            if conn_names.contains(parts[0]) {
                entry.connections.insert(parts[0].to_string());
            }
            i = next + 1;
            continue;
        }
        if tokens[i].is_kw("show") {
            let mut j = i + 1;
            let has_all = tokens.get(j).is_some_and(|t| t.is_kw("all"));
            if has_all {
                j += 1;
            }
            if tokens.get(j).is_some_and(|t| t.is_kw("databases")) {
                entry.dynamic = true;
                return entry;
            }
            if tokens.get(j).is_some_and(|t| t.is_kw("tables")) {
                if tokens
                    .get(j + 1)
                    .is_some_and(|t| t.is_kw("from") || t.is_kw("in"))
                    && let Some((parts, next)) = read_ident_chain(tokens, j + 2)
                {
                    if conn_names.contains(parts[0]) {
                        entry.connections.insert(parts[0].to_string());
                    }
                    i = next;
                    continue;
                }
                if has_all {
                    entry.dynamic = true;
                    return entry;
                }
            } else {
                // `SHOW <conn>.<table>` / `SHOW <view>` is DuckDB's `DESCRIBE` shorthand
                // when it starts a statement/subquery or follows `AS`.
                let at_stmt_start = i == 0
                    || matches!(tokens[i - 1], SqlTok::Punct(b';' | b'('))
                    || tokens[i - 1].is_kw("as");
                if at_stmt_start {
                    expect_relation = true;
                    i += 1;
                    continue;
                }
            }
        }

        // Clause-level keywords that start or end relation positions.
        if let SqlTok::Ident {
            ref text,
            quoted: false,
        } = tokens[i]
        {
            match text.as_str() {
                "from" => {
                    let in_expr_from = expr_from_depths.last() == Some(&paren_depth);
                    if !is_distinct_from(tokens, i) && !in_expr_from {
                        expect_relation = true;
                        in_from_list = true;
                        if from_paren_depth.last() != Some(&paren_depth) {
                            from_paren_depth.push(paren_depth);
                        }
                    }
                    i += 1;
                    continue;
                }
                "desc" => {
                    // `DESC` is a `DESCRIBE` alias only at statement/subquery start or after
                    // `AS`, never in `ORDER BY col DESC`.
                    let is_describe = i == 0
                        || matches!(tokens[i - 1], SqlTok::Punct(b';' | b'('))
                        || tokens[i - 1].is_kw("as");
                    if is_describe {
                        expect_relation = true;
                    }
                    i += 1;
                    continue;
                }
                "join" | "lateral" | "into" | "update" | "copy" | "truncate" | "describe"
                | "summarize" | "pivot" | "unpivot" | "pivot_wider" | "pivot_longer" => {
                    expect_relation = true;
                    i += 1;
                    continue;
                }
                "table" | "schema" | "view" | "sequence" | "type" | "macro" | "function"
                | "index" | "column" => {
                    if preceded_by_ddl_verb(tokens, i) {
                        let mut j = i + 1;
                        if matches!(text.as_str(), "macro" | "function")
                            && tokens.get(j).is_some_and(|t| t.is_kw("table"))
                        {
                            j += 1;
                        }
                        if tokens.get(j).is_some_and(|t| t.is_kw("if")) {
                            j += 1;
                            if tokens.get(j).is_some_and(|t| t.is_kw("not")) {
                                j += 1;
                            }
                            if tokens.get(j).is_some_and(|t| t.is_kw("exists")) {
                                j += 1;
                            }
                        }
                        // `CREATE [UNIQUE] INDEX [IF NOT EXISTS] ON <conn>.<table> (...)`
                        // (anonymous index with no index name before `ON`).
                        if text == "index"
                            && tokens.get(j).is_some_and(|t| t.is_kw("on"))
                            && let Some((tbl_parts, tbl_next)) = read_ident_chain(tokens, j + 1)
                        {
                            if tbl_parts.len() >= 2 && conn_names.contains(tbl_parts[0]) {
                                entry.connections.insert(tbl_parts[0].to_string());
                            }
                            i = tbl_next;
                            continue;
                        }
                        if let Some((parts, mut next)) = read_ident_chain(tokens, j) {
                            if parts.len() >= 2 && conn_names.contains(parts[0]) {
                                entry.connections.insert(parts[0].to_string());
                            }
                            // `CREATE [UNIQUE] INDEX idx ON <conn>.<table> (...)`: also inspect
                            // the target table after `ON` without recording it as a view read.
                            if text == "index"
                                && tokens.get(next).is_some_and(|t| t.is_kw("on"))
                                && let Some((tbl_parts, tbl_next)) =
                                    read_ident_chain(tokens, next + 1)
                            {
                                if tbl_parts.len() >= 2 && conn_names.contains(tbl_parts[0]) {
                                    entry.connections.insert(tbl_parts[0].to_string());
                                }
                                next = tbl_next;
                            }
                            i = next;
                            continue;
                        }
                        i += 1;
                        continue;
                    } else if text == "table" {
                        expect_relation = true;
                        i += 1;
                        continue;
                    }
                    // Unreserved DDL keywords (`index`, `type`, `view`, `schema`, …) outside
                    // DDL fall through to the identifier-chain and call scanner below so
                    // connections, views, and macros with those names still resolve.
                }
                "using" => {
                    // `JOIN ... USING (col)` has `(` next; `DELETE FROM a USING b` has a table.
                    if !matches!(tokens.get(i + 1), Some(SqlTok::Punct(b'('))) {
                        expect_relation = true;
                    }
                    i += 1;
                    continue;
                }
                "on" => {
                    // `JOIN ... ON <expr>` ends relation expectation without leaving the
                    // enclosing `FROM` list, so `FROM a JOIN b ON a.id = b.id, up.t` still
                    // scans `up.t` after the comma.
                    expect_relation = false;
                    i += 1;
                    continue;
                }
                "with" => {
                    expect_relation = false;
                    if from_paren_depth.last() == Some(&paren_depth) {
                        from_paren_depth.pop();
                        in_from_list = !from_paren_depth.is_empty();
                    }
                    for (activate_at, name) in collect_cte_activations_at_with(tokens, i) {
                        pending_ctes.push((activate_at, paren_depth, name));
                    }
                    i += 1;
                    continue;
                }
                "where" | "group" | "order" | "having" | "limit" | "offset" | "union"
                | "intersect" | "except" | "qualify" | "window" | "set" | "values" | "select"
                | "returning" => {
                    expect_relation = false;
                    if from_paren_depth.last() == Some(&paren_depth) {
                        from_paren_depth.pop();
                        in_from_list = !from_paren_depth.is_empty();
                    }
                    i += 1;
                    continue;
                }
                "as" => {
                    // Skip a genuine table/column alias after `AS`, but never skip a call
                    // (`AS m1()`), a qualified name (`AS up.fn()`), or a DuckDB query opener
                    // (`SELECT`, `WITH`, `FROM`, `TABLE`, `VALUES`, `PIVOT`, `SUMMARIZE`, …).
                    expect_relation = false;
                    let next_is_call_or_qualified =
                        matches!(tokens.get(i + 2), Some(SqlTok::Punct(b'(' | b'.')));
                    if !next_is_call_or_qualified
                        && tokens.get(i + 1).is_some_and(|t| {
                            matches!(t, SqlTok::Ident { .. })
                                && !t.is_kw("select")
                                && !t.is_kw("with")
                                && !t.is_kw("from")
                                && !t.is_kw("table")
                                && !t.is_kw("values")
                                && !t.is_kw("pivot")
                                && !t.is_kw("unpivot")
                                && !t.is_kw("pivot_wider")
                                && !t.is_kw("pivot_longer")
                                && !t.is_kw("describe")
                                && !t.is_kw("desc")
                                && !t.is_kw("summarize")
                                && !t.is_kw("show")
                        })
                    {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    continue;
                }
                "only" => {
                    // `FROM ONLY tbl` preserves `expect_relation`.
                    i += 1;
                    continue;
                }
                _ => {}
            }
        }

        // Identifier chain: either a function/macro call (`chain(...)`) or a relation/column.
        if let Some((parts, next)) = read_ident_chain(tokens, i) {
            let is_call = matches!(tokens.get(next), Some(SqlTok::Punct(b'(')));
            if is_call {
                let fn_name = *parts.last().unwrap();
                if is_dynamic_fn(fn_name) {
                    entry.dynamic = true;
                    return entry;
                }
                if let Some((arg_pos, prefix)) = connection_arg_spec(fn_name) {
                    match call_arg_slice(tokens, next, arg_pos) {
                        Some([SqlTok::Str(lit)]) => {
                            let lower = lit.to_lowercase();
                            if let Some(alias) = lower.strip_prefix(prefix)
                                && conn_names.contains(alias)
                            {
                                entry.connections.insert(alias.to_string());
                            }
                        }
                        _ => {
                            entry.dynamic = true;
                            return entry;
                        }
                    }
                } else if parts.len() == 1 && is_expr_from_fn(fn_name) {
                    // Track the opening `(` depth so `FROM` inside `EXTRACT(YEAR FROM x)` or
                    // `TRIM(' ' FROM x)` is not mistaken for a relation clause.
                    expr_from_depths.push(paren_depth + 1);
                } else if is_catalog_metadata_fn(fn_name) {
                    let call_end = skip_balanced_parens(tokens, next).unwrap_or(next);
                    match catalog_filter_connection(tokens, call_end, conn_names) {
                        Some(Some(alias)) => {
                            entry.connections.insert(alias);
                        }
                        Some(None) => {}
                        None => {
                            entry.dynamic = true;
                            return entry;
                        }
                    }
                } else if parts.len() >= 2 && conn_names.contains(parts[0]) {
                    entry.connections.insert(parts[0].to_string());
                } else {
                    let schema = (parts.len() >= 2).then(|| parts[parts.len() - 2].to_string());
                    entry.refs.insert(ObjectRef {
                        kind: DefKind::Macro,
                        schema,
                        name: fn_name.to_string(),
                    });
                }
                expect_relation = false;
                i = next;
                continue;
            }

            if expect_relation {
                expect_relation = false;
                if parts.len() >= 2 && conn_names.contains(parts[0]) {
                    entry.connections.insert(parts[0].to_string());
                } else if parts.len() >= 2 && parts[0] == "information_schema" {
                    match catalog_filter_connection(tokens, next, conn_names) {
                        Some(Some(alias)) => {
                            entry.connections.insert(alias);
                        }
                        Some(None) => {}
                        None => {
                            entry.dynamic = true;
                            return entry;
                        }
                    }
                } else if parts.len() >= 2 {
                    entry.refs.insert(ObjectRef {
                        kind: DefKind::View,
                        schema: Some(parts[parts.len() - 2].to_string()),
                        name: parts[parts.len() - 1].to_string(),
                    });
                } else if !cte_scopes.iter().any(|(_, name)| name == parts[0]) {
                    entry.refs.insert(ObjectRef {
                        kind: DefKind::View,
                        schema: None,
                        name: parts[0].to_string(),
                    });
                }
            }
            i = next;
            continue;
        }

        i += 1;
    }

    entry
}

enum DefStmt<'a> {
    Create {
        key: DefKey,
        body: &'a str,
        if_not_exists: bool,
    },
    Drop {
        key: DefKey,
    },
    Rename {
        old: DefKey,
        new: DefKey,
    },
}

/// Parse a `CREATE [OR REPLACE] [VIEW|MACRO|FUNCTION] ...`, `DROP [VIEW|MACRO|FUNCTION] ...`,
/// or `ALTER VIEW [IF EXISTS] <old> RENAME TO <new>` statement, returning `None` for any
/// other statement, for `TEMP`/`TEMPORARY` objects, or for objects qualified under `temp.` or
/// an attached connection name. Quoted identifiers are never mistaken for SQL keywords.
fn parse_definition_stmt<'a>(stmt: &'a str, conn_names: &BTreeSet<String>) -> Option<DefStmt<'a>> {
    let mut cur = Lexer::new(stmt);
    let first = cur.next_word()?;
    if first.is_kw("create") {
        let mut word = cur.next_word()?;
        if word.is_kw("or") {
            let replace = cur.next_word()?;
            if !replace.is_kw("replace") {
                return None;
            }
            word = cur.next_word()?;
        }
        if word.is_kw("temp") || word.is_kw("temporary") {
            return None;
        }
        if word.is_kw("persistent") {
            word = cur.next_word()?;
        }
        let kind = if word.is_kw("view") {
            DefKind::View
        } else if word.is_kw("macro") || word.is_kw("function") {
            DefKind::Macro
        } else {
            return None;
        };
        // Optional `TABLE` (only for `CREATE MACRO TABLE`, never `CREATE VIEW "table"`) and
        // optional unquoted `IF NOT EXISTS`.
        let mut next = cur.peek_word()?;
        if kind == DefKind::Macro && next.is_kw("table") {
            cur.next_word();
            next = cur.peek_word()?;
        }
        let mut if_not_exists = false;
        if next.is_kw("if") {
            cur.next_word();
            if !cur.next_word()?.is_kw("not") || !cur.next_word()?.is_kw("exists") {
                return None;
            }
            if_not_exists = true;
        }
        let key = cur.next_def_key(kind, conn_names)?;
        let body = cur.rest();
        return Some(DefStmt::Create {
            key,
            body,
            if_not_exists,
        });
    }
    if first.is_kw("drop") {
        let mut word = cur.next_word()?;
        if word.is_kw("persistent") {
            word = cur.next_word()?;
        }
        let kind = if word.is_kw("view") {
            DefKind::View
        } else if word.is_kw("macro") || word.is_kw("function") {
            DefKind::Macro
        } else {
            return None;
        };
        if kind == DefKind::Macro && cur.peek_word().is_some_and(|w| w.is_kw("table")) {
            cur.next_word();
        }
        if cur.peek_word().is_some_and(|w| w.is_kw("if")) {
            cur.next_word();
            if !cur.next_word()?.is_kw("exists") {
                return None;
            }
        }
        let key = cur.next_def_key(kind, conn_names)?;
        return Some(DefStmt::Drop { key });
    }
    if first.is_kw("alter") {
        let word = cur.next_word()?;
        if !word.is_kw("view") {
            return None;
        }
        if cur.peek_word().is_some_and(|w| w.is_kw("if")) {
            cur.next_word();
            if !cur.next_word()?.is_kw("exists") {
                return None;
            }
        }
        let old = cur.next_def_key(DefKind::View, conn_names)?;
        if !cur.next_word()?.is_kw("rename") || !cur.next_word()?.is_kw("to") {
            return None;
        }
        let new_name = cur.next_word()?.text.to_lowercase();
        let new = DefKey {
            kind: DefKind::View,
            schema: old.schema.clone(),
            name: new_name,
        };
        return Some(DefStmt::Rename { old, new });
    }
    None
}

struct LexWord {
    text: String,
    quoted: bool,
}

impl LexWord {
    fn is_kw(&self, kw: &str) -> bool {
        !self.quoted && self.text.eq_ignore_ascii_case(kw)
    }
}

struct Lexer<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn skip_trivia(&mut self) {
        let bytes = self.src.as_bytes();
        loop {
            while self.pos < bytes.len() && bytes[self.pos].is_ascii_whitespace() {
                self.pos += 1;
            }
            if self.pos >= bytes.len() {
                break;
            }
            let (end, is_comment) = next_piece(bytes, self.pos);
            if is_comment {
                self.pos = end;
            } else {
                break;
            }
        }
    }

    fn peek_word(&self) -> Option<LexWord> {
        let mut copy = Lexer {
            src: self.src,
            pos: self.pos,
        };
        copy.next_word()
    }

    fn next_word(&mut self) -> Option<LexWord> {
        self.skip_trivia();
        let bytes = self.src.as_bytes();
        if self.pos >= bytes.len() {
            return None;
        }
        let start = self.pos;
        match bytes[start] {
            quote @ (b'"' | b'`') => {
                let (end, _) = next_piece(bytes, start);
                self.pos = end;
                Some(LexWord {
                    text: unquote_ident(&self.src[start..end], quote),
                    quoted: true,
                })
            }
            b if is_tag_byte(b, true) => {
                let (end, _) = next_piece(bytes, start);
                self.pos = end;
                Some(LexWord {
                    text: self.src[start..end].to_string(),
                    quoted: false,
                })
            }
            _ => None,
        }
    }

    /// Read a `[catalog.][schema.]name` object identifier and turn it into a [`DefKey`],
    /// returning `None` for `temp.` objects or objects qualified under an attached connection.
    fn next_def_key(&mut self, kind: DefKind, conn_names: &BTreeSet<String>) -> Option<DefKey> {
        let mut parts = vec![self.next_word()?.text];
        loop {
            self.skip_trivia();
            if self.src.as_bytes().get(self.pos) == Some(&b'.') {
                self.pos += 1;
                parts.push(self.next_word()?.text);
            } else {
                break;
            }
        }
        let lowered: Vec<String> = parts.into_iter().map(|p| p.to_lowercase()).collect();
        if lowered.len() >= 2 && (lowered[0] == "temp" || conn_names.contains(&lowered[0])) {
            return None;
        }
        let name = lowered.last()?.clone();
        let schema = if lowered.len() >= 2 {
            lowered[lowered.len() - 2].clone()
        } else {
            "main".to_string()
        };
        Some(DefKey { kind, schema, name })
    }

    /// Read an unqualified or `_arcform_item.` object name, preserving written case and
    /// excluding objects qualified under other schemas.
    fn next_item_object_name(&mut self) -> Option<String> {
        let mut parts = vec![self.next_word()?.text];
        loop {
            self.skip_trivia();
            if self.src.as_bytes().get(self.pos) == Some(&b'.') {
                self.pos += 1;
                parts.push(self.next_word()?.text);
            } else {
                break;
            }
        }
        match parts.as_slice() {
            [name] => Some(name.clone()),
            [schema, name] if schema.eq_ignore_ascii_case("_arcform_item") => Some(name.clone()),
            _ => None,
        }
    }

    /// Consume one target in a `DROP` comma-separated target list, returning `None` at
    /// end-of-statement or `CASCADE`/`RESTRICT`, `Some(Some(name))` for an unqualified or
    /// `_arcform_item`-qualified target, and `Some(None)` for any other schema (so the
    /// caller can advance past it to later targets).
    fn next_drop_target_item_name(&mut self) -> Option<Option<String>> {
        let peek = self.peek_word()?;
        if peek.is_kw("cascade") || peek.is_kw("restrict") {
            return None;
        }
        let mut parts = vec![self.next_word()?.text];
        loop {
            self.skip_trivia();
            if self.src.as_bytes().get(self.pos) == Some(&b'.') {
                self.pos += 1;
                parts.push(self.next_word()?.text);
            } else {
                break;
            }
        }
        match parts.as_slice() {
            [name] => Some(Some(name.clone())),
            [schema, name] if schema.eq_ignore_ascii_case("_arcform_item") => {
                Some(Some(name.clone()))
            }
            _ => Some(None),
        }
    }
}

/// A persistent view left in `_arcform_item` by a list SQL step that may need
/// in-process materialisation (including `__arc_*` scratch views only when
/// `retain_session_scratch` is `true` and the view depends on session-local state).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ItemCreatedView {
    pub(crate) name: String,
    pub(crate) if_not_exists: bool,
    /// Whether this view's own definition (or step-wide session DDL such as `LOAD`,
    /// `INSTALL`, `USE`, `PRAGMA`, non-variable `SET`, `CREATE SECRET`, or a dot command)
    /// depends on session-local state that would not exist on a bare DuckDB connection.
    pub(crate) needs_session_materialization: bool,
}

/// Persistent macros and views whose definitions depend on session-local state
/// (such as declared connections, `getenv`/`getvariable`/`current_setting`, relative file
/// reads, or dynamic SQL) and therefore require views that call or read them inside a list
/// step to be materialised in-process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SessionCatalog {
    /// Lowercased `(defining_schema, macro_name)` pairs for persistent macros whose
    /// definitions depend on session-local state when invoked from a list step.
    pub(crate) macros: std::collections::HashSet<(String, String)>,
    /// Lowercased macro names defined as pure in `_arcform_item` by this item, shadowing
    /// unqualified calls to a `main` macro of the same name.
    pub(crate) pure_item_macros: std::collections::HashSet<String>,
    /// Lowercased `(schema, view_name)` pairs for persistent views whose definitions
    /// depend on session-local state.
    pub(crate) views: std::collections::HashSet<(String, String)>,
}

/// Result of inspecting a list SQL step for views to materialise and persistent macros/views
/// whose bodies depend on session-local state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ItemViewAnalysis {
    pub(crate) views: Vec<ItemCreatedView>,
    pub(crate) session: SessionCatalog,
}

/// Extract the persistent views left in `_arcform_item` at the end of a list SQL step,
/// preserving each view's written identifier casing and statement order.
///
/// When `classify_session` is `true`, also classifies per view whether its definition
/// requires in-process materialisation (including transitively through persistent macros
/// or views in the Protocol database or earlier steps of the same item) and returns the
/// updated [`SessionCatalog`]. When `classify_session` is `false` (for example when no
/// later step can mutate local tables), skips per-view SQL re-parsing for non-scratch
/// views and leaves their `needs_session_materialization` as `true`.
///
/// `__arc_*` scratch views are excluded from the returned `views` unless
/// `retain_session_scratch` is `true` and the scratch view's own body depends on
/// session-local state (checked via `view_stmt_needs_session` even when
/// `classify_session` is `false`), so dangling or pure scratch views are never evaluated
/// while session-dependent scratch views used by a later step still materialise in-process.
#[allow(clippy::too_many_arguments)]
pub(crate) fn item_created_views(
    sql: &str,
    conn_names: &BTreeSet<String>,
    defs: &Definitions,
    catalog: &crate::connection::ConnectionCatalog,
    prior_session: &SessionCatalog,
    has_step_extensions: bool,
    classify_session: bool,
    retain_session_scratch: bool,
) -> ItemViewAnalysis {
    let (batches, commands) = cli_batches_and_commands(sql.as_bytes());
    let mut views: Vec<(String, ItemCreatedView)> = Vec::new();
    let mut local_tables: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut existing_views: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut temp_tables: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut temp_views: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut temp_objects: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut dropped_preexisting: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut session = prior_session.clone();
    let mut local_defs = defs.clone();
    let mut step_wide_session = !commands.is_empty() || has_step_extensions;

    for batch in &batches {
        let normalized = strip_unicode_spaces(&batch.text);
        let batch_sql = String::from_utf8_lossy(&normalized);
        for (start, end) in statement_byte_ranges(&batch_sql) {
            let Some(stmt) = batch_sql.get(start..end) else {
                continue;
            };
            apply_item_view_stmt(
                stmt,
                &mut views,
                &mut local_tables,
                &mut existing_views,
                &mut temp_tables,
                &mut temp_views,
                &mut temp_objects,
                &mut dropped_preexisting,
                &mut session,
                &mut step_wide_session,
                conn_names,
                &mut local_defs,
                catalog,
                classify_session,
                retain_session_scratch,
            );
        }
    }

    session
        .views
        .retain(|(schema, _)| schema != "_arcform_item");
    ItemViewAnalysis {
        views: views
            .into_iter()
            .filter(|(lower, v)| {
                !lower.starts_with(crate::introspect::SCRATCH_PREFIX)
                    || (retain_session_scratch && v.needs_session_materialization)
            })
            .map(|(_, v)| v)
            .collect(),
        session,
    }
}

/// Discover persistent macros and views already stored in `db_path` (for example created
/// by an earlier step in `main` or preserved from a previous run) whose bodies depend on
/// session-local state, resolving macro-to-macro, view-to-macro, and view-to-view chains
/// to a fixed point.
pub(crate) fn database_session_objects(
    db_path: &Path,
    block_name: &str,
    conn_names: &BTreeSet<String>,
    defs: &Definitions,
) -> Result<SessionCatalog> {
    if !db_path.exists() {
        return Ok(SessionCatalog::default());
    }
    let map_err = |action: &str, e: duckdb::Error| crate::error::Error::BlockFailed {
        step: block_name.to_string(),
        reason: format!("block '{block_name}': could not {action}: {e}"),
    };
    let config = Config::default()
        .access_mode(AccessMode::ReadOnly)
        .map_err(|e| map_err("configure read-only database access", e))?;
    let conn = crate::scratch_duckdb::open_with_flags(db_path, config)
        .map_err(|e| map_err("open database to inspect persistent macros and views", e))?;
    let mut macros: Vec<(String, String, String)> = Vec::new();
    let mut catalog_macros: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT schema_name, function_name, macro_definition FROM duckdb_functions() \
                 WHERE NOT internal AND database_name != 'temp' AND macro_definition IS NOT NULL \
                   AND NOT starts_with(schema_name, '_arcform_')",
            )
            .map_err(|e| map_err("list persistent macros", e))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| map_err("query persistent macros", e))?;
        while let Some(row) = rows
            .next()
            .map_err(|e| map_err("read persistent macro row", e))?
        {
            let schema: String = row
                .get(0)
                .map_err(|e| map_err("read persistent macro schema", e))?;
            let name: String = row
                .get(1)
                .map_err(|e| map_err("read persistent macro name", e))?;
            let body: String = row
                .get(2)
                .map_err(|e| map_err("read persistent macro definition", e))?;
            let sl = schema.to_lowercase();
            let nl = name.to_lowercase();
            catalog_macros.insert((sl.clone(), nl.clone()));
            macros.push((sl, nl, body));
        }
    }
    let mut catalog_relations: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT schema_name, table_name FROM duckdb_tables() \
                 WHERE NOT internal AND NOT temporary \
                   AND NOT starts_with(schema_name, '_arcform_')",
            )
            .map_err(|e| map_err("list persistent tables", e))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| map_err("query persistent tables", e))?;
        while let Some(row) = rows
            .next()
            .map_err(|e| map_err("read persistent table row", e))?
        {
            let schema: String = row
                .get(0)
                .map_err(|e| map_err("read persistent table schema", e))?;
            let name: String = row
                .get(1)
                .map_err(|e| map_err("read persistent table name", e))?;
            catalog_relations.insert((schema.to_lowercase(), name.to_lowercase()));
        }
    }
    let mut stored_views: Vec<(String, String, String)> = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT schema_name, view_name, sql FROM duckdb_views() \
                 WHERE NOT internal AND NOT temporary \
                   AND NOT starts_with(schema_name, '_arcform_')",
            )
            .map_err(|e| map_err("list persistent views", e))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| map_err("query persistent views", e))?;
        while let Some(row) = rows
            .next()
            .map_err(|e| map_err("read persistent view row", e))?
        {
            let schema: String = row
                .get(0)
                .map_err(|e| map_err("read persistent view schema", e))?;
            let name: String = row
                .get(1)
                .map_err(|e| map_err("read persistent view name", e))?;
            let schema_lower = schema.to_lowercase();
            let lower = name.to_lowercase();
            catalog_relations.insert((schema_lower.clone(), lower.clone()));
            let view_sql: Option<String> = row
                .get(2)
                .map_err(|e| map_err("read persistent view definition", e))?;
            if let Some(sql_text) = view_sql {
                let body = parse_definition_stmt(&sql_text, conn_names)
                    .and_then(|s| match s {
                        DefStmt::Create { body, .. } => Some(body.to_string()),
                        DefStmt::Drop { .. } | DefStmt::Rename { .. } => None,
                    })
                    .unwrap_or(sql_text);
                stored_views.push((schema_lower, lower, body));
            }
        }
    }
    let empty_temps = std::collections::HashSet::new();
    let mut caller_schemas: BTreeSet<String> = BTreeSet::from(["main".to_string()]);
    for (schema, _, _) in &stored_views {
        caller_schemas.insert(schema.clone());
    }
    // DuckDB expands macros under the caller's search path (`main` for list steps, or the
    // owning schema `S` first when called from a stored view in `S`), while keeping each
    // macro keyed by `(defining_schema, macro_name)` so a session-dependent `other.calc`
    // never pollutes a pure `main.calc`.
    let mut macros_by_schema: HashMap<String, std::collections::HashSet<(String, String)>> =
        HashMap::new();
    let mut session_views: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    loop {
        let mut changed = false;
        for caller_schema in &caller_schemas {
            let probe = SessionCatalog {
                macros: macros_by_schema
                    .get(caller_schema)
                    .cloned()
                    .unwrap_or_default(),
                pure_item_macros: std::collections::HashSet::new(),
                views: session_views.clone(),
            };
            for (def_schema, name, body) in &macros {
                let macro_key = (def_schema.clone(), name.clone());
                if !probe.macros.contains(&macro_key)
                    && macro_body_needs_session(
                        body,
                        &empty_temps,
                        &probe,
                        conn_names,
                        defs,
                        Some(&catalog_relations),
                        Some(&catalog_macros),
                        caller_schema,
                    )
                {
                    macros_by_schema
                        .entry(caller_schema.clone())
                        .or_default()
                        .insert(macro_key);
                    changed = true;
                }
            }
        }
        for (schema, name, body) in &stored_views {
            let key = (schema.clone(), name.clone());
            if !session_views.contains(&key) {
                let probe = SessionCatalog {
                    macros: macros_by_schema.get(schema).cloned().unwrap_or_default(),
                    pure_item_macros: std::collections::HashSet::new(),
                    views: session_views.clone(),
                };
                if macro_body_needs_session(
                    body,
                    &empty_temps,
                    &probe,
                    conn_names,
                    defs,
                    Some(&catalog_relations),
                    Some(&catalog_macros),
                    schema,
                ) {
                    session_views.insert(key);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    Ok(SessionCatalog {
        macros: macros_by_schema.remove("main").unwrap_or_default(),
        pure_item_macros: std::collections::HashSet::new(),
        views: session_views,
    })
}

/// Whether a lowercased quoted identifier rendered by DuckDB's `macro_definition` after
/// `FROM`/`JOIN` looks like a replacement-scan file path, glob, or URL rather than an
/// ordinary quoted table name.
fn looks_like_rendered_file_target(name: &str) -> bool {
    if crate::asset_kind::is_remote(name) || name.contains(['/', '\\', '*', '?', '[']) {
        return true;
    }
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext,
        "csv"
            | "tsv"
            | "parquet"
            | "pq"
            | "json"
            | "jsonl"
            | "ndjson"
            | "xlsx"
            | "xls"
            | "txt"
            | "gz"
            | "zst"
            | "avro"
            | "ipc"
            | "arrow"
            | "feather"
            | "geojson"
            | "gpkg"
            | "shp"
    )
}

#[allow(clippy::too_many_arguments)]
fn body_tokens_need_session(
    tokens: &[SqlTok],
    temp_objects: &std::collections::HashSet<String>,
    session: &SessionCatalog,
    check_file_readers: bool,
    catalog_relations: Option<&std::collections::HashSet<(String, String)>>,
    catalog_macros: Option<&std::collections::HashSet<(String, String)>>,
    default_schema: &str,
) -> bool {
    let mut depth: usize = 0;
    let mut from_depths: Vec<usize> = Vec::new();
    let mut expr_from_depths: Vec<usize> = Vec::new();
    let mut expect_table = false;

    for (idx, tok) in tokens.iter().enumerate() {
        if expect_table {
            match tok {
                SqlTok::Str(_) if check_file_readers => return true,
                SqlTok::Ident { text, quoted } => {
                    if let Some((parts, next)) = read_ident_chain(tokens, idx)
                        && !matches!(tokens.get(next), Some(SqlTok::Punct(b'(')))
                    {
                        let matched_view = match parts.as_slice() {
                            [name] => {
                                let name_s = (*name).to_string();
                                if default_schema != "main"
                                    && catalog_relations.is_some_and(|rels| {
                                        rels.contains(&(default_schema.to_string(), name_s.clone()))
                                    })
                                {
                                    session
                                        .views
                                        .contains(&(default_schema.to_string(), name_s))
                                } else {
                                    session
                                        .views
                                        .contains(&("_arcform_item".to_string(), name_s.clone()))
                                        || session.views.contains(&("main".to_string(), name_s))
                                }
                            }
                            [.., schema, name] => session
                                .views
                                .contains(&((*schema).to_string(), (*name).to_string())),
                            [] => false,
                        };
                        if matched_view {
                            return true;
                        }
                    }
                    let is_schema_prefix = matches!(tokens.get(idx + 1), Some(SqlTok::Punct(b'.')));
                    if check_file_readers
                        && *quoted
                        && !is_schema_prefix
                        && catalog_relations.is_some_and(|rels| {
                            !rels.contains(&(default_schema.to_string(), text.clone()))
                                && !rels.contains(&("main".to_string(), text.clone()))
                        })
                        && looks_like_rendered_file_target(text)
                    {
                        return true;
                    }
                }
                _ => {}
            }
        }
        match tok {
            SqlTok::Punct(b'(') => {
                depth += 1;
                if expect_table {
                    from_depths.push(depth);
                } else {
                    expect_table = false;
                }
                continue;
            }
            SqlTok::Punct(b')') => {
                if expr_from_depths.last() == Some(&depth) {
                    expr_from_depths.pop();
                }
                if from_depths.last() == Some(&depth) {
                    from_depths.pop();
                }
                depth = depth.saturating_sub(1);
                expect_table = false;
                continue;
            }
            SqlTok::Punct(b',') => {
                expect_table = from_depths.last() == Some(&depth);
                continue;
            }
            SqlTok::Punct(_) | SqlTok::Str(_) => {
                expect_table = false;
                continue;
            }
            SqlTok::Ident { text, quoted } => {
                if temp_objects.contains(text.as_str()) {
                    return true;
                }
                if text.as_str() == "temp"
                    && matches!(tokens.get(idx + 1), Some(SqlTok::Punct(b'.')))
                {
                    return true;
                }
                // Check qualified or unqualified calls to tracked session macros, resolving
                // unqualified calls against `_arcform_item`, then `default_schema` (if a
                // macro exists there), then `main`, while qualified calls match only their
                // defining schema.
                if let Some((parts, next)) = read_ident_chain(tokens, idx)
                    && matches!(tokens.get(next), Some(SqlTok::Punct(b'(')))
                {
                    let is_session_macro = match parts.as_slice() {
                        [name] => {
                            let name_s = (*name).to_string();
                            if session
                                .macros
                                .contains(&("_arcform_item".to_string(), name_s.clone()))
                            {
                                true
                            } else if session.pure_item_macros.contains(&name_s) {
                                false
                            } else if default_schema != "main"
                                && catalog_macros.is_some_and(|m| {
                                    m.contains(&(default_schema.to_string(), name_s.clone()))
                                })
                            {
                                session
                                    .macros
                                    .contains(&(default_schema.to_string(), name_s))
                            } else {
                                session.macros.contains(&("main".to_string(), name_s))
                            }
                        }
                        [.., schema, name] => session
                            .macros
                            .contains(&((*schema).to_string(), (*name).to_string())),
                        [] => false,
                    };
                    if is_session_macro {
                        return true;
                    }
                }
                let followed_by_paren = matches!(tokens.get(idx + 1), Some(SqlTok::Punct(b'(')));
                if followed_by_paren
                    && (is_dynamic_fn(text.as_str())
                        || matches!(text.as_str(), "getenv" | "getvariable" | "current_setting"))
                {
                    return true;
                }
                if followed_by_paren {
                    if check_file_readers
                        && (text.starts_with("read_")
                            || text.ends_with("_scan")
                            || text.ends_with("_query")
                            || matches!(text.as_str(), "glob" | "st_read" | "ducklake_snapshots"))
                    {
                        return true;
                    }
                    if is_expr_from_fn(text.as_str()) {
                        expr_from_depths.push(depth + 1);
                    }
                }
                let enters_from = !*quoted
                    && (text.as_str() == "join"
                        || (text.as_str() == "from"
                            && !is_distinct_from(tokens, idx)
                            && expr_from_depths.last() != Some(&depth)));
                if enters_from {
                    if from_depths.last() != Some(&depth) {
                        from_depths.push(depth);
                    }
                    expect_table = true;
                } else if !*quoted
                    && matches!(
                        text.as_str(),
                        "where"
                            | "group"
                            | "having"
                            | "order"
                            | "limit"
                            | "offset"
                            | "qualify"
                            | "window"
                            | "union"
                            | "intersect"
                            | "except"
                            | "select"
                            | "values"
                            | "returning"
                            | "set"
                    )
                {
                    if from_depths.last() == Some(&depth) {
                        from_depths.pop();
                    }
                    expect_table = false;
                } else if *quoted || !matches!(text.as_str(), "lateral" | "only") {
                    expect_table = false;
                }
            }
        }
    }
    false
}

fn view_stmt_needs_session(
    stmt: &str,
    body: &str,
    temp_objects: &std::collections::HashSet<String>,
    session: &SessionCatalog,
    conn_names: &BTreeSet<String>,
    defs: &Definitions,
    catalog: &crate::connection::ConnectionCatalog,
) -> bool {
    let tokens = tokenize_sql(body);
    if body_tokens_need_session(&tokens, temp_objects, session, false, None, None, "main") {
        return true;
    }
    let parsed = crate::introspect::read_sql_with_connections(stmt, "duckdb", None, catalog);
    if !needed(stmt, Some(&parsed), conn_names, defs).is_empty() {
        return true;
    }
    parsed.statements.iter().any(|sa| {
        sa.inputs
            .iter()
            .any(|inp| sa.kinds.get(inp).copied().unwrap_or(AssetKind::Table) != AssetKind::Table)
    })
}

#[allow(clippy::too_many_arguments)]
fn macro_body_needs_session(
    body: &str,
    temp_objects: &std::collections::HashSet<String>,
    session: &SessionCatalog,
    conn_names: &BTreeSet<String>,
    defs: &Definitions,
    catalog_relations: Option<&std::collections::HashSet<(String, String)>>,
    catalog_macros: Option<&std::collections::HashSet<(String, String)>>,
    default_schema: &str,
) -> bool {
    let tokens = tokenize_sql(body);
    if body_tokens_need_session(
        &tokens,
        temp_objects,
        session,
        true,
        catalog_relations,
        catalog_macros,
        default_schema,
    ) {
        return true;
    }
    !needed(body, None, conn_names, defs).is_empty()
}

#[allow(clippy::too_many_arguments)]
fn apply_item_view_stmt(
    stmt: &str,
    views: &mut Vec<(String, ItemCreatedView)>,
    local_tables: &mut std::collections::HashSet<String>,
    existing_views: &mut std::collections::HashSet<String>,
    temp_tables: &mut std::collections::HashSet<String>,
    temp_views: &mut std::collections::HashSet<String>,
    temp_objects: &mut std::collections::HashSet<String>,
    dropped_preexisting: &mut std::collections::HashSet<String>,
    session: &mut SessionCatalog,
    step_wide_session: &mut bool,
    conn_names: &BTreeSet<String>,
    defs: &mut Definitions,
    catalog: &crate::connection::ConnectionCatalog,
    classify_session: bool,
    retain_session_scratch: bool,
) {
    let mut cur = Lexer::new(stmt);
    let Some(first) = cur.next_word() else {
        return;
    };
    if first.is_kw("install") || first.is_kw("load") || first.is_kw("use") || first.is_kw("pragma")
    {
        *step_wide_session = true;
        return;
    }
    if first.is_kw("attach") {
        let tokens = tokenize_sql(stmt);
        let mut found_alias = false;
        for (idx, tok) in tokens.iter().enumerate() {
            if matches!(tok, SqlTok::Ident { text, quoted: false } if text == "as")
                && let Some(SqlTok::Ident { text: alias, .. }) = tokens.get(idx + 1)
            {
                temp_objects.insert(alias.clone());
                found_alias = true;
            }
        }
        if !found_alias {
            *step_wide_session = true;
        }
        return;
    }
    if first.is_kw("set") {
        let next = cur.next_word();
        let is_set_variable = next.as_ref().is_some_and(|w| {
            w.is_kw("variable")
                || (w.is_kw("local") && cur.next_word().is_some_and(|w2| w2.is_kw("variable")))
        });
        if !is_set_variable {
            *step_wide_session = true;
        }
        return;
    }
    if first.is_kw("create") {
        let Some(mut word) = cur.next_word() else {
            return;
        };
        if word.is_kw("or") {
            let Some(replace) = cur.next_word() else {
                return;
            };
            if !replace.is_kw("replace") {
                return;
            }
            let Some(next) = cur.next_word() else {
                return;
            };
            word = next;
        }
        let mut is_temp = false;
        if word.is_kw("temp") || word.is_kw("temporary") {
            is_temp = true;
            let Some(next) = cur.next_word() else {
                return;
            };
            word = next;
        } else if word.is_kw("persistent") {
            let Some(next) = cur.next_word() else {
                return;
            };
            word = next;
        }
        if word.is_kw("secret") {
            *step_wide_session = true;
            return;
        }
        if is_temp {
            if !word.is_kw("view")
                && !word.is_kw("table")
                && !word.is_kw("macro")
                && !word.is_kw("function")
            {
                return;
            }
            if (word.is_kw("macro") || word.is_kw("function"))
                && cur.peek_word().is_some_and(|w| w.is_kw("table"))
            {
                cur.next_word();
            }
            if cur.peek_word().is_some_and(|w| w.is_kw("if")) {
                cur.next_word();
                if !cur.next_word().is_some_and(|w| w.is_kw("not"))
                    || !cur.next_word().is_some_and(|w| w.is_kw("exists"))
                {
                    return;
                }
            }
            if let Some(mut name) = cur.next_word().map(|w| w.text) {
                loop {
                    cur.skip_trivia();
                    if cur.src.as_bytes().get(cur.pos) == Some(&b'.') {
                        cur.pos += 1;
                        if let Some(part) = cur.next_word() {
                            name = part.text;
                        }
                    } else {
                        break;
                    }
                }
                let lower = name.to_lowercase();
                if word.is_kw("table") {
                    temp_tables.insert(lower.clone());
                } else if word.is_kw("view") {
                    temp_views.insert(lower.clone());
                }
                temp_objects.insert(lower);
            }
            return;
        }
        let is_view = word.is_kw("view");
        let is_table = word.is_kw("table");
        let is_macro = word.is_kw("macro") || word.is_kw("function");
        if !is_view && !is_table && !is_macro {
            return;
        }
        if is_macro && cur.peek_word().is_some_and(|w| w.is_kw("table")) {
            cur.next_word();
        }
        let mut if_not_exists = false;
        if cur.peek_word().is_some_and(|w| w.is_kw("if")) {
            cur.next_word();
            if !cur.next_word().is_some_and(|w| w.is_kw("not"))
                || !cur.next_word().is_some_and(|w| w.is_kw("exists"))
            {
                return;
            }
            if_not_exists = true;
        }
        let Some(name) = cur.next_item_object_name() else {
            return;
        };
        let lower = name.to_lowercase();
        if is_macro {
            let needs_session = *step_wide_session
                || macro_body_needs_session(
                    cur.rest(),
                    temp_objects,
                    session,
                    conn_names,
                    defs,
                    None,
                    None,
                    "main",
                );
            let item_key = ("_arcform_item".to_string(), lower.clone());
            if needs_session {
                session.pure_item_macros.remove(&lower);
                session.macros.insert(item_key);
            } else if !if_not_exists {
                session.macros.remove(&item_key);
                session.pure_item_macros.insert(lower);
            }
            defs.record_sql(stmt, conn_names);
            return;
        }
        if is_view {
            let is_scratch = lower.starts_with(crate::introspect::SCRATCH_PREFIX);
            let should_classify = classify_session || (retain_session_scratch && is_scratch);
            let needs_session_materialization = if !should_classify {
                true
            } else {
                *step_wide_session
                    || view_stmt_needs_session(
                        stmt,
                        cur.rest(),
                        temp_objects,
                        session,
                        conn_names,
                        defs,
                        catalog,
                    )
            };
            // If this step explicitly dropped or renamed away `lower` before
            // `CREATE VIEW IF NOT EXISTS`, any pre-step relation is gone so the
            // replacement must be materialised.
            let effective_ine = if_not_exists && !dropped_preexisting.contains(&lower);
            // Only unretained session-dependent `__arc_*` scratch views stay unmaterialised
            // after this step and must taint same-step callers; views that this step
            // materialises itself are re-pointed at backing tables so their callers stay live.
            let taint_unretained_scratch =
                is_scratch && !retain_session_scratch && needs_session_materialization;
            let item_view_key = ("_arcform_item".to_string(), lower.clone());
            if if_not_exists {
                if !local_tables.contains(&lower)
                    && !existing_views.contains(&lower)
                    && !views.iter().any(|(k, _)| k == &lower)
                {
                    if taint_unretained_scratch {
                        session.views.insert(item_view_key);
                    }
                    views.push((
                        lower,
                        ItemCreatedView {
                            name,
                            if_not_exists: effective_ine,
                            needs_session_materialization,
                        },
                    ));
                }
            } else {
                local_tables.remove(&lower);
                existing_views.remove(&lower);
                if taint_unretained_scratch {
                    session.views.insert(item_view_key);
                } else {
                    session.views.remove(&item_view_key);
                }
                if let Some((_, slot)) = views.iter_mut().find(|(k, _)| k == &lower) {
                    *slot = ItemCreatedView {
                        name,
                        if_not_exists: false,
                        needs_session_materialization,
                    };
                } else {
                    views.push((
                        lower,
                        ItemCreatedView {
                            name,
                            if_not_exists: false,
                            needs_session_materialization,
                        },
                    ));
                }
            }
        } else if !if_not_exists
            || (!views.iter().any(|(k, _)| k == &lower) && !existing_views.contains(&lower))
        {
            local_tables.insert(lower);
        }
    } else if first.is_kw("drop") {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum DropKind {
            Any,
            TempOnly,
            PersistentOnly,
        }
        let Some(mut word) = cur.next_word() else {
            return;
        };
        let scope = if word.is_kw("temp") || word.is_kw("temporary") {
            let Some(next) = cur.next_word() else {
                return;
            };
            word = next;
            DropKind::TempOnly
        } else if word.is_kw("persistent") {
            let Some(next) = cur.next_word() else {
                return;
            };
            word = next;
            DropKind::PersistentOnly
        } else {
            DropKind::Any
        };
        let is_view = word.is_kw("view");
        let is_table = word.is_kw("table");
        let is_macro = word.is_kw("macro") || word.is_kw("function");
        if !is_view && !is_table && !is_macro {
            return;
        }
        if is_macro && cur.peek_word().is_some_and(|w| w.is_kw("table")) {
            cur.next_word();
        }
        if cur.peek_word().is_some_and(|w| w.is_kw("if")) {
            cur.next_word();
            if !cur.next_word().is_some_and(|w| w.is_kw("exists")) {
                return;
            }
        }
        while let Some(maybe_name) = cur.next_drop_target_item_name() {
            if let Some(name) = maybe_name {
                let lower = name.to_lowercase();
                if is_view {
                    let drop_persistent = match scope {
                        DropKind::TempOnly => {
                            temp_views.remove(&lower);
                            false
                        }
                        DropKind::PersistentOnly => true,
                        DropKind::Any => !temp_views.remove(&lower),
                    };
                    if drop_persistent {
                        views.retain(|(k, _)| k != &lower);
                        existing_views.remove(&lower);
                        session
                            .views
                            .remove(&("_arcform_item".to_string(), lower.clone()));
                        dropped_preexisting.insert(lower);
                    }
                } else if is_table {
                    let drop_persistent = match scope {
                        DropKind::TempOnly => {
                            temp_tables.remove(&lower);
                            false
                        }
                        DropKind::PersistentOnly => true,
                        DropKind::Any => !temp_tables.remove(&lower),
                    };
                    if drop_persistent {
                        local_tables.remove(&lower);
                        dropped_preexisting.insert(lower);
                    }
                } else if scope != DropKind::TempOnly {
                    session
                        .macros
                        .remove(&("_arcform_item".to_string(), lower.clone()));
                    session.pure_item_macros.remove(&lower);
                    defs.record_sql(stmt, conn_names);
                }
            }
            cur.skip_trivia();
            if cur.src.as_bytes().get(cur.pos) == Some(&b',') {
                cur.pos += 1;
            } else {
                break;
            }
        }
    } else if first.is_kw("alter") {
        let Some(word) = cur.next_word() else {
            return;
        };
        let is_view = word.is_kw("view");
        let is_table = word.is_kw("table");
        if !is_view && !is_table {
            return;
        }
        if cur.peek_word().is_some_and(|w| w.is_kw("if")) {
            cur.next_word();
            if !cur.next_word().is_some_and(|w| w.is_kw("exists")) {
                return;
            }
        }
        let Some(old) = cur.next_item_object_name() else {
            return;
        };
        if !cur.next_word().is_some_and(|w| w.is_kw("rename"))
            || !cur.next_word().is_some_and(|w| w.is_kw("to"))
        {
            return;
        }
        let Some(new_word) = cur.next_word() else {
            return;
        };
        let old_lower = old.to_lowercase();
        let new_lower = new_word.text.to_lowercase();
        if is_view {
            if temp_views.remove(&old_lower) {
                temp_views.insert(new_lower.clone());
                temp_objects.insert(new_lower);
            } else {
                dropped_preexisting.insert(old_lower.clone());
                dropped_preexisting.remove(&new_lower);
                session
                    .views
                    .remove(&("_arcform_item".to_string(), old_lower.clone()));
                let needs_session =
                    if let Some(pos) = views.iter().position(|(k, _)| k == &old_lower) {
                        let flag = views[pos].1.needs_session_materialization;
                        views[pos].0 = new_lower.clone();
                        views[pos].1.name = new_word.text;
                        flag
                    } else {
                        existing_views.remove(&old_lower);
                        existing_views.insert(new_lower.clone());
                        false
                    };
                if !retain_session_scratch
                    && new_lower.starts_with(crate::introspect::SCRATCH_PREFIX)
                    && needs_session
                {
                    session
                        .views
                        .insert(("_arcform_item".to_string(), new_lower));
                }
            }
        } else if temp_tables.remove(&old_lower) {
            temp_tables.insert(new_lower.clone());
            temp_objects.insert(new_lower);
        } else {
            local_tables.remove(&old_lower);
            dropped_preexisting.insert(old_lower);
            dropped_preexisting.remove(&new_lower);
            local_tables.insert(new_lower);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::introspect::{SqlAssets, UnreadStatement};

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn needed_finds_direct_refs_and_ignores_comments_columns_and_plain_strings() {
        let names = set(&["app_db", "warehouse", "id"]);
        let defs = Definitions::default();

        // Direct schema-qualified table reference.
        assert_eq!(
            needed(
                "CREATE TABLE a AS SELECT * FROM app_db.orders;",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["app_db"]))
        );

        // Connection-taking function calls (`postgres_query`, `snowflake_query`, dollar-quoted).
        assert_eq!(
            needed(
                "SELECT * FROM postgres_query('app_db', 'SELECT 1');",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["app_db"]))
        );
        assert_eq!(
            needed(
                "SELECT * FROM postgres_query($$app_db$$, $$SELECT 1$$);",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["app_db"]))
        );
        assert_eq!(
            needed(
                "SELECT * FROM snowflake_query('SELECT 1', '__arc_conn_app_db');",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["app_db"]))
        );

        // `USE`, `DETACH`, `CHECKPOINT`, `EXPORT DATABASE <conn> TO`, and `SHOW TABLES FROM`.
        for sql in [
            "USE app_db; SELECT 1;",
            "DETACH IF EXISTS app_db;",
            "FORCE CHECKPOINT app_db;",
            "EXPORT DATABASE app_db TO 'build/export';",
            "SHOW TABLES FROM app_db;",
        ] {
            assert_eq!(
                needed(sql, None, &names, &defs),
                Needs::Only(set(&["app_db"])),
                "{sql}"
            );
        }

        // Incidental column name, table alias, function argument after comma, expression
        // `FROM` (`EXTRACT`, `TRIM`, `IS DISTINCT FROM`), `ORDER BY ... DESC, ...`, comment,
        // or ordinary string matching a connection name does NOT attach that connection.
        for sql in [
            "INSERT INTO audit(id) VALUES (1);",
            "SELECT id.x, 'app_db' FROM local_tbl AS id WHERE id.x > 0;",
            "SELECT * FROM range(1, id.x);",
            "SELECT EXTRACT(YEAR FROM id.created_at) FROM local_tbl AS id;",
            "SELECT TRIM(' ' FROM id.name) FROM local_tbl AS id;",
            "SELECT a IS DISTINCT FROM id.x, id.y FROM local_tbl AS id;",
            "SELECT id.x, id.y FROM local_tbl AS id ORDER BY id.y DESC, id.x;",
            "-- SELECT * FROM warehouse.sales\n/* app_db.orders */\nSELECT 1;",
        ] {
            assert_eq!(needed(sql, None, &names, &defs), Needs::none(), "{sql}");
        }

        // DuckDB `FROM`-first, `DESC`, `EXISTS`, and `EXTRACT(...)` followed by a subquery
        // at the same paren depth still attach their connection.
        for sql in [
            "FROM app_db.orders;",
            "DESC app_db.orders;",
            "SELECT 1; DESC app_db.orders;",
            "SELECT * FROM (DESC app_db.orders);",
            "SELECT exists(SELECT 1 FROM app_db.orders);",
            "SELECT EXTRACT(YEAR FROM id.created_at), (SELECT count(*) FROM app_db.orders) FROM local_tbl AS id;",
        ] {
            assert_eq!(
                needed(sql, None, &names, &defs),
                Needs::Only(set(&["app_db"])),
                "{sql}"
            );
        }
    }

    #[test]
    fn needed_answers_all_for_incomplete_sql_readings_and_dynamic_calls() {
        let names = set(&["up", "down"]);
        let defs = Definitions::default();

        let unreadable = StepSql {
            unreadable: Some("boom".to_string()),
            ..Default::default()
        };
        assert_eq!(
            needed("SELECT 1", Some(&unreadable), &names, &defs),
            Needs::All
        );

        let unread = StepSql {
            unread: vec![UnreadStatement {
                statement: 1,
                line: 1,
            }],
            ..Default::default()
        };
        assert_eq!(needed("SELECT 1", Some(&unread), &names, &defs), Needs::All);

        let read_by_nothing = StepSql {
            read_by: vec![ReadBy::Nothing],
            ..Default::default()
        };
        assert_eq!(
            needed("SELECT 1", Some(&read_by_nothing), &names, &defs),
            Needs::All
        );

        let mut stmt = SqlAssets::default();
        stmt.unread_table_functions.insert("query".to_string());
        let unread_fn = StepSql {
            statements: vec![stmt],
            ..Default::default()
        };
        assert_eq!(
            needed("SELECT * FROM query('x')", Some(&unread_fn), &names, &defs),
            Needs::All
        );

        // Dynamic SQL calls on ordinary DuckDB steps/hooks (even when `assets` reported no
        // unread table function, e.g. `query(statement_text())` or `query_table(...)`).
        let clean = StepSql::default();
        for sql in [
            "SELECT * FROM query(statement_text());",
            "SELECT * FROM query /* dyn */ (statement_text());",
            "SELECT * FROM query -- dyn\n(statement_text());",
            "SELECT * FROM query_table('up.t');",
            "SELECT * FROM json_execute_serialized_sql(x);",
            "SELECT * FROM postgres_query(target_var, 'SELECT 1');",
            "SELECT * FROM snowflake_query('SELECT 1', secret_var);",
        ] {
            assert_eq!(
                needed(sql, Some(&clean), &names, &defs),
                Needs::All,
                "{sql}"
            );
        }
    }

    #[test]
    fn cli_hash_comments_and_dot_commands_are_handled_as_duckdb_reads_them() {
        let names = set(&["up", "down"]);
        let mut defs = Definitions::default();

        // Leading `# down` line is discarded by DuckDB CLI.
        assert_eq!(
            needed("# down.t\nSELECT 1;", None, &names, &defs),
            Needs::none()
        );

        // `.read` executes unseen SQL and must fall back to `Needs::All`.
        assert_eq!(
            needed(".read models/extract.sql\n", None, &names, &defs),
            Needs::All
        );

        // Non-SQL dot command before `CREATE VIEW` does not prevent `record_sql` from
        // recording the view definition.
        defs.record_sql(".mode csv\nCREATE VIEW v AS SELECT * FROM up.t;\n", &names);
        assert_eq!(
            needed("SELECT * FROM v;", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );

        // `.read` in an earlier step marks definitions unknown so later steps attach all.
        defs.record_sql(".read models/make_views.sql\n", &names);
        assert!(defs.is_unknown());
        assert_eq!(needed("SELECT * FROM v;", None, &names, &defs), Needs::All);
    }

    #[test]
    fn definitions_follow_views_and_macros_transitively_and_handle_cycles() {
        let names = set(&["up", "other"]);
        let mut defs = Definitions::default();
        defs.record_sql(
            "CREATE VIEW v1 AS SELECT * FROM up.t;\n\
             CREATE VIEW v2 AS SELECT * FROM v1;\n\
             CREATE MACRO m_no_arg() AS (SELECT count(*) FROM v2);\n\
             CREATE VIEW cyc_a AS SELECT * FROM cyc_b;\n\
             CREATE VIEW cyc_b AS SELECT * FROM cyc_a;\n",
            &names,
        );

        assert_eq!(
            needed("SELECT * FROM v2;", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("SELECT m_no_arg();", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("SELECT * FROM cyc_a;", None, &names, &defs),
            Needs::none()
        );

        defs.record_sql("DROP VIEW v1;", &names);
        assert_eq!(
            needed("SELECT * FROM v2;", None, &names, &defs),
            Needs::none()
        );
    }

    #[test]
    fn schema_qualified_views_if_not_exists_and_quoted_unicode_names() {
        let names = set(&["up", "other"]);
        let mut defs = Definitions::default();
        defs.record_sql(
            "CREATE VIEW sales.v AS SELECT * FROM up.t;\n\
             CREATE VIEW archive.v AS SELECT * FROM other.t;\n\
             CREATE VIEW IF NOT EXISTS sales.v AS SELECT 1;\n\
             CREATE VIEW \"Order Details\" AS SELECT * FROM up.t;\n\
             CREATE VIEW \"Café\" AS SELECT * FROM other.t;\n",
            &names,
        );

        // `CREATE VIEW IF NOT EXISTS` kept `sales.v -> up`.
        assert_eq!(
            needed("SELECT * FROM sales.v;", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("SELECT * FROM archive.v;", None, &names, &defs),
            Needs::Only(set(&["other"]))
        );
        // Unqualified `v` conservatively resolves both schemas.
        assert_eq!(
            needed("SELECT * FROM v;", None, &names, &defs),
            Needs::Only(set(&["up", "other"]))
        );
        // Dropping `archive.v` leaves `sales.v` intact.
        defs.record_sql("DROP VIEW archive.v;", &names);
        assert_eq!(
            needed("SELECT * FROM sales.v;", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("SELECT * FROM archive.v;", None, &names, &defs),
            Needs::none()
        );

        // Quoted view names with spaces and non-ASCII characters resolve cleanly.
        assert_eq!(
            needed("SELECT * FROM \"Order Details\";", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("SELECT * FROM \"café\";", None, &names, &defs),
            Needs::Only(set(&["other"]))
        );
    }

    #[test]
    fn definitions_load_views_and_macros_from_real_duckdb_file_and_fail_closed_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("absent.duckdb");
        let names = set(&["up", "other"]);
        let absent_defs = Definitions::from_database(&missing, &names);
        assert!(!absent_defs.is_unknown());
        assert_eq!(
            needed("SELECT * FROM v;", None, &names, &absent_defs),
            Needs::none()
        );

        // Corrupt database file fails closed (`unknown = true` -> `Needs::All`).
        let corrupt = dir.path().join("corrupt.duckdb");
        std::fs::write(&corrupt, b"not a valid duckdb database").unwrap();
        let corrupt_defs = Definitions::from_database(&corrupt, &names);
        assert!(corrupt_defs.is_unknown());
        assert_eq!(
            needed("SELECT * FROM v;", None, &names, &corrupt_defs),
            Needs::All
        );

        // Real DuckDB file with schema-qualified and quoted views plus a persistent macro.
        let db_path = dir.path().join("stored.duckdb");
        let up_path = dir.path().join("up.duckdb");
        let other_path = dir.path().join("other.duckdb");
        let conn = crate::scratch_duckdb::open(&db_path).unwrap();
        conn.execute_batch(&format!(
            "ATTACH '{}' AS up; CREATE TABLE up.t AS SELECT 1 AS n;\n\
             ATTACH '{}' AS other; CREATE TABLE other.t AS SELECT 2 AS n;\n\
             CREATE SCHEMA sales;\n\
             CREATE SCHEMA archive;\n\
             CREATE VIEW sales.v AS SELECT * FROM up.t;\n\
             CREATE VIEW archive.v AS SELECT * FROM other.t;\n\
             CREATE VIEW \"Order Details\" AS SELECT * FROM up.t;\n\
             CREATE MACRO m_live() AS (SELECT count(*) FROM sales.v);\n",
            up_path.display(),
            other_path.display()
        ))
        .unwrap();
        drop(conn);

        let defs = Definitions::from_database(&db_path, &names);
        assert!(!defs.is_unknown());
        assert_eq!(
            needed("SELECT * FROM sales.v;", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("SELECT * FROM archive.v;", None, &names, &defs),
            Needs::Only(set(&["other"]))
        );
        assert_eq!(
            needed("SELECT * FROM \"Order Details\";", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("SELECT m_live();", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
    }

    #[test]
    fn temp_views_and_macros_do_not_overwrite_or_pollute_cross_step_definitions() {
        let names = set(&["up", "other"]);
        let mut defs = Definitions::default();
        defs.record_sql("CREATE VIEW v AS SELECT * FROM up.t;", &names);
        defs.record_sql(
            "CREATE TEMP VIEW v AS SELECT 1;\n\
             CREATE TEMPORARY VIEW tv AS SELECT * FROM other.t;\n\
             CREATE VIEW temp.tv2 AS SELECT * FROM other.t;\n\
             CREATE TEMP MACRO tm() AS (SELECT count(*) FROM other.t);\n\
             DROP VIEW temp.v;\n",
            &names,
        );
        assert_eq!(
            needed("SELECT * FROM v;", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("SELECT * FROM tv;", None, &names, &defs),
            Needs::none()
        );
        assert_eq!(
            needed("SELECT * FROM tv2;", None, &names, &defs),
            Needs::none()
        );
        assert_eq!(needed("SELECT tm();", None, &names, &defs), Needs::none());
    }

    #[test]
    fn unclosed_double_quotes_at_eof_do_not_panic() {
        let names = set(&["up"]);
        let mut defs = Definitions::default();
        defs.record_sql("CREATE VIEW \"", &names);
        defs.record_sql("CREATE VIEW \"unclosed", &names);
        assert_eq!(needed("SELECT \"", None, &names, &defs), Needs::none());
    }

    #[test]
    fn prelude_for_filters_connections_without_synthesising_implicit_engine() {
        let manifest = Manifest::from_yaml_str(
            "name: t\nengine: postgres\nconnections:\n  postgres:\n    type: postgres\n    \
             host: h1\n  other:\n    type: sqlite\n    path: other.sqlite\n\
             steps:\n  - name: s\n    sql: s.sql\n",
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let env = HashMap::new();
        let opts = PreludeOptions {
            mode: crate::connection::PreludeMode::Strict,
            force_read_only: false,
            include_install: false,
            statically_linked: BTreeSet::new(),
            installed_extensions: None,
        };
        let prelude = prelude_for(
            &manifest,
            &Needs::Only(set(&["other"])),
            dir.path(),
            &env,
            &opts,
        )
        .unwrap();
        let names: Vec<&str> = prelude
            .descriptors
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert_eq!(names, vec!["other"]);
    }

    #[test]
    fn duckdb_executed_connection_step_with_dynamic_query_needs_all_connections() {
        let manifest = Manifest::from_yaml_str(
            "name: t\nconnections:\n  up:\n    type: sqlite\n    path: up.sqlite\n  \
             other:\n    type: sqlite\n    path: other.sqlite\n  \
             pg:\n    type: postgres\n    host: pg.internal\n\
             steps:\n  - name: dyn\n    sql: dyn.sql\n    connection: up\n  \
             - name: plain\n    sql: plain.sql\n    connection: up\n  \
             - name: remote\n    sql: remote.sql\n    connection: pg\n",
        )
        .unwrap();
        let catalog = crate::connection::connection_catalog(&manifest);
        let names = all_connection_names(&manifest);
        let defs = Definitions::default();

        // DuckDB-executed connection step calling `query(...)` (including with comments
        // between the function name and `(`) or `query_table(...)` falls back to `Needs::All`.
        let dyn_step = &manifest.top_level_steps()[0];
        for dyn_sql in [
            "SELECT * FROM query('SELECT * FROM ' || 'oth' || 'er.t')",
            "SELECT * FROM query /* dynamic */ ('SELECT * FROM ' || 'oth' || 'er.t')",
            "SELECT * FROM query -- dynamic\n('SELECT * FROM ' || 'oth' || 'er.t')",
            "SELECT * FROM query_table('other.t')",
        ] {
            let dyn_parsed =
                crate::asset::read_step_sql(&manifest, dyn_step, dyn_sql, None, &catalog).unwrap();
            assert_eq!(
                step_needs(
                    &manifest,
                    dyn_step,
                    dyn_sql,
                    Some(&dyn_parsed),
                    &names,
                    &defs
                ),
                Needs::All,
                "{dyn_sql}"
            );
        }

        // Plain DuckDB-executed connection step attaches only its own connection, even
        // when a SQL comment mentions `query(...)` or `query` is a column name at EOF.
        let plain_step = &manifest.top_level_steps()[1];
        for plain_sql in [
            "-- query('other.t')\nSELECT * FROM customers",
            "SELECT query",
            "SELECT query FROM customers",
        ] {
            let plain_parsed =
                crate::asset::read_step_sql(&manifest, plain_step, plain_sql, None, &catalog)
                    .unwrap();
            assert_eq!(
                step_needs(
                    &manifest,
                    plain_step,
                    plain_sql,
                    Some(&plain_parsed),
                    &names,
                    &defs,
                ),
                Needs::Only(set(&["up"])),
                "{plain_sql}"
            );
        }

        // Remote server passthrough attaches only its own connection even if its SQL mentions
        // `query(...)` or another connection's name.
        let remote_step = &manifest.top_level_steps()[2];
        let remote_sql = "SELECT * FROM query('up.t')";
        let remote_parsed =
            crate::asset::read_step_sql(&manifest, remote_step, remote_sql, None, &catalog)
                .unwrap();
        assert_eq!(
            step_needs(
                &manifest,
                remote_step,
                remote_sql,
                Some(&remote_parsed),
                &names,
                &defs,
            ),
            Needs::Only(set(&["pg"]))
        );
    }

    #[test]
    fn quoted_view_names_and_dynamic_views_resolve_correctly() {
        let names = set(&["up", "down"]);
        let mut defs = Definitions::default();
        defs.record_sql(
            "CREATE VIEW \"MyView\" AS -- query('down.t')\nSELECT \"col\", \"query\" FROM up.t;\n\
             CREATE VIEW v_dyn AS SELECT * FROM \"query\"('SELECT 1');\n\
             CREATE VIEW v_block AS SELECT * FROM query /* dyn */ ('SELECT 1');\n\
             CREATE VIEW v_line AS SELECT * FROM query -- dyn\n('SELECT 1');\n",
            &names,
        );
        assert_eq!(
            needed("SELECT * FROM myview;", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        for view in ["v_dyn", "v_block", "v_line"] {
            assert_eq!(
                needed(&format!("SELECT * FROM {view};"), None, &names, &defs),
                Needs::All,
                "{view}"
            );
        }
    }

    #[test]
    fn needs_merge_and_step_sql_ast_refs_are_honoured() {
        let mut a = Needs::Only(set(&["up"]));
        a.merge(Needs::Only(set(&["other"])));
        assert_eq!(a, Needs::Only(set(&["up", "other"])));
        assert!(a.includes("UP"));
        assert!(!a.includes("down"));
        a.merge(Needs::All);
        assert_eq!(a, Needs::All);
        assert!(a.includes("down"));

        let names = set(&["up", "other", "third"]);
        let mut defs = Definitions::default();
        defs.record_sql("CREATE VIEW v_ast AS SELECT * FROM third.t;", &names);

        let mut stmt = SqlAssets::default();
        stmt.inputs.insert("up.orders".to_string());
        stmt.kinds
            .insert("up.orders".to_string(), AssetKind::Remote);
        stmt.inputs.insert("v_ast".to_string());
        stmt.kinds.insert("v_ast".to_string(), AssetKind::Table);
        stmt.through_connections
            .entry("other.sqlite".to_string())
            .or_default()
            .insert("other.customers".to_string());
        let step_sql = StepSql {
            statements: vec![stmt],
            ..Default::default()
        };
        assert_eq!(
            needed("SELECT 1;", Some(&step_sql), &names, &defs),
            Needs::Only(set(&["up", "other", "third"]))
        );
    }

    #[test]
    fn scalar_macros_pivot_views_nontable_ddl_parenthesised_joins_and_ducklake_calls() {
        let names = set(&["up", "lake"]);
        let mut defs = Definitions::default();
        defs.record_sql(
            "CREATE MACRO m1(x) AS (SELECT count(*) FROM up.t);\n\
             CREATE MACRO m2(x) AS m1(x);\n\
             CREATE MACRO m_fn() AS up.remote_fn();\n\
             CREATE MACRO m_tbl() AS TABLE SELECT * FROM up.t;\n\
             CREATE VIEW v_pivot AS PIVOT up.t ON col USING sum(val);\n\
             CREATE VIEW v_sum AS SUMMARIZE up.t;\n\
             CREATE VIEW v_tbl AS TABLE up.t;\n\
             CREATE VIEW v_lake AS SELECT * FROM ducklake_snapshots('lake');\n",
            &names,
        );
        for sql in [
            "SELECT m2(1);",
            "SELECT m_fn();",
            "SELECT * FROM m_tbl();",
            "SELECT * FROM v_pivot;",
            "SELECT * FROM v_sum;",
            "SELECT * FROM v_tbl;",
        ] {
            assert_eq!(
                needed(sql, None, &names, &defs),
                Needs::Only(set(&["up"])),
                "{sql}"
            );
        }
        assert_eq!(
            needed("SELECT * FROM v_lake;", None, &names, &defs),
            Needs::Only(set(&["lake"]))
        );

        // Connection-qualified non-table DDL and `CREATE [UNIQUE] INDEX ... ON <conn>.<table>`.
        for sql in [
            "CREATE SCHEMA IF NOT EXISTS up.analytics;",
            "DROP SCHEMA up.analytics;",
            "CREATE TEMP SEQUENCE up.seq;",
            "CREATE TYPE up.e AS ENUM ('a');",
            "DROP MACRO up.m;",
            "DROP MACRO TABLE IF EXISTS up.m;",
            "CREATE UNIQUE INDEX idx ON up.t USING ART (id);",
            "CREATE INDEX ON up.t USING ART (id);",
            "DROP INDEX up.idx;",
            "COMMENT ON VIEW up.v IS 'note';",
            "COMMENT ON COLUMN up.t.c IS 'note';",
        ] {
            assert_eq!(
                needed(sql, None, &names, &defs),
                Needs::Only(set(&["up"])),
                "{sql}"
            );
        }
        for sql in [
            "CREATE SCHEMA local_s;",
            "CREATE INDEX ON local_t USING ART (id);",
            "CREATE INDEX ON main.local_t USING ART (id);",
            "CREATE INDEX ON up USING ART (id);",
            "COMMENT ON VIEW local_v IS 'note';",
            "SELECT column FROM local_t;",
        ] {
            assert_eq!(needed(sql, None, &names, &defs), Needs::none(), "{sql}");
        }
        // `CREATE VIEW v_desc AS DESC up.t;` exercises `DESC` after `AS`.
        defs.record_sql("CREATE VIEW v_desc AS DESC up.t;", &names);
        assert_eq!(
            needed("SELECT * FROM v_desc;", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        // `CREATE OR REPLACE TABLE v_tbl AS SELECT 1;` is DDL creating `v_tbl`, NOT a read
        // of the existing view `v_tbl`.
        assert_eq!(
            needed(
                "CREATE OR REPLACE TABLE v_tbl AS SELECT 1;",
                None,
                &names,
                &defs
            ),
            Needs::none()
        );

        // Query-position `TABLE` at start, after `AS`, or after `;` is NOT DDL, so `TABLE v_tbl`
        // resolves view `v_tbl` cleanly.
        for sql in [
            "TABLE v_tbl;",
            "CREATE TABLE out AS TABLE v_tbl;",
            "CREATE VIEW v2 AS TABLE v_tbl;",
            "DROP TABLE x; TABLE v_tbl;",
        ] {
            assert_eq!(
                needed(sql, None, &names, &defs),
                Needs::Only(set(&["up"])),
                "{sql}"
            );
        }

        // Unreserved DDL keywords (`index`, `type`, `view`, `schema`, …) used as connection,
        // view, or macro names outside DDL resolve normally.
        let kw_names = set(&["index", "up"]);
        let mut kw_defs = Definitions::default();
        kw_defs.record_sql(
            "CREATE VIEW \"index\" AS SELECT * FROM up.t;\n\
             CREATE VIEW v_idx AS SELECT * FROM index.docs;\n\
             CREATE MACRO type(x) AS (SELECT count(*) FROM up.t);\n",
            &kw_names,
        );
        assert_eq!(
            needed("SELECT * FROM v_idx;", None, &kw_names, &kw_defs),
            Needs::Only(set(&["index"]))
        );
        assert_eq!(
            needed("SELECT type(1);", None, &kw_names, &kw_defs),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed(
                "SELECT * FROM a JOIN b ON type(1) = 1;",
                None,
                &kw_names,
                &kw_defs
            ),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("SELECT * FROM index;", None, &kw_names, &kw_defs),
            Needs::Only(set(&["up"]))
        );

        // Comma-join after `ON` and parenthesised joins preserve relation scanning;
        // `WITH` subqueries clear relation expectation.
        for sql in [
            "SELECT * FROM a JOIN b ON a.id = b.id, up.t;",
            "SELECT * FROM (up.t JOIN b USING (id));",
        ] {
            assert_eq!(
                needed(sql, None, &names, &defs),
                Needs::Only(set(&["up"])),
                "{sql}"
            );
        }
        assert_eq!(
            needed(
                "SELECT * FROM (WITH c AS (SELECT 1) SELECT * FROM c);",
                None,
                &names,
                &defs
            ),
            Needs::none()
        );
    }

    #[test]
    fn cte_shadowing_catalog_metadata_alter_rename_external_scope_and_quoted_keywords() {
        let names = set(&["up", "other"]);
        let mut defs = Definitions::default();
        defs.record_sql(
            "CREATE VIEW v AS SELECT * FROM up.t;\n\
             CREATE VIEW \"table\" AS SELECT * FROM up.t;\n\
             CREATE VIEW \"if\" AS SELECT * FROM other.t;\n\
             CREATE VIEW customers AS SELECT * FROM other.t;\n",
            &names,
        );

        // 1) CTE shadowing persistent view `v`: local CTE (plain, RECURSIVE, column-list,
        // NOT MATERIALIZED, comma-separated) does not attach `up`, while malformed WITH,
        // explicit `main.v`, or a CTE body reading `up.t` still attaches `up`.
        assert_eq!(
            needed(
                "WITH v AS (SELECT 1 AS id) INSERT INTO audit SELECT id FROM v;",
                None,
                &names,
                &defs
            ),
            Needs::none()
        );
        assert_eq!(
            needed(
                "WITH RECURSIVE a AS (SELECT 1), v (id) AS NOT MATERIALIZED (SELECT 2 UNION ALL SELECT id FROM v) SELECT * FROM v;",
                None,
                &names,
                &defs
            ),
            Needs::none()
        );
        // Non-recursive CTE does NOT shadow persistent views inside its own body or earlier CTEs.
        assert_eq!(
            needed(
                "WITH v AS (SELECT * FROM v WHERE id > 0) SELECT * FROM v;",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["up"]))
        );
        defs.record_sql(
            "CREATE VIEW v_filtered AS WITH v AS (SELECT * FROM v WHERE id > 0) SELECT * FROM v;",
            &names,
        );
        assert_eq!(
            needed("SELECT * FROM v_filtered;", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed(
                "WITH a AS (SELECT * FROM v), v AS (SELECT 1) SELECT * FROM a;",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("WITH v AS broken SELECT * FROM v;", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed(
                "WITH v AS (SELECT 1 AS id) SELECT * FROM main.v;",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed(
                "WITH x AS (SELECT * FROM v) SELECT * FROM x;",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["up"]))
        );
        // A CTE ends at `;`, so a following statement still resolves persistent view `v`.
        assert_eq!(
            needed(
                "WITH v AS (SELECT 1 AS id) SELECT * FROM v; SELECT * FROM v;",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["up"]))
        );
        // Nested CTE pops when subquery closes so outer `FROM v` still resolves `v`.
        assert_eq!(
            needed(
                "SELECT * FROM (WITH v AS (SELECT 1) SELECT * FROM v) sub JOIN v ON true;",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["up"]))
        );

        // 2) `UNION DISTINCT FROM` vs `IS [NOT] DISTINCT FROM`.
        assert_eq!(
            needed(
                "SELECT a IS NOT DISTINCT FROM up.x FROM local_t AS up;",
                None,
                &names,
                &defs
            ),
            Needs::none()
        );
        assert_eq!(
            needed(
                "SELECT * FROM local_t UNION DISTINCT FROM up.t;",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["up"]))
        );

        // 3) Catalogue metadata queries (`duckdb_tables`, `information_schema`, `SHOW`).
        assert_eq!(
            needed(
                "CREATE OR REPLACE TABLE found AS \
                 SELECT database_name, table_name FROM duckdb_tables() \
                 WHERE database_name = 'up' AND table_name = 't' ORDER BY table_name;",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed(
                "SELECT count(*) FROM duckdb_tables() WHERE 'up' = database_name;",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed(
                "SELECT count(*) FROM duckdb_tables() WHERE database_name = 'main';",
                None,
                &names,
                &defs
            ),
            Needs::none()
        );
        assert_eq!(
            needed(
                "SELECT * FROM (SELECT * FROM duckdb_tables() WHERE database_name = 'up') sub WHERE a = 1 OR b = 2;",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed(
                "SELECT * FROM duckdb_tables() JOIN (SELECT 1 WHERE x = 1) j ON true \
                 WHERE (schema_name = 'main' OR schema_name = 'public') AND database_name = 'up';",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed(
                "SELECT * FROM duckdb_tables() WHERE database_name = 'up' \
                 UNION ALL SELECT * FROM local_t WHERE a = 1 OR b = 2;",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed(
                "SELECT * FROM duckdb_tables() \
                 UNION ALL SELECT * FROM local_t WHERE database_name = 'up';",
                None,
                &names,
                &defs
            ),
            Needs::All
        );
        assert_eq!(
            needed("SELECT count(*) FROM duckdb_tables();", None, &names, &defs),
            Needs::All
        );
        assert_eq!(
            needed(
                "SELECT * FROM duckdb_tables() WHERE NOT (database_name = 'main');",
                None,
                &names,
                &defs
            ),
            Needs::All
        );
        assert_eq!(
            needed(
                "SELECT * FROM duckdb_tables() WHERE (database_name = 'main') IS FALSE;",
                None,
                &names,
                &defs
            ),
            Needs::All
        );
        assert_eq!(
            needed(
                "SELECT database_name = 'main' FROM duckdb_tables();",
                None,
                &names,
                &defs
            ),
            Needs::All
        );
        assert_eq!(
            needed(
                "SELECT * FROM duckdb_tables() WHERE database_name = 'up' \
                 UNION ALL SELECT * FROM duckdb_tables();",
                None,
                &names,
                &defs
            ),
            Needs::All
        );
        assert_eq!(
            needed(
                "SELECT count(*) FROM duckdb_tables() WHERE database_name = 'up' OR schema_name = 'main';",
                None,
                &names,
                &defs
            ),
            Needs::All
        );
        assert_eq!(
            needed(
                "SELECT count(*) FROM duckdb_tables() WHERE database_name = 'up' AND database_name = 'other';",
                None,
                &names,
                &defs
            ),
            Needs::All
        );
        assert_eq!(
            needed(
                "SELECT count(*) FROM duckdb_tables() WHERE database_name LIKE 'u%';",
                None,
                &names,
                &defs
            ),
            Needs::All
        );
        assert_eq!(
            needed(
                "SELECT * FROM (SELECT * FROM duckdb_tables()) sub WHERE database_name = 'up';",
                None,
                &names,
                &defs
            ),
            Needs::All
        );
        assert_eq!(
            needed(
                "SELECT * FROM information_schema.tables WHERE table_catalog = 'up';",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed(
                "SELECT * FROM information_schema.tables;",
                None,
                &names,
                &defs
            ),
            Needs::All
        );
        assert_eq!(needed("SHOW ALL TABLES;", None, &names, &defs), Needs::All);
        assert_eq!(needed("SHOW DATABASES;", None, &names, &defs), Needs::All);
        assert_eq!(
            needed(
                "CREATE TABLE t AS SHOW TABLES FROM up;",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("CREATE TABLE t AS SHOW DATABASES;", None, &names, &defs),
            Needs::All
        );
        assert_eq!(
            needed("CREATE VIEW sv AS SHOW ALL TABLES;", None, &names, &defs),
            Needs::All
        );
        assert_eq!(
            needed("SHOW up.orders;", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("SELECT 1; SHOW up.orders;", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed(
                "SELECT 1; CREATE TABLE t AS SHOW up.orders;",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("SELECT * FROM (SHOW up.orders);", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("SELECT show v FROM local_t;", None, &names, &defs),
            Needs::none()
        );

        // 4) Quoted keyword view names (`"table"`, `"if"`).
        assert_eq!(
            needed("SELECT * FROM \"table\";", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("SELECT * FROM \"if\";", None, &names, &defs),
            Needs::Only(set(&["other"]))
        );
        defs.record_sql("DROP VIEW \"if\";", &names);
        assert_eq!(
            needed("SELECT * FROM \"if\";", None, &names, &defs),
            Needs::none()
        );

        // 5) `ALTER VIEW v RENAME TO w` moves the definition from `v` to `w`, and
        // `PERSISTENT` DDL modifiers are tracked cleanly.
        defs.record_sql("ALTER VIEW v RENAME TO w;", &names);
        assert_eq!(
            needed("SELECT * FROM v;", None, &names, &defs),
            Needs::none()
        );
        assert_eq!(
            needed("SELECT * FROM w;", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        defs.record_sql(
            "CREATE OR REPLACE PERSISTENT VIEW pv AS SELECT * FROM up.t;",
            &names,
        );
        assert_eq!(
            needed("SELECT * FROM pv;", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        defs.record_sql("DROP PERSISTENT VIEW pv;", &names);
        assert_eq!(
            needed("SELECT * FROM pv;", None, &names, &defs),
            Needs::none()
        );

        // 6) DuckDB-executed `connection: up` step resolves bare `customers` in `up`, NOT
        // the Protocol database's stored `customers` view over `other`.
        let manifest = Manifest::from_yaml_str(
            "name: t\nconnections:\n  up:\n    type: sqlite\n    path: up.sqlite\n  \
             other:\n    type: postgres\n    host: pg.internal\n\
             steps:\n  - name: s\n    sql: s.sql\n    connection: up\n",
        )
        .unwrap();
        let catalog = crate::connection::connection_catalog(&manifest);
        let step = &manifest.top_level_steps()[0];
        let sql = "SELECT * FROM customers";
        let parsed = crate::asset::read_step_sql(&manifest, step, sql, None, &catalog).unwrap();
        assert_eq!(
            step_needs(&manifest, step, sql, Some(&parsed), &names, &defs),
            Needs::Only(set(&["up"]))
        );
    }

    #[test]
    fn mssql_scan_in_view_and_scalar_mssql_exec_need_their_connection() {
        let names = set(&["app_db", "other"]);
        let mut defs = Definitions::default();
        assert_eq!(
            needed(
                "SELECT mssql_exec('app_db', 'SELECT 1');",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["app_db"]))
        );
        defs.record_sql(
            "CREATE VIEW remote_orders AS SELECT * FROM mssql_scan('app_db', 'SELECT 1');",
            &names,
        );
        assert_eq!(
            needed("SELECT * FROM remote_orders;", None, &names, &defs),
            Needs::Only(set(&["app_db"]))
        );
    }

    #[test]
    fn databricks_functions_need_their_connection() {
        let names = set(&["dbx", "other"]);
        for sql in [
            "SELECT * FROM databricks_query('dbx', 'SELECT 1');",
            "CALL databricks_execute('dbx', 'DROP TABLE t');",
        ] {
            assert_eq!(
                needed(sql, None, &names, &Definitions::default()),
                Needs::Only(set(&["dbx"])),
                "{sql}"
            );
        }
    }

    #[test]
    fn item_created_views_tracks_creates_drops_renames_and_shadowing() {
        let no_conns = BTreeSet::new();
        let no_defs = Definitions::default();
        let no_cat = crate::connection::ConnectionCatalog::default();
        let no_session = SessionCatalog::default();
        let parse = |sql: &str| {
            item_created_views(
                sql,
                &no_conns,
                &no_defs,
                &no_cat,
                &no_session,
                false,
                true,
                false,
            )
            .views
        };

        let sql = "\
            CREATE TEMP VIEW tmp_v AS SELECT 1;
            CREATE TEMPORARY VIEW tmp_v2 AS SELECT 1;
            CREATE VIEW main.outside_v AS SELECT 1;
            CREATE VIEW __arc_scratch AS SELECT 1;
            CREATE TABLE base_t AS SELECT 1 AS x;
            CREATE VIEW IF NOT EXISTS base_t AS SELECT 2 AS x;
            CREATE PERSISTENT VIEW Keep_Case AS SELECT 1 AS x;
            CREATE VIEW IF NOT EXISTS Keep_Case AS SELECT 2 AS x;
            CREATE OR REPLACE VIEW _arcform_item.\"My\"\"View\" AS SELECT 1 AS x;
            CREATE VIEW dropped_v AS SELECT 1 AS x;
            DROP PERSISTENT VIEW IF EXISTS dropped_v;
            CREATE VIEW old_v AS SELECT 1 AS x;
            ALTER VIEW IF EXISTS old_v RENAME TO Renamed_V;
            CREATE VIEW to_scratch AS SELECT 1 AS x;
            ALTER VIEW to_scratch RENAME TO __arc_hidden;
            CREATE VIEW IF NOT EXISTS fresh_ine AS SELECT 1 AS x;
            CREATE TABLE IF NOT EXISTS fresh_ine AS SELECT 1 AS x;
            DROP TABLE IF EXISTS base_t;
            CREATE VIEW IF NOT EXISTS base_t AS SELECT 3 AS x;
        ";
        assert_eq!(
            parse(sql),
            vec![
                ItemCreatedView {
                    name: "Keep_Case".to_string(),
                    if_not_exists: false,
                    needs_session_materialization: false,
                },
                ItemCreatedView {
                    name: "My\"View".to_string(),
                    if_not_exists: false,
                    needs_session_materialization: false,
                },
                ItemCreatedView {
                    name: "Renamed_V".to_string(),
                    if_not_exists: false,
                    needs_session_materialization: false,
                },
                ItemCreatedView {
                    name: "fresh_ine".to_string(),
                    if_not_exists: true,
                    needs_session_materialization: false,
                },
                // `DROP TABLE IF EXISTS base_t` ran earlier in the same step, so the
                // subsequent `CREATE VIEW IF NOT EXISTS base_t` unconditionally creates a
                // new view regardless of whether `base_t` existed before the step.
                ItemCreatedView {
                    name: "base_t".to_string(),
                    if_not_exists: false,
                    needs_session_materialization: false,
                },
            ]
        );
        // Replacing an `IF NOT EXISTS` view unconditionally clears `if_not_exists`.
        assert_eq!(
            parse(
                "CREATE VIEW IF NOT EXISTS v AS SELECT 1;\nCREATE OR REPLACE VIEW V AS SELECT 2;"
            ),
            vec![ItemCreatedView {
                name: "V".to_string(),
                if_not_exists: false,
                needs_session_materialization: false,
            }]
        );
        // Malformed / non-view statements are ignored without creating spurious entries,
        // and `CREATE TABLE IF NOT EXISTS` over an existing view does not shadow it.
        assert_eq!(
            parse(
                "CREATE OR OTHER VIEW bad1 AS SELECT 1;\n\
                 CREATE MACRO m(x) AS x;\n\
                 CREATE VIEW IF bad2 AS SELECT 1;\n\
                 CREATE VIEW IF NOT bad3 AS SELECT 1;\n\
                 DROP MACRO m;\n\
                 DROP VIEW IF bad4;\n\
                 ALTER TABLE t RENAME TO t2;\n\
                 ALTER VIEW IF bad5 RENAME TO x;\n\
                 ALTER VIEW v SET COMMENT 'x';\n\
                 ALTER VIEW v RENAME bad6;\n\
                 CREATE VIEW keep_me AS SELECT 1;\n\
                 CREATE TABLE IF NOT EXISTS keep_me AS SELECT 2;\n\
                 DROP VIEW keep_me;\n\
                 CREATE VIEW IF NOT EXISTS keep_me AS SELECT 3;"
            ),
            vec![ItemCreatedView {
                name: "keep_me".to_string(),
                if_not_exists: false,
                needs_session_materialization: false,
            }]
        );
    }

    #[test]
    fn item_created_views_classifies_session_dependency_per_view() {
        let conns = set(&["ext"]);
        let defs = Definitions::default();
        let cat = crate::connection::ConnectionCatalog::default();
        let no_session = SessionCatalog::default();

        // A step that loads `raw` from a CSV and creates both a CSV view and a pure local
        // view over `raw` marks only the CSV view as needing session materialisation.
        let mixed = item_created_views(
            "CREATE OR REPLACE TABLE raw AS SELECT * FROM read_csv('data/a.csv');\n\
             CREATE OR REPLACE VIEW csv_v AS SELECT * FROM read_csv('data/a.csv');\n\
             CREATE OR REPLACE VIEW local_v AS SELECT sum(x) FROM raw;\n\
             CREATE OR REPLACE VIEW main_v AS SELECT * FROM main.other;\n\
             CREATE OR REPLACE VIEW item_v AS SELECT * FROM _arcform_item.raw;",
            &conns,
            &defs,
            &cat,
            &no_session,
            false,
            true,
            false,
        )
        .views;
        assert_eq!(
            mixed,
            vec![
                ItemCreatedView {
                    name: "csv_v".to_string(),
                    if_not_exists: false,
                    needs_session_materialization: true,
                },
                ItemCreatedView {
                    name: "local_v".to_string(),
                    if_not_exists: false,
                    needs_session_materialization: false,
                },
                ItemCreatedView {
                    name: "main_v".to_string(),
                    if_not_exists: false,
                    needs_session_materialization: false,
                },
                ItemCreatedView {
                    name: "item_v".to_string(),
                    if_not_exists: false,
                    needs_session_materialization: false,
                },
            ]
        );

        // When `classify_session` is false, views are still extracted in order with
        // `needs_session_materialization: true` without invoking SQL re-parsing.
        let fast = item_created_views(
            "CREATE TEMP TABLE tmp_t AS SELECT 1;\n\
             CREATE MACRO pure_m(x) AS x + 1;\n\
             CREATE VIEW __arc_dangling AS SELECT * FROM raw;\n\
             CREATE VIEW fast_v AS SELECT sum(x) FROM raw;",
            &conns,
            &defs,
            &cat,
            &no_session,
            false,
            false,
            false,
        );
        assert_eq!(
            fast.views,
            vec![ItemCreatedView {
                name: "fast_v".to_string(),
                if_not_exists: false,
                needs_session_materialization: true,
            }]
        );

        // Per-view triggers: declared connection, in-file ATTACH schema, temp table/macro,
        // persistent macros (session-dependent vs pure, transitive, replaced, and dropped),
        // `SET VARIABLE` + `getvariable`, `getenv`, `current_setting`, and dynamic `query()`.
        let per_view_analysis = item_created_views(
            "ATTACH 'ext.duckdb' AS inline_ext;\n\
             SET VARIABLE factor = 10;\n\
             SET LOCAL VARIABLE local_f = 2;\n\
             CREATE TEMP SEQUENCE seq_ignored;\n\
             CREATE TEMP TABLE IF bad_tmp AS SELECT 1;\n\
             CREATE TEMP TABLE temp.q_tmp AS SELECT 1 AS x;\n\
             CREATE TEMP TABLE IF NOT EXISTS tmp_t AS SELECT 1 AS x;\n\
             CREATE TEMPORARY MACRO TABLE tmp_m(a) AS TABLE SELECT a;\n\
             CREATE MACRO pure_double(x) AS x * 2;\n\
             CREATE MACRO scaled(x) AS x * getvariable('factor');\n\
             CREATE MACRO wrapped_scaled(x) AS scaled(x) + 1;\n\
             CREATE MACRO TABLE ext_prices() AS TABLE SELECT * FROM ext.t;\n\
             CREATE MACRO TABLE file_macro() AS TABLE SELECT * FROM read_csv('a.csv');\n\
             CREATE MACRO TABLE bare_file_macro() AS TABLE SELECT * FROM 'a.csv';\n\
             CREATE MACRO TABLE comma_file_macro() AS TABLE SELECT * FROM raw, 'a.csv';\n\
             CREATE MACRO status_distinct(a, b) AS if(a IS DISTINCT FROM b, 'changed', 'same');\n\
             CREATE MACRO status_not_distinct(a, b) AS if(a IS NOT DISTINCT FROM b, 'same', 'changed');\n\
             CREATE MACRO trim_expr(s) AS trim(' ' FROM s, 'x');\n\
             CREATE MACRO replaced_m(x) AS x * getvariable('factor');\n\
             CREATE OR REPLACE MACRO replaced_m(x) AS x + 1;\n\
             CREATE MACRO dropped_m(x) AS getenv('X');\n\
             DROP MACRO TABLE IF EXISTS dropped_m;\n\
             CREATE VIEW v_conn AS SELECT * FROM ext.t;\n\
             CREATE VIEW v_attach AS SELECT * FROM inline_ext.t;\n\
             CREATE VIEW v_temp_qual AS SELECT * FROM temp.other;\n\
             CREATE VIEW v_temp_q AS SELECT * FROM q_tmp;\n\
             CREATE VIEW v_temp_t AS SELECT * FROM tmp_t;\n\
             CREATE VIEW v_temp_m AS SELECT * FROM tmp_m(1);\n\
             CREATE VIEW v_macro_var AS SELECT scaled(x) FROM raw;\n\
             CREATE VIEW v_macro_chain AS SELECT wrapped_scaled(x) FROM raw;\n\
             CREATE VIEW v_macro_ext AS SELECT * FROM ext_prices();\n\
             CREATE VIEW v_macro_file AS SELECT * FROM file_macro();\n\
             CREATE VIEW v_macro_bare_file AS SELECT * FROM bare_file_macro();\n\
             CREATE VIEW v_macro_comma_file AS SELECT * FROM comma_file_macro();\n\
             CREATE VIEW v_var AS SELECT getvariable('factor') AS f;\n\
             CREATE VIEW v_env AS SELECT getenv('ARC_ITEM_K') AS k;\n\
             CREATE VIEW v_cfg AS SELECT current_setting('threads') AS t;\n\
             CREATE VIEW v_dyn AS SELECT * FROM query('SELECT 1');\n\
             CREATE VIEW v_pure_macro AS SELECT pure_double(x) FROM raw;\n\
             CREATE VIEW v_distinct_macro AS SELECT status_distinct(x, y) FROM raw;\n\
             CREATE VIEW v_not_distinct_macro AS SELECT status_not_distinct(x, y) FROM raw;\n\
             CREATE VIEW v_trim_macro AS SELECT trim_expr(x) FROM raw;\n\
             CREATE VIEW v_replaced_macro AS SELECT replaced_m(x) FROM raw;\n\
             CREATE VIEW v_dropped_macro AS SELECT dropped_m(x) FROM raw;\n\
             CREATE VIEW v_same_name_table AS SELECT count(*) AS scaled FROM ext_prices;\n\
             CREATE VIEW v_plain AS SELECT sum(x) FROM raw;",
            &conns,
            &defs,
            &cat,
            &no_session,
            false,
            true,
            false,
        );
        let plain_names = [
            "v_plain",
            "v_pure_macro",
            "v_distinct_macro",
            "v_not_distinct_macro",
            "v_trim_macro",
            "v_replaced_macro",
            "v_dropped_macro",
            "v_same_name_table",
        ];
        for v in &per_view_analysis.views {
            let expected = !plain_names.contains(&v.name.as_str());
            assert_eq!(
                v.needs_session_materialization, expected,
                "unexpected classification for {}",
                v.name
            );
        }
        // Session macros survive in `session.macros` for a later step of the same item.
        let item_m = |n: &str| ("_arcform_item".to_string(), n.to_string());
        assert!(per_view_analysis.session.macros.contains(&item_m("scaled")));
        assert!(
            per_view_analysis
                .session
                .macros
                .contains(&item_m("ext_prices"))
        );
        assert!(
            !per_view_analysis
                .session
                .macros
                .contains(&item_m("pure_double"))
        );
        assert!(
            !per_view_analysis
                .session
                .macros
                .contains(&item_m("replaced_m"))
        );
        assert!(
            !per_view_analysis
                .session
                .macros
                .contains(&item_m("dropped_m"))
        );
        let next_step = item_created_views(
            "CREATE VIEW from_prior_macro AS SELECT scaled(x) FROM raw;",
            &conns,
            &defs,
            &cat,
            &per_view_analysis.session,
            false,
            true,
            false,
        );
        assert!(next_step.views[0].needs_session_materialization);

        // `DROP VIEW v; CREATE VIEW IF NOT EXISTS v` clears `if_not_exists` so a dropped
        // pre-step relation is still materialised on its replacement.
        let dropped_then_ine = item_created_views(
            "DROP VIEW IF EXISTS v;\nCREATE VIEW IF NOT EXISTS v AS SELECT getenv('ARC_ITEM_K');",
            &conns,
            &defs,
            &cat,
            &no_session,
            false,
            true,
            false,
        );
        assert_eq!(
            dropped_then_ine.views,
            vec![ItemCreatedView {
                name: "v".to_string(),
                if_not_exists: false,
                needs_session_materialization: true,
            }]
        );

        // Step-wide session DDL (`LOAD`, `INSTALL`, `USE`, `PRAGMA`, non-variable `SET`,
        // `CREATE SECRET`, bare `ATTACH`, dot commands, or `has_step_extensions`) forces
        // materialisation on subsequent views.
        for prefix in [
            ".mode csv\n",
            "INSTALL json;\n",
            "LOAD json;\n",
            "USE main;\n",
            "PRAGMA threads=1;\n",
            "SET TimeZone = 'UTC';\n",
            "CREATE SECRET s (TYPE S3);\n",
            "ATTACH 'ext.duckdb';\n",
        ] {
            let sql = format!("{prefix}CREATE VIEW v AS SELECT * FROM raw;");
            let views =
                item_created_views(&sql, &conns, &defs, &cat, &no_session, false, true, false)
                    .views;
            assert_eq!(views.len(), 1, "{prefix}");
            assert!(
                views[0].needs_session_materialization,
                "expected step-wide session flag for {prefix}"
            );
        }
        let ext_step = item_created_views(
            "CREATE MACRO ext_m(x) AS x; CREATE VIEW v AS SELECT ext_m(x) FROM raw;",
            &conns,
            &defs,
            &cat,
            &no_session,
            true,
            true,
            false,
        );
        assert!(ext_step.views[0].needs_session_materialization);
        assert!(
            ext_step
                .session
                .macros
                .contains(&("_arcform_item".to_string(), "ext_m".to_string()))
        );
    }

    #[test]
    fn database_session_objects_loads_and_resolves_persistent_main_macros_and_views() {
        let dir = tempfile::tempdir().unwrap();
        let no_conns = BTreeSet::new();
        let no_defs = Definitions::default();
        let no_cat = crate::connection::ConnectionCatalog::default();

        // Missing DB yields an empty catalog; corrupt DB fails closed.
        let absent = dir.path().join("absent.duckdb");
        let empty = database_session_objects(&absent, "items", &no_conns, &no_defs).unwrap();
        assert!(empty.macros.is_empty() && empty.views.is_empty());
        let corrupt = dir.path().join("corrupt.duckdb");
        std::fs::write(&corrupt, b"not a duckdb database").unwrap();
        assert!(database_session_objects(&corrupt, "items", &no_conns, &no_defs).is_err());

        // Real DB with pure, session-dependent, chained, bare-file, quoted-table, and
        // same-name cross-schema macros and views.
        let csv_path = dir.path().join("prices.csv");
        std::fs::write(&csv_path, "price\n10\n").unwrap();
        let csv_sql = csv_path.to_string_lossy().replace('\'', "''");
        let db = dir.path().join("p.duckdb");
        let conn = duckdb::Connection::open(&db).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE \"MyTable\" AS SELECT 1 AS x, 2 AS \"a.csv\", 3 AS main_env_v;
             CREATE TABLE \"local.csv\" AS SELECT 2 AS x;
             CREATE MACRO pure_double(x) AS x * 2;
             CREATE MACRO calc(x) AS x + 1;
             CREATE MACRO scaled(x) AS x * getvariable('factor');
             CREATE MACRO wrapped_scaled(x) AS scaled(x) + 1;
             CREATE MACRO bare_file() AS TABLE SELECT * FROM '{csv_sql}';
             CREATE MACRO comma_file() AS TABLE SELECT * FROM \"MyTable\", '{csv_sql}';
             CREATE MACRO bracket_file() AS TABLE SELECT * FROM ('{csv_sql}' JOIN \"MyTable\" ON true);
             CREATE MACRO subq_comma_file() AS TABLE SELECT * FROM (SELECT * FROM \"MyTable\") sub, '{csv_sql}';
             CREATE MACRO dyn_macro() AS TABLE SELECT * FROM query('SELECT 1');
             CREATE MACRO quoted_table() AS TABLE SELECT \"a.csv\" FROM \"MyTable\";
             CREATE MACRO catalog_csv_table() AS TABLE SELECT * FROM \"local.csv\";
             CREATE SCHEMA staging;
             CREATE MACRO staging.calc(x) AS x * getvariable('factor');
             CREATE TABLE main.prices AS SELECT 10 AS price;
             CREATE VIEW staging.prices AS SELECT * FROM read_csv('{csv_sql}', header=true);
             CREATE VIEW staging.summary AS SELECT sum(price) AS total FROM prices;
             CREATE MACRO staging.m_prices() AS TABLE SELECT price FROM prices;
             CREATE VIEW staging.summary_via_macro AS SELECT sum(price) AS total FROM staging.m_prices();
             CREATE TABLE staging.main_env_v AS SELECT 1 AS x;
             CREATE VIEW staging.pure_shadow AS SELECT x FROM main_env_v;
             CREATE VIEW main_env_v AS SELECT current_setting('threads') AS cur_threads;
             CREATE MACRO staging.m_reads_main_env() AS TABLE SELECT * FROM main_env_v;
             CREATE VIEW main_chained_v AS SELECT * FROM main_env_v;
             CREATE VIEW main_csv_v AS SELECT * FROM read_csv('{csv_sql}', header=true);
             CREATE VIEW main_pure_v AS SELECT x FROM \"MyTable\";"
        ))
        .unwrap();
        drop(conn);

        let found = database_session_objects(&db, "items", &no_conns, &no_defs).unwrap();
        let m_in = |s: &str, n: &str| (s.to_string(), n.to_string());
        assert!(found.macros.contains(&m_in("main", "scaled")));
        assert!(found.macros.contains(&m_in("main", "wrapped_scaled")));
        assert!(found.macros.contains(&m_in("main", "bare_file")));
        assert!(found.macros.contains(&m_in("main", "comma_file")));
        assert!(found.macros.contains(&m_in("main", "bracket_file")));
        assert!(found.macros.contains(&m_in("main", "subq_comma_file")));
        assert!(found.macros.contains(&m_in("main", "dyn_macro")));
        assert!(found.macros.contains(&m_in("staging", "m_reads_main_env")));
        assert!(found.macros.contains(&m_in("staging", "calc")));
        assert!(!found.macros.contains(&m_in("main", "calc")));
        assert!(!found.macros.contains(&m_in("staging", "m_prices")));
        assert!(!found.macros.contains(&m_in("main", "pure_double")));
        assert!(!found.macros.contains(&m_in("main", "quoted_table")));
        assert!(!found.macros.contains(&m_in("main", "catalog_csv_table")));
        assert!(found.views.contains(&m_in("main", "main_env_v")));
        assert!(found.views.contains(&m_in("main", "main_chained_v")));
        assert!(found.views.contains(&m_in("main", "main_csv_v")));
        assert!(found.views.contains(&m_in("staging", "prices")));
        assert!(found.views.contains(&m_in("staging", "summary")));
        assert!(found.views.contains(&m_in("staging", "summary_via_macro")));
        assert!(!found.views.contains(&m_in("staging", "pure_shadow")));
        assert!(!found.views.contains(&m_in("main", "main_pure_v")));

        // Calling pure `main.calc` (bare) stays live even when `staging.calc` is
        // session-dependent, while calling `staging.calc` materialises.
        let list_views = item_created_views(
            "CREATE VIEW v_reads_env AS SELECT * FROM main_env_v;\n\
             CREATE VIEW v_reads_qual_env AS SELECT * FROM main.main_chained_v;\n\
             CREATE VIEW v_reads_staging_csv AS SELECT * FROM staging.prices;\n\
             CREATE VIEW v_reads_staging_summary AS SELECT * FROM staging.summary;\n\
             CREATE VIEW v_reads_staging_summary_macro AS SELECT * FROM staging.summary_via_macro;\n\
             CREATE VIEW v_reads_staging_macro AS SELECT * FROM staging.m_reads_main_env();\n\
             CREATE VIEW v_reads_staging_calc AS SELECT staging.calc(x) FROM \"MyTable\";\n\
             CREATE VIEW v_reads_main_calc AS SELECT calc(x) FROM \"MyTable\";\n\
             CREATE VIEW v_reads_staging_m_prices AS SELECT * FROM staging.m_prices();\n\
             CREATE VIEW v_reads_staging_pure AS SELECT * FROM staging.pure_shadow;\n\
             CREATE VIEW v_reads_main_prices AS SELECT * FROM prices;\n\
             CREATE VIEW v_col_same_name AS SELECT main_env_v FROM \"MyTable\";\n\
             CREATE VIEW v_reads_pure AS SELECT * FROM main_pure_v;",
            &no_conns,
            &no_defs,
            &no_cat,
            &found,
            false,
            true,
            false,
        )
        .views;
        assert_eq!(
            list_views
                .iter()
                .map(|v| (v.name.as_str(), v.needs_session_materialization))
                .collect::<Vec<_>>(),
            vec![
                ("v_reads_env", true),
                ("v_reads_qual_env", true),
                ("v_reads_staging_csv", true),
                ("v_reads_staging_summary", true),
                ("v_reads_staging_summary_macro", true),
                ("v_reads_staging_macro", true),
                ("v_reads_staging_calc", true),
                ("v_reads_main_calc", false),
                ("v_reads_staging_m_prices", false),
                ("v_reads_staging_pure", false),
                ("v_reads_main_prices", false),
                ("v_col_same_name", false),
                ("v_reads_pure", false),
            ]
        );
        // Multi-target `DROP VIEW v1, v2`, `DROP TABLE __arc_tmp, b`, and `DROP TABLE a, b`
        // followed by `CREATE VIEW IF NOT EXISTS b` all track every target in the drop list.
        let multi_drop_views = item_created_views(
            "CREATE VIEW v1 AS SELECT 1 AS x;\n\
             CREATE VIEW v2 AS SELECT 2 AS x;\n\
             DROP VIEW v1, v2;\n\
             CREATE VIEW v3 AS SELECT 3 AS x;\n\
             DROP VIEW __arc_tmp, v3 CASCADE;\n\
             DROP TABLE a, b;\n\
             CREATE VIEW IF NOT EXISTS b AS SELECT getenv('ARC_ITEM_TICKER') AS k;",
            &no_conns,
            &no_defs,
            &no_cat,
            &found,
            false,
            true,
            false,
        );
        assert_eq!(multi_drop_views.views.len(), 1);
        assert_eq!(multi_drop_views.views[0].name, "b");
        assert!(!multi_drop_views.views[0].if_not_exists);
        assert!(multi_drop_views.views[0].needs_session_materialization);

        // Scratch (`__arc_*`) views renamed to non-scratch names keep their session
        // classification, pure views remaining under `__arc_*` (in any case) are filtered
        // out even when `retain_session_scratch` is true (and even when `classify_session`
        // is false), session-dependent views remaining under `__arc_*` are retained only
        // when `retain_session_scratch` is true, non-scratch views reading an unretained
        // session-dependent `__arc_*` view are tainted while callers of materialised views
        // stay live, and session-dependent `__arc_*` macros taint views that call them.
        let scratch_sql = "CREATE VIEW __arc_tmp AS SELECT getenv('ARC_ITEM_K') AS k;\n\
             ALTER VIEW __arc_tmp RENAME TO out_v;\n\
             CREATE VIEW caller_of_out AS SELECT k FROM out_v;\n\
             CREATE VIEW __arc_sess AS SELECT getenv('ARC_ITEM_K') AS k;\n\
             CREATE VIEW caller_of_sess AS SELECT k FROM __arc_sess;\n\
             CREATE VIEW __arc_pure AS SELECT 1 AS x;\n\
             CREATE VIEW caller_of_pure AS SELECT x FROM __arc_pure;\n\
             CREATE VIEW IF NOT EXISTS __arc_ine_sess AS SELECT getenv('ARC_ITEM_K') AS k;\n\
             CREATE VIEW caller_of_ine_sess AS SELECT k FROM __arc_ine_sess;\n\
             CREATE VIEW IF NOT EXISTS ine_pure AS SELECT 1 AS x;\n\
             CREATE VIEW caller_of_ine_pure AS SELECT x FROM ine_pure;\n\
             CREATE VIEW v_swap AS SELECT getenv('ARC_ITEM_K') AS k;\n\
             ALTER VIEW v_swap RENAME TO __ARC_HOLD;\n\
             CREATE VIEW caller_of_hold AS SELECT k FROM __arc_hold;\n\
             ALTER VIEW __arc_hold RENAME TO swapped_out;\n\
             CREATE VIEW v_hide AS SELECT 1 AS x;\n\
             ALTER VIEW v_hide RENAME TO __ARC_HIDDEN;\n\
             CREATE VIEW caller_of_hidden AS SELECT x FROM __arc_hidden;\n\
             CREATE VIEW __arc_drop AS SELECT 1 AS x;\n\
             DROP VIEW __arc_drop;\n\
             ALTER VIEW __arc_drop RENAME TO never_kept;\n\
             CREATE MACRO __arc_m(x) AS x * getvariable('factor');\n\
             CREATE VIEW macro_v AS SELECT __arc_m(x) FROM raw;";
        let scratch_retain = item_created_views(
            scratch_sql,
            &no_conns,
            &no_defs,
            &no_cat,
            &found,
            false,
            true,
            true,
        );
        assert_eq!(
            scratch_retain
                .views
                .iter()
                .map(|v| (v.name.as_str(), v.needs_session_materialization))
                .collect::<Vec<_>>(),
            vec![
                ("out_v", true),
                ("caller_of_out", false),
                ("__arc_sess", true),
                ("caller_of_sess", false),
                ("caller_of_pure", false),
                ("__arc_ine_sess", true),
                ("caller_of_ine_sess", false),
                ("ine_pure", false),
                ("caller_of_ine_pure", false),
                ("swapped_out", true),
                ("caller_of_hold", false),
                ("caller_of_hidden", false),
                ("macro_v", true),
            ]
        );
        let scratch_no_retain = item_created_views(
            scratch_sql,
            &no_conns,
            &no_defs,
            &no_cat,
            &found,
            false,
            true,
            false,
        );
        assert_eq!(
            scratch_no_retain
                .views
                .iter()
                .map(|v| (v.name.as_str(), v.needs_session_materialization))
                .collect::<Vec<_>>(),
            vec![
                ("out_v", true),
                ("caller_of_out", false),
                ("caller_of_sess", true),
                ("caller_of_pure", false),
                ("caller_of_ine_sess", true),
                ("ine_pure", false),
                ("caller_of_ine_pure", false),
                ("swapped_out", true),
                ("caller_of_hold", true),
                ("caller_of_hidden", false),
                ("macro_v", true),
            ]
        );
        assert!(
            !scratch_no_retain
                .session
                .views
                .iter()
                .any(|(schema, _)| schema == "_arcform_item"),
            "item-scoped scratch view taints must not leak into returned SessionCatalog"
        );
        // When `classify_session` is false and `retain_session_scratch` is true, pure
        // scratch views are still classified and excluded while session-dependent scratch
        // views are retained.
        let scratch_fast_retain = item_created_views(
            "CREATE VIEW __arc_pure AS SELECT 1 AS x;\n\
             CREATE VIEW __arc_env AS SELECT getenv('ARC_ITEM_K') AS k;\n\
             CREATE VIEW non_scratch AS SELECT 1 AS x;",
            &no_conns,
            &no_defs,
            &no_cat,
            &found,
            false,
            false,
            true,
        );
        assert_eq!(
            scratch_fast_retain
                .views
                .iter()
                .map(|v| (v.name.as_str(), v.needs_session_materialization))
                .collect::<Vec<_>>(),
            vec![("__arc_env", true), ("non_scratch", true)]
        );

        // `ALTER TABLE` / `ALTER VIEW` renames update `local_tables`, `existing_views`,
        // and `dropped_preexisting`, and `DROP` / `ALTER` honour DuckDB's temp-first
        // precedence even when `classify_session` is false.
        let alter_and_temp = item_created_views(
            "CREATE TABLE a AS SELECT 1 AS x;\n\
             ALTER TABLE a RENAME TO b;\n\
             CREATE VIEW IF NOT EXISTS b AS SELECT 2 AS x;\n\
             CREATE VIEW IF NOT EXISTS a AS SELECT getenv('ARC_ITEM_K') AS k;\n\
             ALTER VIEW pre_v RENAME TO renamed_pre;\n\
             CREATE VIEW IF NOT EXISTS renamed_pre AS SELECT 3 AS x;\n\
             CREATE VIEW IF NOT EXISTS pre_v AS SELECT getenv('ARC_ITEM_K') AS k;\n\
             CREATE VIEW keep_v AS SELECT getenv('ARC_ITEM_K') AS k;\n\
             CREATE TEMP VIEW keep_v AS SELECT 'tmp' AS k;\n\
             DROP VIEW keep_v;\n\
             CREATE VIEW drop_pers_v AS SELECT 1 AS x;\n\
             CREATE TEMP VIEW drop_pers_v AS SELECT 2 AS x;\n\
             DROP PERSISTENT VIEW drop_pers_v;\n\
             CREATE VIEW drop_temp_v AS SELECT 1 AS x;\n\
             CREATE TEMP VIEW drop_temp_v AS SELECT 2 AS x;\n\
             DROP TEMP VIEW drop_temp_v;\n\
             CREATE TABLE keep_t AS SELECT 1 AS x;\n\
             CREATE TEMP TABLE keep_t AS SELECT 2 AS x;\n\
             DROP TABLE keep_t;\n\
             CREATE VIEW IF NOT EXISTS keep_t AS SELECT 3 AS x;\n\
             CREATE TABLE drop_pers_t AS SELECT 1 AS x;\n\
             CREATE TEMP TABLE drop_pers_t AS SELECT 2 AS x;\n\
             DROP PERSISTENT TABLE drop_pers_t;\n\
             CREATE VIEW IF NOT EXISTS drop_pers_t AS SELECT 4 AS x;\n\
             CREATE TABLE drop_temp_t AS SELECT 1 AS x;\n\
             CREATE TEMP TABLE drop_temp_t AS SELECT 2 AS x;\n\
             DROP TEMP TABLE drop_temp_t;\n\
             CREATE VIEW IF NOT EXISTS drop_temp_t AS SELECT 5 AS x;\n\
             CREATE VIEW shadow_rv AS SELECT 1 AS x;\n\
             CREATE TEMP VIEW shadow_rv AS SELECT 2 AS x;\n\
             ALTER VIEW shadow_rv RENAME TO shadow_rv2;\n\
             CREATE TABLE shadow_rt AS SELECT 1 AS x;\n\
             CREATE TEMP TABLE shadow_rt AS SELECT 2 AS x;\n\
             ALTER TABLE shadow_rt RENAME TO shadow_rt2;\n\
             CREATE VIEW IF NOT EXISTS shadow_rt AS SELECT 6 AS x;",
            &no_conns,
            &no_defs,
            &no_cat,
            &found,
            false,
            false,
            false,
        );
        assert_eq!(
            alter_and_temp
                .views
                .iter()
                .map(|v| (v.name.as_str(), v.if_not_exists))
                .collect::<Vec<_>>(),
            vec![
                ("a", false),
                ("pre_v", false),
                ("keep_v", false),
                ("drop_temp_v", false),
                ("drop_pers_t", false),
                ("shadow_rv", false),
            ]
        );

        // Also pin `looks_like_rendered_file_target` for relative filenames without `/`.
        assert!(looks_like_rendered_file_target("a.csv"));
        assert!(looks_like_rendered_file_target("s3://bucket/a"));
        assert!(!looks_like_rendered_file_target("mytable"));
        assert!(!looks_like_rendered_file_target("schema.not_an_ext"));
    }
}
