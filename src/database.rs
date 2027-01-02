//! Look inside a database other than a Protocol's own: list its tables, describe one,
//! and write a sample of one to Parquet with the parent rows its keys name. The verbs of
//! `arc database`.
//!
//! One interface, [`Remote`], sits over every kind of database, so a caller does not
//! know which route reaches it. PostgreSQL, MySQL, SQL Server, BigQuery, Databricks,
//! SQLite and DuckDB files are attached to a DuckDB that lives in memory inside arc's own process
//! ([`Attached`]), under the connection's name and always `READ_ONLY`, whatever the
//! connection's `read_only:` says. Nothing here writes to the database it reads.
//!
//! Each request runs under a time limit ([`Limits::seconds`], ten seconds unless the
//! caller asks for another). A server is told the limit itself, so that a statement
//! which runs over is stopped there: PostgreSQL as its `statement_timeout`, MySQL as a
//! `MAX_EXECUTION_TIME` hint on every query arc writes (the MySQL extension's own
//! catalogue reads carry none), SQL Server via `mssql_query_timeout`, refreshed before
//! each statement, BigQuery via `timeout_ms` on each `bigquery_query` call, and
//! Databricks via `dbx_statement_timeout_ms`, which cancels the statement in the
//! warehouse (see [`Attached::patience`]). DuckDB
//! is interrupted at the limit too, which is all that stops a read of a SQLite or DuckDB
//! file. A message from the database is scrubbed of every credential the connection was
//! given before it leaves this module.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use crate::connection::{
    Connection, ConnectionType, DATABRICKS_SUBMIT_MS, PostgresSession,
    databricks_statement_timeout, mongodb_sql_refusal,
};
use crate::secrets::SecretResolver;

mod bigquery;
mod catalog;
mod databricks;
pub(crate) mod mongodb;
mod mssql;
mod sample;
pub(crate) mod serve;
pub(crate) mod snowflake;
pub(crate) mod types;

pub(crate) use bigquery::{
    bq_escape, bq_ident, bq_literal, bq_table, find_bigquery_refs, rewrite_bigquery_views,
};
pub(crate) use catalog::{Destination, my_escape, my_literal, resolved_name};
pub(crate) use databricks::{dbx_ident, dbx_literal, dbx_table};
pub(crate) use mssql::{MssqlColumnInfo, format_tsql_temporal, mssql_ident, mssql_literal};
pub(crate) use types::{
    DatabaseError, DatabaseErrorCode, Limit, Limits, QueryIn, Sample, SampleFile, TableDescription,
    TableEntry, TableKind, TableRef,
};

/// A database arc can look inside.
pub(crate) trait Remote {
    /// Every table and view, with its column names and, where the database keeps them,
    /// its row count and size.
    fn tables(&self) -> Result<Vec<TableEntry>, DatabaseError>;

    /// One table's columns, keys in both directions, triggers and kept statistics.
    fn describe(&self, table: &TableRef) -> Result<TableDescription, DatabaseError>;

    /// Write up to `limits.rows` rows of `table` to a Parquet file in `into`, then the
    /// rows of each parent table that the sample's keys name. A declared foreign key is
    /// always followed. A table in `also` is followed too where a column of `table` is
    /// named as its key is.
    fn sample(
        &self,
        table: &TableRef,
        also: &[TableRef],
        into: &Path,
        limits: &Limits,
    ) -> Result<Sample, DatabaseError>;

    /// Run one read-only `SELECT` query in the database's own SQL, writing up to
    /// `limits.rows` rows to a Parquet file in `into`.
    fn query(&self, sql: &str, into: &Path, limits: &Limits) -> Result<Sample, DatabaseError>;

    /// Estimate the bytes a read-only `SELECT` query would read, where the database
    /// reports one (such as BigQuery's dry run); `None` where it does not.
    fn estimate(&self, sql: &str) -> Result<Option<u64>, DatabaseError>;
}

/// The name a connection handed to arc with no Protocol is attached under.
pub(crate) const STANDALONE_NAME: &str = "db";

/// The longest a PostgreSQL connection waits to connect, in seconds, when the connection
/// sets no `connect_timeout`: the limit a request runs under unless it asks another.
const CONNECT_TIMEOUT: u64 = 10;

/// How far past the time a request has left a PostgreSQL server's own limit may stand
/// before the connection is attached again with a shorter one.
const TIMEOUT_SLACK_MS: u64 = 1_000;

/// How long Databricks' extension is given to cancel a statement that ran over, past the
/// time it is allowed, before DuckDB is interrupted whatever it is doing.
const DATABRICKS_CANCEL: Duration = Duration::from_secs(5);

/// The DuckDB settings a type's extension is given once it is loaded, so that values
/// reach a sample as the server holds them. MySQL's would otherwise read a `TINYINT(1)`
/// or `BIT(1)` column as true or false, which loses every value but 0 and 1 and gives
/// a key the server matches to the wrong rows.
fn read_as_held(kind: Kind) -> &'static str {
    match kind {
        Kind::Mysql => "SET mysql_tinyint1_as_boolean = false; SET mysql_bit1_as_boolean = false;",
        _ => "",
    }
}

/// The settings a step that writes to `connection` gives its extension. MySQL's
/// `TINYINT(1)` is held as the number it is, as in [`read_as_held`], so a value sent and
/// a key compared reach the server whole. Its `BIT(1)` stays true or false: read as held
/// it is a blob, which neither a number nor a boolean can be written to, and it holds
/// nothing but 0 and 1 to lose.
pub(crate) fn settings_before_write(connection: &Connection) -> &'static str {
    match connection.r#type {
        ConnectionType::Mysql => "SET mysql_tinyint1_as_boolean = false;",
        ConnectionType::Mssql => "SET mssql_query_timeout = 0;",
        _ => "",
    }
}

/// The environment variable a type's client takes its port from when the connection
/// names none.
fn ambient_port(kind: Kind) -> Option<&'static str> {
    match kind {
        Kind::Postgres => Some("PGPORT"),
        Kind::Mysql => Some("MYSQL_TCP_PORT"),
        Kind::Mssql
        | Kind::Sqlite
        | Kind::Duckdb
        | Kind::Bigquery
        | Kind::Databricks
        | Kind::Snowflake => None,
    }
}

/// The port the client will connect to: the connection's own, else the one `set` in the
/// client's environment variable, else the type's usual one. None when the variable
/// holds no port, which is left to the client to report.
fn port_tried(kind: Kind, own: Option<u16>, set: Option<&str>) -> Option<u16> {
    match (own, set) {
        (Some(port), _) => Some(port),
        (None, Some(set)) => set.trim().parse().ok(),
        (None, None) => Some(match kind {
            Kind::Postgres => 5432,
            Kind::Mssql => 1433,
            _ => 3306,
        }),
    }
}

/// Check that something answers at a PostgreSQL or MySQL connection's address within
/// `seconds`, so that a host which drops every packet is given up on then and not when
/// the operating system gives up, which can be minutes. MySQL's client is given no
/// limit of its own, and waits for the server to speak first, so a MySQL address must
/// also send the first byte of its greeting within `seconds`: something that accepts a
/// connection and says nothing is not a MySQL server. The host name is looked up within
/// `seconds` too. A connection that names no host, as a file's does not, or a socket
/// file, is not checked, whatever host the client's environment would give it, and nor
/// is MySQL's `localhost`, which its client reaches
/// through a socket file. The port tried is the one the client will use, which without a
/// `port:` is `PGPORT` or `MYSQL_TCP_PORT` where arc's own environment sets it.
fn answers(kind: Kind, connection: &Connection, seconds: u64) -> Result<(), DatabaseError> {
    // A limit of no seconds still gets a second to try in.
    let deadline = Instant::now() + Duration::from_secs(seconds.max(1));
    answers_until(kind, connection, deadline)
}

/// Same as [`answers`], bounded by an explicit `deadline`.
fn answers_until(
    kind: Kind,
    connection: &Connection,
    deadline: Instant,
) -> Result<(), DatabaseError> {
    use std::net::{TcpStream, ToSocketAddrs};

    let Some(host) = connection.host.as_deref().filter(|h| !h.starts_with('/')) else {
        return Ok(());
    };
    // A list of hosts is libpq's to try in turn, and MySQL's client reaches `localhost`
    // through its socket file, which a TCP connect says nothing about. A SQL Server
    // named instance (`server\INSTANCE`) with no explicit port resolves its port via SQL
    // Server Browser (UDP 1434), so skip the TCP probe there; with an explicit port,
    // probe the server host part.
    // Databricks is reached over HTTPS, through a proxy where the environment names one,
    // and its extension gives up on a host that does not answer.
    if host.contains(',')
        || (kind == Kind::Mysql && host == "localhost")
        || matches!(kind, Kind::Databricks | Kind::Snowflake)
    {
        return Ok(());
    }
    let host = if kind == Kind::Mssql
        && let Some((server, _)) = host.split_once('\\')
    {
        if connection.port.is_none() || server.is_empty() {
            return Ok(());
        }
        server
    } else {
        host
    };
    let set = ambient_port(kind).and_then(|var| std::env::var(var).ok());
    let Some(port) = port_tried(kind, connection.port, set.as_deref()) else {
        return Ok(());
    };
    let unreachable = |why: &str| {
        DatabaseError::new(
            DatabaseErrorCode::Unreachable,
            format!("nothing answered at {host}:{port}: {why}"),
        )
    };
    // A lookup has no limit of its own, so it is waited for on another thread.
    let (found, lookup) = mpsc::channel();
    let name = (host.to_string(), port);
    std::thread::spawn(move || {
        let _ = found.send(
            name.to_socket_addrs()
                .map(|found| found.collect::<Vec<_>>()),
        );
    });
    let left = deadline.saturating_duration_since(Instant::now());
    let addresses = match lookup.recv_timeout(left) {
        Ok(Ok(addresses)) => addresses,
        Ok(Err(e)) => return Err(unreachable(&e.to_string())),
        Err(_) => return Err(unreachable("its name was not found in time")),
    };
    let mut last = None;
    for address in addresses {
        // With no time left this fails at once, as it should.
        let left = deadline.saturating_duration_since(Instant::now());
        let answered = TcpStream::connect_timeout(&address, left)
            .map_err(|e| e.to_string())
            .and_then(|stream| match kind {
                Kind::Mysql => greeted(&stream, deadline),
                _ => Ok(()),
            });
        match answered {
            Ok(()) => return Ok(()),
            Err(why) => last = Some(why),
        }
    }
    Err(match last {
        Some(why) => unreachable(&why),
        None => unreachable("the host name has no address"),
    })
}

/// Wait until `deadline` for the first byte a server sends on `stream` unasked, as a
/// MySQL server does. One that says nothing, or hangs up, sent no greeting.
fn greeted(stream: &std::net::TcpStream, deadline: Instant) -> Result<(), String> {
    let left = deadline.saturating_duration_since(Instant::now());
    // With no time left the limit cannot be set, which is no greeting either.
    let said = stream
        .set_read_timeout(Some(left))
        .and_then(|()| stream.peek(&mut [0u8; 1]));
    match said {
        Ok(read) if read > 0 => Ok(()),
        _ => Err("it sent no greeting".to_string()),
    }
}

/// A browsing connection handle: either a DuckDB-attached SQL database or a MongoDB
/// handle reached through `pymongo`.
pub(crate) enum ConnectionHandle {
    Attached(Box<Attached>),
    MongoDb(Box<mongodb::MongoDb>),
}

impl ConnectionHandle {
    pub(crate) fn query_duckdb(
        &self,
        sql: &str,
        protocol: Option<&Path>,
        into: &Path,
        limits: &Limits,
    ) -> Result<Sample, DatabaseError> {
        match self {
            Self::Attached(attached) => attached.query_duckdb(sql, protocol, into, limits),
            Self::MongoDb(mongo) => {
                // Route through `query_duckdb_many` so a query naming only the Protocol's
                // own tables succeeds, while any SQL naming the MongoDB connection is
                // refused pointing at `mongodb_read`.
                let mut connections = BTreeMap::new();
                connections.insert(mongo.alias().to_string(), mongo.connection().clone());
                let secrets = SecretResolver::new(None, HashMap::new());
                query_duckdb_many(
                    MultiDuckDbQuery {
                        connections: &connections,
                        secrets: &secrets,
                        dir: Path::new("."),
                        protocol,
                        sql,
                        into,
                        limits,
                        cancel: mongo.cancel_flag(),
                        application_name: None,
                    },
                    |_| {},
                )
            }
        }
    }

    pub(super) fn interrupt_handle(&self) -> Option<Arc<duckdb::InterruptHandle>> {
        match self {
            Self::Attached(attached) => Some(attached.interrupt_handle()),
            Self::MongoDb(_) => None,
        }
    }

    pub(super) fn pg_cancel_info(&self) -> Option<PgCancelInfo> {
        match self {
            Self::Attached(attached) => attached.pg_cancel_info(),
            Self::MongoDb(_) => None,
        }
    }

    pub(super) fn clear_first_deadline(&self) {
        if let Self::Attached(attached) = self {
            attached.clear_first_deadline();
        }
    }

    pub(super) fn set_cancel(&self, flag: Option<Arc<AtomicBool>>) {
        match self {
            Self::Attached(attached) => attached.set_cancel(flag),
            Self::MongoDb(mongo) => mongo.set_cancel(flag),
        }
    }

    pub(super) fn is_network(&self) -> bool {
        match self {
            Self::Attached(attached) => attached.is_network(),
            Self::MongoDb(_) => true,
        }
    }

    #[cfg(feature = "mcp")]
    pub(super) fn rotated_secret_var(&self) -> Option<&str> {
        match self {
            Self::Attached(attached) => attached.rotated_secret_var.as_deref(),
            Self::MongoDb(_) => None,
        }
    }
}

impl Remote for ConnectionHandle {
    fn tables(&self) -> Result<Vec<TableEntry>, DatabaseError> {
        match self {
            Self::Attached(attached) => attached.tables(),
            Self::MongoDb(mongo) => mongo.tables(),
        }
    }

    fn describe(&self, table: &TableRef) -> Result<TableDescription, DatabaseError> {
        match self {
            Self::Attached(attached) => attached.describe(table),
            Self::MongoDb(mongo) => mongo.describe(table),
        }
    }

    fn sample(
        &self,
        table: &TableRef,
        also: &[TableRef],
        into: &Path,
        limits: &Limits,
    ) -> Result<Sample, DatabaseError> {
        match self {
            Self::Attached(attached) => attached.sample(table, also, into, limits),
            Self::MongoDb(mongo) => mongo.sample(table, also, into, limits),
        }
    }

    fn query(&self, sql: &str, into: &Path, limits: &Limits) -> Result<Sample, DatabaseError> {
        match self {
            Self::Attached(attached) => attached.query(sql, into, limits),
            Self::MongoDb(mongo) => mongo.query(sql, into, limits),
        }
    }

    fn estimate(&self, sql: &str) -> Result<Option<u64>, DatabaseError> {
        match self {
            Self::Attached(attached) => attached.estimate(sql),
            Self::MongoDb(mongo) => mongo.estimate(sql),
        }
    }
}

/// Open `connection`, named `name`, to look inside it. Its credentials are read from
/// `secrets`, and a relative file path is read against `dir`.
///
/// A kind of database arc has no way into yet is refused. An extension DuckDB needs and
/// does not hold is installed, unless arc is offline.
///
/// `seconds` is the time limit of the request that follows, which starts here: a server
/// that does not answer is given up on within it, and the first request made of what
/// this returns runs in what is left of it. Installing an extension is not held to it,
/// nor is opening a DuckDB file at a web or object-store address, nor connecting to a
/// PostgreSQL `host` that lists several hosts, each of which gets its own
/// `connect_timeout`, nor connecting to a MySQL host named only by `MYSQL_HOST`.
#[allow(dead_code)] // Trait-object factory retained for non-DuckDB Remote backends.
pub(crate) fn open(
    name: &str,
    connection: &Connection,
    secrets: &SecretResolver,
    dir: &Path,
    seconds: u64,
) -> Result<Box<dyn Remote>, DatabaseError> {
    if connection.r#type == ConnectionType::Mongodb {
        let env = secrets.connection_env_map();
        return mongodb::MongoDb::open(name, connection, &env, seconds)
            .map(|m| Box::new(m) as Box<dyn Remote>);
    }
    open_attached(name, connection, secrets, dir, seconds, None)
        .map(|attached| Box::new(attached) as Box<dyn Remote>)
}

/// Open `connection` as a [`ConnectionHandle`], dispatching MongoDB to `pymongo` and SQL
/// databases to DuckDB.
pub(super) fn open_handle(
    name: &str,
    connection: &Connection,
    secrets: &SecretResolver,
    dir: &Path,
    seconds: u64,
    application_name: Option<String>,
) -> Result<ConnectionHandle, DatabaseError> {
    open_handle_with(
        name,
        connection,
        secrets,
        dir,
        seconds,
        application_name,
        crate::engine::ExtensionPins::new(),
    )
}

/// Options controlling Snowflake refresh-token rotation and process-level driver setup
/// when opening a one-shot `arc database` target.
#[derive(Debug, Default)]
pub(crate) struct OpenTargetOptions<'a> {
    /// Optional path where rotated Snowflake refresh tokens are written atomically
    /// (mode 0600 on Unix, refusing symlinks). Validated before exchanging any token.
    pub(crate) secret_updates: Option<&'a Path>,
    /// Whether this call is running on a strictly single-threaded startup path before any
    /// DuckDB instance or helper thread exists, so setting `SNOWFLAKE_ADBC_DRIVER_PATH` in
    /// the process environment is sound.
    pub(crate) allow_env_set: bool,
    /// Emit a stderr warning naming the variable when a refresh token rotates and no
    /// `secret_updates` file was provided.
    pub(crate) warn_on_rotation: bool,
    /// Optional out-slot populated immediately when Snowflake rotates a refresh token, so
    /// callers still learn the variable name even if a later step (such as DuckDB
    /// `ATTACH`) returns an error.
    pub(crate) rotated_secret_out: Option<&'a mut Option<String>>,
    /// Test-only override for Snowflake's OAuth origin (local HTTP server).
    #[cfg(test)]
    pub(crate) snowflake_oauth_base: Option<&'a str>,
    /// Test-only override skipping the process `SNOWFLAKE_ADBC_DRIVER_PATH` check so
    /// unit tests can exercise `open_attached_inner` without mutating process env.
    #[cfg(test)]
    pub(crate) assume_snowflake_driver_ready: bool,
    /// Test-only override skipping extension pre-checks/install so tests can reach
    /// post-OAuth `attach()` failures offline without touching DuckDB's extension repo.
    #[cfg(test)]
    pub(crate) skip_extension_install: bool,
}

fn open_handle_with(
    name: &str,
    connection: &Connection,
    secrets: &SecretResolver,
    dir: &Path,
    seconds: u64,
    application_name: Option<String>,
    pins: crate::engine::ExtensionPins,
) -> Result<ConnectionHandle, DatabaseError> {
    open_handle_with_opts(
        name,
        connection,
        secrets,
        dir,
        seconds,
        application_name,
        pins,
        OpenTargetOptions::default(),
    )
}

#[allow(clippy::too_many_arguments)]
fn open_handle_with_opts(
    name: &str,
    connection: &Connection,
    secrets: &SecretResolver,
    dir: &Path,
    seconds: u64,
    application_name: Option<String>,
    pins: crate::engine::ExtensionPins,
    opts: OpenTargetOptions<'_>,
) -> Result<ConnectionHandle, DatabaseError> {
    if connection.r#type == ConnectionType::Mongodb {
        let env = secrets.connection_env_map();
        return mongodb::MongoDb::open(name, connection, &env, seconds)
            .map(|m| ConnectionHandle::MongoDb(Box::new(m)));
    }
    open_attached_with_opts(
        name,
        connection,
        secrets.connection_env_map(),
        dir,
        seconds,
        application_name,
        pins,
        false,
        opts,
    )
    .map(|a| ConnectionHandle::Attached(Box::new(a)))
}

/// Open `connection` as an [`Attached`] handle directly. `application_name`, when set,
/// rides in a PostgreSQL connection string so a browsing session can cancel its running
/// queries via `pg_cancel_backend`.
pub(super) fn open_attached(
    name: &str,
    connection: &Connection,
    secrets: &SecretResolver,
    dir: &Path,
    seconds: u64,
    application_name: Option<String>,
) -> Result<Attached, DatabaseError> {
    open_attached_with(
        name,
        connection,
        secrets.connection_env_map(),
        dir,
        seconds,
        application_name,
        crate::engine::ExtensionPins::new(),
        false,
    )
}

/// Open `connection`, read-only, for a step that is about to write to it or probe its
/// metadata. `env` is where its credentials are read from, `pins` carries the Protocol's
/// extension pins, and `offline` forbids downloading missing extensions over the network.
pub(crate) fn open_before_write_offline(
    name: &str,
    connection: &Connection,
    env: &HashMap<String, String>,
    dir: &Path,
    seconds: u64,
    pins: crate::engine::ExtensionPins,
    offline: bool,
) -> Result<Attached, DatabaseError> {
    open_attached_with(
        name,
        connection,
        env.clone(),
        dir,
        seconds,
        None,
        pins,
        offline,
    )
}

#[allow(clippy::too_many_arguments)]
fn open_attached_with(
    name: &str,
    connection: &Connection,
    env: HashMap<String, String>,
    dir: &Path,
    seconds: u64,
    application_name: Option<String>,
    pins: crate::engine::ExtensionPins,
    offline: bool,
) -> Result<Attached, DatabaseError> {
    open_attached_with_opts(
        name,
        connection,
        env,
        dir,
        seconds,
        application_name,
        pins,
        offline,
        OpenTargetOptions::default(),
    )
}

#[allow(clippy::too_many_arguments)]
fn open_attached_with_opts(
    name: &str,
    connection: &Connection,
    env: HashMap<String, String>,
    dir: &Path,
    seconds: u64,
    application_name: Option<String>,
    pins: crate::engine::ExtensionPins,
    offline: bool,
    opts: OpenTargetOptions<'_>,
) -> Result<Attached, DatabaseError> {
    open_attached_inner(
        name,
        connection,
        env,
        dir,
        seconds,
        application_name,
        pins,
        offline,
        opts,
        answers,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn open_attached_with_probe(
    name: &str,
    connection: &Connection,
    env: HashMap<String, String>,
    dir: &Path,
    seconds: u64,
    application_name: Option<String>,
    pins: crate::engine::ExtensionPins,
    offline: bool,
    probe: impl FnOnce(Kind, &Connection, u64) -> Result<(), DatabaseError>,
) -> Result<Attached, DatabaseError> {
    open_attached_inner(
        name,
        connection,
        env,
        dir,
        seconds,
        application_name,
        pins,
        offline,
        OpenTargetOptions::default(),
        probe,
    )
}

/// Validate local extension vetting/pins, install any missing extension, and re-verify
/// pins on the freshly installed state (so a newly downloaded extension whose SHA-256
/// differs from `pins` is refused before any remote credential exchange such as
/// Snowflake OAuth).
pub(super) fn check_and_install_extensions_for_open(
    conn: &duckdb::Connection,
    name: &str,
    connection: &Connection,
    dir: &Path,
    env: &HashMap<String, String>,
    pins: &crate::engine::ExtensionPins,
    offline: bool,
) -> Result<(), DatabaseError> {
    let is_sf_oauth = connection.r#type == ConnectionType::Snowflake
        && connection.credentials.contains_key("refresh_token")
        && !["password", "private_key", "token"]
            .iter()
            .any(|slot| connection.credentials.contains_key(*slot));
    let (preflight_conn, preflight_env) = if is_sf_oauth {
        let mut c = connection.clone();
        c.credentials.remove("refresh_token");
        let synthetic_var = "__ARC_SNOWFLAKE_PREFLIGHT_TOKEN";
        c.credentials
            .insert("token".to_string(), synthetic_var.to_string());
        let mut e = env.clone();
        e.insert(
            synthetic_var.to_string(),
            "__arc_preflight_placeholder__".to_string(),
        );
        (std::borrow::Cow::Owned(c), std::borrow::Cow::Owned(e))
    } else {
        (
            std::borrow::Cow::Borrowed(connection),
            std::borrow::Cow::Borrowed(env),
        )
    };
    check_and_install_extensions_with(
        || {
            crate::inspect::check_one_extensions_for_open(
                conn,
                name,
                &preflight_conn,
                dir,
                &preflight_env,
                pins,
            )
        },
        || {
            crate::inspect::install_for_one(
                conn,
                name,
                &preflight_conn,
                dir,
                &preflight_env,
                pins,
                offline,
            )
        },
    )
}

fn check_and_install_extensions_with(
    mut check: impl FnMut() -> std::result::Result<(), String>,
    install: impl FnOnce() -> std::result::Result<(), String>,
) -> Result<(), DatabaseError> {
    // 1. Check before install so an already-installed mismatch refuses without downloading.
    check().map_err(|reason| {
        DatabaseError::new(
            classify(&reason),
            format!("arc could not open the database: {reason}"),
        )
    })?;
    // 2. Install any missing extension (honouring offline).
    install().map_err(|reason| {
        DatabaseError::new(
            DatabaseErrorCode::Failed,
            format!("arc could not open the database: {reason}"),
        )
    })?;
    // 3. Re-check with fresh `ExtensionsOnHand::read` so a newly installed extension whose
    //    hash disagrees with `pins` refuses before any OAuth refresh-token exchange.
    check().map_err(|reason| {
        DatabaseError::new(
            classify(&reason),
            format!("arc could not open the database: {reason}"),
        )
    })?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn open_attached_inner(
    name: &str,
    connection: &Connection,
    env: HashMap<String, String>,
    dir: &Path,
    seconds: u64,
    application_name: Option<String>,
    pins: crate::engine::ExtensionPins,
    offline: bool,
    opts: OpenTargetOptions<'_>,
    probe: impl FnOnce(Kind, &Connection, u64) -> Result<(), DatabaseError>,
) -> Result<Attached, DatabaseError> {
    if let Some(reason) = crate::connection::apple_silicon_refusal(connection.r#type) {
        return Err(DatabaseError::new(DatabaseErrorCode::Refused, reason));
    }
    let kind = match connection.r#type {
        ConnectionType::Postgres => Kind::Postgres,
        ConnectionType::Mysql => Kind::Mysql,
        ConnectionType::Mssql => Kind::Mssql,
        ConnectionType::Sqlite => Kind::Sqlite,
        ConnectionType::Duckdb => Kind::Duckdb,
        ConnectionType::Bigquery => Kind::Bigquery,
        ConnectionType::Databricks => Kind::Databricks,
        ConnectionType::Snowflake => Kind::Snowflake,
        other => {
            return Err(DatabaseError::new(
                DatabaseErrorCode::Refused,
                format!("arc cannot browse a {} database", other.canonical_name()),
            ));
        }
    };
    crate::connection::validate_standalone(name, connection)
        .map_err(|e| DatabaseError::new(DatabaseErrorCode::Refused, e.to_string()))?;
    let mut connection = connection.clone();
    let mut env = env;
    let mut extra_secrets: Vec<String> = Vec::new();
    if kind == Kind::Postgres {
        connection
            .options
            .entry("connect_timeout".to_string())
            .or_insert_with(|| seconds.clamp(1, CONNECT_TIMEOUT).to_string());
    }
    // Said before the address is tried: a credential that is not set is the same
    // mistake whether or not the server is up.
    if let Some((slot, variable)) = connection.credentials.iter().find(|(_, variable)| {
        env.get(*variable)
            .is_none_or(|value| value.trim().is_empty())
    }) {
        return Err(DatabaseError::new(
            DatabaseErrorCode::SignIn,
            format!(
                "credentials.{slot} names {variable}, which is not set: arc looked in the \
                 environment, what --secrets-stdin gave, and the Protocol's dotenv: files"
            ),
        ));
    }
    // Prepare or verify the Snowflake ADBC driver BEFORE exchanging any refresh token
    // over HTTP so offline or missing-driver refusals never rotate and lose a credential.
    if kind == Kind::Snowflake {
        if let Some(path) = opts.secret_updates {
            crate::connection::snowflake_signin::validate_secret_updates_path(path).map_err(
                |e| {
                    DatabaseError::new(
                        DatabaseErrorCode::Refused,
                        format!(
                            "cannot write rotated Snowflake credential to {}: {e}",
                            path.display()
                        ),
                    )
                },
            )?;
        }
        if opts.allow_env_set {
            snowflake::ensure_process_snowflake_driver_single_threaded(offline)?;
        } else {
            #[cfg(test)]
            let driver_ready = opts.assume_snowflake_driver_ready
                || snowflake::has_valid_process_snowflake_driver();
            #[cfg(not(test))]
            let driver_ready = snowflake::has_valid_process_snowflake_driver();
            if !driver_ready {
                return Err(DatabaseError::new(
                    DatabaseErrorCode::Failed,
                    "Snowflake ADBC driver path is not configured for this process; set \
                     SNOWFLAKE_ADBC_DRIVER_PATH or install the Snowflake driver pack first",
                ));
            }
        }
    }
    // Check whether this one-shot `arc database` open needs a Snowflake browser OAuth
    // refresh-token exchange (`arc database serve` does it with a session-scoped
    // TokenCache before calling `open_handle`). We defer the live HTTP exchange until
    // after local extension pin, offline, and install checks pass so local refusals never
    // rotate and lose a refresh token.
    let sf_oauth_exchange = if kind == Kind::Snowflake
        && let Some(env_var) = connection.credentials.get("refresh_token").cloned()
        && !["password", "private_key", "token"]
            .iter()
            .any(|slot| connection.credentials.contains_key(*slot))
    {
        let account = connection.host.as_deref().ok_or_else(|| {
            DatabaseError::new(
                DatabaseErrorCode::Refused,
                "a snowflake connection needs host: the account identifier",
            )
        })?;
        Some((account.to_string(), env_var))
    } else {
        None
    };
    // A read-only attach of a file that is not there would be refused in DuckDB's words,
    // or, for SQLite, could make the file.
    if let Some(path) = connection.path.as_deref()
        && connection.r#type.is_local_file(Some(path))
    {
        let file = dir.join(path);
        if !file.is_file() {
            return Err(DatabaseError::new(
                DatabaseErrorCode::Unreachable,
                format!("no database file at {}", file.display()),
            ));
        }
    }
    // The address is tried before anything is downloaded for it, and held to the
    // request's time; the download that may follow takes as long as it takes and is no
    // part of that time. A file names no host, so nothing is tried for one.
    let trying = Instant::now();
    probe(kind, &connection, seconds)?;
    let tried = trying.elapsed();
    let config = duckdb::Config::default()
        .with("autoinstall_known_extensions", "false")
        .map_err(|e| failed(&e.to_string(), &[]))?;
    let conn = crate::scratch_duckdb::open_in_memory_with_flags(config)
        .map_err(|e| failed(&e.to_string(), &[]))?;
    // Run local extension vetting/pin checks (before and after `install_for_one`) BEFORE
    // any Snowflake OAuth token exchange, substituting a synthetic OAuth token placeholder
    // so prelude validation sees the Snowflake extension requirement without contacting
    // Snowflake.
    #[cfg(test)]
    let run_ext_checks = !opts.skip_extension_install;
    #[cfg(not(test))]
    let run_ext_checks = true;
    if run_ext_checks {
        check_and_install_extensions_for_open(&conn, name, &connection, dir, &env, &pins, offline)?;
    }
    let remaining = remaining_attach_budget(seconds, tried)?;

    let mut rotated_secret_var: Option<String> = None;
    if let Some((account, env_var)) = sf_oauth_exchange {
        let rt = env.get(&env_var).cloned().unwrap_or_default();
        #[cfg(test)]
        let access_res = match opts.snowflake_oauth_base {
            Some(base) => crate::connection::snowflake_signin::access_token_at(base, &rt),
            None => crate::connection::snowflake_signin::access_token(&account, &rt),
        };
        #[cfg(not(test))]
        let access_res = crate::connection::snowflake_signin::access_token(&account, &rt);
        let access = access_res.map_err(|e| e.for_connection(name))?;
        extra_secrets.push(rt);
        extra_secrets.push(access.token.clone());
        if let Some(new_rt) = access.replaced {
            extra_secrets.push(new_rt.clone());
            rotated_secret_var = Some(env_var.clone());
            if let Some(slot) = opts.rotated_secret_out {
                *slot = Some(env_var.clone());
            }
            if let Some(path) = opts.secret_updates {
                let mut map = BTreeMap::new();
                map.insert(env_var.clone(), new_rt);
                crate::connection::snowflake_signin::write_secret_updates(path, &map).map_err(
                    |e| {
                        DatabaseError::new(
                            DatabaseErrorCode::Failed,
                            format!(
                                "could not write rotated Snowflake credential to {}: {e}",
                                path.display()
                            ),
                        )
                    },
                )?;
            } else if opts.warn_on_rotation {
                crate::terminal::eprintln_warning(crate::runner::snowflake_replaced_warning(
                    &env_var,
                ));
            }
        }
        connection.credentials.remove("refresh_token");
        let synthetic_var = "__ARC_SNOWFLAKE_ACCESS_TOKEN";
        connection
            .credentials
            .insert("token".to_string(), synthetic_var.to_string());
        env.insert(synthetic_var.to_string(), access.token);
    }
    let attached = Attached {
        conn,
        alias: name.to_string(),
        kind,
        connection,
        dir: dir.to_path_buf(),
        env,
        secrets: RefCell::new(extra_secrets),
        attached: Cell::new(false),
        statement_timeout_ms: Cell::new(
            u64::try_from(remaining.as_millis())
                .unwrap_or(u64::MAX)
                .max(1),
        ),
        first_deadline: Cell::new(Some(Instant::now() + remaining)),
        application_name,
        cancel: RefCell::new(None),
        pins,
        rotated_secret_var,
        sf_resolved_db: RefCell::new(None),
        sf_resolved_schema: RefCell::new(None),
    };
    attached.attach()?;
    Ok(attached)
}

/// Time left for the initial attach after the TCP reachability probe (`tried`). When a
/// positive request timeout has already been exhausted, fails immediately with `time_limit`.
fn remaining_attach_budget(seconds: u64, tried: Duration) -> Result<Duration, DatabaseError> {
    let remaining = Duration::from_secs(seconds).saturating_sub(tried);
    if seconds > 0 && remaining.is_zero() {
        return Err(time_limit());
    }
    Ok(remaining)
}

/// An opened one-shot target for `arc database`: the [`ConnectionHandle`] plus the
/// Protocol's own DuckDB file path, when opened via `--connection` and that file exists.
pub(crate) struct OpenedTarget {
    pub(crate) attached: ConnectionHandle,
    pub(crate) protocol_db: Option<PathBuf>,
    /// Variable name whose Snowflake OAuth refresh token was rotated during opening, if any.
    #[cfg(feature = "mcp")]
    pub(crate) rotated_secret_var: Option<String>,
}

/// Open the database an `arc database` command names: the connection `connection`
/// declared by the Protocol in `dir`, or the one `connection_json` holds, which is the
/// body of one `connections:` entry. `dir` is the current folder when it is not given.
/// `secrets` is what `--secrets-stdin` read, which credentials are looked for in after
/// the environment and before the Protocol's `dotenv:` files.
pub(crate) fn open_target_with(
    connection: Option<&str>,
    connection_json: Option<&str>,
    dir: Option<&Path>,
    secrets: Option<crate::secrets::SecretInput>,
    seconds: u64,
    opts: OpenTargetOptions<'_>,
) -> Result<OpenedTarget, DatabaseError> {
    let refused = |message: String| DatabaseError::new(DatabaseErrorCode::Refused, message);
    let dir = dir.unwrap_or(Path::new("."));
    match (connection, connection_json) {
        (Some(name), _) => {
            let manifest =
                crate::manifest::Manifest::load(dir).map_err(|e| refused(e.to_string()))?;
            let Some(declared) = manifest.connections.get(name) else {
                let known: Vec<&str> = manifest.connections.keys().map(String::as_str).collect();
                return Err(refused(format!(
                    "the Protocol in {} declares no connection '{name}'; it declares {}",
                    dir.display(),
                    if known.is_empty() {
                        "none".to_string()
                    } else {
                        known.join(", ")
                    }
                )));
            };
            let dotenv = crate::runner::load_dotenv_files(dir, &manifest.dotenv);
            let resolver = SecretResolver::new(secrets, dotenv);
            let attached = open_handle_with_opts(
                name,
                declared,
                &resolver,
                dir,
                seconds,
                None,
                manifest.extensions.clone(),
                opts,
            )?;
            #[cfg(feature = "mcp")]
            let rotated_secret_var = attached.rotated_secret_var().map(str::to_string);
            let protocol_db = crate::protocol_read::protocol_db_path(dir)
                .ok()
                .filter(|path| path.is_file());
            Ok(OpenedTarget {
                attached,
                protocol_db,
                #[cfg(feature = "mcp")]
                rotated_secret_var,
            })
        }
        (None, Some(json)) => {
            // The parser's own message can quote a value, and a value put in the wrong
            // place may be a secret, so only where it stopped is passed on.
            let declared: Connection = serde_json::from_str(json).map_err(|e| {
                refused(format!(
                    "--connection-json is not the body of one connections: entry (column \
                     {}): give type and its non-secret settings (host, port, database, \
                     schema, path, options), and under credentials the name of the \
                     environment variable that holds each secret",
                    e.column()
                ))
            })?;
            let resolver = SecretResolver::new(secrets, HashMap::new());
            let attached = open_handle_with_opts(
                STANDALONE_NAME,
                &declared,
                &resolver,
                dir,
                seconds,
                None,
                crate::engine::ExtensionPins::new(),
                opts,
            )?;
            #[cfg(feature = "mcp")]
            let rotated_secret_var = attached.rotated_secret_var().map(str::to_string);
            Ok(OpenedTarget {
                attached,
                protocol_db: None,
                #[cfg(feature = "mcp")]
                rotated_secret_var,
            })
        }
        (None, None) => Err(refused(
            "name the database with --connection or --connection-json".to_string(),
        )),
    }
}

/// The kinds of database [`Attached`] reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Postgres,
    Mysql,
    Mssql,
    Sqlite,
    Duckdb,
    Bigquery,
    Databricks,
    Snowflake,
}

/// Everything a second short-lived connection needs to cancel a running PostgreSQL
/// backend for one browsing session via `pg_cancel_backend`.
#[derive(Clone)]
pub(super) struct PgCancelInfo {
    pub(super) connection: Connection,
    pub(super) dir: PathBuf,
    pub(super) env: HashMap<String, String>,
    pub(super) application_name: String,
}

/// A database attached, read-only, to a DuckDB in memory under its connection's name.
pub(crate) struct Attached {
    conn: duckdb::Connection,
    /// The name it is attached under.
    alias: String,
    kind: Kind,
    connection: Connection,
    dir: PathBuf,
    /// Where the connection's credentials are read from when it is attached.
    env: HashMap<String, String>,
    /// Every credential DuckDB was handed, scrubbed from what it says back.
    secrets: RefCell<Vec<String>>,
    /// Whether the connection is currently attached in `self.conn` (cleared before a
    /// PostgreSQL timeout re-attach so a failed re-attach does not leave `within`
    /// believing the alias is still attached).
    attached: Cell<bool>,
    /// The statement timeout a PostgreSQL server was given when this was attached.
    statement_timeout_ms: Cell<u64>,
    /// When the request this was opened for must have finished by, until that request
    /// takes it: its time began when the connection was opened.
    first_deadline: Cell<Option<Instant>>,
    /// Optional libpq `application_name` identifying this session's PostgreSQL backends.
    application_name: Option<String>,
    /// Cancellation flag for the currently running request, set by `serve`.
    cancel: RefCell<Option<Arc<AtomicBool>>>,
    /// Extension pins from the Protocol's manifest (empty for standalone connections).
    pins: crate::engine::ExtensionPins,
    /// Variable name whose Snowflake OAuth refresh token was rotated during opening, if any.
    #[cfg_attr(not(feature = "mcp"), allow(dead_code))]
    rotated_secret_var: Option<String>,
    /// Cached Snowflake database name after exact-first / uppercase-fallback resolution.
    pub(super) sf_resolved_db: RefCell<Option<Option<String>>>,
    /// Cached Snowflake configured schema name after exact-first / uppercase-fallback resolution.
    pub(super) sf_resolved_schema: RefCell<Option<Option<String>>>,
}

/// When a request must have finished by, and whether a caller cancelled it.
pub(super) struct Clock {
    deadline: Instant,
    cancelled: Option<Arc<AtomicBool>>,
}

impl Clock {
    fn with_cancel(seconds: u64, cancelled: Option<Arc<AtomicBool>>) -> Self {
        Self {
            deadline: Instant::now() + Duration::from_secs(seconds),
            cancelled,
        }
    }

    /// A clock that began before now.
    fn until(deadline: Instant, cancelled: Option<Arc<AtomicBool>>) -> Self {
        Self {
            deadline,
            cancelled,
        }
    }

    /// Whether the caller cancelled this request.
    pub(super) fn is_cancelled(&self) -> bool {
        self.cancelled
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }

    /// The time left, or `None` once there is none.
    pub(super) fn left(&self) -> Option<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        (!left.is_zero()).then_some(left)
    }
}

/// How often the interrupt watcher checks `clock.cancelled` or re-sends `handle.interrupt()`
/// after cancellation or timeout has triggered.
///
/// DuckDB clears a connection's interrupt flag at the start of each statement, so a single
/// `interrupt()` that lands just before statement execution starts (or between statements
/// in a batch) is silently dropped. Re-sending until the guarded closure returns guarantees
/// the running statement observes it, and joining the watcher before returning guarantees
/// no interrupt leaks onto the next request.
const INTERRUPT_POLL: Duration = Duration::from_millis(10);

/// Failure returned by [`run_with_duckdb_guard`].
pub(super) enum GuardedErr {
    Cancelled,
    DuckDb {
        error: duckdb::Error,
        timed_out: bool,
    },
}

/// Run `work` on `conn` on a deep stack while a watcher thread enforces `limit` and
/// `clock`'s cancellation flag through `conn.interrupt_handle()`.
///
/// Once cancelled or past `limit`, the watcher re-sends `handle.interrupt()` every
/// [`INTERRUPT_POLL`] until `work` finishes so an interrupt arriving right before DuckDB
/// enters statement execution is never lost. The watcher is joined before returning so no
/// late interrupt can land on a subsequent statement.
pub(super) fn run_with_duckdb_guard<T>(
    conn: &duckdb::Connection,
    clock: &Clock,
    limit: Duration,
    work: impl FnOnce(&duckdb::Connection) -> duckdb::Result<T>,
) -> Result<T, GuardedErr> {
    let handle = conn.interrupt_handle();
    let fired = Arc::new(AtomicBool::new(false));
    let cancel = clock.cancelled.clone();
    let (done, wait) = mpsc::channel::<()>();
    let watcher = {
        let fired = Arc::clone(&fired);
        std::thread::spawn(move || {
            let deadline = Instant::now() + limit;
            loop {
                let cancelled = cancel
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::SeqCst));
                let remaining = deadline.saturating_duration_since(Instant::now());
                let step = if cancelled {
                    handle.interrupt();
                    INTERRUPT_POLL
                } else if remaining.is_zero() {
                    fired.store(true, Ordering::SeqCst);
                    handle.interrupt();
                    INTERRUPT_POLL
                } else {
                    remaining.min(INTERRUPT_POLL)
                };
                if wait.recv_timeout(step) != Err(mpsc::RecvTimeoutError::Timeout) {
                    break;
                }
            }
        })
    };
    // DuckDB plans a nested query by recursion, on the stack it is called on.
    let result = crate::sql_tree::on_deep_stack(|| work(conn));
    // Dropping the sender wakes the watcher, which is joined so that no interrupt
    // can land on the statement after this one.
    drop(done);
    let _ = watcher.join();
    if clock.is_cancelled() {
        return Err(GuardedErr::Cancelled);
    }
    result.map_err(|error| GuardedErr::DuckDb {
        error,
        timed_out: fired.load(Ordering::SeqCst),
    })
}

/// A row of a result, each value as text.
pub(super) type Row = Vec<Option<String>>;

impl Attached {
    /// Attach the connection.
    fn attach(&self) -> Result<(), DatabaseError> {
        let timeout = matches!(self.kind, Kind::Postgres | Kind::Mssql | Kind::Databricks)
            .then(|| self.statement_timeout_ms.get());
        match crate::inspect::attach_one_read_only(
            &self.conn,
            &self.alias,
            &self.connection,
            &self.dir,
            &self.env,
            PostgresSession {
                statement_timeout_ms: timeout,
                application_name: self.application_name.as_deref(),
            },
            &self.pins,
        ) {
            Ok(secrets) => {
                // Keep any pre-exchange secrets (such as Snowflake's original and rotated
                // refresh tokens) alongside the secrets attached into DuckDB.
                let mut held = self.secrets.borrow_mut();
                for secret in secrets {
                    if !held.contains(&secret) {
                        held.push(secret);
                    }
                }
                drop(held);
                let settings = read_as_held(self.kind);
                if !settings.is_empty() {
                    self.conn
                        .execute_batch(settings)
                        .map_err(|e| self.failure(&e.to_string()))?;
                }
                if self.kind == Kind::Mssql {
                    let secs = self
                        .statement_timeout_ms
                        .get()
                        .div_ceil(1_000)
                        .clamp(1, i32::MAX as u64);
                    self.statement_timeout_ms.set(secs.saturating_mul(1_000));
                } else if self.kind == Kind::Snowflake {
                    // Force the first Snowflake statement to arm STATEMENT_TIMEOUT_IN_SECONDS.
                    self.statement_timeout_ms.set(0);
                }
                self.attached.set(true);
                Ok(())
            }
            Err(reason) => Err(DatabaseError::new(
                classify(&reason),
                format!("arc could not open the database: {reason}"),
            )),
        }
    }

    /// How long DuckDB is given to answer a statement with `left` on the clock before it
    /// is interrupted. Databricks gets longer than `left`, for a statement interrupted
    /// while the request that starts it is open has no id yet to cancel it by, and would
    /// run on in the warehouse: that request may take [`DATABRICKS_SUBMIT_MS`], after
    /// which the extension cancels the statement itself.
    fn patience(kind: Kind, left: Duration) -> Duration {
        match kind {
            Kind::Databricks => {
                left.max(Duration::from_millis(DATABRICKS_SUBMIT_MS)) + DATABRICKS_CANCEL
            }
            _ => left,
        }
    }

    /// Set the limit SQL Server's (`mssql_query_timeout`, in whole seconds), Databricks'
    /// (`dbx_statement_timeout_ms`), or Snowflake's (`ALTER SESSION SET
    /// STATEMENT_TIMEOUT_IN_SECONDS`) gives a statement to what is left on `clock`, before
    /// each one, so sequential catalogue or sample queries cannot each run for the initial
    /// full limit and Snowflake cancels timed-out statements on the server.
    pub(super) fn refresh_statement_timeout(&self, clock: &Clock) -> Result<(), DatabaseError> {
        if !matches!(self.kind, Kind::Mssql | Kind::Databricks | Kind::Snowflake) {
            return Ok(());
        }
        if clock.is_cancelled() {
            return Err(cancelled_error());
        }
        let Some(left) = clock.left() else {
            return Err(time_limit());
        };
        let left_ms = u64::try_from(left.as_millis()).unwrap_or(u64::MAX);
        if self.kind == Kind::Databricks {
            return self
                .conn
                .execute_batch(&databricks_statement_timeout(left_ms))
                .map_err(|e| map_cancel(clock, self.failure(&e.to_string())));
        }
        let secs = left_ms.div_ceil(1_000).clamp(1, i32::MAX as u64);
        let secs_ms = secs.saturating_mul(1_000);
        if self.kind == Kind::Snowflake {
            if self.statement_timeout_ms.get() == secs_ms {
                return Ok(());
            }
            let call = self.remote_call(&format!(
                "ALTER SESSION SET STATEMENT_TIMEOUT_IN_SECONDS = {secs}"
            ));
            self.guarded(clock, |conn| {
                conn.execute_batch(&format!("SELECT * FROM {call};"))
            })?;
            self.statement_timeout_ms.set(secs_ms);
            return Ok(());
        }
        self.statement_timeout_ms.set(secs_ms);
        self.conn
            .execute_batch(&format!("SET mssql_query_timeout = {secs};"))
            .map_err(|e| map_cancel(clock, self.failure(&e.to_string())))
    }

    /// A handle that interrupts any statement currently executing on this DuckDB connection.
    pub(super) fn interrupt_handle(&self) -> Arc<duckdb::InterruptHandle> {
        self.conn.interrupt_handle()
    }

    /// The PostgreSQL server cancel metadata for this handle, when it is a PostgreSQL
    /// connection opened with an `application_name`.
    pub(super) fn pg_cancel_info(&self) -> Option<PgCancelInfo> {
        if self.kind != Kind::Postgres {
            return None;
        }
        let application_name = self.application_name.clone()?;
        Some(PgCancelInfo {
            connection: self.connection.clone(),
            dir: self.dir.clone(),
            env: self.env.clone(),
            application_name,
        })
    }

    /// Clear the opening deadline so a long-lived browsing session gives each request its
    /// own fresh time limit rather than consuming the opening connect budget.
    pub(super) fn clear_first_deadline(&self) {
        self.first_deadline.set(None);
    }

    /// Attach or clear the cancellation flag for the currently running request.
    pub(super) fn set_cancel(&self, flag: Option<Arc<AtomicBool>>) {
        *self.cancel.borrow_mut() = flag;
    }

    /// Whether this connection talks to a network server (so a dropped connection is
    /// worth re-opening once).
    pub(super) fn is_network(&self) -> bool {
        matches!(
            self.kind,
            Kind::Postgres
                | Kind::Mysql
                | Kind::Mssql
                | Kind::Bigquery
                | Kind::Databricks
                | Kind::Snowflake
        )
    }

    /// The clock a request of `seconds` runs on: the one that began when the connection
    /// was opened, for the first request, and one that begins now for each after it.
    pub(super) fn clock(&self, seconds: u64) -> Clock {
        let cancelled = self.cancel.borrow().clone();
        match self.first_deadline.take() {
            Some(deadline) => Clock::until(deadline, cancelled),
            None => Clock::with_cancel(seconds, cancelled),
        }
    }

    /// Have a PostgreSQL server stop a statement by the time `clock` runs out, by
    /// attaching it again where the limit it was attached under is not the time left,
    /// give or take [`TIMEOUT_SLACK_MS`]. The limit rides in the connection string, so it
    /// cannot be changed on a connection that is open, and it is the server's limit
    /// for each statement: without this, one that starts late in a request could run
    /// on in the server for the whole limit again.
    pub(super) fn within(&self, clock: &Clock) -> Result<(), DatabaseError> {
        if clock.is_cancelled() {
            return Err(cancelled_error());
        }
        if matches!(self.kind, Kind::Mssql | Kind::Databricks | Kind::Snowflake) {
            return self.refresh_statement_timeout(clock);
        }
        if self.kind != Kind::Postgres {
            return Ok(());
        }
        let Some(left) = clock.left() else {
            return Err(time_limit());
        };
        let wanted = u64::try_from(left.as_millis()).unwrap_or(u64::MAX).max(1);
        let held = self.statement_timeout_ms.get();
        if self.attached.get() && held >= wanted && held - wanted <= TIMEOUT_SLACK_MS {
            return Ok(());
        }
        self.attached.set(false);
        self.conn
            .execute_batch(&format!(
                "DETACH IF EXISTS {}; DROP SECRET IF EXISTS {};",
                ident(&self.alias),
                ident(&format!("__arc_conn_{}", self.alias))
            ))
            .map_err(|e| map_cancel(clock, self.failure(&e.to_string())))?;
        self.statement_timeout_ms.set(wanted);
        self.attach().map_err(|e| map_cancel(clock, e))
    }

    /// Run `work` on the connection, interrupting DuckDB when `clock` runs out. A
    /// cancelled request returns `cancelled`; an error DuckDB gives after the timeout
    /// interrupt, or that says the database stopped the statement for running too long,
    /// is `time_limit`; any other is scrubbed and classified.
    pub(super) fn guarded<T>(
        &self,
        clock: &Clock,
        work: impl FnOnce(&duckdb::Connection) -> duckdb::Result<T>,
    ) -> Result<T, DatabaseError> {
        if clock.is_cancelled() {
            return Err(cancelled_error());
        }
        let Some(left) = clock.left() else {
            return Err(time_limit());
        };
        let left = Self::patience(self.kind, left);
        let started = Instant::now();
        let result = run_with_duckdb_guard(&self.conn, clock, left, work);
        result.map_err(|err| {
            let GuardedErr::DuckDb {
                error: e,
                timed_out,
            } = err
            else {
                return cancelled_error();
            };
            let message = e.to_string();
            // When `mssql_query_timeout` expires before the client watcher fires, DuckDB's
            // mssql extension closes the TDS socket and surfaces "Connection closed while
            // waiting for COLMETADATA". Treat that as a time limit only when the elapsed
            // wall time actually reached the timeout we armed, so a genuinely dropped
            // connection still classifies as `unreachable`.
            let mssql_timeout_closed = self.kind == Kind::Mssql
                && message
                    .to_ascii_lowercase()
                    .contains("connection closed while waiting")
                && started.elapsed() + Duration::from_millis(250)
                    >= Duration::from_millis(self.statement_timeout_ms.get());
            if timed_out || says_timed_out(&message) || mssql_timeout_closed {
                time_limit()
            } else {
                self.failure(&message)
            }
        })
    }

    /// The rows of the DuckDB query `sql`, each value cast to text.
    pub(super) fn local_rows(&self, clock: &Clock, sql: &str) -> Result<Vec<Row>, DatabaseError> {
        let sql = format!("SELECT COLUMNS(*)::VARCHAR FROM ({sql})");
        self.guarded(clock, |conn| {
            let mut statement = conn.prepare(&sql)?;
            let mut rows = statement.query([])?;
            let width = rows.as_ref().map_or(0, |s| s.column_count());
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(
                    (0..width)
                        .map(|i| row.get::<_, Option<String>>(i))
                        .collect::<duckdb::Result<Row>>()?,
                );
            }
            Ok(out)
        })
    }

    /// The rows of `sql`, written in the database's own SQL and run there: through the
    /// extension's query function for PostgreSQL, MySQL and SQLite. A DuckDB file has no
    /// SQL of its own, so this is not called for one.
    pub(super) fn remote_rows(&self, clock: &Clock, sql: &str) -> Result<Vec<Row>, DatabaseError> {
        if self.kind == Kind::Databricks {
            return self.databricks_rows(clock, sql);
        }
        self.refresh_statement_timeout(clock)?;
        let sql = self.stoppable(clock, sql);
        self.local_rows(clock, &format!("SELECT * FROM {}", self.remote_call(&sql)))
    }

    /// `sql`, a `SELECT` in the database's own SQL, with MySQL's hint that has the
    /// server stop it when `clock` runs out. MySQL takes its limit a statement at a
    /// time; the other kinds are stopped another way, and their SQL is left as it is.
    pub(super) fn stoppable(&self, clock: &Clock, sql: &str) -> String {
        match sql.strip_prefix("SELECT ") {
            Some(rest) if self.kind == Kind::Mysql => {
                let left = clock.left().map_or(1, |left| left.as_millis().max(1));
                format!("SELECT /*+ MAX_EXECUTION_TIME({left}) */ {rest}")
            }
            _ => sql.to_string(),
        }
    }

    /// The table function call that runs `sql` in the database. A DuckDB file has no
    /// such function, and is never asked this way: DuckDB reads it as its own.
    pub(super) fn remote_call(&self, sql: &str) -> String {
        if self.kind == Kind::Snowflake {
            return format!(
                "snowflake_query({}, {})",
                literal(sql),
                literal(&format!("__arc_conn_{}", self.alias))
            );
        }
        let function = match self.kind {
            Kind::Postgres => "postgres_query",
            Kind::Mysql => "mysql_query",
            Kind::Mssql => "mssql_scan",
            Kind::Bigquery => "bigquery_query",
            Kind::Databricks => "databricks_query",
            Kind::Sqlite | Kind::Duckdb => "sqlite_query",
            Kind::Snowflake => unreachable!(),
        };
        format!("{function}({}, {})", literal(&self.alias), literal(sql))
    }

    /// `schema.name` under the attached catalogue, as DuckDB SQL names it.
    pub(super) fn local_name(&self, schema: &str, name: &str) -> String {
        format!("{}.{}.{}", ident(&self.alias), ident(schema), ident(name))
    }

    /// A failure in DuckDB's or the database's words, scrubbed and classified.
    pub(super) fn failure(&self, message: &str) -> DatabaseError {
        failed(message, &self.secrets.borrow())
    }

    /// Validate that `sql` is a single read-only `SELECT` in this database's dialect.
    fn validate_database_select(&self, sql: &str) -> Result<String, DatabaseError> {
        match self.kind {
            Kind::Sqlite | Kind::Duckdb => {
                crate::inspect::gate_single_select(&self.conn, sql, true).map_err(|e| {
                    DatabaseError::new(
                        DatabaseErrorCode::Refused,
                        crate::engine::scrub_secrets(e.to_string().trim(), &self.secrets.borrow()),
                    )
                })
            }
            Kind::Postgres
            | Kind::Mysql
            | Kind::Mssql
            | Kind::Bigquery
            | Kind::Databricks
            | Kind::Snowflake => {
                crate::connection::extract_single_select(sql, self.connection.r#type)
                    .map_err(|reason| DatabaseError::new(DatabaseErrorCode::Refused, reason))
            }
        }
    }

    /// Run one read-only DuckDB `SELECT` over this attached connection and, when given,
    /// the Protocol's own DuckDB file (attached read-only for this request and detached
    /// straight after so another process can open it immediately).
    pub(crate) fn query_duckdb(
        &self,
        sql: &str,
        protocol: Option<&Path>,
        into: &Path,
        limits: &Limits,
    ) -> Result<Sample, DatabaseError> {
        let clock = self.clock(limits.seconds);
        let stmt = crate::inspect::gate_single_select(&self.conn, sql, true).map_err(|e| {
            map_cancel(
                &clock,
                DatabaseError::new(
                    DatabaseErrorCode::Refused,
                    crate::engine::scrub_secrets(e.to_string().trim(), &self.secrets.borrow()),
                ),
            )
        })?;
        // Run the BigQuery byte cap and Protocol view/macro check before attaching the
        // Protocol file to `self.conn` so reading `__arc_protocol` never triggers remote
        // BigQuery catalogue calls and only one connection holds the Protocol file at a time.
        let (stmt, view_lookup_note) = if self.kind == Kind::Bigquery {
            let bq_conns = BTreeMap::from([(self.alias.clone(), &self.connection)]);
            match bigquery::prepare_duckdb_bigquery_query(
                &self.conn,
                &bq_conns,
                &stmt,
                protocol,
                &clock,
                limits.bytes,
                &self.secrets.borrow(),
            ) {
                Ok(prepared) => prepared,
                Err(err) if err.code == DatabaseErrorCode::TimeLimit => {
                    return Ok(Sample {
                        files: Vec::new(),
                        method: "duckdb".to_string(),
                        stopped_by: Some(Limit::Time),
                    });
                }
                Err(err) => return Err(err),
            }
        } else {
            (stmt, None)
        };
        let _proto_guard = match protocol {
            Some(path) => Some(
                ProtocolAttachGuard::attach(&self.conn, path, &self.secrets.borrow())
                    .map_err(|e| map_cancel(&clock, e))?,
            ),
            None => None,
        };
        let into = sample::prepare(into)?;
        let path = into.join("query.parquet");
        let rows_limit = limits.rows.max(1);
        let result = self.within(&clock).and_then(|()| {
            self.copy(
                &clock,
                &format!("SELECT * FROM ({stmt}) AS __arc_q LIMIT {rows_limit}"),
                &path,
            )
        });
        match result {
            Ok(rows) => Ok(Sample {
                files: vec![SampleFile {
                    table: "query".to_string(),
                    path,
                    rows,
                    parents_of: None,
                    columns: Vec::new(),
                    references: Vec::new(),
                }],
                method: "duckdb".to_string(),
                stopped_by: None,
            }),
            Err(e) if e.code == DatabaseErrorCode::TimeLimit => Ok(Sample {
                files: Vec::new(),
                method: "duckdb".to_string(),
                stopped_by: Some(Limit::Time),
            }),
            Err(e) => Err(bigquery::attach_view_lookup_note(
                e,
                view_lookup_note.as_deref(),
            )),
        }
    }
}

/// Attaches a Protocol's own DuckDB file read-only as `__arc_protocol` and switches the
/// session to it so bare table names resolve against the Protocol's tables. On drop,
/// switches back to `memory` and detaches `__arc_protocol`, releasing the file lock.
struct ProtocolAttachGuard<'a> {
    conn: &'a duckdb::Connection,
}

impl<'a> ProtocolAttachGuard<'a> {
    fn attach(
        conn: &'a duckdb::Connection,
        path: &Path,
        secrets: &[String],
    ) -> Result<Self, DatabaseError> {
        if !path.is_file() {
            return Err(DatabaseError::new(
                DatabaseErrorCode::Unreachable,
                format!("no protocol database file at {}", path.display()),
            ));
        }
        let path_str = sample::path_text(path)?;
        conn.execute_batch(&format!(
            "ATTACH {} AS __arc_protocol (READ_ONLY); USE __arc_protocol;",
            literal(path_str)
        ))
        .map_err(|e| failed(&e.to_string(), secrets))?;
        Ok(Self { conn })
    }
}

impl Drop for ProtocolAttachGuard<'_> {
    fn drop(&mut self) {
        let _ = self
            .conn
            .execute_batch("USE memory; DETACH IF EXISTS __arc_protocol;");
    }
}

/// Switches DuckDB's current catalogue to `alias` and restores `memory` on drop.
struct UseDatabaseGuard<'a> {
    conn: &'a duckdb::Connection,
}

impl<'a> UseDatabaseGuard<'a> {
    fn enter(
        conn: &'a duckdb::Connection,
        alias: &str,
        secrets: &[String],
    ) -> Result<Self, DatabaseError> {
        conn.execute_batch(&format!("USE {};", ident(alias)))
            .map_err(|e| failed(&e.to_string(), secrets))?;
        Ok(Self { conn })
    }
}

impl Drop for UseDatabaseGuard<'_> {
    fn drop(&mut self) {
        let _ = self.conn.execute_batch("USE memory;");
    }
}

/// Parameters for running one DuckDB `SELECT` across multiple connections in a browsing
/// session plus an optional Protocol database file.
pub(super) struct MultiDuckDbQuery<'a> {
    pub(super) connections: &'a BTreeMap<String, Connection>,
    pub(super) secrets: &'a SecretResolver,
    pub(super) dir: &'a Path,
    pub(super) protocol: Option<&'a Path>,
    pub(super) sql: &'a str,
    pub(super) into: &'a Path,
    pub(super) limits: &'a Limits,
    pub(super) cancel: Option<Arc<AtomicBool>>,
    pub(super) application_name: Option<&'a str>,
}

/// Run one read-only DuckDB `SELECT` across several attached connections and an optional
/// Protocol database file. Calls `on_open` with the fresh DuckDB connection's interrupt
/// handle before running so a concurrent `cancel` can interrupt it.
pub(super) fn query_duckdb_many(
    req: MultiDuckDbQuery<'_>,
    on_open: impl FnOnce(Arc<duckdb::InterruptHandle>),
) -> Result<Sample, DatabaseError> {
    let clock = Clock::with_cancel(req.limits.seconds, req.cancel);
    if clock.is_cancelled() {
        return Err(cancelled_error());
    }
    let config = duckdb::Config::default()
        .with("autoinstall_known_extensions", "false")
        .map_err(|e| failed(&e.to_string(), &[]))?;
    let conn = crate::scratch_duckdb::open_in_memory_with_flags(config)
        .map_err(|e| failed(&e.to_string(), &[]))?;
    on_open(conn.interrupt_handle());

    let stmt = crate::inspect::gate_single_select(&conn, req.sql, true).map_err(|e| {
        map_cancel(
            &clock,
            DatabaseError::new(DatabaseErrorCode::Refused, e.to_string()),
        )
    })?;

    // If the DuckDB SQL explicitly names any MongoDB connection in the session, refuse
    // pointing at `mongodb_read`; otherwise simply skip MongoDB when attaching SQL databases.
    let mongo_names: BTreeSet<String> = req
        .connections
        .iter()
        .filter(|(_, c)| c.r#type == ConnectionType::Mongodb)
        .map(|(name, _)| name.to_ascii_lowercase())
        .collect();
    if !mongo_names.is_empty() {
        let needs = crate::connection::needed(
            &stmt,
            None,
            &mongo_names,
            &crate::connection::Definitions::default(),
        );
        if let crate::connection::Needs::Only(referenced) = needs
            && let Some((name, _)) = req.connections.iter().find(|(name, c)| {
                c.r#type == ConnectionType::Mongodb
                    && referenced.contains(&name.to_ascii_lowercase())
            })
        {
            return Err(DatabaseError::new(
                DatabaseErrorCode::Refused,
                mongodb_sql_refusal(name),
            ));
        }
    }

    let time_stopped = || Sample {
        files: Vec::new(),
        method: "duckdb".to_string(),
        stopped_by: Some(Limit::Time),
    };
    let env = req.secrets.connection_env_map();
    // Check BigQuery secret-scope clashes across all BigQuery connections in this
    // multi-connection DuckDB session before attaching any of them.
    {
        let bq_only: indexmap::IndexMap<String, Connection> = req
            .connections
            .iter()
            .filter(|(_, c)| c.r#type == ConnectionType::Bigquery)
            .map(|(n, c)| (n.clone(), c.clone()))
            .collect();
        if bq_only.len() > 1 {
            let mut bq_manifest = crate::manifest::Manifest::new_project("arc_database");
            bq_manifest.connections = bq_only;
            let opts = crate::connection::PreludeOptions {
                mode: crate::connection::PreludeMode::Strict,
                force_read_only: true,
                include_install: false,
                statically_linked: std::collections::BTreeSet::new(),
                installed_extensions: None,
            };
            if let Err(e) = crate::connection::connection_prelude_within(
                &bq_manifest,
                req.dir,
                &env,
                &opts,
                crate::connection::PostgresSession::default(),
            ) {
                return Err(DatabaseError::new(
                    DatabaseErrorCode::Refused,
                    e.to_string(),
                ));
            }
        }
    }
    let mut all_secrets = Vec::new();
    let mut has_mssql = false;
    let mut has_databricks = false;
    let mut snowflake_aliases: Vec<String> = Vec::new();
    let no_pins = crate::engine::ExtensionPins::new();
    for (name, connection) in req.connections {
        if connection.r#type == ConnectionType::Mongodb {
            continue;
        }
        if clock.is_cancelled() {
            return Err(cancelled_error());
        }
        if clock.left().is_none() {
            return Ok(time_stopped());
        }
        if let Some(reason) = crate::connection::apple_silicon_refusal(connection.r#type) {
            return Err(DatabaseError::new(DatabaseErrorCode::Refused, reason));
        }
        let kind = match connection.r#type {
            ConnectionType::Postgres => Kind::Postgres,
            ConnectionType::Mysql => Kind::Mysql,
            ConnectionType::Mssql => Kind::Mssql,
            ConnectionType::Sqlite => Kind::Sqlite,
            ConnectionType::Duckdb => Kind::Duckdb,
            ConnectionType::Bigquery => Kind::Bigquery,
            ConnectionType::Databricks => Kind::Databricks,
            ConnectionType::Snowflake => Kind::Snowflake,
            other => {
                return Err(DatabaseError::new(
                    DatabaseErrorCode::Refused,
                    format!("arc cannot browse a {} database", other.canonical_name()),
                ));
            }
        };
        if kind == Kind::Snowflake && !snowflake::has_valid_process_snowflake_driver() {
            return Err(DatabaseError::new(
                DatabaseErrorCode::Failed,
                "Snowflake ADBC driver path is not configured for this process; set \
                 SNOWFLAKE_ADBC_DRIVER_PATH or install the Snowflake driver pack first",
            ));
        }
        if let Some(path) = connection.path.as_deref()
            && connection.r#type.is_local_file(Some(path))
        {
            let file = req.dir.join(path);
            if !file.is_file() {
                return Err(DatabaseError::new(
                    DatabaseErrorCode::Unreachable,
                    format!("no database file at {}", file.display()),
                ));
            }
        }
        let mut prepared = connection.clone();
        answers_until(kind, &prepared, clock.deadline).map_err(|e| map_cancel(&clock, e))?;
        if clock.is_cancelled() {
            return Err(cancelled_error());
        }
        let Some(left_after_probe) = clock.left() else {
            return Ok(time_stopped());
        };
        let remaining_ms = u64::try_from(left_after_probe.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        let connect_secs = remaining_ms.div_ceil(1_000).clamp(1, CONNECT_TIMEOUT);
        if kind == Kind::Postgres {
            prepared
                .options
                .entry("connect_timeout".to_string())
                .or_insert_with(|| connect_secs.to_string());
        }
        let attached_secrets = match crate::inspect::attach_one_read_only(
            &conn,
            name,
            &prepared,
            req.dir,
            &env,
            PostgresSession {
                statement_timeout_ms: Some(remaining_ms),
                application_name: req.application_name,
            },
            &no_pins,
        ) {
            Ok(secrets) => secrets,
            Err(reason) => {
                let err = map_cancel(
                    &clock,
                    DatabaseError::new(
                        classify(&reason),
                        format!("arc could not open connection '{name}': {reason}"),
                    ),
                );
                if err.code == DatabaseErrorCode::TimeLimit {
                    return Ok(time_stopped());
                }
                return Err(err);
            }
        };
        all_secrets.extend(attached_secrets);
        if kind == Kind::Mysql
            && let Err(e) = conn.execute_batch(read_as_held(Kind::Mysql))
        {
            let err = map_cancel(&clock, failed(&e.to_string(), &all_secrets));
            if err.code == DatabaseErrorCode::TimeLimit {
                return Ok(time_stopped());
            }
            return Err(err);
        }
        if kind == Kind::Mssql {
            has_mssql = true;
        }
        has_databricks |= kind == Kind::Databricks;
        if kind == Kind::Snowflake {
            snowflake_aliases.push(name.clone());
        }
    }
    // Enforce the byte cap, inspect Protocol views/macros on a separate local-only
    // connection, and rewrite any referenced BigQuery views/external tables before
    // attaching the Protocol file to `conn`.
    let bq_conns: BTreeMap<String, &Connection> = req
        .connections
        .iter()
        .filter(|(_, c)| c.r#type == ConnectionType::Bigquery)
        .map(|(name, c)| (name.clone(), c))
        .collect();
    let (stmt, view_lookup_note) = match bigquery::prepare_duckdb_bigquery_query(
        &conn,
        &bq_conns,
        &stmt,
        req.protocol,
        &clock,
        req.limits.bytes,
        &all_secrets,
    ) {
        Ok(prepared) => prepared,
        Err(err) if err.code == DatabaseErrorCode::TimeLimit => return Ok(time_stopped()),
        Err(err) => return Err(err),
    };
    let _proto_guard = match req.protocol {
        Some(path) => Some(
            ProtocolAttachGuard::attach(&conn, path, &all_secrets)
                .map_err(|e| map_cancel(&clock, e))?,
        ),
        None => None,
    };

    let into = sample::prepare(req.into)?;
    let path = into.join("query.parquet");
    if path.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
        std::fs::remove_file(&path).map_err(|e| {
            DatabaseError::new(
                DatabaseErrorCode::Failed,
                format!("arc could not replace {}: {e}", path.display()),
            )
        })?;
    }
    let file = literal(sample::path_text(&path)?);
    let rows_limit = req.limits.rows.max(1);
    let select = format!("SELECT * FROM ({stmt}) AS __arc_q LIMIT {rows_limit}");

    if clock.is_cancelled() {
        return Err(cancelled_error());
    }
    let Some(left) = clock.left() else {
        return Ok(Sample {
            files: Vec::new(),
            method: "duckdb".to_string(),
            stopped_by: Some(Limit::Time),
        });
    };
    let mut mssql_timeout_ms = 0u64;
    if has_mssql {
        let secs = u64::try_from(left.as_millis())
            .unwrap_or(u64::MAX)
            .div_ceil(1_000)
            .clamp(1, i32::MAX as u64);
        mssql_timeout_ms = secs.saturating_mul(1_000);
        if let Err(e) = conn.execute_batch(&format!("SET mssql_query_timeout = {secs};")) {
            let err = map_cancel(&clock, failed(&e.to_string(), &all_secrets));
            if err.code == DatabaseErrorCode::TimeLimit {
                return Ok(time_stopped());
            }
            return Err(err);
        }
    }
    for sf_alias in &snowflake_aliases {
        if clock.is_cancelled() {
            return Err(cancelled_error());
        }
        let Some(step_left) = clock.left() else {
            return Ok(time_stopped());
        };
        let secs = u64::try_from(step_left.as_millis())
            .unwrap_or(u64::MAX)
            .div_ceil(1_000)
            .clamp(1, i32::MAX as u64);
        let stmt_sql = format!("ALTER SESSION SET STATEMENT_TIMEOUT_IN_SECONDS = {secs}");
        let secret_name = format!("__arc_conn_{sf_alias}");
        let call = format!(
            "SELECT * FROM snowflake_query({}, {});",
            literal(&stmt_sql),
            literal(&secret_name)
        );
        if let Err(err) =
            run_with_duckdb_guard(&conn, &clock, step_left, |conn| conn.execute_batch(&call))
        {
            match err {
                GuardedErr::Cancelled => return Err(cancelled_error()),
                GuardedErr::DuckDb {
                    timed_out: true, ..
                } => return Ok(time_stopped()),
                GuardedErr::DuckDb {
                    error: e,
                    timed_out: false,
                } => {
                    let err = map_cancel(&clock, failed(&e.to_string(), &all_secrets));
                    if err.code == DatabaseErrorCode::TimeLimit {
                        return Ok(time_stopped());
                    }
                    return Err(err);
                }
            }
        }
    }
    if clock.is_cancelled() {
        return Err(cancelled_error());
    }
    let Some(left) = clock.left() else {
        return Ok(time_stopped());
    };
    let left = if has_databricks {
        let left_ms = u64::try_from(left.as_millis()).unwrap_or(u64::MAX);
        if let Err(e) = conn.execute_batch(&databricks_statement_timeout(left_ms)) {
            return Err(map_cancel(&clock, failed(&e.to_string(), &all_secrets)));
        }
        Attached::patience(Kind::Databricks, left)
    } else {
        left
    };
    let started = Instant::now();
    let written = run_with_duckdb_guard(&conn, &clock, left, |conn| {
        conn.execute_batch(&format!("COPY ({select}) TO {file} (FORMAT parquet)"))?;
        conn.query_row(
            &format!("SELECT count(*) FROM read_parquet({file})"),
            [],
            |r| r.get::<_, i64>(0),
        )
    });

    match written {
        Ok(rows) => Ok(Sample {
            files: vec![SampleFile {
                table: "query".to_string(),
                path,
                rows: u64::try_from(rows).unwrap_or(0),
                parents_of: None,
                columns: Vec::new(),
                references: Vec::new(),
            }],
            method: "duckdb".to_string(),
            stopped_by: None,
        }),
        Err(err) => {
            sample::cleanup_failed_parquet(&path);
            let GuardedErr::DuckDb {
                error: e,
                timed_out,
            } = err
            else {
                return Err(cancelled_error());
            };
            let message = e.to_string();
            let mssql_timeout_closed = has_mssql
                && message
                    .to_ascii_lowercase()
                    .contains("connection closed while waiting")
                && started.elapsed() + Duration::from_millis(250)
                    >= Duration::from_millis(mssql_timeout_ms);
            if timed_out || says_timed_out(&message) || mssql_timeout_closed {
                Ok(Sample {
                    files: Vec::new(),
                    method: "duckdb".to_string(),
                    stopped_by: Some(Limit::Time),
                })
            } else {
                Err(bigquery::attach_view_lookup_note(
                    failed(&message, &all_secrets),
                    view_lookup_note.as_deref(),
                ))
            }
        }
    }
}

/// Ask a PostgreSQL server, over a short-lived second connection, to cancel every active
/// backend belonging to `info.application_name`. Best-effort: errors are ignored because
/// DuckDB's own interrupt handle already unblocks the caller.
pub(super) fn cancel_postgres_backend(info: &PgCancelInfo) {
    let Ok(config) = duckdb::Config::default().with("autoinstall_known_extensions", "false") else {
        return;
    };
    let Ok(conn) = crate::scratch_duckdb::open_in_memory_with_flags(config) else {
        return;
    };
    let mut connection = info.connection.clone();
    connection
        .options
        .insert("connect_timeout".to_string(), "2".to_string());
    if crate::inspect::attach_one_read_only(
        &conn,
        "cancel",
        &connection,
        &info.dir,
        &info.env,
        PostgresSession {
            statement_timeout_ms: Some(3_000),
            application_name: None,
        },
        &crate::engine::ExtensionPins::new(),
    )
    .is_err()
    {
        return;
    }
    let query = format!(
        "SELECT pg_cancel_backend(pid) FROM pg_stat_activity \
         WHERE application_name = {} AND pid <> pg_backend_pid()",
        literal(&info.application_name)
    );
    let call = format!(
        "SELECT * FROM postgres_query('cancel', {})",
        literal(&query)
    );
    let _ = conn.execute_batch(&call);
}

impl Remote for Attached {
    fn tables(&self) -> Result<Vec<TableEntry>, DatabaseError> {
        let clock = self.clock(Limits::default().seconds);
        self.within(&clock)?;
        self.list(&clock)
    }

    fn describe(&self, table: &TableRef) -> Result<TableDescription, DatabaseError> {
        let clock = self.clock(Limits::default().seconds);
        self.within(&clock)?;
        Ok(self.facts(&clock, table)?.description)
    }

    fn sample(
        &self,
        table: &TableRef,
        also: &[TableRef],
        into: &Path,
        limits: &Limits,
    ) -> Result<Sample, DatabaseError> {
        self.sample_into(table, also, into, limits)
    }

    fn query(&self, sql: &str, into: &Path, limits: &Limits) -> Result<Sample, DatabaseError> {
        let clock = self.clock(limits.seconds);
        let validated = self
            .validate_database_select(sql)
            .map_err(|e| map_cancel(&clock, e))?;
        let into = sample::prepare(into)?;
        let path = into.join("query.parquet");
        let rows_limit = limits.rows.max(1);
        // On a line of its own, so that a comment Databricks reads to the end of the query's
        // last line does not take the bracket with it.
        let wrapped = match self.kind {
            Kind::Databricks => {
                format!("SELECT * FROM (\n{validated}\n) AS __arc_q LIMIT {rows_limit}")
            }
            _ => format!("SELECT * FROM ({validated}) AS __arc_q LIMIT {rows_limit}"),
        };
        let result = match self.kind {
            Kind::Sqlite | Kind::Duckdb => {
                let _guard =
                    UseDatabaseGuard::enter(&self.conn, &self.alias, &self.secrets.borrow())
                        .map_err(|e| map_cancel(&clock, e))?;
                self.copy(&clock, &wrapped, &path)
            }
            Kind::Postgres | Kind::Mysql | Kind::Databricks | Kind::Snowflake => self
                .within(&clock)
                .and_then(|()| self.copy_remote(&clock, &wrapped, &path))
                .map_err(clarify_duplicate_column),
            Kind::Mssql => self
                .within(&clock)
                .and_then(|()| {
                    self.copy(
                        &clock,
                        &format!(
                            "SELECT * FROM {} LIMIT {rows_limit}",
                            self.remote_call(&validated)
                        ),
                        &path,
                    )
                })
                .map_err(clarify_duplicate_column),
            Kind::Bigquery => {
                let mut bytes_used = 0u64;
                self.bq_copy_budgeted(&clock, &wrapped, &path, limits.bytes, &mut bytes_used)
                    .map_err(clarify_duplicate_column)
            }
        };
        match result {
            Ok(rows) => Ok(Sample {
                files: vec![SampleFile {
                    table: "query".to_string(),
                    path,
                    rows,
                    parents_of: None,
                    columns: Vec::new(),
                    references: Vec::new(),
                }],
                method: "query".to_string(),
                stopped_by: None,
            }),
            Err(e) if e.code == DatabaseErrorCode::TimeLimit => Ok(Sample {
                files: Vec::new(),
                method: "query".to_string(),
                stopped_by: Some(Limit::Time),
            }),
            Err(e) => Err(e),
        }
    }

    fn estimate(&self, sql: &str) -> Result<Option<u64>, DatabaseError> {
        let clock = self.clock(Limits::default().seconds);
        let validated = self
            .validate_database_select(sql)
            .map_err(|e| map_cancel(&clock, e))?;
        match self.kind {
            Kind::Bigquery => self.bq_dry_run(&clock, &validated).map(Some),
            _ => Ok(None),
        }
    }
}

pub(super) fn cancelled_error() -> DatabaseError {
    DatabaseError::new(DatabaseErrorCode::Cancelled, "the request was cancelled")
}

/// If `clock` was cancelled when a DuckDB setup or attach statement failed (for instance
/// with `"INTERRUPT Error: Interrupted!"`), report `cancelled` rather than `time_limit`
/// or `refused`.
fn map_cancel(clock: &Clock, err: DatabaseError) -> DatabaseError {
    if clock.is_cancelled() {
        cancelled_error()
    } else {
        err
    }
}

/// Give a clearer hint when a passthrough query returned two columns with the same name.
fn clarify_duplicate_column(mut error: DatabaseError) -> DatabaseError {
    let lower = error.message.to_lowercase();
    if lower.contains("duplicate column name") || lower.contains("column reference is ambiguous") {
        error.message = format!(
            "{}; give duplicate columns distinct names with AS",
            error.message
        );
    }
    error
}

fn time_limit() -> DatabaseError {
    DatabaseError::new(
        DatabaseErrorCode::TimeLimit,
        "the database did not answer within the time limit",
    )
}

/// `message` scrubbed of `secrets` and classified by what it says.
fn failed(message: &str, secrets: &[String]) -> DatabaseError {
    DatabaseError::new(
        classify(message),
        crate::engine::scrub_secrets(message.trim(), secrets),
    )
}

/// Whether a database's message says it stopped a statement for running too long:
/// PostgreSQL's `statement_timeout`, MySQL's `MAX_EXECUTION_TIME`, or DuckDB interrupted.
fn says_timed_out(message: &str) -> bool {
    let lower = message.to_lowercase();
    [
        "statement timeout",
        "statement or warehouse timeout",
        "000630 (57014)",
        "maximum statement execution time exceeded",
        "mssql query timed out",
        "interrupted!",
        "deadline exceeded",
        "bigquery query timed out",
        "databricks statement timed out",
    ]
    .iter()
    .any(|sign| lower.contains(sign))
}

/// The code for a failure, from the words DuckDB, libpq and MySQL's client use.
fn classify(message: &str) -> DatabaseErrorCode {
    let lower = message.to_lowercase();
    let says = |signs: &[&str]| signs.iter().any(|sign| lower.contains(sign));
    if says_timed_out(message) {
        DatabaseErrorCode::TimeLimit
    } else if (says(&["pinned "]) && says(&["hashes to "]))
        || says(&[
            "not on the vetted list",
            "needs checking against its pin",
            "compare it with its pin",
            "compare with its pin",
        ])
    {
        DatabaseErrorCode::Refused
    } else if says(&[
        "unknown database",
        "cannot open database",
        "not found: dataset",
        "not found: table",
        "[table_or_view_not_found]",
        "[schema_not_found]",
    ]) || (says(&["database \""]) && says(&["does not exist"]))
        || (says(&["databricks catalog \""]) && says(&["was not found"]))
    {
        // The server answered, and holds no such database: DuckDB still opens its
        // message with "unable to connect", and SQL Server's error 4063 opens with
        // "Authentication failed".
        DatabaseErrorCode::NotFound
    } else if says(&[
        "no pg_hba.conf entry",
        "role \"",
        "password authentication failed",
        "authentication failed",
        "login failed for user",
        "bigquery authentication failed",
        "invalid_grant",
        "unauthenticated",
        "invalid access token",
        "invalid oauth access token",
        "oauth access token expired",
        "authentication token has expired",
        "incorrect username or password",
        "jwt token is invalid",
        "390303",
        "390318",
        "390114",
        "390100",
        "390144",
        "databricks error http: token request failed",
        "no password supplied",
        "access denied for user",
        "which is set in neither",
    ]) {
        DatabaseErrorCode::SignIn
    } else if says(&["unsupported startup parameter", "invalid object name"]) {
        // A connection pooler that refused a startup parameter, or a server SQL error
        // naming an unknown object, means the server answered cleanly.
        DatabaseErrorCode::Failed
    } else if says(&[
        "connection refused",
        "could not connect",
        "can't connect",
        "unable to connect",
        "failed to connect",
        "could not translate host name",
        "unknown mysql server host",
        "unknown server host",
        "timeout expired",
        "timed out",
        "no route to host",
        "network is unreachable",
        "server closed the connection",
        "connection closed while waiting",
        "lost connection",
        "connection reset",
        "terminating connection",
        "no connection to the server",
        "connection pointer is null",
        "mysql server has gone away",
        "eof detected",
        "broken pipe",
        "ssl connection has been closed",
        "databricks transport error",
    ]) {
        DatabaseErrorCode::Unreachable
    } else {
        DatabaseErrorCode::Failed
    }
}

/// A DuckDB string literal: the one escape is a doubled `'`.
pub(super) fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// A quoted identifier, as DuckDB, PostgreSQL and SQLite all read one: `"` doubled.
pub(super) fn ident(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_is_classified_by_what_the_database_said() {
        for (message, code) in [
            (
                "IO Error: Unable to connect to Postgres at \"\": connection to server at \
                 \"127.0.0.1\", port 1 failed: Connection refused",
                DatabaseErrorCode::Unreachable,
            ),
            (
                "connection to server failed: FATAL:  password authentication failed for \
                 user \"arc\"",
                DatabaseErrorCode::SignIn,
            ),
            (
                "Failed to connect to MySQL: Access denied for user 'arc'@'%' (using \
                 password: YES)",
                DatabaseErrorCode::SignIn,
            ),
            (
                "credentials.password names PW, which is set in neither dotenv: nor the \
                 environment",
                DatabaseErrorCode::SignIn,
            ),
            (
                "ERROR:  canceling statement due to statement timeout",
                DatabaseErrorCode::TimeLimit,
            ),
            (
                "Query execution was interrupted, maximum statement execution time exceeded",
                DatabaseErrorCode::TimeLimit,
            ),
            (
                "INTERRUPT Error: Interrupted!",
                DatabaseErrorCode::TimeLimit,
            ),
            (
                "could not translate host name \"nowhere\" to address",
                DatabaseErrorCode::Unreachable,
            ),
            ("Binder Error: no such column", DatabaseErrorCode::Failed),
            (
                "IO Error: Unable to connect to Postgres at \"\": connection to server at \
                 \"db\", port 5432 failed: FATAL:  database \"shpo\" does not exist",
                DatabaseErrorCode::NotFound,
            ),
            (
                "Failed to connect to MySQL database: Unknown database 'shpo'",
                DatabaseErrorCode::NotFound,
            ),
            (
                "Unable to connect to Postgres: FATAL:  role \"nobody\" does not exist",
                DatabaseErrorCode::SignIn,
            ),
            // A pooler that answered is not a server that did not.
            (
                "Unable to connect to Postgres: ERROR:  unsupported startup parameter \
                 in options: statement_timeout",
                DatabaseErrorCode::Failed,
            ),
            (
                "Unable to connect to Postgres: FATAL:  no pg_hba.conf entry for host \
                 \"10.0.0.9\", user \"arc\", database \"shop\", no encryption",
                DatabaseErrorCode::SignIn,
            ),
            (
                "Invalid Input Error: MSSQL connection validation failed: Login to \
                 127.0.0.1:14333 failed with server error 4063 (state 1): Authentication \
                 failed (error 4063, state 1): Cannot open database \"no_such_db\" that \
                 was requested by the login.",
                DatabaseErrorCode::NotFound,
            ),
            (
                "Invalid Input Error: MSSQL connection validation failed: Authentication \
                 failed for user 'arc' (server error 18456, state 1): Login failed for user 'arc'.",
                DatabaseErrorCode::SignIn,
            ),
            (
                "Invalid object name 'Query Timeout'.",
                DatabaseErrorCode::Failed,
            ),
            (
                "Invalid object name 'Query timed out'.",
                DatabaseErrorCode::Failed,
            ),
            (
                "IO Error: Databricks statement timed out after 1 ms and was canceled",
                DatabaseErrorCode::TimeLimit,
            ),
            (
                "IO Error: Databricks error HTTP: Invalid access token. [ReqId: 0] (HTTP 403)",
                DatabaseErrorCode::SignIn,
            ),
            (
                "IO Error: Databricks error HTTP: token request failed (HTTP 401)",
                DatabaseErrorCode::SignIn,
            ),
            (
                "IO Error: Databricks transport error during submit: Could not resolve hostname",
                DatabaseErrorCode::Unreachable,
            ),
            (
                "Binder Error: Databricks catalog \"sales\" was not found",
                DatabaseErrorCode::NotFound,
            ),
            (
                "IO Error: the file orders.csv was not found",
                DatabaseErrorCode::Failed,
            ),
            (
                "Binder Error: Databricks catalog \"sales\" is not one arc can read",
                DatabaseErrorCode::Failed,
            ),
            (
                "IO Error: Databricks error BAD_REQUEST: [TABLE_OR_VIEW_NOT_FOUND] The table or \
                 view `x` cannot be found. (HTTP 200)",
                DatabaseErrorCode::NotFound,
            ),
            (
                "IO Error: MSSQL query timed out after 2 seconds",
                DatabaseErrorCode::TimeLimit,
            ),
            (
                "mssql on DuckDB v2.0.1, osx_arm64: pinned 0000, and the installed file \
                 /tmp/mssql.duckdb_extension hashes to abcd",
                DatabaseErrorCode::Refused,
            ),
        ] {
            assert_eq!(classify(message), code, "{message}");
        }
    }

    #[test]
    fn only_mysql_is_told_to_keep_small_numbers_as_numbers() {
        let settings = read_as_held(Kind::Mysql);
        assert!(settings.contains("mysql_tinyint1_as_boolean = false"));
        assert!(settings.contains("mysql_bit1_as_boolean = false"));
        for kind in [Kind::Postgres, Kind::Sqlite, Kind::Duckdb] {
            assert_eq!(read_as_held(kind), "");
        }
    }

    #[test]
    fn the_port_tried_is_the_one_the_client_will_use() {
        assert_eq!(ambient_port(Kind::Postgres), Some("PGPORT"));
        assert_eq!(ambient_port(Kind::Mysql), Some("MYSQL_TCP_PORT"));
        assert_eq!(ambient_port(Kind::Mssql), None);
        // The connection's own port wins over the environment's.
        assert_eq!(
            port_tried(Kind::Postgres, Some(6000), Some("5433")),
            Some(6000)
        );
        assert_eq!(port_tried(Kind::Postgres, None, Some("5433")), Some(5433));
        assert_eq!(port_tried(Kind::Mysql, None, Some(" 3307 ")), Some(3307));
        assert_eq!(port_tried(Kind::Postgres, None, None), Some(5432));
        assert_eq!(port_tried(Kind::Mysql, None, None), Some(3306));
        assert_eq!(port_tried(Kind::Mssql, None, None), Some(1433));
        // What is no port is left to the client to report.
        assert_eq!(port_tried(Kind::Postgres, None, Some("five")), None);
        assert_eq!(port_tried(Kind::Postgres, None, Some("")), None);
    }

    #[test]
    fn remaining_attach_budget_deducts_probe_time_and_refuses_expired_limit() {
        assert_eq!(
            remaining_attach_budget(5, Duration::from_secs(4)),
            Ok(Duration::from_secs(1))
        );
        let expired = remaining_attach_budget(5, Duration::from_secs(5)).unwrap_err();
        assert_eq!(expired.code, DatabaseErrorCode::TimeLimit);
        assert_eq!(
            remaining_attach_budget(0, Duration::from_millis(5)),
            Ok(Duration::ZERO)
        );
    }

    #[test]
    fn open_attached_refuses_when_probe_exhausts_the_time_limit() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("app.duckdb");
        duckdb::Connection::open(&file).unwrap();
        let conn: Connection =
            serde_json::from_str(r#"{"type": "duckdb", "path": "app.duckdb"}"#).unwrap();
        let err = open_attached_with_probe(
            "db",
            &conn,
            HashMap::new(),
            dir.path(),
            1,
            None,
            crate::engine::ExtensionPins::new(),
            false,
            |_, _, _| {
                std::thread::sleep(Duration::from_millis(1_050));
                Ok(())
            },
        )
        .err()
        .expect("exhausted probe budget must return TimeLimit");
        assert_eq!(err.code, DatabaseErrorCode::TimeLimit);

        // When time remains after the probe, open keeps the remaining budget for both
        // the server statement timeout and the first request's deadline.
        let before = Instant::now();
        let attached = open_attached_with_probe(
            "db",
            &conn,
            HashMap::new(),
            dir.path(),
            10,
            None,
            crate::engine::ExtensionPins::new(),
            false,
            |_, _, _| {
                std::thread::sleep(Duration::from_millis(120));
                Ok(())
            },
        )
        .expect("open with remaining budget must succeed");
        let timeout_ms = attached.statement_timeout_ms.get();
        assert!(
            (2_000..=9_950).contains(&timeout_ms),
            "expected remaining statement timeout between 2000ms and 9950ms, got {timeout_ms}ms"
        );
        let deadline = attached
            .first_deadline
            .get()
            .expect("first_deadline must be set on open");
        assert!(
            deadline > before + Duration::from_secs(2),
            "first_deadline must carry the remaining time budget"
        );

        // Zero-second requests still clamp the server statement timeout to at least 1ms.
        let unbounded = open_attached_with_probe(
            "db",
            &conn,
            HashMap::new(),
            dir.path(),
            0,
            None,
            crate::engine::ExtensionPins::new(),
            false,
            |_, _, _| Ok(()),
        )
        .expect("zero-second open must succeed");
        assert_eq!(unbounded.statement_timeout_ms.get(), 1);
    }

    #[test]
    fn an_address_is_tried_only_where_there_is_one_host_to_try() {
        let connection = |json: String| -> Connection { serde_json::from_str(&json).unwrap() };
        let limit = 5;
        // A port something listens on answers.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open = listener.local_addr().unwrap().port();
        let at = |port: u16| {
            connection(format!(
                r#"{{"type": "postgres", "host": "127.0.0.1", "port": {port}}}"#
            ))
        };
        assert_eq!(answers(Kind::Postgres, &at(open), limit), Ok(()));
        assert_eq!(answers(Kind::Postgres, &at(open), 0), Ok(()));
        // One nothing listens on does not, and the error says where.
        drop(listener);
        let error = answers(Kind::Mysql, &at(open), limit).unwrap_err();
        assert_eq!(error.code, DatabaseErrorCode::Unreachable);
        assert!(
            error.message.contains(&format!("127.0.0.1:{open}: "))
                && !error.message.ends_with(": "),
            "{}",
            error.message
        );
        // A MySQL server speaks first, so one that accepts and says nothing is not one,
        // and a PostgreSQL server, which waits to be spoken to, is not asked to.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let quiet = silent.local_addr().unwrap().port();
        assert_eq!(answers(Kind::Postgres, &at(quiet), 1), Ok(()));
        let started = Instant::now();
        let error = answers(Kind::Mysql, &at(quiet), 1).unwrap_err();
        assert_eq!(error.code, DatabaseErrorCode::Unreachable);
        assert!(error.message.contains("no greeting"), "{}", error.message);
        assert!(started.elapsed() < Duration::from_secs(4));
        let speaking = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let spoken = speaking.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            use std::io::Write;
            let (mut stream, _) = speaking.accept().unwrap();
            stream.write_all(b"\x0a").unwrap();
            // Held open until the other end has read and gone.
            let _ = std::io::Read::read(&mut stream, &mut [0u8; 1]);
        });
        assert_eq!(answers(Kind::Mysql, &at(spoken), limit), Ok(()));
        server.join().unwrap();
        // One that hangs up without a word is no MySQL server either.
        let closing = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = closing.local_addr().unwrap().port();
        let server = std::thread::spawn(move || drop(closing.accept().unwrap()));
        let error = answers(Kind::Mysql, &at(closed), limit).unwrap_err();
        assert!(error.message.contains("no greeting"), "{}", error.message);
        server.join().unwrap();
        // A name that cannot be found is unreachable too.
        let nowhere =
            connection(r#"{"type": "mysql", "host": "no-such-host.invalid"}"#.to_string());
        let error = answers(Kind::Mysql, &nowhere, limit).unwrap_err();
        assert_eq!(error.code, DatabaseErrorCode::Unreachable);
        // The error says why, after where.
        assert!(
            error.message.contains("no-such-host.invalid:3306: ") && !error.message.ends_with(": "),
            "{}",
            error.message
        );
        // A file, a socket file, a list of hosts and a SQL Server named instance without
        // an explicit port are left to what opens them: each of these would fail if tried
        // as one TCP host.
        for (kind, json) in [
            (
                Kind::Postgres,
                r#"{"type": "sqlite", "path": "a.db"}"#.to_string(),
            ),
            (
                Kind::Postgres,
                r#"{"type": "postgres", "host": "/no/such/socket/dir"}"#.to_string(),
            ),
            (
                Kind::Postgres,
                format!(r#"{{"type": "postgres", "host": "127.0.0.1,127.0.0.1", "port": {open}}}"#),
            ),
            (
                Kind::Mssql,
                r#"{"type": "mssql", "host": "dbserver\\SQLEXPRESS", "database": "app"}"#
                    .to_string(),
            ),
        ] {
            assert_eq!(
                answers(kind, &connection(json.clone()), limit),
                Ok(()),
                "{json}"
            );
        }
        // MySQL's client reaches `localhost` through a socket file, so a port nothing
        // listens on says nothing there. PostgreSQL's client does use the port.
        let shut = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let local = |kind: &str| {
            connection(format!(
                r#"{{"type": "{kind}", "host": "localhost", "port": {shut}}}"#
            ))
        };
        assert_eq!(answers(Kind::Mysql, &local("mysql"), limit), Ok(()));
        let error = answers(Kind::Postgres, &local("postgres"), limit).unwrap_err();
        assert_eq!(error.code, DatabaseErrorCode::Unreachable);
    }

    #[test]
    fn a_failure_never_carries_a_credential() {
        let error = failed(
            "could not connect with password 'p@ss/w:rd#1''' to the server",
            &["p@ss/w:rd#1'".to_string()],
        );
        assert!(!error.message.contains("p@ss"), "{}", error.message);
        assert_eq!(error.code, DatabaseErrorCode::Unreachable);
    }

    #[test]
    fn a_kind_arc_has_no_way_into_is_refused_by_name() {
        let connection: Connection =
            serde_json::from_str(r#"{"type": "athena", "database": "analytics"}"#).unwrap();
        let secrets = SecretResolver::new(None, HashMap::new());
        let error = open("db", &connection, &secrets, Path::new("."), 10)
            .err()
            .expect("refused");
        assert_eq!(error.code, DatabaseErrorCode::Refused);
        assert_eq!(error.message, "arc cannot browse a athena database");
    }

    #[test]
    fn a_file_that_is_not_there_is_unreachable_and_is_not_made() {
        let dir = tempfile::tempdir().unwrap();
        let connection: Connection =
            serde_json::from_str(r#"{"type": "sqlite", "path": "absent.db"}"#).unwrap();
        let secrets = SecretResolver::new(None, HashMap::new());
        let error = open("db", &connection, &secrets, dir.path(), 10)
            .err()
            .expect("unreachable");
        assert_eq!(error.code, DatabaseErrorCode::Unreachable);
        assert!(error.message.contains("absent.db"), "{}", error.message);
        assert!(!dir.path().join("absent.db").exists());
    }

    #[test]
    fn a_connection_that_breaks_the_manifests_rules_is_refused() {
        let connection: Connection = serde_json::from_str(
            r#"{"type": "postgres", "host": "user:hunter2secret@db.internal"}"#,
        )
        .unwrap();
        let secrets = SecretResolver::new(None, HashMap::new());
        let error = open("db", &connection, &secrets, Path::new("."), 10)
            .err()
            .expect("refused");
        assert_eq!(error.code, DatabaseErrorCode::Refused);
        assert!(
            !error.message.contains("hunter2secret"),
            "{}",
            error.message
        );
    }

    #[test]
    fn query_duckdb_many_checks_missing_files_and_silent_mysql_within_limit() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = SecretResolver::new(None, HashMap::new());
        let out_dir = dir.path().join("out");

        // A missing local file is reported unreachable without creating it.
        let mut conns = BTreeMap::new();
        conns.insert(
            "gone".to_string(),
            serde_json::from_str::<Connection>(r#"{"type": "sqlite", "path": "removed.db"}"#)
                .unwrap(),
        );
        let err = query_duckdb_many(
            MultiDuckDbQuery {
                connections: &conns,
                secrets: &secrets,
                dir: dir.path(),
                protocol: None,
                sql: "SELECT 1",
                into: &out_dir,
                limits: &Limits::default(),
                cancel: None,
                application_name: None,
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.code, DatabaseErrorCode::Unreachable);
        assert!(!dir.path().join("removed.db").exists());

        // A MySQL port that accepts and sends no greeting fails within the request's limit.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let mut mysql_conns = BTreeMap::new();
        mysql_conns.insert(
            "my".to_string(),
            serde_json::from_str::<Connection>(&format!(
                r#"{{"type": "mysql", "host": "127.0.0.1", "port": {port}}}"#
            ))
            .unwrap(),
        );
        let started = Instant::now();
        let err = query_duckdb_many(
            MultiDuckDbQuery {
                connections: &mysql_conns,
                secrets: &secrets,
                dir: dir.path(),
                protocol: None,
                sql: "SELECT 1",
                into: &out_dir,
                limits: &Limits {
                    rows: 10,
                    seconds: 1,
                    bytes: 1_000,
                },
                cancel: None,
                application_name: None,
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.code, DatabaseErrorCode::Unreachable);
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn map_cancel_maps_errors_to_cancelled_only_when_cancelled() {
        let flag = Arc::new(AtomicBool::new(false));
        let clock = Clock::with_cancel(10, Some(Arc::clone(&flag)));
        assert_eq!(
            map_cancel(&clock, time_limit()).code,
            DatabaseErrorCode::TimeLimit
        );
        let refused = DatabaseError::new(DatabaseErrorCode::Refused, "bad sql");
        assert_eq!(
            map_cancel(&clock, refused.clone()).code,
            DatabaseErrorCode::Refused
        );

        flag.store(true, Ordering::SeqCst);
        assert_eq!(
            map_cancel(&clock, time_limit()).code,
            DatabaseErrorCode::Cancelled
        );
        assert_eq!(
            map_cancel(&clock, refused).code,
            DatabaseErrorCode::Cancelled
        );
    }

    #[test]
    fn classify_maps_snowflake_auth_and_timeout_errors_cleanly() {
        for msg in [
            "IO Error: [snowflake] 390303 (08004): Invalid OAuth access token",
            "IO Error: [snowflake] 390318 (08004): OAuth access token expired",
            "IO Error: [snowflake] 390114 (08001): Authentication token has expired",
            "IO Error: [snowflake] 390100 (08004): Incorrect username or password was specified.",
            "IO Error: [snowflake] 390144 (08004): JWT token is invalid.",
        ] {
            assert_eq!(classify(msg), DatabaseErrorCode::SignIn, "{msg}");
        }
        assert_eq!(
            classify(
                "IO Error: [snowflake] 000630 (57014): Statement reached its statement or warehouse timeout of 3 second(s) and was canceled."
            ),
            DatabaseErrorCode::TimeLimit
        );
        assert_eq!(
            classify("IO Error: SQL compilation error: syntax error line 1 at position 7"),
            DatabaseErrorCode::Failed
        );
    }

    #[test]
    fn run_with_duckdb_guard_reinterrupts_when_cancel_precedes_statement_start() {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let flag = Arc::new(AtomicBool::new(true));
        let clock = Clock::with_cancel(30, Some(Arc::clone(&flag)));

        // Reproduce the exact race window: `cancel` set the flag and sent its single
        // `interrupt()` right before DuckDB entered statement execution, which clears
        // DuckDB's connection interrupt flag on statement start.
        conn.interrupt_handle().interrupt();

        let started = Instant::now();
        let outcome = run_with_duckdb_guard(&conn, &clock, Duration::from_secs(30), |c| {
            c.execute_batch("SELECT sum(i) FROM range(100000000000) t(i)")
        });
        let elapsed = started.elapsed();
        assert!(
            matches!(outcome, Err(GuardedErr::Cancelled)),
            "expected Cancelled outcome"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "re-interrupt took too long: {elapsed:?}"
        );

        // Once the watcher is joined, the next statement on the same connection succeeds.
        let next: i64 = conn.query_row("SELECT 42", [], |r| r.get(0)).unwrap();
        assert_eq!(next, 42);
    }

    #[test]
    fn run_with_duckdb_guard_stops_when_cancel_arrives_mid_query() {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        let clock = Clock::with_cancel(30, Some(Arc::clone(&flag)));

        // Flip only the cancellation flag (without calling `interrupt()` directly) so
        // only the watcher polling `INTERRUPT_POLL` can stop the running query.
        let trigger = Arc::clone(&flag);
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            trigger.store(true, Ordering::SeqCst);
        });

        let started = Instant::now();
        let outcome = run_with_duckdb_guard(&conn, &clock, Duration::from_secs(30), |c| {
            c.execute_batch("SELECT sum(i) FROM range(100000000000) t(i)")
        });
        let elapsed = started.elapsed();
        canceller.join().unwrap();
        assert!(
            matches!(outcome, Err(GuardedErr::Cancelled)),
            "expected Cancelled outcome"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "mid-query cancel poll took too long: {elapsed:?}"
        );
    }

    #[test]
    fn run_with_duckdb_guard_reports_cancelled_when_work_finishes_after_cancel() {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        let clock = Clock::with_cancel(30, Some(Arc::clone(&flag)));

        let outcome = run_with_duckdb_guard(&conn, &clock, Duration::from_secs(30), |_| {
            flag.store(true, Ordering::SeqCst);
            Ok(7_i64)
        });
        assert!(
            matches!(outcome, Err(GuardedErr::Cancelled)),
            "expected Cancelled when flag flipped before work returned"
        );
    }

    #[test]
    fn run_with_duckdb_guard_reinterrupts_when_timeout_precedes_statement_start() {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let clock = Clock::with_cancel(30, None);

        let started = Instant::now();
        let outcome = run_with_duckdb_guard(&conn, &clock, Duration::ZERO, |c| {
            c.execute_batch("SELECT sum(i) FROM range(100000000000) t(i)")
        });
        let elapsed = started.elapsed();
        match outcome {
            Err(GuardedErr::DuckDb { timed_out, .. }) => {
                assert!(timed_out, "expected timed_out == true");
                assert!(
                    elapsed < Duration::from_secs(2),
                    "timeout re-interrupt took too long: {elapsed:?}"
                );
            }
            _ => panic!("expected timed-out Err outcome"),
        }

        let next: i64 = conn.query_row("SELECT 42", [], |r| r.get(0)).unwrap();
        assert_eq!(next, 42);
    }

    #[test]
    fn guarded_and_query_duckdb_many_classify_server_timeout_errors_and_failures() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("shop.duckdb");
        crate::scratch_duckdb::open(&db)
            .unwrap()
            .execute_batch("CREATE TABLE t(id INT);")
            .unwrap();
        let conn_cfg: Connection =
            serde_json::from_str(r#"{"type": "duckdb", "path": "shop.duckdb"}"#).unwrap();
        let secrets = SecretResolver::new(None, std::collections::HashMap::new());
        let attached = open_attached("shop", &conn_cfg, &secrets, dir.path(), 10, None).unwrap();
        let clock = Clock::with_cancel(10, None);

        let timeout_err = attached
            .guarded(&clock, |c| {
                c.execute_batch("SELECT error('canceling statement due to statement timeout')")
            })
            .unwrap_err();
        assert_eq!(timeout_err.code, DatabaseErrorCode::TimeLimit);
        assert_eq!(
            timeout_err.message,
            "the database did not answer within the time limit"
        );

        let plain_err = attached
            .guarded(&clock, |c| c.execute_batch("SELECT error('boom')"))
            .unwrap_err();
        assert_eq!(plain_err.code, DatabaseErrorCode::Failed);

        let conns = BTreeMap::from([("shop".to_string(), conn_cfg)]);
        let limits = Limits {
            rows: 10,
            seconds: 10,
            bytes: 1_000,
        };
        let out_timeout = dir.path().join("out_timeout");
        let stopped = query_duckdb_many(
            MultiDuckDbQuery {
                connections: &conns,
                secrets: &secrets,
                dir: dir.path(),
                protocol: None,
                sql: "SELECT error('canceling statement due to statement timeout')",
                into: &out_timeout,
                limits: &limits,
                cancel: None,
                application_name: None,
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(stopped.stopped_by, Some(Limit::Time));

        let out_fail = dir.path().join("out_fail");
        let failed = query_duckdb_many(
            MultiDuckDbQuery {
                connections: &conns,
                secrets: &secrets,
                dir: dir.path(),
                protocol: None,
                sql: "SELECT error('boom')",
                into: &out_fail,
                limits: &limits,
                cancel: None,
                application_name: None,
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!(failed.code, DatabaseErrorCode::Failed);
    }

    #[cfg(feature = "http-fetch")]
    fn spawn_mock_oauth_server(
        responses: Vec<(u16, &'static str)>,
    ) -> (
        String,
        Arc<std::sync::atomic::AtomicUsize>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::sync::atomic::AtomicUsize;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let handle = std::thread::spawn(move || {
            for (status, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                hits_clone.fetch_add(1, Ordering::SeqCst);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    let n = reader.read_line(&mut line).unwrap_or(0);
                    if n == 0 || line == "\r\n" || line == "\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut sink = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut sink);
                }
                let reason = if status == 200 { "OK" } else { "Bad Request" };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), hits, handle)
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn snowflake_open_defers_oauth_past_extension_pin_or_offline_refusal() {
        if crate::connection::apple_silicon_refusal(ConnectionType::Snowflake).is_some() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let conn_cfg: Connection = serde_json::from_str(
            r#"{
                "type": "snowflake",
                "host": "acme-test",
                "database": "ANALYTICS",
                "credentials": { "refresh_token": "SF_OPEN_PIN_RT" }
            }"#,
        )
        .unwrap();
        let env = HashMap::from([(
            "SF_OPEN_PIN_RT".to_string(),
            "rt_open_must_not_exchange".to_string(),
        )]);
        let probe_conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let duckdb_version: String = probe_conn
            .query_row("PRAGMA version", [], |r| r.get(0))
            .unwrap();
        let duckdb_platform: String = probe_conn
            .query_row("PRAGMA platform", [], |r| r.get(0))
            .unwrap();
        let mut pins = crate::engine::ExtensionPins::new();
        pins.entry("snowflake".to_string())
            .or_default()
            .entry(duckdb_version)
            .or_default()
            .insert(duckdb_platform, "0".repeat(64));
        let (base, hits, _srv) = spawn_mock_oauth_server(vec![(
            200,
            r#"{"access_token":"at_unused","refresh_token":"rt_unused","expires_in":600}"#,
        )]);
        let mut rotated_out = None;
        let Err(err) = open_attached_inner(
            "warehouse",
            &conn_cfg,
            env,
            dir.path(),
            10,
            None,
            pins,
            true,
            OpenTargetOptions {
                rotated_secret_out: Some(&mut rotated_out),
                snowflake_oauth_base: Some(&base),
                assume_snowflake_driver_ready: true,
                ..Default::default()
            },
            |_, _, _| Ok(()),
        ) else {
            panic!("mismatched pin or offline missing extension must fail before OAuth");
        };
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "OAuth token endpoint must not be contacted when extension pin/offline check fails: {err:?}"
        );
        assert!(rotated_out.is_none());
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn snowflake_open_reports_rotated_secret_even_when_attach_fails() {
        if crate::connection::apple_silicon_refusal(ConnectionType::Snowflake).is_some() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let conn_cfg: Connection = serde_json::from_str(
            r#"{
                "type": "snowflake",
                "host": "acme-no-such-host-12345",
                "database": "ANALYTICS",
                "credentials": { "refresh_token": "SF_OPEN_ROT_FAIL_RT" }
            }"#,
        )
        .unwrap();
        let env = HashMap::from([(
            "SF_OPEN_ROT_FAIL_RT".to_string(),
            "rt_open_before_attach_fail_111".to_string(),
        )]);
        let (base, hits, srv) = spawn_mock_oauth_server(vec![(
            200,
            r#"{"access_token":"at_attach_fail_222","refresh_token":"rt_attach_fail_333","expires_in":600}"#,
        )]);
        let mut rotated_out = None;
        let Err(err) = open_attached_inner(
            "warehouse",
            &conn_cfg,
            env,
            dir.path(),
            10,
            None,
            crate::engine::ExtensionPins::new(),
            true,
            OpenTargetOptions {
                rotated_secret_out: Some(&mut rotated_out),
                snowflake_oauth_base: Some(&base),
                assume_snowflake_driver_ready: true,
                skip_extension_install: true,
                ..Default::default()
            },
            |_, _, _| Ok(()),
        ) else {
            panic!("attach to non-existent Snowflake host must fail");
        };
        srv.join().unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(rotated_out.as_deref(), Some("SF_OPEN_ROT_FAIL_RT"));
        assert!(!err.message.contains("rt_open_before_attach_fail_111"));
        assert!(!err.message.contains("at_attach_fail_222"));
        assert!(!err.message.contains("rt_attach_fail_333"));

        #[cfg(feature = "mcp")]
        {
            let formatted =
                crate::mcp::format_database_browse_error("warehouse", &err, rotated_out.as_deref());
            assert!(formatted.contains("SF_OPEN_ROT_FAIL_RT"), "{formatted}");
            assert!(
                formatted.contains("sign in to 'warehouse' again"),
                "{formatted}"
            );
            assert!(!formatted.contains("at_attach_fail_222"), "{formatted}");
            assert!(!formatted.contains("rt_attach_fail_333"), "{formatted}");
        }
    }

    #[test]
    fn post_install_extension_pin_mismatch_refuses_before_oauth_can_run() {
        let mut check_calls = 0usize;
        let mut install_calls = 0usize;
        let err = check_and_install_extensions_with(
            || {
                check_calls += 1;
                if check_calls == 1 {
                    // First pass: extension absent on disk, so pin check skips it.
                    Ok(())
                } else {
                    // Second pass after install: newly installed extension mismatches pin.
                    Err("snowflake does not match its pin".to_string())
                }
            },
            || {
                install_calls += 1;
                Ok(())
            },
        )
        .expect_err("post-install pin mismatch must refuse");
        assert_eq!(check_calls, 2);
        assert_eq!(install_calls, 1);
        assert!(err.message.contains("snowflake does not match its pin"));

        // Pre-install mismatch refuses immediately without calling install.
        let mut pre_check_calls = 0usize;
        let mut pre_install_calls = 0usize;
        let pre_err = check_and_install_extensions_with(
            || {
                pre_check_calls += 1;
                Err("already installed snowflake mismatches pin".to_string())
            },
            || {
                pre_install_calls += 1;
                Ok(())
            },
        )
        .expect_err("pre-install pin mismatch must refuse before install");
        assert_eq!(pre_check_calls, 1);
        assert_eq!(pre_install_calls, 0);
        assert!(pre_err.message.contains("mismatches pin"));
    }
}
