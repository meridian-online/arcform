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
    CreateView, Expr, FromTable, FunctionArg, FunctionArgExpr, InTarget, Insert, Merge,
    MergeAction, MergeInsertKind, MergeUpdateKind, ObjectName, RenameTableNameKind, Statement,
    TableFactor, TableFunctionArgs, TableObject, TableWithJoins, Update, UpdateTableFromKind,
    Value, visit_expressions,
};
use sqlparser::dialect::{
    BigQueryDialect, Dialect, DuckDbDialect, GenericDialect, MySqlDialect, PostgreSqlDialect,
    RedshiftSqlDialect, SQLiteDialect, SnowflakeDialect,
};
use sqlparser::keywords::Keyword;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, Tokenizer, Whitespace};

use crate::asset_kind::AssetKind;
use crate::connection::{ConnectionAssetTarget, ConnectionCatalog};
use crate::duckdb_lineage::{self, ArgValue, Relation, TableCall};

/// Assets discovered from parsing a SQL file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SqlAssets {
    /// Tables/views or files this SQL creates, writes to, or modifies (the union of
    /// `creates` and `changes`).
    pub outputs: BTreeSet<String>,
    /// Tables/views or files this SQL creates (`CREATE TABLE`, `CREATE OR REPLACE`,
    /// `CREATE VIEW`, `COPY … TO`).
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
}

/// The in-memory database a `train-linear-model` step attaches for `mlpack` to work in,
/// and detaches at its end. Its tables are gone before the next step, so they are no
/// asset of the Protocol, and a call given only their names leaves nothing unread.
const SCRATCH_DATABASE: &str = "__arc_mlpack";

/// How a statement's table names are recorded: against the Protocol's connections, and
/// whether a table keeps every part of its name.
#[derive(Debug, Clone, Copy)]
struct Naming<'a> {
    /// Connections a qualified name's first part may name.
    connections: &'a ConnectionCatalog,
    /// Keep a table's whole name (`public.orders`), lowercased, rather than its last
    /// part: the reading of a query sent to a connection, whose tables are all on it.
    whole_names: bool,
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
            return TableAsset::on_connection(target, lowered.join("."));
        }
        let scratch = lowered.len() >= 2 && lowered[0] == SCRATCH_DATABASE;
        let name = if self.whole_names {
            lowered.join(".")
        } else {
            lowered.last().cloned().unwrap_or_default()
        };
        TableAsset {
            name,
            kind: AssetKind::Table,
            through: None,
            scratch,
        }
    }

    /// [`Naming::table`] for a name sqlparser-rs parsed.
    fn object(self, name: &ObjectName) -> TableAsset {
        if name.0.last().and_then(|part| part.as_ident()).is_none() {
            return TableAsset {
                name: String::new(),
                kind: AssetKind::Table,
                through: None,
                scratch: false,
            };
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
            "postgres_query" | "mysql_query" | "bigquery_query" | "redshift_query"
            | "athena_query" => (0, ""),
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

/// A table a statement names, as the asset graph records it.
struct TableAsset {
    name: String,
    kind: AssetKind,
    /// The connection-qualified table, when `name` is the database file a local
    /// connection reads.
    through: Option<String>,
    /// Whether it is in [`SCRATCH_DATABASE`], and so not recorded.
    scratch: bool,
}

impl TableAsset {
    /// The table `qualified` (`<alias>.<name>`, lowercased) on a connection that is
    /// `target`: itself, a remote asset, on a remote connection; the database file, with
    /// the table kept beside it, on a local one.
    fn on_connection(target: &ConnectionAssetTarget, qualified: String) -> Self {
        match target {
            ConnectionAssetTarget::Remote => TableAsset {
                name: qualified,
                kind: AssetKind::Remote,
                through: None,
                scratch: false,
            },
            ConnectionAssetTarget::LocalFile(path) => TableAsset {
                name: path.clone(),
                kind: AssetKind::File,
                through: Some(qualified),
                scratch: false,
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

    fn note_through(&mut self, table: &TableAsset) {
        if let Some(qualified) = &table.through {
            self.through_connections
                .entry(table.name.clone())
                .or_default()
                .insert(qualified.clone());
        }
    }

    /// Record a table the statement reads.
    fn record_table_input(&mut self, table: TableAsset) {
        if table.scratch {
            return;
        }
        self.note_through(&table);
        self.record_input(table.name, table.kind);
    }

    /// Record a table the statement writes. A write into a local connection's database
    /// file changes that file, whatever the statement does to the table in it.
    fn record_table_output(&mut self, table: TableAsset, verb: OutputVerb) {
        if table.scratch {
            return;
        }
        self.note_through(&table);
        let verb = if table.kind == AssetKind::File {
            OutputVerb::Change
        } else {
            verb
        };
        self.record_output(table.name, table.kind, verb);
    }

    /// Record a table the statement drops. A drop inside a local connection's database
    /// file changes that file.
    fn record_table_destroyed(&mut self, table: TableAsset) {
        if table.scratch {
            return;
        }
        if table.kind == AssetKind::File {
            self.record_table_output(table, OutputVerb::Change);
        } else {
            self.destroys.insert(table.name);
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

/// Whether a `COPY` option is a `FORMAT` naming one of
/// [`DIRECTORY_WRITING_COPY_FORMATS`], bare or quoted, in any case.
fn is_directory_format(option: &duckdb_lineage::CopyOption) -> bool {
    option.name.eq_ignore_ascii_case("FORMAT")
        && matches!(
            &option.value,
            Some(
                ArgValue::Identifier(format)
                    | ArgValue::QuotedIdentifier(format)
                    | ArgValue::String(format)
            ) if DIRECTORY_WRITING_COPY_FORMATS
                .iter()
                .any(|known| format.eq_ignore_ascii_case(known))
        )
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
    };
    let mut step =
        sqlparser_step_with_dialect(sql, dialect_for_engine(dialect).as_ref(), false, naming);
    for statement in &mut step.statements {
        let read = std::mem::take(statement);
        let mut reads_a_table = false;
        for name in &read.inputs {
            match read.kinds.get(name).copied().unwrap_or(AssetKind::Table) {
                AssetKind::Table => {
                    reads_a_table = true;
                    statement.record_table_input(TableAsset::on_connection(
                        target,
                        format!("{alias}.{name}"),
                    ));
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
    }
    step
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
        "redshift" => Box::new(RedshiftSqlDialect {}),
        "sqlite" | "sqlite3" => Box::new(SQLiteDialect {}),
        "snowflake" => Box::new(SnowflakeDialect {}),
        "mysql" => Box::new(MySqlDialect {}),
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
        // A statement-level `PIVOT` returns rows, so it is a query here too.
        let mut is_query = matches!(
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
/// [`statement_byte_ranges`] cuts the file as written otherwise, for another engine's.
/// `None` when the command line's batches cannot be placed in `sql`.
fn cut_byte_ranges(sql: &str, cli_batches: bool) -> Option<Vec<(usize, usize)>> {
    if cli_batches {
        batched_byte_ranges(sql)
    } else {
        Some(statement_byte_ranges(sql))
    }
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
fn lexical_ranges(sql: &str, count: usize, cli_batches: bool) -> Vec<Option<(usize, usize)>> {
    let ranges = cut_byte_ranges(sql, cli_batches).unwrap_or_default();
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
    if let Ok(read) = sqlparser_read_with_dialect(sql, dialect, naming) {
        let (statements, is_query): (Vec<_>, Vec<_>) = read.into_iter().unzip();
        let byte_ranges = lexical_ranges(sql, statements.len(), cli_batches);
        let fallback_ranges = if byte_ranges.iter().any(Option::is_none) {
            let r = statement_byte_ranges(sql);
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
    let (cut, placed) = match cut_byte_ranges(sql, cli_batches) {
        Some(ranges) => (ranges, true),
        None => (statement_byte_ranges(sql), false),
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
        // Per-statement CTE filtering: a CTE reference is step-internal, not an input.
        let internal: Vec<String> = assets.internal.iter().cloned().collect();
        for cte_name in internal {
            assets.inputs.remove(&cte_name);
        }
        per_statement.push((assets, matches!(stmt, sqlparser::ast::Statement::Query(_))));
    }
    Ok(per_statement)
}

/// Parses `sql` in `dialect`, retrying once with `SELECT` projection lists replaced by `1`
/// when the full parse fails. Returns the original parser error if neither parse succeeds.
fn parse_sql_with_projection_fallback(
    sql: &str,
    dialect: &dyn Dialect,
) -> Result<Vec<Statement>, Vec<String>> {
    let err = match Parser::parse_sql(dialect, sql) {
        Ok(statements) => return Ok(statements),
        Err(err) => err,
    };
    let Ok(tokens) = Tokenizer::new(dialect, sql).tokenize() else {
        return Err(vec![err.to_string()]);
    };
    let Some(rewritten) = elide_select_projections(&tokens, dialect.supports_from_first_select())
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
        (Form::Copy, Relation::File(_)) => OutputVerb::Create,
        (Form::Copy, Relation::Table(_)) => OutputVerb::Change,
        (Form::Alter | Form::Insert | Form::Update | Form::Delete | Form::Merge, _) => {
            OutputVerb::Change
        }
        (Form::Unread(word), _) => match (word.as_str(), produced) {
            ("CREATE", _) => OutputVerb::Create,
            ("COPY", Relation::File(_)) => OutputVerb::Create,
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
    let mut assets = SqlAssets::default();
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
            // The one file a statement produces is a `COPY … TO` target.
            Relation::File(path) => {
                let kind = match copy_to_target_kind(path, &options) {
                    AssetKind::File if statement.options.iter().any(is_directory_format) => {
                        AssetKind::Directory
                    }
                    kind => kind,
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

impl FunctionCall {
    /// Whether every unnamed argument is a string naming a table of [`SCRATCH_DATABASE`].
    fn names_only_scratch(&self) -> bool {
        !self.positional.is_empty()
            && self.positional.iter().all(|arg| {
                arg.as_deref()
                    .and_then(|name| name.strip_prefix(SCRATCH_DATABASE))
                    .is_some_and(|rest| rest.starts_with('.'))
            })
    }
}

/// What a table function call reads, by the same rules whichever reader found it.
fn record_table_call(call: &FunctionCall, assets: &mut SqlAssets, naming: Naming) {
    if is_file_reader(&call.function) || call.function == "glob" {
        // `read_parquet('x.parquet')` / `read_csv([...])` / `glob('data/*.csv')` etc: the
        // function reads a path — file contents, or, for `glob`, the filenames it lists —
        // so its path literal(s) are file/directory/pattern inputs, not the opaque fn name.
        for path in &call.paths {
            assets.record_input(path.clone(), reader_path_kind(&call.function, path));
        }
    } else if reads_no_table(&call.function) {
        // DuckDB row-generators (`range(…)`, `generate_series(…)`) and catalog
        // introspection functions (`duckdb_functions()`, `duckdb_tables()`,
        // `duckdb_secrets()`) produce rows with no backing table at all — there is
        // nothing to record as an input, and none as the fn name either.
    } else if let Some(alias) = naming.passthrough_call(call) {
        // `postgres_query('app_db', '...')` sends its query to a declared remote
        // connection: what it reads is on that connection, so the call reads the
        // connection itself, `app_db:`, and is not left unread.
        assets.record_input(format!("{alias}:"), AssetKind::Remote);
    } else if call.names_only_scratch() {
        // `mlpack_linear_svm_train('__arc_mlpack.main.features', …)`, as arc writes it: the
        // tables it names are the step's own, filled by statements arc has read.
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
    let bytes = sql.as_bytes();
    let n = bytes.len();
    let mut ranges = Vec::new();
    let mut seg_start = 0usize;
    let mut i = 0usize;

    while i < n {
        match bytes[i] {
            b'\'' => i = skip_string(bytes, i, b'\''),
            b'"' => i = skip_string(bytes, i, b'"'),
            b'-' if i + 1 < n && bytes[i + 1] == b'-' => i = skip_line_comment(bytes, i),
            b'/' if i + 1 < n && bytes[i + 1] == b'*' => i = skip_block_comment(bytes, i),
            b'$' => match skip_dollar_quote(bytes, i) {
                Some(j) => i = j,
                None => i += 1,
            },
            b';' => {
                // Include the terminating `;` in the range so a rendered slice reads as a
                // complete statement.
                if let Some(r) = trim_code_span(sql, seg_start, i + 1) {
                    ranges.push(r);
                }
                i += 1;
                seg_start = i;
            }
            _ => i += 1,
        }
    }
    // The tail after the last `;` (a file need not terminate its final statement).
    if let Some(r) = trim_code_span(sql, seg_start, n) {
        ranges.push(r);
    }
    ranges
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

/// Advance past a `-- …` line comment. Returns the index just past the newline (or end).
fn skip_line_comment(bytes: &[u8], open: usize) -> usize {
    let n = bytes.len();
    let mut i = open + 2;
    while i < n && bytes[i] != b'\n' {
        i += 1;
    }
    if i < n { i + 1 } else { n }
}

/// Advance past a `/* … */` block comment. Returns the index just past `*/` (or end).
fn skip_block_comment(bytes: &[u8], open: usize) -> usize {
    let n = bytes.len();
    let mut i = open + 2;
    while i + 1 < n {
        if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            return i + 2;
        }
        i += 1;
    }
    n
}

/// If a `$tag$` dollar-quote opens at `open`, return the index just past the matching
/// `$tag$` close (or the input end if unterminated). Returns `None` if `open` is not a
/// valid dollar-quote opener, so the caller treats `$` as an ordinary byte.
fn skip_dollar_quote(bytes: &[u8], open: usize) -> Option<usize> {
    let n = bytes.len();
    // Tag runs from just after the opening `$` to the next `$`; tags are [A-Za-z0-9_]*.
    let mut j = open + 1;
    while j < n && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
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
fn trim_code_span(sql: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    let bytes = sql.as_bytes();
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

/// Extract table names from a single SQL statement.
fn extract_from_statement(stmt: &Statement, assets: &mut SqlAssets, naming: Naming) {
    match stmt {
        // CREATE TABLE foo (...)
        // CREATE TABLE foo AS SELECT ...
        Statement::CreateTable(create) => {
            assets.record_table_output(naming.object(&create.name), OutputVerb::Create);

            // If it's a CTAS, the query's FROM tables are inputs.
            if let Some(ref query) = create.query {
                extract_inputs_from_query(query, assets, naming);
            }
        }

        // CREATE VIEW foo AS SELECT ...
        Statement::CreateView(CreateView { name, query, .. }) => {
            assets.record_table_output(naming.object(name), OutputVerb::Create);
            extract_inputs_from_query(query, assets, naming);
        }

        // INSERT INTO foo SELECT ...
        Statement::Insert(Insert { table, source, .. }) => {
            if let TableObject::TableName(name) = table {
                assets.record_table_output(naming.object(name), OutputVerb::Change);
            }
            if let Some(src) = source {
                extract_inputs_from_query(src.as_ref(), assets, naming);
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
            if let TableFactor::Table { name, .. } = &table.relation {
                assets.record_table_output(naming.object(name), OutputVerb::Change);
            }
            for join in &table.joins {
                extract_inputs_from_table_factor(&join.relation, assets, naming);
            }
            if let Some(
                UpdateTableFromKind::BeforeSet(tables) | UpdateTableFromKind::AfterSet(tables),
            ) = from
            {
                for twj in tables {
                    extract_inputs_from_table_with_joins(twj, assets, naming);
                }
            }
            for assignment in assignments {
                extract_inputs_from_expr(&assignment.value, assets, naming);
            }
            if let Some(expr) = selection {
                extract_inputs_from_expr(expr, assets, naming);
            }
        }

        // DELETE FROM target USING ... WHERE ...
        Statement::Delete(delete) => {
            let from_tables = match &delete.from {
                FromTable::WithFromKeyword(tables) | FromTable::WithoutKeyword(tables) => tables,
            };
            if delete.tables.is_empty() {
                if let Some(first) = from_tables.first() {
                    if let TableFactor::Table { name, .. } = &first.relation {
                        assets.record_table_output(naming.object(name), OutputVerb::Change);
                    }
                    for join in &first.joins {
                        extract_inputs_from_table_factor(&join.relation, assets, naming);
                    }
                }
                for twj in from_tables.iter().skip(1) {
                    extract_inputs_from_table_with_joins(twj, assets, naming);
                }
            } else {
                for name in &delete.tables {
                    assets.record_table_output(naming.object(name), OutputVerb::Change);
                }
                for twj in from_tables {
                    extract_inputs_from_table_with_joins(twj, assets, naming);
                }
            }
            if let Some(using) = &delete.using {
                for twj in using {
                    extract_inputs_from_table_with_joins(twj, assets, naming);
                }
            }
            if let Some(expr) = &delete.selection {
                extract_inputs_from_expr(expr, assets, naming);
            }
        }

        // COPY foo TO 'file.csv'
        // COPY foo FROM 'file.csv'
        Statement::Copy {
            source, to, target, ..
        } => {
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
                        _ => {}
                    }
                }
                CopySource::Query(query) => {
                    // COPY (SELECT …) TO 'file' — the query reads its tables and the
                    // COPY produces the file, the same two facts `COPY <table> TO
                    // 'file'` records above, with the target classified the same way.
                    // The parser refuses `COPY (query) FROM`, so a query source is
                    // always a `TO`.
                    extract_inputs_from_query(query, assets, naming);
                    if let CopyTarget::File { filename } = target {
                        assets.record_output(
                            filename.clone(),
                            copy_to_target_kind(filename, &[]),
                            OutputVerb::Create,
                        );
                    }
                }
            }
        }

        // CREATE INDEX — makes no table asset and reads no row data, but tracks
        // earlier creators of the indexed table so rebuilds re-run the index step
        Statement::CreateIndex(create_index) => {
            assets
                .tracks_creates
                .insert(naming.object(&create_index.table_name).name);
        }

        // DROP TABLE/VIEW — destructive operation
        Statement::Drop { names, .. } => {
            for name in names {
                assets.record_table_destroyed(naming.object(name));
            }
        }

        // TRUNCATE TABLE — empties rows, changing the table without dropping it
        Statement::Truncate(truncate) => {
            for target in &truncate.table_names {
                assets.record_table_output(naming.object(&target.name), OutputVerb::Change);
            }
        }

        // ALTER TABLE — modifies the asset (change), and RENAME TO creates the new name
        Statement::AlterTable(AlterTable {
            name, operations, ..
        }) => {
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

        // ALTER VIEW — modifies the view (change), new query reads from tables (inputs)
        Statement::AlterView(AlterView {
            name, operation, ..
        }) => {
            assets.record_table_output(naming.object(name), OutputVerb::Change);
            if let AlterViewOperation::As { query, .. } = operation {
                extract_inputs_from_query(query, assets, naming);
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
            if let TableFactor::Table { name, .. } = table {
                assets.record_table_output(naming.object(name), OutputVerb::Change);
            }
            extract_inputs_from_table_factor(source, assets, naming);
            extract_inputs_from_expr(on, assets, naming);
            for clause in clauses {
                if let Some(pred) = &clause.predicate {
                    extract_inputs_from_expr(pred, assets, naming);
                }
                match &clause.action {
                    MergeAction::Update(update) => {
                        if let MergeUpdateKind::Set(assignments) = &update.kind {
                            for assignment in assignments {
                                extract_inputs_from_expr(&assignment.value, assets, naming);
                            }
                        }
                    }
                    MergeAction::Insert(insert) => {
                        if let MergeInsertKind::Values(values) = &insert.kind {
                            for row in &values.rows {
                                for expr in &row.content {
                                    extract_inputs_from_expr(expr, assets, naming);
                                }
                            }
                        }
                    }
                    MergeAction::Delete { .. } | MergeAction::DoNothing { .. } => {}
                }
            }
        }

        // SELECT ... FROM — standalone select, extract inputs
        Statement::Query(query) => {
            extract_inputs_from_query(query, assets, naming);
        }

        // All other statements — no asset extraction
        _ => {}
    }
}

/// Extract input table names from a query (SELECT ... FROM ... JOIN ...).
/// Also collects CTE names into `assets.internal`.
fn extract_inputs_from_query(
    query: &sqlparser::ast::Query,
    assets: &mut SqlAssets,
    naming: Naming,
) {
    extract_inputs_from_set_expr(&query.body, assets, naming);

    // Handle CTEs — they define local names, and their queries read from tables.
    // CTE names are captured in `internal` (step-internal assets).
    if let Some(with) = &query.with {
        for cte in &with.cte_tables {
            // Record the CTE name as an internal asset.
            assets.internal.insert(cte.alias.name.value.to_lowercase());
            // The CTE's body reads from tables — those are real inputs.
            extract_inputs_from_query(&cte.query, assets, naming);
        }
    }
}

/// Recursively extract input table names from a set expression.
/// Handles SELECT, UNION/EXCEPT/INTERSECT, and nested queries.
fn extract_inputs_from_set_expr(
    set_expr: &sqlparser::ast::SetExpr,
    assets: &mut SqlAssets,
    naming: Naming,
) {
    match set_expr {
        sqlparser::ast::SetExpr::Select(select) => {
            for table in &select.from {
                extract_inputs_from_table_with_joins(table, assets, naming);
            }
        }
        sqlparser::ast::SetExpr::SetOperation { left, right, .. } => {
            extract_inputs_from_set_expr(left, assets, naming);
            extract_inputs_from_set_expr(right, assets, naming);
        }
        sqlparser::ast::SetExpr::Query(query) => {
            extract_inputs_from_query(query, assets, naming);
        }
        // Values, Insert, Update, Table — no table references to extract.
        _ => {}
    }
}

fn extract_inputs_from_table_with_joins(
    twj: &TableWithJoins,
    assets: &mut SqlAssets,
    naming: Naming,
) {
    extract_inputs_from_table_factor(&twj.relation, assets, naming);
    for join in &twj.joins {
        extract_inputs_from_table_factor(&join.relation, assets, naming);
    }
}

fn extract_inputs_from_expr(expr: &Expr, assets: &mut SqlAssets, naming: Naming) {
    let _ = visit_expressions(expr, |node| {
        match node {
            Expr::Subquery(query)
            | Expr::In {
                target: InTarget::Subquery(query),
                ..
            }
            | Expr::Exists {
                subquery: query, ..
            } => extract_inputs_from_query(query, assets, naming),
            _ => {}
        }
        ControlFlow::<()>::Continue(())
    });
}

/// Extract a table name from a table factor (FROM clause item).
fn extract_inputs_from_table_factor(factor: &TableFactor, assets: &mut SqlAssets, naming: Naming) {
    match factor {
        // A bare table reference, a single-quoted file/URL path, or a table-valued function
        // call (`args: Some`).
        TableFactor::Table { name, args, .. } => match args {
            Some(table_args) => {
                let mut paths = Vec::new();
                let mut reads_a_query = false;
                for arg in &table_args.args {
                    if let Some(query) = query_argument(arg) {
                        extract_inputs_from_query(query, assets, naming);
                        reads_a_query = true;
                    } else if let FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) = arg {
                        path_literals(expr, &mut paths);
                    }
                }
                let positional = table_args
                    .args
                    .iter()
                    .filter_map(|arg| match arg {
                        FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(v))) => {
                            Some(match &v.value {
                                Value::SingleQuotedString(text) => Some(text.clone()),
                                _ => None,
                            })
                        }
                        FunctionArg::Unnamed(_) => Some(None),
                        _ => None,
                    })
                    .collect();
                let call = FunctionCall {
                    function: object_name_to_string(name),
                    paths,
                    positional,
                    names_something: args_name_something(table_args),
                    reads_a_query,
                    name_is_a_table: true,
                };
                record_table_call(&call, assets, naming);
            }
            None => match name.0.last().and_then(|part| part.as_ident()) {
                // `FROM 'data.csv'` names a file DuckDB scans; `FROM "data.csv"` names a table.
                Some(ident) if ident.quote_style == Some('\'') => {
                    assets.record_input(ident.value.clone(), read_path_kind(&ident.value));
                }
                _ => assets.record_table_input(naming.object(name)),
            },
        },
        TableFactor::Derived { subquery, .. } => {
            extract_inputs_from_query(subquery, assets, naming);
        }
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => {
            extract_inputs_from_table_with_joins(table_with_joins, assets, naming);
        }
        // PIVOT wraps a source table — extract the inner table as an input.
        TableFactor::Pivot { table, .. } => {
            extract_inputs_from_table_factor(table, assets, naming);
        }
        // UNPIVOT wraps a source table — extract the inner table as an input.
        TableFactor::Unpivot { table, .. } => {
            extract_inputs_from_table_factor(table, assets, naming);
        }
        // TableFunction, MatchRecognize, etc. — skip
        _ => {}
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
    const READERS: [&str; 22] = [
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
        "read_xml",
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
/// function (`duckdb_extensions`, `duckdb_functions`, `duckdb_tables`, `duckdb_secrets`). Matched
/// case-insensitively against the fn name that [`object_name_to_string`] already
/// lowercased. `glob` is not here: it reads a path pattern, handled alongside
/// [`is_file_reader`] instead.
fn reads_no_table(fn_name: &str) -> bool {
    const NO_TABLE: [&str; 6] = [
        "range",
        "generate_series",
        "duckdb_extensions",
        "duckdb_functions",
        "duckdb_tables",
        "duckdb_secrets",
    ];
    NO_TABLE.contains(&fn_name)
}

/// Whether a table-valued function's arguments hold a string literal or a quoted
/// identifier, at any depth — the two forms in which a DuckDB call names a table, a file
/// or a query (`"X"`, `'x.parquet'`, `'SELECT …'`). A call with neither
/// (`recent()`, `range(10)`, `f(days := 7)`) names nothing arc could be missing.
///
/// A query among the arguments (see [`query_argument`]) is not walked: its strings are
/// its own (`WHERE kind = 'road'`), and its tables are read, not named.
fn args_name_something(table_args: &TableFunctionArgs) -> bool {
    table_args
        .args
        .iter()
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
/// not, and with any parentheses around it. A query nested deeper in an argument's
/// expression is not one: arc's own reader reads a select's `FROM` and its joins, and
/// not the subqueries an expression holds.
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
mod tests {
    use super::*;
    use crate::duckdb_lineage::recorded_steps;

    /// The no-DuckDB warning is said once for a cause, again when the cause changes, and
    /// again for the same cause once the lifetime has passed.
    #[test]
    fn the_no_duckdb_warning_repeats_on_a_new_cause_or_after_its_lifetime() {
        let lifetime = std::time::Duration::from_millis(30);
        let start = std::time::Instant::now();
        let said = ("not started: duckdb".to_string(), start);
        assert!(no_duckdb_warning_due(
            None,
            "not started: duckdb",
            start,
            lifetime
        ));
        assert!(!no_duckdb_warning_due(
            Some(&said),
            "not started: duckdb",
            start + lifetime / 2,
            lifetime
        ));
        assert!(no_duckdb_warning_due(
            Some(&said),
            "not run: duckdb",
            start + lifetime / 2,
            lifetime
        ));
        assert!(no_duckdb_warning_due(
            Some(&said),
            "not started: duckdb",
            start + lifetime,
            lifetime
        ));
        let not_started = |reason: &str| duckdb_lineage::Refusal::NotStarted {
            program: "duckdb".to_string(),
            reason: reason.to_string(),
        };
        assert_eq!(
            no_duckdb_cause(&not_started("No such file")),
            no_duckdb_cause(&not_started("Permission denied")),
            "the cause is the failure and the program, not the reason"
        );
    }

    /// What the rules make of DuckDB's reading of `sql`, from the answers DuckDB v2.0.1
    /// gave for it: what [`read_sql_for_engine`] reads by default, before the fallback.
    fn read_by_duckdb(sql: &str) -> Vec<SqlAssets> {
        recorded_steps::read(sql)
            .iter()
            .map(duckdb_statement)
            .collect()
    }

    /// What sqlparser-rs reads in `sql`, as one set. The tests of the mapping read with it
    /// directly, so none of them starts a DuckDB.
    fn sqlparser_assets(sql: &str) -> Result<SqlAssets, Vec<String>> {
        let mut assets = SqlAssets::default();
        for statement in sqlparser_per_statement(sql)? {
            merge(&mut assets, statement);
        }
        Ok(assets)
    }

    /// [`read_by_duckdb`], as one set: for the forms sqlparser-rs does not parse. `sql` is
    /// one of the steps DuckDB v2.0.1's answers are recorded for.
    fn duckdb_assets(sql: &str) -> SqlAssets {
        let mut assets = SqlAssets::default();
        for statement in read_by_duckdb(sql) {
            merge(&mut assets, statement);
        }
        assets
    }

    fn read_by_sqlparser(sql: &str) -> Vec<SqlAssets> {
        sqlparser_per_statement(sql).unwrap_or_else(|e| panic!("sqlparser refused {sql:?}: {e:?}"))
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn duckdb_reads_an_asof_join_sqlparser_cannot_parse() {
        let sql = recorded_steps::ASOF;
        assert!(
            sqlparser_per_statement(sql).is_err(),
            "sqlparser parses {sql:?} now; the step no longer shows what the switch is for"
        );
        let read = read_by_duckdb(sql);
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].outputs, set(&["r"]), "{sql}");
        assert_eq!(read[0].inputs, set(&["t", "u"]), "{sql}");
        assert_eq!(read[0].kinds.get("r"), Some(&AssetKind::Table));
    }

    #[test]
    fn table_functions_are_read_by_the_same_rules_under_either_reader() {
        for sql in [
            recorded_steps::READ_XLSX,
            recorded_steps::RANGE,
            recorded_steps::MLPACK,
        ] {
            assert_eq!(read_by_duckdb(sql), read_by_sqlparser(sql), "{sql}");
        }
        let xlsx = &read_by_duckdb(recorded_steps::READ_XLSX)[0];
        assert_eq!(
            xlsx.inputs,
            set(&["build/budget.xlsx"]),
            "read_xlsx reads its file"
        );
        assert_eq!(xlsx.kinds.get("build/budget.xlsx"), Some(&AssetKind::File));
        let range = &read_by_duckdb(recorded_steps::RANGE)[0];
        assert_eq!(range.inputs, set(&[]), "range reads no table");
        assert_eq!(range.unread_table_functions, set(&[]));
        let mlpack = &read_by_duckdb(recorded_steps::MLPACK)[0];
        assert_eq!(
            mlpack.inputs,
            set(&[]),
            "the call names no table arc can read"
        );
        assert_eq!(
            mlpack.unread_table_functions,
            set(&["mlpack_random_forest_train"]),
            "the call is listed for the warning that asks for depends_on: and produces:"
        );
    }

    #[test]
    fn a_table_function_called_on_a_subquery_is_read_by_the_same_rules_under_either_reader() {
        let cases: [(&str, &[&str], &[&str]); 3] = [
            (recorded_steps::SUBQUERY_CALL, &["edges"], &[]),
            // A string inside the subquery is the subquery's own.
            (recorded_steps::SUBQUERY_WITH_STRING, &["edges"], &[]),
            // A string beside it still names something arc does not read.
            (
                recorded_steps::SUBQUERY_BESIDE_STRING,
                &["train"],
                &["my_ext_fit"],
            ),
        ];
        for (sql, reads, unread) in cases {
            let by_duckdb = read_by_duckdb(sql);
            assert_eq!(by_duckdb, read_by_sqlparser(sql), "{sql}");
            assert_eq!(by_duckdb[0].inputs, set(reads), "reads of {sql}");
            assert_eq!(
                by_duckdb[0].unread_table_functions,
                set(unread),
                "unread functions of {sql}"
            );
        }
    }

    /// sqlparser-rs parses a `COPY`'s options only where they are PostgreSQL's, so the
    /// two readers are compared on the one `COPY` here it parses.
    #[test]
    fn duckdb_reads_a_copy_its_target_and_its_options() {
        for (sql, file, kind) in [
            (recorded_steps::COPY_QUERY, "out.csv", AssetKind::File),
            (
                recorded_steps::COPY_PARTITIONED,
                "parts",
                AssetKind::Directory,
            ),
            (
                recorded_steps::COPY_ONE_FILE_PER_THREAD_OFF,
                "one.parquet",
                AssetKind::File,
            ),
        ] {
            let read = read_by_duckdb(sql);
            assert_eq!(read[0].outputs, set(&[file]), "{sql}");
            assert_eq!(read[0].kinds.get(file), Some(&kind), "{sql}");
            assert_eq!(read[0].inputs, set(&["a"]), "{sql}");
        }
        let sql = recorded_steps::COPY_QUERY;
        assert_eq!(read_by_duckdb(sql), read_by_sqlparser(sql), "{sql}");
    }

    #[test]
    fn the_reader_mapping_cases_are_read_by_the_same_rules_under_either_reader() {
        use AssetKind::{File, Pattern, Table};
        // Each step, what it reads with the kind of each, the table it makes, and the
        // table functions it calls that arc cannot read.
        type Case = (
            &'static str,
            &'static [(&'static str, AssetKind)],
            &'static str,
            &'static [&'static str],
        );
        let cases: [Case; 8] = [
            // Each path in a list is a file the reader reads.
            (
                recorded_steps::READ_JSON_LIST,
                &[("a.json", File), ("b.json", File)],
                "j",
                &[],
            ),
            // A named argument's string is an option, not a path.
            (recorded_steps::READ_CSV_NAMED, &[("x.csv", File)], "c", &[]),
            (
                recorded_steps::STRING_ARGUMENT,
                &[("data/in.parquet", File)],
                "p",
                &[],
            ),
            // A call with no string or quoted name is a table macro, read under its name.
            (
                recorded_steps::EXPRESSION_ARGUMENT,
                &[("recent", Table)],
                "w",
                &[],
            ),
            // A string inside an expression, or inside a list, names something the call
            // reads that arc cannot see, so the call is listed and not read as a table.
            (
                recorded_steps::EXPRESSION_WITH_STRING,
                &[],
                "e",
                &["my_ext_fit"],
            ),
            (recorded_steps::LIST_ARGUMENT, &[], "l", &["my_ext_fit"]),
            // A table is named in lower case, quoted or not.
            (
                recorded_steps::MIXED_CASE,
                &[("mytable", Table), ("other", Table)],
                "out",
                &[],
            ),
            (recorded_steps::GLOB, &[("data/*.csv", Pattern)], "d", &[]),
        ];
        for (sql, inputs, output, unread) in cases {
            let read = read_by_duckdb(sql);
            assert_eq!(read, read_by_sqlparser(sql), "{sql}");
            assert_eq!(read.len(), 1, "{sql}");
            let names: Vec<&str> = inputs.iter().map(|(name, _)| *name).collect();
            assert_eq!(read[0].inputs, set(&names), "reads of {sql}");
            for (name, kind) in inputs {
                assert_eq!(read[0].kinds.get(*name), Some(kind), "{name} in {sql}");
            }
            assert_eq!(read[0].outputs, set(&[output]), "produces of {sql}");
            assert_eq!(
                read[0].unread_table_functions,
                set(unread),
                "unread functions of {sql}"
            );
        }
    }

    /// DuckDB 2.0 reads a statement of a bare name as `FROM` that name; sqlparser-rs
    /// cannot parse it, so here DuckDB's reading is the one that holds.
    #[test]
    fn duckdb_reads_a_bare_name_as_a_read_of_that_table() {
        let sql = recorded_steps::BARE_NAME;
        assert!(
            sqlparser_per_statement(sql).is_err(),
            "sqlparser parses {sql:?} now; compare the two readings instead"
        );
        let read = read_by_duckdb(sql);
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].inputs, set(&["tbl"]), "{sql}");
        assert_eq!(read[0].kinds.get("tbl"), Some(&AssetKind::Table));
        assert_eq!(read[0].outputs, set(&[]), "{sql}");
    }

    /// What the default reader makes of `sql`, from the answers DuckDB v2.0.1 gave for it:
    /// DuckDB's reading, with sqlparser-rs reading each statement it cannot.
    fn read_by_default(sql: &str) -> StepSql {
        duckdb_step(&recorded_steps::reading(sql))
    }

    #[test]
    fn duckdb_reads_with_pivot_and_hides_ctes_without_fallback() {
        let ctas = read_by_default(recorded_steps::WITH_PIVOT_CTAS);
        assert_eq!(ctas.read_by, [ReadBy::DuckDb]);
        assert_eq!(ctas.statements.len(), 1);
        assert_eq!(ctas.statements[0].outputs, set(&["installs"]));
        assert_eq!(ctas.statements[0].inputs, set(&["categories"]));
        assert_eq!(ctas.statements[0].internal, set(&["install_counts"]));

        let multi = read_by_default(recorded_steps::WITH_MULTI_CTE_PIVOT);
        assert_eq!(multi.read_by, [ReadBy::DuckDb]);
        assert_eq!(multi.is_query, [true]);
        assert_eq!(multi.statements.len(), 1);
        assert_eq!(multi.statements[0].outputs, set(&[]));
        assert_eq!(multi.statements[0].inputs, set(&["raw"]));
        assert_eq!(multi.statements[0].internal, set(&["a", "b"]));
    }

    #[test]
    fn duckdb_reads_drop_destroys_and_utility_ddl_without_fallback() {
        let drop_tables = read_by_default(recorded_steps::DROP_TABLES_CASCADE);
        assert_eq!(drop_tables.read_by, [ReadBy::DuckDb]);
        assert_eq!(
            drop_tables.statements[0].destroys,
            set(&["naics", "icd10cm"])
        );
        assert!(drop_tables.statements[0].inputs.is_empty());
        assert!(drop_tables.statements[0].outputs.is_empty());

        let drop_view = read_by_default(recorded_steps::DROP_VIEW);
        assert_eq!(drop_view.read_by, [ReadBy::DuckDb]);
        assert_eq!(drop_view.statements[0].destroys, set(&["v"]));

        let drop_macro = read_by_default(recorded_steps::DROP_MACRO);
        assert_eq!(drop_macro.read_by, [ReadBy::DuckDb]);
        assert!(drop_macro.statements[0].destroys.is_empty());

        let utility = read_by_default(recorded_steps::UTILITY_DDL);
        assert_eq!(utility.read_by, vec![ReadBy::DuckDb; 5]);
        assert!(utility.unread.is_empty());
        for stmt in &utility.statements {
            assert!(stmt.inputs.is_empty());
            assert!(stmt.outputs.is_empty());
            assert!(stmt.destroys.is_empty());
        }
    }

    /// `CALL f(args)` reads what its function reads, and `ATTACH` of a URL reads the URL;
    /// `CALL pragma_version()`, `CALL dbgen(sf = 1)` and a local `ATTACH` read nothing: the
    /// function a `CALL` runs is not a table.
    #[test]
    fn call_and_attach_read_what_reaches_a_file() {
        let step = read_by_default(recorded_steps::CALL_AND_ATTACH);
        assert_eq!(step.read_by, vec![ReadBy::DuckDb; 6]);
        assert!(step.unread.is_empty());
        let inputs: Vec<_> = step.statements.iter().map(|s| s.inputs.clone()).collect();
        assert_eq!(
            inputs,
            [
                set(&["https://example.com/a.csv"]),
                set(&[]),
                set(&[]),
                set(&["https://host/db.duckdb"]),
                set(&[]),
                set(&["s3://b/k.duckdb"]),
            ]
        );
        for stmt in &step.statements {
            assert!(stmt.outputs.is_empty(), "{:?}", stmt.outputs);
            assert!(stmt.unread_table_functions.is_empty());
            for input in &stmt.inputs {
                assert_eq!(stmt.kinds.get(input), Some(&AssetKind::Remote), "{input}");
            }
        }
    }

    /// The answer a test gives for DuckDB when a reading must not ask it.
    fn must_not_ask_duckdb(
        _: &str,
    ) -> Result<duckdb_lineage::StepReading, duckdb_lineage::Refusal> {
        panic!("a step of another engine must not be read by DuckDB")
    }

    #[test]
    fn each_engine_name_picks_its_sqlparser_dialect() {
        use sqlparser::dialect::{
            BigQueryDialect, GenericDialect, MySqlDialect, PostgreSqlDialect, RedshiftSqlDialect,
            SQLiteDialect, SnowflakeDialect,
        };
        assert!(dialect_for_engine("postgres").is::<PostgreSqlDialect>());
        assert!(dialect_for_engine("postgresql").is::<PostgreSqlDialect>());
        assert!(dialect_for_engine("PostgreSQL").is::<PostgreSqlDialect>());
        assert!(dialect_for_engine("bigquery").is::<BigQueryDialect>());
        assert!(dialect_for_engine(" BigQuery\n").is::<BigQueryDialect>());
        assert!(dialect_for_engine("redshift").is::<RedshiftSqlDialect>());
        assert!(dialect_for_engine("sqlite").is::<SQLiteDialect>());
        assert!(dialect_for_engine("sqlite3").is::<SQLiteDialect>());
        assert!(dialect_for_engine("snowflake").is::<SnowflakeDialect>());
        assert!(dialect_for_engine("mysql").is::<MySqlDialect>());
        assert!(dialect_for_engine("custom").is::<GenericDialect>());
        assert!(dialect_for_engine("").is::<GenericDialect>());
    }

    #[test]
    fn duckdb_is_named_in_any_case_and_with_spaces_around() {
        for engine in ["duckdb", "DuckDB", " duckdb\n"] {
            assert!(engine_is_duckdb(engine), "{engine:?}");
        }
        for engine in ["postgres", "duck db", "duckdb2", ""] {
            assert!(!engine_is_duckdb(engine), "{engine:?}");
        }
    }

    #[test]
    fn non_duckdb_engines_route_to_matching_sqlparser_dialects() {
        let distinct_on = "SELECT DISTINCT ON (k) k, v::text FROM raw_events";
        let three_parts = "SELECT * FROM `my_project`.`my_dataset`.`orders`";
        let ctas = "CREATE TABLE out AS SELECT * FROM src";
        let cases: &[(&str, &str, &[&str], &[&str])] = &[
            ("postgres", distinct_on, &["raw_events"], &[]),
            ("PostgreSQL", distinct_on, &["raw_events"], &[]),
            ("bigquery", three_parts, &["orders"], &[]),
            ("BigQuery", three_parts, &["orders"], &[]),
            (
                "bigquery",
                "SELECT STRUCT<a INT64, b STRING>(1, 'x') AS s FROM orders",
                &["orders"],
                &[],
            ),
            ("redshift", ctas, &["src"], &["out"]),
            (
                "sqlite",
                "SELECT * FROM [order items]",
                &["order items"],
                &[],
            ),
            (
                "sqlite3",
                "SELECT * FROM [order items]",
                &["order items"],
                &[],
            ),
            (
                "snowflake",
                "SELECT v:a::string FROM events",
                &["events"],
                &[],
            ),
            ("mysql", "SELECT * FROM `orders`", &["orders"], &[]),
            ("custom", ctas, &["src"], &["out"]),
        ];
        for (engine, sql, inputs, outputs) in cases {
            let step = test_reading::with(must_not_ask_duckdb, || read_sql_for_engine(sql, engine));
            assert_eq!(step.read_by, vec![ReadBy::Sqlparser], "{engine}: {sql}");
            assert_eq!(step.statements.len(), 1, "{engine}: {sql}");
            assert_eq!(step.statements[0].inputs, set(inputs), "{engine}: {sql}");
            assert_eq!(step.statements[0].outputs, set(outputs), "{engine}: {sql}");
            assert!(step.unread.is_empty(), "{engine}: {sql}");
            assert_eq!(step.unreadable, None, "{engine}: {sql}");
            assert_eq!(
                step.byte_ranges,
                vec![Some((0, sql.len()))],
                "{engine}: {sql}"
            );
        }
    }

    /// The dialect is the engine's, not one that takes every engine's SQL: a statement only
    /// another engine's dialect parses is read by nothing.
    #[test]
    fn a_non_duckdb_engine_does_not_read_another_engines_sql() {
        let sql = "SELECT * FROM [order items]";
        let step = read_sql_for_engine(sql, "postgres");
        assert_eq!(step.read_by, vec![ReadBy::Nothing]);
        assert_eq!(
            step.unread,
            vec![UnreadStatement {
                statement: 1,
                line: 1
            }]
        );
    }

    #[test]
    fn postgres_hash_operator_keeps_exact_byte_range_without_duckdb_cli_stripping() {
        let sql = "SELECT data #>> '{a,b}' FROM events;";
        let step = read_sql_for_engine(sql, "postgres");
        assert_eq!(step.read_by, vec![ReadBy::Sqlparser]);
        assert_eq!(step.statements[0].inputs, set(&["events"]));
        assert_eq!(step.byte_ranges, vec![Some((0, sql.len()))]);
    }

    /// The DuckDB command line drops a line that starts with `#` or `.`; another engine's SQL
    /// keeps it, so a statement that continues on such a line is read whole and placed whole.
    #[test]
    fn a_non_duckdb_step_keeps_the_lines_the_duckdb_command_line_drops() {
        let sql = "SELECT a\n#>> '{b}' AS b FROM events;\nSELECT t\n.c FROM t;\n";
        let step = read_sql_for_engine(sql, "postgres");
        assert_eq!(step.read_by, vec![ReadBy::Sqlparser; 2]);
        assert_eq!(step.statements[0].inputs, set(&["events"]));
        assert_eq!(step.statements[1].inputs, set(&["t"]));
        let slices: Vec<_> = step
            .byte_ranges
            .iter()
            .map(|r| r.map(|(start, end)| &sql[start..end]))
            .collect();
        assert_eq!(
            slices,
            [
                Some("SELECT a\n#>> '{b}' AS b FROM events;"),
                Some("SELECT t\n.c FROM t;")
            ]
        );
    }

    /// A statement the engine's dialect cannot parse reads nothing, and the others of the
    /// step are still read and placed.
    #[test]
    fn a_non_duckdb_step_is_read_statement_by_statement_when_one_does_not_parse() {
        let sql = "CREATE TABLE a AS SELECT * FROM raw;\nNOT SQL AT ALL;\nSELECT * FROM a;\n";
        let step = read_sql_for_engine(sql, "postgres");
        assert_eq!(
            step.read_by,
            vec![ReadBy::Sqlparser, ReadBy::Nothing, ReadBy::Sqlparser]
        );
        assert_eq!(
            step.unread,
            vec![UnreadStatement {
                statement: 2,
                line: 2
            }]
        );
        assert_eq!(step.statements[0].outputs, set(&["a"]));
        assert_eq!(step.statements[2].inputs, set(&["a"]));
        assert_eq!(
            step.byte_ranges,
            vec![Some((0, 36)), Some((37, 52)), Some((53, 69))]
        );
    }

    #[test]
    fn non_duckdb_engine_never_calls_duckdb_reader() {
        let sql = "CREATE TABLE out AS SELECT * FROM src;";
        let step = test_reading::with(must_not_ask_duckdb, || read_sql_for_engine(sql, "postgres"));
        assert_eq!(step.read_by, vec![ReadBy::Sqlparser]);
        assert_eq!(step.statements[0].outputs, set(&["out"]));
    }

    #[test]
    fn a_duckdb_engine_named_in_another_case_is_read_by_duckdb() {
        let sql = recorded_steps::WITH_PIVOT_CTAS;
        let step = test_reading::with(test_reading::recorded, || {
            read_sql_for_engine(sql, " DuckDB ")
        });
        assert_eq!(step.read_by, [ReadBy::DuckDb]);
    }

    #[test]
    fn a_step_duckdb_did_not_answer_keeps_the_lexical_ranges() {
        let sql = "SELECT 1;\nCREATE TABLE t AS SELECT 2;\n";
        let step = test_reading::with(
            |_| Err(duckdb_lineage::Refusal::Unreadable("no answer".to_string())),
            || read_sql(sql),
        );
        assert_eq!(step.unreadable.as_deref(), Some("no answer"));
        assert_eq!(
            step.byte_ranges,
            [Some((0, 9)), Some((10, 37))],
            "sqlparser-rs read the step, and the ranges are the lexical cut's"
        );
    }

    /// A lib test with no recorded reading reads through `sqlparser_step`, as a step no
    /// DuckDB 2 answered for does.
    #[test]
    fn the_sqlparser_reader_places_ranges_past_the_lines_the_command_line_drops() {
        let sql = ".mode list\n# note\nSELECT 1;\r\n.print x\nSELECT 2;\n";
        let step = read_sql(sql);
        let slices: Vec<_> = step
            .byte_ranges
            .iter()
            .map(|r| r.map(|(start, end)| &sql[start..end]))
            .collect();
        assert_eq!(slices, [Some("SELECT 1;"), Some("SELECT 2;")]);
    }

    #[test]
    fn a_step_the_batches_cannot_place_is_still_read_and_has_no_ranges() {
        // A NUL ends what the command line keeps of its 99-byte chunk, which here ends
        // inside the `\u{e9}`: the second batch is not UTF-8 and cannot be placed.
        let sql = format!(
            "SELECT * FROM t;\nSELECT * FROM u;\n{}\0{}\u{e9};\n",
            "x".repeat(50),
            "y".repeat(47)
        );
        assert_eq!(batched_byte_ranges(&sql), None);
        let step = sqlparser_step(&sql);
        assert_eq!(step.statements.len(), 3, "{step:?}");
        assert!(step.statements[0].inputs.contains("t"));
        assert!(step.statements[1].inputs.contains("u"));
        assert_eq!(step.byte_ranges, [None, None, None]);
    }

    #[test]
    fn lexical_ranges_are_dropped_when_the_cut_counts_statements_differently() {
        assert_eq!(lexical_ranges("SELECT 1; SELECT 2;", 3, true), [None; 3]);
        assert_eq!(
            lexical_ranges("SELECT 1; SELECT 2;", 2, true),
            [Some((0, 9)), Some((10, 19))]
        );
    }

    #[test]
    fn duckdbs_range_for_a_statement_follows_its_tokens() {
        let sql = ".mode list\nSELECT * FROM a;\n";
        let step = read_by_default(sql);
        assert_eq!(
            step.byte_ranges,
            [Some((11, 27))],
            "DuckDB's tokens start the range at SELECT"
        );
        assert_eq!(
            statement_byte_ranges(sql),
            [(0, 27)],
            "the lexical cut of the whole file starts at the dot command"
        );
        assert_eq!(
            sqlparser_step(sql).byte_ranges,
            [Some((11, 27))],
            "the fallback cuts the command line's batches, so it does not"
        );
    }

    #[test]
    fn a_statement_duckdbs_reading_cannot_take_is_read_by_sqlparser() {
        let sql = "SET VARIABLE m = (SELECT max(d) FROM events);\n\
                   SET threads TO 4;\n\
                   FORCE INSTALL spatial;\n\
                   ALTER VIEW u RENAME TO c;\n\
                   CREATE TABLE r AS PIVOT t ON c USING sum(v);";
        let step = read_by_default(sql);
        assert_eq!(
            step.unread,
            [],
            "sqlparser-rs reads each statement DuckDB's cannot"
        );
        let by_sqlparser = read_by_sqlparser("ALTER VIEW u RENAME TO c;");
        assert_eq!(
            step.statements[3], by_sqlparser[0],
            "the ALTER VIEW, which DuckDB's reading does not frame, is sqlparser-rs's reading"
        );
        assert_eq!(step.read_by[3], ReadBy::Sqlparser);
        assert_eq!(step.statements[4].outputs, set(&["r"]));
        assert_eq!(
            step.statements[4].inputs,
            set(&["t"]),
            "the PIVOT DuckDB gives no tree for reads its table"
        );
    }

    #[test]
    fn a_statement_neither_reader_can_read_is_listed_with_its_line() {
        let sql = "SELECT 1;\nCREATE TABL r AS SELECT 1;";
        let step = read_by_default(sql);
        assert_eq!(
            step.unread,
            [UnreadStatement {
                statement: 2,
                line: 2
            }],
            "the statement DuckDB and sqlparser-rs both refuse"
        );
        assert_eq!(step.statements.len(), 2);
        assert_eq!(step.statements[1], SqlAssets::default(), "it reads nothing");
    }

    #[test]
    fn sqlparser_reads_each_statement_of_a_step_it_cannot_parse_whole() {
        let sql = "SELECT * FROM a;\n\n\
                   CREATE TABLE r AS SELECT * EXCLUDE (a) FROM t ASOF LEFT JOIN u USING (k);\n\
                   CREATE TABLE s AS SELECT * FROM b;";
        let step = sqlparser_step(sql);
        let reads: Vec<BTreeSet<String>> =
            step.statements.iter().map(|s| s.inputs.clone()).collect();
        assert_eq!(reads, [set(&["a"]), set(&[]), set(&["b"])]);
        assert_eq!(step.statements[2].outputs, set(&["s"]));
        assert_eq!(
            step.unread,
            [UnreadStatement {
                statement: 2,
                line: 3
            }],
            "the ASOF join sqlparser-rs cannot parse reads nothing and is listed"
        );
    }

    #[test]
    fn a_duckdb_that_cannot_be_asked_leaves_the_step_to_sqlparser() {
        use crate::duckdb_lineage::Refusal;
        let sql = "CREATE TABLE r AS SELECT * FROM t;";
        for refusal in [
            Refusal::NotStarted {
                program: "duckdb".to_string(),
                reason: "No such file".to_string(),
            },
            Refusal::NotRun {
                program: "duckdb".to_string(),
                reason: "exit 1".to_string(),
            },
            Refusal::NotDuckDb2 {
                version: "v1.5.6".to_string(),
            },
        ] {
            let step = from_duckdb(sql, Err(refusal.clone()), None);
            assert_eq!(step, sqlparser_step(sql), "{refusal:?}");
            assert_eq!(step.unreadable, None, "{refusal:?}: no DuckDB 2 answered");
        }
    }

    #[test]
    fn an_answer_that_cannot_be_read_is_named_for_the_step() {
        let sql = "CREATE TABLE r AS SELECT * FROM t;";
        let step = from_duckdb(
            sql,
            Err(crate::duckdb_lineage::Refusal::Unreadable(
                "binder: m".to_string(),
            )),
            None,
        );
        assert_eq!(step.unreadable.as_deref(), Some("binder: m"));
        assert_eq!(step.statements, sqlparser_step(sql).statements);
        assert_eq!(step.read_by, [ReadBy::Sqlparser]);
    }

    #[test]
    fn each_statement_says_which_reader_read_it() {
        let step = read_by_default(
            "SET VARIABLE m = (SELECT max(d) FROM events);\n\
             SET threads TO 4;\n\
             FORCE INSTALL spatial;\n\
             ALTER VIEW u RENAME TO c;\n\
             CREATE TABLE r AS PIVOT t ON c USING sum(v);",
        );
        use ReadBy::{DuckDb, Sqlparser};
        assert_eq!(step.read_by, [DuckDb, DuckDb, DuckDb, Sqlparser, DuckDb]);
        let step = read_by_default("SELECT 1;\nCREATE TABL r AS SELECT 1;");
        assert_eq!(step.read_by, [DuckDb, ReadBy::Nothing]);
    }

    #[test]
    fn the_unread_statement_warning_names_the_step_the_file_and_the_line() {
        let unread = UnreadStatement {
            statement: 2,
            line: 7,
        };
        assert_eq!(
            unread_warning("load", "models/load.sql", &unread),
            "could not read statement 2 of load (models/load.sql:7) \u{2014} treating it as \
             reading nothing"
        );
    }

    #[test]
    fn the_no_tokenizer_warning_names_the_cause_and_the_fix() {
        assert_eq!(
            no_tokenizer_warning(
                "the duckdb on PATH, `/usr/bin/duckdb`, which prints `v2.0.0`,",
                "Catalog Error: Table Function with name sql_tokenize does not exist!"
            ),
            "the duckdb on PATH, `/usr/bin/duckdb`, which prints `v2.0.0`, cannot read SQL into tokens, because \
             it was built without DuckDB's autocomplete extension. arc needs those tokens to \
             check what each SQL step installs. The asset graph is arc's own reading of the SQL \
             instead. Install DuckDB's release build with DuckDB's own installer, pinned to the \
             version arc is tested on: `curl https://install.duckdb.org | DUCKDB_VERSION=2.0.1 \
             sh`, which installs it to ~/.duckdb/cli/2.0.1. Then put ~/.duckdb/cli/2.0.1 first \
             on PATH, or set ARC_DUCKDB_BIN=~/.duckdb/cli/2.0.1/duckdb."
        );
    }

    #[test]
    fn the_no_duckdb_warning_says_whose_reading_the_graph_is() {
        assert_eq!(
            no_duckdb_warning("no such file"),
            "the asset graph is arc's own reading of the SQL, because no DuckDB 2 answered \
             (no such file)"
        );
    }

    // DuckDB reads `1_000` as 1000, which casts to true: measured on v1.5.5,
    // `PER_THREAD_OUTPUT 1_000` wrote a directory, and DuckDB 2.0's tokenizer gives
    // `1_000` as one number. Rust's `f64` parse refuses the separator, so the number is
    // one the rule cannot read, and a value it cannot read leaves the option on.
    #[test]
    fn a_number_the_rule_cannot_read_leaves_per_thread_output_on() {
        let value = duckdb_copy_option(&Some(ArgValue::Number("1_000".to_string())));
        assert_eq!(value, CopyOptionValue::Number("1_000".to_string()));
        assert_eq!(
            copy_to_target_kind("out", &[("PER_THREAD_OUTPUT".to_string(), value)]),
            AssetKind::Directory,
            "PER_THREAD_OUTPUT 1_000 writes a directory"
        );
    }

    // A string outside `TryCastStringBool`'s set is a conversion error in DuckDB, so
    // the statement writes nothing; the rule still answers on, the answer that forces
    // staleness rather than certifying an artifact. Read as off, the step would be
    // taken as writing one file.
    #[test]
    fn a_string_the_cast_refuses_leaves_per_thread_output_on() {
        for s in ["maybe", "", "2", "on"] {
            let value = duckdb_copy_option(&Some(ArgValue::String(s.to_string())));
            assert_eq!(value, CopyOptionValue::String(s.to_string()));
            assert_eq!(
                copy_to_target_kind("out", &[("PER_THREAD_OUTPUT".to_string(), value)]),
                AssetKind::Directory,
                "PER_THREAD_OUTPUT '{s}' is read as on"
            );
        }
    }

    // A value that is not a literal is not something the rule can evaluate, so it
    // leaves the option on: an expression, a bare word other than true or false, and
    // an empty list each reach the arm that answers on.
    #[test]
    fn a_value_the_rule_cannot_evaluate_leaves_per_thread_output_on() {
        let cases = [
            (
                ArgValue::Expression {
                    text: "1 - 1".to_string(),
                    quotes: false,
                },
                CopyOptionValue::Other,
            ),
            (
                ArgValue::Identifier("off".to_string()),
                CopyOptionValue::Other,
            ),
            (ArgValue::List(Vec::new()), CopyOptionValue::EmptyList),
        ];
        for (arg, expected) in cases {
            let value = duckdb_copy_option(&Some(arg));
            assert_eq!(value, expected);
            assert_eq!(
                copy_to_target_kind("out", &[("PER_THREAD_OUTPUT".to_string(), value.clone())]),
                AssetKind::Directory,
                "PER_THREAD_OUTPUT {value:?} is read as on"
            );
        }
    }

    #[test]
    fn a_pivot_joined_to_another_table_is_not_read_as_its_first() {
        let read = read_by_duckdb(recorded_steps::PIVOT_JOIN);
        assert_eq!(read.len(), 1);
        assert_ne!(
            read[0].inputs,
            set(&["t"]),
            "the pivot reads the rows of t and u, and is read as reading t alone"
        );
        assert_eq!(read[0].inputs, set(&[]), "the statement is unread");
    }

    // CREATE TABLE is discovered as an output.
    #[test]
    fn test_create_table_output() {
        let sql = "CREATE TABLE customers (id INT, name TEXT);";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(assets.outputs.contains("customers"));
        assert!(assets.inputs.is_empty());
    }

    // CREATE VIEW is discovered as an output.
    #[test]
    fn test_create_view_output() {
        let sql = "CREATE VIEW active_customers AS SELECT * FROM customers WHERE active = true;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(assets.outputs.contains("active_customers"));
        assert!(assets.inputs.contains("customers"));
    }

    // CREATE TABLE AS SELECT (CTAS) discovers both output and inputs.
    #[test]
    fn test_ctas_output_and_inputs() {
        let sql = "CREATE TABLE summary AS SELECT count(*) AS total FROM orders;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(assets.outputs.contains("summary"));
        assert!(assets.inputs.contains("orders"));
    }

    // Multiple DDL statements in one file.
    #[test]
    fn test_multiple_creates() {
        let sql = "CREATE TABLE foo (id INT);\nCREATE TABLE bar (id INT);\nCREATE VIEW baz AS SELECT * FROM foo;";
        let assets = sqlparser_assets(sql).unwrap();
        assert_eq!(
            assets.outputs,
            BTreeSet::from(["foo".into(), "bar".into(), "baz".into()])
        );
        assert!(assets.inputs.contains("foo"));
    }

    // FROM clause tables are discovered as inputs.
    #[test]
    fn test_from_clause_inputs() {
        let sql = "SELECT * FROM customers;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(assets.inputs.contains("customers"));
        assert!(assets.outputs.is_empty());
    }

    // JOIN tables are discovered as inputs.
    #[test]
    fn test_join_inputs() {
        let sql = "SELECT c.name, o.total FROM customers c JOIN orders o ON c.id = o.customer_id;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(assets.inputs.contains("customers"));
        assert!(assets.inputs.contains("orders"));
    }

    // Subqueries in FROM clause.
    #[test]
    fn test_subquery_inputs() {
        let sql = "SELECT * FROM (SELECT * FROM raw_data) sub;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(assets.inputs.contains("raw_data"));
    }

    // INSERT INTO is discovered as an output.
    #[test]
    fn test_insert_into_output() {
        let sql = "INSERT INTO summary SELECT count(*) FROM customers;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(assets.outputs.contains("summary"));
        assert!(assets.inputs.contains("customers"));
    }

    // COPY TO reads from a table (input).
    #[test]
    fn test_copy_to_file() {
        let sql = "COPY customers TO 'customers.csv';";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(assets.inputs.contains("customers"));
    }

    // Unparseable SQL returns an error (caller treats as opaque).
    #[test]
    fn test_unparseable_sql() {
        let sql = "THIS IS NOT VALID SQL AT ALL %%%";
        let result = sqlparser_assets(sql);
        assert!(result.is_err());
    }

    // UNION ALL discovers inputs from both branches.
    #[test]
    fn test_union_all_inputs() {
        let sql = "SELECT * FROM customers UNION ALL SELECT * FROM archived_customers;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(assets.inputs.contains("customers"));
        assert!(assets.inputs.contains("archived_customers"));
    }

    // CTAS with UNION discovers output and all inputs.
    #[test]
    fn test_ctas_union_inputs() {
        let sql = "CREATE TABLE all_customers AS SELECT * FROM customers UNION ALL SELECT * FROM archived_customers;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(assets.outputs.contains("all_customers"));
        assert!(assets.inputs.contains("customers"));
        assert!(assets.inputs.contains("archived_customers"));
    }

    // EXCEPT discovers inputs from both sides.
    #[test]
    fn test_except_inputs() {
        let sql = "SELECT id FROM customers EXCEPT SELECT id FROM blocklist;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(assets.inputs.contains("customers"));
        assert!(assets.inputs.contains("blocklist"));
    }

    // CTE names go to internal, not inputs.
    #[test]
    fn test_cte_internal_not_inputs() {
        let sql =
            "WITH recent AS (SELECT * FROM orders WHERE date > '2026-01-01') SELECT * FROM recent;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(
            assets.inputs.contains("orders"),
            "real table should be in inputs"
        );
        assert!(
            !assets.inputs.contains("recent"),
            "CTE name should NOT be in inputs"
        );
        assert!(
            assets.internal.contains("recent"),
            "CTE name should be in internal"
        );
    }

    // Edge case: Qualified table names use the last component.
    #[test]
    fn test_qualified_name() {
        let sql = "CREATE TABLE main.customers (id INT);";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(assets.outputs.contains("customers"));
    }

    // Edge case: Empty SQL produces empty assets.
    #[test]
    fn test_empty_sql() {
        // sqlparser may reject empty input, so use a comment-only file
        let sql = "-- just a comment";
        // This may either parse as empty or error — both are acceptable
        let result = sqlparser_assets(sql);
        // An Err is also acceptable — comment-only input is treated as opaque.
        if let Ok(assets) = result {
            assert!(assets.outputs.is_empty());
            assert!(assets.inputs.is_empty());
        }
    }

    // Nested CTEs — both captured in internal.
    #[test]
    fn test_nested_ctes_in_internal() {
        let sql = "WITH a AS (SELECT * FROM raw_data), b AS (SELECT * FROM a) SELECT * FROM b;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(
            assets.internal.contains("a"),
            "CTE 'a' should be in internal"
        );
        assert!(
            assets.internal.contains("b"),
            "CTE 'b' should be in internal"
        );
        assert!(
            assets.inputs.contains("raw_data"),
            "real table should be in inputs"
        );
        assert!(
            !assets.inputs.contains("a"),
            "CTE 'a' should NOT be in inputs"
        );
        assert!(
            !assets.inputs.contains("b"),
            "CTE 'b' should NOT be in inputs"
        );
    }

    // CTE name shadowing a real table — CTE goes to internal, real table stays in inputs.
    #[test]
    fn test_cte_shadows_real_table() {
        let sql = "WITH customers AS (SELECT * FROM raw_customers) SELECT * FROM customers;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(
            assets.internal.contains("customers"),
            "CTE 'customers' should be in internal"
        );
        assert!(
            assets.inputs.contains("raw_customers"),
            "real table should be in inputs"
        );
        assert!(
            !assets.inputs.contains("customers"),
            "CTE 'customers' should NOT be in inputs"
        );
    }

    // DROP TABLE populates destroys.
    #[test]
    fn test_drop_table_destroys() {
        let sql = "DROP TABLE foo;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(
            assets.destroys.contains("foo"),
            "dropped table should be in destroys"
        );
        assert!(assets.outputs.is_empty(), "drop should not add to outputs");
        assert!(assets.inputs.is_empty(), "drop should not add to inputs");
    }

    // TRUNCATE TABLE changes the table without destroying it.
    #[test]
    fn test_truncate_table_changes_without_destroying() {
        let sql = "TRUNCATE TABLE foo;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(assets.changes.contains("foo"), "truncated table is changed");
        assert!(
            assets.outputs.contains("foo"),
            "truncated table is in outputs"
        );
        assert!(
            assets.destroys.is_empty(),
            "truncate does not destroy the table"
        );
        assert!(assets.inputs.is_empty(), "truncate reads no table");
    }

    // ALTER TABLE ... RENAME TO records the old name as changed and the new name as created,
    // matching across both readers.
    #[test]
    fn test_alter_table_rename_to_records_new_name() {
        let sql = "ALTER TABLE items RENAME TO catalogue_items;";
        let sqlparser_out = sqlparser_assets(sql).unwrap();
        assert!(
            sqlparser_out.changes.contains("items"),
            "old table is changed"
        );
        assert!(
            !sqlparser_out.changes.contains("catalogue_items"),
            "renamed table is created, not merely changed"
        );
        assert!(
            sqlparser_out.creates.contains("catalogue_items"),
            "renamed table is recorded under creates"
        );
        assert!(
            sqlparser_out.outputs.contains("catalogue_items"),
            "renamed table is in outputs"
        );
        let duckdb_stmt = duckdb_lineage::Statement {
            text: "ALTER TABLE items RENAME TO catalogue_items".to_string(),
            line: 1,
            byte_range: Some((0, sql.len())),
            form: duckdb_lineage::Form::Alter,
            reads: Vec::new(),
            produces: vec![
                Relation::Table(duckdb_lineage::TableName {
                    catalog: None,
                    schema: None,
                    name: "items".to_string(),
                }),
                Relation::Table(duckdb_lineage::TableName {
                    catalog: None,
                    schema: None,
                    name: "catalogue_items".to_string(),
                }),
            ],
            destroys: Vec::new(),
            with: Vec::new(),
            calls: Vec::new(),
            options: Vec::new(),
        };
        let duckdb_out = duckdb_statement(&duckdb_stmt);
        assert_eq!(duckdb_out.creates, sqlparser_out.creates);
        assert_eq!(duckdb_out.changes, sqlparser_out.changes);
        assert_eq!(duckdb_out.outputs, sqlparser_out.outputs);

        // Schema-qualified rename agrees across both readers as well.
        let sql_q = "ALTER TABLE s.t RENAME TO u;";
        let sp_q = sqlparser_assets(sql_q).unwrap();
        let db_q_stmt = duckdb_lineage::Statement {
            text: "ALTER TABLE s.t RENAME TO u".to_string(),
            line: 1,
            byte_range: Some((0, sql_q.len())),
            form: duckdb_lineage::Form::Alter,
            reads: Vec::new(),
            produces: vec![
                Relation::Table(duckdb_lineage::TableName {
                    catalog: None,
                    schema: Some("s".to_string()),
                    name: "t".to_string(),
                }),
                Relation::Table(duckdb_lineage::TableName {
                    catalog: None,
                    schema: Some("s".to_string()),
                    name: "u".to_string(),
                }),
            ],
            destroys: Vec::new(),
            with: Vec::new(),
            calls: Vec::new(),
            options: Vec::new(),
        };
        let db_q = duckdb_statement(&db_q_stmt);
        assert_eq!(db_q.creates, sp_q.creates);
        assert_eq!(db_q.changes, sp_q.changes);
        assert_eq!(db_q.outputs, sp_q.outputs);
    }

    // CREATE INDEX tracks the indexed table's creators without recording a data read
    // or a table output, matching across both readers.
    #[test]
    fn test_create_index_tracks_indexed_table_creators() {
        let sql = "CREATE UNIQUE INDEX IF NOT EXISTS ux_email ON people (email);";
        let sp = sqlparser_assets(sql).unwrap();
        assert!(
            sp.tracks_creates.contains("people"),
            "index tracks people creators"
        );
        assert!(sp.inputs.is_empty(), "index is not a row-data read");
        assert!(sp.outputs.is_empty(), "index creates no table asset");
        let db_stmt = duckdb_lineage::Statement {
            text: "CREATE UNIQUE INDEX IF NOT EXISTS ux_email ON people (email)".to_string(),
            line: 1,
            byte_range: Some((0, sql.len())),
            form: duckdb_lineage::Form::CreateIndex,
            reads: vec![Relation::Table(duckdb_lineage::TableName {
                catalog: None,
                schema: None,
                name: "people".to_string(),
            })],
            produces: Vec::new(),
            destroys: Vec::new(),
            with: Vec::new(),
            calls: Vec::new(),
            options: Vec::new(),
        };
        let db = duckdb_statement(&db_stmt);
        assert_eq!(db.tracks_creates, sp.tracks_creates);
        assert_eq!(db.inputs, sp.inputs);
        assert_eq!(db.outputs, sp.outputs);
    }

    // DROP VIEW also populates destroys.
    #[test]
    fn test_drop_view_destroys() {
        let sql = "DROP VIEW IF EXISTS my_view;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(
            assets.destroys.contains("my_view"),
            "dropped view should be in destroys"
        );
    }

    // DROP + CREATE in same file — both destroys and outputs populated.
    #[test]
    fn test_drop_then_create() {
        let sql = "DROP TABLE IF EXISTS foo; CREATE TABLE foo AS SELECT * FROM bar;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(
            assets.destroys.contains("foo"),
            "dropped table should be in destroys"
        );
        assert!(
            assets.outputs.contains("foo"),
            "created table should be in outputs"
        );
        assert!(
            assets.inputs.contains("bar"),
            "source table should be in inputs"
        );
    }

    // ALTER TABLE populates outputs only.
    #[test]
    fn test_alter_table_outputs_only() {
        let sql = "ALTER TABLE customers ADD COLUMN email TEXT;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(
            assets.outputs.contains("customers"),
            "altered table should be in outputs"
        );
        assert!(assets.inputs.is_empty(), "alter should not add to inputs");
    }

    // MERGE INTO — target in outputs, source in inputs.
    #[test]
    fn test_merge_into() {
        let sql = "MERGE INTO target USING source ON target.id = source.id WHEN MATCHED THEN UPDATE SET target.name = source.name;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(
            assets.outputs.contains("target"),
            "merge target should be in outputs"
        );
        assert!(
            assets.inputs.contains("source"),
            "merge source should be in inputs"
        );
    }

    // CREATE OR REPLACE TABLE is handled as output.
    #[test]
    fn test_create_or_replace() {
        let sql = "CREATE OR REPLACE TABLE foo AS SELECT * FROM bar;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(
            assets.outputs.contains("foo"),
            "replaced table should be in outputs"
        );
        assert!(
            assets.inputs.contains("bar"),
            "source table should be in inputs"
        );
    }

    // PIVOT source table is extracted as input.
    #[test]
    fn test_pivot_source_table() {
        let sql =
            "SELECT * FROM monthly_sales PIVOT (SUM(amount) FOR month IN ('Jan', 'Feb', 'Mar'));";
        let result = sqlparser_assets(sql);
        match result {
            Ok(assets) => {
                assert!(
                    assets.inputs.contains("monthly_sales"),
                    "pivot source should be in inputs"
                );
            }
            Err(_) => {
                // If sqlparser doesn't support this syntax, graceful degradation is acceptable
            }
        }
    }

    // UNPIVOT source table is extracted as input.
    #[test]
    fn test_unpivot_source_table() {
        let sql = "SELECT * FROM quarterly_report UNPIVOT (value FOR quarter IN (q1, q2, q3, q4));";
        let result = sqlparser_assets(sql);
        match result {
            Ok(assets) => {
                assert!(
                    assets.inputs.contains("quarterly_report"),
                    "unpivot source should be in inputs"
                );
            }
            Err(_) => {
                // If sqlparser doesn't support this syntax, graceful degradation is acceptable
            }
        }
    }

    // Edge case: Recursive CTE — self-reference within CTE body.
    #[test]
    fn test_recursive_cte() {
        let sql = "WITH RECURSIVE tree AS (SELECT id, parent_id FROM nodes WHERE parent_id IS NULL UNION ALL SELECT n.id, n.parent_id FROM nodes n JOIN tree t ON n.parent_id = t.id) SELECT * FROM tree;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(
            assets.internal.contains("tree"),
            "recursive CTE should be in internal"
        );
        assert!(
            assets.inputs.contains("nodes"),
            "real table should be in inputs"
        );
        assert!(
            !assets.inputs.contains("tree"),
            "CTE should NOT be in inputs"
        );
    }

    // Edge case: CTE with subquery — inner subquery tables discovered.
    #[test]
    fn test_cte_with_subquery() {
        let sql = "WITH a AS (SELECT * FROM (SELECT * FROM raw) sub) SELECT * FROM a;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(assets.internal.contains("a"), "CTE should be in internal");
        assert!(
            assets.inputs.contains("raw"),
            "subquery source should be in inputs"
        );
        assert!(!assets.inputs.contains("a"), "CTE should NOT be in inputs");
    }

    // Edge case: ALTER VIEW — modifies view (output), reads from tables (inputs).
    #[test]
    fn test_alter_view_outputs_and_inputs() {
        let sql = "ALTER VIEW active_customers AS SELECT * FROM customers WHERE active = true;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(
            assets.outputs.contains("active_customers"),
            "altered view should be in outputs"
        );
        assert!(
            assets.inputs.contains("customers"),
            "source table should be in inputs"
        );
    }

    // Edge case: DROP multiple tables in one statement.
    #[test]
    fn test_drop_multiple_tables() {
        let sql = "DROP TABLE foo, bar, baz;";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(assets.destroys.contains("foo"));
        assert!(assets.destroys.contains("bar"));
        assert!(assets.destroys.contains("baz"));
    }

    // read_parquet('path') contributes the *file path* as input, not the fn name.
    #[test]
    fn test_read_parquet_lifts_path() {
        let sql = "CREATE TABLE t AS SELECT * FROM read_parquet('build/edgar.parquet');";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(
            assets.inputs.contains("build/edgar.parquet"),
            "path is the input"
        );
        assert!(
            !assets.inputs.contains("read_parquet"),
            "fn name is not an input"
        );
        assert!(assets.outputs.contains("t"));
    }

    // read_csv keeps original case in the path (filesystems are case-sensitive).
    #[test]
    fn test_read_csv_preserves_case() {
        let sql = "SELECT * FROM read_csv('Data/Raw/GLEIF.csv');";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(
            assets.inputs.contains("Data/Raw/GLEIF.csv"),
            "path case preserved"
        );
        assert!(!assets.inputs.contains("read_csv"));
    }

    // read_json over a list of files lifts every path; named options are ignored.
    #[test]
    fn test_read_json_list_and_options() {
        let sql = "CREATE TABLE brew AS SELECT * FROM read_json(['a/30d.json', 'a/90d.json'], format = 'array');";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(assets.inputs.contains("a/30d.json"), "first path lifted");
        assert!(assets.inputs.contains("a/90d.json"), "second path lifted");
        assert!(
            !assets.inputs.contains("read_json"),
            "fn name is not an input"
        );
        assert!(
            !assets.inputs.contains("array"),
            "option value is not an input"
        );
        assert!(assets.outputs.contains("brew"));
    }

    // read_xlsx, read_xml, read_dta, read_stat and ST_Read lift the path they read,
    // exactly like read_parquet/read_csv/read_json — not the opaque fn name.
    #[test]
    fn test_five_new_readers_lift_path_not_function_name() {
        for (reader, path) in [
            ("read_xlsx", "build/budget.xlsx"),
            ("read_xml", "build/catalog.xml"),
            ("read_dta", "build/survey.dta"),
            ("read_stat", "build/survey.sas7bdat"),
            ("ST_Read", "data/shapes.shp"),
        ] {
            let sql = format!("CREATE TABLE r AS SELECT * FROM {reader}('{path}');");
            let assets = sqlparser_assets(&sql).unwrap();
            assert!(
                assets.inputs.contains(path),
                "{reader}: path {path} should be the input, got {:?}",
                assets.inputs
            );
            assert!(
                !assets.inputs.contains(&reader.to_lowercase()),
                "{reader}: fn name must not be recorded as a table input"
            );
            assert_eq!(assets.kinds.get(path), Some(&AssetKind::File));
        }
    }

    // A glob-shaped path to one of the five new readers is a Pattern, same as it
    // already is for the twelve existing readers.
    #[test]
    fn test_five_new_readers_glob_path_is_a_pattern() {
        for (reader, pattern) in [
            ("read_xlsx", "build/*.xlsx"),
            ("read_xml", "build/report-?.xml"),
            ("ST_Read", "data/[a-z].shp"),
        ] {
            let sql = format!("CREATE TABLE r AS SELECT * FROM {reader}('{pattern}');");
            let assets = sqlparser_assets(&sql).unwrap();
            assert_eq!(
                assets.kinds.get(pattern),
                Some(&AssetKind::Pattern),
                "{reader}: {pattern} should be a Pattern"
            );
        }
    }

    // read_avro, read_orc, read_arrow, iceberg_scan, and delta_scan lift file paths,
    // table directories, glob patterns, and URLs as File, Directory, Pattern, and Remote
    // inputs rather than opaque table or function names under both the sqlparser fallback
    // and DuckDB statement rules.
    #[test]
    fn test_columnar_readers_lift_file_pattern_and_remote_paths() {
        let cases: &[(&str, &[(&str, AssetKind)])] = &[
            (
                "read_avro",
                &[
                    ("data/events.avro", AssetKind::File),
                    ("data/*.avro", AssetKind::Pattern),
                    ("s3://bucket/events.avro", AssetKind::Remote),
                ],
            ),
            (
                "read_orc",
                &[
                    ("data/events.orc", AssetKind::File),
                    ("data/part-*.orc", AssetKind::Pattern),
                    ("https://example.org/events.orc", AssetKind::Remote),
                ],
            ),
            (
                "read_arrow",
                &[
                    ("data/events.arrow", AssetKind::File),
                    ("data/shard-?.arrow", AssetKind::Pattern),
                    ("s3://bucket/events.arrow", AssetKind::Remote),
                ],
            ),
            (
                "iceberg_scan",
                &[
                    ("warehouse/ice", AssetKind::Directory),
                    ("warehouse/ice/metadata/v1.metadata.json", AssetKind::File),
                    ("warehouse/ice/metadata/V2.METADATA.JSON", AssetKind::File),
                    ("warehouse/ice/metadata/*.json", AssetKind::Pattern),
                    ("s3://warehouse/ice", AssetKind::Remote),
                    (
                        "s3://warehouse/ice/metadata/v1.metadata.json",
                        AssetKind::Remote,
                    ),
                ],
            ),
            (
                "delta_scan",
                &[
                    ("warehouse/events", AssetKind::Directory),
                    ("warehouse/events-*", AssetKind::Pattern),
                    ("s3://warehouse/events", AssetKind::Remote),
                ],
            ),
        ];

        for (reader, paths) in cases {
            for &(path, expected_kind) in *paths {
                let sql = format!("CREATE TABLE r AS SELECT * FROM {reader}('{path}');");
                let assets = sqlparser_assets(&sql).unwrap();
                assert_eq!(
                    assets.inputs,
                    set(&[path]),
                    "{reader} ({expected_kind:?}): expected input {path}, got {:?}",
                    assets.inputs
                );
                assert_eq!(
                    assets.kinds.get(path),
                    Some(&expected_kind),
                    "{reader}: {path} should be {expected_kind:?}"
                );
                assert!(
                    assets.unread_table_functions.is_empty(),
                    "{reader}: must not be flagged as unread: {:?}",
                    assets.unread_table_functions
                );

                let stmt = duckdb_lineage::Statement {
                    text: sql.clone(),
                    line: 1,
                    byte_range: None,
                    form: duckdb_lineage::Form::CreateTable,
                    reads: Vec::new(),
                    produces: vec![Relation::Table(duckdb_lineage::TableName {
                        catalog: None,
                        schema: None,
                        name: "r".to_string(),
                    })],
                    destroys: Vec::new(),
                    with: Vec::new(),
                    calls: vec![TableCall {
                        function: reader.to_ascii_uppercase(),
                        args: vec![duckdb_lineage::Arg {
                            name: None,
                            value: ArgValue::String(path.to_string()),
                        }],
                    }],
                    options: Vec::new(),
                };
                let by_duckdb = duckdb_statement(&stmt);
                assert_eq!(
                    by_duckdb.inputs,
                    set(&[path]),
                    "{reader} via duckdb_statement ({expected_kind:?})"
                );
                assert_eq!(
                    by_duckdb.kinds.get(path),
                    Some(&expected_kind),
                    "{reader} via duckdb_statement: {path} should be {expected_kind:?}"
                );
                assert!(
                    by_duckdb.unread_table_functions.is_empty(),
                    "{reader} via duckdb_statement: must not be unread"
                );
            }
        }
    }

    // range, generate_series and DuckDB's catalog-introspection table functions
    // produce rows from no backing table at all: nothing is recorded as an input,
    // and the fn name is not recorded as a table either.
    #[test]
    fn test_row_generators_and_catalog_functions_read_no_table() {
        for call in [
            "range(3)",
            "generate_series(1, 5)",
            "duckdb_extensions()",
            "duckdb_functions()",
            "duckdb_tables()",
            "duckdb_secrets()",
        ] {
            let sql = format!("CREATE TABLE c AS SELECT * FROM {call};");
            let assets = sqlparser_assets(&sql).unwrap();
            assert!(
                assets.inputs.is_empty(),
                "{call}: no table should be read, got {:?}",
                assets.inputs
            );
        }
    }

    // A URL DuckDB reads through a file system is a Remote node named by the URL,
    // whether quoted bare, read through a reader (a glob URL included) or written by a
    // COPY. Read through DuckDB, the default reader.
    #[test]
    fn a_url_read_or_written_is_a_remote_asset() {
        for (sql, url, reads) in [
            (recorded_steps::URL_BARE, "https://x.org/a.csv", true),
            (recorded_steps::URL_READER_GLOB, "s3://b/*.csv", true),
            (recorded_steps::URL_COPY, "s3://b/out.parquet", false),
        ] {
            let read = read_by_duckdb(sql);
            assert_eq!(read.len(), 1, "{sql}");
            assert_eq!(read[0].kinds.get(url), Some(&AssetKind::Remote), "{sql}");
            let side = if reads {
                &read[0].inputs
            } else {
                &read[0].outputs
            };
            assert!(side.contains(url), "{sql}: {url} is on the expected side");
        }
    }

    // The fallback reader sees the same for a bare single-quoted URL, a reader function
    // and a COPY target.
    #[test]
    fn the_fallback_reader_reads_a_url_as_remote_too() {
        for (sql, url, reads) in [
            (recorded_steps::URL_BARE, "https://x.org/a.csv", true),
            (recorded_steps::URL_READER_GLOB, "s3://b/*.csv", true),
            (recorded_steps::URL_COPY, "s3://b/out.parquet", false),
        ] {
            let assets = sqlparser_assets(sql).unwrap();
            assert_eq!(assets.kinds.get(url), Some(&AssetKind::Remote), "{sql}");
            let (side, other) = if reads {
                (&assets.inputs, &assets.outputs)
            } else {
                (&assets.outputs, &assets.inputs)
            };
            assert!(side.contains(url), "{sql}: {url} is on the expected side");
            assert!(!other.contains(url), "{sql}: {url} is on one side only");
        }
    }

    // A bare single-quoted FROM name is a file, glob pattern or URL DuckDB scans, kept
    // in its written letter case; a double-quoted identifier stays a lowercased table.
    #[test]
    fn the_fallback_reader_reads_a_single_quoted_from_as_a_path_not_a_table() {
        for (sql, expected, kind) in [
            (
                "CREATE TABLE r AS SELECT * FROM 'https://Example.Org/Data/Feed.csv';",
                "https://Example.Org/Data/Feed.csv",
                AssetKind::Remote,
            ),
            (
                "CREATE TABLE f AS SELECT * FROM 'Data/MyFile.csv';",
                "Data/MyFile.csv",
                AssetKind::File,
            ),
            (
                "CREATE TABLE p AS SELECT * FROM 'Data/Raw/*.Parquet';",
                "Data/Raw/*.Parquet",
                AssetKind::Pattern,
            ),
            (
                r#"CREATE TABLE t AS SELECT * FROM "Data/MyTable.csv";"#,
                "data/mytable.csv",
                AssetKind::Table,
            ),
        ] {
            let assets = sqlparser_assets(sql).unwrap();
            assert_eq!(
                assets.inputs,
                BTreeSet::from([expected.to_string()]),
                "{sql}"
            );
            assert_eq!(assets.kinds.get(expected), Some(&kind), "{sql}");
        }

        // Both readers agree on a recorded bare single-quoted URL read.
        let both = read_under_both(recorded_steps::URL_BARE);
        assert_eq!(both.len(), 1);
        assert_eq!(both[0].inputs, set(&["https://x.org/a.csv"]));
        assert_eq!(
            both[0].kinds.get("https://x.org/a.csv"),
            Some(&AssetKind::Remote)
        );
    }

    // glob('pattern') lifts the pattern itself as an input, not a table named `glob`.
    #[test]
    fn test_glob_function_lifts_pattern_not_table_name() {
        let sql = "CREATE TABLE c AS SELECT * FROM glob('data/*.csv');";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(assets.inputs.contains("data/*.csv"), "pattern is the input");
        assert!(!assets.inputs.contains("glob"), "fn name is not an input");
        assert_eq!(assets.kinds.get("data/*.csv"), Some(&AssetKind::Pattern));
    }

    // An extension-supplied table function that reads tables named in its own
    // arguments (`"X"` is a quoted identifier) records no input — not even one under its
    // own name, which is not a table — and is listed as unread, so the step can be
    // asked for what it reads and writes.
    #[test]
    fn test_table_function_with_quoted_identifier_args_is_unread_not_recorded() {
        let sql = r#"CREATE TABLE fitted AS SELECT * FROM mlpack_random_forest_train("X", "Y", "params", "model");"#;
        let assets = sqlparser_assets(sql).unwrap();
        assert!(
            !assets.inputs.contains("mlpack_random_forest_train"),
            "the function's name is not a table, got {:?}",
            assets.inputs
        );
        assert!(
            assets.inputs.is_empty(),
            "no input at all: {:?}",
            assets.inputs
        );
        assert_eq!(
            assets.unread_table_functions,
            BTreeSet::from(["mlpack_random_forest_train".to_string()])
        );
        assert!(
            assets.outputs.contains("fitted"),
            "the CTAS target is still produced"
        );
    }

    // The other form a call names something in: a string. Each of these is a table
    // function arc has no signature for, called with a string at some depth — a plain
    // argument, a list element, a named argument's value, a schema-qualified call.
    #[test]
    fn test_table_function_with_a_string_arg_is_unread() {
        for sql in [
            "SELECT * FROM query('SELECT 1');",
            "SELECT * FROM my_ext_scan(['a', 'b']);",
            "SELECT * FROM my_ext_scan(3, source := 'orders');",
            "SELECT * FROM my_ext.my_ext_scan('orders');",
        ] {
            let assets = sqlparser_assets(sql).unwrap();
            assert!(
                assets.inputs.is_empty(),
                "{sql}: records no input, got {:?}",
                assets.inputs
            );
            assert_eq!(
                assets.unread_table_functions.len(),
                1,
                "{sql}: one function is unread, got {:?}",
                assets.unread_table_functions
            );
        }
    }

    // A function called twice is listed once; two functions are listed twice.
    #[test]
    fn test_unread_table_functions_are_a_set_of_names() {
        let sql = "SELECT * FROM my_scan('a'); SELECT * FROM my_scan('b'); SELECT * FROM other_scan('c');";
        let assets = sqlparser_assets(sql).unwrap();
        assert_eq!(
            assets.unread_table_functions,
            BTreeSet::from(["my_scan".to_string(), "other_scan".to_string()])
        );
    }

    // A call with no string and no quoted identifier names nothing arc could be missing:
    // it is not listed as unread. `recent()` and `recent(days := 7)` (a table macro)
    // keep recording their own name; `range(10)` records nothing, as before. A call on a
    // subquery records what the subquery reads instead; see the tests for it below.
    #[test]
    fn test_table_function_with_no_string_or_quoted_identifier_is_not_unread() {
        for (sql, records) in [
            ("SELECT * FROM range(10);", None),
            ("SELECT * FROM recent();", Some("recent")),
            (
                "SELECT * FROM recent(days := 7, strict := true);",
                Some("recent"),
            ),
            (
                "SELECT * FROM my_ext_scan(10, 2.5, x);",
                Some("my_ext_scan"),
            ),
            // An argument that is not a leaf but holds no string: a list of numbers, a
            // sum, a negation. Only a string or a quoted identifier names anything.
            ("SELECT * FROM my_ext_scan([1, 2]);", Some("my_ext_scan")),
            ("SELECT * FROM my_ext_scan(1 + 2, -3);", Some("my_ext_scan")),
        ] {
            let assets = sqlparser_assets(sql).unwrap();
            assert!(
                assets.unread_table_functions.is_empty(),
                "{sql}: not unread, got {:?}",
                assets.unread_table_functions
            );
            assert_eq!(
                assets.inputs,
                records
                    .map(str::to_string)
                    .into_iter()
                    .collect::<BTreeSet<_>>(),
                "{sql}: inputs"
            );
        }
    }

    // A table function called on a subquery reads the tables the subquery reads, and its
    // own name is not one — whether the function is an extension's, DuckDB's own, or a
    // row generator. The subquery may be named, parenthesised again, or nest another in
    // its `FROM`.
    #[test]
    fn test_table_function_called_on_a_subquery_reads_the_subquerys_tables() {
        for (sql, reads) in [
            (
                "CREATE TABLE paths AS SELECT * FROM onager_pth_dijkstra((SELECT src, dst, w FROM edges));",
                &["edges"][..],
            ),
            (
                "CREATE TABLE r AS SELECT * FROM onager_pth_dijkstra((SELECT src, dst, w FROM (SELECT * FROM edges) e));",
                &["edges"],
            ),
            (
                "CREATE TABLE r AS SELECT * FROM summary((SELECT e.src FROM edges e JOIN nodes n ON n.id = e.src));",
                &["edges", "nodes"],
            ),
            (
                "CREATE TABLE r AS SELECT * FROM range((SELECT count(*) FROM edges));",
                &["edges"],
            ),
            (
                "CREATE TABLE r AS SELECT * FROM my_ext_scan(source := (SELECT src FROM edges));",
                &["edges"],
            ),
            (
                "CREATE TABLE r AS SELECT * FROM my_ext_scan(((SELECT src FROM edges)));",
                &["edges"],
            ),
        ] {
            let assets = sqlparser_assets(sql).unwrap();
            assert_eq!(assets.inputs, set(reads), "{sql}: the subquery's tables");
            assert!(
                assets.unread_table_functions.is_empty(),
                "{sql}: the call is read, got {:?}",
                assets.unread_table_functions
            );
            assert_eq!(assets.outputs.len(), 1, "{sql}: the target is produced");
        }
    }

    // The statement that showed the defect: two extension functions called on subqueries
    // and joined.
    #[test]
    fn test_two_table_functions_called_on_subqueries_and_joined_read_the_table() {
        let sql = "CREATE TEMP TABLE result AS \
            SELECT d.node_id, CASE WHEN isinf(d.distance) THEN NULL ELSE d.distance END AS distance, c.component \
            FROM onager_pth_dijkstra((SELECT src, dst, w FROM edges), directed := false, source := 0) d \
            JOIN onager_cmm_components((SELECT src, dst FROM edges)) c USING (node_id);";
        let assets = sqlparser_assets(sql).unwrap();
        assert_eq!(assets.inputs, set(&["edges"]));
        assert_eq!(assets.outputs, set(&["result"]));
        assert!(assets.unread_table_functions.is_empty());
    }

    // A string, or a quoted identifier, inside the subquery is the subquery's own: it
    // names nothing the call reads, so it does not send the call to the unread arm.
    #[test]
    fn test_a_string_inside_a_subquery_argument_does_not_make_the_call_unread() {
        for sql in [
            "CREATE TABLE r AS SELECT * FROM summary((SELECT src, dst FROM edges WHERE kind = 'road'));",
            r#"CREATE TABLE r AS SELECT * FROM summary((SELECT "src" FROM edges));"#,
        ] {
            let assets = sqlparser_assets(sql).unwrap();
            assert_eq!(assets.inputs, set(&["edges"]), "{sql}");
            assert!(
                assets.unread_table_functions.is_empty(),
                "{sql}: not unread, got {:?}",
                assets.unread_table_functions
            );
        }
    }

    // A string or a quoted identifier beside the subquery still names something arc does
    // not read: the call keeps the warning, and the subquery's tables are still read.
    #[test]
    fn test_a_string_beside_a_subquery_argument_keeps_the_call_unread() {
        for sql in [
            "CREATE TABLE m AS SELECT * FROM my_ext_fit((SELECT x, y FROM train), 'model');",
            r#"CREATE TABLE m AS SELECT * FROM my_ext_fit((SELECT x, y FROM train), "model");"#,
            "CREATE TABLE m AS SELECT * FROM my_ext_fit((SELECT x, y FROM train), target := 'model');",
        ] {
            let assets = sqlparser_assets(sql).unwrap();
            assert_eq!(
                assets.inputs,
                set(&["train"]),
                "{sql}: no read named for the call"
            );
            assert_eq!(
                assets.unread_table_functions,
                set(&["my_ext_fit"]),
                "{sql}: the call is listed for the warning"
            );
        }
    }

    // COPY <table> TO 'file' produces the file path as an output (file-path lineage).
    #[test]
    fn test_copy_to_produces_file() {
        let sql = "COPY ranking TO 'data/ranking.parquet';";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(assets.inputs.contains("ranking"), "table is read");
        assert!(
            assets.outputs.contains("data/ranking.parquet"),
            "file is produced"
        );
    }

    // COPY (SELECT …) TO 'file' reads what its query reads and produces the file, as
    // COPY <table> TO 'file' does.
    #[test]
    fn test_copy_from_query_produces_file() {
        let sql = "COPY (SELECT * FROM a WHERE x > 1) TO 'out.csv' (HEADER);";
        let assets = sqlparser_assets(sql).unwrap();
        assert_eq!(
            assets.inputs,
            BTreeSet::from(["a".to_string()]),
            "the query's table is read"
        );
        assert_eq!(
            assets.outputs,
            BTreeSet::from(["out.csv".to_string()]),
            "the file is produced, and nothing else is"
        );
        assert_eq!(assets.kinds.get("out.csv"), Some(&AssetKind::File));
    }

    // A query that reads several tables (a CTE and a join) has each of them recorded as
    // read, and the CTE's own name is not one of them.
    #[test]
    fn test_copy_from_query_reads_every_table_its_query_reads() {
        let sql = "COPY (WITH c AS (SELECT * FROM a) \
                   SELECT * FROM c JOIN b ON c.x = b.x) \
                   TO 'out.csv';";
        let assets = sqlparser_per_statement(sql).unwrap().remove(0);
        assert_eq!(
            assets.inputs,
            ["a", "b"].map(str::to_string).into_iter().collect(),
            "tables the query reads"
        );
        assert_eq!(assets.outputs, BTreeSet::from(["out.csv".to_string()]));
    }

    // The target of COPY (query) is classified from the statement's own options, and
    // classified as COPY <table> TO classifies it: the same options give the same kind
    // whichever the source. The expected kinds are listed too, so two arms that were
    // both wrong the same way would not pass.
    #[test]
    fn test_copy_from_query_target_kind_follows_the_options_as_copy_from_table_does() {
        for (options, expected) in [
            ("(HEADER)", AssetKind::File),
            ("(FORMAT parquet)", AssetKind::File),
            (
                "(FORMAT parquet, PARTITION_BY (region))",
                AssetKind::Directory,
            ),
            ("(PER_THREAD_OUTPUT)", AssetKind::Directory),
            ("(PER_THREAD_OUTPUT false)", AssetKind::File),
            ("(FORMAT csv, FILE_SIZE_BYTES '1GB')", AssetKind::Directory),
            (
                "(FORMAT parquet, ROW_GROUPS_PER_FILE 2)",
                AssetKind::Directory,
            ),
            ("(FORMAT avro)", AssetKind::File),
            ("(FORMAT delta)", AssetKind::Directory),
            ("(FORMAT ICEBERG)", AssetKind::Directory),
            ("(FORMAT 'iceberg')", AssetKind::Directory),
        ] {
            let from_table = duckdb_assets(&format!("COPY a TO 'out' {options};"));
            let from_query = duckdb_assets(&format!("COPY (SELECT * FROM a) TO 'out' {options};"));
            assert_eq!(
                from_table.kinds.get("out"),
                Some(&expected),
                "COPY a TO 'out' {options}"
            );
            assert_eq!(
                from_query.kinds.get("out"),
                Some(&expected),
                "COPY (SELECT * FROM a) TO 'out' {options}"
            );
        }
    }

    // Only a file target produces an asset: a COPY (query) to STDOUT reads its tables
    // and writes nothing arc can track.
    #[test]
    fn test_copy_from_query_to_stdout_produces_nothing() {
        let assets = sqlparser_assets("COPY (SELECT * FROM a) TO STDOUT;").unwrap();
        assert_eq!(assets.inputs, BTreeSet::from(["a".to_string()]));
        assert!(
            assets.outputs.is_empty(),
            "no output for STDOUT, got {:?}",
            assets.outputs
        );
    }

    // `COPY a TO 'out.csv'` reads the table and produces the file; `COPY a FROM 'in.csv'`
    // reads the file and produces the table, as DuckDB's reading has it. A path COPY
    // reads is a file, or a pattern when it is a glob, the same as a file reader's path.
    #[test]
    fn test_copy_table_forms_read_and_produce_in_the_statement_s_direction() {
        let to = sqlparser_assets("COPY a TO 'out.csv' (HEADER);").unwrap();
        assert_eq!(to.inputs, BTreeSet::from(["a".to_string()]), "TO: reads");
        assert_eq!(
            to.outputs,
            BTreeSet::from(["out.csv".to_string()]),
            "TO: produces"
        );
        assert_eq!(to.kinds.get("out.csv"), Some(&AssetKind::File));
        assert_eq!(to.kinds.get("a"), Some(&AssetKind::Table));

        for (sql, path, kind) in [
            ("COPY a FROM 'in.csv';", "in.csv", AssetKind::File),
            ("COPY a FROM 'in.csv' (HEADER);", "in.csv", AssetKind::File),
            ("COPY a FROM 'in/*.csv';", "in/*.csv", AssetKind::Pattern),
        ] {
            let from = sqlparser_assets(sql).unwrap();
            assert_eq!(
                from.inputs,
                BTreeSet::from([path.to_string()]),
                "{sql}: reads"
            );
            assert_eq!(
                from.outputs,
                BTreeSet::from(["a".to_string()]),
                "{sql}: produces"
            );
            assert_eq!(from.kinds.get(path), Some(&kind), "{sql}");
            assert_eq!(from.kinds.get("a"), Some(&AssetKind::Table), "{sql}");
        }
    }

    // A table function called with no string, no quoted identifier and no subquery — a
    // table macro such as `recent()` — keeps recording its name. One called with a string
    // or a quoted identifier records nothing under its name; see the `unread` tests
    // above. One called on a subquery records the tables the subquery reads.
    #[test]
    fn test_non_file_table_function_unchanged() {
        // A table macro (an extension-supplied table function that is neither a file
        // reader nor a row-generator, called with no string, no quoted identifier and no
        // subquery) still records its own name — it may read tables named in its own definition,
        // which this layer cannot see, so the name is the only handle lineage has on it.
        let sql = "SELECT * FROM recent();";
        let assets = sqlparser_assets(sql).unwrap();
        assert!(
            assets.inputs.contains("recent"),
            "a table macro called with no string or quoted identifier still records its name"
        );
    }

    // Byte ranges: one range per top-level statement, each slicing its own source.
    #[test]
    fn byte_ranges_split_top_level_statements() {
        let sql = "CREATE TABLE foo (id INT);\nSELECT * FROM foo;";
        let ranges = statement_byte_ranges(sql);
        assert_eq!(ranges.len(), 2);
        assert_eq!(&sql[ranges[0].0..ranges[0].1], "CREATE TABLE foo (id INT);");
        assert_eq!(&sql[ranges[1].0..ranges[1].1], "SELECT * FROM foo;");
        // Ranges align 1:1 with the parsed statements.
        assert_eq!(ranges.len(), sqlparser_per_statement(sql).unwrap().len());
    }

    // Byte ranges: a `;` inside a string literal must not split the statement.
    #[test]
    fn byte_ranges_ignore_semicolons_in_strings() {
        let sql = "INSERT INTO t VALUES ('a;b;c');";
        let ranges = statement_byte_ranges(sql);
        assert_eq!(ranges.len(), 1);
        assert_eq!(
            &sql[ranges[0].0..ranges[0].1],
            "INSERT INTO t VALUES ('a;b;c');"
        );
    }

    // Byte ranges: comment-only and blank segments are dropped, not counted.
    #[test]
    fn byte_ranges_drop_comment_and_blank_segments() {
        let sql = "-- header comment\nSELECT 1; /* trailing */ \n\n";
        let ranges = statement_byte_ranges(sql);
        assert_eq!(ranges.len(), 1);
        // Range starts at the code, past the leading comment, and trims trailing space.
        assert_eq!(&sql[ranges[0].0..ranges[0].1], "SELECT 1;");
    }

    // Byte ranges: a `;` inside a `--` line comment does not split.
    #[test]
    fn byte_ranges_ignore_semicolons_in_line_comments() {
        let sql = "SELECT 1 -- a; b; c\nFROM t;";
        let ranges = statement_byte_ranges(sql);
        assert_eq!(ranges.len(), 1);
        assert_eq!(&sql[ranges[0].0..ranges[0].1], sql.trim_end_matches('\n'));
    }

    // Byte ranges: a `;` inside a dollar-quoted body does not split.
    #[test]
    fn byte_ranges_ignore_semicolons_in_dollar_quotes() {
        let sql = "SELECT $$a; b; c$$ AS s;";
        let ranges = statement_byte_ranges(sql);
        assert_eq!(ranges.len(), 1);
        assert_eq!(&sql[ranges[0].0..ranges[0].1], "SELECT $$a; b; c$$ AS s;");
    }

    // ---- DuckDB statement-form PIVOT/UNPIVOT + multi-option COPY. ----
    // sqlparser-rs parses none of these, so they are read as `arc run` reads them: from
    // DuckDB's own parse, here its recorded answers. Without that reading the whole step
    // degrades to an opaque node (see AssetGraph::build), defeating the
    // structural-transparency principle.

    // Statement-form PIVOT over a real table lifts the source as an input, not an
    // opaque step.
    #[test]
    fn test_pivot_statement_lifts_source() {
        let sql = "PIVOT monthly_sales ON month USING SUM(amount) GROUP BY country;";
        let assets = duckdb_assets(sql);
        assert!(
            assets.inputs.contains("monthly_sales"),
            "pivot source should be an input, got {:?}",
            assets.inputs
        );
    }

    // PIVOT as a CTAS body — output AND source input are both discovered.
    #[test]
    fn test_pivot_statement_as_ctas_body() {
        let sql =
            "CREATE OR REPLACE TABLE installs AS PIVOT wide_sales ON days USING SUM(installs);";
        let assets = duckdb_assets(sql);
        assert!(
            assets.outputs.contains("installs"),
            "CTAS output discovered"
        );
        assert!(
            assets.inputs.contains("wide_sales"),
            "pivot source lifted as input, got {:?}",
            assets.inputs
        );
    }

    // The brewtrend shape — CTAS + WITH + PIVOT over the CTE. The CTE name is filtered
    // out of inputs; the CTE's own source table is the real input.
    #[test]
    fn test_pivot_ctas_with_cte_shape() {
        let assets = duckdb_assets(recorded_steps::WITH_PIVOT_CTAS);
        assert!(assets.outputs.contains("installs"), "output discovered");
        assert!(
            assets.inputs.contains("categories"),
            "real underlying table is the input, got {:?}",
            assets.inputs
        );
        assert!(
            !assets.inputs.contains("install_counts"),
            "the pivoted CTE name is internal, not an external input"
        );
        assert!(
            assets.internal.contains("install_counts"),
            "CTE tracked as internal"
        );
    }

    // Statement-form UNPIVOT lifts the source as an input.
    #[test]
    fn test_unpivot_statement_lifts_source() {
        let sql = "UNPIVOT quarterly_report ON q1, q2, q3, q4 INTO NAME quarter VALUE amount;";
        let assets = duckdb_assets(sql);
        assert!(
            assets.inputs.contains("quarterly_report"),
            "unpivot source should be an input, got {:?}",
            assets.inputs
        );
    }

    // UNPIVOT with the shorthand (no INTO clause) still parses + lifts source.
    #[test]
    fn test_unpivot_statement_shorthand() {
        let sql = "UNPIVOT sensor_readings ON temp, humidity, pressure;";
        let assets = duckdb_assets(sql);
        assert!(assets.inputs.contains("sensor_readings"), "source lifted");
    }

    // Multi-option COPY parses; the table is read and the file is produced, and the
    // extra DuckDB options (COMPRESSION) do not break introspection.
    #[test]
    fn test_multi_option_copy() {
        let sql = "COPY ranking TO 'data/ranking.parquet' (FORMAT parquet, COMPRESSION zstd);";
        let assets = duckdb_assets(sql);
        assert!(assets.inputs.contains("ranking"), "table is read");
        assert!(
            assets.outputs.contains("data/ranking.parquet"),
            "file is produced (file-path lineage), got {:?}",
            assets.outputs
        );
    }

    // COPY with a parenthesized PARTITION_BY value list also parses.
    #[test]
    fn test_copy_partition_by() {
        let sql = "COPY orders TO 'out/orders' (FORMAT parquet, PARTITION_BY (year, month), OVERWRITE_OR_IGNORE);";
        let assets = duckdb_assets(sql);
        assert!(assets.inputs.contains("orders"), "table is read");
        assert!(
            assets.outputs.contains("out/orders"),
            "output path produced"
        );
        // PARTITION_BY makes DuckDB write a directory of Hive-partitioned files under
        // this name, not one file — the COPY's own options say so, so this is known
        // here rather than guessed later from the string or the filesystem.
        assert_eq!(
            assets.kinds.get("out/orders"),
            Some(&AssetKind::Directory),
            "PARTITION_BY target must be classified as a directory, not a file"
        );
    }

    // A COPY … TO carrying none of `copy_to_target_kind`'s directory-writing options
    // writes one file — it must not be classified a directory just for sharing the
    // COPY statement shape.
    #[test]
    fn test_copy_without_a_directory_writing_option_is_a_file() {
        let sql = "COPY orders TO 'out/orders.parquet' (FORMAT parquet);";
        let assets = duckdb_assets(sql);
        assert_eq!(
            assets.kinds.get("out/orders.parquet"),
            Some(&AssetKind::File)
        );
    }

    // The other three directory-writing options, each on its own. Until this round
    // only PARTITION_BY was tested for, and the comment above this test asserted that
    // a COPY without it "writes exactly one file" — false on the DuckDB this crate
    // links: PER_THREAD_OUTPUT and FILE_SIZE_BYTES each wrote a directory, the
    // File-kind classification then made `fs::read` fail on it, and the step re-ran
    // forever while warning that nothing had been produced.
    #[test]
    fn test_per_thread_output_target_is_a_directory() {
        let sql = "COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT true);";
        let assets = duckdb_assets(sql);
        assert_eq!(assets.kinds.get("out/pto"), Some(&AssetKind::Directory));
    }

    #[test]
    fn test_per_thread_output_bare_flag_is_a_directory() {
        let sql = "COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT);";
        let assets = duckdb_assets(sql);
        assert_eq!(assets.kinds.get("out/pto"), Some(&AssetKind::Directory));
    }

    // DuckDB's own `GetBooleanArg` reads an explicit `false` as off, so this one
    // really does write a single file and classifying it a directory would send the
    // step into the same perpetual re-run from the other side.
    #[test]
    fn test_per_thread_output_false_is_a_file() {
        let sql = "COPY orders TO 'out/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT false);";
        let assets = duckdb_assets(sql);
        assert_eq!(assets.kinds.get("out/one.parquet"), Some(&AssetKind::File));
    }

    // `GetBooleanArg` CASTS its argument to BOOLEAN; it does not compare it against
    // the `false` keyword. Each of these spellings wrote a single 198-byte parquet
    // file when driven on the DuckDB CLI at v1.5.4 and at v1.5.5, and each was
    // classified `Directory` here until this round — `read_dir` on a regular file
    // returns `None`, so the step re-ran on every run while warning that it had
    // produced nothing.
    #[test]
    fn test_per_thread_output_cast_to_false_is_a_file() {
        for arg in ["0", "'false'", "'FALSE'", "'no'", "'f'"] {
            let sql = format!(
                "COPY orders TO 'out/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT {arg});"
            );
            let assets = duckdb_assets(&sql);
            assert_eq!(
                assets.kinds.get("out/one.parquet"),
                Some(&AssetKind::File),
                "PER_THREAD_OUTPUT {arg} casts to false and writes one file"
            );
        }
    }

    // The same cast in the other direction, so the arm above cannot be satisfied by
    // reading every PER_THREAD_OUTPUT argument as off. Each of these wrote a
    // directory on both engines.
    #[test]
    fn test_per_thread_output_cast_to_true_is_a_directory() {
        for arg in ["1", "'true'", "'yes'", "'t'", "'Y'"] {
            let sql =
                format!("COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT {arg});");
            let assets = duckdb_assets(&sql);
            assert_eq!(
                assets.kinds.get("out/pto"),
                Some(&AssetKind::Directory),
                "PER_THREAD_OUTPUT {arg} casts to true and writes a directory"
            );
        }
    }

    // The cast belongs to PER_THREAD_OUTPUT alone. `rotate` is set from
    // `file_size_bytes.IsValid()`, not from a boolean, so a zero here is still on —
    // `FILE_SIZE_BYTES 0` wrote a directory on both engines. Applying the boolean
    // cast to all four names uniformly would get this one wrong.
    #[test]
    fn test_file_size_bytes_zero_is_still_a_directory() {
        let sql = "COPY orders TO 'out/sized' (FORMAT parquet, FILE_SIZE_BYTES 0);";
        let assets = duckdb_assets(sql);
        assert_eq!(assets.kinds.get("out/sized"), Some(&AssetKind::Directory));
    }

    #[test]
    fn test_file_size_bytes_target_is_a_directory() {
        let sql = "COPY orders TO 'out/sized' (FORMAT parquet, FILE_SIZE_BYTES '1MB');";
        let assets = duckdb_assets(sql);
        assert_eq!(assets.kinds.get("out/sized"), Some(&AssetKind::Directory));
    }

    #[test]
    fn test_row_groups_per_file_target_is_a_directory() {
        let sql = "COPY orders TO 'out/rgpf' (FORMAT parquet, ROW_GROUPS_PER_FILE 1);";
        let assets = duckdb_assets(sql);
        assert_eq!(assets.kinds.get("out/rgpf"), Some(&AssetKind::Directory));
    }

    // An option NOT in the directory-writing set must not flip the classification,
    // however directory-ish it reads: FILENAME_PATTERN and FILE_EXTENSION only shape
    // the names DuckDB uses once something else has already made the target a
    // directory, and OVERWRITE only decides what happens to what is already there.
    #[test]
    fn test_neighbouring_copy_options_do_not_make_a_directory() {
        for sql in [
            "COPY orders TO 'out/o.parquet' (FORMAT parquet, FILENAME_PATTERN 'part_{i}');",
            "COPY orders TO 'out/o.parquet' (FORMAT parquet, FILE_EXTENSION 'pq');",
            "COPY orders TO 'out/o.parquet' (FORMAT parquet, OVERWRITE_OR_IGNORE);",
            "COPY orders TO 'out/o.parquet' (FORMAT parquet, ROW_GROUP_SIZE 100000);",
        ] {
            let assets = duckdb_assets(sql);
            assert_eq!(
                assets.kinds.get("out/o.parquet"),
                Some(&AssetKind::File),
                "not a directory-writing option: {sql}"
            );
        }
    }

    // ---- DuckDB's Python-style `lambda x: expr` lambda syntax. ----
    // DuckDB is retiring the single-arrow lambda. sqlparser-rs parses the new form too,
    // so a statement that falls back to it still contributes its assets to the graph.

    // A CTAS whose SELECT list uses `lambda c: ...` still parses and still
    // discovers both the output and the FROM-clause input — the lambda sits in
    // an expression that asset extraction never inspects, so the only way it
    // can affect `assets` at all is by breaking the parse.
    #[test]
    fn test_lambda_colon_single_param_does_not_block_introspection() {
        let sql = "CREATE TABLE bumped AS \
                   SELECT list_transform([x], lambda c: c + 1) AS y FROM source_table;";
        let assets = sqlparser_assets(sql).expect("lambda colon syntax must parse");
        assert!(assets.outputs.contains("bumped"), "CTAS output discovered");
        assert!(
            assets.inputs.contains("source_table"),
            "FROM table still discovered as input, got {:?}",
            assets.inputs
        );
    }

    // The multi-param colon form (`lambda acc, v: ...`, no parens) parses too.
    #[test]
    fn test_lambda_colon_multi_param_does_not_block_introspection() {
        let sql = "CREATE TABLE totals AS \
                   SELECT list_reduce(xs, lambda acc, v: acc + v) AS total FROM source_table;";
        let assets = sqlparser_assets(sql).expect("multi-param lambda colon syntax must parse");
        assert!(assets.outputs.contains("totals"));
        assert!(assets.inputs.contains("source_table"));
    }

    /// Reads `sql` under both readers (DuckDB's recorded reading and sqlparser-rs), asserts
    /// they give the same `SqlAssets`, and returns the statement list.
    fn read_under_both(sql: &str) -> Vec<SqlAssets> {
        let duckdb = read_by_duckdb(sql);
        let sqlparser = read_by_sqlparser(sql);
        assert_eq!(duckdb, sqlparser, "readers disagree on {sql}");
        duckdb
    }

    #[test]
    fn create_table_creates() {
        let stmts = read_under_both("CREATE TABLE t AS SELECT * FROM a");
        assert_eq!(stmts.len(), 1);
        assert_eq!(stmts[0].creates, set(&["t"]));
        assert!(stmts[0].changes.is_empty());
        assert_eq!(stmts[0].outputs, set(&["t"]));
        assert_eq!(stmts[0].inputs, set(&["a"]));
    }

    #[test]
    fn create_or_replace_creates() {
        let stmts = read_under_both("CREATE OR REPLACE TABLE t AS SELECT 1");
        assert_eq!(stmts.len(), 1);
        assert_eq!(stmts[0].creates, set(&["t"]));
        assert!(stmts[0].changes.is_empty());
        assert_eq!(stmts[0].outputs, set(&["t"]));
    }

    #[test]
    fn copy_to_creates_the_file() {
        let stmts = read_under_both("COPY (SELECT 1) TO 'out.parquet'");
        assert_eq!(stmts.len(), 1);
        assert_eq!(stmts[0].creates, set(&["out.parquet"]));
        assert!(stmts[0].changes.is_empty());
        assert_eq!(stmts[0].outputs, set(&["out.parquet"]));
    }

    #[test]
    fn insert_changes() {
        for (sql, expected_inputs) in [
            ("INSERT INTO t SELECT * FROM a", &["a"][..]),
            ("INSERT OR REPLACE INTO t SELECT * FROM a", &["a"][..]),
            (
                "INSERT INTO t SELECT * FROM a ON CONFLICT DO UPDATE SET x = excluded.x",
                &["a"][..],
            ),
            (
                "INSERT INTO t (id, x) VALUES (1, 2) ON CONFLICT (id) DO UPDATE SET x = excluded.x",
                &[][..],
            ),
        ] {
            let stmts = read_under_both(sql);
            assert_eq!(stmts.len(), 1, "{sql}");
            assert_eq!(stmts[0].changes, set(&["t"]), "{sql}");
            assert!(stmts[0].creates.is_empty(), "{sql}");
            assert_eq!(stmts[0].outputs, set(&["t"]), "{sql}");
            assert_eq!(stmts[0].inputs, set(expected_inputs), "{sql}");
        }
    }

    #[test]
    fn update_changes() {
        let stmts = read_under_both("UPDATE t SET x = s.x FROM s WHERE t.id = s.id");
        assert_eq!(stmts.len(), 1);
        assert_eq!(stmts[0].changes, set(&["t"]));
        assert!(stmts[0].creates.is_empty());
        assert_eq!(stmts[0].outputs, set(&["t"]));
        assert_eq!(stmts[0].inputs, set(&["s"]));
    }

    #[test]
    fn delete_changes() {
        let stmts = read_under_both("DELETE FROM t WHERE id IN (SELECT id FROM gone)");
        assert_eq!(stmts.len(), 1);
        assert_eq!(stmts[0].changes, set(&["t"]));
        assert!(stmts[0].creates.is_empty());
        assert_eq!(stmts[0].outputs, set(&["t"]));
        assert_eq!(stmts[0].inputs, set(&["gone"]));
    }

    #[test]
    fn merge_changes() {
        let stmts = read_under_both(
            "MERGE INTO t USING s ON t.id = s.id \
             WHEN MATCHED THEN UPDATE SET x = s.x \
             WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.x)",
        );
        assert_eq!(stmts.len(), 1);
        assert_eq!(stmts[0].changes, set(&["t"]));
        assert!(stmts[0].creates.is_empty());
        assert_eq!(stmts[0].outputs, set(&["t"]));
        assert_eq!(stmts[0].inputs, set(&["s"]));
    }

    #[test]
    fn one_step_that_creates_then_changes_is_one_creator() {
        let sql = "CREATE TABLE t AS SELECT 1 AS x; INSERT INTO t VALUES (2); UPDATE t SET x = 3;";
        let by_duckdb = test_reading::with(test_reading::recorded, || read_sql(sql));
        let by_sqlparser = read_sql(sql);
        for step in [&by_duckdb, &by_sqlparser] {
            assert_eq!(step.statements.len(), 3);
            assert_eq!(step.statements[0].creates, set(&["t"]));
            assert!(step.statements[0].changes.is_empty());
            assert!(step.statements[1].creates.is_empty());
            assert_eq!(step.statements[1].changes, set(&["t"]));
            assert!(step.statements[2].creates.is_empty());
            assert_eq!(step.statements[2].changes, set(&["t"]));

            let merged = step.merged();
            assert_eq!(merged.creates, set(&["t"]));
            assert_eq!(merged.changes, set(&["t"]));
            assert_eq!(merged.outputs, set(&["t"]));
        }
    }

    #[test]
    fn alter_and_copy_from_change_and_create_view_creates() {
        let alter = sqlparser_assets("ALTER TABLE customers ADD COLUMN email TEXT;").unwrap();
        assert!(alter.creates.is_empty());
        assert_eq!(alter.changes, set(&["customers"]));
        assert_eq!(alter.outputs, set(&["customers"]));

        let alter_view = sqlparser_assets("ALTER VIEW v AS SELECT * FROM customers;").unwrap();
        assert!(alter_view.creates.is_empty());
        assert_eq!(alter_view.changes, set(&["v"]));
        assert_eq!(alter_view.outputs, set(&["v"]));

        let view = read_under_both("CREATE VIEW v AS SELECT * FROM a");
        assert_eq!(view[0].creates, set(&["v"]));
        assert!(view[0].changes.is_empty());
        assert_eq!(view[0].outputs, set(&["v"]));

        let copy_from = read_under_both("COPY t FROM 'in.csv'");
        assert!(copy_from[0].creates.is_empty());
        assert_eq!(copy_from[0].changes, set(&["t"]));
        assert_eq!(copy_from[0].outputs, set(&["t"]));
    }

    // ---- Fallback SQL reader: join-tables and projection elision ----

    #[test]
    fn fallback_reads_all_join_tables_shapes() {
        let using_left = "\
-- generated: join-tables on orders, customers
-- operation: {\"arguments\":{\"kind\":\"left\",\"using\":[\"customer_id\"]},\"on\":\"orders\",\"operation\":\"join-tables\",\"reads\":{\"other\":\"customers\"}}
CREATE OR REPLACE TABLE \"joined\" AS
SELECT customer_id, COLUMNS(orders.* EXCLUDE (customer_id)), COLUMNS(customers.* EXCLUDE (customer_id)) AS 'customers_\\0'
FROM orders
LEFT JOIN customers USING (customer_id);
";
        // Confirm upstream sqlparser-rs still rejects `COLUMNS(t.* EXCLUDE (k))`, so this test
        // exercises the fallback projection-elision path rather than passing by accident.
        assert!(
            Parser::parse_sql(&DuckDbDialect {}, using_left).is_err(),
            "upstream sqlparser-rs now parses COLUMNS(... EXCLUDE ...) directly"
        );

        let step = sqlparser_step(using_left);
        assert_eq!(step.read_by, [ReadBy::Sqlparser]);
        assert!(step.unread.is_empty(), "{:?}", step.unread);
        assert_eq!(step.is_query, [false]);
        assert_eq!(step.lines, [3]);
        assert_eq!(step.statements.len(), 1);
        assert_eq!(step.statements[0].creates, set(&["joined"]));
        assert!(step.statements[0].changes.is_empty());
        assert_eq!(step.statements[0].outputs, set(&["joined"]));
        assert_eq!(step.statements[0].inputs, set(&["orders", "customers"]));
        assert_eq!(
            step.statements[0].kinds.get("joined"),
            Some(&AssetKind::Table)
        );
        assert_eq!(
            step.statements[0].kinds.get("orders"),
            Some(&AssetKind::Table)
        );
        assert_eq!(
            step.statements[0].kinds.get("customers"),
            Some(&AssetKind::Table)
        );

        let cases: &[(&str, &str, &[&str])] = &[
            (
                "CREATE OR REPLACE TABLE \"joined\" AS\n\
                 SELECT customer_id, region, COLUMNS(orders.* EXCLUDE (customer_id, region)), \
                 COLUMNS(customers.* EXCLUDE (customer_id, region)) AS 'customers_\\0'\n\
                 FROM orders\n\
                 FULL JOIN customers USING (customer_id, region);\n",
                "joined",
                &["orders", "customers"],
            ),
            (
                "CREATE OR REPLACE TABLE \"joined\" AS\n\
                 SELECT \"customer id\", COLUMNS(\"my orders\".* EXCLUDE (\"customer id\")), \
                 COLUMNS(customers.* EXCLUDE (\"customer id\")) AS 'customers_\\0'\n\
                 FROM \"my orders\"\n\
                 LEFT JOIN customers USING (\"customer id\");\n",
                "joined",
                &["my orders", "customers"],
            ),
            (
                "CREATE OR REPLACE TABLE \"joined\" AS\n\
                 SELECT orders.*, COLUMNS(customers.*) AS 'customers_\\0'\n\
                 FROM orders\n\
                 INNER JOIN customers ON orders.customer_id = customers.id;\n",
                "joined",
                &["orders", "customers"],
            ),
            (
                "CREATE OR REPLACE TABLE \"joined\" AS\n\
                 SELECT orders.*, COLUMNS(\"o's\".*) AS 'o''s_\\0'\n\
                 FROM orders\n\
                 CROSS JOIN \"o's\";\n",
                "joined",
                &["orders", "o's"],
            ),
            (
                "CREATE OR REPLACE TABLE \"joined\" AS\n\
                 SELECT orders.*\n\
                 FROM orders\n\
                 SEMI JOIN customers USING (customer_id);\n",
                "joined",
                &["orders", "customers"],
            ),
            (
                "CREATE OR REPLACE TABLE \"joined\" AS\n\
                 SELECT orders.*\n\
                 FROM orders\n\
                 ANTI JOIN customers USING (customer_id);\n",
                "joined",
                &["orders", "customers"],
            ),
        ];

        for (sql, target, inputs) in cases {
            let step = sqlparser_step(sql);
            assert_eq!(step.read_by, [ReadBy::Sqlparser], "{sql}");
            assert!(step.unread.is_empty(), "{sql}: {:?}", step.unread);
            assert_eq!(step.statements.len(), 1, "{sql}");
            assert_eq!(step.statements[0].creates, set(&[target]), "{sql}");
            assert_eq!(step.statements[0].inputs, set(inputs), "{sql}");
        }
    }

    #[test]
    fn fallback_projection_elision_handles_nested_from_distinct_from_ctes_and_from_first() {
        // `FROM` inside EXTRACT/TRIM, dot-qualified `.from`, and `IS [NOT] DISTINCT FROM`
        // must not prematurely terminate the projection list.
        let sql = "CREATE TABLE r AS \
                   SELECT EXTRACT(YEAR FROM d), TRIM(BOTH ' ' FROM s), t.from, \
                   a IS DISTINCT FROM b, a IS NOT DISTINCT FROM b, \
                   COLUMNS(t.* EXCLUDE (k)), COLUMNS(u.* EXCLUDE (k)) AS 'u_\\0' \
                   FROM t LEFT JOIN u USING (k);";
        let step = sqlparser_step(sql);
        assert_eq!(step.read_by, [ReadBy::Sqlparser]);
        assert!(step.unread.is_empty());
        assert_eq!(step.statements[0].creates, set(&["r"]));
        assert_eq!(step.statements[0].inputs, set(&["t", "u"]));

        // CTE using COLUMNS(... EXCLUDE ...) and outer query using COLUMNS(... EXCLUDE ...):
        // CTE name stays internal and is filtered out of external inputs.
        let ctas_with_cte = "CREATE OR REPLACE TABLE out AS\n\
                             WITH base AS (\n\
                                 SELECT k, COLUMNS(orders.* EXCLUDE (k)) FROM orders\n\
                             )\n\
                             SELECT k, COLUMNS(base.* EXCLUDE (k)), COLUMNS(customers.* EXCLUDE (k)) AS 'c_\\0'\n\
                             FROM base LEFT JOIN customers USING (k);";
        let step = sqlparser_step(ctas_with_cte);
        assert_eq!(step.read_by, [ReadBy::Sqlparser]);
        assert!(step.unread.is_empty());
        assert_eq!(step.statements[0].creates, set(&["out"]));
        assert_eq!(step.statements[0].inputs, set(&["orders", "customers"]));
        assert_eq!(step.statements[0].internal, set(&["base"]));

        // Derived subquery in FROM and single-quoted file path preserve file classification.
        let derived_and_file = "SELECT k, COLUMNS(sub.* EXCLUDE (k)) \
                                FROM (SELECT k, COLUMNS(raw.* EXCLUDE (k)) FROM 'Data/Raw.csv' AS raw) AS sub \
                                JOIN customers USING (k);";
        let step = sqlparser_step(derived_and_file);
        assert_eq!(step.read_by, [ReadBy::Sqlparser]);
        assert_eq!(step.is_query, [true]);
        assert_eq!(
            step.statements[0].inputs,
            set(&["Data/Raw.csv", "customers"])
        );
        assert_eq!(
            step.statements[0].kinds.get("Data/Raw.csv"),
            Some(&AssetKind::File)
        );

        // DuckDB FROM-first query with COLUMNS(... EXCLUDE ...).
        let from_first = "FROM orders LEFT JOIN customers USING (customer_id) \
                          SELECT customer_id, COLUMNS(orders.* EXCLUDE (customer_id)), \
                          COLUMNS(customers.* EXCLUDE (customer_id)) AS 'customers_\\0';";
        let step = sqlparser_step(from_first);
        assert_eq!(step.read_by, [ReadBy::Sqlparser]);
        assert_eq!(step.is_query, [true]);
        assert_eq!(step.statements[0].inputs, set(&["orders", "customers"]));
    }

    #[test]
    fn fallback_projection_elision_keeps_broken_and_join_tables_mixed_steps_separate() {
        let mixed = "CREATE OR REPLACE TABLE \"joined\" AS\n\
                     SELECT customer_id, COLUMNS(orders.* EXCLUDE (customer_id)), \
                     COLUMNS(customers.* EXCLUDE (customer_id)) AS 'customers_\\0'\n\
                     FROM orders\n\
                     LEFT JOIN customers USING (customer_id);\n\
                     CREATE TABL broken AS SELECT 1;\n";
        let step = sqlparser_step(mixed);
        assert_eq!(step.read_by, [ReadBy::Sqlparser, ReadBy::Nothing]);
        assert_eq!(step.statements[0].creates, set(&["joined"]));
        assert_eq!(step.statements[0].inputs, set(&["orders", "customers"]));
        assert_eq!(
            step.unread,
            [UnreadStatement {
                statement: 2,
                line: 5
            }]
        );

        // Unbalanced parens before FROM or missing FROM must stay unread.
        for bad in [
            "SELECT COLUMNS(orders.* FROM orders;",
            "SELECT COLUMNS(orders.* EXCLUDE (k));",
        ] {
            let step = sqlparser_step(bad);
            assert_eq!(step.read_by, [ReadBy::Nothing], "{bad}");
            assert_eq!(step.unread.len(), 1, "{bad}");
        }
    }

    /// app_db and warehouse remote, local_crm a SQLite file.
    fn shop_connections() -> ConnectionCatalog {
        ConnectionCatalog::from([
            ("app_db".to_string(), ConnectionAssetTarget::Remote),
            ("warehouse".to_string(), ConnectionAssetTarget::Remote),
            (
                "local_crm".to_string(),
                ConnectionAssetTarget::LocalFile("data/crm.sqlite".to_string()),
            ),
        ])
    }

    fn table(catalog: Option<&str>, schema: Option<&str>, name: &str) -> Relation {
        Relation::Table(duckdb_lineage::TableName {
            catalog: catalog.map(str::to_string),
            schema: schema.map(str::to_string),
            name: name.to_string(),
        })
    }

    // DuckDB's reading names a three-part table by catalogue and schema and a two-part one
    // by schema alone: a first part naming a connection, in any case, puts the table on
    // it, and the same bare name elsewhere stays a local table.
    #[test]
    fn duckdbs_reading_keeps_a_connections_tables_apart_from_local_ones() {
        let connections = shop_connections();
        let naming = Naming {
            connections: &connections,
            whole_names: false,
        };
        let statement = duckdb_lineage::Statement {
            text: String::new(),
            line: 1,
            byte_range: None,
            form: duckdb_lineage::Form::CreateTable,
            reads: vec![
                table(Some("APP_DB"), Some("public"), "orders"),
                table(Some("warehouse"), Some("raw"), "Orders"),
                table(None, None, "orders"),
                table(None, Some("main"), "items"),
                table(None, Some("local_crm"), "customers"),
            ],
            produces: vec![table(None, Some("app_db"), "summary")],
            destroys: vec![table(Some("warehouse"), Some("raw"), "old")],
            with: Vec::new(),
            calls: vec![TableCall {
                function: "postgres_query".to_string(),
                args: vec![duckdb_lineage::Arg {
                    name: None,
                    value: ArgValue::String("app_db".to_string()),
                }],
            }],
            options: Vec::new(),
        };
        let assets = duckdb_statement_named(&statement, naming);
        assert_eq!(
            assets.inputs,
            set(&[
                "app_db.public.orders",
                "app_db:",
                "data/crm.sqlite",
                "items",
                "orders",
                "warehouse.raw.orders",
            ])
        );
        assert_eq!(assets.kinds["app_db.public.orders"], AssetKind::Remote);
        assert_eq!(assets.kinds["warehouse.raw.orders"], AssetKind::Remote);
        assert_eq!(assets.kinds["app_db:"], AssetKind::Remote);
        assert_eq!(assets.kinds["orders"], AssetKind::Table);
        assert_eq!(assets.kinds["data/crm.sqlite"], AssetKind::File);
        assert_eq!(
            assets.through_connections["data/crm.sqlite"],
            set(&["local_crm.customers"])
        );
        assert_eq!(assets.creates, set(&["app_db.summary"]));
        assert_eq!(assets.kinds["app_db.summary"], AssetKind::Remote);
        assert_eq!(assets.destroys, set(&["warehouse.raw.old"]));
        assert!(assets.unread_table_functions.is_empty());

        // With no connections the same statement reads as it always has.
        let plain = duckdb_statement(&statement);
        assert_eq!(plain.inputs, set(&["customers", "items", "orders"]));
        assert_eq!(plain.creates, set(&["summary"]));
        assert_eq!(plain.unread_table_functions, set(&["postgres_query"]));
    }

    // sqlparser-rs's reading places the same names the same way, and writing into a local
    // connection's database file changes that file.
    #[test]
    fn sqlparsers_reading_keeps_a_connections_tables_apart_from_local_ones() {
        let sql = "CREATE TABLE joined AS SELECT * FROM app_db.public.orders \
                   JOIN Warehouse.raw.orders USING (id) JOIN orders USING (id) \
                   JOIN local_crm.customers USING (id);\n\
                   INSERT INTO local_crm.notes SELECT * FROM main.items;\n\
                   DROP TABLE app_db.stale;\n";
        let step = read_sql_with_connections(sql, "duckdb", None, &shop_connections());
        let merged = step.merged();
        assert_eq!(
            merged.inputs,
            set(&[
                "app_db.public.orders",
                "data/crm.sqlite",
                "items",
                "orders",
                "warehouse.raw.orders",
            ])
        );
        assert_eq!(merged.creates, set(&["joined"]));
        assert_eq!(merged.changes, set(&["data/crm.sqlite"]));
        assert_eq!(merged.destroys, set(&["app_db.stale"]));
        assert_eq!(
            merged.through_connections["data/crm.sqlite"],
            set(&["local_crm.customers", "local_crm.notes"])
        );
        // Without connections, nothing changes from today's reading.
        assert_eq!(
            read_sql_for_engine_with(sql, "duckdb", None),
            read_sql_with_connections(sql, "duckdb", None, &ConnectionCatalog::new())
        );
        assert_eq!(
            read_sql_for_engine_with(sql, "duckdb", None)
                .merged()
                .inputs,
            set(&["customers", "items", "orders"])
        );
    }

    // A query sent to a connection is read in its dialect, without DuckDB, and every
    // table it names is on that connection, qualifiers kept; a `WITH` name is not a read.
    #[test]
    fn a_query_on_a_connection_reads_that_connections_tables() {
        let remote = test_reading::with(
            |_| panic!("a query on a connection is not read by DuckDB"),
            || {
                read_sql_on_connection(
                    "WITH base AS (SELECT * FROM public.orders) \
                     SELECT DISTINCT ON (k) k, v::text FROM base JOIN items USING (k)",
                    "postgres",
                    "app_db",
                    &ConnectionAssetTarget::Remote,
                    Some("Recent"),
                )
            },
        );
        let merged = remote.merged();
        assert_eq!(
            merged.inputs,
            set(&["app_db.items", "app_db.public.orders"])
        );
        assert_eq!(merged.kinds["app_db.items"], AssetKind::Remote);
        assert_eq!(merged.creates, set(&["Recent"]));
        assert_eq!(merged.internal, set(&["base"]));

        let none = read_sql_on_connection(
            "SELECT 1",
            "postgres",
            "app_db",
            &ConnectionAssetTarget::Remote,
            None,
        )
        .merged();
        assert_eq!(none.inputs, set(&["app_db:"]));
        assert!(none.outputs.is_empty());

        let file = ConnectionAssetTarget::LocalFile("data/crm.sqlite".to_string());
        let local = read_sql_on_connection(
            "SELECT * FROM customers",
            "duckdb",
            "local_crm",
            &file,
            None,
        )
        .merged();
        assert_eq!(local.inputs, set(&["data/crm.sqlite"]));
        assert_eq!(local.kinds["data/crm.sqlite"], AssetKind::File);
        assert_eq!(
            local.through_connections["data/crm.sqlite"],
            set(&["local_crm.customers"])
        );
    }

    // A passthrough function's connection is named by its position: the first argument,
    // or `snowflake_query`'s second in its `__arc_conn_<alias>` form. An alias anywhere
    // else, the query text included, is not the connection.
    #[test]
    fn a_passthrough_call_names_its_connection_by_position() {
        let mut connections = shop_connections();
        connections.insert("wh".to_string(), ConnectionAssetTarget::Remote);
        let read =
            |sql: &str| read_sql_with_connections(sql, "duckdb", None, &connections).merged();
        let named = read("SELECT * FROM postgres_query('app_db', 'SELECT 1')");
        assert_eq!(named.inputs, set(&["app_db:"]));
        let snowflake = read("SELECT * FROM snowflake_query('SELECT 1', '__arc_conn_wh')");
        assert_eq!(snowflake.inputs, set(&["wh:"]));

        for sql in [
            "SELECT * FROM postgres_query('elsewhere', 'app_db')",
            "SELECT * FROM postgres_query('__arc_conn_app_db', 'SELECT 1')",
            "SELECT * FROM snowflake_query('wh', 'SELECT 1')",
            "SELECT * FROM snowflake_query('SELECT 1', 'wh')",
            "SELECT * FROM snowflake_query('__arc_conn_wh', 'SELECT 1')",
        ] {
            let other = read(sql);
            assert!(other.inputs.is_empty(), "{sql}: {:?}", other.inputs);
            assert_eq!(other.unread_table_functions.len(), 1, "{sql}");
        }

        // DuckDB's reading takes the same positions.
        let naming = Naming {
            connections: &connections,
            whole_names: false,
        };
        let call = |function: &str, args: &[&str]| duckdb_lineage::Statement {
            text: String::new(),
            line: 1,
            byte_range: None,
            form: duckdb_lineage::Form::Query,
            reads: Vec::new(),
            produces: Vec::new(),
            destroys: Vec::new(),
            with: Vec::new(),
            calls: vec![TableCall {
                function: function.to_string(),
                args: args
                    .iter()
                    .map(|text| duckdb_lineage::Arg {
                        name: None,
                        value: ArgValue::String(text.to_string()),
                    })
                    .collect(),
            }],
            options: Vec::new(),
        };
        let inputs = |statement| duckdb_statement_named(&statement, naming).inputs;
        assert_eq!(
            inputs(call("snowflake_query", &["SELECT 1", "__arc_conn_wh"])),
            set(&["wh:"])
        );
        assert!(inputs(call("postgres_query", &["elsewhere", "app_db"])).is_empty());
    }

    // A path a query on a remote connection reads is the remote engine's, not a file here;
    // on a local database file's connection DuckDB reads it, so it stays a file read.
    #[test]
    fn a_path_in_a_remote_query_is_not_a_local_read() {
        let sql = "SELECT * FROM read_csv('x.csv')";
        let remote = read_sql_on_connection(
            sql,
            "postgres",
            "app_db",
            &ConnectionAssetTarget::Remote,
            None,
        )
        .merged();
        assert_eq!(remote.inputs, set(&["app_db:"]));
        let file = ConnectionAssetTarget::LocalFile("data/crm.sqlite".to_string());
        let local = read_sql_on_connection(sql, "duckdb", "local_crm", &file, None).merged();
        assert_eq!(local.inputs, set(&["data/crm.sqlite", "x.csv"]));
        assert_eq!(local.kinds["x.csv"], AssetKind::File);
    }
}
