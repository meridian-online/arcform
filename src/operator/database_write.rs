//! `database_write@1` sends a table of the Protocol to a table in a declared database
//! connection: it replaces the rows there, or adds the rows whose key is not there yet.
//!
//! The write is one transaction, so a failure part way leaves the rows that were there.
//! Before anything is written the step is refused, with the cause named, when the
//! connection is read-only, when the table exists and neither the step says
//! `existing: true` nor arc remembers this step making it, when the columns differ,
//! when other tables point at the rows a replace would delete, when the table's storage
//! cannot undo a failed write, and when the key of an `add_new` is empty or repeated.
//!
//! What is there is read first through a read-only attach ([`crate::database`]). The
//! write then runs in a DuckDB in arc's own process, where the Protocol's database is
//! attached read-only and the destination read-write. The table itself is never
//! dropped, so its indexes, permissions and views stay.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Instant;

use serde::Deserialize;
use serde_yaml::Value;

use crate::asset_kind::AssetKind;
use crate::connection::{Connection, ConnectionType};
use crate::database::{Destination, TableRef};
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::operator::column_transform::{validate_column_name, validate_table_ref};
use crate::operator::table_cells::{failed, preview_table};
use crate::operator::{ConnectionUse, OpAssets, OpConnection, OpContext, Operator};
use crate::state::MadeTable;

const NAME: &str = "database_write";

/// The name the Protocol's own database is attached under while the step writes. A
/// connection's name starts with a letter, so it is never this.
const PROTOCOL: &str = "__arc_protocol";

/// How long reading what is at the destination may take where the step sets no
/// `timeout_sec:`.
const DESCRIBE_SECONDS: u64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    /// The destination ends up holding exactly the step's rows.
    Replace,
    /// Rows whose key is not in the destination are added; every other row is left.
    AddNew,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DatabaseWriteConfig {
    /// Table or view in the Protocol's database.
    table: String,
    /// The declared connection to write to.
    connection: String,
    /// The destination table, as `name` or `schema.name`.
    into: String,
    mode: Mode,
    /// The columns that say whether a row is already there. `add_new` only.
    #[serde(default)]
    key: Vec<String>,
    /// The destination was there before this step, and the step's author chose it.
    #[serde(default)]
    existing: bool,
}

impl DatabaseWriteConfig {
    pub(crate) fn parse(with: &Value) -> Result<Self> {
        let refuse = |message: String| Error::ManifestValidation(format!("{NAME}: {message}"));
        let cfg: Self = serde_yaml::from_value(with.clone())
            .map_err(|e| refuse(format!("invalid `with:` config: {e}")))?;
        validate_table_ref(NAME, "table", &cfg.table)?;
        if crate::manifest::check_protocol_name(&cfg.connection).is_err() {
            return Err(refuse(
                "`connection` must be the name of a connection declared under connections:"
                    .to_string(),
            ));
        }
        cfg.destination().map_err(refuse)?;
        match cfg.mode {
            Mode::Replace if !cfg.key.is_empty() => {
                return Err(refuse(
                    "`key` is for mode: add_new; a replace writes every row, so remove it"
                        .to_string(),
                ));
            }
            Mode::AddNew if cfg.key.is_empty() => {
                return Err(refuse(
                    "mode: add_new needs `key`, the columns that say whether a row is \
                     already in the table"
                        .to_string(),
                ));
            }
            _ => {}
        }
        let mut seen = BTreeSet::new();
        for column in &cfg.key {
            validate_column_name(NAME, "key", column)?;
            if !seen.insert(column.to_lowercase()) {
                return Err(refuse(format!("`key` names {column} more than once")));
            }
        }
        Ok(cfg)
    }

    /// `into`, read as a table's name.
    fn destination(&self) -> std::result::Result<TableRef, String> {
        if self.into.bytes().any(|b| b < 0x20) {
            return Err("`into` contains invalid control characters".to_string());
        }
        self.into
            .parse::<TableRef>()
            .map_err(|why| format!("`into` must be a table as name or schema.name: {why}"))
    }
}

pub(crate) struct DatabaseWrite;

impl Operator for DatabaseWrite {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    /// What the destination holds is outside the Protocol: someone may have changed it
    /// since the last run, and no hash of the step's inputs says so.
    fn always_runs(&self) -> bool {
        true
    }

    fn publishes(&self) -> bool {
        true
    }

    fn connection<'a>(&self, with: &'a Value) -> Option<ConnectionUse<'a>> {
        Some(ConnectionUse {
            name: with.get("connection")?.as_str()?,
            writes: true,
            reads: with.get("table").and_then(Value::as_str),
        })
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = DatabaseWriteConfig::parse(with)?;
        let mut assets = OpAssets::default();
        let dest = cfg
            .destination()
            .map_err(|why| Error::ManifestValidation(format!("{NAME}: {why}")))?;
        let remote = match &dest.schema {
            Some(schema) => format!("{}.{}.{}", cfg.connection, schema, dest.name),
            None => format!("{}.{}", cfg.connection, dest.name),
        };
        assets.record_produces(remote, AssetKind::Remote);
        // Recorded as written so `AssetGraph` can resolve connection-qualified names
        // (`upstream.orders`) against `connections:`, match tables another operator made
        // as `schema.table`, and fall back to the bare table name for SQL steps and
        // checks.
        assets.record_reads(cfg.table, AssetKind::Table);
        Ok(assets)
    }

    fn preview_sql(&self, with: &Value, _dir: &Path) -> Result<Option<String>> {
        Ok(Some(preview_table(
            &DatabaseWriteConfig::parse(with)?.table,
        )))
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = DatabaseWriteConfig::parse(with)?;
        let Some(handed) = ctx.connection.as_ref() else {
            return Err(failed(
                NAME,
                format!(
                    "connection '{}' was not handed to the step; it runs as a step of \
                     `arc run`",
                    cfg.connection
                ),
            ));
        };
        let started = Instant::now();
        let step = Write {
            cfg: &cfg,
            handed,
            ctx,
            deadline: ctx.timeout.map(|limit| started + limit),
            settling: Arc::new(AtomicBool::new(false)),
        };
        let scrubbed = |message: &str| {
            ctx.scrubber
                .scrub(&crate::engine::scrub_secrets(message, &handed.scrub))
        };
        let report = step
            .run()
            .map_err(|stop| stop_to_error(ctx.step_name, stop, scrubbed))?;
        let into = report.into.to_string();
        let mut stderr = match (cfg.mode, report.created) {
            (_, true) => format!(
                "{NAME}: created {into} in {} with {} row(s)\n",
                cfg.connection, report.inserted
            ),
            (Mode::Replace, false) => format!(
                "{NAME}: replaced the rows of {into} in {}: {} deleted, {} inserted\n",
                cfg.connection, report.deleted, report.inserted
            ),
            (Mode::AddNew, false) => format!(
                "{NAME}: added {} row(s) to {into} in {}; {} were already there\n",
                report.inserted, cfg.connection, report.already_present
            ),
        };
        if cfg.mode == Mode::Replace && report.inserted == 0 {
            stderr.push_str(&format!(
                "{NAME}: {} had no rows, so {into} is now empty\n",
                ctx.step_name
            ));
        }
        if report.created && !report.recorded_address {
            let mysql_localhost = handed.connection.r#type == ConnectionType::Mysql
                && handed
                    .connection
                    .host
                    .as_deref()
                    .is_some_and(|host| host.trim().eq_ignore_ascii_case("localhost"));
            if mysql_localhost {
                stderr.push_str(&format!(
                    "{NAME}: connection '{}' names host 'localhost' on MySQL, which \
                     connects through a socket rather than a TCP address, so arc has not \
                     recorded making {into} (use a TCP address such as 127.0.0.1, or add \
                     existing: true to step '{}' before its next run)\n",
                    cfg.connection, ctx.step_name
                ));
            } else {
                stderr.push_str(&format!(
                    "{NAME}: arc cannot tell from connection '{}' alone which database it \
                     made {into} in (it names no one host and database of its own), and \
                     has not recorded making it: add existing: true to step '{}' before \
                     its next run\n",
                    cfg.connection, ctx.step_name
                ));
            }
        } else if report.created && !cfg.existing {
            stderr.push_str(&format!(
                "{NAME}: To run this on another computer, add existing: true to step '{}'\n",
                ctx.step_name
            ));
        }
        Ok(StepOutput {
            stderr,
            stdout: None,
            report: Some(serde_json::json!({
                "connection": cfg.connection,
                "into": into,
                "created": report.created,
                "deleted": report.deleted,
                "inserted": report.inserted,
                "already_present": report.already_present,
                "added_columns": report.added_columns,
                "seconds": (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
            })),
            child_run: None,
        })
    }
}

/// Where a connection's database is, as arc remembers the tables a step made there:
/// `<type>://<host>:<port>/<database>` for a PostgreSQL or MySQL server, or
/// `<type>://<canonical path>` for a SQLite or DuckDB file on this machine. `ambient`
/// reads the environment the database's client reads.
///
/// `None` where that cannot be told: a server whose host or database the connection
/// leaves to the client's environment, a host list or socket folder, MySQL `localhost`
/// (which connects via Unix socket ignoring `port:` and `MYSQL_TCP_PORT`), or a port
/// variable that holds no number. A table is then never taken to be one the step made. A
/// port the connection leaves out is the one the client will use: its variable's, else
/// its type's own.
pub(crate) fn address(
    connection: &Connection,
    dir: &Path,
    ambient: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let kind = connection.r#type;
    let (usual, variable) = match kind {
        ConnectionType::Postgres => (5432, "PGPORT"),
        ConnectionType::Mysql => (3306, "MYSQL_TCP_PORT"),
        ConnectionType::Sqlite | ConnectionType::Duckdb => {
            let path = connection.path.as_deref()?;
            return kind.is_local_file(Some(path)).then(|| {
                format!(
                    "{}://{}",
                    kind.canonical_name(),
                    canonical(&dir.join(path)).display()
                )
            });
        }
        _ => return None,
    };
    fn named(value: &Option<String>) -> Option<&str> {
        value.as_deref().filter(|v| !v.trim().is_empty())
    }
    let host = named(&connection.host)?;
    // A list of hosts is tried in turn by the client, so which one answered is not
    // known; a socket's folder is a path, and MySQL's `localhost` connects through a
    // socket ignoring `port:` and `MYSQL_TCP_PORT`, so where it leads is not known
    // either.
    if host.contains(',')
        || host.starts_with('/')
        || host.starts_with('@')
        || (kind == ConnectionType::Mysql && host.eq_ignore_ascii_case("localhost"))
    {
        return None;
    }
    let database = named(&connection.database)?;
    let port = match (connection.port, ambient(variable)) {
        (Some(port), _) => port,
        (None, Some(set)) if !set.trim().is_empty() => set.trim().parse().ok()?,
        (None, _) => usual,
    };
    Some(format!(
        "{}://{}:{port}/{database}",
        kind.canonical_name(),
        host.to_lowercase()
    ))
}

/// Whether the client would be given a list of hosts to try in turn: in the
/// connection's `host:`, or, for PostgreSQL where it names none, in `PGHOST`.
fn several_hosts(connection: &Connection, ambient: impl Fn(&str) -> Option<String>) -> bool {
    let own = connection
        .host
        .as_deref()
        .filter(|host| !host.trim().is_empty());
    match own {
        Some(host) => host.contains(','),
        None => {
            connection.r#type == ConnectionType::Postgres
                && ambient("PGHOST").is_some_and(|host| host.contains(','))
        }
    }
}

/// `path` with its links followed. Where the file is not there yet, the part that is
/// there is followed and the rest kept as written.
pub(crate) fn canonical(path: &Path) -> std::path::PathBuf {
    if let Ok(whole) = path.canonicalize() {
        return whole;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
            canonical(parent).join(name)
        }
        _ => path.to_path_buf(),
    }
}

/// Whether `file` is `input` under another name, or a file somewhere inside the folder
/// `input` under another name: a hard link reaches an input from outside its path.
/// What cannot be looked at is taken to be the file. On Windows, paths alone are
/// compared.
pub(crate) fn same_file_within(file: &Path, input: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = match std::fs::metadata(file) {
            Ok(meta) => meta,
            // A file that is not there yet is no one's.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        };
        let mut visited = BTreeSet::new();
        holds(input, (meta.dev(), meta.ino()), file, &mut visited)
    }
    #[cfg(not(unix))]
    {
        file == input
    }
}

/// Whether `path` is the file with this device and inode, or a folder with it inside.
/// Symbolic links to folders are followed while tracking visited `(dev, ino)` pairs so
/// a hard link inside a linked folder is still caught and a link cycle terminates.
#[cfg(unix)]
fn holds(path: &Path, file: (u64, u64), at: &Path, visited: &mut BTreeSet<(u64, u64)>) -> bool {
    use std::os::unix::fs::MetadataExt;
    let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let own = match std::fs::symlink_metadata(path) {
        Ok(own) => own,
        Err(e) => return !gone(&e),
    };
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) => return !gone(&e),
    };
    if meta.is_file() {
        return (meta.dev(), meta.ino()) == file;
    }
    if !meta.is_dir() {
        return false;
    }
    if own.file_type().is_symlink() && canonical(at).starts_with(canonical(path)) {
        return true;
    }
    if !visited.insert((meta.dev(), meta.ino())) {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return true;
    };
    entries.into_iter().any(|entry| match entry {
        Ok(entry) => holds(&entry.path(), file, at, visited),
        Err(_) => true,
    })
}

/// Whether two column names are one, as DuckDB, which ignores case, reads them.
fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// A quoted identifier, as DuckDB reads one.
fn ident(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

/// Names, joined for a message.
fn list<S: AsRef<str>>(names: &[S]) -> String {
    names
        .iter()
        .map(AsRef::as_ref)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Why a write stopped.
#[derive(Debug, PartialEq)]
enum Stop {
    /// It was refused or it failed, for this reason, and nothing was written.
    Failed(String),
    /// It failed and what it left is not what was there before, or is not known: a
    /// write the database did not confirm, or a table it could not take away again.
    /// The reason says which, and is never set aside for the time limit.
    Unsure(String),
    /// It failed and its rows were undone, and it left something that was not there
    /// before, which the reason names: an empty table MySQL kept. The next run can go
    /// on from it, and the reason is never set aside for the time limit.
    Left(String),
    /// The step's time limit ran out, and nothing was written.
    TimedOut,
}

impl From<String> for Stop {
    fn from(message: String) -> Self {
        Stop::Failed(message)
    }
}

impl Stop {
    /// A plain failure once the step's time limit has run out is the limit running
    /// out, whatever DuckDB or the database called it.
    fn once(self, expired: bool) -> Self {
        match self {
            Stop::Failed(_) if expired => Stop::TimedOut,
            other => other,
        }
    }
}

/// Map a [`Stop`] to the runner [`Error`] that controls retryability.
fn stop_to_error(step: &str, stop: Stop, scrub: impl Fn(&str) -> String) -> Error {
    match stop {
        Stop::TimedOut => Error::StepTimeout {
            step: step.to_string(),
        },
        Stop::Failed(message) | Stop::Left(message) => failed(NAME, scrub(&message)),
        // Not a failure the runner tries again: what the first attempt left has to
        // be looked at before anything writes there a second time.
        Stop::Unsure(message) => Error::StepExecution {
            step: step.to_string(),
            source: std::io::Error::other(format!("{NAME}: {}", scrub(&message))),
        },
    }
}

/// The table of the write's own that an `add_new` reads the step's rows into.
const STAGED: &str = "__arc_rows";

/// What a statement that was not started says, its step's time limit having run out.
const OUT_OF_TIME: &str = "the step's time limit ran out";

impl Plan {
    /// The destination's name for the step's column `column`.
    fn their_name<'a>(&'a self, column: &'a str) -> &'a str {
        self.source
            .iter()
            .position(|(ours, _)| same_name(ours, column))
            .map_or(column, |at| self.columns[at].as_str())
    }
}

/// What one write did.
struct Report {
    into: TableRef,
    created: bool,
    deleted: usize,
    inserted: usize,
    already_present: usize,
    added_columns: Vec<String>,
    /// Whether the connection had an address arc could record the made table under.
    recorded_address: bool,
}

/// What a write will do, settled before anything is written.
struct Plan {
    /// The destination, with its schema, spelt as the database spells it.
    into: TableRef,
    /// It is not there, and the step makes it.
    create: bool,
    /// The step's columns, each with its DuckDB type, in the step's order.
    source: Vec<(String, String)>,
    /// The destination's name for each of the step's columns, in the same order.
    columns: Vec<String>,
    /// The step's columns the destination lacks, which are added to it.
    add: Vec<(String, String)>,
    /// arc remembers this step making the destination, or makes it now.
    made_here: bool,
    /// Where this connection reaches, resolved once before attaching so a redirected
    /// symbolic link during the write cannot record the wrong database.
    address: Option<String>,
    /// The destination has one or more triggers, so row counts are verified before COMMIT.
    has_triggers: bool,
    /// Lowercased destination column names whose MySQL type is fixed-width `CHAR`,
    /// which strips trailing ASCII spaces on retrieval.
    trim_key_columns: BTreeSet<String>,
}

struct Write<'a> {
    cfg: &'a DatabaseWriteConfig,
    handed: &'a OpConnection,
    ctx: &'a OpContext<'a>,
    /// When the step's time limit runs out, which bounds every part of it.
    deadline: Option<Instant>,
    /// The write has failed and is being undone, which the time limit must not stop.
    settling: Arc<AtomicBool>,
}

impl Write<'_> {
    /// The step's own name, as a message names it.
    fn step(&self) -> &str {
        self.ctx.step_name
    }

    /// The whole step, inside its time limit: a failure once the limit has passed is the
    /// limit running out, whatever DuckDB or the database called it.
    fn run(&self) -> std::result::Result<Report, Stop> {
        self.run_inside()
            .map_err(|stop| stop.once(self.in_time().is_err()))
    }

    /// Refuse to start anything more once the step's time limit has run out.
    fn in_time(&self) -> std::result::Result<(), String> {
        match self.deadline {
            Some(deadline) if Instant::now() >= deadline => Err(OUT_OF_TIME.to_string()),
            _ => Ok(()),
        }
    }

    fn run_inside(&self) -> std::result::Result<Report, Stop> {
        let connection = &self.handed.connection;
        let name = &self.handed.name;
        if connection.read_only != Some(false) {
            return Err(Stop::Failed(format!(
                "connection '{name}' is read-only. Set read_only: false on it to let this \
                 Protocol write there"
            )));
        }
        // The client tries a list of hosts in turn, so the server whose table is
        // checked need not be the one then written to.
        if several_hosts(connection, |name| std::env::var(name).ok()) {
            return Err(Stop::Failed(format!(
                "connection '{name}' lists several hosts, and {NAME} cannot tell which \
                 one it would write to: name one host"
            )));
        }
        let asked = self.cfg.destination()?;
        let Some(resolved) = crate::database::resolved_name(connection, &asked) else {
            return Err(Stop::Failed(format!(
                "connection '{name}' is a {} database, which {NAME} cannot write to: it \
                 writes to postgres, mysql, sqlite and duckdb connections",
                connection.r#type.canonical_name()
            )));
        };
        let resolved = resolved.map_err(|e| e.message)?;
        self.in_time()?;
        let conn = self.open_session()?;
        // One limit over all that follows: attaching source connections, reading the
        // step's table (which may be a view that takes long to work out), and the write.
        // The limit is looked at before each part starts, and the watcher stops the one
        // it runs out in.
        let (plan, report) = within(&conn, self.deadline, &self.settling, || {
            self.in_time()?;
            self.attach_sources(&conn)?;
            self.in_time()?;
            let source = self.source_columns(&conn)?;
            self.in_time()?;
            let rows = self.rows(&conn, &source)?;
            // What is at the destination is read as late as it can be, so that as
            // little time as may be passes between the checks made of it and the write.
            // Resolve the connection's address once here, before attaching, so a
            // redirected symlink mid-write cannot record the wrong database.
            self.in_time()?;
            let here = self.address();
            let destination = self.destination(&resolved)?;
            let plan = self.plan(resolved, destination, source, here)?;
            self.in_time()?;
            self.attach(&conn)?;
            let target = self.target_of(&plan.into);
            self.in_time()?;
            let keys = self.check_key(&conn, &plan, &target, &rows)?;
            let report = self.write(&conn, &plan, &target, &rows, &keys)?;
            Ok::<_, Stop>((plan, report))
        })?;
        if plan.made_here {
            self.remember_at(plan.address.as_deref(), &report.into, &plan.source);
        }
        Ok(report)
    }

    /// Where this step's connection reaches, if that can be told. See [`address`].
    fn address(&self) -> Option<String> {
        address(&self.handed.connection, self.ctx.dir, |name| {
            std::env::var(name).ok()
        })
    }

    /// Have the runner record that this step made `into` with `columns` at `address`.
    /// Nothing is recorded where the connection's address could not be told.
    fn remember_at(&self, address: Option<&str>, into: &TableRef, columns: &[(String, String)]) {
        let Some(address) = address else {
            return;
        };
        let made = MadeTable {
            address: address.to_string(),
            table: into.to_string(),
            columns: columns.to_vec(),
        };
        *self
            .handed
            .made_now
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(made);
    }

    /// Record columns MySQL already committed via `ADD COLUMN` before a later failure, so
    /// the next run knows the table now carries them and refuses a step that drops them.
    fn remember_added_columns(&self, plan: &Plan, into: &TableRef, added: &[(String, String)]) {
        let mut columns = self
            .handed
            .made
            .as_ref()
            .map(|made| made.columns.clone())
            .unwrap_or_default();
        for (column, ty) in added {
            if !columns
                .iter()
                .any(|(existing, _)| same_name(existing, column))
            {
                columns.push((column.clone(), ty.clone()));
            }
        }
        self.remember_at(plan.address.as_deref(), into, &columns);
    }

    /// `into` as the write's DuckDB names it.
    fn target_of(&self, into: &TableRef) -> String {
        format!(
            "{}.{}.{}",
            ident(&self.handed.name),
            ident(into.schema.as_deref().unwrap_or_default()),
            ident(&into.name)
        )
    }

    /// Where the write takes the step's rows from. An `add_new` reads them once, here,
    /// into a table of the write's own, and checks, compares and inserts that one
    /// reading: a view need not give the same rows twice. A `replace` reads them once
    /// as it is, in its insert.
    fn rows(
        &self,
        conn: &duckdb::Connection,
        source: &[(String, String)],
    ) -> std::result::Result<String, String> {
        let select = source
            .iter()
            .map(|(column, _)| ident(column))
            .collect::<Vec<_>>()
            .join(", ");
        let read = format!("SELECT {select} FROM ({})", preview_table(&self.cfg.table));
        if self.cfg.mode != Mode::AddNew {
            return Ok(format!("({read})"));
        }
        conn.execute_batch(&format!("CREATE OR REPLACE TEMP TABLE {STAGED} AS {read};"))
            .map_err(|e| format!("read `{}`: {e}", self.cfg.table))?;
        Ok(format!("temp.main.{STAGED}"))
    }

    /// What the database holds at `table`, read through a read-only attach that is
    /// closed again before the write opens the database.
    fn destination(&self, table: &TableRef) -> std::result::Result<Option<Destination>, String> {
        // What is left of the step's limit, in the whole seconds the read counts in.
        let seconds = self.deadline.map_or(DESCRIBE_SECONDS, |deadline| {
            // Rounded up, so the read is never stopped short of the step's own limit.
            (deadline
                .saturating_duration_since(Instant::now())
                .as_secs_f64()
                .ceil() as u64)
                .max(1)
        });
        let attached = crate::database::open_before_write(
            &self.handed.name,
            &self.handed.connection,
            &self.handed.env,
            self.ctx.dir,
            seconds,
        )
        .map_err(|e| e.message)?;
        attached.destination(table, seconds).map_err(|e| e.message)
    }

    /// A DuckDB in memory with the Protocol's own database attached read-only and made
    /// the one a bare table name is looked for in.
    fn open_session(&self) -> std::result::Result<duckdb::Connection, String> {
        let config = duckdb::Config::default()
            .with("autoinstall_known_extensions", "false")
            .map_err(|e| e.to_string())?;
        let conn =
            crate::scratch_duckdb::open_in_memory_with_flags(config).map_err(|e| e.to_string())?;
        let path = self.ctx.db_path.display().to_string();
        conn.execute_batch(&format!(
            "ATTACH '{}' AS {PROTOCOL} (READ_ONLY); USE {PROTOCOL};",
            path.replace('\'', "''")
        ))
        .map_err(|e| format!("open the Protocol's database {path}: {e}"))?;
        // A time with a zone is one moment, and MySQL is handed it as a time on a clock.
        // The clock is UTC whichever computer runs the step, not that computer's own.
        // Without DuckDB's `icu` extension there is no such setting, and UTC is the only
        // clock DuckDB has.
        let _ = conn.execute_batch("SET TimeZone = 'UTC';");
        Ok(conn)
    }

    /// Attach any read-only source connections that the step's table or view reads from.
    /// Runs inside [`within`] so attaching a slow source is bounded by `timeout_sec:`.
    fn attach_sources(&self, conn: &duckdb::Connection) -> std::result::Result<(), String> {
        // The step's table may be a view over other connections, which are attached
        // read-only before it is read. The destination is attached later, to write.
        let sources = &self.handed.sources;
        if !sources.temp_files.is_empty() || !sources.env_vars.is_empty() {
            return Err(format!(
                "`{}` reads a connection that hands DuckDB a credential through its \
                 environment, which {NAME} cannot do",
                self.cfg.table
            ));
        }
        for statement in sources
            .install_statements
            .iter()
            .chain(&sources.attach_statements)
        {
            self.in_time()?;
            conn.execute_batch(statement).map_err(|e| {
                format!(
                    "arc could not open a connection `{}` reads: {e}",
                    self.cfg.table
                )
            })?;
        }
        // A MySQL source's `TINYINT(1)` is read as the number it holds, as the
        // destination's is written. Without MySQL's extension there is no such setting.
        if !sources.attach_statements.is_empty() {
            let _ = conn.execute_batch("SET mysql_tinyint1_as_boolean = false;");
        }
        // A source may have left its own database as the default.
        conn.execute_batch(&format!("USE {PROTOCOL};"))
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// The columns of the step's table, each with its DuckDB type.
    fn source_columns(
        &self,
        conn: &duckdb::Connection,
    ) -> std::result::Result<Vec<(String, String)>, String> {
        let table = &self.cfg.table;
        let columns = conn
            .prepare(&format!("DESCRIBE {}", preview_table(table)))
            .and_then(|mut stmt| {
                stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<duckdb::Result<Vec<_>>>()
            })
            .map_err(|e| format!("read `{table}`: {e}"))?;
        for column in &self.cfg.key {
            if !columns.iter().any(|(name, _)| same_name(name, column)) {
                return Err(format!(
                    "`key` names {column}, which is not a column of `{table}`"
                ));
            }
        }
        Ok(columns)
    }

    /// Settle what the write does, or refuse it. Nothing has been written.
    fn plan(
        &self,
        resolved: TableRef,
        destination: Option<Destination>,
        source: Vec<(String, String)>,
        here: Option<String>,
    ) -> std::result::Result<Plan, String> {
        let name = &self.handed.name;
        let step = self.step();
        let Some(destination) = destination else {
            return Ok(Plan {
                into: resolved,
                create: true,
                columns: source.iter().map(|(column, _)| column.clone()).collect(),
                source,
                add: Vec::new(),
                made_here: true,
                address: here,
                has_triggers: false,
                trim_key_columns: BTreeSet::new(),
            });
        };
        let description = &destination.description;
        let into = TableRef::new(description.schema.as_deref(), &description.name);
        if destination.is_view {
            return Err(format!(
                "{into} is a view in {name}, and {NAME} writes to a table; name a table \
                 in `into`"
            ));
        }
        // What arc remembers counts only for this table at this address: a connection
        // pointed at another database holds another table, whatever it is called.
        let made = self.handed.made.as_ref().filter(|made| {
            here.as_deref() == Some(made.address.as_str()) && made.table == into.to_string()
        });
        if made.is_none() && !self.cfg.existing {
            return Err(format!(
                "{into} already exists in {name}, and this Protocol did not make it. If \
                 you mean to use it, add existing: true to step '{step}'"
            ));
        }
        if !description.transactional {
            return Err(format!(
                "{into} uses MySQL's {} storage, which cannot undo a failed write",
                destination.engine.as_deref().unwrap_or("non-transactional")
            ));
        }
        if self.cfg.mode == Mode::Replace && destination.is_partition {
            return Err(format!(
                "{into} is one partition of a table, and a table that refers to the whole \
                 table can lose rows when a partition's are deleted. Replace the whole \
                 table, or use mode: add_new"
            ));
        }
        if self.cfg.mode == Mode::Replace
            && let Some(theirs) = &destination.partition_referenced_by
        {
            return Err(format!(
                "{theirs} refers to the rows of a partition of {into}, and deleting them \
                 could delete its rows too. Use mode: add_new, or remove the foreign key"
            ));
        }
        if self.cfg.mode == Mode::Replace {
            let this = into.to_string();
            let pointing: BTreeSet<&str> = description
                .referenced_by
                .iter()
                .map(|key| key.from.as_str())
                .filter(|from| *from != this)
                .collect();
            if !pointing.is_empty() {
                return Err(format!(
                    "{into} cannot be replaced: {} point to its rows",
                    list(&pointing.into_iter().collect::<Vec<_>>())
                ));
            }
        }

        // A column is matched whatever its case, and written under the table's spelling.
        let theirs: BTreeMap<String, &str> = description
            .columns
            .iter()
            .map(|column| (column.name.to_lowercase(), column.name.as_str()))
            .collect();
        let ours: BTreeSet<String> = source
            .iter()
            .map(|(column, _)| column.to_lowercase())
            .collect();
        let lacking: Vec<(String, String)> = source
            .iter()
            .filter(|(column, _)| !theirs.contains_key(&column.to_lowercase()))
            .cloned()
            .collect();
        let needed: Vec<&str> = description
            .columns
            .iter()
            .filter(|column| {
                column.nullable == Some(false)
                    && !destination.fills_itself.contains(&column.name)
                    && !ours.contains(&column.name.to_lowercase())
            })
            .map(|column| column.name.as_str())
            .collect();
        let mut differs = Vec::new();
        if let Some(made) = made {
            // In a table the step made, a new column is added. Any other change is the
            // author's to make: arc never drops a table to change its shape.
            let gone: Vec<&str> = made
                .columns
                .iter()
                .filter(|(column, _)| !ours.contains(&column.to_lowercase()))
                .map(|(column, _)| column.as_str())
                .collect();
            if !gone.is_empty() {
                differs.push(format!(
                    "{step} no longer has {}, which it had when it made {into}",
                    list(&gone)
                ));
            }
            // A column the step put there and the table has lost is not put back: the
            // rows already there would hold nothing in it.
            let lost: Vec<&str> = lacking
                .iter()
                .filter(|(column, _)| made.columns.iter().any(|(put, _)| same_name(put, column)))
                .map(|(column, _)| column.as_str())
                .collect();
            if !lost.is_empty() {
                differs.push(format!(
                    "{into} no longer has {}, which {step} put there",
                    list(&lost)
                ));
            }
            for (column, was) in &made.columns {
                if let Some((_, now)) = source.iter().find(|(ours, _)| same_name(ours, column))
                    && now != was
                {
                    differs.push(format!(
                        "{column} was {was} when {step} made {into}, and is now {now}"
                    ));
                }
            }
        } else if !lacking.is_empty() {
            let names: Vec<&str> = lacking.iter().map(|(column, _)| column.as_str()).collect();
            differs.push(format!("{step} has {}, which {into} lacks", list(&names)));
        }
        if !needed.is_empty() {
            differs.push(format!(
                "{into} needs {}, which {step} lacks",
                list(&needed)
            ));
        }
        if !differs.is_empty() {
            return Err(format!(
                "{into} does not match {step}: {}",
                differs.join("; ")
            ));
        }
        let columns = source
            .iter()
            .map(|(column, _)| {
                theirs
                    .get(&column.to_lowercase())
                    .map_or_else(|| column.clone(), |spelt| spelt.to_string())
            })
            .collect();
        let trim_key_columns = if self.handed.connection.r#type == ConnectionType::Mysql {
            description
                .columns
                .iter()
                .filter(|column| {
                    let ty = column.r#type.to_lowercase();
                    ty == "char" || ty.starts_with("char(")
                })
                .map(|column| column.name.to_lowercase())
                .collect()
        } else {
            BTreeSet::new()
        };
        Ok(Plan {
            into,
            create: false,
            columns,
            source,
            add: lacking,
            made_here: made.is_some(),
            address: here,
            has_triggers: !description.triggers.is_empty(),
            trim_key_columns,
        })
    }

    /// Refuse an `add_new` whose key is empty in some row, or the same in two, and give
    /// each key column as the destination holds it: a key is cast to the type of the
    /// column it is compared with, so that a value the table would store as another is
    /// compared, and counted, as that other. Empty for a `replace`.
    fn check_key(
        &self,
        conn: &duckdb::Connection,
        plan: &Plan,
        target: &str,
        rows: &str,
    ) -> std::result::Result<Vec<String>, String> {
        if self.cfg.mode != Mode::AddNew {
            return Ok(Vec::new());
        }
        let step = self.step();
        let into = &plan.into;
        let held: BTreeMap<String, String> = if plan.create {
            BTreeMap::new()
        } else {
            conn.prepare(&format!("DESCRIBE {target}"))
                .and_then(|mut stmt| {
                    stmt.query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?.to_lowercase(),
                            row.get::<_, String>(1)?,
                        ))
                    })?
                    .collect::<duckdb::Result<_>>()
                })
                .map_err(|e| format!("read the columns of {into}: {e}"))?
        };
        let keys: Vec<String> = self
            .cfg
            .key
            .iter()
            .map(|column| {
                let ours = format!("s.{}", ident(column));
                let theirs = plan.their_name(column).to_lowercase();
                match held.get(&theirs) {
                    Some(held_as)
                        if held_as.eq_ignore_ascii_case("VARCHAR")
                            && plan.trim_key_columns.contains(&theirs) =>
                    {
                        format!("rtrim(CAST({ours} AS {held_as}), ' ')")
                    }
                    Some(held_as) => format!("CAST({ours} AS {held_as})"),
                    // A key column the step is about to add holds nothing yet.
                    None => ours,
                }
            })
            .collect();
        let key = list(&self.cfg.key);
        let count = |sql: String| -> std::result::Result<usize, String> {
            conn.query_row(&sql, [], |row| row.get::<_, usize>(0))
                .map_err(|e| format!("a {key} of {step} cannot be held as {into} holds it: {e}"))
        };
        let empty = count(format!(
            "SELECT count(*) FROM {rows} s WHERE {}",
            keys.iter()
                .map(|column| format!("{column} IS NULL"))
                .collect::<Vec<_>>()
                .join(" OR ")
        ))?;
        if empty > 0 {
            return Err(format!("{empty} rows of {step} have no {key}"));
        }
        let repeated = count(format!(
            "SELECT count(*) FROM (SELECT 1 FROM {rows} s GROUP BY {} HAVING count(*) > 1)",
            keys.join(", ")
        ))?;
        if repeated > 0 {
            return Err(format!(
                "{repeated} values of {key} appear more than once in {step}"
            ));
        }
        Ok(keys)
    }

    /// Attach the destination, as the run's own prelude for this connection attaches it.
    fn attach(&self, conn: &duckdb::Connection) -> std::result::Result<(), String> {
        let prelude = &self.handed.prelude;
        let name = &self.handed.name;
        // DuckDB runs inside arc's own process here, whose environment arc does not
        // change. No connection this step writes to asks for either today; one that
        // came to would otherwise be attached without its credential.
        if !prelude.temp_files.is_empty() || !prelude.env_vars.is_empty() {
            return Err(format!(
                "connection '{name}' hands DuckDB a credential through its environment, \
                 which {NAME} cannot do"
            ));
        }
        // MySQL's settings come last: its extension has to be loaded to know them.
        let settings = crate::database::settings_before_write(&self.handed.connection);
        for statement in prelude
            .install_statements
            .iter()
            .map(String::as_str)
            .chain(prelude.attach_statements.iter().map(String::as_str))
            .chain(std::iter::once(settings))
        {
            conn.execute_batch(statement)
                .map_err(|e| format!("arc could not open connection '{name}': {e}"))?;
        }
        Ok(())
    }

    /// Whether the MySQL server holds `table` now, asked of the server itself: DuckDB's
    /// own list of its tables was read before the step tried to make one. `None` where
    /// the server could not be asked.
    fn mysql_holds(&self, conn: &duckdb::Connection, table: &TableRef) -> Option<bool> {
        self.mysql_asks(conn, table, "CAST(COUNT(*) AS CHAR)")
            .map(|n| n != "0")
    }

    /// The storage MySQL keeps `table` in, where the server says.
    fn mysql_engine(&self, conn: &duckdb::Connection, table: &TableRef) -> Option<String> {
        self.mysql_asks(conn, table, "CAST(MAX(ENGINE) AS CHAR)")
    }

    /// One value MySQL's own catalogue holds of `table`, asked on the writing session.
    fn mysql_asks(
        &self,
        conn: &duckdb::Connection,
        table: &TableRef,
        what: &str,
    ) -> Option<String> {
        let asks = format!(
            "SELECT {what} AS n FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = '{}' AND TABLE_NAME = '{}'",
            mysql_text(table.schema.as_deref().unwrap_or_default()),
            mysql_text(&table.name)
        );
        conn.query_row(
            &format!(
                "SELECT n::VARCHAR FROM mysql_query('{}', '{}')",
                self.handed.name.replace('\'', "''"),
                asks.replace('\'', "''")
            ),
            [],
            |row| row.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
    }

    /// Whether MySQL's `table` already holds `column`, asked of the server itself after
    /// an `ALTER TABLE ... ADD COLUMN` failure. `None` where the server could not be
    /// asked.
    fn mysql_has_column(
        &self,
        conn: &duckdb::Connection,
        table: &TableRef,
        column: &str,
    ) -> Option<bool> {
        let asks = format!(
            "SELECT CAST(COUNT(*) AS CHAR) AS n FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = '{}' AND TABLE_NAME = '{}' \
             AND LOWER(COLUMN_NAME) = LOWER('{}')",
            mysql_text(table.schema.as_deref().unwrap_or_default()),
            mysql_text(&table.name),
            mysql_text(column)
        );
        conn.query_row(
            &format!(
                "SELECT n::VARCHAR FROM mysql_query('{}', '{}')",
                self.handed.name.replace('\'', "''"),
                asks.replace('\'', "''")
            ),
            [],
            |row| row.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .map(|n| n != "0")
    }

    /// The schema and table name as the database's own catalogue spells a table this
    /// step just created, so the made-table record matches what the next run reads back
    /// (for example `main.orders` when the step wrote `into: MAIN.orders`). PostgreSQL
    /// preserves the exact quoted spelling given to `CREATE TABLE` and matches it
    /// case-sensitively, so it keeps `asked` without an extra round trip.
    fn canonical_created_into(&self, conn: &duckdb::Connection, asked: &TableRef) -> TableRef {
        let schema = asked.schema.as_deref().unwrap_or_default();
        let name = asked.name.as_str();
        let sql_lit = |value: &str| format!("'{}'", value.replace('\'', "''"));
        let found: Option<(String, String)> = match self.handed.connection.r#type {
            ConnectionType::Duckdb => conn
                .query_row(
                    &format!(
                        "SELECT schema_name, table_name FROM duckdb_tables() \
                         WHERE database_name = {} AND lower(schema_name) = lower({}) \
                         AND lower(table_name) = lower({}) \
                         ORDER BY (schema_name = {} AND table_name = {}) DESC LIMIT 1",
                        sql_lit(&self.handed.name),
                        sql_lit(schema),
                        sql_lit(name),
                        sql_lit(schema),
                        sql_lit(name),
                    ),
                    [],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .ok(),
            ConnectionType::Sqlite => {
                let query = format!(
                    "SELECT name FROM sqlite_master WHERE type = 'table' \
                     AND lower(name) = lower({}) \
                     ORDER BY (name = {}) DESC LIMIT 1",
                    sql_lit(name),
                    sql_lit(name),
                );
                conn.query_row(
                    &format!(
                        "SELECT name::VARCHAR FROM sqlite_query({}, {})",
                        sql_lit(&self.handed.name),
                        sql_lit(&query),
                    ),
                    [],
                    |row| Ok(("main".to_string(), row.get::<_, String>(0)?)),
                )
                .ok()
            }
            ConnectionType::Mysql => {
                let (s, t) = (mysql_text(schema), mysql_text(name));
                let query = format!(
                    "SELECT CAST(TABLE_SCHEMA AS CHAR) AS s, CAST(TABLE_NAME AS CHAR) AS t \
                     FROM information_schema.TABLES \
                     WHERE LOWER(TABLE_SCHEMA) = LOWER('{s}') AND LOWER(TABLE_NAME) = LOWER('{t}') \
                     ORDER BY (TABLE_SCHEMA = '{s}' AND TABLE_NAME = '{t}') DESC LIMIT 1"
                );
                conn.query_row(
                    &format!(
                        "SELECT s::VARCHAR, t::VARCHAR FROM mysql_query({}, {})",
                        sql_lit(&self.handed.name),
                        sql_lit(&query),
                    ),
                    [],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .ok()
            }
            _ => None,
        };
        match found {
            Some((s, t)) => TableRef::new(Some(&s), &t),
            None => asked.clone(),
        }
    }

    /// The write itself: one transaction, rolled back whole on any failure.
    fn write(
        &self,
        conn: &duckdb::Connection,
        plan: &Plan,
        target: &str,
        rows: &str,
        keys: &[String],
    ) -> std::result::Result<Report, Stop> {
        let mysql = self.handed.connection.r#type == ConnectionType::Mysql;
        let sqlite = self.handed.connection.r#type == ConnectionType::Sqlite;
        // Verify row counts before COMMIT whenever the destination has triggers (which
        // can drop or delete rows) or is SQLite (where `ON CONFLICT REPLACE`/`IGNORE`
        // can silently delete an existing row or skip a new one).
        let check_counts = !plan.create && (plan.has_triggers || sqlite);
        let select = plan
            .source
            .iter()
            .map(|(column, _)| ident(column))
            .collect::<Vec<_>>()
            .join(", ");
        let columns = plan
            .columns
            .iter()
            .map(|column| ident(column))
            .collect::<Vec<_>>()
            .join(", ");
        // No statement starts once the step's time limit has run out.
        let run = |sql: &str| {
            self.in_time()?;
            conn.execute(sql, []).map_err(|e| e.to_string())
        };
        let batch = |sql: &str| {
            self.in_time()?;
            conn.execute_batch(sql).map_err(|e| e.to_string())
        };
        let count_rows = |sql: &str| -> std::result::Result<usize, String> {
            self.in_time()?;
            conn.query_row(sql, [], |row| row.get::<_, usize>(0))
                .map_err(|e| e.to_string())
        };
        // Undoing a failed write is never refused or stopped for the time limit.
        let settle = |sql: &str| conn.execute_batch(sql).map_err(|e| e.to_string());
        // The rows an add_new inserts are worked out before the transaction opens: a
        // table is not read and written through one connection at once.
        let mut insert_from = format!("SELECT {select} FROM {rows} s");
        let mut offered = None;
        let mut expected_new = None;
        let mut expected_replace = None;
        if self.cfg.mode == Mode::AddNew && !plan.create {
            offered = Some(count_rows(&format!("SELECT count(*) FROM {rows}"))?);
            let there = self
                .cfg
                .key
                .iter()
                .zip(keys)
                .map(|(column, ours)| format!("t.{} = {ours}", ident(plan.their_name(column))))
                .collect::<Vec<_>>()
                .join(" AND ");
            // A key column the step is about to add holds nothing yet, so every row is new.
            let adds_key = self
                .cfg
                .key
                .iter()
                .any(|column| plan.add.iter().any(|(added, _)| same_name(added, column)));
            let new_rows = if adds_key {
                insert_from.clone()
            } else {
                format!(
                    "SELECT {select} FROM {rows} s WHERE NOT EXISTS \
                     (SELECT 1 FROM {target} t WHERE {there})"
                )
            };
            batch(&format!(
                "CREATE OR REPLACE TEMP TABLE __arc_new_rows AS {new_rows};"
            ))?;
            if check_counts {
                expected_new = Some(count_rows("SELECT count(*) FROM temp.main.__arc_new_rows")?);
            }
            insert_from = "SELECT * FROM temp.main.__arc_new_rows".to_string();
        } else if self.cfg.mode == Mode::Replace && check_counts {
            // Stage once so the offered count and the insert read the same rows.
            batch(&format!(
                "CREATE OR REPLACE TEMP TABLE {STAGED} AS {insert_from};"
            ))?;
            expected_replace = Some(count_rows(&format!(
                "SELECT count(*) FROM temp.main.{STAGED}"
            ))?);
            insert_from = format!("SELECT * FROM temp.main.{STAGED}");
        }

        let mut actual_into = plan.into.clone();
        let mut write_target = target.to_string();
        let mut created = false;
        let mut added_committed: Vec<(String, String)> = Vec::new();
        let left_added = |added: &[(String, String)], into: &TableRef, message: &str| {
            let names: Vec<&str> = added.iter().map(|(c, _)| c.as_str()).collect();
            Stop::Left(format!(
                "the write to {into} failed and its rows were undone: {message}. \
                 Added column(s) {} stayed on {into}",
                list(&names)
            ))
        };

        // MySQL commits DDL (`CREATE TABLE`, `ALTER TABLE`) implicitly: running either
        // inside `BEGIN TRANSACTION` would end the transaction before `INSERT`, letting
        // earlier insert batches commit on a partial failure. Run MySQL DDL before
        // `BEGIN TRANSACTION` so the row fill runs inside a genuine transaction.
        if mysql && plan.create {
            self.in_time()?;
            if let Err(message) = run(&format!(
                "CREATE TABLE {write_target} AS SELECT {select} FROM {rows} s LIMIT 0"
            )) {
                // Stop the timeout watcher before asking the server whether the table
                // was created, so a late interrupt does not turn a clean timeout into
                // an ambiguous `Stop::Unsure`.
                self.settling.store(true, Ordering::SeqCst);
                // MySQL may have made the table though the request to make it failed: it
                // keeps a table it creates, whatever follows. It is not dropped, since a
                // table there now may be one someone else made in the same moment.
                if self.mysql_holds(conn, &actual_into) != Some(false) {
                    return Err(Stop::Unsure(format!(
                        "the write to {actual_into} failed while {actual_into} was being \
                         created: {message}. The table may be there and empty, so look for \
                         it: drop it, or add existing: true to step '{}'",
                        self.step()
                    )));
                }
                return Err(Stop::Failed(format!(
                    "the write to {actual_into} failed and was undone, so it holds what it \
                     held before: {message}"
                )));
            }
            created = true;
            actual_into = self.canonical_created_into(conn, &actual_into);
            write_target = self.target_of(&actual_into);
            // MySQL made the table with the server's own choice of storage, and only
            // some can undo a failed write: no row goes into one that cannot.
            let engine_problem = match self.mysql_engine(conn, &actual_into) {
                Some(engine) if engine.eq_ignore_ascii_case("InnoDB") => None,
                Some(engine) => Some(format!(
                    "this server makes new tables with MySQL's {engine} storage, which \
                     cannot undo a failed write, so no rows were written"
                )),
                None => Some(
                    "arc could not find out which storage MySQL made the new table with, \
                     and so whether a failed write to it could be undone, so no rows were \
                     written"
                        .to_string(),
                ),
            };
            if let Some(message) = engine_problem {
                self.remember_at(plan.address.as_deref(), &actual_into, &plan.source);
                return Err(Stop::Left(format!(
                    "the write to {actual_into} failed and its rows were undone: {message}. \
                     {actual_into} was created by this step and is left there, empty"
                )));
            }
        } else if mysql && !plan.add.is_empty() {
            for (column, ty) in &plan.add {
                if let Err(message) = self.in_time() {
                    if plan.made_here && !added_committed.is_empty() {
                        self.remember_added_columns(plan, &actual_into, &added_committed);
                    }
                    if !added_committed.is_empty() {
                        return Err(left_added(&added_committed, &actual_into, &message));
                    }
                    return Err(Stop::Failed(message));
                }
                if let Err(message) = run(&format!(
                    "ALTER TABLE {write_target} ADD COLUMN {} {ty}",
                    ident(column)
                )) {
                    // Stop the timeout watcher before asking MySQL whether the column
                    // landed, since MySQL commits ADD COLUMN implicitly even if the
                    // client dropped or timed out waiting for the reply.
                    self.settling.store(true, Ordering::SeqCst);
                    match self.mysql_has_column(conn, &actual_into, column) {
                        Some(true) => {
                            added_committed.push((column.clone(), ty.clone()));
                            if plan.made_here {
                                self.remember_added_columns(plan, &actual_into, &added_committed);
                            }
                            return Err(left_added(&added_committed, &actual_into, &message));
                        }
                        Some(false) => {
                            if plan.made_here && !added_committed.is_empty() {
                                self.remember_added_columns(plan, &actual_into, &added_committed);
                            }
                            if !added_committed.is_empty() {
                                return Err(left_added(&added_committed, &actual_into, &message));
                            }
                            return Err(Stop::Failed(format!(
                                "the write to {actual_into} failed and was undone, so it holds \
                                 what it held before: {message}"
                            )));
                        }
                        None => {
                            if plan.made_here && !added_committed.is_empty() {
                                self.remember_added_columns(plan, &actual_into, &added_committed);
                            }
                            return Err(Stop::Unsure(format!(
                                "the write to {actual_into} failed while adding column {column}: \
                                 {message}. The column may have been added, so look at \
                                 {actual_into} before running this again"
                            )));
                        }
                    }
                }
                added_committed.push((column.clone(), ty.clone()));
            }
        }

        if let Err(message) = batch("BEGIN TRANSACTION;") {
            if mysql && plan.made_here && !added_committed.is_empty() {
                self.remember_added_columns(plan, &actual_into, &added_committed);
            }
            if created && mysql {
                self.remember_at(plan.address.as_deref(), &actual_into, &plan.source);
                return Err(Stop::Left(format!(
                    "the write to {actual_into} failed and its rows were undone: {message}. \
                     {actual_into} was created by this step and is left there, empty"
                )));
            }
            if mysql && !added_committed.is_empty() {
                return Err(left_added(&added_committed, &actual_into, &message));
            }
            return Err(Stop::Failed(format!(
                "the write to {actual_into} failed and was undone, so it holds what it \
                 held before: {message}"
            )));
        }

        let mut committing = false;
        let written = (|| {
            if !mysql && plan.create {
                run(&format!(
                    "CREATE TABLE {write_target} AS SELECT {select} FROM {rows} s LIMIT 0"
                ))?;
            } else if !mysql {
                for (column, ty) in &plan.add {
                    run(&format!(
                        "ALTER TABLE {write_target} ADD COLUMN {} {ty}",
                        ident(column)
                    ))?;
                }
            }
            let deleted = if self.cfg.mode == Mode::Replace && !plan.create {
                // DuckDB's MySQL extension answers a delete with no count of the rows
                // it deleted, so they are counted first, in the same transaction. MySQL
                // itself does the counting.
                let held = if mysql {
                    Some(count_rows(&format!("SELECT count(*) FROM {write_target}"))?)
                } else {
                    None
                };
                let deleted = run(&format!("DELETE FROM {write_target}"))?;
                held.unwrap_or(deleted)
            } else {
                0
            };
            let before_add = match expected_new {
                Some(_) => Some(count_rows(&format!("SELECT count(*) FROM {write_target}"))?),
                None => None,
            };
            let inserted = run(&format!(
                "INSERT INTO {write_target} ({columns}) {insert_from}"
            ))?;
            if let Some(expected) = expected_replace {
                let after = count_rows(&format!("SELECT count(*) FROM {write_target}"))?;
                if after != expected {
                    return Err(format!(
                        "{actual_into} ended with {after} row(s) after {expected} were \
                         offered (a trigger or conflict rule changed the rows)"
                    ));
                }
            }
            if let (Some(before), Some(expected)) = (before_add, expected_new) {
                let after = count_rows(&format!("SELECT count(*) FROM {write_target}"))?;
                if after != before + expected {
                    return Err(format!(
                        "{actual_into} ended with {after} row(s) instead of {} (a trigger \
                         or conflict rule changed existing or inserted rows)",
                        before + expected
                    ));
                }
            }
            // Past here the database has been asked to keep the write, so the limit is
            // looked at first and the request itself is not held to it.
            self.in_time()?;
            self.settling.store(true, Ordering::SeqCst);
            committing = true;
            settle("COMMIT;")?;
            Ok::<_, String>((deleted, inserted))
        })();
        let (deleted, inserted) = match written {
            Ok(counts) => counts,
            Err(message) => {
                self.settling.store(true, Ordering::SeqCst);
                let _ = settle("ROLLBACK;");
                if mysql && plan.made_here && !added_committed.is_empty() {
                    self.remember_added_columns(plan, &actual_into, &added_committed);
                }
                // The database was asked to keep the write and did not say it had: the
                // rows may be there or may not, and saying either would be a guess.
                if committing {
                    return Err(Stop::Unsure(format!(
                        "the write to {actual_into} was sent, and the database did not \
                         confirm it kept it, so look at {actual_into} before running this \
                         again: {message}"
                    )));
                }
                // MySQL keeps a table it was told to create, whatever follows. It is left
                // there, empty, and remembered as this step's, so the next run fills it:
                // by now another session may have put rows in it, which a drop would take.
                if created && mysql {
                    self.remember_at(plan.address.as_deref(), &actual_into, &plan.source);
                    return Err(Stop::Left(format!(
                        "the write to {actual_into} failed and its rows were undone: \
                         {message}. {actual_into} was created by this step and is left \
                         there, empty"
                    )));
                }
                if mysql && !added_committed.is_empty() {
                    return Err(left_added(&added_committed, &actual_into, &message));
                }
                return Err(Stop::Failed(format!(
                    "the write to {actual_into} failed and was undone, so it holds what \
                     it held before: {message}"
                )));
            }
        };
        if !mysql && plan.create {
            actual_into = self.canonical_created_into(conn, &actual_into);
        }
        Ok(Report {
            into: actual_into,
            created: plan.create,
            deleted,
            inserted,
            already_present: offered.map_or(0, |offered: usize| offered.saturating_sub(inserted)),
            added_columns: plan.add.iter().map(|(column, _)| column.clone()).collect(),
            recorded_address: plan.address.is_some(),
        })
    }
}

/// A value inside a single-quoted SQL string, as MySQL reads one.
fn mysql_text(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "''")
}

/// Run `work` on `conn`, interrupting DuckDB at `deadline`, which rolls back what the
/// work had begun. An interrupt stops only a statement that is running, so it is sent
/// again until the work ends, and no more once the work says it is `settling`: undoing
/// a failed write must finish.
fn within<T, E>(
    conn: &duckdb::Connection,
    deadline: Option<Instant>,
    settling: &Arc<AtomicBool>,
    work: impl FnOnce() -> std::result::Result<T, E>,
) -> std::result::Result<T, E> {
    let Some(deadline) = deadline else {
        return work();
    };
    let handle = conn.interrupt_handle();
    let settling = Arc::clone(settling);
    let (done, wait) = mpsc::channel::<()>();
    let mut pause = deadline.saturating_duration_since(Instant::now());
    let watcher = std::thread::spawn(move || {
        while wait.recv_timeout(pause) == Err(mpsc::RecvTimeoutError::Timeout)
            && !settling.load(Ordering::SeqCst)
        {
            handle.interrupt();
            pause = AGAIN;
        }
    });
    let result = work();
    drop(done);
    let _ = watcher.join();
    result
}

/// How long the watcher waits before interrupting a step past its limit again.
const AGAIN: std::time::Duration = std::time::Duration::from_millis(100);

/// What a step with this `with:` acts on, for the tests that hold the schema to it.
#[cfg(test)]
pub(crate) fn plan(with: &Value) -> Result<serde_json::Value> {
    let cfg = DatabaseWriteConfig::parse(with)?;
    Ok(serde_json::json!({
        "table": cfg.table,
        "connection": cfg.connection,
        "into": cfg.destination().expect("parse checked `into`").to_string(),
        "mode": match cfg.mode { Mode::Replace => "replace", Mode::AddNew => "add_new" },
        "key": cfg.key,
        "existing": cfg.existing,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(yaml: &str) -> Result<DatabaseWriteConfig> {
        DatabaseWriteConfig::parse(&serde_yaml::from_str(yaml).unwrap())
    }

    fn connection(yaml: &str) -> Connection {
        serde_yaml::from_str(yaml).unwrap()
    }

    #[test]
    fn a_key_goes_with_add_new_and_only_with_it() {
        let base = "table: t\nconnection: app_db\ninto: public.t\n";
        assert!(parse(&format!("{base}mode: replace\n")).is_ok());
        assert!(parse(&format!("{base}mode: add_new\nkey: [id]\n")).is_ok());
        let no_key = parse(&format!("{base}mode: add_new\n")).unwrap_err();
        assert!(no_key.to_string().contains("needs `key`"), "{no_key}");
        let stray = parse(&format!("{base}mode: replace\nkey: [id]\n")).unwrap_err();
        assert!(stray.to_string().contains("mode: add_new"), "{stray}");
        let twice = parse(&format!("{base}mode: add_new\nkey: [id, ID]\n")).unwrap_err();
        assert!(twice.to_string().contains("more than once"), "{twice}");
        let append = parse(&format!("{base}mode: append\n")).unwrap_err();
        assert!(append.to_string().contains("invalid `with:`"), "{append}");
    }

    #[test]
    fn into_is_one_table_name() {
        let with = |into: &str| {
            parse(&format!(
                "table: t\nconnection: app_db\ninto: '{into}'\nmode: replace\n"
            ))
        };
        assert!(with("orders").is_ok());
        assert!(with("sales.\"Order Items\"").is_ok());
        assert!(with("a.b.c").is_err());
        assert!(with("").is_err());
        let bad_connection = parse("table: t\nconnection: App-DB\ninto: t\nmode: replace\n");
        assert!(bad_connection.is_err());
    }

    #[test]
    fn a_connection_pointed_elsewhere_has_another_address() {
        let dir = Path::new("/work/shop");
        let none = |_: &str| None;
        let at = |yaml: &str| address(&connection(yaml), dir, none);
        let postgres = |host: &str, database: &str| {
            at(&format!(
                "type: postgres\nhost: {host}\ndatabase: {database}\n"
            ))
        };
        assert_eq!(
            postgres("DB.example", "app").as_deref(),
            Some("postgres://db.example:5432/app")
        );
        assert_ne!(
            postgres("db.example", "app"),
            postgres("db.example", "staging")
        );
        assert_ne!(
            postgres("db.example", "app"),
            postgres("other.example", "app")
        );
        // A port written out is the same address as the type's own port left out.
        assert_eq!(
            at("type: mysql\nhost: h\nport: 3306\ndatabase: d\n"),
            at("type: mysql\nhost: h\ndatabase: d\n")
        );
        // A server is never addressed by a `path:`, which its client does not read.
        assert_eq!(
            at("type: postgres\nhost: h\ndatabase: d\npath: data/app.duckdb\n").as_deref(),
            Some("postgres://h:5432/d")
        );
    }

    /// What the connection leaves to the client's environment is part of where it
    /// reaches. A port set there is the port; a host or database left to it cannot be
    /// told, and neither can a port that is no number, so there is no address at all
    /// and no table is taken to be one the step made.
    #[test]
    fn an_address_follows_the_clients_environment_or_is_not_given() {
        let dir = Path::new("/work/shop");
        let server = connection("type: postgres\nhost: h\ndatabase: d\n");
        let port = |set: Option<&'static str>| {
            address(&server, dir, move |name| {
                assert_eq!(name, "PGPORT");
                set.map(str::to_string)
            })
        };
        assert_eq!(port(None).as_deref(), Some("postgres://h:5432/d"));
        assert_eq!(port(Some("")).as_deref(), Some("postgres://h:5432/d"));
        assert_eq!(port(Some("6543")).as_deref(), Some("postgres://h:6543/d"));
        assert_ne!(port(Some("6543")), port(None));
        assert_eq!(port(Some("the usual")), None);
        let mysql = connection("type: mysql\nhost: h\ndatabase: d\n");
        assert_eq!(
            address(&mysql, dir, |name| (name == "MYSQL_TCP_PORT")
                .then(|| "3307".to_string()))
            .as_deref(),
            Some("mysql://h:3307/d")
        );
        let none = |_: &str| None;
        for partly in [
            // A list of hosts the client tries in turn, a socket's folder, and MySQL's
            // `localhost`, which connects via a Unix socket ignoring TCP port.
            "type: postgres\nhost: 'a.example,b.example'\ndatabase: d\n",
            "type: postgres\nhost: /var/run/postgresql\ndatabase: d\n",
            "type: postgres\ndatabase: d\n",
            "type: postgres\nhost: h\n",
            "type: mysql\nhost: ''\ndatabase: d\n",
            "type: mysql\nhost: localhost\ndatabase: d\n",
            "type: mysql\nhost: LOCALHOST\nport: 3307\ndatabase: d\n",
            "type: bigquery\ndatabase: sales\n",
        ] {
            assert_eq!(address(&connection(partly), dir, none), None, "{partly}");
        }
    }

    /// A step in `dir` whose Protocol database is `dir/shop.duckdb` and whose connection
    /// `app_db` is the DuckDB file `dir/app.duckdb`, run with `timeout`.
    fn run_step(
        dir: &Path,
        with: &str,
        timeout: Option<std::time::Duration>,
    ) -> Result<StepOutput> {
        let manifest = crate::manifest::Manifest::from_yaml_str(
            "name: shop\nconnections:\n  app_db:\n    type: duckdb\n    path: app.duckdb\n    \
             read_only: false\n",
        )
        .unwrap();
        let mut needs = crate::connection::Needs::none();
        needs.insert("app_db");
        let attaches = |needs: &crate::connection::Needs| {
            crate::connection::prelude_for(
                &manifest,
                needs,
                dir,
                &std::collections::HashMap::new(),
                &crate::connection::PreludeOptions {
                    mode: crate::connection::PreludeMode::Strict,
                    force_read_only: false,
                    include_install: true,
                    statically_linked: BTreeSet::new(),
                    installed_extensions: None,
                },
            )
            .unwrap()
        };
        let prelude = attaches(&needs);
        let handed = OpConnection {
            name: "app_db".to_string(),
            prelude,
            sources: attaches(&crate::connection::Needs::none()),
            connection: manifest.connections["app_db"].clone(),
            made: None,
            made_now: std::sync::Mutex::new(None),
            env: std::collections::HashMap::new(),
            scrub: Vec::new(),
        };
        let empty = std::collections::HashMap::new();
        let db_path = dir.join("shop.duckdb");
        let ctx = OpContext {
            dir,
            db_path: &db_path,
            env: &empty,
            dotenv: &empty,
            timeout,
            cache: None,
            packs: std::collections::HashMap::new(),
            step_name: "send",
            source_dir: dir,
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
            secrets: super::super::ResolvedStepSecrets::empty(),
            strip_env: super::super::no_strip_env(),
            scrubber: super::super::no_scrubber(),
            parent_inputs: super::super::no_parent_inputs(),
            connection: Some(handed),
        };
        DatabaseWrite.run(&serde_yaml::from_str(with).unwrap(), &ctx)
    }

    /// The step's time limit bounds reading its own table as much as the write: a view
    /// that would take hours to check for an empty or repeated key stops the step as a
    /// timeout, with nothing written. The view is made here and not by a run, which
    /// would itself count its rows.
    #[test]
    fn the_time_limit_covers_reading_the_steps_table() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap();
        duckdb::Connection::open(dir.join("shop.duckdb"))
            .unwrap()
            .execute_batch(
                "CREATE VIEW slow_regions AS \
                 SELECT (a.i * 1000000 + b.i)::VARCHAR AS region, 1 AS amount \
                 FROM range(1000000) a(i), range(1000000) b(i); \
                 CREATE TABLE two_regions AS \
                 SELECT * FROM (VALUES ('north', 10), ('south', 20)) AS t(region, amount);",
            )
            .unwrap();
        duckdb::Connection::open(dir.join("app.duckdb")).unwrap();
        let with = |table: &str| {
            format!(
                "table: {table}\nconnection: app_db\ninto: region_summary\n\
                 mode: add_new\nkey: [region]\n"
            )
        };
        let tables = || -> i64 {
            duckdb::Connection::open(dir.join("app.duckdb"))
                .unwrap()
                .query_row("SELECT count(*) FROM duckdb_tables()", [], |row| row.get(0))
                .unwrap()
        };

        let started = Instant::now();
        let limit = std::time::Duration::from_millis(500);
        let stopped = run_step(&dir, &with("slow_regions"), Some(limit)).unwrap_err();
        assert!(
            matches!(&stopped, Error::StepTimeout { step } if step == "send"),
            "{stopped}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "the step ran for {:?}",
            started.elapsed()
        );
        assert_eq!(tables(), 0, "no table was made");

        // A limit that has already run out starts nothing, however quick the step.
        let none = std::time::Duration::ZERO;
        let stopped = run_step(&dir, &with("two_regions"), Some(none)).unwrap_err();
        assert!(matches!(&stopped, Error::StepTimeout { .. }), "{stopped}");
        assert_eq!(tables(), 0, "no table was made");

        // The same step inside its limit writes, so the limit is what stopped the first.
        let long = std::time::Duration::from_secs(300);
        let report = run_step(&dir, &with("two_regions"), Some(long))
            .unwrap()
            .report
            .unwrap();
        assert_eq!(report["inserted"], 2, "{report}");
        assert_eq!(tables(), 1);
    }

    /// Once the limit has run out a plain failure is the limit running out. A write
    /// that may have landed, or a table left behind, is still said in its own words.
    #[test]
    fn the_time_limit_never_hides_a_write_that_may_have_landed() {
        let failed = || Stop::Failed("the row was refused".to_string());
        let unsure = || Stop::Unsure("the database did not confirm".to_string());
        assert_eq!(failed().once(false), failed());
        assert_eq!(failed().once(true), Stop::TimedOut);
        assert_eq!(unsure().once(false), unsure());
        assert_eq!(unsure().once(true), unsure());
        // Nor a table the failed write left behind.
        let left = || Stop::Left("an empty table is left there".to_string());
        assert_eq!(left().once(true), left());
        assert!(matches!(
            stop_to_error("send", unsure(), str::to_string),
            Error::StepExecution { ref step, .. } if step == "send"
        ));
        assert!(matches!(
            stop_to_error("send", Stop::TimedOut, str::to_string),
            Error::StepTimeout { ref step } if step == "send"
        ));
        assert!(matches!(
            stop_to_error("send", failed(), str::to_string),
            Error::StepFailed { .. }
        ));
    }

    /// A folder of an input that cannot be looked into is taken to hold the file.
    #[cfg(unix)]
    #[test]
    fn an_input_folder_that_cannot_be_read_is_taken_to_hold_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        std::fs::create_dir_all(dir.join("given/closed")).unwrap();
        std::fs::write(dir.join("given/closed/app.db"), b"x").unwrap();
        std::fs::hard_link(dir.join("given/closed/app.db"), dir.join("linked.db")).unwrap();
        // A file of its own, with one name and with two.
        std::fs::write(dir.join("single.db"), b"y").unwrap();
        std::fs::write(dir.join("other.db"), b"y").unwrap();
        std::fs::hard_link(dir.join("other.db"), dir.join("other-again.db")).unwrap();
        let given = dir.join("given");
        assert!(same_file_within(&dir.join("linked.db"), &given));
        assert!(same_file_within(
            &dir.join("linked.db"),
            &given.join("closed/app.db")
        ));
        assert!(!same_file_within(&dir.join("other.db"), &given));
        assert!(!same_file_within(
            &dir.join("other.db"),
            &dir.join("missing")
        ));
        assert!(!same_file_within(&dir.join("not-made-yet.db"), &given));
        // A file with one name is reached by a link to it inside the folder, and by
        // a link inside the folder to the folder it is in.
        std::fs::create_dir_all(dir.join("apart")).unwrap();
        std::fs::write(dir.join("apart/lone.db"), b"z").unwrap();
        assert!(!same_file_within(&dir.join("apart/lone.db"), &given));
        std::os::unix::fs::symlink(dir.join("apart/lone.db"), given.join("lone.db")).unwrap();
        assert!(same_file_within(&dir.join("apart/lone.db"), &given));
        std::fs::remove_file(given.join("lone.db")).unwrap();
        std::os::unix::fs::symlink(dir.join("apart"), given.join("apart")).unwrap();
        assert!(same_file_within(&dir.join("apart/lone.db"), &given));
        // A hard link to a file inside a folder reached only through a symlink in the
        // input is caught too.
        std::fs::hard_link(dir.join("apart/lone.db"), dir.join("lone-hard.db")).unwrap();
        assert!(same_file_within(&dir.join("lone-hard.db"), &given));
        assert!(!same_file_within(&dir.join("other.db"), &given));
        // A link round to the folder itself does not send the search round again.
        std::os::unix::fs::symlink(&given, given.join("round")).unwrap();
        assert!(!same_file_within(&dir.join("other.db"), &given));

        // What is in the folder and is neither a file nor a folder is not the file, and
        // neither is a link that leads nowhere.
        let _socket = std::os::unix::net::UnixListener::bind(given.join("socket")).unwrap();
        std::os::unix::fs::symlink(dir.join("nowhere.db"), given.join("dangling")).unwrap();
        assert!(!same_file_within(&dir.join("other.db"), &given));
        assert!(same_file_within(&dir.join("linked.db"), &given));

        // A link out of the folder to a file that cannot be looked at is taken to be it.
        std::fs::create_dir_all(dir.join("locked")).unwrap();
        std::fs::write(dir.join("locked/x.db"), b"w").unwrap();
        std::os::unix::fs::symlink(dir.join("locked/x.db"), given.join("peek")).unwrap();
        assert!(!same_file_within(&dir.join("other.db"), &given));
        let locked = dir.join("locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let shut = std::fs::metadata(locked.join("x.db")).is_err();
        let taken = same_file_within(&dir.join("other.db"), &given);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(taken, shut);
        std::fs::remove_file(given.join("peek")).unwrap();

        let closed = given.join("closed");
        // Not listable at all, then listable with nothing in it to be looked at.
        for mode in [0o000, 0o444] {
            std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(mode)).unwrap();
            // Root looks into any folder, so there is nothing to refuse there.
            let shut = std::fs::metadata(closed.join("app.db")).is_err();
            let taken = same_file_within(&dir.join("other.db"), &given);
            let single = same_file_within(&dir.join("single.db"), &given);
            std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(taken, shut, "mode {mode:o}");
            assert_eq!(single, shut, "mode {mode:o}");
        }
    }

    /// Column names are one whatever their case, in any script.
    #[test]
    fn column_names_are_compared_without_case() {
        assert!(same_name("Région", "RÉGION"));
        assert!(same_name("É", "é"));
        assert!(!same_name("region", "regions"));
    }

    #[test]
    fn a_list_of_hosts_is_found_where_the_client_reads_it() {
        let none = |_: &str| None;
        let listed = |name: &str| (name == "PGHOST").then(|| "a.example,b.example".to_string());
        let one = |name: &str| (name == "PGHOST").then(|| "a.example".to_string());
        let at = |yaml: &str| connection(yaml);
        assert!(several_hosts(&at("type: postgres\nhost: 'a,b'\n"), none));
        assert!(!several_hosts(&at("type: postgres\nhost: a\n"), none));
        // The connection's own host is the one used, whatever the environment lists.
        assert!(!several_hosts(&at("type: postgres\nhost: a\n"), listed));
        assert!(several_hosts(&at("type: postgres\ndatabase: d\n"), listed));
        assert!(!several_hosts(&at("type: postgres\ndatabase: d\n"), one));
        assert!(!several_hosts(&at("type: postgres\ndatabase: d\n"), none));
        // PGHOST is PostgreSQL's alone.
        assert!(!several_hosts(&at("type: mysql\ndatabase: d\n"), listed));
    }

    #[test]
    fn a_file_is_addressed_by_its_canonical_path() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap();
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(dir.join("data/app.sqlite"), b"").unwrap();
        let named = |kind: &str, path: &str| {
            address(
                &connection(&format!("type: {kind}\npath: {path}\n")),
                &dir,
                |_| None,
            )
            .expect("a file has an address")
        };
        let plain = named("sqlite", "data/app.sqlite");
        assert_eq!(
            plain,
            format!("sqlite://{}", dir.join("data/app.sqlite").display())
        );
        assert_eq!(named("sqlite", "data/../data/app.sqlite"), plain);
        assert_ne!(named("sqlite", "data/other.sqlite"), plain);
        // The file address carries the database type so sqlite and duckdb at the same
        // path do not share an ownership record.
        assert_ne!(named("duckdb", "data/app.sqlite"), plain);
        // A file that is not there yet is still addressed inside its real folder.
        assert_eq!(
            named("sqlite", "data/new.sqlite"),
            format!("sqlite://{}", dir.join("data/new.sqlite").display())
        );
    }

    #[test]
    fn assets_unquote_remote_into_and_keep_table_qualification() {
        let with: Value = serde_yaml::from_str(
            "table: staging.region_summary\nconnection: app_db\ninto: 'sales.\"Order Items\"'\n\
             mode: replace\n",
        )
        .unwrap();
        let assets = DatabaseWrite.assets(&with).unwrap();
        assert_eq!(assets.produces, vec!["app_db.sales.Order Items"]);
        assert_eq!(assets.reads, vec!["staging.region_summary"]);
    }
}
