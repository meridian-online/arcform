//! SQL introspection: what a SQL step reads and produces.
//!
//! Two readers take a step apart. DuckDB's own parse is read, through
//! [`crate::duckdb_lineage`], from the DuckDB arc runs, which has to be a 2.x build; a
//! statement that reading cannot read is parsed by sqlparser-rs with its DuckDB dialect, as
//! is a whole step when no DuckDB 2 answers. Either reader's statements pass through the
//! same rules here: which table function reads a
//! file, which reads no table, which one's arguments arc does not read, and whether a
//! `COPY … TO` writes a file or a directory.
//!
//! Extracted from each statement:
//! - **Outputs**: tables/views created or written to (CREATE TABLE, CREATE VIEW, CTAS, INSERT INTO, COPY TO)
//! - **Inputs**: tables read from (FROM, JOIN clauses)
//!
//! **File-path lineage.** A DuckDB file-reader in a FROM clause — `read_parquet('x.parquet')`,
//! `read_csv(...)`, `read_json(['a.json','b.json'])` — is a table-valued function whose *first
//! argument is a filesystem path*. Rather than record the opaque function name (`read_parquet`)
//! as the input, we lift the path literal(s) it reads and a `COPY … TO 'file'` writes: those
//! path-shaped names become filesystem-backed assets downstream (see [`crate::contract`]) —
//! one file, a directory of files, or a glob, per [`SqlAssets::kinds`]. Lineage into and out of
//! files is thus *discovered from the SQL*, never hand-declared via `depends_on:`.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use sqlparser::ast::{
    AlterTable, AlterTableOperation, AlterView, AlterViewOperation, CopySource, CopyTarget,
    CreateView, DescribeAlias, Expr, FromTable, FunctionArg, FunctionArgExpr, FunctionArguments,
    Insert, Merge, MergeAction, MergeInsertKind, MergeUpdateKind, ObjectName, RenameTableNameKind,
    Statement, TableFactor, TableObject, TableWithJoins, Update, UpdateTableFromKind,
    UtilityOption, Value, visit_expressions,
};
use sqlparser::dialect::{
    BigQueryDialect, DatabricksDialect, Dialect, DuckDbDialect, GenericDialect, MsSqlDialect,
    MySqlDialect, PostgreSqlDialect, RedshiftSqlDialect, SQLiteDialect, SnowflakeDialect,
};
use sqlparser::keywords::Keyword;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer, Whitespace};

use crate::asset_kind::AssetKind;
use crate::connection::{ConnectionAssetTarget, ConnectionCatalog, placed_tokens};
use crate::duckdb_lineage::{self, ArgValue, Relation, TableCall};
use crate::protocol_reading::StatementForm;

/// Assets discovered from parsing a SQL file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlAssets {
    /// Tables/views or files this SQL creates, writes to, or modifies (the union of
    /// `creates` and `changes`).
    pub outputs: BTreeSet<String>,
    /// Tables/views or files this SQL creates (`CREATE TABLE`, `CREATE OR REPLACE`,
    /// `CREATE VIEW`, `COPY … TO`, `EXPORT DATABASE`).
    pub creates: BTreeSet<String>,
    /// Tables/views this SQL modifies (`INSERT`, `UPDATE`, `DELETE`, `MERGE`, `ALTER`,
    /// `COPY … FROM`).
    pub changes: BTreeSet<String>,
    /// External tables this SQL reads data from (CTEs excluded).
    pub inputs: BTreeSet<String>,
    /// CTE names — step-internal assets visible in lineage but not cross-step dependencies.
    pub internal: BTreeSet<String>,
    /// Tables/views this SQL drops — destructive operations tracked separately.
    pub destroys: BTreeSet<String>,
    /// Tables whose rebuilds (`creates`) this SQL tracks without reading row data
    /// or producing the table (such as `CREATE [UNIQUE] INDEX ... ON <table>`).
    pub tracks_creates: BTreeSet<String>,
    /// What each name in `outputs`/`inputs` actually is — set here, at the one place
    /// that already knows. A bare identifier from CREATE/FROM/JOIN is a `Table`. A
    /// path literal lifted from a file-reader argument is a `File`, or a `Pattern`
    /// when [`is_glob`] holds. A `COPY … TO` target is classified by
    /// [`copy_to_target_kind`] from the statement's own options and is never tested
    /// for glob metacharacters — DuckDB's COPY target is a literal path, not a
    /// pattern. Never reconstructed later from the string.
    pub kinds: BTreeMap<String, AssetKind>,
    /// Table-valued functions this SQL calls with a string or a quoted identifier among
    /// their arguments, other than the file readers and row-generators this layer knows —
    /// `mlpack_random_forest_train("X", "Y", "params", "model")`, `query('SELECT …')`. What
    /// such an argument names depends on the function's signature, which arc does not
    /// carry, so the call records no input at all, not even one under the function's own
    /// name: the function is listed here for `AssetGraph::build` to ask the step for a
    /// `depends_on:` and a `produces:`. Lowercased; a function called twice is listed once.
    pub unread_table_functions: BTreeSet<String>,
    /// For each database file a local file-backed connection reads or writes, the
    /// tables named through that connection (`local_crm.customers`), lowercased: the file
    /// is the asset, and these keep the table-level reading for `arc protocol read`.
    pub(crate) through_connections: BTreeMap<String, BTreeSet<String>>,
    /// Per-verb qualified tables on local file-backed connections so `StatementReading`
    /// keeps reads, creates, changes, and destroys distinct when one statement touches
    /// multiple tables on the same local database file.
    pub(crate) through_reads: BTreeMap<String, BTreeSet<String>>,
    pub(crate) through_creates: BTreeMap<String, BTreeSet<String>>,
    pub(crate) through_changes: BTreeMap<String, BTreeSet<String>>,
    pub(crate) through_destroys: BTreeMap<String, BTreeSet<String>>,
    /// Structured `(alias, schema, table)` keys (unquoted, lowercased) read through each
    /// local file-backed connection database file (lowercased file path -> keys), avoiding
    /// dot-splitting ambiguity for quoted identifiers containing dots or spaces.
    pub(crate) through_read_keys: BTreeMap<String, BTreeSet<(String, String, String)>>,
    /// Structured `(alias, schema, table)` keys (unquoted, lowercased) created, changed,
    /// or destroyed through a local file-backed connection.
    pub(crate) through_write_keys: BTreeSet<(String, String, String)>,
    /// Whether this statement referenced a local-connection table whose qualifier had more
    /// than three parts and could not be split unambiguously into `(alias, schema, table)`.
    pub(crate) has_ambiguous_through_table: bool,
    /// Unquoted lowercased identifier parts for each non-scratch table input, preserved so
    /// passthrough queries and stored-view expansion never need to split dot-joined names.
    pub(crate) table_input_parts: BTreeSet<Vec<String>>,
    /// Table writes or drops that name a schema or database (`main.x`, `other.t`), lowercased.
    pub(crate) qualified_writes: BTreeSet<String>,
    /// How this statement acts on the database and filesystem.
    pub(crate) form: StatementForm,
    /// Case-preserved literal file or directory destination for `CopyTo` and
    /// `ExportDatabase` statements; `None` for dynamic destinations or other statements.
    pub(crate) file_destination: Option<String>,
    /// Whether this statement calls a dynamic table function (`query`, `query_table`,
    /// or `json_execute_serialized_sql`).
    pub(crate) dynamic_table_calls: bool,
    /// Whether this statement called an unread table function before passthrough
    /// rebuilding cleared `unread_table_functions`, so local-connection passthrough
    /// steps stay opaque for re-baselining without emitting manifest warnings.
    pub(crate) has_unread_table_functions: bool,
    /// Whether this statement changes session catalogue/attach state (`USE`, `SET`,
    /// `RESET`, `ATTACH`, `DETACH`, `PRAGMA`) or reads database catalogue metadata
    /// (`duckdb_*()`, `pragma_*()`, `information_schema.*`, `pg_catalog.*`,
    /// `sqlite_master`, `SHOW`), so table-level re-baselining fails closed.
    pub(crate) touches_session_or_catalog: bool,
    /// Whether sqlparser encountered an unhandled `SetExpr` or `TableFactor` variant whose
    /// table inputs could not be enumerated, so view expansion and re-baselining fail closed.
    pub(crate) has_unhandled_query_node: bool,
    /// Whether this statement reads the whole local Protocol database without naming
    /// individual tables (for example `EXPORT DATABASE 'dir'`), preventing incremental
    /// staleness checks from skipping it when earlier tables change.
    pub(crate) reads_whole_database: bool,
    /// Whether this statement writes to a filesystem destination that could not be
    /// resolved to a literal path (for example `COPY t TO (getvariable('p'))` or
    /// `EXPORT DATABASE dir_var`), so input-write and test-copy containment checks
    /// cannot verify where it writes.
    pub(crate) has_unresolved_file_write: bool,
}

impl Default for SqlAssets {
    fn default() -> Self {
        Self {
            outputs: BTreeSet::new(),
            creates: BTreeSet::new(),
            changes: BTreeSet::new(),
            inputs: BTreeSet::new(),
            internal: BTreeSet::new(),
            destroys: BTreeSet::new(),
            tracks_creates: BTreeSet::new(),
            kinds: BTreeMap::new(),
            unread_table_functions: BTreeSet::new(),
            through_connections: BTreeMap::new(),
            through_reads: BTreeMap::new(),
            through_creates: BTreeMap::new(),
            through_changes: BTreeMap::new(),
            through_destroys: BTreeMap::new(),
            through_read_keys: BTreeMap::new(),
            through_write_keys: BTreeSet::new(),
            has_ambiguous_through_table: false,
            table_input_parts: BTreeSet::new(),
            qualified_writes: BTreeSet::new(),
            form: StatementForm::Other,
            file_destination: None,
            dynamic_table_calls: false,
            has_unread_table_functions: false,
            touches_session_or_catalog: false,
            has_unhandled_query_node: false,
            reads_whole_database: false,
            has_unresolved_file_write: false,
        }
    }
}

/// How a statement's table names are recorded: against the Protocol's connections, and
/// whether a table keeps every part of its name.
#[derive(Debug, Clone, Copy)]
struct Naming<'a> {
    /// Connections a qualified name's first part may name.
    connections: &'a ConnectionCatalog,
    /// Keep a table's whole name (`public.orders`), lowercased, rather than its last
    /// part: the reading of a query sent to a connection, whose tables are all on it.
    whole_names: bool,
    /// Whether SQL is being read against an external database (connection passthrough or
    /// stored external view), where `__arc_*` tables are ordinary user tables rather than
    /// Protocol-local scratch tables.
    external_db: bool,
}

static NO_CONNECTIONS: ConnectionCatalog = BTreeMap::new();

impl<'a> Naming<'a> {
    /// No connections, and a table named by its last part: how a step is read when its
    /// Protocol declares no connection.
    #[cfg(test)]
    fn plain() -> Naming<'static> {
        Naming {
            connections: &NO_CONNECTIONS,
            whole_names: false,
            external_db: false,
        }
    }

    /// The asset a table named by `parts` (outermost first, the table last) is.
    ///
    /// A name whose first part is a connection's alias, matched in any case, is on that
    /// connection: a remote table keeps its whole name, as a remote asset; a local
    /// database file's table is that file. Any other name is a table of the Protocol's
    /// own database, named by its last part (or its whole name, see
    /// [`Naming::whole_names`]).
    fn table(self, parts: &[&str]) -> TableAsset {
        let lowered: Vec<String> = parts.iter().map(|part| part.to_lowercase()).collect();
        if lowered.len() >= 2
            && let Some(target) = self.connections.get(&lowered[0])
        {
            let (through_key, ambiguous) = match lowered.as_slice() {
                [alias, table] => (
                    Some((alias.clone(), "main".to_string(), table.clone())),
                    false,
                ),
                [alias, schema, table] => {
                    (Some((alias.clone(), schema.clone(), table.clone())), false)
                }
                _ => (None, true),
            };
            return TableAsset::on_connection_structured(
                target,
                lowered.join("."),
                through_key,
                ambiguous,
                lowered,
            );
        }
        let name = if self.whole_names {
            lowered.join(".")
        } else {
            lowered.last().cloned().unwrap_or_default()
        };
        let is_scratch = !self.external_db && name.starts_with(SCRATCH_PREFIX);
        TableAsset {
            name,
            kind: AssetKind::Table,
            through: None,
            through_key: None,
            ambiguous_through: false,
            parts: lowered,
            is_scratch,
        }
    }

    /// [`Naming::table`] for a name sqlparser-rs parsed.
    fn object(self, name: &ObjectName) -> TableAsset {
        if name.0.last().and_then(|part| part.as_ident()).is_none() {
            return self.table(&[]);
        }
        let parts: Vec<&str> = name
            .0
            .iter()
            .filter_map(|part| part.as_ident())
            .map(|ident| ident.value.as_str())
            .collect();
        self.table(&parts)
    }

    /// [`Naming::table`] for a table DuckDB's reading names.
    fn duckdb_table(self, table: &duckdb_lineage::TableName) -> TableAsset {
        let parts: Vec<&str> = [&table.catalog, &table.schema]
            .into_iter()
            .flatten()
            .chain([&table.name])
            .map(String::as_str)
            .collect();
        self.table(&parts)
    }

    /// The remote connection a passthrough table function runs on, when the argument
    /// that names it does: the first, the connection's alias, for `postgres_query('app_db',
    /// '...')` and its kin; the second, the `__arc_conn_<alias>` secret, for
    /// `snowflake_query('...', '__arc_conn_wh')`. A string anywhere else is not read.
    fn passthrough_call(self, call: &FunctionCall) -> Option<&'a str> {
        let (position, prefix) = match call.function.as_str() {
            "postgres_query" | "mysql_query" | "mssql_scan" | "bigquery_query"
            | "databricks_query" | "redshift_query" | "athena_query" => (0, ""),
            "snowflake_query" => (1, "__arc_conn_"),
            _ => return None,
        };
        let arg = call
            .positional
            .get(position)?
            .as_deref()?
            .to_ascii_lowercase();
        let alias = arg.strip_prefix(prefix)?;
        self.connections
            .get_key_value(alias)
            .filter(|(_, target)| **target == ConnectionAssetTarget::Remote)
            .map(|(alias, _)| alias.as_str())
    }
}

/// How the name of a scratch table starts, in SQL arc writes: one that a recorded
/// operation makes and drops again inside its own step, as `search-text` does.
pub(crate) const SCRATCH_PREFIX: &str = "__arc_";

/// A table a statement names, as the asset graph records it.
struct TableAsset {
    name: String,
    kind: AssetKind,
    /// The connection-qualified table, when `name` is the database file a local
    /// connection reads.
    through: Option<String>,
    /// Unquoted lowercased `(alias, schema, table)` key for a local-file connection table.
    through_key: Option<(String, String, String)>,
    /// Whether a local-file connection table had more than three parts.
    ambiguous_through: bool,
    /// Unquoted lowercased identifier parts as written in SQL.
    parts: Vec<String>,
    /// Whether this is arc's own scratch table in the Protocol's DuckDB database (not an
    /// asset). Always `false` for external databases and connection tables.
    is_scratch: bool,
}

impl TableAsset {
    /// Whether this is arc's own scratch table, which is the step's own and no asset.
    fn is_scratch(&self) -> bool {
        self.is_scratch
    }

    /// The table `qualified` (`<alias>.<name>`, lowercased) on a connection that is
    /// `target`: itself, a remote asset, on a remote connection; the database file, with
    /// the table kept beside it, on a local one.
    fn on_connection_structured(
        target: &ConnectionAssetTarget,
        qualified: String,
        through_key: Option<(String, String, String)>,
        ambiguous_through: bool,
        parts: Vec<String>,
    ) -> Self {
        match target {
            ConnectionAssetTarget::Remote => TableAsset {
                name: qualified,
                kind: AssetKind::Remote,
                through: None,
                through_key: None,
                ambiguous_through: false,
                parts,
                is_scratch: false,
            },
            ConnectionAssetTarget::LocalFile(path) => TableAsset {
                name: path.clone(),
                kind: AssetKind::File,
                through: Some(qualified),
                through_key,
                ambiguous_through,
                parts,
                is_scratch: false,
            },
        }
    }
}

/// Whether a statement's write creates an asset or modifies an existing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputVerb {
    Create,
    Change,
}

impl SqlAssets {
    fn record_output(&mut self, name: String, kind: AssetKind, verb: OutputVerb) {
        self.kinds.insert(name.clone(), kind);
        self.outputs.insert(name.clone());
        match verb {
            OutputVerb::Create => {
                self.creates.insert(name);
            }
            OutputVerb::Change => {
                self.changes.insert(name);
            }
        }
    }

    fn record_input(&mut self, name: String, kind: AssetKind) {
        self.kinds.insert(name.clone(), kind);
        self.inputs.insert(name);
    }

    fn note_through(
        map: &mut BTreeMap<String, BTreeSet<String>>,
        all: &mut BTreeMap<String, BTreeSet<String>>,
        table: &TableAsset,
    ) {
        if let Some(qualified) = &table.through {
            map.entry(table.name.clone())
                .or_default()
                .insert(qualified.clone());
            all.entry(table.name.clone())
                .or_default()
                .insert(qualified.clone());
        }
    }

    /// Record a table the statement reads.
    fn record_table_input(&mut self, table: TableAsset) {
        if table.is_scratch() {
            self.internal.insert(table.name);
            return;
        }
        if is_catalog_metadata_table(&table.parts) {
            self.touches_session_or_catalog = true;
        }
        if table.kind == AssetKind::Table && !table.parts.is_empty() {
            self.table_input_parts.insert(table.parts.clone());
        }
        if let Some(key) = &table.through_key {
            self.through_read_keys
                .entry(table.name.clone())
                .or_default()
                .insert(key.clone());
        }
        self.has_ambiguous_through_table |= table.ambiguous_through;
        Self::note_through(
            &mut self.through_reads,
            &mut self.through_connections,
            &table,
        );
        self.record_input(table.name, table.kind);
    }

    /// Record a table the statement writes. A write into a local connection's database
    /// file changes that file, whatever the statement does to the table in it, while
    /// preserving whether the statement created or changed the table for statement-level
    /// readings.
    fn record_table_output(&mut self, table: TableAsset, verb: OutputVerb) {
        if table.parts.len() >= 2 {
            self.qualified_writes.insert(table.parts.join("."));
        }
        if table.is_scratch() {
            self.internal.insert(table.name);
            return;
        }
        if let Some(key) = &table.through_key {
            self.through_write_keys.insert(key.clone());
        }
        self.has_ambiguous_through_table |= table.ambiguous_through;
        let target_through = match verb {
            OutputVerb::Create => &mut self.through_creates,
            OutputVerb::Change => &mut self.through_changes,
        };
        Self::note_through(target_through, &mut self.through_connections, &table);
        let verb = if table.kind == AssetKind::File {
            OutputVerb::Change
        } else {
            verb
        };
        self.record_output(table.name, table.kind, verb);
    }

    /// Record a table the statement drops. A drop inside a local connection's database
    /// file changes that file at the graph level while remaining a destroy at the
    /// statement level.
    fn record_table_destroyed(&mut self, table: TableAsset) {
        if table.parts.len() >= 2 {
            self.qualified_writes.insert(table.parts.join("."));
        }
        if table.is_scratch() {
            self.internal.insert(table.name);
        } else {
            if table.kind == AssetKind::File {
                if let Some(key) = &table.through_key {
                    self.through_write_keys.insert(key.clone());
                }
                self.has_ambiguous_through_table |= table.ambiguous_through;
                Self::note_through(
                    &mut self.through_destroys,
                    &mut self.through_connections,
                    &table,
                );
                self.record_output(table.name, table.kind, OutputVerb::Change);
            } else {
                self.destroys.insert(table.name);
            }
        }
    }
}

/// Whether a lifted path literal is a glob pattern rather than one literal path.
fn is_glob(path: &str) -> bool {
    path.contains(['*', '?', '['])
}

/// What a path a statement reads names: a remote URL, a glob pattern, or one file.
fn read_path_kind(path: &str) -> AssetKind {
    if crate::asset_kind::is_remote(path) {
        AssetKind::Remote
    } else if is_glob(path) {
        AssetKind::Pattern
    } else {
        AssetKind::File
    }
}

/// What a path passed to a file/table reader names: remote URLs stay `Remote` and globs
/// stay `Pattern`, while local `delta_scan` paths and non-`.json` local `iceberg_scan`
/// paths name table directories (`AssetKind::Directory`) rather than single files.
fn reader_path_kind(fn_name: &str, path: &str) -> AssetKind {
    let base = read_path_kind(path);
    if base != AssetKind::File {
        return base;
    }
    match fn_name {
        "delta_scan" => AssetKind::Directory,
        "iceberg_scan" if !path.to_ascii_lowercase().ends_with(".json") => AssetKind::Directory,
        _ => AssetKind::File,
    }
}

/// The `COPY … TO 'target'` option names under which DuckDB writes a *directory* of
/// files at `target` instead of one file at `target`.
///
/// Read out of DuckDB's own source rather than assembled from the cases someone
/// happened to hit. `PhysicalCopyToFile::GetGlobalSinkState`
/// (`src/execution/operator/persistent/physical_copy_to_file.cpp`) creates `target`
/// as a directory on `partition_output || per_thread_output || rotate`;
/// `Binder::BindCopyTo` (`src/planner/binder/statement/bind_copy.cpp`) sets the
/// first from a non-empty `PARTITION_BY` column list, the second from
/// `PER_THREAD_OUTPUT`, and the third from `CopyFunction::rotate_files`. The two
/// `rotate_files` implementations that exist in the tree — `WriteCSVRotateFiles`
/// (`src/function/table/copy_csv.cpp`) and `ParquetWriteRotateFiles`
/// (`extension/parquet/parquet_extension.cpp`) — return true for `FILE_SIZE_BYTES`,
/// and the parquet one additionally for `ROW_GROUPS_PER_FILE`. That branch and its
/// three inputs read the same in v1.5.2 and v1.5.6, the version this crate pins and CI
/// links, compared in the DuckDB sources `libduckdb-sys` 1.10502.0 and 1.10506.0 carry:
/// `physical_copy_to_file.cpp` and `copy_csv.cpp` are byte-identical, `bind_copy.cpp`
/// differs only in how three error-message arguments are built, and
/// `parquet_extension.cpp` only in registering the variant functions.
const DIRECTORY_WRITING_COPY_OPTIONS: [&str; 4] = [
    "PARTITION_BY",
    "PER_THREAD_OUTPUT",
    "FILE_SIZE_BYTES",
    "ROW_GROUPS_PER_FILE",
];

/// The `COPY … TO` formats that write a table folder at the target: a Delta Lake table
/// (`_delta_log/` beside its data files) and an Apache Iceberg one (`metadata/` and
/// `data/`). Neither extension writes a single file whatever its options.
const DIRECTORY_WRITING_COPY_FORMATS: [&str; 2] = ["delta", "iceberg"];

/// The `DRIVER` of `FORMAT gdal` that writes a folder: an Esri file geodatabase. Every
/// other driver DuckDB's `spatial` extension offers writes a file at the target.
const DIRECTORY_WRITING_GDAL_DRIVER: &str = "OpenFileGDB";

/// Whether a `COPY` option is a `FORMAT` naming one of
/// [`DIRECTORY_WRITING_COPY_FORMATS`], or the `DRIVER`
/// [`DIRECTORY_WRITING_GDAL_DRIVER`], bare or quoted, in any case.
fn is_directory_format(option: &duckdb_lineage::CopyOption) -> bool {
    let Some(
        ArgValue::Identifier(value) | ArgValue::QuotedIdentifier(value) | ArgValue::String(value),
    ) = &option.value
    else {
        return false;
    };
    let names = |known: &str| value.eq_ignore_ascii_case(known);
    if option.name.eq_ignore_ascii_case("FORMAT") {
        DIRECTORY_WRITING_COPY_FORMATS.into_iter().any(names)
    } else {
        option.name.eq_ignore_ascii_case("DRIVER") && names(DIRECTORY_WRITING_GDAL_DRIVER)
    }
}

/// A `COPY … TO` option's value, as either reader gives it: what
/// [`copy_option_is_on`] reads of it.
#[derive(Debug, Clone, PartialEq)]
enum CopyOptionValue {
    /// The option is given without a value: `PER_THREAD_OUTPUT`.
    Absent,
    Boolean(bool),
    Number(String),
    String(String),
    /// `()`.
    EmptyList,
    /// Anything else: a bare word, a list with something in it, an expression.
    Other,
}

/// What a `COPY … TO 'filename'` writes: a URL is remote, otherwise it is decided from
/// the statement's own options against [`DIRECTORY_WRITING_COPY_OPTIONS`].
fn copy_to_target_kind(target: &str, options: &[(String, CopyOptionValue)]) -> AssetKind {
    if crate::asset_kind::is_remote(target) {
        return AssetKind::Remote;
    }
    let writes_a_directory = options.iter().any(|(name, value)| {
        DIRECTORY_WRITING_COPY_OPTIONS
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known))
            && copy_option_is_on(name, value)
    });
    if writes_a_directory {
        AssetKind::Directory
    } else {
        AssetKind::File
    }
}

/// Whether an option carrying one of those names is actually switched on. DuckDB's
/// binder applies three different rules to these four tokens, so this does too:
///
/// * `PARTITION_BY` — `partition_output = !partition_cols.empty()`, so an empty
///   column list leaves it off.
/// * `PER_THREAD_OUTPUT` — `GetBooleanArg`, which is
///   `arg.empty() || arg[0].CastAs(BOOLEAN).GetValue<bool>()`. It **casts**, so the
///   argument does not have to be the `false` keyword: see [`boolean_arg`].
/// * `FILE_SIZE_BYTES` and `ROW_GROUPS_PER_FILE` — neither is read as a boolean at
///   all. `rotate` is `file_size_bytes.IsValid() || row_groups_per_file.IsValid()`,
///   set from the option carrying any value, so presence is the whole test. Measured
///   on DuckDB v1.5.4 and v1.5.5: `FILE_SIZE_BYTES 0` writes a directory.
fn copy_option_is_on(name: &str, value: &CopyOptionValue) -> bool {
    if name.eq_ignore_ascii_case("PARTITION_BY") {
        *value != CopyOptionValue::EmptyList
    } else if name.eq_ignore_ascii_case("PER_THREAD_OUTPUT") {
        boolean_arg(value)
    } else {
        true
    }
}

/// DuckDB's `GetBooleanArg` for a `COPY` option: no argument is true, and otherwise
/// the argument is **cast** to BOOLEAN rather than compared against a keyword.
///
/// Recognising only the `false` keyword is what this replaced, and it was wrong in
/// the direction that never settles: `PER_THREAD_OUTPUT 0` and
/// `PER_THREAD_OUTPUT 'false'` each wrote a single file on DuckDB v1.5.4 and v1.5.5,
/// while a `Directory` classification would `read_dir` that file, get `None`, and
/// re-run the step on every run while warning that it produced nothing.
///
/// The string arm is `TryCastStringBool` with `strict = false`, which is what
/// `Value::CastAs` defaults to: `t`/`y`/`1`/`yes`/`true` and `f`/`n`/`0`/`no`/`false`,
/// case-insensitively. A string outside that set is a conversion error in DuckDB and
/// the statement writes nothing at all, so what this returns for it cannot be
/// observed on disk; it stays `true`, the answer that forces staleness rather than
/// certifying an artifact. A value that is not a literal is not something this can
/// evaluate, and stays `true` for the same reason.
fn boolean_arg(value: &CopyOptionValue) -> bool {
    match value {
        CopyOptionValue::Boolean(b) => *b,
        CopyOptionValue::Number(n) => n.parse::<f64>().map(|x| x != 0.0).unwrap_or(true),
        CopyOptionValue::String(s) => cast_string_to_bool(s).unwrap_or(true),
        CopyOptionValue::Absent | CopyOptionValue::EmptyList | CopyOptionValue::Other => true,
    }
}

/// `TryCastStringBool` with `strict = false`, from DuckDB's `cast_operators.hpp`.
/// `None` where DuckDB raises a conversion error.
fn cast_string_to_bool(s: &str) -> Option<bool> {
    match s.to_ascii_lowercase().as_str() {
        "t" | "y" | "1" | "yes" | "true" => Some(true),
        "f" | "n" | "0" | "no" | "false" => Some(false),
        _ => None,
    }
}

/// What each statement of a SQL step reads and produces, in source order, and the
/// statements no reader could read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StepSql {
    pub statements: Vec<SqlAssets>,
    /// Which reader read each statement, in the order of `statements`.
    pub read_by: Vec<ReadBy>,
    /// Whether each statement is a query, in the order of `statements`: DuckDB's form of
    /// it when DuckDB read it, else whether sqlparser-rs parsed a `Statement::Query`.
    pub(crate) is_query: Vec<bool>,
    /// Each statement's `[start, end)` bytes in the step's SQL, in the order of
    /// `statements`: where DuckDB's tokens place it when DuckDB read the step, else where
    /// [`statement_byte_ranges`] cuts it. `None` for a statement that cannot be placed.
    pub byte_ranges: Vec<Option<(usize, usize)>>,
    /// The 1-based line of the file where each statement starts, in the order of `statements`
    /// (falling back to `1` when a statement's start cannot be placed in the file).
    pub(crate) lines: Vec<usize>,
    /// Each statement neither reader could read, as it reads nothing; see [`unread_warning`].
    pub unread: Vec<UnreadStatement>,
    /// Why DuckDB's answer for the step could not be read, when a DuckDB 2 answered and
    /// sqlparser-rs read the whole step instead. `arc run` refuses such a step.
    pub unreadable: Option<String>,
}

/// Which reader read a statement, as the run contract records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadBy {
    /// DuckDB's reading.
    DuckDb,
    /// sqlparser-rs's: it read a statement DuckDB's reading could not take, or a step no
    /// DuckDB 2 answered for.
    Sqlparser,
    /// Neither: the statement reads nothing, and draws [`unread_warning`].
    Nothing,
}

impl ReadBy {
    /// The name the run contract gives it.
    pub fn as_str(self) -> &'static str {
        match self {
            ReadBy::DuckDb => "duckdb",
            ReadBy::Sqlparser => "sqlparser",
            ReadBy::Nothing => "nothing",
        }
    }
}

/// A statement of a SQL step that neither reader could read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadStatement {
    /// Its place among the step's statements, counting from 1.
    pub statement: usize,
    /// The line of the file it starts on, counting from 1.
    pub line: usize,
}

impl StepSql {
    /// The step's statements as one set: what any of them produces, reads, holds as a
    /// `WITH` name or drops. A `WITH` name is left out of the reads of the statement it is
    /// declared in, and only of that one.
    pub fn merged(&self) -> SqlAssets {
        let mut assets = SqlAssets::default();
        for statement in &self.statements {
            merge(&mut assets, statement.clone());
        }
        assets
    }
}

fn merge(into: &mut SqlAssets, from: SqlAssets) {
    into.outputs.extend(from.outputs);
    into.creates.extend(from.creates);
    into.changes.extend(from.changes);
    into.inputs.extend(from.inputs);
    into.internal.extend(from.internal);
    into.destroys.extend(from.destroys);
    into.tracks_creates.extend(from.tracks_creates);
    into.kinds.extend(from.kinds);
    into.unread_table_functions
        .extend(from.unread_table_functions);
    for (file, tables) in from.through_connections {
        into.through_connections
            .entry(file)
            .or_default()
            .extend(tables);
    }
    for (file, tables) in from.through_reads {
        into.through_reads.entry(file).or_default().extend(tables);
    }
    for (file, tables) in from.through_creates {
        into.through_creates.entry(file).or_default().extend(tables);
    }
    for (file, tables) in from.through_changes {
        into.through_changes.entry(file).or_default().extend(tables);
    }
    for (file, tables) in from.through_destroys {
        into.through_destroys
            .entry(file)
            .or_default()
            .extend(tables);
    }
    for (file, keys) in from.through_read_keys {
        into.through_read_keys.entry(file).or_default().extend(keys);
    }
    into.through_write_keys.extend(from.through_write_keys);
    into.has_ambiguous_through_table |= from.has_ambiguous_through_table;
    into.table_input_parts.extend(from.table_input_parts);
    into.qualified_writes.extend(from.qualified_writes);
    if into.form == StatementForm::Other && from.form != StatementForm::Other {
        into.form = from.form;
    }
    if into.file_destination.is_none() && from.file_destination.is_some() {
        into.file_destination = from.file_destination;
    }
    into.dynamic_table_calls |= from.dynamic_table_calls;
    into.has_unread_table_functions |= from.has_unread_table_functions;
    into.touches_session_or_catalog |= from.touches_session_or_catalog;
    into.has_unhandled_query_node |= from.has_unhandled_query_node;
    into.reads_whole_database |= from.reads_whole_database;
    into.has_unresolved_file_write |= from.has_unresolved_file_write;
}

/// The warning for a statement of `step`, in `file`, that no reader could read. Both
/// readers' paths give it in these words.
pub fn unread_warning(step: &str, file: &str, unread: &UnreadStatement) -> String {
    format!(
        "could not read statement {} of {step} ({file}:{}) \u{2014} treating it as reading \
         nothing",
        unread.statement, unread.line
    )
}

/// What each statement of `sql` reads and produces, for a Protocol whose `engine:` is
/// `engine`.
///
/// A DuckDB Protocol's step is read from DuckDB's parse of it. A statement DuckDB's reading
/// cannot read is read by sqlparser-rs. When the DuckDB arc runs does not answer, or is not
/// a 2.x build, the whole step is read by sqlparser-rs, and arc says so once in the process:
/// `arc run` refuses such an engine before it reads a step, so this is a command that reads
/// the graph without running it. When a DuckDB 2 answered and its answer for this step could
/// not be read, sqlparser-rs reads the step and [`StepSql::unreadable`] says why; see
/// [`from_duckdb`].
///
/// Any other engine's step is read by sqlparser-rs alone, in the dialect
/// [`dialect_for_engine`] gives for the name: DuckDB is not asked and no warning about it is
/// printed, and the file is cut into statements as it is written, without the lines the
/// DuckDB command line would drop from it.
pub fn read_sql_for_engine(sql: &str, engine: &str) -> StepSql {
    read_sql_for_engine_with(sql, engine, None)
}

/// [`read_sql_for_engine`], asking `duckdb` when given instead of the DuckDB `ARC_DUCKDB_BIN`
/// or PATH names.
pub(crate) fn read_sql_for_engine_with(
    sql: &str,
    engine: &str,
    duckdb: Option<&std::path::Path>,
) -> StepSql {
    read_sql_with_connections(sql, engine, duckdb, &NO_CONNECTIONS)
}

/// [`read_sql_for_engine_with`], reading a table whose name starts with one of
/// `connections`' aliases as a table on that connection: a remote one keeps its whole
/// name (`app_db.public.orders`) as an `AssetKind::Remote` asset, and a local database
/// file's is that file, an `AssetKind::File` asset, with the table kept in
/// [`SqlAssets::through_connections`]. A passthrough table function naming a remote
/// connection (`postgres_query('app_db', '...')`) reads `<alias>:`, a remote asset. Any
/// other name is read as [`read_sql_for_engine_with`] reads it.
pub(crate) fn read_sql_with_connections(
    sql: &str,
    engine: &str,
    duckdb: Option<&std::path::Path>,
    connections: &ConnectionCatalog,
) -> StepSql {
    let naming = Naming {
        connections,
        whole_names: false,
        external_db: false,
    };
    if !engine_is_duckdb(engine) {
        return sqlparser_step_with_dialect(
            sql,
            dialect_for_engine(engine).as_ref(),
            false,
            naming,
        );
    }
    #[cfg(test)]
    if !test_reading::is_set() {
        return sqlparser_step_with_dialect(sql, &DuckDbDialect {}, true, naming);
    }
    from_duckdb_named(sql, duckdb_reading(sql, duckdb), duckdb, naming)
}

fn read_sql_whole_step(sql: &str, connections: &ConnectionCatalog) -> StepSql {
    let naming = Naming {
        connections,
        whole_names: true,
        external_db: false,
    };
    #[cfg(test)]
    if !test_reading::is_set() {
        return sqlparser_step_with_dialect(sql, &DuckDbDialect {}, true, naming);
    }
    from_duckdb_named(sql, duckdb_reading(sql, None), None, naming)
}

/// Local table names a SQL query reads with their schema qualifiers kept
/// (`staging.clean_regions`, lowercased), using the same DuckDB-first reader (with
/// sqlparser-rs fallback) as [`read_sql_with_connections`], for check guards that need to
/// distinguish `staging.clean_regions` from bare `clean_regions` or `audit.clean_regions`.
pub(crate) fn read_sql_whole_table_reads(
    sql: &str,
    connections: &ConnectionCatalog,
) -> BTreeSet<String> {
    let merged = read_sql_whole_step(sql, connections).merged();
    merged
        .inputs
        .into_iter()
        .filter(|name| merged.kinds.get(name) == Some(&AssetKind::Table))
        .collect()
}

/// Local table names a SQL step creates with their schema qualifiers kept
/// (`staging.clean_regions`, lowercased), matching [`read_sql_whole_table_reads`].
/// Uses `creates` only (excluding in-place `changes` and index `tracks_creates`).
pub(crate) fn read_sql_whole_table_creates(
    sql: &str,
    connections: &ConnectionCatalog,
) -> BTreeSet<String> {
    let merged = read_sql_whole_step(sql, connections).merged();
    merged
        .creates
        .into_iter()
        .filter(|name| merged.kinds.get(name) == Some(&AssetKind::Table))
        .collect()
}

/// The reading of a query a step sends to connection `alias`, by sqlparser-rs alone in
/// `dialect` (an engine name, as [`dialect_for_engine`] takes it): DuckDB is not asked.
///
/// Every table the query names is on that connection, whatever its qualifiers: on a remote
/// connection it reads `<alias>.<name as written>`, lowercased, an `AssetKind::Remote`
/// asset; on a local database file it reads that file, an `AssetKind::File` asset, with
/// the table kept in [`SqlAssets::through_connections`]. A query naming no table still
/// reads the connection: `<alias>:` for a remote one, the file for a local one. What the
/// query writes is left out: the step's result lands in the Protocol's own database as
/// `lands_as` when given (a check or measure lands nothing). The table functions it calls
/// run on the connection, so none is listed as unread.
pub(crate) fn read_sql_on_connection(
    sql: &str,
    dialect: &str,
    alias: &str,
    target: &ConnectionAssetTarget,
    lands_as: Option<&str>,
) -> StepSql {
    let naming = Naming {
        connections: &NO_CONNECTIONS,
        whole_names: true,
        external_db: true,
    };
    let mut step =
        sqlparser_step_with_dialect(sql, dialect_for_engine(dialect).as_ref(), false, naming);
    let alias_lower = alias.to_lowercase();
    for statement in &mut step.statements {
        let read = std::mem::take(statement);
        let mut reads_a_table = false;
        let mut covered_tables = BTreeSet::new();
        for parts in &read.table_input_parts {
            reads_a_table = true;
            let joined = parts.join(".");
            covered_tables.insert(joined.clone());
            let (through_key, ambiguous) = match parts.as_slice() {
                [table] => (
                    Some((alias_lower.clone(), "main".to_string(), table.clone())),
                    false,
                ),
                [schema, table] => (
                    Some((alias_lower.clone(), schema.clone(), table.clone())),
                    false,
                ),
                _ => (None, true),
            };
            statement.record_table_input(TableAsset::on_connection_structured(
                target,
                format!("{alias}.{joined}"),
                through_key,
                ambiguous,
                parts.clone(),
            ));
        }
        for name in &read.inputs {
            match read.kinds.get(name).copied().unwrap_or(AssetKind::Table) {
                AssetKind::Table => {
                    // Already recorded via `read.table_input_parts` unless it came from a
                    // bare table-function or non-identifier fallback without `parts`.
                    if !covered_tables.contains(name) {
                        reads_a_table = true;
                        statement.record_table_input(TableAsset::on_connection_structured(
                            target,
                            format!("{alias}.{name}"),
                            None,
                            true,
                            Vec::new(),
                        ));
                    }
                }
                // A path a remote engine reads is its own, not a file on this machine: the
                // step's reads of the connection already mark it remote.
                _ if *target == ConnectionAssetTarget::Remote => {}
                kind => statement.record_input(name.clone(), kind),
            }
        }
        if !reads_a_table {
            match target {
                ConnectionAssetTarget::Remote => {
                    statement.record_input(format!("{alias}:"), AssetKind::Remote)
                }
                ConnectionAssetTarget::LocalFile(path) => {
                    statement.record_input(path.clone(), AssetKind::File)
                }
            }
        }
        if let Some(table) = lands_as {
            statement.record_output(table.to_string(), AssetKind::Table, OutputVerb::Create);
        }
        statement.internal = read.internal;
        statement.form = read.form;
        statement.file_destination = read.file_destination;
        statement.dynamic_table_calls = read.dynamic_table_calls;
        statement.has_unread_table_functions =
            read.has_unread_table_functions || !read.unread_table_functions.is_empty();
        statement.has_ambiguous_through_table |= read.has_ambiguous_through_table;
        statement.touches_session_or_catalog |= read.touches_session_or_catalog;
        statement.has_unhandled_query_node |= read.has_unhandled_query_node;
    }
    step
}

/// Parsed dependencies of a stored `CREATE VIEW ... AS <query>` definition.
pub(crate) struct ViewReading {
    /// Every lowercased `(schema, relation)` read inside the view's database.
    pub(crate) relations: BTreeSet<(String, String)>,
    /// Lowercased final identifiers of every function or macro called anywhere in the view.
    pub(crate) function_names: BTreeSet<String>,
}

/// Collect the lowercased final identifier of every function or macro call in `statements`.
/// Returns `None` if any call uses a non-identifier name part (fail closed).
fn collect_function_names(statements: &[Statement]) -> Option<BTreeSet<String>> {
    struct FunctionNameVisitor {
        names: BTreeSet<String>,
        opaque: bool,
    }

    impl FunctionNameVisitor {
        fn record(&mut self, name: &ObjectName) -> ControlFlow<()> {
            match name.0.last().and_then(|part| part.as_ident()) {
                Some(ident) => {
                    self.names.insert(ident.value.to_lowercase());
                    ControlFlow::Continue(())
                }
                None => {
                    self.opaque = true;
                    ControlFlow::Break(())
                }
            }
        }
    }

    impl sqlparser::ast::Visitor for FunctionNameVisitor {
        type Break = ();

        fn pre_visit_statement(&mut self, stmt: &Statement) -> ControlFlow<Self::Break> {
            if let Statement::Call(func) = stmt {
                return self.record(&func.name);
            }
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
            if let Expr::Function(func) = expr {
                return self.record(&func.name);
            }
            ControlFlow::Continue(())
        }

        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Self::Break> {
            match factor {
                TableFactor::Table {
                    name,
                    args: Some(_),
                    ..
                }
                | TableFactor::Function { name, .. } => self.record(name),
                _ => ControlFlow::Continue(()),
            }
        }
    }

    let mut visitor = FunctionNameVisitor {
        names: BTreeSet::new(),
        opaque: false,
    };
    for stmt in statements {
        let _ = sqlparser::ast::Visit::visit(stmt, &mut visitor);
        if visitor.opaque {
            return None;
        }
    }
    Some(visitor.names)
}

/// Strictly parse `sql` in `dialect` without the projection-elision fallback and return the
/// lowercased final identifier of every function or macro called anywhere in it.
///
/// Fails closed (`None`) if `sql` cannot be parsed completely, contains no statements, or
/// has a non-identifier function call name.
pub(crate) fn read_sql_function_names(sql: &str, dialect: &str) -> Option<BTreeSet<String>> {
    let parse_sql = sql.strip_prefix('\u{feff}').unwrap_or(sql);
    let dialect = dialect_for_engine(dialect);
    let statements = parse_sql_guarded(dialect.as_ref(), parse_sql)
        .ok()
        .filter(|s| !s.is_empty())?;
    collect_function_names(&statements)
}

/// Strictly parse a stored `CREATE VIEW ... AS <query>` definition from a local DuckDB or
/// SQLite database file (without the projection-elision fallback) and return every
/// lowercased `(schema, relation)` it reads inside that database (resolving unqualified
/// names against `default_schema`) alongside every function or macro name it calls.
///
/// Fails closed (`None`) if any statement could not be parsed completely, calls an unread
/// table function or dynamic SQL function, reads the whole database, reads a non-table asset
/// (file, directory, glob, or remote URL), or names a catalogue outside `allowed_catalogs`.
pub(crate) fn read_view_relations(
    sql: &str,
    dialect: &str,
    default_schema: &str,
    allowed_catalogs: &BTreeSet<String>,
) -> Option<ViewReading> {
    let parse_sql = sql.strip_prefix('\u{feff}').unwrap_or(sql);
    let dialect = dialect_for_engine(dialect);
    let statements = parse_sql_guarded(dialect.as_ref(), parse_sql)
        .ok()
        .filter(|s| !s.is_empty())?;
    let function_names = collect_function_names(&statements)?;
    if function_names
        .iter()
        .any(|name| is_catalog_metadata_fn(name))
    {
        return None;
    }
    let naming = Naming {
        connections: &NO_CONNECTIONS,
        whole_names: true,
        external_db: true,
    };
    let default_schema = default_schema.to_lowercase();
    let mut relations = BTreeSet::new();
    for stmt in &statements {
        let mut assets = SqlAssets::default();
        extract_from_statement(stmt, &mut assets, naming);
        if !assets.unread_table_functions.is_empty()
            || assets.dynamic_table_calls
            || assets.reads_whole_database
            || assets.touches_session_or_catalog
            || assets.has_unhandled_query_node
        {
            return None;
        }
        let covered: BTreeSet<String> = assets
            .table_input_parts
            .iter()
            .map(|parts| parts.join("."))
            .collect();
        if assets.inputs.iter().any(|name| {
            assets.kinds.get(name).copied().unwrap_or(AssetKind::Table) != AssetKind::Table
                || name.is_empty()
                || !covered.contains(name)
        }) {
            return None;
        }
        for parts in &assets.table_input_parts {
            match parts.as_slice() {
                [table] => {
                    relations.insert((default_schema.clone(), table.clone()));
                }
                [schema, table] => {
                    relations.insert((schema.clone(), table.clone()));
                }
                [catalog, schema, table] if allowed_catalogs.contains(catalog) => {
                    relations.insert((schema.clone(), table.clone()));
                }
                _ => return None,
            }
        }
    }
    Some(ViewReading {
        relations,
        function_names,
    })
}

/// [`read_sql_for_engine`] for a DuckDB step, for the tests that read SQL with no manifest.
#[cfg(test)]
pub fn read_sql(sql: &str) -> StepSql {
    read_sql_for_engine(sql, "duckdb")
}

/// The manifest's `engine:` as it is matched: without the space around it, in lower case.
fn engine_name(engine: &str) -> String {
    engine.trim().to_ascii_lowercase()
}

/// Whether `engine` names DuckDB, in any case.
pub(crate) fn engine_is_duckdb(engine: &str) -> bool {
    engine_name(engine) == "duckdb"
}

/// The sqlparser-rs dialect a step of `engine` is read in, the name matched in any case. An
/// engine sqlparser-rs has no dialect for is read in its generic one.
pub(crate) fn dialect_for_engine(engine: &str) -> Box<dyn Dialect> {
    match engine_name(engine).as_str() {
        "duckdb" => Box::new(DuckDbDialect {}),
        "postgres" | "postgresql" => Box::new(PostgreSqlDialect {}),
        "bigquery" => Box::new(BigQueryDialect {}),
        "databricks" => Box::new(DatabricksDialect {}),
        "redshift" => Box::new(RedshiftSqlDialect {}),
        "sqlite" | "sqlite3" => Box::new(SQLiteDialect {}),
        "snowflake" => Box::new(SnowflakeDialect {}),
        "mysql" => Box::new(MySqlDialect {}),
        "mssql" | "sqlserver" => Box::new(MsSqlDialect {}),
        _ => Box::new(GenericDialect {}),
    }
}

#[cfg(not(test))]
fn resolve_duckdb_program(
    duckdb: Option<&std::path::Path>,
) -> Result<crate::engine::DuckDbProgram, duckdb_lineage::Refusal> {
    match duckdb {
        Some(path) => crate::engine::validate_duckdb_path(path)
            .map(crate::engine::DuckDbProgram::Given)
            .map_err(|reason| duckdb_lineage::Refusal::NotStarted {
                program: path.display().to_string(),
                reason,
            }),
        None => crate::engine::duckdb_program().map_err(|e| duckdb_lineage::Refusal::NotStarted {
            program: std::env::var_os(crate::engine::DUCKDB_BIN_ENV).map_or_else(
                || "duckdb".to_string(),
                |bin| bin.to_string_lossy().into_owned(),
            ),
            reason: e.to_string(),
        }),
    }
}

/// DuckDB's reading of `sql`, from the DuckDB arc runs or `duckdb` when given.
#[cfg(not(test))]
fn duckdb_reading(
    sql: &str,
    duckdb: Option<&std::path::Path>,
) -> Result<duckdb_lineage::StepReading, duckdb_lineage::Refusal> {
    let program = resolve_duckdb_program(duckdb)?;
    duckdb_lineage::read_step(&program, sql)
}

/// DuckDB's reading of `sql`, as the test running gives it with [`test_reading::with`].
#[cfg(test)]
fn duckdb_reading(
    sql: &str,
    _duckdb: Option<&std::path::Path>,
) -> Result<duckdb_lineage::StepReading, duckdb_lineage::Refusal> {
    test_reading::read(sql)
}

/// The reading the lib's tests give the default reader. A test that sets none reads with
/// sqlparser-rs, so no lib test starts the `duckdb` on PATH and each reads the same way on
/// every machine; a test that wants DuckDB's reading gives it from recorded answers.
#[cfg(test)]
pub(crate) mod test_reading {
    use std::cell::RefCell;

    use crate::duckdb_lineage::{Refusal, StepReading};

    type Read = Box<dyn Fn(&str) -> Result<StepReading, Refusal>>;

    thread_local! {
        static READING: RefCell<Option<Read>> = const { RefCell::new(None) };
    }

    pub(crate) fn is_set() -> bool {
        READING.with(|reading| reading.borrow().is_some())
    }

    pub(super) fn read(sql: &str) -> Result<StepReading, Refusal> {
        READING.with(|reading| (reading.borrow().as_ref().expect("a reading is set"))(sql))
    }

    /// Runs `body` with the default reader reading through `read`, on this thread.
    pub(crate) fn with<T>(
        read: impl Fn(&str) -> Result<StepReading, Refusal> + 'static,
        body: impl FnOnce() -> T,
    ) -> T {
        READING.with(|reading| *reading.borrow_mut() = Some(Box::new(read)));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
        READING.with(|reading| *reading.borrow_mut() = None);
        result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    /// DuckDB v2.0.1's reading of `sql`, from the recorded answers.
    pub(crate) fn recorded(sql: &str) -> Result<StepReading, Refusal> {
        Ok(crate::duckdb_lineage::recorded_steps::reading(sql))
    }
}

/// The step's reading from DuckDB's answer. A DuckDB that could not be asked, or is not a
/// 2.x build, leaves the step to sqlparser-rs, and arc says so once in the process; a DuckDB 2
/// whose answer for this step could not be read leaves it to sqlparser-rs too, with the
/// reason in [`StepSql::unreadable`], for the caller to name the step.
#[cfg(test)]
fn from_duckdb(
    sql: &str,
    reading: Result<duckdb_lineage::StepReading, duckdb_lineage::Refusal>,
    duckdb: Option<&std::path::Path>,
) -> StepSql {
    from_duckdb_named(sql, reading, duckdb, Naming::plain())
}

/// [`from_duckdb`], naming tables by `naming`.
fn from_duckdb_named(
    sql: &str,
    reading: Result<duckdb_lineage::StepReading, duckdb_lineage::Refusal>,
    duckdb: Option<&std::path::Path>,
    naming: Naming,
) -> StepSql {
    use duckdb_lineage::Refusal;
    let sqlparser_step = |sql| sqlparser_step_with_dialect(sql, &DuckDbDialect {}, true, naming);
    match reading {
        Ok(reading) => duckdb_step_named(&reading, naming),
        Err(Refusal::Unreadable(reason)) => StepSql {
            unreadable: Some(reason),
            ..sqlparser_step(sql)
        },
        Err(
            no_duckdb @ (Refusal::NotStarted { .. }
            | Refusal::NotRun { .. }
            | Refusal::NotDuckDb2 { .. }),
        ) => {
            warn_once_no_duckdb(&no_duckdb, duckdb);
            sqlparser_step(sql)
        }
    }
}

/// The warning for a step DuckDB's answer could not be read for, which sqlparser-rs read.
pub fn unreadable_warning(step: &str, file: &str, reason: &str) -> String {
    format!(
        "arc read {file} of step '{step}' with its own parser, because DuckDB's answer for it \
         could not be read: {reason}"
    )
}

/// The refusal of a run for a step DuckDB's answer could not be read for: arc run reads
/// each step with DuckDB's parse, and does not read one with its own in its place.
pub fn unreadable_refusal(step: &str, file: &str, reason: &str) -> String {
    format!(
        "step '{step}' ({file}): arc reads what each SQL step reads and produces from DuckDB \
         2's own parse, and DuckDB's answer for it could not be read: {reason}"
    )
}

/// Prints that the asset graph is sqlparser-rs's reading: once for each cause, and again
/// when the same cause outlasts [`crate::duckdb_tokens::NOT_STARTED_LIFETIME`], so a command
/// reading many files says it once and a long-lived `arc mcp` says it again when the cause
/// changes or persists. When DuckDB ran and failed, it is asked whether it tokenises at
/// all, and a DuckDB that does not, as one built without its autocomplete extension, is
/// named with the fix.
fn warn_once_no_duckdb(refusal: &duckdb_lineage::Refusal, duckdb: Option<&std::path::Path>) {
    static SAID: std::sync::Mutex<Option<(String, std::time::Instant)>> =
        std::sync::Mutex::new(None);
    let cause = no_duckdb_cause(refusal);
    let now = std::time::Instant::now();
    {
        let mut said = SAID
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !no_duckdb_warning_due(
            said.as_ref(),
            &cause,
            now,
            crate::duckdb_tokens::NOT_STARTED_LIFETIME,
        ) {
            return;
        }
        *said = Some((cause, now));
    }
    let warning = match refusal {
        duckdb_lineage::Refusal::NotRun { .. } => no_tokenizer_named(duckdb),
        _ => None,
    }
    .unwrap_or_else(|| no_duckdb_warning(&refusal.to_string()));
    crate::terminal::eprintln_warning(warning);
}

/// What a no-DuckDB warning is said once for: the kind of failure and the program, or the
/// version that answered. Not the reason, which can differ from file to file.
fn no_duckdb_cause(refusal: &duckdb_lineage::Refusal) -> String {
    use duckdb_lineage::Refusal;
    match refusal {
        Refusal::NotStarted { program, .. } => format!("not started: {program}"),
        Refusal::NotRun { program, .. } => format!("not run: {program}"),
        Refusal::NotDuckDb2 { version } => format!("version: {version}"),
        Refusal::Unreadable(_) => "unreadable".to_string(),
    }
}

/// Whether the no-DuckDB warning for `cause` is due at `now`, given the last one `said`
/// and when: when none was said, the cause changed, or `lifetime` has passed since.
fn no_duckdb_warning_due(
    said: Option<&(String, std::time::Instant)>,
    cause: &str,
    now: std::time::Instant,
    lifetime: std::time::Duration,
) -> bool {
    match said {
        None => true,
        Some((last, at)) => last != cause || now.saturating_duration_since(*at) >= lifetime,
    }
}

/// [`no_tokenizer_warning`] for the DuckDB arc runs, when its tokenizer does not answer.
#[cfg(not(test))]
fn no_tokenizer_named(duckdb: Option<&std::path::Path>) -> Option<String> {
    let program = resolve_duckdb_program(duckdb).ok()?;
    let error = crate::duckdb_tokens::tokenizer_failure(&program)?;
    let printed = crate::engine::printed_version(&program);
    Some(no_tokenizer_warning(
        &crate::engine::which_duckdb(&program, &printed),
        &error,
    ))
}

/// The lib's tests start no DuckDB, so none is found to lack a tokenizer.
#[cfg(test)]
fn no_tokenizer_named(_duckdb: Option<&std::path::Path>) -> Option<String> {
    None
}

/// The words of the warning for a DuckDB, named by `which`, whose tokenizer does not answer,
/// saying `error`.
pub(crate) fn no_tokenizer_warning(which: &str, error: &str) -> String {
    format!(
        "{} The asset graph is arc's own reading of the SQL instead. {}",
        crate::engine::no_tokenizer_cause(which, error),
        crate::engine::release_install_fix()
    )
}

/// The words of [`warn_once_no_duckdb`]'s warning.
pub(crate) fn no_duckdb_warning(reason: &str) -> String {
    format!(
        "the asset graph is arc's own reading of the SQL, because no DuckDB 2 answered \
         ({reason})"
    )
}

/// DuckDB's reading of a step, with sqlparser-rs reading each statement DuckDB's reading
/// cannot: one of a form the reader does not frame, one holding a query DuckDB gives no
/// tree for, and one DuckDB cannot parse. What DuckDB's words made certain is kept beside
/// sqlparser-rs's reading; a statement sqlparser-rs cannot parse either reads nothing else,
/// and is listed in [`StepSql::unread`].
#[cfg(test)]
fn duckdb_step(reading: &duckdb_lineage::StepReading) -> StepSql {
    duckdb_step_named(reading, Naming::plain())
}

/// [`duckdb_step`], naming tables by `naming`.
fn duckdb_step_named(reading: &duckdb_lineage::StepReading, naming: Naming) -> StepSql {
    let mut step = StepSql::default();
    for (n, statement) in reading.statements.iter().enumerate() {
        let mut assets = duckdb_statement_named(statement, naming);
        let mut read_by = ReadBy::DuckDb;
        // A statement-level `PIVOT` returns rows, so it is a query here too. `EXPLAIN`
        // (with or without `ANALYZE`) and `PREPARE ... AS` cannot be wrapped inside
        // `CREATE TEMP TABLE … AS`.
        let mut is_query = !statement.explained
            && !statement.prepared
            && matches!(
                statement.form,
                duckdb_lineage::Form::Query | duckdb_lineage::Form::Pivot
            );
        if matches!(
            statement.form,
            duckdb_lineage::Form::Unread(_) | duckdb_lineage::Form::NotParsed(_)
        ) {
            match sqlparser_read_with_dialect(&statement.text, &DuckDbDialect {}, naming) {
                Ok(read) => {
                    is_query = !read.is_empty() && read.iter().all(|(_, query)| *query);
                    read.into_iter()
                        .for_each(|(other, _)| merge(&mut assets, other));
                    read_by = ReadBy::Sqlparser;
                }
                Err(_) => {
                    read_by = ReadBy::Nothing;
                    step.unread.push(UnreadStatement {
                        statement: n + 1,
                        line: statement.line,
                    });
                }
            }
        }
        step.statements.push(assets);
        step.read_by.push(read_by);
        step.is_query.push(is_query);
        step.byte_ranges.push(statement.byte_range);
        step.lines.push(statement.line);
    }
    step
}

/// 1-based line number of `byte` in `sql`.
fn line_at(sql: &str, byte: usize) -> usize {
    sql.get(..byte)
        .map_or(1, |prefix| prefix.matches('\n').count() + 1)
}

/// Where a step sqlparser-rs reads is cut into statements: where the DuckDB command line
/// would cut it ([`batched_byte_ranges`]) when `cli_batches`, for a DuckDB step, and where
/// [`cut_statements`] cuts the file as written otherwise, for another engine's.
/// `None` when the command line's batches cannot be placed in `sql`.
fn cut_byte_ranges(
    sql: &str,
    cli_batches: bool,
    dialect: &dyn Dialect,
) -> Option<Vec<(usize, usize)>> {
    if cli_batches {
        batched_byte_ranges(sql)
    } else {
        Some(cut_statements(sql, dialect))
    }
}

/// The ranges [`statement_byte_ranges`] gives, for SQL in `dialect`. Only DuckDB's SQL is cut
/// by its bytes: engines differ in what opens and ends a comment, a string and a name, so
/// another engine's is cut at the tokens sqlparser-rs, which counts its statements, finds. SQL
/// whose tokens cannot be placed, such as a string left open, is cut by its bytes too.
fn cut_statements(sql: &str, dialect: &dyn Dialect) -> Vec<(usize, usize)> {
    if dialect.is::<DuckDbDialect>() {
        return statement_byte_ranges(sql);
    }
    token_byte_ranges(sql, dialect).unwrap_or_else(|| statement_byte_ranges(sql))
}

/// The byte range of each statement of `sql` by sqlparser-rs's tokens in `dialect`: from its
/// first token that is no space or comment to its `;`, or to the end of the code or comment
/// `sql` ends with. One leading byte-order mark is in no statement. MySQL-style version
/// hints (`/*!40101 … */`) are placed whole through [`placed_tokens`].
///
/// `None` when sqlparser-rs cannot tokenise `sql`, when a version hint cannot be closed and
/// placed cleanly, or when two statements share one version hint and cannot be split by
/// bytes.
fn token_byte_ranges(sql: &str, dialect: &dyn Dialect) -> Option<Vec<(usize, usize)>> {
    let text = sql.strip_prefix('\u{feff}').unwrap_or(sql);
    let mark = sql.len() - text.len();
    let tokens = placed_tokens(text, dialect)?;
    let mut ranges = Vec::new();
    let mut start = None;
    for token in &tokens {
        match token.token {
            Token::SemiColon => {
                if let Some(stmt_start) = start.take() {
                    ranges.push((stmt_start, mark + token.end));
                }
            }
            _ if start.is_none() => {
                let stmt_start = mark + token.start;
                if ranges
                    .last()
                    .is_some_and(|&(_, prev_end)| stmt_start < prev_end)
                {
                    return None;
                }
                start = Some(stmt_start);
            }
            _ => {}
        }
    }
    if let Some(stmt_start) = start {
        ranges.push((stmt_start, sql.trim_ascii_end().len()));
    }
    Some(ranges)
}

/// [`statement_byte_ranges`] on each batch the DuckDB command line cuts from `sql`, mapped
/// back to `sql`'s bytes, so a dot command, a `#` line or any other line the command line
/// drops is in no range. `None` when a batch or a statement cannot be placed in `sql`.
fn batched_byte_ranges(sql: &str) -> Option<Vec<(usize, usize)>> {
    let mut ranges = Vec::new();
    for batch in crate::engine::cli_batches_mapped(sql.as_bytes()) {
        // A NUL can cut a character in two, leaving a batch that is not UTF-8.
        let text = String::from_utf8(batch.text).ok()?;
        for (start, end) in statement_byte_ranges(&text) {
            let placed = batch
                .origin
                .at(start)
                .zip(batch.origin.at(end - 1).map(|last| last + 1));
            ranges.push(placed?);
        }
    }
    Some(ranges)
}

/// The ranges [`cut_byte_ranges`] cuts in `sql`, one per statement of a step that has
/// `count`. A cut that counts statements differently from the reader gives none, rather than
/// ranges misaligned with the statements.
fn lexical_ranges(
    sql: &str,
    count: usize,
    cli_batches: bool,
    dialect: &dyn Dialect,
) -> Vec<Option<(usize, usize)>> {
    let ranges = cut_byte_ranges(sql, cli_batches, dialect).unwrap_or_default();
    if ranges.len() == count {
        ranges.into_iter().map(Some).collect()
    } else {
        vec![None; count]
    }
}

/// sqlparser-rs's reading of a DuckDB step: in DuckDB's dialect, cut into statements where
/// the DuckDB command line would cut it. See [`sqlparser_step_with_dialect`].
#[cfg(test)]
fn sqlparser_step(sql: &str) -> StepSql {
    sqlparser_step_with_dialect(sql, &DuckDbDialect {}, true, Naming::plain())
}

/// sqlparser-rs's reading of a step in `dialect`. A step it cannot parse whole is cut where
/// [`cut_byte_ranges`] cuts it and each statement is read alone, so a statement it cannot
/// parse reads nothing and the others are still read.
fn sqlparser_step_with_dialect(
    sql: &str,
    dialect: &dyn Dialect,
    cli_batches: bool,
    naming: Naming,
) -> StepSql {
    let parse_sql = sql.strip_prefix('\u{feff}').unwrap_or(sql);
    if let Ok(read) = sqlparser_read_with_dialect(parse_sql, dialect, naming) {
        let (statements, is_query): (Vec<_>, Vec<_>) = read.into_iter().unzip();
        let byte_ranges = lexical_ranges(sql, statements.len(), cli_batches, dialect);
        let fallback_ranges = if byte_ranges.iter().any(Option::is_none) {
            let r = cut_statements(sql, dialect);
            (r.len() == statements.len()).then_some(r)
        } else {
            None
        };
        // Falls back to byte 0 (line 1) when neither byte-range pass places statement `i`.
        let lines = (0..statements.len())
            .map(|i| {
                let start = byte_ranges[i]
                    .or_else(|| fallback_ranges.as_ref().map(|r| r[i]))
                    .map(|(s, _)| s)
                    .unwrap_or(0);
                line_at(sql, start)
            })
            .collect();
        return StepSql {
            read_by: vec![ReadBy::Sqlparser; statements.len()],
            byte_ranges,
            lines,
            is_query,
            statements,
            ..StepSql::default()
        };
    }
    let mut step = StepSql::default();
    // A step the command line's batches cannot place is still cut where the plain lexical cut
    // cuts it, so no statement goes unread; its statements have no range.
    let (cut, placed) = match cut_byte_ranges(sql, cli_batches, dialect) {
        Some(ranges) => (ranges, true),
        None => (cut_statements(sql, dialect), false),
    };
    for (n, (start, end)) in cut.into_iter().enumerate() {
        let line = line_at(sql, start);
        step.byte_ranges.push(placed.then_some((start, end)));
        step.lines.push(line);
        match sql
            .get(start..end)
            .ok_or_else(Vec::new)
            .and_then(|statement| sqlparser_read_with_dialect(statement, dialect, naming))
        {
            Ok(read) => {
                let mut assets = SqlAssets::default();
                let query = !read.is_empty() && read.iter().all(|(_, query)| *query);
                read.into_iter()
                    .for_each(|(other, _)| merge(&mut assets, other));
                step.statements.push(assets);
                step.read_by.push(ReadBy::Sqlparser);
                step.is_query.push(query);
            }
            Err(_) => {
                step.statements.push(SqlAssets::default());
                step.read_by.push(ReadBy::Nothing);
                step.is_query.push(false);
                step.unread.push(UnreadStatement {
                    statement: n + 1,
                    line,
                });
            }
        }
    }
    step
}

/// sqlparser-rs's reading of each statement of `sql`, or its error when it cannot parse
/// the whole of it. CTE names are filtered out of each statement's `inputs`.
#[cfg(test)]
fn sqlparser_per_statement(sql: &str) -> Result<Vec<SqlAssets>, Vec<String>> {
    sqlparser_read(sql).map(|read| read.into_iter().map(|(assets, _)| assets).collect())
}

/// [`sqlparser_per_statement`], each statement with whether sqlparser-rs parsed it as a query.
#[cfg(test)]
fn sqlparser_read(sql: &str) -> Result<Vec<(SqlAssets, bool)>, Vec<String>> {
    sqlparser_read_with_dialect(sql, &DuckDbDialect {}, Naming::plain())
}

/// [`sqlparser_read`] in `dialect`.
///
/// When sqlparser-rs rejects SQL whose `SELECT` projection list uses syntax it does not
/// parse (such as DuckDB's `COLUMNS(t.* EXCLUDE (k)) AS 'p\0'` in `join-tables`'
/// generated SQL), retries once with each `SELECT` projection list replaced by `1`, so
/// `CREATE`/`INSERT`/`WITH`/`FROM`/`JOIN` clauses still pass through sqlparser-rs's own
/// parser and AST extraction.
fn sqlparser_read_with_dialect(
    sql: &str,
    dialect: &dyn Dialect,
    naming: Naming,
) -> Result<Vec<(SqlAssets, bool)>, Vec<String>> {
    let statements = parse_sql_with_projection_fallback(sql, dialect)?;

    let mut per_statement = Vec::with_capacity(statements.len());
    for stmt in &statements {
        let mut assets = SqlAssets::default();
        extract_from_statement(stmt, &mut assets, naming);
        let is_query = matches!(
            stmt,
            sqlparser::ast::Statement::Query(q) if !crate::connection::query_writes(q)
        ) && assets.form == StatementForm::Query;
        per_statement.push((assets, is_query));
    }
    Ok(per_statement)
}

/// Returns `true` when any statement in `tokens` chains `EXPLAIN`/`DESCRIBE`/`DESC`
/// prefixes (`EXPLAIN ANALYZE EXPLAIN …`, `DESCRIBE DESCRIBE …`). `sqlparser`'s
/// `parse_explain` recurses through `parse_statement` without decrementing its
/// recursion counter before rejecting nested explains, so deep chains can overflow the
/// thread stack.
fn has_chained_explain(tokens: &[TokenWithSpan]) -> bool {
    let skip_ws = |mut i: usize| -> usize {
        while i < tokens.len() && matches!(tokens[i].token, Token::Whitespace(_)) {
            i += 1;
        }
        i
    };
    let is_explain_kw = |tok: &Token| -> Option<Keyword> {
        match unquoted_keyword(tok, false) {
            Some(kw @ (Keyword::EXPLAIN | Keyword::DESCRIBE | Keyword::DESC)) => Some(kw),
            _ => None,
        }
    };

    let mut i = 0;
    while i < tokens.len() {
        i = skip_ws(i);
        if i >= tokens.len() {
            break;
        }
        let mut depth = 0usize;
        while i < tokens.len() {
            let Some(kw) = is_explain_kw(&tokens[i].token) else {
                break;
            };
            depth += 1;
            i = skip_ws(i + 1);
            if kw == Keyword::EXPLAIN && i < tokens.len() && tokens[i].token == Token::LParen {
                let mut parens = 0usize;
                while i < tokens.len() {
                    match tokens[i].token {
                        Token::LParen => parens += 1,
                        Token::RParen => {
                            parens = parens.saturating_sub(1);
                            if parens == 0 {
                                i += 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
                i = skip_ws(i);
            } else if i < tokens.len()
                && unquoted_keyword(&tokens[i].token, false) == Some(Keyword::QUERY)
            {
                let next = skip_ws(i + 1);
                if next < tokens.len()
                    && unquoted_keyword(&tokens[next].token, false) == Some(Keyword::PLAN)
                {
                    i = skip_ws(next + 1);
                }
            } else if i < tokens.len()
                && unquoted_keyword(&tokens[i].token, false) == Some(Keyword::ESTIMATE)
            {
                i = skip_ws(i + 1);
            } else {
                if i < tokens.len()
                    && unquoted_keyword(&tokens[i].token, false) == Some(Keyword::ANALYZE)
                {
                    i = skip_ws(i + 1);
                }
                if i < tokens.len()
                    && unquoted_keyword(&tokens[i].token, false) == Some(Keyword::VERBOSE)
                {
                    i = skip_ws(i + 1);
                }
                if i < tokens.len()
                    && unquoted_keyword(&tokens[i].token, false) == Some(Keyword::FORMAT)
                {
                    i = skip_ws(i + 1);
                    if i < tokens.len() && !matches!(tokens[i].token, Token::SemiColon | Token::EOF)
                    {
                        i = skip_ws(i + 1);
                    }
                }
            }
            if depth > 2
                || (depth >= 2
                    && i < tokens.len()
                    && !matches!(tokens[i].token, Token::SemiColon | Token::EOF))
            {
                return true;
            }
        }
        while i < tokens.len() && tokens[i].token != Token::SemiColon {
            i += 1;
        }
        if i < tokens.len() {
            i += 1;
        }
    }
    false
}

/// Tokenises `sql` in `dialect`, rejects chained `EXPLAIN`/`DESCRIBE`/`DESC` prefixes
/// before `sqlparser`'s `parse_explain` can recurse past the thread stack, and parses
/// the statements.
pub(crate) fn parse_sql_guarded(
    dialect: &dyn Dialect,
    sql: &str,
) -> Result<Vec<Statement>, sqlparser::parser::ParserError> {
    let tokens = Tokenizer::new(dialect, sql).tokenize_with_location()?;
    if has_chained_explain(&tokens) {
        return Err(sqlparser::parser::ParserError::ParserError(
            "Explain must be root of the plan".to_string(),
        ));
    }
    let mut parser = Parser::new(dialect).with_tokens_with_locations(tokens);
    let statements = parser.parse_statements()?;
    // sqlparser stops without an error when a statement-level `END` token follows a
    // statement (e.g. T-SQL `SELECT ... END CONVERSATION ... DELETE ...`), silently
    // dropping the remaining tokens. Require that the parser consumed all input.
    if parser.peek_token().token != Token::EOF {
        return Err(sqlparser::parser::ParserError::ParserError(format!(
            "unexpected trailing token: {}",
            parser.peek_token().token
        )));
    }
    Ok(statements)
}

/// Parses `sql` in `dialect`, retrying once with `SELECT` projection lists replaced by `1`
/// when the full parse fails. Returns the original parser error if neither parse succeeds.
fn parse_sql_with_projection_fallback(
    sql: &str,
    dialect: &dyn Dialect,
) -> Result<Vec<Statement>, Vec<String>> {
    let tokens = Tokenizer::new(dialect, sql)
        .tokenize_with_location()
        .map_err(|err| vec![err.to_string()])?;
    if has_chained_explain(&tokens) {
        return Err(vec!["Explain must be root of the plan".to_string()]);
    }
    let err = match Parser::new(dialect)
        .with_tokens_with_locations(tokens.clone())
        .parse_statements()
    {
        Ok(statements) => return Ok(statements),
        Err(err) => err,
    };
    let plain_tokens: Vec<Token> = tokens.into_iter().map(|t| t.token).collect();
    let Some(rewritten) =
        elide_select_projections(&plain_tokens, dialect.supports_from_first_select())
    else {
        return Err(vec![err.to_string()]);
    };
    Parser::new(dialect)
        .with_tokens(rewritten)
        .parse_statements()
        .map_err(|_| vec![err.to_string()])
}

/// Opening delimiters tracked while scanning a `SELECT` projection list so a nested `FROM`
/// (`EXTRACT(YEAR FROM d)`, `TRIM(' ' FROM s)`, `(SELECT … FROM …)`) never ends the outer
/// projection early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delim {
    Paren,
    Bracket,
    Brace,
}

fn open_delim(token: &Token) -> Option<Delim> {
    match token {
        Token::LParen => Some(Delim::Paren),
        Token::LBracket => Some(Delim::Bracket),
        Token::LBrace => Some(Delim::Brace),
        _ => None,
    }
}

fn close_delim(token: &Token) -> Option<Delim> {
    match token {
        Token::RParen => Some(Delim::Paren),
        Token::RBracket => Some(Delim::Bracket),
        Token::RBrace => Some(Delim::Brace),
        _ => None,
    }
}

fn unquoted_keyword(token: &Token, prev_is_period: bool) -> Option<Keyword> {
    if prev_is_period {
        return None;
    }
    match token {
        Token::Word(w) if w.quote_style.is_none() && w.keyword != Keyword::NoKeyword => {
            Some(w.keyword)
        }
        _ => None,
    }
}

fn slice_is_placeholder(slice: &[Token]) -> bool {
    let mut non_ws = slice.iter().filter(|t| !matches!(t, Token::Whitespace(_)));
    matches!(non_ws.next(), Some(Token::Number(n, false)) if n == "1") && non_ws.next().is_none()
}

/// Finds the token index that ends the projection list after `tokens[select_idx]` (`SELECT`).
///
/// Matches a `FROM` at the `SELECT`'s own nesting level (skipping `IS [NOT] DISTINCT FROM`
/// and dot-qualified `.from`). When `allow_from_first && saw_from`, also matches a clause
/// terminator or statement end for DuckDB's `FROM … SELECT …` form. Returns `None` when the
/// projection is empty, has unbalanced delimiters, or has no `FROM` clause.
fn find_select_projection_end(
    tokens: &[Token],
    select_idx: usize,
    allow_from_first: bool,
    saw_from: bool,
) -> Option<usize> {
    let mut delims: Vec<Delim> = Vec::new();
    let mut non_ws_count = 0usize;
    let mut prev_is_period = false;
    let mut prev_keyword: Option<Keyword> = None;

    for (j, tok) in tokens.iter().enumerate().skip(select_idx + 1) {
        if matches!(tok, Token::Whitespace(_)) {
            continue;
        }
        if !delims.is_empty() {
            if let Some(d) = open_delim(tok) {
                delims.push(d);
            } else if let Some(d) = close_delim(tok)
                && delims.pop() != Some(d)
            {
                return None;
            }
            let kw = unquoted_keyword(tok, prev_is_period);
            prev_is_period = matches!(tok, Token::Period);
            prev_keyword = kw;
            non_ws_count += 1;
            continue;
        }
        if let Some(d) = open_delim(tok) {
            delims.push(d);
            non_ws_count += 1;
            prev_is_period = false;
            prev_keyword = None;
            continue;
        }
        if close_delim(tok).is_some() || matches!(tok, Token::SemiColon | Token::EOF) {
            return (allow_from_first && saw_from && non_ws_count > 0).then_some(j);
        }
        let kw = unquoted_keyword(tok, prev_is_period);
        if let Some(k) = kw {
            if k == Keyword::FROM && prev_keyword != Some(Keyword::DISTINCT) {
                return (non_ws_count > 0).then_some(j);
            }
            if matches!(k, Keyword::INTO | Keyword::VALUES) {
                return None;
            }
            if matches!(
                k,
                Keyword::WHERE
                    | Keyword::GROUP
                    | Keyword::HAVING
                    | Keyword::QUALIFY
                    | Keyword::WINDOW
                    | Keyword::ORDER
                    | Keyword::LIMIT
                    | Keyword::OFFSET
                    | Keyword::FETCH
                    | Keyword::FOR
                    | Keyword::UNION
                    | Keyword::INTERSECT
                    | Keyword::EXCEPT
            ) {
                return (allow_from_first && saw_from && non_ws_count > 0).then_some(j);
            }
        }
        non_ws_count += 1;
        prev_is_period = matches!(tok, Token::Period);
        prev_keyword = kw;
    }

    (delims.is_empty() && allow_from_first && saw_from && non_ws_count > 0).then_some(tokens.len())
}

/// Replaces each `SELECT` projection list that pairs with a `FROM` clause with `1`, leaving
/// `FROM`, `JOIN`, `WITH`, `CREATE`/`INSERT`, `WHERE` and set operations intact. Returns
/// `None` when nothing changed.
fn elide_select_projections(tokens: &[Token], allow_from_first: bool) -> Option<Vec<Token>> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut changed = false;
    let mut from_seen = vec![false];
    let mut prev_is_period = false;
    let mut prev_keyword: Option<Keyword> = None;
    let mut i = 0;

    while i < tokens.len() {
        let tok = &tokens[i];
        if matches!(tok, Token::Whitespace(_)) {
            out.push(tok.clone());
            i += 1;
            continue;
        }
        let kw = unquoted_keyword(tok, prev_is_period);
        if open_delim(tok).is_some() {
            from_seen.push(false);
        } else if close_delim(tok).is_some() {
            if from_seen.len() > 1 {
                from_seen.pop();
            }
        } else if matches!(tok, Token::SemiColon)
            || matches!(
                kw,
                Some(Keyword::UNION | Keyword::INTERSECT | Keyword::EXCEPT)
            )
        {
            *from_seen.last_mut().unwrap() = false;
        } else if kw == Some(Keyword::FROM) && prev_keyword != Some(Keyword::DISTINCT) {
            *from_seen.last_mut().unwrap() = true;
        } else if kw == Some(Keyword::SELECT) {
            let saw_from = *from_seen.last().unwrap();
            if let Some(end_idx) = find_select_projection_end(tokens, i, allow_from_first, saw_from)
            {
                out.push(tok.clone());
                out.push(Token::Whitespace(Whitespace::Space));
                out.push(Token::Number("1".to_string(), false));
                out.push(Token::Whitespace(Whitespace::Space));
                if !slice_is_placeholder(&tokens[i + 1..end_idx]) {
                    changed = true;
                }
                prev_is_period = false;
                prev_keyword = None;
                i = end_idx;
                continue;
            }
        }
        out.push(tok.clone());
        prev_is_period = matches!(tok, Token::Period);
        prev_keyword = kw;
        i += 1;
    }

    changed.then_some(out)
}

/// Whether a target written by `statement` is created or changed.
fn duckdb_output_verb(statement: &duckdb_lineage::Statement, produced: &Relation) -> OutputVerb {
    use duckdb_lineage::Form;
    match (&statement.form, produced) {
        (Form::CreateTable | Form::CreateView, _) => OutputVerb::Create,
        (Form::Copy | Form::ExportDatabase, Relation::File(_)) => OutputVerb::Create,
        (Form::Copy, Relation::Table(_)) => OutputVerb::Change,
        (Form::Alter | Form::Insert | Form::Update | Form::Delete | Form::Merge, _) => {
            OutputVerb::Change
        }
        (Form::Unread(word), _) => match (word.as_str(), produced) {
            ("CREATE", _) => OutputVerb::Create,
            ("COPY" | "EXPORT", Relation::File(_)) => OutputVerb::Create,
            _ => OutputVerb::Change,
        },
        (Form::NotParsed(_), Relation::File(_)) => OutputVerb::Create,
        (Form::NotParsed(_), Relation::Table(_)) => {
            if statement
                .text
                .split_whitespace()
                .next()
                .is_some_and(|w| w.eq_ignore_ascii_case("create"))
            {
                OutputVerb::Create
            } else {
                OutputVerb::Change
            }
        }
        (
            Form::Query
            | Form::Pivot
            | Form::SetVariable
            | Form::Drop
            | Form::CreateIndex
            | Form::NoData,
            _,
        ) => OutputVerb::Change,
        (Form::ExportDatabase, Relation::Table(_)) => OutputVerb::Change,
    }
}

fn duckdb_statement_form(statement: &duckdb_lineage::Statement) -> StatementForm {
    use duckdb_lineage::Form;
    if statement.prepared {
        return StatementForm::Other;
    }
    match &statement.form {
        Form::Query | Form::Pivot => StatementForm::Query,
        Form::SetVariable => StatementForm::Session,
        Form::CreateTable | Form::CreateView => {
            if statement.or_replace {
                StatementForm::CreateOrReplace
            } else {
                StatementForm::Create
            }
        }
        Form::CreateIndex
        | Form::Drop
        | Form::Alter
        | Form::Insert
        | Form::Update
        | Form::Delete
        | Form::Merge => StatementForm::Mutate,
        Form::Copy => {
            if statement.writes_file {
                StatementForm::CopyTo
            } else if statement.session_only {
                StatementForm::Session
            } else {
                StatementForm::Mutate
            }
        }
        Form::ExportDatabase => StatementForm::ExportDatabase,
        Form::NoData => {
            if statement.session_only {
                StatementForm::Session
            } else if statement.is_create {
                if statement.or_replace {
                    StatementForm::CreateOrReplace
                } else {
                    StatementForm::Create
                }
            } else {
                StatementForm::Mutate
            }
        }
        Form::Unread(word) if statement.writes_file => {
            if word == "EXPORT" {
                StatementForm::ExportDatabase
            } else {
                StatementForm::CopyTo
            }
        }
        Form::Unread(_) | Form::NotParsed(_) => StatementForm::Other,
    }
}

/// One statement of DuckDB's reading, through the rules sqlparser's statements pass
/// through. A table is named by its last part, lowercased, as [`object_name_to_string`]
/// names one. A statement the reader could not read keeps what its words made certain.
#[cfg(test)]
fn duckdb_statement(statement: &duckdb_lineage::Statement) -> SqlAssets {
    duckdb_statement_named(statement, Naming::plain())
}

/// [`duckdb_statement`], naming tables by `naming`.
fn duckdb_statement_named(statement: &duckdb_lineage::Statement, naming: Naming) -> SqlAssets {
    let mut assets = SqlAssets {
        form: duckdb_statement_form(statement),
        file_destination: statement.file_destination.clone(),
        has_unresolved_file_write: statement.writes_file && statement.file_destination.is_none(),
        ..SqlAssets::default()
    };
    if statement.form == duckdb_lineage::Form::ExportDatabase {
        let exported_conn = statement.export_database.as_deref().and_then(|db| {
            let alias = db.to_lowercase();
            naming
                .connections
                .get(&alias)
                .map(|target| (alias, target.clone()))
        });
        match exported_conn {
            Some((alias, ConnectionAssetTarget::Remote)) => {
                assets.record_input(format!("{alias}:"), AssetKind::Remote);
            }
            Some((_, ConnectionAssetTarget::LocalFile(path))) => {
                assets.record_input(path, AssetKind::File);
                assets.touches_session_or_catalog = true;
            }
            None => {
                assets.reads_whole_database = true;
            }
        }
    }
    let options: Vec<(String, CopyOptionValue)> = statement
        .options
        .iter()
        .map(|option| (option.name.clone(), duckdb_copy_option(&option.value)))
        .collect();
    for (idx, produced) in statement.produces.iter().enumerate() {
        // ALTER TABLE ... RENAME TO lists the original table first (changed) and the new
        // table name second (created) so downstream mutating steps see the renamed table as
        // created by this step.
        let verb = if statement.form == duckdb_lineage::Form::Alter && idx > 0 {
            OutputVerb::Create
        } else {
            duckdb_output_verb(statement, produced)
        };
        match produced {
            Relation::Table(table) => assets.record_table_output(naming.duckdb_table(table), verb),
            // A file produced by `EXPORT DATABASE` is a directory (or remote URL); one
            // produced by `COPY … TO` is classified from the statement's options.
            Relation::File(path) => {
                let kind = if statement.form == duckdb_lineage::Form::ExportDatabase {
                    if crate::asset_kind::is_remote(path) {
                        AssetKind::Remote
                    } else {
                        AssetKind::Directory
                    }
                } else {
                    match copy_to_target_kind(path, &options) {
                        AssetKind::File if statement.options.iter().any(is_directory_format) => {
                            AssetKind::Directory
                        }
                        kind => kind,
                    }
                };
                assets.record_output(path.clone(), kind, verb)
            }
        }
    }
    for read in &statement.reads {
        match read {
            Relation::Table(table) => {
                if statement.form == duckdb_lineage::Form::CreateIndex {
                    assets
                        .tracks_creates
                        .insert(naming.duckdb_table(table).name);
                } else {
                    assets.record_table_input(naming.duckdb_table(table));
                }
            }
            Relation::File(path) => assets.record_input(path.clone(), read_path_kind(path)),
        }
    }
    for destroyed in &statement.destroys {
        if let Relation::Table(table) = destroyed {
            assets.record_table_destroyed(naming.duckdb_table(table));
        }
    }
    // The function a `CALL` runs is never recorded as a table: `CALL dbgen(sf = 1)` and `CALL
    // pragma_version()` read nothing. A `CALL` of a table macro, which DuckDB also runs, so
    // records nothing for the macro, as a `CALL` did before it was read at all; `SELECT *
    // FROM recent()` still records `recent`. Its tree is `SELECT * FROM f(…)`, so the
    // function is the statement's first call.
    let is_call = statement.form == duckdb_lineage::Form::NoData
        && statement
            .text
            .split_whitespace()
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("call"));
    for (i, call) in statement.calls.iter().enumerate() {
        let mut call = duckdb_call(call);
        if is_call && i == 0 {
            call.name_is_a_table = false;
        }
        record_table_call(&call, &mut assets, naming);
    }
    // DuckDB's reading leaves a `WITH` name out of the reads of the statement it is in scope
    // in; it is the step's own, as sqlparser-rs's reading records it.
    assets.internal.extend(statement.with.iter().cloned());
    if is_session_or_catalog_statement(&statement.text) {
        assets.touches_session_or_catalog = true;
    }
    assets
}

/// A DuckDB `COPY` option's value, as [`copy_to_target_kind`] reads it.
fn duckdb_copy_option(value: &Option<ArgValue>) -> CopyOptionValue {
    match value {
        None => CopyOptionValue::Absent,
        Some(ArgValue::Identifier(word)) if word.eq_ignore_ascii_case("true") => {
            CopyOptionValue::Boolean(true)
        }
        Some(ArgValue::Identifier(word)) if word.eq_ignore_ascii_case("false") => {
            CopyOptionValue::Boolean(false)
        }
        Some(ArgValue::Number(n)) => CopyOptionValue::Number(n.clone()),
        Some(ArgValue::String(s)) => CopyOptionValue::String(s.clone()),
        Some(ArgValue::List(items)) if items.is_empty() => CopyOptionValue::EmptyList,
        Some(_) => CopyOptionValue::Other,
    }
}

/// A DuckDB table function call, as [`record_table_call`] reads it.
fn duckdb_call(call: &TableCall) -> FunctionCall {
    fn paths(value: &ArgValue, out: &mut Vec<String>) {
        match value {
            ArgValue::String(path) => out.push(path.clone()),
            ArgValue::List(items) => items.iter().for_each(|item| paths(item, out)),
            _ => {}
        }
    }
    fn names_something(value: &ArgValue) -> bool {
        match value {
            ArgValue::String(_) | ArgValue::QuotedIdentifier(_) => true,
            ArgValue::List(items) => items.iter().any(names_something),
            ArgValue::Expression { quotes, .. } => *quotes,
            // A query's strings are its own: they name nothing the call reads.
            ArgValue::Query | ArgValue::Number(_) | ArgValue::Identifier(_) => false,
        }
    }
    let mut unnamed_paths = Vec::new();
    for arg in call.args.iter().filter(|arg| arg.name.is_none()) {
        paths(&arg.value, &mut unnamed_paths);
    }
    FunctionCall {
        function: call.function.to_lowercase(),
        paths: unnamed_paths,
        positional: call
            .args
            .iter()
            .filter(|arg| arg.name.is_none())
            .map(|arg| match &arg.value {
                ArgValue::String(text) => Some(text.clone()),
                _ => None,
            })
            .collect(),
        names_something: call.args.iter().any(|arg| names_something(&arg.value)),
        reads_a_query: call
            .args
            .iter()
            .any(|arg| matches!(arg.value, ArgValue::Query)),
        name_is_a_table: true,
    }
}

/// A table function call, as either reader gives it: what [`record_table_call`] reads.
struct FunctionCall {
    /// Lowercased, without a schema.
    function: String,
    /// The strings among its unnamed arguments, and in the lists among them: the paths a
    /// file reader reads.
    paths: Vec<String>,
    /// Each unnamed argument in order: its text when it is one string, else `None`.
    positional: Vec<Option<String>>,
    /// Whether any argument, named or not, holds a string or a quoted identifier at any
    /// depth — the two forms in which a DuckDB call names a table, a file or a query
    /// (`"X"`, `'x.parquet'`, `'SELECT …'`). A call with neither (`recent()`,
    /// `range(10)`, `f(days := 7)`) names nothing arc could be missing.
    names_something: bool,
    /// Whether any argument, named or not, is a parenthesised query:
    /// `summary((SELECT src, dst FROM edges))`. The reader has read that query's tables
    /// as the statement's own, so the call's name is not one.
    reads_a_query: bool,
    /// Whether the function's name may be a table macro's, and so recorded as a table when
    /// nothing else is: false for the function a `CALL` runs.
    name_is_a_table: bool,
}

/// What a table function call reads, by the same rules whichever reader found it.
fn record_table_call(call: &FunctionCall, assets: &mut SqlAssets, naming: Naming) {
    if matches!(
        call.function.as_str(),
        "query" | "query_table" | "json_execute_serialized_sql"
    ) {
        // Dynamic table functions evaluate a SQL string or table name at runtime, so
        // their targets cannot be determined statically.
        assets.dynamic_table_calls = true;
        assets.unread_table_functions.insert(call.function.clone());
    } else if is_file_reader(&call.function) || call.function == "glob" {
        // `read_parquet('x.parquet')` / `read_csv([...])` / `glob('data/*.csv')` etc: the
        // function reads a path — file contents, or, for `glob`, the filenames it lists —
        // so its path literal(s) are file/directory/pattern inputs, not the opaque fn name.
        for path in &call.paths {
            assets.record_input(path.clone(), reader_path_kind(&call.function, path));
        }
    } else if reads_no_table(&call.function) {
        // DuckDB row-generators (`range(…)`, `generate_series(…)`) and catalog
        // introspection functions (`duckdb_columns()`, `duckdb_functions()`,
        // `duckdb_tables()`, `duckdb_secrets()`) produce rows with no backing table at all — there is
        // nothing to record as an input, and none as the fn name either.
        if is_catalog_metadata_fn(&call.function) {
            assets.touches_session_or_catalog = true;
        }
    } else if is_catalog_metadata_fn(&call.function) {
        assets.touches_session_or_catalog = true;
        if call.names_something {
            assets.unread_table_functions.insert(call.function.clone());
        } else if call.name_is_a_table {
            assets.record_input(call.function.clone(), AssetKind::Table);
        }
    } else if let Some(alias) = naming.passthrough_call(call) {
        // `postgres_query('app_db', '...')` sends its query to a declared remote
        // connection: what it reads is on that connection, so the call reads the
        // connection itself, `app_db:`, and is not left unread.
        assets.record_input(format!("{alias}:"), AssetKind::Remote);
    } else if call.names_something {
        // Any other table-valued function whose arguments hold a string or a quoted
        // identifier (an extension's `mlpack_…_train("X", "Y", …)`, `query('…')`): those
        // arguments name tables, files or queries, and arc does not carry the signature
        // that says which. The call records no input — the function's own name is not a
        // table — and is reported as unread instead.
        assets.unread_table_functions.insert(call.function.clone());
    } else if call.reads_a_query {
        // A function called on a query (`onager_pth_dijkstra((SELECT src, dst, w FROM
        // edges))`): the query's tables are what the call reads, and the reader has
        // recorded them. The function's own name is not a table.
    } else if call.name_is_a_table {
        // A table macro (`recent()`), or a function called with numbers and bare names
        // only: record the name itself as the input, as before.
        assets.table_input_parts.insert(vec![call.function.clone()]);
        assets.record_input(call.function.clone(), AssetKind::Table);
    }
}

/// The `[start, end)` byte offset of each top-level statement in `sql`, in source order.
///
/// A lexical splitter (not the AST) that walks the raw bytes so a renderer can slice
/// `sql` and show the exact source of each statement. It splits on top-level `;`,
/// skipping over single-quoted strings, double-quoted identifiers, `--` line comments,
/// `/* … */` block comments, and `$tag$ … $tag$` dollar-quoted bodies so a `;` inside
/// any of those never splits. Comment-only / whitespace-only segments are dropped, so
/// on well-formed SQL the count matches [`read_sql_for_engine`]'s; the caller zips the
/// two and falls back to no ranges if they ever disagree. Ranges are trimmed of leading
/// whitespace/comments and trailing whitespace.
///
/// This is the fallback cut: [`read_sql_for_engine`] places a statement by DuckDB's own tokens when
/// DuckDB answers, and otherwise cuts each batch of the command line with this and maps the
/// ranges back to the file ([`batched_byte_ranges`]).
pub fn statement_byte_ranges(sql: &str) -> Vec<(usize, usize)> {
    let spaced = with_plain_spaces(sql.as_bytes());
    let n = spaced.len();
    let mut ranges = Vec::new();
    let mut seg_start = 0usize;
    let mut i = 0usize;

    while i < n {
        let (end, _) = next_piece(&spaced, i);
        if spaced[i] == b';' {
            // Include the terminating `;` in the range so a rendered slice reads as a
            // complete statement. A `;` with no code before it ends none.
            if let Some((start, _)) = trim_code_span(&spaced, seg_start, i) {
                ranges.push((start, end));
            }
            seg_start = end;
        }
        i = end;
    }
    // The tail after the last `;` (a file need not terminate its final statement).
    if let Some(r) = trim_code_span(&spaced, seg_start, n) {
        ranges.push(r);
    }
    ranges
}

/// `sql` with each unicode space DuckDB's parser reads as a space replaced by one plain
/// space for each of its bytes, so every other byte keeps its place.
fn with_plain_spaces(sql: &[u8]) -> Vec<u8> {
    let (text, copies) = crate::engine::strip_unicode_spaces_copies(sql);
    let mut spaced = vec![b' '; sql.len()];
    for (n, &(to, from)) in copies.iter().enumerate() {
        let run = &text[to..copies.get(n + 1).map_or(text.len(), |next| next.0)];
        spaced[from..from + run.len()].copy_from_slice(run);
    }
    spaced
}

/// Where the piece of SQL that starts at `open` ends, and whether it is a comment. A piece is
/// a comment, a string, a quoted name, a name or keyword, or any other single byte, as
/// DuckDB's tokenizer reads them once the parser has replaced the unicode spaces.
///
/// Every reading of SQL by its bytes goes through this, so they agree on what a `;`, a `--` or
/// a `$` inside a string or a name is.
pub(crate) fn next_piece(bytes: &[u8], open: usize) -> (usize, bool) {
    let next = bytes.get(open + 1);
    match bytes[open] {
        b'-' if next == Some(&b'-') => (skip_line_comment(bytes, open), true),
        b'/' if next == Some(&b'*') => (skip_block_comment(bytes, open), true),
        quote @ (b'\'' | b'"' | b'`') => (skip_string(bytes, open, quote), false),
        b'$' => (skip_dollar_quote(bytes, open).unwrap_or(open + 1), false),
        b if crate::engine::is_tag_byte(b, true) => {
            // A `$` inside a name opens no string.
            let end = bytes[open..]
                .iter()
                .position(|&b| b != b'$' && !crate::engine::is_tag_byte(b, false))
                .map_or(bytes.len(), |len| open + len);
            let escape_string =
                bytes[open..end].eq_ignore_ascii_case(b"e") && bytes.get(end) == Some(&b'\'');
            let end = if escape_string {
                skip_escape_string(bytes, end)
            } else {
                end
            };
            (end, false)
        }
        _ => (open + 1, false),
    }
}

/// Advance past the string of an `E'…'` whose quote is at `open`, where a backslash escapes
/// the byte after it and `''` is a quote. Returns the index just past the closing quote (or
/// the input end if unterminated).
fn skip_escape_string(bytes: &[u8], open: usize) -> usize {
    let mut i = open + 1;
    while let Some(&b) = bytes.get(i) {
        match b {
            b'\\' => i += 2,
            b'\'' if bytes.get(i + 1) != Some(&b'\'') => return i + 1,
            b'\'' => i += 2,
            _ => i += 1,
        }
    }
    bytes.len()
}

/// Advance past a quoted string/identifier opened by `quote` at `open`. Handles the
/// doubled-delimiter escape (`''` / `""`). Returns the index just past the closing quote
/// (or the input end if unterminated).
fn skip_string(bytes: &[u8], open: usize, quote: u8) -> usize {
    let n = bytes.len();
    let mut i = open + 1;
    while i < n {
        if bytes[i] == quote {
            if i + 1 < n && bytes[i + 1] == quote {
                i += 2; // Escaped delimiter — stay inside the string.
            } else {
                return i + 1;
            }
        } else {
            i += 1;
        }
    }
    n
}

/// Advance past a `-- …` line comment, which a carriage return ends as a newline does.
/// Returns the index just past the byte that ends it (or the input end).
fn skip_line_comment(bytes: &[u8], open: usize) -> usize {
    bytes[open..]
        .iter()
        .position(|b| matches!(b, b'\n' | b'\r'))
        .map_or(bytes.len(), |len| open + len + 1)
}

/// Advance past a `/* … */` block comment and those nested in it. Returns the index just
/// past the `*/` that closes it (or the input end).
fn skip_block_comment(bytes: &[u8], open: usize) -> usize {
    let mut depth = 0usize;
    let mut i = open;
    while let Some(b) = bytes.get(i) {
        match (b, bytes.get(i + 1)) {
            (b'/', Some(b'*')) => {
                depth += 1;
                i += 2;
            }
            (b'*', Some(b'/')) => {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    return i;
                }
            }
            _ => i += 1,
        }
    }
    bytes.len()
}

/// If a `$tag$` dollar-quote opens at `open`, return the index just past the matching
/// `$tag$` close (or the input end if unterminated). Returns `None` if `open` is not a
/// valid dollar-quote opener, so the caller treats `$` as an ordinary byte.
fn skip_dollar_quote(bytes: &[u8], open: usize) -> Option<usize> {
    let n = bytes.len();
    // The tag runs from just after the opening `$` to the next `$`.
    let mut j = open + 1;
    while j < n && crate::engine::is_tag_byte(bytes[j], j == open + 1) {
        j += 1;
    }
    if j >= n || bytes[j] != b'$' {
        return None; // Not a `$…$`-delimited opener.
    }
    let tag = &bytes[open..=j]; // The full `$tag$` delimiter, reused to find the close.
    let mut i = j + 1;
    while i < n {
        if bytes[i] == b'$' && bytes[i..].starts_with(tag) {
            return Some(i + tag.len());
        }
        i += 1;
    }
    Some(n)
}

/// Trim `[start, end)` to the code it contains: skip leading whitespace and comments,
/// then drop trailing ASCII whitespace. Returns `None` if the span is empty or made up
/// entirely of whitespace/comments (so blank or comment-only segments are not counted).
fn trim_code_span(bytes: &[u8], start: usize, end: usize) -> Option<(usize, usize)> {
    let mut i = start;
    loop {
        while i < end && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i + 1 < end && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            i = skip_line_comment(bytes, i).min(end);
            continue;
        }
        if i + 1 < end && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i = skip_block_comment(bytes, i).min(end);
            continue;
        }
        break;
    }
    if i >= end {
        return None; // Nothing but whitespace/comments.
    }
    let mut j = end;
    while j > i && bytes[j - 1].is_ascii_whitespace() {
        j -= 1;
    }
    Some((i, j))
}

/// Extract table names and statement form from a single SQL statement.
fn extract_from_statement(stmt: &Statement, assets: &mut SqlAssets, naming: Naming) {
    extract_from_statement_in_scope(stmt, assets, naming, &[]);
}

/// Whether `EXPLAIN (…)` utility options enable `ANALYZE`/`ANALYSE` execution.
fn explain_options_analyze(options: Option<&Vec<UtilityOption>>) -> bool {
    let Some(options) = options else {
        return false;
    };
    options.iter().any(|opt| {
        if !(opt.name.value.eq_ignore_ascii_case("analyze")
            || opt.name.value.eq_ignore_ascii_case("analyse"))
        {
            return false;
        }
        let off = opt.arg.as_ref().is_some_and(|expr| match expr {
            Expr::Value(v) => match &v.value {
                Value::Boolean(b) => !*b,
                Value::Number(n, _) => n == "0",
                Value::SingleQuotedString(s) => matches!(
                    s.to_ascii_lowercase().as_str(),
                    "false" | "0" | "f" | "no" | "n" | "off"
                ),
                _ => false,
            },
            Expr::Identifier(id) => matches!(
                id.value.to_ascii_lowercase().as_str(),
                "false" | "off" | "no" | "n" | "f"
            ),
            _ => false,
        });
        !off
    })
}

fn extract_from_statement_in_scope(
    mut stmt: &Statement,
    assets: &mut SqlAssets,
    naming: Naming,
    scope: &[String],
) {
    // Unwrap EXPLAIN [ANALYZE] iteratively so nested explain nodes cannot recurse.
    // DESCRIBE/DESC <query> is a read-only query; plain EXPLAIN is session-only;
    // EXPLAIN ANALYZE / EXPLAIN (ANALYZE) executes the inner statement.
    while let Statement::Explain {
        describe_alias,
        analyze,
        options,
        statement,
        ..
    } = stmt
    {
        if matches!(
            describe_alias,
            DescribeAlias::Describe | DescribeAlias::Desc
        ) {
            assets.form = StatementForm::Query;
            assets.touches_session_or_catalog = true;
            if let Statement::Query(query) = statement.as_ref() {
                extract_inputs_from_query(query, assets, naming, scope);
            }
            return;
        }
        if *analyze || explain_options_analyze(options.as_ref()) {
            stmt = statement;
        } else {
            assets.form = StatementForm::Session;
            return;
        }
    }
    match stmt {
        // CREATE TABLE foo (...)
        // CREATE [OR REPLACE] TABLE foo AS SELECT ...
        Statement::CreateTable(create) => {
            assets.form = if create.or_replace {
                StatementForm::CreateOrReplace
            } else {
                StatementForm::Create
            };
            assets.record_table_output(naming.object(&create.name), OutputVerb::Create);

            // If it's a CTAS, the query's FROM tables are inputs.
            if let Some(ref query) = create.query {
                extract_inputs_from_query(query, assets, naming, scope);
            }
        }

        // CREATE [OR REPLACE] VIEW foo AS SELECT ...
        Statement::CreateView(CreateView {
            or_replace,
            name,
            query,
            ..
        }) => {
            assets.form = if *or_replace {
                StatementForm::CreateOrReplace
            } else {
                StatementForm::Create
            };
            assets.record_table_output(naming.object(name), OutputVerb::Create);
            extract_inputs_from_query(query, assets, naming, scope);
        }

        // CREATE [OR REPLACE] MACRO / FUNCTION / SCHEMA / SECRET / SEQUENCE / TYPE
        Statement::CreateMacro { or_replace, .. } => {
            assets.form = if *or_replace {
                StatementForm::CreateOrReplace
            } else {
                StatementForm::Create
            };
            assets.touches_session_or_catalog = true;
        }
        Statement::CreateSchema { or_replace, .. } | Statement::CreateSecret { or_replace, .. } => {
            assets.form = if *or_replace {
                StatementForm::CreateOrReplace
            } else {
                StatementForm::Create
            };
        }
        Statement::CreateFunction(cf) => {
            assets.form = if cf.or_replace {
                StatementForm::CreateOrReplace
            } else {
                StatementForm::Create
            };
            assets.touches_session_or_catalog = true;
        }
        Statement::CreateSequence { .. }
        | Statement::CreateType { .. }
        | Statement::CreateDomain(_)
        | Statement::CreateDatabase { .. } => {
            assets.form = StatementForm::Create;
        }

        // INSERT INTO foo SELECT ...
        Statement::Insert(Insert { table, source, .. }) => {
            assets.form = StatementForm::Mutate;
            if let TableObject::TableName(name) = table {
                assets.record_table_output(naming.object(name), OutputVerb::Change);
            }
            if let Some(src) = source {
                extract_inputs_from_query(src.as_ref(), assets, naming, scope);
            }
        }

        // UPDATE target SET ... FROM ... WHERE ...
        Statement::Update(Update {
            table,
            assignments,
            from,
            selection,
            ..
        }) => {
            assets.form = StatementForm::Mutate;
            if let TableFactor::Table { name, .. } = &table.relation {
                assets.record_table_output(naming.object(name), OutputVerb::Change);
            }
            for join in &table.joins {
                extract_inputs_from_table_factor(&join.relation, assets, naming, scope);
            }
            if let Some(
                UpdateTableFromKind::BeforeSet(tables) | UpdateTableFromKind::AfterSet(tables),
            ) = from
            {
                for twj in tables {
                    extract_inputs_from_table_with_joins(twj, assets, naming, scope);
                }
            }
            for assignment in assignments {
                extract_inputs_from_expr(&assignment.value, assets, naming, scope);
            }
            if let Some(expr) = selection {
                extract_inputs_from_expr(expr, assets, naming, scope);
            }
        }

        // DELETE FROM target USING ... WHERE ...
        Statement::Delete(delete) => {
            assets.form = StatementForm::Mutate;
            let from_tables = match &delete.from {
                FromTable::WithFromKeyword(tables) | FromTable::WithoutKeyword(tables) => tables,
            };
            if delete.tables.is_empty() {
                if let Some(first) = from_tables.first() {
                    if let TableFactor::Table { name, .. } = &first.relation {
                        assets.record_table_output(naming.object(name), OutputVerb::Change);
                    }
                    for join in &first.joins {
                        extract_inputs_from_table_factor(&join.relation, assets, naming, scope);
                    }
                }
                for twj in from_tables.iter().skip(1) {
                    extract_inputs_from_table_with_joins(twj, assets, naming, scope);
                }
            } else {
                for name in &delete.tables {
                    assets.record_table_output(naming.object(name), OutputVerb::Change);
                }
                for twj in from_tables {
                    extract_inputs_from_table_with_joins(twj, assets, naming, scope);
                }
            }
            if let Some(using) = &delete.using {
                for twj in using {
                    extract_inputs_from_table_with_joins(twj, assets, naming, scope);
                }
            }
            if let Some(expr) = &delete.selection {
                extract_inputs_from_expr(expr, assets, naming, scope);
            }
        }

        // COPY foo TO 'file.csv'
        // COPY foo FROM 'file.csv'
        Statement::Copy {
            source, to, target, ..
        } => {
            assets.form = if !*to {
                StatementForm::Mutate
            } else if matches!(target, CopyTarget::Stdout) {
                StatementForm::Session
            } else {
                StatementForm::CopyTo
            };
            match source {
                CopySource::Table { table_name, .. } => {
                    // COPY <table> ... — table is the source being read/written
                    match target {
                        CopyTarget::File { filename } if !*to => {
                            // COPY table FROM 'path' — reading the path, loading into the
                            // existing table. The path is one file, or a pattern when it is
                            // a glob, classified as a file reader's path is.
                            assets.record_input(filename.clone(), read_path_kind(filename));
                            assets
                                .record_table_output(naming.object(table_name), OutputVerb::Change);
                        }
                        CopyTarget::File { filename } => {
                            // COPY table TO 'file' — reading the table, producing the file.
                            // The file path is a first-class produced asset (file-path
                            // lineage). Whether that name is one file or a directory of
                            // files is decided by the COPY's own options, which only
                            // DuckDB's reader reads (`copy_to_target_kind`): sqlparser-rs
                            // parses no DuckDB option list, so what it reads is one file.
                            assets.record_table_input(naming.object(table_name));
                            assets.file_destination = Some(filename.clone());
                            assets.record_output(
                                filename.clone(),
                                copy_to_target_kind(filename, &[]),
                                OutputVerb::Create,
                            );
                        }
                        CopyTarget::Stdout => {
                            // COPY table TO STDOUT — reading from the table
                            assets.record_table_input(naming.object(table_name));
                        }
                        CopyTarget::Stdin => {
                            // COPY table FROM STDIN — writing to the table
                            assets
                                .record_table_output(naming.object(table_name), OutputVerb::Change);
                        }
                        _ => {
                            if *to {
                                assets.record_table_input(naming.object(table_name));
                                assets.has_unresolved_file_write = true;
                            }
                        }
                    }
                }
                CopySource::Query(query) => {
                    // COPY (SELECT …) TO 'file' — the query reads its tables and the
                    // COPY produces the file, the same two facts `COPY <table> TO
                    // 'file'` records above, with the target classified the same way.
                    // The parser refuses `COPY (query) FROM`, so a query source is
                    // always a `TO`.
                    extract_inputs_from_query(query, assets, naming, scope);
                    if let CopyTarget::File { filename } = target {
                        assets.file_destination = Some(filename.clone());
                        assets.record_output(
                            filename.clone(),
                            copy_to_target_kind(filename, &[]),
                            OutputVerb::Create,
                        );
                    } else if *to && !matches!(target, CopyTarget::Stdout) {
                        assets.has_unresolved_file_write = true;
                    }
                }
            }
        }

        // CREATE INDEX — makes no table asset and reads no row data, but tracks
        // earlier creators of the indexed table so rebuilds re-run the index step
        Statement::CreateIndex(create_index) => {
            assets.form = StatementForm::Mutate;
            assets
                .tracks_creates
                .insert(naming.object(&create_index.table_name).name);
        }

        // DROP TABLE/VIEW — destructive operation; non-table drops (`DROP INDEX`,
        // `DROP MACRO`, etc.) mutate metadata without destroying a table or view asset.
        Statement::Drop {
            object_type, names, ..
        } => {
            assets.form = StatementForm::Mutate;
            if matches!(
                object_type,
                sqlparser::ast::ObjectType::Table | sqlparser::ast::ObjectType::View
            ) {
                for name in names {
                    assets.record_table_destroyed(naming.object(name));
                }
            } else if matches!(
                object_type,
                sqlparser::ast::ObjectType::Schema | sqlparser::ast::ObjectType::Database
            ) {
                assets.touches_session_or_catalog = true;
            }
        }

        // TRUNCATE TABLE — empties rows, changing the table without dropping it
        Statement::Truncate(truncate) => {
            assets.form = StatementForm::Mutate;
            for target in &truncate.table_names {
                assets.record_table_output(naming.object(&target.name), OutputVerb::Change);
            }
        }

        // ALTER TABLE — modifies the asset (change), and RENAME TO creates the new name
        Statement::AlterTable(AlterTable {
            name, operations, ..
        }) => {
            assets.form = StatementForm::Mutate;
            assets.record_table_output(naming.object(name), OutputVerb::Change);
            for op in operations {
                if let AlterTableOperation::RenameTable { table_name } = op {
                    let new_name = match table_name {
                        RenameTableNameKind::As(n) | RenameTableNameKind::To(n) => n,
                    };
                    assets.record_table_output(naming.object(new_name), OutputVerb::Create);
                }
            }
        }

        // ALTER VIEW — modifies the view (change), new query reads from tables (inputs),
        // and RENAME TO creates the destination view name.
        Statement::AlterView(AlterView {
            name, operation, ..
        }) => {
            assets.form = StatementForm::Mutate;
            assets.record_table_output(naming.object(name), OutputVerb::Change);
            match operation {
                AlterViewOperation::As { query, .. } => {
                    extract_inputs_from_query(query, assets, naming, scope);
                }
                AlterViewOperation::RenameTo { new_name } => {
                    assets.record_table_output(naming.object(new_name), OutputVerb::Create);
                }
                _ => {}
            }
        }

        // MERGE INTO target USING source — target is changed, source/ON/WHEN clauses are read
        Statement::Merge(Merge {
            table,
            source,
            on,
            clauses,
            ..
        }) => {
            assets.form = StatementForm::Mutate;
            if let TableFactor::Table { name, .. } = table {
                assets.record_table_output(naming.object(name), OutputVerb::Change);
            }
            extract_inputs_from_table_factor(source, assets, naming, scope);
            extract_inputs_from_expr(on, assets, naming, scope);
            for clause in clauses {
                if let Some(pred) = &clause.predicate {
                    extract_inputs_from_expr(pred, assets, naming, scope);
                }
                match &clause.action {
                    MergeAction::Update(update) => {
                        if let MergeUpdateKind::Set(assignments) = &update.kind {
                            for assignment in assignments {
                                extract_inputs_from_expr(&assignment.value, assets, naming, scope);
                            }
                        }
                    }
                    MergeAction::Insert(insert) => {
                        if let MergeInsertKind::Values(values) = &insert.kind {
                            for row in &values.rows {
                                for expr in &row.content {
                                    extract_inputs_from_expr(expr, assets, naming, scope);
                                }
                            }
                        }
                    }
                    MergeAction::Delete { .. } | MergeAction::DoNothing { .. } => {}
                }
            }
        }

        // SELECT ... FROM — standalone select (or WITH ... INSERT/UPDATE/DELETE/MERGE,
        // or SELECT ... INTO)
        Statement::Query(query) => {
            assets.form = if matches!(
                query.body.as_ref(),
                sqlparser::ast::SetExpr::Select(select) if select.into.is_some()
            ) {
                StatementForm::Create
            } else {
                StatementForm::Query
            };
            extract_inputs_from_query(query, assets, naming, scope);
            if assets.form == StatementForm::Query && crate::connection::query_writes(query) {
                assets.form = StatementForm::Mutate;
            }
        }

        // Session / transaction control statements that leave no persistent database change.
        Statement::Set(_)
        | Statement::Pragma { .. }
        | Statement::Use(_)
        | Statement::AttachDuckDBDatabase { .. }
        | Statement::AttachDatabase { .. }
        | Statement::DetachDuckDBDatabase { .. } => {
            assets.form = StatementForm::Session;
            assets.touches_session_or_catalog = true;
        }
        Statement::Load { .. }
        | Statement::Install { .. }
        | Statement::StartTransaction { .. }
        | Statement::Commit { .. }
        | Statement::Rollback { .. }
        | Statement::Discard { .. } => {
            assets.form = StatementForm::Session;
        }

        // Read-only introspection queries.
        Statement::ShowTables { .. }
        | Statement::ShowVariable { .. }
        | Statement::ShowColumns { .. }
        | Statement::ShowFunctions { .. }
        | Statement::ShowCreate { .. }
        | Statement::ShowStatus { .. }
        | Statement::ExplainTable { .. } => {
            assets.form = StatementForm::Query;
            assets.touches_session_or_catalog = true;
        }

        Statement::Prepare { statement, .. } => {
            extract_from_statement_in_scope(statement, assets, naming, scope);
            // Keep `PREPARE` as `StatementForm::Other` so steps holding prepared statements
            // remain marked opaque for re-baselining while still surfacing writes and
            // unresolved file destinations.
            assets.form = StatementForm::Other;
        }

        // Other mutating DDL/DML statements. `CALL f(...)` runs a table/procedure
        // function whose arguments can read files or invoke dynamic SQL, while the
        // procedure name itself is never recorded as a table.
        Statement::Comment { .. } => {
            assets.form = StatementForm::Mutate;
        }
        Statement::Call(func) => {
            assets.form = StatementForm::Mutate;
            match &func.args {
                FunctionArguments::List(list) => {
                    record_sqlparser_function_call(
                        &func.name, &list.args, false, assets, naming, scope,
                    );
                }
                FunctionArguments::Subquery(query) => {
                    extract_inputs_from_query(query, assets, naming, scope);
                }
                FunctionArguments::None => {}
            }
        }

        // All other statements — unclassified (`StatementForm::Other`).
        _ => {}
    }
}

/// Extract input table names from a query (SELECT ... FROM ... JOIN ...).
/// Also collects CTE names into `assets.internal` and resolves CTE references against
/// the lexical scope stack so a non-recursive `WITH a AS (SELECT * FROM a)` still
/// records `a` as an input.
fn extract_inputs_from_query(
    query: &sqlparser::ast::Query,
    assets: &mut SqlAssets,
    naming: Naming,
    scope: &[String],
) {
    let mut inner = scope.to_vec();
    if let Some(with) = &query.with {
        for cte in &with.cte_tables {
            let name = cte.alias.name.value.to_lowercase();
            assets.internal.insert(name.clone());
            let mut body_scope = inner.clone();
            if with.recursive {
                body_scope.push(name.clone());
            }
            extract_inputs_from_query(&cte.query, assets, naming, &body_scope);
            inner.push(name);
        }
    }

    extract_inputs_from_set_expr(&query.body, assets, naming, &inner);
    if let Some(order_by) = &query.order_by {
        extract_inputs_from_visit(order_by, assets, naming, &inner);
    }
    if let Some(limit_clause) = &query.limit_clause {
        extract_inputs_from_visit(limit_clause, assets, naming, &inner);
    }
    if let Some(fetch) = &query.fetch {
        extract_inputs_from_visit(fetch, assets, naming, &inner);
    }
}

/// Recursively extract input table names from a set expression.
/// Handles SELECT, UNION/EXCEPT/INTERSECT, nested queries, VALUES, and WITH-prefixed DML.
fn extract_inputs_from_set_expr(
    set_expr: &sqlparser::ast::SetExpr,
    assets: &mut SqlAssets,
    naming: Naming,
    scope: &[String],
) {
    match set_expr {
        sqlparser::ast::SetExpr::Select(select) => {
            if let Some(into) = &select.into {
                if matches!(
                    assets.form,
                    StatementForm::Other | StatementForm::Query | StatementForm::Session
                ) {
                    assets.form = StatementForm::Create;
                }
                for target in &into.targets {
                    match target {
                        Expr::Identifier(ident) => {
                            assets.record_table_output(
                                naming.table(&[ident.value.as_str()]),
                                OutputVerb::Create,
                            );
                        }
                        Expr::CompoundIdentifier(parts) => {
                            let names: Vec<&str> = parts.iter().map(|p| p.value.as_str()).collect();
                            if !names.is_empty() {
                                assets
                                    .record_table_output(naming.table(&names), OutputVerb::Create);
                            }
                        }
                        _ => {}
                    }
                }
            }
            for table in &select.from {
                extract_inputs_from_table_with_joins(table, assets, naming, scope);
            }
            for item in &select.projection {
                extract_inputs_from_visit(item, assets, naming, scope);
            }
            if let Some(selection) = &select.selection {
                extract_inputs_from_expr(selection, assets, naming, scope);
            }
            if let Some(having) = &select.having {
                extract_inputs_from_expr(having, assets, naming, scope);
            }
            if let Some(qualify) = &select.qualify {
                extract_inputs_from_expr(qualify, assets, naming, scope);
            }
            extract_inputs_from_visit(&select.group_by, assets, naming, scope);
        }
        sqlparser::ast::SetExpr::SetOperation { left, right, .. } => {
            extract_inputs_from_set_expr(left, assets, naming, scope);
            extract_inputs_from_set_expr(right, assets, naming, scope);
        }
        sqlparser::ast::SetExpr::Query(query) => {
            extract_inputs_from_query(query, assets, naming, scope);
        }
        sqlparser::ast::SetExpr::Insert(stmt)
        | sqlparser::ast::SetExpr::Update(stmt)
        | sqlparser::ast::SetExpr::Delete(stmt)
        | sqlparser::ast::SetExpr::Merge(stmt) => {
            let enclosing = assets.form;
            extract_from_statement_in_scope(stmt, assets, naming, scope);
            if !matches!(
                enclosing,
                StatementForm::Other | StatementForm::Query | StatementForm::Session
            ) {
                assets.form = enclosing;
            }
        }
        sqlparser::ast::SetExpr::Values(values) => {
            extract_inputs_from_visit(values, assets, naming, scope);
        }
        sqlparser::ast::SetExpr::Table(table) => {
            if let Some(table_name) = &table.table_name {
                if table.schema_name.is_none() && scope.contains(&table_name.value.to_lowercase()) {
                    // Resolves to an in-scope CTE, not an external table.
                } else if let Some(schema_name) = &table.schema_name {
                    assets.record_table_input(
                        naming.table(&[schema_name.value.as_str(), table_name.value.as_str()]),
                    );
                } else {
                    assets.record_table_input(naming.table(&[table_name.value.as_str()]));
                }
            } else {
                assets.has_unhandled_query_node = true;
            }
        }
    }
}

fn extract_inputs_from_table_with_joins(
    twj: &TableWithJoins,
    assets: &mut SqlAssets,
    naming: Naming,
    scope: &[String],
) {
    extract_inputs_from_table_factor(&twj.relation, assets, naming, scope);
    for join in &twj.joins {
        extract_inputs_from_table_factor(&join.relation, assets, naming, scope);
        extract_inputs_from_visit(&join.join_operator, assets, naming, scope);
    }
}

fn extract_inputs_from_expr(expr: &Expr, assets: &mut SqlAssets, naming: Naming, scope: &[String]) {
    extract_inputs_from_visit(expr, assets, naming, scope);
}

fn extract_inputs_from_visit<T: sqlparser::ast::Visit>(
    node: &T,
    assets: &mut SqlAssets,
    naming: Naming<'_>,
    scope: &[String],
) {
    // Visit only top-level subqueries directly owned by `node` without descending into
    // already-handled subqueries, keeping inner `WITH` CTEs scoped to their declaring
    // subquery and avoiding exponential re-traversal of nested subqueries.
    struct TopLevelSubqueryVisitor<'a, 'b> {
        assets: &'a mut SqlAssets,
        naming: Naming<'b>,
        scope: &'a [String],
        query_depth: usize,
    }

    impl sqlparser::ast::Visitor for TopLevelSubqueryVisitor<'_, '_> {
        type Break = ();

        fn pre_visit_query(&mut self, query: &sqlparser::ast::Query) -> ControlFlow<Self::Break> {
            if self.query_depth == 0 {
                extract_inputs_from_query(query, self.assets, self.naming, self.scope);
            }
            self.query_depth += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _query: &sqlparser::ast::Query) -> ControlFlow<Self::Break> {
            self.query_depth -= 1;
            ControlFlow::Continue(())
        }
    }

    let _ = node.visit(&mut TopLevelSubqueryVisitor {
        assets,
        naming,
        scope,
        query_depth: 0,
    });
}

fn record_sqlparser_function_call(
    name: &ObjectName,
    args: &[FunctionArg],
    name_is_a_table: bool,
    assets: &mut SqlAssets,
    naming: Naming,
    scope: &[String],
) {
    let mut paths = Vec::new();
    let mut reads_a_query = false;
    for arg in args {
        if let Some(query) = query_argument(arg) {
            extract_inputs_from_query(query, assets, naming, scope);
            reads_a_query = true;
        } else {
            if let FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) = arg {
                path_literals(expr, &mut paths);
            }
            extract_inputs_from_visit(arg, assets, naming, scope);
        }
    }
    let positional = args
        .iter()
        .filter_map(|arg| match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(v))) => Some(match &v.value {
                Value::SingleQuotedString(text) => Some(text.clone()),
                _ => None,
            }),
            FunctionArg::Unnamed(_) => Some(None),
            _ => None,
        })
        .collect();
    let call = FunctionCall {
        function: object_name_to_string(name),
        paths,
        positional,
        names_something: args_name_something(args),
        reads_a_query,
        name_is_a_table,
    };
    record_table_call(&call, assets, naming);
}

/// Extract a table name from a table factor (FROM clause item).
fn extract_inputs_from_table_factor(
    factor: &TableFactor,
    assets: &mut SqlAssets,
    naming: Naming,
    scope: &[String],
) {
    match factor {
        // A bare table reference, a single-quoted file/URL path, or a table-valued function
        // call (`args: Some`).
        TableFactor::Table { name, args, .. } => match args {
            Some(table_args) => {
                record_sqlparser_function_call(name, &table_args.args, true, assets, naming, scope);
            }
            None => match name.0.last().and_then(|part| part.as_ident()) {
                // `FROM 'data.csv'` names a file DuckDB scans; `FROM "data.csv"` names a table.
                Some(ident) if ident.quote_style == Some('\'') => {
                    assets.record_input(ident.value.clone(), read_path_kind(&ident.value));
                }
                Some(ident) if name.0.len() == 1 && scope.contains(&ident.value.to_lowercase()) => {
                    // Resolves to an in-scope CTE, not an external table.
                }
                _ => assets.record_table_input(naming.object(name)),
            },
        },
        TableFactor::Derived { subquery, .. } => {
            extract_inputs_from_query(subquery, assets, naming, scope);
        }
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => {
            extract_inputs_from_table_with_joins(table_with_joins, assets, naming, scope);
        }
        // PIVOT wraps a source table — extract the inner table as an input.
        TableFactor::Pivot { table, .. } => {
            extract_inputs_from_table_factor(table, assets, naming, scope);
        }
        // UNPIVOT wraps a source table — extract the inner table as an input.
        TableFactor::Unpivot { table, .. } => {
            extract_inputs_from_table_factor(table, assets, naming, scope);
        }
        TableFactor::UNNEST { array_exprs, .. } => {
            for expr in array_exprs {
                extract_inputs_from_expr(expr, assets, naming, scope);
            }
        }
        TableFactor::Function { name, args, .. } => {
            record_sqlparser_function_call(name, args, true, assets, naming, scope);
        }
        // Unhandled table factor variants (TableFunction, MatchRecognize, etc.): fail
        // closed for stored-view expansion and re-baselining rather than silently skipping.
        _ => {
            assets.has_unhandled_query_node = true;
        }
    }
}

/// Convert an ObjectName (potentially qualified: schema.table) to a simple string.
/// Uses the last identifier (the table name itself), lowercased for consistency.
fn object_name_to_string(name: &ObjectName) -> String {
    // ObjectName contains Vec<ObjectNamePart>; take the last part (table name).
    name.0
        .last()
        .and_then(|part| part.as_ident())
        .map(|ident| ident.value.to_lowercase())
        .unwrap_or_default()
}

/// Whether a table-valued function name is a DuckDB file reader whose first argument
/// is a path (or list of paths). Matched case-insensitively against the fn name that
/// [`object_name_to_string`] already lowercased.
fn is_file_reader(fn_name: &str) -> bool {
    const READERS: [&str; 24] = [
        "read_parquet",
        "parquet_scan",
        "read_csv",
        "read_csv_auto",
        "read_json",
        "read_json_auto",
        "read_json_objects",
        "read_ndjson",
        "read_ndjson_auto",
        "read_ndjson_objects",
        "read_text",
        "read_blob",
        "read_xlsx",
        "read_sheet",
        "read_xml",
        "read_yaml",
        "read_dta",
        "read_stat",
        "st_read",
        "read_avro",
        "read_orc",
        "read_arrow",
        "iceberg_scan",
        "delta_scan",
    ];
    READERS.contains(&fn_name)
}

/// Whether a table-valued function name produces rows with no backing table to
/// record — a row-generator (`range`, `generate_series`) or a catalog/introspection
/// function (`duckdb_columns`, `duckdb_extensions`, `duckdb_functions`, `duckdb_tables`,
/// `duckdb_secrets`). Matched case-insensitively against the fn name that [`object_name_to_string`] already
/// lowercased. `glob` is not here: it reads a path pattern, handled alongside
/// [`is_file_reader`] instead.
fn reads_no_table(fn_name: &str) -> bool {
    const NO_TABLE: [&str; 7] = [
        "range",
        "generate_series",
        "duckdb_columns",
        "duckdb_extensions",
        "duckdb_functions",
        "duckdb_tables",
        "duckdb_secrets",
    ];
    NO_TABLE.contains(&fn_name)
}

/// Whether `fn_name` (lowercased, optionally qualified) names a database catalogue
/// metadata function (`duckdb_*`, `pragma_*`, or SQLite's `sqlite_master`/`sqlite_schema`).
fn is_catalog_metadata_fn(fn_name: &str) -> bool {
    let base = fn_name.rsplit('.').next().unwrap_or(fn_name);
    base.starts_with("duckdb_")
        || base.starts_with("pragma_")
        || matches!(
            base,
            "sqlite_master" | "sqlite_schema" | "sqlite_temp_master" | "sqlite_temp_schema"
        )
}

/// Whether a lowercased table path reads database catalogue metadata
/// (`information_schema.*`, `pg_catalog.*`, SQLite's `sqlite_master`/`sqlite_schema`,
/// or DuckDB's unqualified built-in catalogue views `duckdb_*`, `pragma_*`, `pg_*`).
fn is_catalog_metadata_table(parts: &[String]) -> bool {
    if parts.len() >= 2
        && parts[..parts.len() - 1]
            .iter()
            .any(|p| matches!(p.as_str(), "information_schema" | "pg_catalog"))
    {
        return true;
    }
    parts.last().is_some_and(|t| {
        t.starts_with("duckdb_")
            || t.starts_with("pragma_")
            || t.starts_with("pg_")
            || matches!(
                t.as_str(),
                "sqlite_master" | "sqlite_schema" | "sqlite_temp_master" | "sqlite_temp_schema"
            )
    })
}

/// Read the next ASCII keyword of `sql`, lowercased, skipping leading whitespace and
/// `--` / `/* */` SQL comments, returning the keyword and the remaining slice.
fn next_sql_keyword(sql: &str) -> Option<(String, &str)> {
    let mut rest = sql.strip_prefix('\u{feff}').unwrap_or(sql);
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("--") {
            rest = after.split_once('\n').map_or("", |(_, tail)| tail);
        } else if let Some(after) = rest.strip_prefix("/*") {
            rest = after.split_once("*/").map_or("", |(_, tail)| tail);
        } else {
            break;
        }
    }
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    (end > 0).then(|| (rest[..end].to_ascii_lowercase(), &rest[end..]))
}

/// Whether `sql` starts with a DuckDB session/catalogue statement, a `CREATE [OR REPLACE]
/// [TEMP|TEMPORARY|PERSISTENT] MACRO|FUNCTION` definition (whose body can read tables not
/// recorded by DuckDB's `Form::NoData` frame), or `DROP [IF EXISTS] SCHEMA|DATABASE` (which
/// can cascade across tables not listed in `destroys`).
fn is_session_or_catalog_statement(sql: &str) -> bool {
    let Some((kw1, rest1)) = next_sql_keyword(sql) else {
        return false;
    };
    if matches!(
        kw1.as_str(),
        "use" | "set" | "reset" | "attach" | "detach" | "pragma" | "show" | "describe" | "desc"
    ) {
        return true;
    }
    if kw1 == "create" {
        let mut rest = rest1;
        while let Some((kw, next)) = next_sql_keyword(rest) {
            if matches!(kw.as_str(), "macro" | "function") {
                return true;
            }
            if matches!(
                kw.as_str(),
                "or" | "replace" | "temp" | "temporary" | "persistent"
            ) {
                rest = next;
                continue;
            }
            break;
        }
        return false;
    }
    if kw1 != "drop" {
        return false;
    }
    let Some((kw2, rest2)) = next_sql_keyword(rest1) else {
        return false;
    };
    if matches!(kw2.as_str(), "schema" | "database") {
        return true;
    }
    kw2 == "if"
        && next_sql_keyword(rest2).is_some_and(|(kw3, rest3)| {
            kw3 == "exists"
                && next_sql_keyword(rest3)
                    .is_some_and(|(kw4, _)| matches!(kw4.as_str(), "schema" | "database"))
        })
}

/// Whether a table-valued function's arguments hold a string literal or a quoted
/// identifier, at any depth — the two forms in which a DuckDB call names a table, a file
/// or a query (`"X"`, `'x.parquet'`, `'SELECT …'`). A call with neither
/// (`recent()`, `range(10)`, `f(days := 7)`) names nothing arc could be missing.
///
/// A query among the arguments (see [`query_argument`]) is not walked: its strings are
/// its own (`WHERE kind = 'road'`), and its tables are read, not named.
fn args_name_something(args: &[FunctionArg]) -> bool {
    args.iter()
        .filter(|arg| query_argument(arg).is_none())
        .any(arg_names_something)
}

fn arg_names_something(arg: &FunctionArg) -> bool {
    visit_expressions(arg, |expr| {
        let names = match expr {
            Expr::Value(v) => matches!(
                v.value,
                Value::SingleQuotedString(_)
                    | Value::DoubleQuotedString(_)
                    | Value::DollarQuotedString(_)
                    | Value::EscapedStringLiteral(_)
                    | Value::NationalStringLiteral(_)
            ),
            Expr::Identifier(ident) => ident.quote_style.is_some(),
            Expr::CompoundIdentifier(parts) => parts.iter().any(|p| p.quote_style.is_some()),
            _ => false,
        };
        if names {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

/// The query an argument is, when it is one: `(SELECT src, dst FROM edges)`, named or
/// not, and with any parentheses around it. Matches only a direct parenthesised query
/// passed as the argument itself (so `reads_a_query` is set and its string literals stay
/// out of [`args_name_something`]); subqueries nested deeper inside compound argument
/// expressions are still extracted via [`extract_inputs_from_visit`] in
/// [`record_sqlparser_function_call`].
fn query_argument(arg: &FunctionArg) -> Option<&sqlparser::ast::Query> {
    fn query(expr: &Expr) -> Option<&sqlparser::ast::Query> {
        match expr {
            Expr::Subquery(query) => Some(query),
            Expr::Nested(inner) => query(inner),
            _ => None,
        }
    }
    match arg {
        FunctionArg::Named {
            arg: FunctionArgExpr::Expr(expr),
            ..
        }
        | FunctionArg::ExprNamed {
            arg: FunctionArgExpr::Expr(expr),
            ..
        }
        | FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => query(expr),
        _ => None,
    }
}

/// The filesystem-path string literals of a file-reader argument expression.
///
/// Handles a single quoted path (`'x.parquet'`) and a bracketed/`ARRAY` list of them
/// (`['a.json', 'b.json']`) — DuckDB's multi-file glob form. Paths keep their original
/// case (filesystems are case-sensitive); everything else is ignored, so reader options
/// like `format => 'array'` never masquerade as inputs (they arrive as named args, which
/// the caller already skips, but a stray literal is harmless).
fn path_literals(expr: &Expr, paths: &mut Vec<String>) {
    match expr {
        Expr::Value(v) => {
            if let Value::SingleQuotedString(path) = &v.value {
                paths.push(path.clone());
            }
        }
        Expr::Array(array) => {
            for elem in &array.elem {
                path_literals(elem, paths);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests;
