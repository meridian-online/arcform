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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_yaml::Value;

use crate::asset_kind::AssetKind;
use crate::connection::{Connection, ConnectionType};
use crate::database::{
    Destination, TableRef, bq_ident, bq_literal, bq_table, dbx_ident, dbx_literal, dbx_table,
};
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::operator::column_transform::{validate_column_name, validate_table_ref};
use crate::operator::process::{CapturedProcessError, run_process_capture_preserving};
use crate::operator::table_cells::{failed, preview_table};
use crate::operator::{ConnectionUse, OpAssets, OpConnection, OpContext, Operator};
use crate::state::MadeTable;

const NAME: &str = "database_write";

/// The Snowflake write script, pinned into the binary.
const SNOWFLAKE_WRITE_PY: &str = include_str!("../../operators/database_write/snowflake_write.py");
const SNOWFLAKE_WRITE_SCRIPT_FILE: &str = "snowflake_write.py";
const SNOWFLAKE_WRITE_PYTHON: &str = ">=3.11";
const SNOWFLAKE_WRITE_DEP: &str = "snowflake-connector-python==5.4.0";
const SNOWFLAKE_ERROR_TRAILER: &str = "arc-snowflake-error: ";

/// The name the Protocol's own database is attached under while the step writes. A
/// connection's name starts with a letter, so it is never this.
const PROTOCOL: &str = "__arc_protocol";

/// How long reading what is at the destination may take where the step sets no
/// `timeout_sec:`. A Databricks warehouse that has stopped may take minutes to start, and
/// this read is what starts it.
fn describe_seconds(kind: ConnectionType) -> u64 {
    match kind {
        ConnectionType::Databricks => 600,
        _ => 60,
    }
}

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
        if let Some(table) = &report.left_staging {
            stderr.push_str(&format!("{NAME}: {}\n", left_staging_note(table)));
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
        ConnectionType::Postgres => (5432, Some("PGPORT")),
        ConnectionType::Mysql => (3306, Some("MYSQL_TCP_PORT")),
        ConnectionType::Mssql => (1433, None),
        ConnectionType::Mongodb => {
            fn named(value: &Option<String>) -> Option<&str> {
                value.as_deref().filter(|v| !v.trim().is_empty())
            }
            let host = named(&connection.host)?;
            if host.contains(',') || host.starts_with('/') || host.starts_with('@') {
                return None;
            }
            let database = named(&connection.database)?;
            let srv = connection
                .options
                .get("srv")
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
            return Some(if srv {
                format!("mongodb+srv://{}/{database}", host.to_lowercase())
            } else {
                let port = connection.port.unwrap_or(27017);
                format!("mongodb://{}:{port}/{database}", host.to_lowercase())
            });
        }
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
        ConnectionType::Bigquery => {
            let project = connection
                .database
                .as_deref()
                .filter(|v| !v.trim().is_empty())?;
            return Some(format!("bigquery:///{project}"));
        }
        ConnectionType::Databricks => {
            let host = crate::connection::databricks_host(connection.host.as_deref()?).ok()?;
            let catalogue = connection
                .database
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())?;
            return Some(format!("databricks://{host}/{}", catalogue.to_lowercase()));
        }
        ConnectionType::Snowflake => {
            let host = connection
                .host
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())?;
            let account = crate::connection::snowflake_signin::normalize_snowflake_account(host);
            if account.is_empty() {
                return None;
            }
            let database = connection
                .database
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())?;
            return Some(format!("snowflake://{account}/{database}"));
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
    let port = match (connection.port, variable.and_then(ambient)) {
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
/// What cannot be looked at is taken to be the file.
pub(crate) fn same_file_within(file: &Path, input: &Path) -> bool {
    #[cfg(any(unix, windows))]
    {
        let target = match open_file_identity(file) {
            Ok(target) => target,
            // A file that is not there yet is no one's.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        };
        let mut visited = BTreeSet::new();
        holds(input, &target, &mut visited)
    }
    #[cfg(not(any(unix, windows)))]
    {
        file == input
    }
}

#[cfg(unix)]
type FileId = (u64, u64);

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct FileId {
    volume_serial: u32,
    file_index: u64,
}

/// The identity of a file on disk. On Windows the handle stays open while candidates
/// are compared so the volume cannot reuse the file index before the check finishes.
#[cfg(any(unix, windows))]
struct FileIdentity {
    id: FileId,
    #[cfg(windows)]
    _handle: std::fs::File,
}

#[cfg(unix)]
fn open_file_identity(path: &Path) -> std::io::Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path)?;
    Ok(FileIdentity {
        id: (meta.dev(), meta.ino()),
    })
}

#[cfg(windows)]
fn open_handle_for_identity(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };
    // `FILE_READ_ATTRIBUTES` asks only for metadata, so the open succeeds even on a file
    // held open elsewhere or without read-data access.
    std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

#[cfg(windows)]
fn file_id_from_handle(file: &std::fs::File) -> std::io::Result<FileId> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` is a valid open handle and `info` is valid for writes.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(FileId {
        volume_serial: info.dwVolumeSerialNumber,
        file_index: ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64),
    })
}

#[cfg(windows)]
fn open_file_identity(path: &Path) -> std::io::Result<FileIdentity> {
    let handle = open_handle_for_identity(path)?;
    let id = file_id_from_handle(&handle)?;
    Ok(FileIdentity {
        id,
        _handle: handle,
    })
}

/// Whether `path` is the file `target` identifies, or a folder with it inside.
/// Linked folders (symlinks on Unix; symlinks and junctions on Windows) are walked while
/// tracking each visited folder's identity in `visited` so a loop ends while hard links
/// inside a linked folder are still caught.
#[cfg(any(unix, windows))]
fn holds(path: &Path, target: &FileIdentity, visited: &mut BTreeSet<FileId>) -> bool {
    let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) => return !gone(&e),
    };
    if meta.is_file() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            return (meta.dev(), meta.ino()) == target.id;
        }
        #[cfg(windows)]
        {
            return match open_file_identity(path) {
                Ok(other) => other.id == target.id,
                Err(e) => !gone(&e),
            };
        }
    }
    if !meta.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if !visited.insert((meta.dev(), meta.ino())) {
            return false;
        }
    }
    #[cfg(windows)]
    {
        let dir_id = match open_file_identity(path) {
            Ok(dir) => dir.id,
            Err(e) => return !gone(&e),
        };
        if !visited.insert(dir_id) {
            return false;
        }
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return true;
    };
    entries.into_iter().any(|entry| match entry {
        Ok(entry) => holds(&entry.path(), target, visited),
        Err(_) => true,
    })
}

/// Whether two column names are one, as DuckDB, which ignores case, reads them.
fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Refuse top-level column names that contain `.` or start with `$`, which MongoDB
/// update operators (`$setOnInsert`) treat differently from `insert_many`.
fn validate_mongodb_column_names(source: &[(String, String)]) -> std::result::Result<(), String> {
    for (col, _) in source {
        if col.contains('.') || col.starts_with('$') {
            return Err(format!(
                "column '{col}' cannot be written to MongoDB: top-level field names must not \
                 contain '.' or start with '$'"
            ));
        }
    }
    Ok(())
}

/// Resolve `key` column names case-insensitively against `source`'s exact spellings so
/// `mongodb.py` looks up the exact JSON keys exported by DuckDB.
fn resolve_mongodb_keys(keys: &[String], source: &[(String, String)]) -> Vec<String> {
    keys.iter()
        .map(|k| {
            source
                .iter()
                .find(|(name, _)| same_name(name, k))
                .map_or_else(|| k.clone(), |(name, _)| name.clone())
        })
        .collect()
}

/// Build the DuckDB `SELECT` expression for one column exported to JSON Lines for
/// `mongodb.py`: scalar `DECIMAL`/`NUMERIC` casts to `VARCHAR` and list/array decimals
/// (`DECIMAL(p,s)[]`, `DECIMAL(p,s)[N]`, etc.) cast to `VARCHAR[]` so every digit
/// survives JSON without float rounding; scalar `BLOB` base64-encodes raw bytes.
fn mongodb_export_select_expr(col: &str, ty: &str) -> String {
    let q = ident(col);
    let trimmed = ty.trim();
    // Separate trailing `[...]` list/array suffixes from the base element type.
    let mut base = trimmed;
    while base.ends_with(']') {
        let Some(open) = base.rfind('[') else {
            break;
        };
        base = base[..open].trim_end();
    }
    let suffix = &trimmed[base.len()..];
    let base_upper = base.to_ascii_uppercase();
    if base_upper.starts_with("DECIMAL") || base_upper.starts_with("NUMERIC") {
        format!("CAST({q} AS VARCHAR{suffix}) AS {q}")
    } else if suffix.is_empty()
        && matches!(
            base_upper.as_str(),
            "BLOB" | "BYTEA" | "BINARY" | "VARBINARY"
        )
    {
        format!("base64({q}) AS {q}")
    } else {
        q
    }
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
    /// before, which the reason names: an empty table MySQL kept, or a staging table
    /// Databricks could not be asked to drop. The next run can go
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

    /// The same, where a staging table was left behind that only its reason names, so
    /// that the time limit does not hide it.
    fn leaving(self, table: Option<&String>) -> Self {
        match self {
            Stop::Failed(message) if table.is_some() => Stop::Left(message),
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
    /// A staging table the write could not take away again, which nothing else will.
    left_staging: Option<String>,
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
    /// SQL Server column types and collations (keyed by lowercased column name) read
    /// from the existing destination before writing. Empty for other databases or new tables.
    mssql_columns: BTreeMap<String, crate::database::MssqlColumnInfo>,
    /// The database's own type of each column of an existing destination, keyed by
    /// lowercased name.
    their_types: BTreeMap<String, String>,
}

/// How one key column value read from DuckDB is formatted as a T-SQL literal inside
/// `INSERT INTO @k VALUES (...)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MssqlKeyFormat {
    WholeNumber,
    DecimalOrFloat,
    Bit,
    Binary,
    /// `datetime2`: ISO-8601 `YYYY-MM-DDTHH:MM:SS[.fffffff]`.
    Timestamp,
    /// `datetime` or `smalldatetime`: accepts at most 3 fractional digits in a literal, so
    /// convert through `datetime2(7)` on SQL Server to match stored rounding.
    LegacyDatetime(&'static str),
    /// `datetimeoffset` / DuckDB `TIMESTAMPTZ`: ISO-8601 with explicit `[+-]HH:MM` offset.
    TimestampTz,
    String,
}

/// One key column's SQL Server type/collation specification for collation-aware
/// `add_new` checks on SQL Server.
struct MssqlKeySpec {
    their_col: String,
    tsql_def: String,
    format: MssqlKeyFormat,
    /// When the destination column is a legacy `text`/`ntext` column (which SQL Server
    /// forbids in `=`), cast `t.[col]` to `varchar(max)` / `nvarchar(max)` in `NOT EXISTS`.
    cast_dest: Option<&'static str>,
}

/// Staged row-numbered key values read from `__arc_rows_rn` when SQL Server `add_new`
/// needs server-collation key comparison.
struct MssqlStagedKeys {
    specs: Vec<MssqlKeySpec>,
    rn_col: String,
    rows: Vec<(i64, Vec<String>)>,
}

/// Verified key expressions from [`Write::check_key`], plus optional SQL Server staged
/// key rows when character-column collation comparison runs on the server.
struct CheckedKeys {
    exprs: Vec<String>,
    mssql: Option<MssqlStagedKeys>,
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
        if connection.r#type == ConnectionType::Mongodb {
            return self.run_mongodb(&asked);
        }
        if connection.r#type == ConnectionType::Snowflake {
            return self.run_snowflake(&asked);
        }
        let Some(resolved) = crate::database::resolved_name(connection, &asked) else {
            return Err(Stop::Failed(format!(
                "connection '{name}' is a {} database, which {NAME} cannot write to: it \
                 writes to postgres, mysql, mssql, sqlite, duckdb, bigquery, databricks, \
                 snowflake and mongodb connections",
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

    /// Write the step's table to a MongoDB collection through `operators/mongodb/mongodb.py`.
    ///
    /// A new collection or one this step made is loaded into a staging collection carrying
    /// the target's indexes and swapped atomically; a collection made elsewhere (`existing:
    /// true`) is replaced inside a multi-document transaction (requiring a replica set).
    /// `add_new` upserts with `$setOnInsert`, leaving existing documents untouched.
    fn run_mongodb(&self, asked: &TableRef) -> std::result::Result<Report, Stop> {
        let connection = &self.handed.connection;
        let collection = crate::database::mongodb::collection_name(connection, asked)
            .map_err(|e| Stop::Failed(e.message))?;
        let into = TableRef::new(None, &collection);

        self.in_time()?;
        let conn = self.open_session()?;
        let (source, resolved_keys, scratch, jsonl_path) =
            within(&conn, self.deadline, &self.settling, || {
                self.in_time()?;
                self.attach_sources(&conn)?;
                self.in_time()?;
                let source = self.source_columns(&conn)?;
                validate_mongodb_column_names(&source)?;
                let resolved_keys = resolve_mongodb_keys(&self.cfg.key, &source);
                self.in_time()?;
                let rows_expr = self.rows(&conn, &source)?;
                if self.cfg.mode == Mode::AddNew {
                    self.check_mongodb_add_new_keys(&conn, &rows_expr, &resolved_keys)?;
                }
                let scratch = crate::inspect::ScratchDir::new()
                    .map_err(|e| Stop::Failed(format!("create scratch dir: {e}")))?;
                let jsonl_path = scratch.path().join("rows.jsonl");
                let out_lit = format!("'{}'", jsonl_path.to_string_lossy().replace('\'', "''"));
                // Cast scalar and list DECIMAL to VARCHAR / VARCHAR[] (so every digit
                // survives JSON without float rounding) and scalar BLOB to base64 (so
                // raw bytes survive JSON); mongodb.py restores native BSON types.
                let select = source
                    .iter()
                    .map(|(col, ty)| mongodb_export_select_expr(col, ty))
                    .collect::<Vec<_>>()
                    .join(", ");
                conn.execute_batch(&format!(
                    "COPY (SELECT {select} FROM {rows_expr}) TO {out_lit} (FORMAT json);"
                ))
                .map_err(|e| {
                    Stop::Failed(format!("export `{}` to JSON Lines: {e}", self.cfg.table))
                })?;
                Ok::<_, Stop>((source, resolved_keys, scratch, jsonl_path))
            })?;

        self.in_time()?;
        let here = self.address();
        let made_here = self.handed.made.as_ref().is_some_and(|made| {
            here.as_deref() == Some(made.address.as_str()) && made.table == into.to_string()
        });
        let (conn_payload, mut secrets) =
            crate::database::mongodb::connection_payload(connection, &self.handed.env)
                .map_err(|e| Stop::Failed(e.message))?;
        secrets.extend(self.handed.scrub.iter().cloned());

        let timeout = match self.deadline {
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(Stop::TimedOut);
                }
                Some(left)
            }
            None => None,
        };
        let timeout_ms =
            timeout.map(|limit| u64::try_from(limit.as_millis()).unwrap_or(u64::MAX).max(1));
        let req = serde_json::json!({
            "action": "write",
            "connection": conn_payload,
            "collection": collection,
            "in_path": jsonl_path.to_string_lossy(),
            "mode": match self.cfg.mode {
                Mode::Replace => "replace",
                Mode::AddNew => "add_new",
            },
            "key": resolved_keys,
            "existing": self.cfg.existing,
            "made_here": made_here,
            "connection_name": self.handed.name,
            "step_name": self.step(),
            "columns": source,
            "timeout_ms": timeout_ms,
        });

        let payload = crate::database::mongodb::run_script_checked(
            &req,
            &secrets,
            timeout,
            None,
            Some(self.ctx.strip_env),
        )
        .map_err(|err| match err {
            crate::database::mongodb::ScriptError::Unsure(msg) => Stop::Unsure(msg),
            crate::database::mongodb::ScriptError::Database(e)
                if e.code == crate::database::DatabaseErrorCode::TimeLimit =>
            {
                Stop::TimedOut
            }
            crate::database::mongodb::ScriptError::Database(e) => Stop::Failed(e.message),
        })?;
        drop(scratch);

        let created = payload
            .get("created")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let deleted = payload
            .get("deleted")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as usize;
        let inserted = payload
            .get("inserted")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as usize;
        let already_present = payload
            .get("already_present")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as usize;
        let record_made = payload
            .get("made_here")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(created);

        if record_made {
            self.remember_at(here.as_deref(), &into, &source);
        }

        Ok(Report {
            into,
            created,
            deleted,
            inserted,
            already_present,
            added_columns: Vec::new(),
            recorded_address: here.is_some(),
            left_staging: None,
        })
    }

    /// Write the step's table to Snowflake through `operators/database_write/snowflake_write.py`
    /// (`snowflake-connector-python==5.4.0` under `uv`), because DuckDB's Snowflake extension
    /// attaches read-only.
    ///
    /// Exports the step's rows to a local Parquet file inside a private `AnswerDir`, writes
    /// resolved credentials and the embedded helper script into that same mode-0700 directory,
    /// and invokes it via [`snowflake_write_invocation`]. The script stages the Parquet file
    /// into a session-scoped temporary table and writes to the destination in one transaction.
    fn run_snowflake(&self, asked: &TableRef) -> std::result::Result<Report, Stop> {
        let connection = &self.handed.connection;
        let resolved = crate::database::resolved_name(connection, asked)
            .ok_or_else(|| {
                Stop::Failed(format!(
                    "connection '{}' is not a supported Snowflake destination",
                    self.handed.name
                ))
            })?
            .map_err(|e| Stop::Failed(e.message))?;
        let schema = resolved.schema.as_deref().unwrap_or("PUBLIC").to_string();
        let table_name = resolved.name.clone();

        // Validate credentials before touching DuckDB or spawning `uv`, so an unexchanged
        // refresh token or missing credential refuses immediately without starting Python.
        let (auth_payload, auth_secrets) =
            snowflake_auth_payload(connection, &self.handed.env).map_err(Stop::Failed)?;

        self.in_time()?;
        let here = self.address();
        let answer_dir = crate::engine::AnswerDir::new()
            .ok_or_else(|| Stop::Failed("create private temporary directory".to_string()))?;
        // Write `auth.json` first so `answer_dir` is tightened to owner-only mode 0700
        // before DuckDB exports `rows.parquet` into it.
        let auth_bytes = serde_json::to_vec(&auth_payload)
            .map_err(|e| Stop::Failed(format!("serialise Snowflake credentials: {e}")))?;
        let auth_file = answer_dir
            .write_private_file("auth.json", &auth_bytes)
            .map_err(|e| Stop::Failed(format!("write Snowflake credentials file: {e}")))?;
        let parquet_path = answer_dir.path().join("rows.parquet");

        let conn = self.open_session()?;
        let (source, offered_rows) = within(&conn, self.deadline, &self.settling, || {
            self.in_time()?;
            self.attach_sources(&conn)?;
            self.in_time()?;
            let source = self.source_columns(&conn)?;
            self.in_time()?;
            let rows_expr = self.rows(&conn, &source)?;
            if self.cfg.mode == Mode::AddNew {
                let resolved_keys = resolve_mongodb_keys(&self.cfg.key, &source);
                self.check_snowflake_add_new_keys(&conn, &rows_expr, &resolved_keys)?;
            }
            let offered: usize = conn
                .query_row(&format!("SELECT count(*) FROM {rows_expr}"), [], |r| {
                    r.get(0)
                })
                .map_err(|e| Stop::Failed(format!("count `{}`: {e}", self.cfg.table)))?;
            if offered > 0 {
                let out_lit = format!("'{}'", parquet_path.to_string_lossy().replace('\'', "''"));
                let select = source
                    .iter()
                    .map(|(col, _)| ident(col))
                    .collect::<Vec<_>>()
                    .join(", ");
                conn.execute_batch(&format!(
                    "COPY (SELECT {select} FROM {rows_expr}) TO {out_lit} (FORMAT parquet);"
                ))
                .map_err(|e| {
                    Stop::Failed(format!("export `{}` to Parquet: {e}", self.cfg.table))
                })?;
            }
            Ok::<_, Stop>((source, offered))
        })?;

        self.in_time()?;
        let remaining = match self.deadline {
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(Stop::TimedOut);
                }
                Some(left)
            }
            None => None,
        };
        // Anchor Snowflake's deadline to the exact wall-clock instant arc enforces so
        // `uv` startup, Python import, and login time are all deducted before each
        // statement's `STATEMENT_TIMEOUT_IN_SECONDS` is set.
        let timeout_seconds = remaining.map(|d| d.as_secs().saturating_sub(2).max(1));
        let deadline_epoch = remaining.and_then(|d| {
            SystemTime::now()
                .checked_add(d)?
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|t| t.as_secs_f64())
        });

        // Match the ownership record by account prefix and pass the recorded exact database
        // name to the Snowflake helper so `database: analytics` matches resolved `ANALYTICS`
        // while distinct case-sensitive databases (`"Sales"` vs `"SALES"`) never alias.
        let sf_account = connection
            .host
            .as_deref()
            .map(crate::connection::snowflake_signin::normalize_snowflake_account)
            .filter(|a| !a.is_empty());
        let made_address_for_record = self.handed.made.as_ref().map(|m| m.address.as_str());
        let made_json = snowflake_made_json(
            here.as_deref(),
            sf_account.as_deref(),
            self.handed.made.as_ref(),
        );

        let request_payload = serde_json::json!({
            "connection_name": self.handed.name,
            "step_name": self.step(),
            "database": connection.database,
            "schema": schema,
            "table": table_name,
            "mode": match self.cfg.mode {
                Mode::Replace => "replace",
                Mode::AddNew => "add_new",
            },
            "key": self.cfg.key,
            "existing": self.cfg.existing,
            "made": made_json,
            "columns": source,
            "offered_rows": offered_rows,
            "parquet_path": parquet_path.to_string_lossy(),
            "timeout_seconds": timeout_seconds,
            "deadline_epoch": deadline_epoch,
        });

        let req_bytes = serde_json::to_vec(&request_payload)
            .map_err(|e| Stop::Failed(format!("serialise Snowflake write request: {e}")))?;
        let req_file = answer_dir
            .write_private_file("request.json", &req_bytes)
            .map_err(|e| Stop::Failed(format!("write Snowflake request file: {e}")))?;

        let script_file = answer_dir
            .write_private_file(SNOWFLAKE_WRITE_SCRIPT_FILE, SNOWFLAKE_WRITE_PY.as_bytes())
            .map_err(|e| Stop::Failed(format!("write Snowflake helper script: {e}")))?;

        let args = snowflake_write_invocation(&script_file, &req_file, &auth_file);

        let scrub_local = |text: &str| {
            let s = crate::engine::scrub_secrets(text, &auth_secrets);
            self.ctx
                .scrubber
                .scrub(&crate::engine::scrub_secrets(&s, &self.handed.scrub))
        };

        let made_into = || {
            self.handed
                .made
                .as_ref()
                .and_then(|m| m.table.parse::<TableRef>().ok())
                .unwrap_or_else(|| resolved.clone())
        };

        let output = match run_process_capture_preserving("uv", &args, self.ctx, remaining, NAME) {
            Ok(out) => out,
            Err(CapturedProcessError::TimedOut { stdout }) => {
                let milestones = parse_snowflake_milestones(&stdout);
                if !milestones.committed_columns.is_empty() && made_json.is_some() {
                    self.remember_added_columns_at(
                        made_address_for_record.or(here.as_deref()),
                        &made_into(),
                        &milestones.committed_columns,
                    );
                }
                if let Some(reason) = milestones.timeout_ambiguity(&resolved.to_string()) {
                    return Err(Stop::Unsure(scrub_local(&reason)));
                }
                return Err(Stop::TimedOut);
            }
            Err(CapturedProcessError::ExitedWithOpenPipe { stdout }) => {
                let milestones = parse_snowflake_milestones(&stdout);
                if !milestones.committed_columns.is_empty() && made_json.is_some() {
                    self.remember_added_columns_at(
                        made_address_for_record.or(here.as_deref()),
                        &made_into(),
                        &milestones.committed_columns,
                    );
                }
                return Err(Stop::Unsure(format!(
                    "the Snowflake helper exited cleanly for {resolved}, but its output pipe \
                     remained open past the step's time limit, so look at {resolved} before \
                     running this again"
                )));
            }
            Err(CapturedProcessError::Spawn(source)) => {
                if source.kind() == std::io::ErrorKind::NotFound {
                    return Err(Stop::Failed(
                        "writing to Snowflake requires `uv` on PATH to run \
                         snowflake-connector-python (https://docs.astral.sh/uv/)"
                            .to_string(),
                    ));
                }
                return Err(Stop::Failed(scrub_local(&format!(
                    "could not start `uv` for Snowflake write: {source}"
                ))));
            }
            Err(CapturedProcessError::Failed { stdout, stderr }) => {
                let decoded = decode_snowflake_error_trailer(&stderr);
                let milestones = parse_snowflake_milestones(&stdout);
                let mut added = decoded.added_columns;
                for col in &milestones.committed_columns {
                    if !added.iter().any(|(c, _)| same_name(c, &col.0)) {
                        added.push(col.clone());
                    }
                }
                if !added.is_empty() && made_json.is_some() {
                    self.remember_added_columns_at(
                        made_address_for_record.or(here.as_deref()),
                        &made_into(),
                        &added,
                    );
                }
                let msg = scrub_local(&decoded.message);
                if decoded.kind == "unsure" {
                    return Err(Stop::Unsure(msg));
                }
                if !decoded.had_trailer
                    && let Some(reason) = milestones.crash_ambiguity(&resolved.to_string(), &msg)
                {
                    return Err(Stop::Unsure(scrub_local(&reason)));
                }
                if decoded.kind == "left" || !added.is_empty() {
                    return Err(Stop::Left(msg));
                }
                if decoded.kind == "timeout" && !milestones.is_mutating_or_committed() {
                    return Err(Stop::TimedOut);
                }
                return Err(Stop::Failed(msg));
            }
        };
        drop(answer_dir);

        let stdout = output.stdout.unwrap_or_default();
        let report_line = stdout
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .ok_or_else(|| {
                Stop::Unsure(
                    "Snowflake write exited without printing its JSON report; look at the \
                     destination table before running this again"
                        .to_string(),
                )
            })?;
        let payload: serde_json::Value = serde_json::from_str(report_line).map_err(|e| {
            Stop::Unsure(scrub_local(&format!(
                "Snowflake write returned an unreadable report ({e}); look at the destination \
                 table before running this again"
            )))
        })?;

        let into = match (
            payload.get("schema").and_then(serde_json::Value::as_str),
            payload.get("table").and_then(serde_json::Value::as_str),
        ) {
            (Some(s), Some(t)) => TableRef::new(Some(s), t),
            _ => payload
                .get("into")
                .and_then(serde_json::Value::as_str)
                .and_then(|s| s.parse::<TableRef>().ok())
                .unwrap_or(resolved),
        };
        let created = payload
            .get("created")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let deleted = payload
            .get("deleted")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as usize;
        let inserted = payload
            .get("inserted")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as usize;
        let already_present = payload
            .get("already_present")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as usize;
        let added_columns: Vec<String> = payload
            .get("added_columns")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let made_here = payload
            .get("made_here")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(created);

        let resolved_address = match (
            sf_account.as_deref(),
            payload
                .get("database")
                .and_then(serde_json::Value::as_str)
                .filter(|d| !d.is_empty()),
        ) {
            (Some(acct), Some(db)) => Some(format!("snowflake://{acct}/{db}")),
            _ => here.clone(),
        };

        if made_here {
            self.remember_at(resolved_address.as_deref(), &into, &source);
        }

        Ok(Report {
            into,
            created,
            deleted,
            inserted,
            already_present,
            added_columns,
            recorded_address: resolved_address.is_some(),
            left_staging: None,
        })
    }

    /// Count NULL and repeated-key rows for `resolved_keys` in DuckDB before sending an
    /// `add_new` write to an external helper.
    fn check_duckdb_add_new_key_counts(
        conn: &duckdb::Connection,
        rows_expr: &str,
        resolved_keys: &[String],
    ) -> std::result::Result<(i64, i64), String> {
        let null_cond = resolved_keys
            .iter()
            .map(|c| format!("{} IS NULL", ident(c)))
            .collect::<Vec<_>>()
            .join(" OR ");
        let nulls: i64 = conn
            .query_row(
                &format!("SELECT count(*) FROM {rows_expr} WHERE {null_cond}"),
                [],
                |r| r.get(0),
            )
            .map_err(|e| format!("check key columns: {e}"))?;
        if nulls > 0 {
            return Ok((nulls, 0));
        }
        let key_cols = resolved_keys
            .iter()
            .map(|c| ident(c))
            .collect::<Vec<_>>()
            .join(", ");
        let dupes: i64 = conn
            .query_row(
                &format!(
                    "SELECT count(*) FROM (SELECT 1 FROM {rows_expr} GROUP BY {key_cols} \
                     HAVING count(*) > 1)"
                ),
                [],
                |r| r.get(0),
            )
            .map_err(|e| format!("check duplicate keys: {e}"))?;
        Ok((0, dupes))
    }

    /// Check that an `add_new` write to Snowflake has no NULLs and no repeated values in
    /// its `key` columns in DuckDB before sending anything to Snowflake.
    fn check_snowflake_add_new_keys(
        &self,
        conn: &duckdb::Connection,
        rows_expr: &str,
        resolved_keys: &[String],
    ) -> std::result::Result<(), String> {
        let key_list = list(&self.cfg.key);
        let (nulls, dupes) = Self::check_duckdb_add_new_key_counts(conn, rows_expr, resolved_keys)?;
        if nulls > 0 {
            return Err(format!(
                "{nulls} rows of {} have no {key_list}",
                self.step()
            ));
        }
        if dupes > 0 {
            return Err(format!(
                "{dupes} values of {key_list} appear more than once in {}",
                self.step()
            ));
        }
        Ok(())
    }

    /// Check that an `add_new` write to MongoDB has no NULLs and no repeated values in
    /// its `key` columns before sending anything to the server.
    fn check_mongodb_add_new_keys(
        &self,
        conn: &duckdb::Connection,
        rows_expr: &str,
        resolved_keys: &[String],
    ) -> std::result::Result<(), String> {
        let (nulls, dupes) = Self::check_duckdb_add_new_key_counts(conn, rows_expr, resolved_keys)?;
        if nulls > 0 {
            return Err(format!(
                "`key` ({}) has NULL in {nulls} row(s) of `{}`",
                list(resolved_keys),
                self.cfg.table
            ));
        }
        if dupes > 0 {
            return Err(format!(
                "`key` ({}) repeats a value in `{}`",
                list(resolved_keys),
                self.cfg.table
            ));
        }
        Ok(())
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

    /// Record columns already committed via `ALTER TABLE ... ADD COLUMN` before a later
    /// failure, so the next run knows the table now carries them and refuses a step that
    /// drops them.
    fn remember_added_columns(&self, plan: &Plan, into: &TableRef, added: &[(String, String)]) {
        self.remember_added_columns_at(plan.address.as_deref(), into, added);
    }

    fn remember_added_columns_at(
        &self,
        address: Option<&str>,
        into: &TableRef,
        added: &[(String, String)],
    ) {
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
        self.remember_at(address, into, &columns);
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

    /// Where the write takes the step's rows from: a table of the write's own, filled
    /// here, where it [`reads_rows_first`].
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
        if !reads_rows_first(&self.cfg.mode, self.handed.connection.r#type) {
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
        let seconds = self.deadline.map_or(
            describe_seconds(self.handed.connection.r#type),
            |deadline| {
                // Rounded up, so the read is never stopped short of the step's own limit.
                (deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs_f64()
                    .ceil() as u64)
                    .max(1)
            },
        );
        let attached = crate::database::open_before_write_offline(
            &self.handed.name,
            &self.handed.connection,
            &self.handed.env,
            self.ctx.dir,
            seconds,
            self.handed.extensions.clone(),
            self.ctx.offline,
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
        let has_unmatched_env = sources.env_vars.iter().any(|(k, v)| {
            !(k == crate::local_assets::catalogue::SNOWFLAKE_DRIVER_ENV
                && std::env::var_os(k).as_deref() == Some(std::ffi::OsStr::new(v)))
        });
        if !sources.temp_files.is_empty() || has_unmatched_env {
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
                mssql_columns: BTreeMap::new(),
                their_types: BTreeMap::new(),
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
        if !description.transactional && self.handed.connection.r#type == ConnectionType::Databricks
        {
            return Err(format!(
                "{into} is stored as {}, and Databricks can undo a failed write only in a \
                 Delta or Iceberg table",
                destination.engine.as_deref().unwrap_or("files")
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
        if self.cfg.mode == Mode::Replace && destination.unverified_references {
            if self.handed.connection.r#type == ConnectionType::Mssql {
                return Err(format!(
                    "{into} cannot be replaced: this SQL Server login lacks unrestricted \
                     database-level VIEW DEFINITION (or has an explicit DENY VIEW DEFINITION), \
                     so arc cannot verify that no other table points to its rows; use \
                     mode: add_new or grant unrestricted VIEW DEFINITION on the database"
                ));
            }
            return Err(format!(
                "{into} cannot be replaced: arc could not read the table's foreign-key \
                 constraints, so it cannot verify that no other table points to its rows; \
                 use mode: add_new or grant read access to INFORMATION_SCHEMA constraints"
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
        let their_types = description
            .columns
            .iter()
            .map(|column| (column.name.to_lowercase(), column.r#type.clone()))
            .collect();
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
            mssql_columns: destination.mssql_columns,
            their_types,
        })
    }

    /// Read the SQL Server database's default collation via `mssql_scan`, used when
    /// `add_new` creates a table or adds a new `VARCHAR` key column.
    fn mssql_default_collation(
        &self,
        conn: &duckdb::Connection,
    ) -> std::result::Result<String, String> {
        let query =
            "SELECT CAST(DATABASEPROPERTYEX(DB_NAME(), 'Collation') AS NVARCHAR(128)) AS coll";
        let coll: Option<String> = conn
            .query_row(
                &format!(
                    "SELECT coll::VARCHAR FROM mssql_scan('{}', '{}')",
                    self.handed.name.replace('\'', "''"),
                    query.replace('\'', "''")
                ),
                [],
                |row| row.get(0),
            )
            .map_err(|e| format!("read SQL Server database collation: {e}"))?;
        let coll = coll
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
            .ok_or_else(|| "SQL Server returned no database collation".to_string())?;
        validate_mssql_collation(&coll)?;
        Ok(coll)
    }

    /// Resolve SQL Server key column types and collations when `mode: add_new` writes to
    /// SQL Server and at least one key column uses SQL Server collation or rounding
    /// semantics (character columns, or temporal columns such as `datetime`,
    /// `smalldatetime`, `datetime2`, `datetimeoffset`, and `time`). Returns `Ok(None)`
    /// for other databases or when every key column is exact in DuckDB.
    fn mssql_key_specs(
        &self,
        conn: &duckdb::Connection,
        plan: &Plan,
    ) -> std::result::Result<Option<Vec<MssqlKeySpec>>, String> {
        if self.handed.connection.r#type != ConnectionType::Mssql || self.cfg.mode != Mode::AddNew {
            return Ok(None);
        }
        let needs_server_check = self.cfg.key.iter().any(|column| {
            let their = plan.their_name(column).to_lowercase();
            match plan.mssql_columns.get(&their) {
                Some(info) => {
                    let base = info
                        .sql_type
                        .split(['(', ' '])
                        .next()
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    info.collation.is_some()
                        || matches!(
                            base.as_str(),
                            "binary"
                                | "datetime"
                                | "smalldatetime"
                                | "datetime2"
                                | "datetimeoffset"
                                | "time"
                        )
                }
                None => plan
                    .source
                    .iter()
                    .find(|(ours, _)| same_name(ours, column))
                    .is_some_and(|(_, ty)| ty.eq_ignore_ascii_case("VARCHAR")),
            }
        });
        if !needs_server_check {
            return Ok(None);
        }
        let needs_db_collation = self.cfg.key.iter().any(|column| {
            let their = plan.their_name(column).to_lowercase();
            !plan.mssql_columns.contains_key(&their)
                && plan
                    .source
                    .iter()
                    .find(|(ours, _)| same_name(ours, column))
                    .is_some_and(|(_, ty)| ty.eq_ignore_ascii_case("VARCHAR"))
        });
        let db_collation = if needs_db_collation {
            Some(self.mssql_default_collation(conn)?)
        } else {
            None
        };
        let mut specs = Vec::with_capacity(self.cfg.key.len());
        for column in &self.cfg.key {
            let their = plan.their_name(column).to_string();
            let (tsql_def, format, cast_dest) = match plan.mssql_columns.get(&their.to_lowercase())
            {
                Some(info) => mssql_spec_from_column_info(info)?,
                None => {
                    let duck_ty = plan
                        .source
                        .iter()
                        .find(|(ours, _)| same_name(ours, column))
                        .map(|(_, ty)| ty.as_str())
                        .unwrap_or("VARCHAR");
                    let (def, fmt) = mssql_spec_from_duckdb_type(duck_ty, db_collation.as_deref());
                    (def, fmt, None)
                }
            };
            specs.push(MssqlKeySpec {
                their_col: their,
                tsql_def,
                format,
                cast_dest,
            });
        }
        Ok(Some(specs))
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
    ) -> std::result::Result<CheckedKeys, String> {
        if self.cfg.mode != Mode::AddNew {
            return Ok(CheckedKeys {
                exprs: Vec::new(),
                mssql: None,
            });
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
        if let Some(specs) = self.mssql_key_specs(conn, plan)? {
            let mut rn_col = "__arc_rn".to_string();
            while plan.source.iter().any(|(c, _)| same_name(c, &rn_col)) {
                rn_col.push('_');
            }
            conn.execute_batch(&format!(
                "CREATE OR REPLACE TEMP TABLE __arc_rows_rn AS \
                 SELECT row_number() OVER () AS {}, * FROM {rows};",
                ident(&rn_col)
            ))
            .map_err(|e| format!("stage `{}`: {e}", self.cfg.table))?;
            let key_select = keys
                .iter()
                .zip(&specs)
                .map(|(expr, spec)| match spec.format {
                    MssqlKeyFormat::Bit => format!("CASE WHEN ({expr}) THEN '1' ELSE '0' END"),
                    MssqlKeyFormat::Binary => format!("hex({expr})"),
                    MssqlKeyFormat::Timestamp
                    | MssqlKeyFormat::LegacyDatetime(_)
                    | MssqlKeyFormat::TimestampTz => {
                        format!("replace(({expr})::VARCHAR, ' ', 'T')")
                    }
                    MssqlKeyFormat::WholeNumber
                    | MssqlKeyFormat::DecimalOrFloat
                    | MssqlKeyFormat::String => format!("({expr})::VARCHAR"),
                })
                .collect::<Vec<_>>()
                .join(", ");
            let width = specs.len();
            let staged_rows: Vec<(i64, Vec<String>)> = conn
                .prepare(&format!(
                    "SELECT s.{}::BIGINT, {key_select} FROM temp.main.__arc_rows_rn s",
                    ident(&rn_col)
                ))
                .and_then(|mut stmt| {
                    stmt.query_map([], |row| {
                        let rn = row.get::<_, i64>(0)?;
                        let mut vals = Vec::with_capacity(width);
                        for i in 0..width {
                            vals.push(row.get::<_, String>(i + 1)?);
                        }
                        Ok((rn, vals))
                    })?
                    .collect::<duckdb::Result<Vec<_>>>()
                })
                .map_err(|e| format!("a {key} of {step} cannot be held as {into} holds it: {e}"))?;
            if !staged_rows.is_empty() {
                self.in_time()?;
                let preamble = mssql_key_table_preamble(&specs, &staged_rows);
                let group_cols = (0..specs.len())
                    .map(|i| format!("k{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let batch = format!(
                    "{preamble}\
                     SELECT CAST(COUNT(*) AS BIGINT) AS dup_groups \
                     FROM (SELECT 1 AS x FROM @k GROUP BY {group_cols} HAVING COUNT(*) > 1) AS d;"
                );
                let repeated: usize = conn
                    .query_row(
                        &format!(
                            "SELECT dup_groups::BIGINT FROM mssql_scan('{}', '{}')",
                            self.handed.name.replace('\'', "''"),
                            batch.replace('\'', "''")
                        ),
                        [],
                        |row| row.get::<_, usize>(0),
                    )
                    .map_err(|e| {
                        format!("a {key} of {step} cannot be held as {into} holds it: {e}")
                    })?;
                if repeated > 0 {
                    return Err(format!(
                        "{repeated} values of {key} appear more than once in {step}"
                    ));
                }
            }
            return Ok(CheckedKeys {
                exprs: keys,
                mssql: Some(MssqlStagedKeys {
                    specs,
                    rn_col,
                    rows: staged_rows,
                }),
            });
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
        Ok(CheckedKeys {
            exprs: keys,
            mssql: None,
        })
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
        crate::connection::check_bigquery_prelude_overlap(&self.handed.sources, prelude)?;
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
            ConnectionType::Mssql => {
                let schema_lit = format!("N'{}'", schema.replace('\'', "''"));
                let name_lit = format!("N'{}'", name.replace('\'', "''"));
                let schema_match = if self.handed.connection.schema.is_some() {
                    format!(
                        "s.name COLLATE Latin1_General_BIN2 = {schema_lit} \
                         COLLATE Latin1_General_BIN2"
                    )
                } else {
                    format!("s.name = {schema_lit}")
                };
                let query = format!(
                    "SELECT TOP 1 s.name AS s, o.name AS t \
                     FROM sys.objects o \
                     JOIN sys.schemas s ON s.schema_id = o.schema_id \
                     WHERE {schema_match} AND o.name = {name_lit} \
                     AND o.type = 'U' AND o.is_ms_shipped = 0 \
                     ORDER BY CASE WHEN s.name COLLATE Latin1_General_BIN2 = {schema_lit} \
                     COLLATE Latin1_General_BIN2 AND o.name COLLATE Latin1_General_BIN2 = \
                     {name_lit} COLLATE Latin1_General_BIN2 THEN 0 ELSE 1 END"
                );
                conn.query_row(
                    &format!(
                        "SELECT s::VARCHAR, t::VARCHAR FROM mssql_scan({}, {})",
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
        keys: &CheckedKeys,
    ) -> std::result::Result<Report, Stop> {
        if self.handed.connection.r#type == ConnectionType::Bigquery {
            return self.write_bigquery(conn, plan, rows);
        }
        if self.handed.connection.r#type == ConnectionType::Databricks {
            return self.write_databricks(conn, plan, target, rows);
        }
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
            // A key column the step is about to add holds nothing yet, so every row is new.
            let adds_key = self
                .cfg
                .key
                .iter()
                .any(|column| plan.add.iter().any(|(added, _)| same_name(added, column)));
            if !adds_key && let Some(mssql_staged) = &keys.mssql {
                if mssql_staged.rows.is_empty() {
                    batch(&format!(
                        "CREATE OR REPLACE TEMP TABLE __arc_new_rows AS \
                         SELECT {select} FROM {rows} s LIMIT 0;"
                    ))?;
                } else {
                    self.in_time()?;
                    let preamble =
                        mssql_key_table_preamble(&mssql_staged.specs, &mssql_staged.rows);
                    let dest_table = format!(
                        "{}.{}",
                        crate::database::mssql_ident(plan.into.schema.as_deref().unwrap_or("dbo")),
                        crate::database::mssql_ident(&plan.into.name)
                    );
                    let predicates = mssql_staged
                        .specs
                        .iter()
                        .enumerate()
                        .map(|(i, spec)| {
                            let dest_col = match spec.cast_dest {
                                Some(ty) => format!(
                                    "CAST(t.{} AS {ty})",
                                    crate::database::mssql_ident(&spec.their_col)
                                ),
                                None => {
                                    format!("t.{}", crate::database::mssql_ident(&spec.their_col))
                                }
                            };
                            format!("{dest_col} = k.k{i}")
                        })
                        .collect::<Vec<_>>()
                        .join(" AND ");
                    let tsql = format!(
                        "{preamble}\
                         SELECT k.__arc_rn AS rn FROM @k AS k \
                         WHERE NOT EXISTS (SELECT 1 FROM {dest_table} AS t WHERE {predicates});"
                    );
                    batch(&format!(
                        "CREATE OR REPLACE TEMP TABLE __arc_keep_rn AS \
                         SELECT rn::BIGINT AS rn FROM mssql_scan('{}', '{}');",
                        self.handed.name.replace('\'', "''"),
                        tsql.replace('\'', "''")
                    ))?;
                    batch(&format!(
                        "CREATE OR REPLACE TEMP TABLE __arc_new_rows AS \
                         SELECT {select} FROM temp.main.__arc_rows_rn s \
                         WHERE s.{} IN (SELECT rn FROM temp.main.__arc_keep_rn);",
                        ident(&mssql_staged.rn_col)
                    ))?;
                }
            } else {
                let there = self
                    .cfg
                    .key
                    .iter()
                    .zip(&keys.exprs)
                    .map(|(column, ours)| format!("t.{} = {ours}", ident(plan.their_name(column))))
                    .collect::<Vec<_>>()
                    .join(" AND ");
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
            }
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
            left_staging: None,
        })
    }

    /// Write to Databricks through a staging table (`_arcform_stage_<nonce>`) in the
    /// destination's schema, then apply it in one statement: `CREATE TABLE ... AS`,
    /// `INSERT OVERWRITE`, or an insert-only `MERGE`. Databricks applies a statement to a
    /// Delta table whole or not at all, where DuckDB's extension loads rows in several.
    /// Once created (or if its creation failed without a confirmed refusal), the staging
    /// table is dropped whether or not the write worked.
    fn write_databricks(
        &self,
        conn: &duckdb::Connection,
        plan: &Plan,
        target: &str,
        rows: &str,
    ) -> std::result::Result<Report, Stop> {
        static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

        let catalogue = self
            .handed
            .connection
            .database
            .as_deref()
            .map(str::trim)
            .unwrap_or_default();
        let schema = plan.into.schema.as_deref().unwrap_or_default();
        let alias = &self.handed.name;
        let dest = dbx_table(catalogue, schema, &plan.into.name);
        let unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_name = format!("_arcform_stage_{unix}_{}_{seq}", std::process::id());
        let stage_duckdb = format!("{}.{}.{}", ident(alias), ident(schema), ident(&stage_name));
        let stage = dbx_table(catalogue, schema, &stage_name);

        let sql_lit = |value: &str| format!("'{}'", value.replace('\'', "''"));
        // Each statement goes through `execute_batch`, which plans it once. A prepared
        // `databricks_query` would run its statement again when it is executed.
        let execute = |sql: &str| {
            conn.execute_batch(&format!(
                "CALL databricks_execute({}, {});",
                sql_lit(alias),
                sql_lit(sql)
            ))
            .map_err(|e| e.to_string())
        };
        let fetch = |sql: &str| -> std::result::Result<Vec<(String, String)>, String> {
            conn.execute_batch(&format!(
                "CREATE OR REPLACE TEMP TABLE temp.main.__arc_answer AS \
                 SELECT * FROM databricks_query({}, {});",
                sql_lit(alias),
                sql_lit(sql)
            ))
            .map_err(|e| e.to_string())?;
            conn.prepare("SELECT a::VARCHAR, b::VARCHAR FROM temp.main.__arc_answer")
                .and_then(|mut stmt| {
                    stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                        .collect::<duckdb::Result<_>>()
                })
                .map_err(|e| e.to_string())
        };
        // The first row of an answer of two counts.
        let counts = |sql: &str| -> std::result::Result<(usize, usize), String> {
            let rows = fetch(sql)?;
            let (a, b) = rows.first().ok_or("Databricks answered no row")?;
            let number = |value: &str| {
                value
                    .parse::<usize>()
                    .map_err(|_| format!("Databricks answered {value} for a count"))
            };
            Ok((number(a)?, number(b)?))
        };

        // What DuckDB calls the type of each column of an existing destination: a row is
        // staged as the destination holds it, as DuckDB casts a row it inserts.
        let held: BTreeMap<String, String> = if plan.create {
            BTreeMap::new()
        } else {
            conn.prepare(&format!("DESCRIBE {target}"))
                .and_then(|mut stmt| {
                    stmt.query_map([], |row| {
                        Ok((row.get::<_, String>(0)?.to_lowercase(), row.get(1)?))
                    })?
                    .collect::<duckdb::Result<_>>()
                })
                .map_err(|e| format!("read the columns of {}: {e}", plan.into))?
        };
        let select = plan
            .source
            .iter()
            .zip(&plan.columns)
            .map(
                |((ours, _), theirs)| match held.get(&theirs.to_lowercase()) {
                    Some(ty) => format!("CAST({0} AS {ty}) AS {0}", ident(ours)),
                    None => ident(ours),
                },
            )
            .collect::<Vec<_>>()
            .join(", ");

        self.in_time()?;
        let offered: usize = conn
            .query_row(&format!("SELECT count(*) FROM {rows}"), [], |row| {
                row.get(0)
            })
            .map_err(|e| e.to_string())?;

        let applying = std::cell::Cell::new(false);
        let stage_state = std::cell::Cell::new(DbxStage::NotMade);
        let uncertain_ddl = std::cell::Cell::new(false);
        let mut altered: Vec<(String, String)> = Vec::new();
        let outcome = (|| -> std::result::Result<(usize, usize), String> {
            // 1. Load the staging table. Made empty first, so that every batch of rows
            //    goes in by an insert and a failure leaves one table to drop.
            conn.execute_batch(&format!(
                "CREATE TABLE {stage_duckdb} AS SELECT {select} FROM {rows} s LIMIT 0;"
            ))
            .map_err(|e| {
                let message = e.to_string();
                stage_state.set(dbx_stage_after_create_error(&message));
                message
            })?;
            stage_state.set(DbxStage::Made);
            if offered > 0 {
                self.in_time()?;
                conn.execute_batch(&format!(
                    "INSERT INTO {stage_duckdb} SELECT {select} FROM {rows} s;"
                ))
                .map_err(|e| e.to_string())?;
            }

            // 2. Count what landed: the extension sends a batch again when the service
            //    says it is busy, and has no way to tell whether the first one was kept.
            //    The destination's collation can also make one key of two that DuckDB
            //    holds apart.
            let adds = self.cfg.mode == Mode::AddNew && !plan.create;
            let keys: Vec<(String, String)> = self
                .cfg
                .key
                .iter()
                .map(|key| {
                    let theirs = plan.their_name(key);
                    let ours = plan
                        .source
                        .iter()
                        .find(|(ours, _)| same_name(ours, key))
                        .map_or(key.as_str(), |(ours, _)| ours.as_str());
                    dbx_key_match(
                        &format!("T.{}", dbx_ident(theirs)),
                        &format!("S.{}", dbx_ident(ours)),
                        plan.their_types.get(&theirs.to_lowercase()),
                    )
                })
                .collect();
            let repeated = if adds {
                let grouped: Vec<&str> = keys.iter().map(|(_, ours)| ours.as_str()).collect();
                format!(
                    "(SELECT count(*) FROM (SELECT 1 FROM {stage} AS S GROUP BY {} \
                     HAVING count(*) > 1))",
                    grouped.join(", ")
                )
            } else {
                "0".to_string()
            };
            self.in_time()?;
            let (staged, repeated) = counts(&format!(
                "SELECT (SELECT count(*) FROM {stage}) AS a, {repeated} AS b"
            ))?;
            if staged != offered {
                return Err(format!(
                    "{staged} rows reached Databricks of the {offered} sent"
                ));
            }
            if repeated > 0 {
                return Err(format!(
                    "{repeated} values of {} appear more than once in {}, as {} compares them",
                    list(&self.cfg.key),
                    self.step(),
                    plan.into
                ));
            }

            // 3. Add new columns to a table this step made, as the staging table types
            //    them.
            if !plan.add.is_empty() {
                self.in_time()?;
                let columns_of = |table: &str| {
                    format!(
                        "SELECT lower(column_name) AS a, full_data_type AS b FROM {} \
                         WHERE table_schema = {} AND table_name = {}",
                        dbx_table(catalogue, "information_schema", "columns"),
                        dbx_literal(schema),
                        dbx_literal(table)
                    )
                };
                let types: BTreeMap<String, String> =
                    fetch(&columns_of(&stage_name))?.into_iter().collect();
                for (column, ty) in &plan.add {
                    let theirs = types.get(&column.to_lowercase()).ok_or_else(|| {
                        format!("could not tell the Databricks type of added column '{column}'")
                    })?;
                    self.in_time()?;
                    if let Err(message) = execute(&format!(
                        "ALTER TABLE {dest} ADD COLUMN {} {theirs}",
                        dbx_ident(column)
                    )) {
                        if !is_confirmed_dbx_rejection(&message) {
                            // It may have been added all the same, so look.
                            self.settling.store(true, Ordering::SeqCst);
                            match fetch(&columns_of(&plan.into.name)) {
                                Ok(now) => {
                                    if now.iter().any(|(name, _)| *name == column.to_lowercase()) {
                                        altered.push((column.clone(), ty.clone()));
                                    }
                                }
                                Err(_) => {
                                    uncertain_ddl.set(true);
                                    return Err(format!(
                                        "while adding column '{column}': {message}"
                                    ));
                                }
                            }
                        }
                        return Err(message);
                    }
                    altered.push((column.clone(), ty.clone()));
                }
            }

            // 4. Apply the staging table to the destination in one statement.
            let names = |columns: &mut dyn Iterator<Item = &String>, prefix: &str| {
                columns
                    .map(|column| format!("{prefix}{}", dbx_ident(column)))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let theirs = names(&mut plan.columns.iter(), "");
            let ours = names(&mut plan.source.iter().map(|(column, _)| column), "");
            self.in_time()?;
            if plan.create {
                applying.set(true);
                execute(&format!(
                    "CREATE TABLE {dest} AS SELECT {ours} FROM {stage}"
                ))?;
                applying.set(false);
                Ok((0, staged))
            } else if self.cfg.mode == Mode::Replace {
                let (before, _) = counts(&format!("SELECT count(*) AS a, 0 AS b FROM {dest}"))?;
                self.in_time()?;
                applying.set(true);
                execute(&format!(
                    "INSERT OVERWRITE {dest} ({theirs}) SELECT {ours} FROM {stage}"
                ))?;
                applying.set(false);
                Ok((before, staged))
            } else if staged == 0 {
                Ok((0, 0))
            } else {
                let on: Vec<String> = keys
                    .iter()
                    .map(|(theirs, ours)| format!("{theirs} = {ours}"))
                    .collect();
                let values = names(&mut plan.source.iter().map(|(column, _)| column), "S.");
                applying.set(true);
                // Sent as a query, whose answer is the rows it added.
                let call = format!(
                    "CREATE OR REPLACE TEMP TABLE temp.main.__arc_merged AS \
                     SELECT num_inserted_rows::BIGINT AS n FROM databricks_query({}, {});",
                    sql_lit(alias),
                    sql_lit(&format!(
                        "MERGE INTO {dest} AS T USING {stage} AS S ON {} \
                         WHEN NOT MATCHED THEN INSERT ({theirs}) VALUES ({values})",
                        on.join(" AND ")
                    ))
                );
                conn.execute_batch(&call).map_err(|e| e.to_string())?;
                // The rows are kept now, so the time limit may not stop the count of them,
                // and a count that fails is never reported as a write undone.
                self.settling.store(true, Ordering::SeqCst);
                let inserted = conn
                    .query_row("SELECT n FROM temp.main.__arc_merged", [], |row| row.get(0))
                    .map_err(|e| e.to_string())?;
                applying.set(false);
                Ok((0, inserted))
            }
        })();

        self.settling.store(true, Ordering::SeqCst);
        let (left_staging, stage_note) = clean_up_dbx_stage(
            stage_state.get(),
            || format!("{schema}.{stage_name}"),
            || execute(&format!("DROP TABLE IF EXISTS {stage}")).is_ok(),
        );

        let (deleted, inserted) = outcome.map_err(|mut message| {
            if !altered.is_empty() {
                self.remember_added_columns(plan, &plan.into, &altered);
            }
            let rejected = is_confirmed_dbx_rejection(&message);
            if let Some(note) = &stage_note {
                message.push_str(". ");
                message.push_str(note);
            }
            let altered: Vec<&str> = altered.iter().map(|(column, _)| column.as_str()).collect();
            classify_staged_write_error(
                "Databricks",
                &plan.into.to_string(),
                &altered,
                may_have_been_kept(uncertain_ddl.get(), applying.get(), rejected),
                &message,
            )
            .leaving(left_staging.as_ref())
        })?;

        Ok(Report {
            into: plan.into.clone(),
            created: plan.create,
            deleted,
            inserted,
            already_present: if self.cfg.mode == Mode::AddNew && !plan.create {
                offered.saturating_sub(inserted)
            } else {
                0
            },
            added_columns: plan.add.iter().map(|(column, _)| column.clone()).collect(),
            recorded_address: plan.address.is_some(),
            left_staging,
        })
    }

    /// Write to BigQuery through an expiring staging table (`_arcform_stage_<nonce>`) in
    /// the destination's dataset, then apply it atomically via one `bigquery_execute`
    /// script: `CREATE TABLE ... AS`, `BEGIN TRANSACTION; DELETE ...; INSERT ...; COMMIT
    /// TRANSACTION;`, or an insert-only `MERGE`.
    fn write_bigquery(
        &self,
        conn: &duckdb::Connection,
        plan: &Plan,
        rows: &str,
    ) -> std::result::Result<Report, Stop> {
        static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

        let project = self
            .handed
            .connection
            .database
            .as_deref()
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| {
                Stop::Failed(
                    "a bigquery connection needs database: the Google Cloud project".to_string(),
                )
            })?;
        let dataset = plan
            .into
            .schema
            .as_deref()
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| {
                Stop::Failed("a bigquery destination needs a dataset (schema)".to_string())
            })?;
        let alias = &self.handed.name;
        let dest_bq = bq_table(project, dataset, &plan.into.name);

        let unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_name = format!("_arcform_stage_{unix}_{}_{seq}", std::process::id());
        let stage_duckdb = format!("{}.{}.{}", ident(alias), ident(dataset), ident(&stage_name));
        let stage_bq = bq_table(project, dataset, &stage_name);

        let sql_lit = |value: &str| format!("'{}'", value.replace('\'', "''"));
        let timeout_arg = |settling: bool| -> String {
            if settling {
                String::new()
            } else if let Some(deadline) = self.deadline {
                let left_ms = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .max(1);
                format!(", timeout_ms := {left_ms}")
            } else {
                String::new()
            }
        };
        let applying_destination = std::cell::Cell::new(false);
        let uncertain_ddl = std::cell::Cell::new(false);
        let bq_exec = |sql: &str,
                       settling: bool,
                       is_destination: bool|
         -> std::result::Result<usize, String> {
            if !settling {
                self.in_time()?;
            }
            let call = format!(
                "SELECT COALESCE(num_dml_affected_rows, 0)::BIGINT \
                 FROM bigquery_execute({}, {}{})",
                sql_lit(alias),
                sql_lit(sql),
                timeout_arg(settling)
            );
            if is_destination {
                applying_destination.set(true);
            }
            let affected: i64 = conn
                .query_row(&call, [], |row| row.get(0))
                .map_err(|e| e.to_string())?;
            if is_destination {
                applying_destination.set(false);
            }
            Ok(usize::try_from(affected.max(0)).unwrap_or(0))
        };

        let select_duckdb = plan
            .source
            .iter()
            .map(|(column, _)| ident(column))
            .collect::<Vec<_>>()
            .join(", ");

        // `Write::rows` already materialised the step's table once into `temp.main.__arc_rows`
        // for BigQuery, so every read below sees one consistent snapshot.
        self.in_time()?;
        let offered: usize = conn
            .query_row(&format!("SELECT count(*) FROM {rows}"), [], |row| {
                row.get(0)
            })
            .map_err(|e| e.to_string())?;

        let cleanup_stage = || {
            self.settling.store(true, Ordering::SeqCst);
            let _ = bq_exec(&format!("DROP TABLE IF EXISTS {stage_bq}"), true, false);
        };

        // 1. Create the empty staging table with DuckDB's type mapping, set its 1-day
        //    expiry before loading rows, then stream the step's rows into it.
        self.in_time()?;
        if let Err(e) = conn.execute(
            &format!("CREATE TABLE {stage_duckdb} AS SELECT {select_duckdb} FROM {rows} s LIMIT 0"),
            [],
        ) {
            cleanup_stage();
            return Err(Stop::Failed(format!(
                "the write to {} failed before touching it: {e}",
                plan.into
            )));
        }

        let mut altered_columns: Vec<(String, String)> = Vec::new();
        let outcome = (|| -> std::result::Result<(usize, usize), String> {
            bq_exec(
                &format!(
                    "ALTER TABLE {stage_bq} SET OPTIONS(\
                     expiration_timestamp = TIMESTAMP_ADD(CURRENT_TIMESTAMP(), INTERVAL 1 DAY))"
                ),
                false,
                false,
            )?;
            let staged = if offered > 0 {
                self.in_time()?;
                conn.execute(
                    &format!("INSERT INTO {stage_duckdb} SELECT {select_duckdb} FROM {rows} s"),
                    [],
                )
                .map_err(|e| e.to_string())?
            } else {
                0
            };

            // 2. Add any new columns to a table this step made, reading the exact BigQuery
            //    data_type from the staging table's INFORMATION_SCHEMA.
            if !plan.add.is_empty() {
                self.in_time()?;
                let info_cols = format!(
                    "{}.{}.INFORMATION_SCHEMA.COLUMNS",
                    bq_ident(project),
                    bq_ident(dataset)
                );
                let type_query = format!(
                    "SELECT column_name, data_type FROM {info_cols} WHERE table_name = {}",
                    bq_literal(&stage_name)
                );
                let mut stmt = conn
                    .prepare(&format!(
                        "SELECT column_name::VARCHAR, data_type::VARCHAR \
                         FROM bigquery_query({}, {}{})",
                        sql_lit(alias),
                        sql_lit(&type_query),
                        timeout_arg(false)
                    ))
                    .map_err(|e| e.to_string())?;
                let stage_types: BTreeMap<String, String> = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?.to_lowercase(),
                            row.get::<_, String>(1)?,
                        ))
                    })
                    .map_err(|e| e.to_string())?
                    .collect::<duckdb::Result<_>>()
                    .map_err(|e| e.to_string())?;
                for (column, ty) in &plan.add {
                    let bq_type = stage_types.get(&column.to_lowercase()).ok_or_else(|| {
                        format!(
                            "could not determine BigQuery column type for added column \
                                 '{column}'"
                        )
                    })?;
                    if let Err(msg) = bq_exec(
                        &format!(
                            "ALTER TABLE {dest_bq} ADD COLUMN {} {bq_type}",
                            bq_ident(column)
                        ),
                        false,
                        false,
                    ) {
                        if !is_confirmed_bq_rejection(&msg) {
                            // BigQuery DDL commits outside a transaction; probe whether
                            // this column landed on the server before classifying.
                            self.settling.store(true, Ordering::SeqCst);
                            let check_sql = format!(
                                "SELECT COUNT(*) AS n FROM {info_cols} \
                                 WHERE table_name = {} AND LOWER(column_name) = {}",
                                bq_literal(&plan.into.name),
                                bq_literal(&column.to_lowercase())
                            );
                            let probe: std::result::Result<i64, _> = conn.query_row(
                                &format!(
                                    "SELECT n::BIGINT FROM bigquery_query({}, {})",
                                    sql_lit(alias),
                                    sql_lit(&check_sql)
                                ),
                                [],
                                |row| row.get(0),
                            );
                            match probe {
                                Ok(n) if n > 0 => {
                                    altered_columns.push((column.clone(), ty.clone()));
                                }
                                Ok(_) => {}
                                Err(_) => {
                                    uncertain_ddl.set(true);
                                    return Err(format!("while adding column '{column}': {msg}"));
                                }
                            }
                        }
                        return Err(msg);
                    }
                    altered_columns.push((column.clone(), ty.clone()));
                }
            }

            // 3. Apply the staging table to the destination atomically in one script.
            let bq_dest_cols = plan
                .columns
                .iter()
                .map(|c| bq_ident(c))
                .collect::<Vec<_>>()
                .join(", ");
            let bq_src_cols = plan
                .source
                .iter()
                .map(|(c, _)| bq_ident(c))
                .collect::<Vec<_>>()
                .join(", ");

            if plan.create {
                bq_exec(
                    &format!("CREATE TABLE {dest_bq} AS SELECT {bq_src_cols} FROM {stage_bq}"),
                    false,
                    true,
                )?;
                Ok((0, staged))
            } else if self.cfg.mode == Mode::Replace {
                self.in_time()?;
                let count_sql = format!("SELECT COUNT(*) AS n FROM {dest_bq}");
                let existing_rows: i64 = conn
                    .query_row(
                        &format!(
                            "SELECT n::BIGINT FROM bigquery_query({}, {}{})",
                            sql_lit(alias),
                            sql_lit(&count_sql),
                            timeout_arg(false)
                        ),
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|e| e.to_string())?;
                let deleted = usize::try_from(existing_rows.max(0)).unwrap_or(0);
                let script = format!(
                    "BEGIN TRANSACTION; \
                     DELETE FROM {dest_bq} WHERE TRUE; \
                     INSERT INTO {dest_bq} ({bq_dest_cols}) \
                     SELECT {bq_src_cols} FROM {stage_bq}; \
                     COMMIT TRANSACTION;"
                );
                bq_exec(&script, false, true)?;
                Ok((deleted, staged))
            } else if staged == 0 {
                Ok((0, 0))
            } else {
                let on_clause = self
                    .cfg
                    .key
                    .iter()
                    .map(|key_col| {
                        let dest_key = bq_ident(plan.their_name(key_col));
                        let src_key = plan
                            .source
                            .iter()
                            .find(|(ours, _)| same_name(ours, key_col))
                            .map_or(key_col.as_str(), |(ours, _)| ours.as_str());
                        format!("T.{dest_key} = S.{}", bq_ident(src_key))
                    })
                    .collect::<Vec<_>>()
                    .join(" AND ");
                let bq_src_vals = plan
                    .source
                    .iter()
                    .map(|(c, _)| format!("S.{}", bq_ident(c)))
                    .collect::<Vec<_>>()
                    .join(", ");
                let merge_sql = format!(
                    "MERGE INTO {dest_bq} AS T \
                     USING {stage_bq} AS S \
                     ON {on_clause} \
                     WHEN NOT MATCHED THEN \
                       INSERT ({bq_dest_cols}) \
                       VALUES ({bq_src_vals})"
                );
                let inserted = bq_exec(&merge_sql, false, true)?;
                Ok((0, inserted))
            }
        })();

        cleanup_stage();

        let (deleted, inserted) = outcome.map_err(|message| {
            let into = &plan.into;
            if !altered_columns.is_empty() {
                self.remember_added_columns(plan, into, &altered_columns);
            }
            let altered_names: Vec<&str> =
                altered_columns.iter().map(|(c, _)| c.as_str()).collect();
            classify_bq_write_error(
                &into.to_string(),
                &altered_names,
                applying_destination.get(),
                uncertain_ddl.get(),
                &message,
            )
        })?;

        Ok(Report {
            into: plan.into.clone(),
            created: plan.create,
            deleted,
            inserted,
            already_present: if self.cfg.mode == Mode::AddNew && !plan.create {
                offered.saturating_sub(inserted)
            } else {
                0
            },
            added_columns: plan.add.iter().map(|(column, _)| column.clone()).collect(),
            recorded_address: plan.address.is_some(),
            left_staging: None,
        })
    }
}

/// What to tell the author of a staging table Databricks still holds.
fn left_staging_note(table: &str) -> String {
    format!("The staging table {table} could not be dropped, and can be by hand")
}

/// Whether a Databricks write made its staging table, never did, or failed without a
/// confirmed refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DbxStage {
    /// `CREATE TABLE` did not succeed and Databricks or DuckDB answered with a refusal.
    NotMade,
    /// `CREATE TABLE` succeeded, or a retry found our staging table already existed, so
    /// the staging table is there and must be dropped.
    Made,
    /// `CREATE TABLE` failed without a confirmed refusal (interrupt, transport error,
    /// timeout, cancellation, or a non-`BAD_REQUEST` service error), so Databricks may
    /// have made the table or still make it after a drop.
    Unknown,
}

/// Clean up a Databricks staging table after the write attempt finishes.
///
/// Drops the table only when it was made or its creation failed without a confirmed
/// refusal, returning `(left_staging, note)` for any staging table the caller must report
/// to the author.
fn clean_up_dbx_stage(
    state: DbxStage,
    display_name: impl FnOnce() -> String,
    drop: impl FnOnce() -> bool,
) -> (Option<String>, Option<String>) {
    match state {
        DbxStage::NotMade => (None, None),
        DbxStage::Made => {
            if drop() {
                (None, None)
            } else {
                let table = display_name();
                let note = left_staging_note(&table);
                (Some(table), Some(note))
            }
        }
        DbxStage::Unknown => {
            let _ = drop();
            let table = display_name();
            let note = format!(
                "Databricks did not say whether the staging table {table} was made, \
                 so look for it, and drop it by hand if it is there"
            );
            (Some(table), Some(note))
        }
    }
}

/// A key column of a Databricks destination (`theirs`) and of the staging table (`ours`),
/// each as the two are compared, where the destination's column is a `ty`. Databricks
/// refuses to compare two collations, and pads a `CHAR` to its length when it is read.
fn dbx_key_match(theirs: &str, ours: &str, ty: Option<&String>) -> (String, String) {
    match ty.map(|ty| ty.to_ascii_lowercase()) {
        Some(ty) if ty.starts_with("char(") => {
            (format!("rtrim({theirs})"), format!("rtrim({ours})"))
        }
        Some(lower) if lower.contains(" collate ") => (
            theirs.to_string(),
            format!("CAST({ours} AS {})", ty.map_or("string", String::as_str)),
        ),
        _ => (theirs.to_string(), ours.to_string()),
    }
}

/// Whether `message` says Databricks ran the statement and refused it, so that nothing of
/// it was kept. Any other failure (a timeout, an interrupt, a lost connection, a refusal
/// while asking how a statement is getting on) may hide one that went on to finish. So may
/// a refusal because what it makes is already there: the extension sends a statement again
/// when the service answers that it is busy, and the first may have made it.
fn is_confirmed_dbx_rejection(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("databricks error bad_request:")
        && lower.contains("(http 200)")
        && !lower.contains("already_exists]")
}

/// Whether `message` says a statement was cut off before Databricks answered it, by an
/// interrupt or a lost connection, so that it may run there yet.
fn dbx_answer_was_lost(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("interrupted") || lower.contains("databricks transport error")
}

/// What became of the staging table when `CREATE TABLE` failed with `message`.
///
/// Confirmed Databricks SQL refusals ([`is_confirmed_dbx_rejection`]) and local DuckDB
/// errors before a statement is submitted leave no table (`NotMade`). A retry collision
/// (`already_exists]`) means the first attempt made our uniquely named staging table
/// (`Made`), so `DROP TABLE IF EXISTS` can clean it up. Any other Databricks or
/// interrupt failure leaves the outcome uncertain (`Unknown`).
fn dbx_stage_after_create_error(message: &str) -> DbxStage {
    let lower = message.to_lowercase();
    if lower.contains("databricks error bad_request:") && lower.contains("(http 200)") {
        return if lower.contains("already_exists]") {
            DbxStage::Made
        } else {
            DbxStage::NotMade
        };
    }
    if dbx_answer_was_lost(message)
        || lower.contains("databricks statement")
        || lower.contains("databricks error")
    {
        return DbxStage::Unknown;
    }
    DbxStage::NotMade
}

/// Whether `message` is an authoritative BigQuery SQL/job error confirming the statement
/// or multi-statement transaction was rejected and rolled back (as opposed to a timeout,
/// DuckDB interrupt, or lost transport reply where the server-side job may still commit).
fn is_confirmed_bq_rejection(message: &str) -> bool {
    let lower = message.to_lowercase();
    let ambiguous = [
        "interrupted",
        "timed out",
        "timeout_ms",
        "timeout expired",
        "request timeout",
        "operation timeout",
        "deadline exceeded",
        "connection reset",
        "broken pipe",
        "unexpected eof",
        "eof detected",
        "premature eof",
        "could not connect",
        "network is unreachable",
        "network error",
        "transport error",
        "out of time",
        "time limit ran out",
    ];
    if ambiguous.iter().any(|s| lower.contains(s)) {
        return false;
    }
    let confirmed = [
        "query error:",
        "required field",
        "cannot be null",
        "already exists",
        "not found:",
        "access denied",
        "permission denied",
        "invalid query",
        "syntax error",
        "does not match",
        "unrecognized name",
        "no matching signature",
        "cannot coerce",
        "duplicate",
        "constraint",
    ];
    confirmed.iter().any(|s| lower.contains(s))
}

/// Classify a BigQuery write failure as `Stop::Unsure`, `Stop::Left`, or `Stop::Failed`.
/// An explicit `uncertain_ddl` flag (set when an `ALTER TABLE` probe itself fails) always
/// yields `Stop::Unsure` without running `is_confirmed_bq_rejection` over the formatted
/// message, so column names containing rejection keywords cannot flip uncertainty.
fn classify_bq_write_error(
    into: &str,
    altered_names: &[&str],
    applying_destination: bool,
    uncertain_ddl: bool,
    message: &str,
) -> Stop {
    classify_staged_write_error(
        "BigQuery",
        into,
        altered_names,
        may_have_been_kept(
            uncertain_ddl,
            applying_destination,
            is_confirmed_bq_rejection(message),
        ),
        message,
    )
}

/// Whether a write reads the step's rows once into a table of its own, and checks,
/// compares, counts and inserts that one reading, since a view need not give the same
/// rows twice. An `add_new` does, and any write to BigQuery, Databricks or Snowflake. Any
/// other `replace` reads them once as it is, in its insert.
fn reads_rows_first(mode: &Mode, kind: ConnectionType) -> bool {
    *mode == Mode::AddNew
        || matches!(
            kind,
            ConnectionType::Bigquery | ConnectionType::Databricks | ConnectionType::Snowflake
        )
}

/// Build the `made` JSON payload handed to `snowflake_write.py` when the current
/// connection has a known address (`here`), a normalised Snowflake account, and a prior
/// ownership record on that same account with a non-empty database name.
fn snowflake_made_json(
    here: Option<&str>,
    sf_account: Option<&str>,
    made: Option<&crate::state::MadeTable>,
) -> Option<serde_json::Value> {
    let (Some(_), Some(acct), Some(made)) = (here, sf_account, made) else {
        return None;
    };
    let prefix = format!("snowflake://{acct}/");
    let made_db = made
        .address
        .strip_prefix(&prefix)
        .filter(|db| !db.is_empty())?;
    let parsed = made.table.parse::<TableRef>().ok();
    Some(serde_json::json!({
        "database": made_db,
        "schema": parsed.as_ref().and_then(|r| r.schema.as_deref()),
        "table": parsed.as_ref().map_or(made.table.as_str(), |r| r.name.as_str()),
        "columns": made.columns,
    }))
}

/// Build the `uv run` argument list for the copy of `snowflake_write.py` materialised
/// inside the private per-attempt `AnswerDir`. Passing `--isolated --no-project
/// --python >=3.11 --with snowflake-connector-python==5.4.0 -- python <script>` isolates
/// the helper from any local `.venv` while keeping the script in the owner-only directory
/// and letting `uv` key its cached environment by the pinned requirement rather than the
/// per-attempt script path. Credentials never enter argv.
fn snowflake_write_invocation(
    script_file: &Path,
    request_file: &Path,
    auth_file: &Path,
) -> Vec<String> {
    vec![
        "run".to_string(),
        "--isolated".to_string(),
        "--no-project".to_string(),
        "--python".to_string(),
        SNOWFLAKE_WRITE_PYTHON.to_string(),
        "--with".to_string(),
        SNOWFLAKE_WRITE_DEP.to_string(),
        "--".to_string(),
        "python".to_string(),
        script_file.display().to_string(),
        "--request-file".to_string(),
        request_file.display().to_string(),
        "--auth-file".to_string(),
        auth_file.display().to_string(),
    ]
}

/// Build the JSON payload written to the mode-0600 `--auth-file` for `snowflake_write.py`,
/// plus every secret value that must be scrubbed from any error or output.
fn snowflake_auth_payload(
    connection: &Connection,
    env: &std::collections::HashMap<String, String>,
) -> std::result::Result<(serde_json::Value, Vec<String>), String> {
    let raw_account = connection
        .host
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "a snowflake connection needs host: the account identifier".to_string())?;
    let account = crate::connection::snowflake_signin::normalize_snowflake_account(raw_account);
    if account.is_empty() {
        return Err("a snowflake connection needs host: the account identifier".to_string());
    }
    let mut creds: BTreeMap<&str, String> = BTreeMap::new();
    for (slot, var) in &connection.credentials {
        let Some(val) = env.get(var).filter(|v| !v.trim().is_empty()) else {
            return Err(format!(
                "credentials.{slot} names {var}, which is not set: arc looked in the \
                 environment, what --secrets-stdin gave, and the Protocol's dotenv: files"
            ));
        };
        creds.insert(slot.as_str(), val.clone());
    }
    let auth_slots: Vec<&str> = ["password", "private_key", "token", "refresh_token"]
        .into_iter()
        .filter(|slot| creds.contains_key(slot))
        .collect();
    if auth_slots.len() > 1 {
        return Err(format!(
            "a snowflake connection takes only one of password, private_key, token or \
             refresh_token; found {}",
            auth_slots.join(", ")
        ));
    }
    if creds.contains_key("refresh_token") {
        return Err(
            "a snowflake refresh_token must be exchanged for an access token before writing"
                .to_string(),
        );
    }

    let mut secrets = Vec::new();
    let mut payload = serde_json::Map::new();
    payload.insert("account".to_string(), serde_json::json!(account));
    if let Some(wh) = connection
        .options
        .get("warehouse")
        .map(String::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        payload.insert("warehouse".to_string(), serde_json::json!(wh));
    }
    if let Some(role) = connection
        .options
        .get("role")
        .map(String::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        payload.insert("role".to_string(), serde_json::json!(role));
    }

    if let Some(token) = creds.get("token") {
        payload.insert("auth_type".to_string(), serde_json::json!("oauth"));
        payload.insert("token".to_string(), serde_json::json!(token));
        secrets.push(token.clone());
        if let Some(user) = creds.get("user") {
            payload.insert("user".to_string(), serde_json::json!(user));
        }
    } else if let Some(private_key) = creds.get("private_key") {
        let user = creds.get("user").ok_or_else(|| {
            "a snowflake key-pair connection needs credentials.user alongside credentials.private_key"
                .to_string()
        })?;
        payload.insert("auth_type".to_string(), serde_json::json!("key_pair"));
        payload.insert("user".to_string(), serde_json::json!(user));
        payload.insert("private_key".to_string(), serde_json::json!(private_key));
        secrets.push(private_key.clone());
        if let Some(pw) = creds.get("private_key_password") {
            payload.insert("private_key_password".to_string(), serde_json::json!(pw));
            secrets.push(pw.clone());
        }
    } else if let Some(password) = creds.get("password") {
        let user = creds.get("user").ok_or_else(|| {
            "a snowflake password connection needs credentials.user alongside credentials.password"
                .to_string()
        })?;
        payload.insert("auth_type".to_string(), serde_json::json!("password"));
        payload.insert("user".to_string(), serde_json::json!(user));
        payload.insert("password".to_string(), serde_json::json!(password));
        secrets.push(password.clone());
    } else {
        return Err(
            "a snowflake connection needs one of credentials.refresh_token, credentials.token, \
             credentials.private_key or credentials.password"
                .to_string(),
        );
    }

    Ok((serde_json::Value::Object(payload), secrets))
}

struct SnowflakeScriptError {
    kind: String,
    message: String,
    added_columns: Vec<(String, String)>,
    had_trailer: bool,
}

/// Progress milestones emitted on stdout by `snowflake_write.py` before/after mutating
/// DDL (`ALTER TABLE`, `CREATE TABLE`) and `COMMIT`, used to avoid misclassifying a
/// timeout or abrupt crash as a clean rollback.
#[derive(Debug, Default, PartialEq, Eq)]
struct SnowflakeMilestones {
    alter_in_flight: Option<String>,
    committed_columns: Vec<(String, String)>,
    creating: bool,
    committing: bool,
}

impl SnowflakeMilestones {
    fn is_mutating_or_committed(&self) -> bool {
        self.alter_in_flight.is_some()
            || !self.committed_columns.is_empty()
            || self.creating
            || self.committing
    }

    fn timeout_ambiguity(&self, into: &str) -> Option<String> {
        if !self.is_mutating_or_committed() {
            return None;
        }
        let mut detail = if self.committing {
            format!(
                "the step's time limit ran out while Snowflake was committing the write to {into}, \
                 so look at {into} before running this again"
            )
        } else if self.creating {
            format!(
                "the step's time limit ran out while Snowflake was creating {into}, so look at \
                 {into} before running this again"
            )
        } else if let Some(ref col) = self.alter_in_flight {
            format!(
                "the step's time limit ran out while Snowflake was adding column {col} to {into}, \
                 so look at {into} before running this again"
            )
        } else {
            format!(
                "the step's time limit ran out after adding columns to {into}, so look at {into} \
                 before running this again"
            )
        };
        if !self.committed_columns.is_empty() {
            let names: Vec<&str> = self
                .committed_columns
                .iter()
                .map(|(c, _)| c.as_str())
                .collect();
            detail.push_str(&format!(
                ". Added column(s) {} stayed on {into}",
                list(&names)
            ));
        }
        Some(detail)
    }

    fn crash_ambiguity(&self, into: &str, msg: &str) -> Option<String> {
        if !self.is_mutating_or_committed() {
            return None;
        }
        let mut detail = format!(
            "the Snowflake helper exited unexpectedly after starting a change on {into}, so look \
             at {into} before running this again: {msg}"
        );
        if !self.committed_columns.is_empty() {
            let names: Vec<&str> = self
                .committed_columns
                .iter()
                .map(|(c, _)| c.as_str())
                .collect();
            detail.push_str(&format!(
                ". Added column(s) {} stayed on {into}",
                list(&names)
            ));
        }
        Some(detail)
    }
}

fn parse_snowflake_milestones(stdout: &str) -> SnowflakeMilestones {
    let mut state = SnowflakeMilestones::default();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let Some(progress) = val.get("progress").and_then(serde_json::Value::as_str) else {
            continue;
        };
        match progress {
            "alter_starting" => {
                state.alter_in_flight = val
                    .get("column")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
            }
            "alter_committed" => {
                state.alter_in_flight = None;
                if let (Some(col), Some(ty)) = (
                    val.get("column").and_then(serde_json::Value::as_str),
                    val.get("duck_type").and_then(serde_json::Value::as_str),
                ) && !state
                    .committed_columns
                    .iter()
                    .any(|(existing, _)| same_name(existing, col))
                {
                    state
                        .committed_columns
                        .push((col.to_string(), ty.to_string()));
                }
            }
            "creating" => state.creating = true,
            "committing" => state.committing = true,
            _ => {}
        }
    }
    state
}

/// Decode the optional `arc-snowflake-error: <json>` trailer printed by `snowflake_write.py`
/// on the last line of stderr, falling back to plain stderr text.
fn decode_snowflake_error_trailer(stderr: &str) -> SnowflakeScriptError {
    let trimmed = stderr.trim_end();
    if let Some(last) = trimmed.lines().rev().find(|l| !l.trim().is_empty())
        && let Some(raw_json) = last.trim().strip_prefix(SNOWFLAKE_ERROR_TRAILER)
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(raw_json)
    {
        let kind = val
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("failed")
            .to_string();
        let message = val
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(trimmed)
            .to_string();
        let added_columns = val
            .get("added_columns")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|pair| {
                        let arr = pair.as_array()?;
                        Some((
                            arr.first()?.as_str()?.to_string(),
                            arr.get(1)?.as_str()?.to_string(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        return SnowflakeScriptError {
            kind,
            message,
            added_columns,
            had_trailer: true,
        };
    }
    SnowflakeScriptError {
        kind: "failed".to_string(),
        message: if trimmed.is_empty() {
            "Snowflake write failed".to_string()
        } else {
            trimmed.to_string()
        },
        added_columns: Vec::new(),
        had_trailer: false,
    }
}

/// Whether a failed write may have been kept all the same: a column change could not be
/// looked up (`uncertain_ddl`), or the statement applying the rows was sent and the
/// service did not say it `rejected` it.
fn may_have_been_kept(uncertain_ddl: bool, applying: bool, rejected: bool) -> bool {
    uncertain_ddl || (applying && !rejected)
}

/// What a write that failed on its way through a staging table on `service` comes to:
/// `unconfirmed` where the statement that applies it may have been kept all the same.
fn classify_staged_write_error(
    service: &str,
    into: &str,
    altered_names: &[&str],
    unconfirmed: bool,
    message: &str,
) -> Stop {
    if unconfirmed {
        let suffix = if altered_names.is_empty() {
            String::new()
        } else {
            format!(
                " (added column(s) {} remain on {into})",
                list(altered_names)
            )
        };
        return Stop::Unsure(format!(
            "the write to {into} was sent, and {service} did not confirm it kept it, \
             so look at {into} before running this again{suffix}: {message}"
        ));
    }
    if !altered_names.is_empty() {
        return Stop::Left(format!(
            "the write to {into} failed and its rows were undone: {message}. Added \
             column(s) {} remain on {into}",
            list(altered_names)
        ));
    }
    Stop::Failed(format!(
        "the write to {into} failed and was undone, so it holds what it held before: \
         {message}"
    ))
}

/// Verify that a SQL Server collation name contains only safe identifier characters.
fn validate_mssql_collation(collation: &str) -> std::result::Result<(), String> {
    if collation.is_empty()
        || !collation
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(format!("unexpected SQL Server collation name: {collation}"));
    }
    Ok(())
}

/// Derive a T-SQL table-variable column definition and literal formatter from an existing
/// SQL Server column's metadata.
fn mssql_spec_from_column_info(
    info: &crate::database::MssqlColumnInfo,
) -> std::result::Result<(String, MssqlKeyFormat, Option<&'static str>), String> {
    let base = info
        .sql_type
        .split(['(', ' '])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let (sql_type, cast_dest) = match base.as_str() {
        "text" => ("varchar(max)".to_string(), Some("varchar(max)")),
        "ntext" => ("nvarchar(max)".to_string(), Some("nvarchar(max)")),
        _ => (info.sql_type.clone(), None),
    };
    if let Some(collation) = &info.collation {
        validate_mssql_collation(collation)?;
        return Ok((
            format!("{sql_type} COLLATE {collation}"),
            MssqlKeyFormat::String,
            cast_dest,
        ));
    }
    let format = if info.whole_number {
        MssqlKeyFormat::WholeNumber
    } else {
        match base.as_str() {
            "decimal" | "numeric" | "float" | "real" | "money" | "smallmoney" => {
                MssqlKeyFormat::DecimalOrFloat
            }
            "bit" => MssqlKeyFormat::Bit,
            "binary" | "varbinary" => MssqlKeyFormat::Binary,
            "datetime" => MssqlKeyFormat::LegacyDatetime("datetime"),
            "smalldatetime" => MssqlKeyFormat::LegacyDatetime("smalldatetime"),
            "datetime2" => MssqlKeyFormat::Timestamp,
            "datetimeoffset" => MssqlKeyFormat::TimestampTz,
            _ => MssqlKeyFormat::String,
        }
    };
    Ok((sql_type, format, cast_dest))
}

/// Derive a T-SQL table-variable column definition and literal formatter from a DuckDB
/// source column type when creating a new SQL Server table or adding a new key column.
fn mssql_spec_from_duckdb_type(
    duck_ty: &str,
    db_collation: Option<&str>,
) -> (String, MssqlKeyFormat) {
    let upper = duck_ty.trim().to_ascii_uppercase();
    if upper == "VARCHAR" {
        let def = match db_collation {
            Some(coll) => format!("nvarchar(max) COLLATE {coll}"),
            None => "nvarchar(max)".to_string(),
        };
        return (def, MssqlKeyFormat::String);
    }
    match upper.as_str() {
        "TINYINT" | "SMALLINT" | "INTEGER" | "BIGINT" | "UTINYINT" | "USMALLINT" | "UINTEGER" => {
            ("bigint".to_string(), MssqlKeyFormat::WholeNumber)
        }
        "UBIGINT" | "HUGEINT" | "UHUGEINT" => {
            ("decimal(38,0)".to_string(), MssqlKeyFormat::WholeNumber)
        }
        "FLOAT" | "DOUBLE" => ("float".to_string(), MssqlKeyFormat::DecimalOrFloat),
        "BOOLEAN" => ("bit".to_string(), MssqlKeyFormat::Bit),
        "BLOB" => ("varbinary(max)".to_string(), MssqlKeyFormat::Binary),
        "DATE" => ("date".to_string(), MssqlKeyFormat::String),
        "TIMESTAMPTZ" | "TIMESTAMP WITH TIME ZONE" => {
            ("datetimeoffset(6)".to_string(), MssqlKeyFormat::TimestampTz)
        }
        _ if upper.starts_with("DECIMAL") => {
            (upper.to_ascii_lowercase(), MssqlKeyFormat::DecimalOrFloat)
        }
        _ if upper.starts_with("TIMESTAMP") => {
            ("datetime2(6)".to_string(), MssqlKeyFormat::Timestamp)
        }
        _ => ("nvarchar(max)".to_string(), MssqlKeyFormat::String),
    }
}

/// Build the `SET NOCOUNT ON; DECLARE @k TABLE (...); INSERT INTO @k VALUES ...;` prefix
/// for SQL Server collation-aware key deduplication and `NOT EXISTS` checks. Chunks at
/// 500 rows per `INSERT` to stay well under T-SQL's 1,000-row constructor limit.
fn mssql_key_table_preamble(specs: &[MssqlKeySpec], rows: &[(i64, Vec<String>)]) -> String {
    let mut sql = String::from("SET NOCOUNT ON; DECLARE @k TABLE (__arc_rn BIGINT NOT NULL");
    for (i, spec) in specs.iter().enumerate() {
        sql.push_str(&format!(", k{i} {}", spec.tsql_def));
    }
    sql.push_str("); ");
    for chunk in rows.chunks(500) {
        sql.push_str("INSERT INTO @k VALUES ");
        for (idx, (rn, vals)) in chunk.iter().enumerate() {
            if idx > 0 {
                sql.push_str(", ");
            }
            sql.push_str(&format!("({rn}"));
            for (val, spec) in vals.iter().zip(specs) {
                sql.push_str(", ");
                match spec.format {
                    MssqlKeyFormat::WholeNumber
                    | MssqlKeyFormat::DecimalOrFloat
                    | MssqlKeyFormat::Bit => {
                        if !val.is_empty()
                            && val.bytes().all(|b| {
                                b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E')
                            })
                        {
                            sql.push_str(val);
                        } else {
                            sql.push_str(&crate::database::mssql_literal(val));
                        }
                    }
                    MssqlKeyFormat::Binary => {
                        sql.push_str(&format!(
                            "CONVERT(VARBINARY(MAX), {}, 2)",
                            crate::database::mssql_literal(val)
                        ));
                    }
                    MssqlKeyFormat::Timestamp => {
                        sql.push_str(&crate::database::mssql_literal(
                            &crate::database::format_tsql_temporal(val, false),
                        ));
                    }
                    MssqlKeyFormat::LegacyDatetime(target_ty) => {
                        sql.push_str(&format!(
                            "CAST(CAST({} AS datetime2(7)) AS {target_ty})",
                            crate::database::mssql_literal(&crate::database::format_tsql_temporal(
                                val, false
                            ))
                        ));
                    }
                    MssqlKeyFormat::TimestampTz => {
                        sql.push_str(&crate::database::mssql_literal(
                            &crate::database::format_tsql_temporal(val, true),
                        ));
                    }
                    MssqlKeyFormat::String => {
                        sql.push_str(&crate::database::mssql_literal(val));
                    }
                }
            }
            sql.push(')');
        }
        sql.push_str("; ");
    }
    sql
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
        // BigQuery is addressed by its Google Cloud project (`database:`).
        assert_eq!(
            at("type: bigquery\ndatabase: proj-a\n").as_deref(),
            Some("bigquery:///proj-a")
        );
        assert_ne!(
            at("type: bigquery\ndatabase: proj-a\n"),
            at("type: bigquery\ndatabase: proj-b\n")
        );
        // Databricks by its workspace and catalogue, however the host is written. The
        // warehouse only runs the statement.
        assert_eq!(
            at("type: databricks\nhost: https://Shop.example/\ndatabase: Sales\n").as_deref(),
            Some("databricks://shop.example/sales")
        );
        assert_eq!(at("type: databricks\nhost: shop.example\n"), None);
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
            "type: bigquery\n",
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
            extensions: crate::engine::ExtensionPins::new(),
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
            workspace_key: None,
            source_dir: dir,
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
            rotated_secrets: None,
            secrets: super::super::ResolvedStepSecrets::empty(),
            strip_env: super::super::no_strip_env(),
            scrubber: super::super::no_scrubber(),
            parent_inputs: super::super::no_parent_inputs(),
            connection: Some(handed),
        };
        DatabaseWrite.run(&serde_yaml::from_str(with).unwrap(), &ctx)
    }

    #[test]
    fn snowflake_unexchanged_refresh_token_is_refused_without_starting_python() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap();
        let db_path = dir.join("shop.duckdb");
        duckdb::Connection::open(&db_path)
            .unwrap()
            .execute_batch("CREATE TABLE out_tbl AS SELECT 1 AS id;")
            .unwrap();

        let sf_conn = Connection {
            r#type: ConnectionType::Snowflake,
            host: Some("acme-test".to_string()),
            port: None,
            database: Some("ANALYTICS".to_string()),
            schema: Some("PUBLIC".to_string()),
            path: None,
            credentials: [(
                "refresh_token".to_string(),
                "SF_RT_MUST_NOT_BE_EXCHANGED".to_string(),
            )]
            .into_iter()
            .collect(),
            options: std::collections::BTreeMap::new(),
            read_only: Some(false),
        };
        let handed = OpConnection {
            name: "wh".to_string(),
            prelude: crate::connection::ConnectionPrelude {
                install_statements: Vec::new(),
                attach_statements: Vec::new(),
                secret_values: Vec::new(),
                descriptors: Vec::new(),
                required_extensions: Vec::new(),
                env_vars: std::collections::BTreeMap::new(),
                temp_files: Vec::new(),
                skipped: Vec::new(),
            },
            sources: crate::connection::ConnectionPrelude {
                install_statements: Vec::new(),
                attach_statements: Vec::new(),
                secret_values: Vec::new(),
                descriptors: Vec::new(),
                required_extensions: Vec::new(),
                env_vars: std::collections::BTreeMap::new(),
                temp_files: Vec::new(),
                skipped: Vec::new(),
            },
            connection: sf_conn,
            made: None,
            made_now: std::sync::Mutex::new(None),
            env: [(
                "SF_RT_MUST_NOT_BE_EXCHANGED".to_string(),
                "rt_never_touch".to_string(),
            )]
            .into_iter()
            .collect(),
            scrub: Vec::new(),
            extensions: crate::engine::ExtensionPins::new(),
        };
        let empty = std::collections::HashMap::new();
        let ctx = OpContext {
            dir: &dir,
            db_path: &db_path,
            env: &empty,
            dotenv: &empty,
            timeout: Some(std::time::Duration::from_secs(5)),
            cache: None,
            packs: std::collections::HashMap::new(),
            step_name: "send_sf",
            workspace_key: None,
            source_dir: &dir,
            force: false,
            publish: false,
            no_publish: false,
            offline: true,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
            rotated_secrets: None,
            secrets: super::super::ResolvedStepSecrets::empty(),
            strip_env: super::super::no_strip_env(),
            scrubber: super::super::no_scrubber(),
            parent_inputs: super::super::no_parent_inputs(),
            connection: Some(handed),
        };
        let with: serde_yaml::Value =
            serde_yaml::from_str("table: out_tbl\nconnection: wh\ninto: dst\nmode: replace\n")
                .unwrap();
        let err = DatabaseWrite
            .run(&with, &ctx)
            .expect_err("unexchanged Snowflake refresh_token must be refused");
        let msg = err.to_string();
        assert!(
            msg.contains("refresh_token must be exchanged"),
            "expected unexchanged-refresh-token refusal, got: {msg}"
        );
        assert!(
            !msg.contains("rt_never_touch"),
            "refresh token must never appear in error: {msg}"
        );
    }

    #[test]
    fn snowflake_address_auth_and_error_trailer_work() {
        let dir = Path::new("/tmp");
        let sf = Connection {
            r#type: ConnectionType::Snowflake,
            host: Some("Org-Acct.snowflakecomputing.com".to_string()),
            port: None,
            database: Some("ANALYTICS".to_string()),
            schema: Some("PUBLIC".to_string()),
            path: None,
            credentials: [("token".to_string(), "SF_TOK".to_string())]
                .into_iter()
                .collect(),
            options: [
                ("warehouse".to_string(), "WH".to_string()),
                ("role".to_string(), "ANALYST".to_string()),
            ]
            .into_iter()
            .collect(),
            read_only: Some(false),
        };
        assert_eq!(
            address(&sf, dir, |_| None).as_deref(),
            Some("snowflake://org-acct/ANALYTICS")
        );
        let mut mixed = sf.clone();
        mixed.host = Some("Org-Acct.SnowflakeComputing.com".to_string());
        assert_eq!(
            address(&mixed, dir, |_| None).as_deref(),
            Some("snowflake://org-acct/ANALYTICS")
        );
        // Case-distinct Snowflake databases ("Sales" vs "SALES") must never share an ownership address.
        let mut sales_mixed = sf.clone();
        sales_mixed.database = Some("Sales".to_string());
        let mut sales_upper = sf.clone();
        sales_upper.database = Some("SALES".to_string());
        assert_eq!(
            address(&sales_mixed, dir, |_| None).as_deref(),
            Some("snowflake://org-acct/Sales")
        );
        assert_eq!(
            address(&sales_upper, dir, |_| None).as_deref(),
            Some("snowflake://org-acct/SALES")
        );
        assert_ne!(
            address(&sales_mixed, dir, |_| None),
            address(&sales_upper, dir, |_| None)
        );
        let mut no_db = sf.clone();
        no_db.database = None;
        assert_eq!(address(&no_db, dir, |_| None), None);
        let mut bare_suffix = sf.clone();
        bare_suffix.host = Some(".snowflakecomputing.com".to_string());
        assert_eq!(address(&bare_suffix, dir, |_| None), None);

        // Milestone parser separates safe pre-DDL timeouts from ambiguous DDL/COMMIT timeouts.
        assert_eq!(
            parse_snowflake_milestones("").timeout_ambiguity("PUBLIC.dst"),
            None
        );
        let mid_commit = parse_snowflake_milestones(
            "{\"progress\":\"alter_starting\",\"column\":\"extra\",\"duck_type\":\"BIGINT\"}\n\
             {\"progress\":\"alter_committed\",\"column\":\"extra\",\"duck_type\":\"BIGINT\"}\n\
             {\"progress\":\"committing\"}\n",
        );
        assert_eq!(
            mid_commit.committed_columns,
            vec![("extra".to_string(), "BIGINT".to_string())]
        );
        let msg = mid_commit
            .timeout_ambiguity("PUBLIC.dst")
            .expect("committing timeout must be unsure");
        assert!(msg.contains("committing") && msg.contains("extra"), "{msg}");

        let mid_create = parse_snowflake_milestones("{\"progress\":\"creating\"}\n");
        assert!(
            mid_create
                .timeout_ambiguity("PUBLIC.dst")
                .expect("creating timeout must be unsure")
                .contains("creating")
        );

        let env = [("SF_TOK".to_string(), "oauth-secret-val".to_string())]
            .into_iter()
            .collect();
        let (payload, secrets) = snowflake_auth_payload(&sf, &env).unwrap();
        assert_eq!(payload["auth_type"], "oauth");
        assert_eq!(payload["token"], "oauth-secret-val");
        assert_eq!(payload["warehouse"], "WH");
        assert_eq!(payload["role"], "ANALYST");
        assert_eq!(secrets, vec!["oauth-secret-val".to_string()]);
        let empty_acct_err = snowflake_auth_payload(&bare_suffix, &env).unwrap_err();
        assert!(
            empty_acct_err.contains("needs host: the account identifier"),
            "expected empty normalised account refusal, got: {empty_acct_err}"
        );

        let plain = decode_snowflake_error_trailer("plain failure");
        assert!(!plain.had_trailer);
        assert_eq!(plain.kind, "failed");
        assert_eq!(plain.message, "plain failure");
        assert!(plain.added_columns.is_empty());

        let decoded = decode_snowflake_error_trailer(
            "human line\narc-snowflake-error: {\"kind\":\"left\",\"message\":\"rolled back\",\"added_columns\":[[\"extra\",\"BIGINT\"]]}",
        );
        assert_eq!(decoded.kind, "left");
        assert_eq!(decoded.message, "rolled back");
        assert_eq!(
            decoded.added_columns,
            vec![("extra".to_string(), "BIGINT".to_string())]
        );

        let decoded_timeout = decode_snowflake_error_trailer(
            "the step's time limit ran out\narc-snowflake-error: {\"kind\":\"timeout\",\"message\":\"the step's time limit ran out\",\"added_columns\":[]}",
        );
        assert_eq!(decoded_timeout.kind, "timeout");
        assert!(decoded_timeout.had_trailer);
        assert!(decoded_timeout.added_columns.is_empty());

        let args = snowflake_write_invocation(
            Path::new("/tmp/private/snowflake_write.py"),
            Path::new("/tmp/private/req.json"),
            Path::new("/tmp/private/auth.json"),
        );
        assert_eq!(
            args,
            [
                "run",
                "--isolated",
                "--no-project",
                "--python",
                ">=3.11",
                "--with",
                "snowflake-connector-python==5.4.0",
                "--",
                "python",
                "/tmp/private/snowflake_write.py",
                "--request-file",
                "/tmp/private/req.json",
                "--auth-file",
                "/tmp/private/auth.json",
            ]
        );
        // Keep the PEP 723 header in `snowflake_write.py` locked in step with the
        // `snowflake_write_invocation` pin constants so neither can drift silently.
        assert!(
            SNOWFLAKE_WRITE_PY
                .contains(&format!("# requires-python = \"{SNOWFLAKE_WRITE_PYTHON}\"")),
            "SNOWFLAKE_WRITE_PYTHON must match snowflake_write.py header"
        );
        assert_eq!(
            crate::operator::uv::script_declared_dependencies(SNOWFLAKE_WRITE_PY).unwrap(),
            vec![SNOWFLAKE_WRITE_DEP.to_string()],
            "SNOWFLAKE_WRITE_DEP must match snowflake_write.py PEP 723 dependencies"
        );

        // Ownership handoff (`snowflake_made_json`) matches account prefix, requires a
        // current address and non-empty database name, and rejects other accounts.
        let prior = crate::state::MadeTable {
            address: "snowflake://org-acct/ANALYTICS".to_string(),
            table: "PUBLIC.orders".to_string(),
            columns: vec![("id".to_string(), "BIGINT".to_string())],
        };
        let handed = snowflake_made_json(
            Some("snowflake://org-acct/analytics"),
            Some("org-acct"),
            Some(&prior),
        )
        .expect("same-account ownership record must be handed to helper");
        assert_eq!(handed["database"], "ANALYTICS");
        assert_eq!(handed["schema"], "PUBLIC");
        assert_eq!(handed["table"], "orders");
        assert_eq!(handed["columns"], serde_json::json!([["id", "BIGINT"]]));
        assert!(snowflake_made_json(None, Some("org-acct"), Some(&prior)).is_none());
        assert!(
            snowflake_made_json(
                Some("snowflake://other-acct/ANALYTICS"),
                Some("other-acct"),
                Some(&prior),
            )
            .is_none()
        );
        assert!(
            snowflake_made_json(Some("snowflake://org-acct/ANALYTICS"), None, Some(&prior))
                .is_none()
        );
        let empty_db_prior = crate::state::MadeTable {
            address: "snowflake://org-acct/".to_string(),
            table: "PUBLIC.orders".to_string(),
            columns: vec![],
        };
        assert!(
            snowflake_made_json(
                Some("snowflake://org-acct/ANALYTICS"),
                Some("org-acct"),
                Some(&empty_db_prior),
            )
            .is_none()
        );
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

    #[test]
    fn bigquery_rejection_classification_separates_confirmed_and_unconfirmed_errors() {
        assert!(is_confirmed_bq_rejection(
            "Binder Error: Query execution failed: Query error: Required field label cannot be null"
        ));
        assert!(is_confirmed_bq_rejection(
            "Binder Error: Query execution failed: Query error: Required field network_id cannot be null"
        ));
        assert!(is_confirmed_bq_rejection(
            "Query error: Table geofence: Access Denied"
        ));
        assert!(is_confirmed_bq_rejection(
            "Access Denied: Table proj:ds.tbl: Permission denied"
        ));
        assert!(!is_confirmed_bq_rejection("INTERRUPT Error: Interrupted!"));
        assert!(!is_confirmed_bq_rejection(
            "BigQuery query timed out after timeout_ms"
        ));
        assert!(!is_confirmed_bq_rejection("Deadline Exceeded"));
        assert!(!is_confirmed_bq_rejection(
            "HTTP transport error: connection reset by peer"
        ));
    }

    /// Hard links to an input file or a file inside an input folder are recognised on
    /// every platform where file identity is compared (Unix and Windows).
    #[cfg(any(unix, windows))]
    #[test]
    fn hard_linked_input_files_are_recognised() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        std::fs::create_dir_all(dir.join("given/deep")).unwrap();
        let inside = dir.join("given/deep/app.db");
        std::fs::write(&inside, b"x").unwrap();
        let linked = dir.join("linked.db");
        std::fs::hard_link(&inside, &linked).unwrap();

        // Separate files, one with a single name and one with a second hard link of its own.
        let single = dir.join("single.db");
        std::fs::write(&single, b"x").unwrap();
        let other = dir.join("other.db");
        std::fs::write(&other, b"x").unwrap();
        std::fs::hard_link(&other, dir.join("other-again.db")).unwrap();

        let given = dir.join("given");
        assert!(same_file_within(&linked, &given));
        assert!(same_file_within(&linked, &inside));
        assert!(same_file_within(&inside, &linked));
        assert!(!same_file_within(&single, &given));
        assert!(!same_file_within(&other, &given));
        assert!(!same_file_within(&other, &inside));
        assert!(!same_file_within(&other, &dir.join("missing")));
        assert!(!same_file_within(&dir.join("not-made-yet.db"), &given));
    }

    /// On Windows a directory junction back to the input folder terminates the walk, and
    /// a junction into another folder still catches a hard link to a file inside it.
    #[cfg(windows)]
    #[test]
    fn windows_junctions_stop_cycles_and_catch_linked_files() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let given = dir.join("given");
        let apart = dir.join("apart");
        std::fs::create_dir_all(&given).unwrap();
        std::fs::create_dir_all(&apart).unwrap();

        let lone = apart.join("lone.db");
        std::fs::write(&lone, b"z").unwrap();
        let linked = dir.join("linked.db");
        std::fs::hard_link(&lone, &linked).unwrap();
        let other = dir.join("other.db");
        std::fs::write(&other, b"y").unwrap();

        let mk_junction = |link: &Path, target: &Path| {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .status()
                .expect("run cmd mklink /J");
            assert!(status.success(), "mklink /J failed: {status}");
        };

        // A junction cycle back to `given` must not loop infinitely.
        mk_junction(&given.join("round"), &given);
        assert!(!same_file_within(&other, &given));

        // A junction to `apart` exposes both `lone.db` and its hard link `linked.db`.
        assert!(!same_file_within(&linked, &given));
        mk_junction(&given.join("apart"), &apart);
        assert!(same_file_within(&lone, &given));
        assert!(same_file_within(&linked, &given));
        assert!(!same_file_within(&other, &given));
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

    #[test]
    fn mssql_key_table_preamble_formats_text_temporal_and_legacy_datetime_keys() {
        let specs = vec![
            MssqlKeySpec {
                their_col: "region".to_string(),
                tsql_def: "nvarchar(50) COLLATE SQL_Latin1_General_CP1_CI_AS".to_string(),
                format: MssqlKeyFormat::String,
                cast_dest: None,
            },
            MssqlKeySpec {
                their_col: "seen_tz".to_string(),
                tsql_def: "datetimeoffset(6)".to_string(),
                format: MssqlKeyFormat::TimestampTz,
                cast_dest: None,
            },
            MssqlKeySpec {
                their_col: "seen_dt".to_string(),
                tsql_def: "datetime".to_string(),
                format: MssqlKeyFormat::LegacyDatetime("datetime"),
                cast_dest: None,
            },
        ];
        let rows = vec![(
            1,
            vec![
                "O'North".to_string(),
                "2026-03-01T12:30:00.123456+00".to_string(),
                "2026-03-01T12:30:00.123456".to_string(),
            ],
        )];
        let sql = mssql_key_table_preamble(&specs, &rows);
        assert!(
            sql.contains(
                "DECLARE @k TABLE (__arc_rn BIGINT NOT NULL, \
                 k0 nvarchar(50) COLLATE SQL_Latin1_General_CP1_CI_AS, \
                 k1 datetimeoffset(6), k2 datetime);"
            ),
            "{sql}"
        );
        assert!(
            sql.contains(
                "(1, N'O''North', N'2026-03-01T12:30:00.123456+00:00', \
                 CAST(CAST(N'2026-03-01T12:30:00.123456' AS datetime2(7)) AS datetime))"
            ),
            "{sql}"
        );
    }

    #[test]
    fn mongodb_column_names_refuse_dots_and_leading_dollar_and_resolve_keys_case_insensitively() {
        let ok = vec![
            ("sku".to_string(), "VARCHAR".to_string()),
            ("amount".to_string(), "INTEGER".to_string()),
        ];
        assert!(validate_mongodb_column_names(&ok).is_ok());

        for bad in ["a.b", "$price"] {
            let cols = vec![(bad.to_string(), "VARCHAR".to_string())];
            let err = validate_mongodb_column_names(&cols).unwrap_err();
            assert!(err.contains(bad), "{err}");
        }

        let resolved = resolve_mongodb_keys(&["SKU".to_string(), "Amount".to_string()], &ok);
        assert_eq!(resolved, vec!["sku", "amount"]);
    }

    #[test]
    fn mongodb_export_preserves_scalar_and_list_decimals_as_exact_json_strings() {
        assert_eq!(
            mongodb_export_select_expr("price", "DECIMAL(18,4)"),
            "CAST(\"price\" AS VARCHAR) AS \"price\""
        );
        assert_eq!(
            mongodb_export_select_expr("prices", "DECIMAL(18,4)[]"),
            "CAST(\"prices\" AS VARCHAR[]) AS \"prices\""
        );
        assert_eq!(
            mongodb_export_select_expr("raw", "BLOB"),
            "base64(\"raw\") AS \"raw\""
        );
        assert_eq!(mongodb_export_select_expr("blobs", "BLOB[]"), "\"blobs\"");

        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("rows.jsonl");
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE t AS SELECT \
               CAST('12345678901234.5678' AS DECIMAL(18,4)) AS price, \
               [CAST('19.95' AS DECIMAL(10,2)), CAST('20.00' AS DECIMAL(10,2))] AS prices;",
        )
        .unwrap();
        let select = format!(
            "{}, {}",
            mongodb_export_select_expr("price", "DECIMAL(18,4)"),
            mongodb_export_select_expr("prices", "DECIMAL(10,2)[]"),
        );
        let lit = format!("'{}'", jsonl.to_string_lossy().replace('\'', "''"));
        conn.execute_batch(&format!(
            "COPY (SELECT {select} FROM t) TO {lit} (FORMAT json);"
        ))
        .unwrap();
        let text = std::fs::read_to_string(&jsonl).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!({
                "price": "12345678901234.5678",
                "prices": ["19.95", "20.00"],
            })
        );
    }

    #[test]
    fn bigquery_write_error_classification_honours_uncertain_ddl_over_column_names() {
        // Column names containing confirmed-rejection words (`duplicate`, `constraint`)
        // must not flip an uncertain ALTER TABLE probe failure into Failed/Left.
        match classify_bq_write_error(
            "ds.orders",
            &[],
            false,
            true,
            "while adding column 'duplicate_count': IO Error: HTTP 503 Service Unavailable",
        ) {
            Stop::Unsure(msg) => {
                assert!(msg.contains("did not confirm"), "{msg}");
                assert!(!msg.contains("remain on"), "{msg}");
            }
            other => panic!("expected Stop::Unsure, got {other:?}"),
        }

        // Uncertain DDL with earlier added columns includes the remaining-columns suffix.
        match classify_bq_write_error(
            "ds.orders",
            &["first_col"],
            false,
            true,
            "while adding column 'constraint_id': Connection closed",
        ) {
            Stop::Unsure(msg) => {
                assert!(
                    msg.contains("added column(s) first_col remain on ds.orders"),
                    "{msg}"
                );
            }
            other => panic!("expected Stop::Unsure, got {other:?}"),
        }

        // Destination apply with an ambiguous transport error is Unsure; with a confirmed
        // BigQuery rejection it is Failed (or Left when earlier columns landed).
        match classify_bq_write_error("ds.orders", &[], true, false, "IO Error: HTTP 503") {
            Stop::Unsure(_) => {}
            other => panic!("expected Stop::Unsure, got {other:?}"),
        }
        match classify_bq_write_error(
            "ds.orders",
            &[],
            true,
            false,
            "Query Error: Required field label cannot be null",
        ) {
            Stop::Failed(msg) => assert!(msg.contains("was undone"), "{msg}"),
            other => panic!("expected Stop::Failed, got {other:?}"),
        }
        match classify_bq_write_error(
            "ds.orders",
            &["extra"],
            true,
            false,
            "Query Error: Required field label cannot be null",
        ) {
            Stop::Left(msg) => {
                assert!(
                    msg.contains("Added column(s) extra remain on ds.orders"),
                    "{msg}"
                );
            }
            other => panic!("expected Stop::Left, got {other:?}"),
        }

        // Pre-destination failure (not applying destination, not uncertain DDL) is Failed.
        match classify_bq_write_error("ds.orders", &[], false, false, "IO Error: HTTP 503") {
            Stop::Failed(_) => {}
            other => panic!("expected Stop::Failed, got {other:?}"),
        }
    }

    #[test]
    fn a_databricks_write_is_undone_only_where_the_warehouse_refused_it() {
        assert!(is_confirmed_dbx_rejection(
            "IO Error: Databricks error BAD_REQUEST: [DELTA_NOT_NULL_CONSTRAINT_VIOLATED] NOT \
             NULL constraint violated for column: label. SQLSTATE: 23502 (HTTP 200)"
        ));
        for unconfirmed in [
            "INTERRUPT Error: Interrupted!",
            "IO Error: Databricks statement timed out after 3000 ms and was canceled",
            "IO Error: Databricks transport error during poll: Timeout was reached",
            // Said while asking how a statement already sent is getting on.
            "IO Error: Databricks error HTTP: Invalid access token. (HTTP 403)",
            "IO Error: Databricks error TEMPORARILY_UNAVAILABLE: try again (HTTP 503)",
            "IO Error: Databricks error HTTP: statement did not succeed: CANCELED (HTTP 200)",
            // Sent twice, the first having made it.
            "IO Error: Databricks error BAD_REQUEST: [TABLE_OR_VIEW_ALREADY_EXISTS] Cannot \
             create table or view `shop`.`orders` because it already exists. (HTTP 200)",
        ] {
            assert!(!is_confirmed_dbx_rejection(unconfirmed), "{unconfirmed}");
        }
        match classify_staged_write_error("Databricks", "shop.orders", &[], true, "lost") {
            Stop::Unsure(said) => {
                assert!(said.contains("Databricks did not confirm"), "{said}");
            }
            other => panic!("expected Stop::Unsure, got {other:?}"),
        }
    }

    #[test]
    fn a_databricks_statement_cut_off_may_run_yet() {
        for lost in [
            "INTERRUPT Error: Interrupted!",
            "IO Error: Databricks transport error during submit: Timeout was reached",
        ] {
            assert!(dbx_answer_was_lost(lost), "{lost}");
        }
        for answered in [
            "IO Error: Databricks error BAD_REQUEST: [SCHEMA_NOT_FOUND] no such schema (HTTP 200)",
            "Not implemented Error: Databricks has no type for TIME",
            OUT_OF_TIME,
        ] {
            assert!(!dbx_answer_was_lost(answered), "{answered}");
        }
    }

    #[test]
    fn a_stopped_databricks_warehouse_is_given_time_to_start() {
        assert_eq!(describe_seconds(ConnectionType::Databricks), 600);
        assert_eq!(describe_seconds(ConnectionType::Postgres), 60);
    }

    #[test]
    fn rows_used_more_than_once_are_read_first() {
        for (mode, kind, first) in [
            (Mode::AddNew, ConnectionType::Postgres, true),
            (Mode::AddNew, ConnectionType::Databricks, true),
            (Mode::Replace, ConnectionType::Databricks, true),
            (Mode::Replace, ConnectionType::Bigquery, true),
            (Mode::Replace, ConnectionType::Postgres, false),
        ] {
            assert_eq!(reads_rows_first(&mode, kind), first, "{kind:?}");
        }
    }

    #[test]
    fn a_failed_write_may_have_been_kept_unless_it_was_refused_or_never_sent() {
        for (uncertain_ddl, applying, rejected, kept) in [
            (false, false, false, false),
            (false, false, true, false),
            (false, true, true, false),
            (false, true, false, true),
            (true, false, true, true),
        ] {
            assert_eq!(may_have_been_kept(uncertain_ddl, applying, rejected), kept);
        }
    }

    /// A staging table nothing else will drop is named even once the time limit has run
    /// out, which a plain failure is set aside for.
    #[test]
    fn a_staging_table_left_behind_outlasts_the_time_limit() {
        let table = "shop._arcform_stage_1".to_string();
        let message = left_staging_note(&table);
        let failed = || Stop::Failed(message.clone());
        assert_eq!(failed().leaving(None).once(true), Stop::TimedOut);
        assert_eq!(
            failed().leaving(Some(&table)).once(true),
            Stop::Left(message.clone())
        );
        assert_eq!(
            Stop::Unsure("sent".into()).leaving(Some(&table)),
            Stop::Unsure("sent".into())
        );
    }

    #[test]
    fn a_databricks_key_is_compared_as_its_column_compares() {
        let of = |ty: &str| dbx_key_match("T.`k`", "S.`k`", Some(&ty.to_string()));
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(of("bigint"), pair("T.`k`", "S.`k`"));
        assert_eq!(of("string"), pair("T.`k`", "S.`k`"));
        assert_eq!(of("char(3)"), pair("rtrim(T.`k`)", "rtrim(S.`k`)"));
        assert_eq!(
            of("string collate UTF8_LCASE"),
            pair("T.`k`", "CAST(S.`k` AS string collate UTF8_LCASE)")
        );
    }

    #[test]
    fn a_databricks_staging_table_is_dropped_and_named_only_when_made_or_unknown() {
        let stage = || "shop._arcform_stage_1".to_string();

        // Refused creation: never drops and names no staging table.
        let drop_called = std::cell::Cell::new(false);
        assert_eq!(
            clean_up_dbx_stage(DbxStage::NotMade, stage, || {
                drop_called.set(true);
                false
            }),
            (None, None)
        );
        assert!(!drop_called.get());

        // Created and dropped cleanly: no staging table left.
        let drop_called = std::cell::Cell::new(false);
        assert_eq!(
            clean_up_dbx_stage(DbxStage::Made, stage, || {
                drop_called.set(true);
                true
            }),
            (None, None)
        );
        assert!(drop_called.get());

        // Created and drop failed: names the table as left behind.
        let (left, note) = clean_up_dbx_stage(DbxStage::Made, stage, || false);
        assert_eq!(left.as_deref(), Some("shop._arcform_stage_1"));
        assert_eq!(note, Some(left_staging_note("shop._arcform_stage_1")));

        // Creation got no answer: tries to drop, and names the table either way.
        for drop_ok in [true, false] {
            let drop_called = std::cell::Cell::new(false);
            let (left, note) = clean_up_dbx_stage(DbxStage::Unknown, stage, || {
                drop_called.set(true);
                drop_ok
            });
            assert!(drop_called.get());
            assert_eq!(left.as_deref(), Some("shop._arcform_stage_1"));
            let note = note.expect("unknown creation names the staging table");
            assert!(
                note.contains("Databricks did not say whether the staging table"),
                "{note}"
            );
        }
    }

    #[test]
    fn databricks_stage_creation_errors_classify_refusals_collisions_and_uncertainty() {
        for not_made in [
            "IO Error: Databricks error BAD_REQUEST: [SCHEMA_NOT_FOUND] no such schema (HTTP 200)",
            "IO Error: Databricks error BAD_REQUEST: [INSUFFICIENT_PERMISSIONS] Insufficient \
             privileges (HTTP 200)",
            "Not implemented Error: Databricks has no type for TIME",
            "Catalog Error: Schema with name missing does not exist!",
            OUT_OF_TIME,
        ] {
            assert_eq!(
                dbx_stage_after_create_error(not_made),
                DbxStage::NotMade,
                "{not_made}"
            );
        }

        assert_eq!(
            dbx_stage_after_create_error(
                "IO Error: Databricks error BAD_REQUEST: [TABLE_OR_VIEW_ALREADY_EXISTS] Cannot \
                 create table or view `shop`.`_arcform_stage_1` because it already exists. \
                 (HTTP 200)"
            ),
            DbxStage::Made
        );

        for unknown in [
            "INTERRUPT Error: Interrupted!",
            "IO Error: Databricks transport error during submit: Timeout was reached",
            "IO Error: Databricks transport error during poll: Timeout was reached",
            "IO Error: Databricks statement timed out after 3000 ms and was canceled",
            "IO Error: Databricks error BAD_REQUEST: transient (HTTP 503)",
            "IO Error: Databricks error TEMPORARILY_UNAVAILABLE: try again (HTTP 503)",
            "IO Error: Databricks error HTTP: statement did not succeed: CANCELED (HTTP 200)",
            "IO Error: Databricks error HTTP: Invalid access token. (HTTP 403)",
        ] {
            assert_eq!(
                dbx_stage_after_create_error(unknown),
                DbxStage::Unknown,
                "{unknown}"
            );
        }
    }

    #[test]
    fn refused_databricks_staging_creation_reports_the_refusal_alone() {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(
            "ATTACH ':memory:' AS lake; \
             CREATE SCHEMA lake.shop; \
             CREATE TEMP TABLE __arc_rows AS SELECT 1::BIGINT AS id, 'a' AS label;",
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pipeline.duckdb");
        let env = std::collections::HashMap::new();
        let dotenv = std::collections::HashMap::new();
        let forwarded_secrets = std::sync::Mutex::new(Vec::new());
        let secrets = crate::operator::ResolvedStepSecrets::default();
        let strip_env = BTreeSet::new();
        let scrubber = crate::secrets::SecretScrubber::new(Vec::new());
        let parent_inputs = indexmap::IndexMap::new();
        let ctx = OpContext {
            dir: dir.path(),
            db_path: &db_path,
            env: &env,
            dotenv: &dotenv,
            timeout: None,
            cache: None,
            packs: std::collections::HashMap::new(),
            step_name: "send",
            workspace_key: None,
            source_dir: dir.path(),
            force: false,
            publish: true,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets: &forwarded_secrets,
            rotated_secrets: None,
            secrets: &secrets,
            strip_env: &strip_env,
            scrubber: &scrubber,
            parent_inputs: &parent_inputs,
            connection: None,
            rotated_secrets: None,
        };
        let connection: Connection = serde_yaml::from_str(
            "type: databricks\nhost: https://shop.example\ndatabase: sales\nread_only: false\n",
        )
        .unwrap();
        let empty_prelude = || crate::connection::ConnectionPrelude {
            install_statements: Vec::new(),
            attach_statements: Vec::new(),
            env_vars: BTreeMap::new(),
            temp_files: Vec::new(),
            required_extensions: Vec::new(),
            secret_values: Vec::new(),
            descriptors: Vec::new(),
            skipped: Vec::new(),
        };
        let handed = OpConnection {
            name: "lake".to_string(),
            connection,
            prelude: empty_prelude(),
            sources: empty_prelude(),
            made: None,
            made_now: std::sync::Mutex::new(None),
            env: std::collections::HashMap::new(),
            scrub: Vec::new(),
            extensions: crate::engine::ExtensionPins::default(),
        };
        let cfg = DatabaseWriteConfig::parse(
            &serde_yaml::from_str(
                "table: local_rows\nconnection: lake\ninto: missing.orders\nmode: replace\n",
            )
            .unwrap(),
        )
        .unwrap();
        let step = Write {
            cfg: &cfg,
            handed: &handed,
            ctx: &ctx,
            deadline: None,
            settling: Arc::new(AtomicBool::new(false)),
        };

        // Schema `missing` does not exist, so CREATE TABLE for the staging table is
        // refused. The error must give the refusal alone, not claim a staging table was
        // left behind or record Stop::Left.
        let refused_plan = Plan {
            into: TableRef::new(Some("missing"), "orders"),
            create: true,
            source: vec![
                ("id".to_string(), "BIGINT".to_string()),
                ("label".to_string(), "VARCHAR".to_string()),
            ],
            columns: vec!["id".to_string(), "label".to_string()],
            add: Vec::new(),
            made_here: true,
            address: Some("databricks://shop.example/sales".to_string()),
            has_triggers: false,
            trim_key_columns: BTreeSet::new(),
            mssql_columns: BTreeMap::new(),
            their_types: BTreeMap::new(),
        };
        match step.write_databricks(
            &conn,
            &refused_plan,
            "\"lake\".\"missing\".\"orders\"",
            "temp.main.__arc_rows",
        ) {
            Err(Stop::Failed(msg)) => {
                assert!(msg.contains("missing"), "{msg}");
                assert!(!msg.contains("_arcform_stage_"), "{msg}");
                assert!(!msg.contains("could not be dropped"), "{msg}");
                assert!(!msg.contains("staging table"), "{msg}");
            }
            Err(other) => panic!("expected Stop::Failed with refusal alone, got {other:?}"),
            Ok(_) => panic!("expected Stop::Failed with refusal alone, got Ok"),
        }

        // Contrast: when the schema exists and the staging table IS created, a later
        // failure whose DROP cannot run records Stop::Left naming that staging table.
        let created_plan = Plan {
            into: TableRef::new(Some("shop"), "orders"),
            ..refused_plan
        };
        match step.write_databricks(
            &conn,
            &created_plan,
            "\"lake\".\"shop\".\"orders\"",
            "temp.main.__arc_rows",
        ) {
            Err(Stop::Left(msg)) => {
                assert!(msg.contains("shop._arcform_stage_"), "{msg}");
                assert!(msg.contains("could not be dropped"), "{msg}");
            }
            Err(other) => {
                panic!("expected Stop::Left naming the created staging table, got {other:?}")
            }
            Ok(_) => panic!("expected Stop::Left naming the created staging table, got Ok"),
        }
    }
}
