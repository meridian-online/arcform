//! The session prelude: what a DuckDB process runs first to reach a Protocol's
//! connections (`INSTALL`, `LOAD`, `CREATE TEMP SECRET` and `ATTACH`), and the
//! environment variables and temp-file contents its caller sets up around it.
//!
//! Pure: it reads the environment its caller resolves and passes in, never the
//! process's, and joins relative paths without touching the filesystem. The one thing it
//! asks of the disk is where Linux keeps its trusted certificates, for Databricks.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{Connection, ConnectionType, ducklake_catalogue, is_windows_path, motherduck_field};
use crate::error::{Error, Result};
use crate::manifest::{Manifest, Step};

/// The name a top-level non-DuckDB `engine:` is attached under when the manifest
/// declares no connection named after that engine. A Protocol's name cannot start with
/// `_`, so it never meets one.
pub const IMPLICIT_ENGINE_ALIAS: &str = "_engine";

/// What [`connection_prelude`] does with a connection it cannot attach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreludeMode {
    /// Fail on any missing declared credential or unavailable extension (used by `arc run`).
    Strict,
    /// Skip connections missing credentials or uninstalled extensions, recording each in
    /// `skipped` (used by `arc sql query`, `arc table describe`, and offline Brightfield).
    BestEffort,
}

/// How [`connection_prelude`] builds the prelude for the DuckDB process that runs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreludeOptions {
    pub mode: PreludeMode,
    /// Force `READ_ONLY` on every `ATTACH` (except Redshift handles, which reject
    /// `READ_ONLY` and require `READ_WRITE` on a read-only DuckDB).
    pub force_read_only: bool,
    /// Emit `INSTALL` statements (true for `arc run`, false for read-only inspection where
    /// `autoinstall_known_extensions = false`).
    pub include_install: bool,
    /// Lowercased names/aliases of statically linked extensions whose `INSTALL` must be
    /// omitted.
    pub statically_linked: BTreeSet<String>,
    /// Optional set of extensions already installed locally (used in `BestEffort` mode
    /// when `include_install == false` to skip uninstalled extensions cleanly).
    pub installed_extensions: Option<BTreeSet<String>>,
}

/// A DuckDB extension an attached connection needs, for extension vetting and pin checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequiredExtension {
    /// The extension's name, as `INSTALL` and `LOAD` take it.
    pub name: String,
    /// `core`, `community`, or a vendor repository's alias (`aws`), as
    /// `ExtensionEntry.repository` in the run contract names it.
    pub repository: String,
    /// The oldest DuckDB release the extension runs on, where it is newer than arc's own
    /// floor.
    pub min_duckdb: Option<String>,
    /// The connection that needs it.
    pub connection: String,
}

/// A connection as a run records it: its non-secret settings only, never a credential
/// or the name of the variable holding one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionDescriptor {
    /// The connection's name under `connections:`, or [`IMPLICIT_ENGINE_ALIAS`].
    pub name: String,
    #[serde(rename = "type")]
    pub r#type: ConnectionType,
    /// Whether it is attached read-only.
    pub read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// The path as the manifest (or the environment, for an implicit connection) gives
    /// it, not resolved against the Protocol's folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, String>,
}

/// A file a caller writes before running the prelude, and the variable bound to its path.
/// Its `Debug` output names the variable and never shows the contents.
#[derive(Clone, PartialEq, Eq)]
pub struct PreludeTempFile {
    /// Env var to bind to the written temp file path.
    pub env_var: String,
    /// File contents; callers write with mode 0600 inside their temp dir.
    pub contents: String,
}

/// A connection [`PreludeMode::BestEffort`] left unattached, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedConnection {
    pub name: String,
    pub reason: String,
}

/// What a DuckDB process runs first to reach a Protocol's connections, and what its
/// caller must set up around it. DuckDB keeps no `ATTACH` past the process that made it,
/// so every process that reads an attached catalogue runs this first. Its `Debug` output
/// keeps names and counts and leaves out the statements, values and file contents, which
/// can carry credentials.
#[derive(Clone, PartialEq, Eq)]
pub struct ConnectionPrelude {
    /// Extension repository + `INSTALL` statements (empty when `include_install == false`
    /// or all required extensions are statically linked).
    pub install_statements: Vec<String>,
    /// `LOAD`, `CREATE TEMP SECRET`, and `ATTACH` statements, in manifest connection order.
    pub attach_statements: Vec<String>,
    /// Environment variables callers must inject into the DuckDB process (for example
    /// `MOTHERDUCK_TOKEN`).
    pub env_vars: BTreeMap<String, String>,
    /// Temp files callers must materialise at mode 0600 before running the prelude.
    pub temp_files: Vec<PreludeTempFile>,
    /// Extensions required by attached connections, for extension-guard vetting and pin
    /// checks.
    pub required_extensions: Vec<RequiredExtension>,
    /// Every resolved secret value embedded in secrets, env vars, or temp files, for
    /// redaction and stderr scrubbing.
    pub secret_values: Vec<String>,
    /// Non-secret descriptors for `run.engine.connections`, one per connection, attached
    /// or skipped.
    pub descriptors: Vec<ConnectionDescriptor>,
    /// Connections skipped in `BestEffort` mode, with human-readable reasons.
    pub skipped: Vec<SkippedConnection>,
}

/// Why a `duckdb` or `ducklake` connection naming a MotherDuck database is not attached.
const MOTHERDUCK_ELSEWHERE: &str = "the path names a MotherDuck database; declare it as its \
     own connection with type: motherduck, which checks for a token before attaching";

impl std::fmt::Debug for PreludeTempFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreludeTempFile")
            .field("env_var", &self.env_var)
            .field(
                "contents",
                &format_args!("<{} bytes redacted>", self.contents.len()),
            )
            .finish()
    }
}

impl std::fmt::Debug for ConnectionPrelude {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = |n: usize| format!("<{n} redacted>");
        f.debug_struct("ConnectionPrelude")
            .field(
                "install_statements",
                &format_args!("{}", count(self.install_statements.len())),
            )
            .field(
                "attach_statements",
                &format_args!("{}", count(self.attach_statements.len())),
            )
            .field("env_vars", &self.env_vars.keys().collect::<Vec<_>>())
            .field("temp_files", &self.temp_files)
            .field("required_extensions", &self.required_extensions)
            .field(
                "secret_values",
                &format_args!("{}", count(self.secret_values.len())),
            )
            .field("descriptors", &self.descriptors)
            .field("skipped", &self.skipped)
            .finish()
    }
}

/// A DuckDB extension the prelude's SQL depends on.
#[derive(Clone, Copy)]
struct ExtensionSpec {
    name: &'static str,
    repository: &'static str,
    min_duckdb: Option<&'static str>,
    /// Every name DuckDB may list it under in `duckdb_extensions()`.
    aliases: &'static [&'static str],
}

const fn ext(
    name: &'static str,
    repository: &'static str,
    min_duckdb: Option<&'static str>,
    aliases: &'static [&'static str],
) -> ExtensionSpec {
    ExtensionSpec {
        name,
        repository,
        min_duckdb,
        aliases,
    }
}

/// Needed by a `CREATE SECRET (TYPE aws, ...)`.
const AWS: ExtensionSpec = ext("aws", "core", None, &["aws"]);
/// Needed by a `CREATE SECRET (TYPE s3, ...)` and by an `s3://` or `http(s)://` path.
const HTTPFS: ExtensionSpec = ext("httpfs", "core", None, &["httpfs"]);

/// The extension a connection type attaches through, if any.
fn extension_for(kind: ConnectionType) -> Option<ExtensionSpec> {
    Some(match kind {
        ConnectionType::Duckdb | ConnectionType::Mongodb => return None,
        ConnectionType::Postgres => {
            ext("postgres", "core", None, &["postgres", "postgres_scanner"])
        }
        ConnectionType::Mysql => ext("mysql", "core", None, &["mysql", "mysql_scanner"]),
        ConnectionType::Mssql => ext("mssql", "community", None, &["mssql"]),
        ConnectionType::Sqlite => ext(
            "sqlite",
            "core",
            None,
            &["sqlite", "sqlite_scanner", "sqlite3"],
        ),
        ConnectionType::Ducklake => ext("ducklake", "core", None, &["ducklake"]),
        ConnectionType::Motherduck => ext("motherduck", "core", None, &["motherduck"]),
        ConnectionType::Bigquery => ext("bigquery", "community", None, &["bigquery"]),
        ConnectionType::Databricks => ext("databricks", "community", None, &["databricks"]),
        ConnectionType::Snowflake => ext("snowflake", "community", None, &["snowflake"]),
        ConnectionType::Athena => ext("athena", "aws", Some("2.0.1"), &["athena"]),
        ConnectionType::Redshift => ext("redshift", "aws", Some("2.0.1"), &["redshift"]),
    })
}

/// Where Linux distributions keep the certificates a program trusts: Debian and Ubuntu,
/// Fedora and Red Hat, openSUSE, then Alpine.
const LINUX_CA_BUNDLES: [&str; 4] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/ssl/cert.pem",
];

/// The file of trusted certificates to give Databricks' extension: the one
/// `SSL_CERT_FILE` names, else the system's own on Linux. The HTTP client built into the
/// extension looks in one place alone, which Debian and Ubuntu do not use, and there it
/// reaches no server at all. `None` leaves it to look for itself.
fn ca_bundle(
    env: &HashMap<String, String>,
    linux: bool,
    exists: impl Fn(&Path) -> bool,
) -> Option<String> {
    env.get("SSL_CERT_FILE")
        .filter(|path| !path.trim().is_empty())
        .cloned()
        .or_else(|| {
            LINUX_CA_BUNDLES
                .iter()
                .find(|path| linux && exists(Path::new(path)))
                .map(|path| path.to_string())
        })
}

/// How long Databricks holds the request that starts a statement before it answers that
/// the statement is still running. DuckDB's extension fixes it at ten seconds, and counts
/// `dbx_statement_timeout_ms` only from then.
pub(crate) const DATABRICKS_SUBMIT_MS: u64 = 10_000;

/// The limit `arc database` gives one HTTP request to Databricks: longer than
/// [`DATABRICKS_SUBMIT_MS`], so that a statement still running is not taken for a server
/// that does not answer.
const DATABRICKS_HTTP_MS: u64 = 20_000;

/// The setting that has Databricks' extension cancel, in the warehouse, a statement still
/// running `left_ms` from now. Time the first request may take is taken off it; never
/// zero, which means no limit.
pub(crate) fn databricks_statement_timeout(left_ms: u64) -> String {
    format!(
        "SET dbx_statement_timeout_ms = {};",
        left_ms.saturating_sub(DATABRICKS_SUBMIT_MS).max(1)
    )
}

/// The credential slot an ambient secret variable stands in for: a connection that declares
/// that slot under `credentials:` hands its extension the value itself, and the variable
/// goes unread.
pub(crate) fn ambient_secret_slot(var: &str) -> &'static str {
    match var {
        "PGPASSWORD" | "MYSQL_PWD" | "SNOWFLAKE_PASSWORD" => "password",
        "PGOAUTHTOKEN" => "oauth_token",
        "MOTHERDUCK_TOKEN" | "motherduck_token" | "SNOWFLAKE_TOKEN" => "token",
        "SNOWFLAKE_PRIVATE_KEY" => "private_key",
        "AWS_ACCESS_KEY_ID" => "key_id",
        "AWS_SECRET_ACCESS_KEY" => "secret",
        "AWS_SESSION_TOKEN" => "session_token",
        _ => "",
    }
}

/// Whether `path` is read over the network through `httpfs`.
fn is_http_or_s3(path: &str) -> bool {
    ["s3://", "http://", "https://"]
        .iter()
        .any(|scheme| path.starts_with(scheme))
}

/// The environment variables whose values a connection of `conn_type` may take from the
/// process when the manifest names none, which a run must treat as secrets.
pub(crate) fn ambient_secret_env_vars(conn_type: ConnectionType) -> &'static [&'static str] {
    match conn_type {
        ConnectionType::Postgres => &["PGPASSWORD", "PGOAUTHTOKEN"],
        ConnectionType::Mysql => &["MYSQL_PWD"],
        ConnectionType::Motherduck => &["MOTHERDUCK_TOKEN", "motherduck_token"],
        ConnectionType::Snowflake => &[
            "SNOWFLAKE_PASSWORD",
            "SNOWFLAKE_PRIVATE_KEY",
            "SNOWFLAKE_TOKEN",
        ],
        ConnectionType::Ducklake | ConnectionType::Athena | ConnectionType::Redshift => &[
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
        ],
        ConnectionType::Sqlite
        | ConnectionType::Duckdb
        | ConnectionType::Bigquery
        | ConnectionType::Databricks
        | ConnectionType::Mssql
        | ConnectionType::Mongodb => &[],
    }
}

/// The non-secret environment variables a type's extension reads for ambient
/// settings, which an implicit connection passes on to the DuckDB process.
fn ambient_setting_env_vars(conn_type: ConnectionType) -> &'static [&'static str] {
    match conn_type {
        ConnectionType::Postgres => &[
            "PGHOST",
            "PGPORT",
            "PGDATABASE",
            "PGUSER",
            "PGSSLMODE",
            "PGPASSFILE",
        ],
        ConnectionType::Mysql => &[
            "MYSQL_HOST",
            "MYSQL_TCP_PORT",
            "MYSQL_DATABASE",
            "MYSQL_USER",
        ],
        ConnectionType::Bigquery => &["GOOGLE_CLOUD_PROJECT", "GOOGLE_APPLICATION_CREDENTIALS"],
        ConnectionType::Athena | ConnectionType::Redshift => &[
            "AWS_PROFILE",
            "AWS_REGION",
            "AWS_DEFAULT_REGION",
            "AWS_CONFIG_FILE",
            "AWS_SHARED_CREDENTIALS_FILE",
        ],
        // Snowflake's settings are read into its secret; the others have no implicit form.
        _ => &[],
    }
}

/// The connection a step's query runs on: its own `connection:`; else, for a `sql:`
/// step under a top-level non-DuckDB `engine:`, the connection named after that engine,
/// or [`IMPLICIT_ENGINE_ALIAS`] when there is none. Checks, measures and other steps
/// without `connection:` run on the Protocol's own DuckDB database.
pub(crate) fn resolved_step_connection<'a>(
    manifest: &'a Manifest,
    step: &'a Step,
) -> Option<(&'a str, ConnectionType)> {
    if let Some(name) = step.connection.as_deref() {
        let (key, conn) = manifest.connections.get_key_value(name)?;
        return Some((key.as_str(), conn.r#type));
    }
    if step.sql.is_none() || crate::introspect::engine_is_duckdb(&manifest.engine) {
        return None;
    }
    let kind = ConnectionType::from_engine_name(&manifest.engine)?;
    match manifest.connections.get_key_value(kind.canonical_name()) {
        Some((key, conn)) => Some((key.as_str(), conn.r#type)),
        None => Some((IMPLICIT_ENGINE_ALIAS, kind)),
    }
}

/// Build the prelude that attaches `manifest`'s connections, and the implicit
/// [`IMPLICIT_ENGINE_ALIAS`] connection where a top-level `engine:` calls for one.
///
/// Pure: credentials and implicit settings are read from `env` (the resolved `dotenv:`
/// and process environment), never from the process itself, and relative paths are
/// joined to `protocol_dir` without touching the filesystem. On Linux, a Databricks
/// connection's prelude names the file of trusted certificates found there, the one thing
/// asked of the disk. Secret values go into
/// `CREATE TEMP SECRET`, `env_vars` or `temp_files`, never into an `ATTACH` string or a
/// descriptor, and each is listed in `secret_values`.
/// Per-session PostgreSQL connection-string settings applied by `arc database`:
/// `statement_timeout` (so the server stops a slow statement) and `application_name`
/// (so a browsing session can cancel its running backends via `pg_cancel_backend`).
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct PostgresSession<'a> {
    pub(crate) statement_timeout_ms: Option<u64>,
    pub(crate) application_name: Option<&'a str>,
}

pub fn connection_prelude(
    manifest: &Manifest,
    protocol_dir: &Path,
    env: &HashMap<String, String>,
    options: &PreludeOptions,
) -> Result<ConnectionPrelude> {
    connection_prelude_within(
        manifest,
        protocol_dir,
        env,
        options,
        PostgresSession::default(),
    )
}

/// [`connection_prelude`], with each Postgres connection told to stop any one statement
/// after `pg.statement_timeout_ms`, where that is given: the server's own
/// `statement_timeout`, set through the connection string, so the statement is stopped in
/// the database and not only abandoned by arc. `arc database` reads under it. DuckDB's
/// `pg_statement_timeout_millis` setting was tried first and stopped nothing on 2.0.1.
/// When `pg.application_name` is set, Postgres connections also carry it in their
/// connection string so a browsing session can cancel its own running backends via
/// `pg_cancel_backend`.
pub(crate) fn connection_prelude_within(
    manifest: &Manifest,
    protocol_dir: &Path,
    env: &HashMap<String, String>,
    options: &PreludeOptions,
    pg: PostgresSession<'_>,
) -> Result<ConnectionPrelude> {
    let mut out = ConnectionPrelude {
        install_statements: Vec::new(),
        attach_statements: Vec::new(),
        env_vars: BTreeMap::new(),
        temp_files: Vec::new(),
        required_extensions: Vec::new(),
        secret_values: Vec::new(),
        descriptors: Vec::new(),
        skipped: Vec::new(),
    };

    // A blank value is an unset one: an empty `MOTHERDUCK_TOKEN` (a CI secret that was
    // never set, expanded) must be refused as missing, not handed to DuckDB, which would
    // fall back to a browser login. Every credential and setting below reads this view.
    let env: HashMap<String, String> = env
        .iter()
        .filter(|(_, value)| !value.trim().is_empty())
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let env = &env;

    let implicit = implicit_engine_connection(manifest, env);
    let declared = manifest
        .connections
        .iter()
        .map(|(name, conn)| (name.as_str(), Cow::Borrowed(conn), None));
    let implicit = implicit
        .into_iter()
        .map(|(conn, missing)| (IMPLICIT_ENGINE_ALIAS, Cow::Owned(conn), missing));

    for (name, conn, missing) in declared.chain(implicit) {
        out.descriptors.push(descriptor(name, &conn, options));
        let attached = match missing {
            Some(reason) => Err(reason),
            None => attach(name, &conn, protocol_dir, env, options, &out, pg),
        };
        match attached {
            Ok(attached) => out.absorb(attached),
            Err(reason) => match options.mode {
                PreludeMode::Strict => {
                    return Err(Error::ConnectionUnavailable {
                        connection: name.to_string(),
                        reason,
                    });
                }
                PreludeMode::BestEffort => out.skipped.push(SkippedConnection {
                    name: name.to_string(),
                    reason,
                }),
            },
        }
    }
    Ok(out)
}

/// What one connection adds to the prelude, merged only once all of it is built.
struct Attached {
    /// Each extension's `INSTALL` (empty when none is due) and the requirement it records.
    extensions: Vec<(String, RequiredExtension)>,
    statements: Vec<String>,
    env_vars: Vec<(String, String)>,
    temp_files: Vec<PreludeTempFile>,
    secrets: Vec<String>,
}

impl ConnectionPrelude {
    fn absorb(&mut self, attached: Attached) {
        for (install, required) in attached.extensions {
            let load = format!("LOAD {};", required.name);
            if !install.is_empty() && !self.install_statements.contains(&install) {
                self.install_statements.push(install);
            }
            if !self.attach_statements.contains(&load) {
                self.attach_statements.push(load);
            }
            self.required_extensions.push(required);
        }
        self.attach_statements.extend(attached.statements);
        self.env_vars.extend(attached.env_vars);
        for file in attached.temp_files {
            if !self.temp_files.contains(&file) {
                self.temp_files.push(file);
            }
        }
        for secret in attached.secrets {
            if !secret.is_empty() && !self.secret_values.contains(&secret) {
                self.secret_values.push(secret);
            }
        }
    }

    /// The value already bound to `var`, by an env var or a temp file.
    fn bound(&self, var: &str) -> Option<&str> {
        self.env_vars.get(var).map(String::as_str).or_else(|| {
            self.temp_files
                .iter()
                .find(|f| f.env_var == var)
                .map(|f| f.contents.as_str())
        })
    }
}

/// The connection a top-level non-DuckDB `engine:` implies, built from `env`, with the
/// reason it cannot be attached when a setting it needs is unset. `None` when no `sql:`
/// step resolves to [`IMPLICIT_ENGINE_ALIAS`].
fn implicit_engine_connection(
    manifest: &Manifest,
    env: &HashMap<String, String>,
) -> Option<(Connection, Option<String>)> {
    let kind = manifest.leaves().into_iter().find_map(|step| {
        match resolved_step_connection(manifest, step) {
            Some((IMPLICIT_ENGINE_ALIAS, kind)) => Some(kind),
            _ => None,
        }
    })?;
    let var = |name: &str| env.get(name).cloned();
    let mut conn = Connection {
        r#type: kind,
        host: None,
        port: None,
        database: None,
        schema: None,
        path: None,
        read_only: None,
        options: BTreeMap::new(),
        credentials: BTreeMap::new(),
    };
    let engine = kind.canonical_name();
    let unset = |what: &str, var: &str| {
        Some(format!(
            "engine: {engine} reads {what} from {var}, which is set in neither dotenv: nor \
             the environment; set it, or declare connections.{engine}"
        ))
    };
    let region = var("AWS_REGION").or_else(|| var("AWS_DEFAULT_REGION"));
    let missing = match kind {
        ConnectionType::Postgres | ConnectionType::Mysql => None,
        ConnectionType::Sqlite => {
            conn.path = var("ARC_SQLITE_PATH");
            conn.path
                .is_none()
                .then(|| unset("the SQLite file", "ARC_SQLITE_PATH"))
                .flatten()
        }
        ConnectionType::Bigquery => {
            conn.database = var("GOOGLE_CLOUD_PROJECT");
            conn.database
                .is_none()
                .then(|| unset("the Google Cloud project", "GOOGLE_CLOUD_PROJECT"))
                .flatten()
        }
        ConnectionType::Snowflake => {
            conn.host = var("SNOWFLAKE_ACCOUNT");
            conn.database = var("SNOWFLAKE_DATABASE");
            if env.contains_key("SNOWFLAKE_USER") {
                conn.credentials
                    .insert("user".into(), "SNOWFLAKE_USER".into());
            }
            // One way to sign in, by a fixed precedence: key pair, then token, then
            // password.
            if let Some((slot, name)) = [
                ("private_key", "SNOWFLAKE_PRIVATE_KEY"),
                ("token", "SNOWFLAKE_TOKEN"),
                ("password", "SNOWFLAKE_PASSWORD"),
            ]
            .into_iter()
            .find(|(_, name)| env.contains_key(*name))
            {
                conn.credentials.insert(slot.into(), name.into());
            }
            conn.host
                .is_none()
                .then(|| unset("the account", "SNOWFLAKE_ACCOUNT"))
                .flatten()
        }
        ConnectionType::Athena | ConnectionType::Redshift => {
            if let Some(region) = &region {
                conn.options.insert("region".into(), region.clone());
            }
            if kind == ConnectionType::Athena {
                if let Some(workgroup) = var("ARC_ATHENA_WORKGROUP") {
                    conn.options.insert("workgroup".into(), workgroup);
                }
            } else {
                conn.path = var("ARC_REDSHIFT_TARGET");
            }
            if region.is_none() {
                unset("the region", "AWS_REGION (or AWS_DEFAULT_REGION)")
            } else if kind == ConnectionType::Redshift && conn.path.is_none() {
                unset("the cluster or workgroup", "ARC_REDSHIFT_TARGET")
            } else {
                None
            }
        }
        ConnectionType::Duckdb
        | ConnectionType::Ducklake
        | ConnectionType::Motherduck
        | ConnectionType::Mssql
        | ConnectionType::Databricks
        | ConnectionType::Mongodb => Some(format!(
            "engine: {engine} has no settings arc can take from the environment; \
                 declare connections.{engine}"
        )),
    };
    Some((conn, missing))
}

fn descriptor(name: &str, conn: &Connection, options: &PreludeOptions) -> ConnectionDescriptor {
    ConnectionDescriptor {
        name: name.to_string(),
        r#type: conn.r#type,
        read_only: attached_read_only(conn, options),
        host: conn.host.clone(),
        port: conn.port,
        database: conn.database.clone(),
        schema: conn.schema.clone(),
        path: conn.path.clone(),
        options: conn.options.clone(),
    }
}

/// Whether the connection is attached `READ_ONLY`. A Redshift handle never is: it takes
/// no `READ_ONLY`, and is attached `READ_WRITE` from a read-only DuckDB database.
fn attached_read_only(conn: &Connection, options: &PreludeOptions) -> bool {
    conn.r#type != ConnectionType::Redshift
        && (options.force_read_only || conn.read_only.unwrap_or(true))
}

/// Build one connection's part of the prelude, or say why it cannot be attached.
fn attach(
    name: &str,
    conn: &Connection,
    protocol_dir: &Path,
    env: &HashMap<String, String>,
    options: &PreludeOptions,
    so_far: &ConnectionPrelude,
    pg: PostgresSession<'_>,
) -> std::result::Result<Attached, String> {
    // The connection a top-level `engine:` implies, which reads more from the environment.
    let implicit = name == IMPLICIT_ENGINE_ALIAS;
    let kind = conn.r#type;
    let type_name = kind.canonical_name();
    let mut needs: Vec<ExtensionSpec> = extension_for(kind).into_iter().collect();
    // Every declared slot must resolve: a slot left out is how ambient auth is asked for.
    let mut creds: BTreeMap<&str, String> = BTreeMap::new();
    for (slot, var) in &conn.credentials {
        match env.get(var) {
            Some(value) => {
                creds.insert(slot.as_str(), value.clone());
            }
            None => {
                let advice = if matches!(kind, ConnectionType::Mssql | ConnectionType::Databricks) {
                    "set it".to_string()
                } else {
                    format!(
                        "set it, or remove the slot to let the {type_name} extension use ambient \
                         auth"
                    )
                };
                return Err(format!(
                    "credentials.{slot} names {var}, which is set in neither dotenv: nor the \
                     environment; {advice}"
                ));
            }
        }
    }
    let one_of = |slots: &[&str]| -> std::result::Result<(), String> {
        let set: Vec<&str> = slots
            .iter()
            .copied()
            .filter(|s| creds.contains_key(s))
            .collect();
        if set.len() > 1 {
            return Err(format!(
                "credentials: names both {}; a {type_name} connection takes only one of \
                 them, so remove the others",
                set.join(" and ")
            ));
        }
        Ok(())
    };

    let secret_name = format!("__arc_conn_{name}");
    let read_only = attached_read_only(conn, options);
    let alias = sql_ident(name);
    let option = |key: &str| conn.options.get(key).map(String::as_str);
    let mut secret: Vec<String> = Vec::new();
    let mut attach_target = String::new();
    let mut attach_options: Vec<String> = Vec::new();
    let mut env_vars: Vec<(String, String)> = Vec::new();
    let temp_files: Vec<PreludeTempFile> = Vec::new();
    let mut secrets: Vec<String> = Vec::new();

    // Validation refuses this; a hand-built connection must not slip past the token
    // check a motherduck connection makes.
    if motherduck_field(conn).is_some() {
        return Err(MOTHERDUCK_ELSEWHERE.into());
    }
    if let Some(reason) = super::apple_silicon_refusal(kind) {
        return Err(reason);
    }

    match kind {
        ConnectionType::Postgres | ConnectionType::Mysql => {
            let postgres = kind == ConnectionType::Postgres;
            let password = if postgres {
                // A bearer token travels to libpq as the password.
                one_of(&["password", "oauth_token"])?;
                creds.get("password").or_else(|| creds.get("oauth_token"))
            } else {
                creds.get("password")
            };
            let (db_key, option_keys): (&str, &[(&str, &str)]) = if postgres {
                (
                    "dbname",
                    &[
                        ("connect_timeout", "connect_timeout"),
                        ("sslmode", "sslmode"),
                    ],
                )
            } else {
                (
                    "database",
                    &[("ssl_ca", "SSL_CA"), ("ssl_mode", "SSL_MODE")],
                )
            };
            if conn.credentials.is_empty() {
                let mut pairs: Vec<(&str, String)> = Vec::new();
                if let Some(host) = &conn.host {
                    pairs.push(("host", host.clone()));
                }
                if let Some(port) = conn.port {
                    pairs.push(("port", port.to_string()));
                }
                if let Some(db) = &conn.database {
                    pairs.push((db_key, db.clone()));
                }
                for (key, _) in option_keys {
                    if let Some(value) = option(key) {
                        pairs.push((key, value.to_string()));
                    }
                }
                // The connection `engine: postgres` implies takes its connect timeout from
                // PGCONNECT_TIMEOUT in the resolved environment, so a value set only in
                // dotenv: still bounds the connect. Kept out of its descriptor, which
                // records what the manifest says.
                if postgres
                    && implicit
                    && option("connect_timeout").is_none()
                    && let Some(timeout) = env.get("PGCONNECT_TIMEOUT")
                {
                    pairs.push(("connect_timeout", timeout.clone()));
                }
                pairs.extend(statement_timeout(postgres, pg.statement_timeout_ms));
                pairs.extend(pg_application_name(postgres, pg.application_name));
                attach_target = conninfo(&pairs);
            } else {
                secret.push(format!("TYPE {type_name}"));
                push_param(&mut secret, "HOST", conn.host.as_deref());
                if let Some(port) = conn.port {
                    secret.push(format!("PORT {port}"));
                }
                push_param(&mut secret, "DATABASE", conn.database.as_deref());
                push_param(&mut secret, "USER", creds.get("user").map(String::as_str));
                push_param(&mut secret, "PASSWORD", password.map(String::as_str));
                if postgres {
                    // libpq settings the secret has no parameter for ride in the
                    // connection string, which holds nothing secret.
                    let pairs: Vec<(&str, String)> = option_keys
                        .iter()
                        .filter_map(|(key, _)| option(key).map(|v| (*key, v.to_string())))
                        .chain(statement_timeout(postgres, pg.statement_timeout_ms))
                        .chain(pg_application_name(postgres, pg.application_name))
                        .collect();
                    attach_target = conninfo(&pairs);
                } else {
                    for (key, param) in option_keys {
                        push_param(&mut secret, param, option(key));
                    }
                }
                secrets.extend(password.cloned());
            }
            attach_options.push(format!("TYPE {type_name}"));
            if !secret.is_empty() {
                attach_options.push(format!("SECRET {secret_name}"));
            }
            if postgres && let Some(schema) = &conn.schema {
                attach_options.push(format!("SCHEMA {}", sql_lit(schema)));
            }
        }
        ConnectionType::Mssql => {
            let Some(host) = conn
                .host
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            else {
                return Err("a mssql connection needs host: the server's address".into());
            };
            let Some(database) = conn
                .database
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            else {
                return Err("a mssql connection needs database: the database to attach".into());
            };
            let encrypt = option("encrypt")
                .map(|v| {
                    super::parse_bool_option(v)
                        .ok_or_else(|| "options.encrypt must be true or false".to_string())
                })
                .transpose()?;
            let trust_cert = option("trust_server_certificate")
                .map(|v| {
                    super::parse_bool_option(v).ok_or_else(|| {
                        "options.trust_server_certificate must be true or false".to_string()
                    })
                })
                .transpose()?;
            let user = creds.get("user").map(String::as_str);
            let password = creds.get("password").map(String::as_str);
            let missing: Vec<&str> = [("user", user), ("password", password)]
                .into_iter()
                .filter_map(|(slot, value)| value.is_none().then_some(slot))
                .collect();
            if !missing.is_empty() {
                return Err(format!(
                    "a mssql connection needs credentials.{} declared under credentials:",
                    missing.join(" and credentials.")
                ));
            }
            secret.push("TYPE mssql".into());
            push_param(&mut secret, "HOST", Some(host));
            if let Some(port) = conn.port {
                secret.push(format!("PORT {port}"));
            }
            push_param(&mut secret, "DATABASE", Some(database));
            push_param(&mut secret, "USER", user);
            push_param(&mut secret, "PASSWORD", password);
            if let Some(encrypt) = encrypt {
                secret.push(format!("USE_ENCRYPT {encrypt}"));
            }
            if let Some(trust) = trust_cert {
                secret.push(format!("TRUST_SERVER_CERTIFICATE {trust}"));
            }
            if let Some(schema) = &conn.schema {
                push_param(&mut secret, "DEFAULT_SCHEMA", Some(schema));
                push_param(
                    &mut secret,
                    "SCHEMA_FILTER",
                    Some(&format!("^{}$", regex::escape(schema))),
                );
            }
            secrets.extend(password.map(str::to_string));
            attach_options.push("TYPE mssql".into());
            attach_options.push(format!("SECRET {secret_name}"));
        }
        ConnectionType::Sqlite | ConnectionType::Duckdb => {
            let Some(path) = conn.path.as_deref() else {
                return Err(format!("a {type_name} connection needs path:"));
            };
            attach_target = local_path(protocol_dir, path, kind.is_local_file(Some(path)));
            // A sqlite path is always a file here; only a duckdb file can be remote.
            if kind == ConnectionType::Duckdb && is_http_or_s3(path) {
                needs.push(HTTPFS);
            }
            if kind == ConnectionType::Sqlite {
                attach_options.push("TYPE sqlite".into());
            }
        }
        ConnectionType::Ducklake => {
            let Some(path) = conn.path.as_deref() else {
                return Err(
                    "a ducklake connection needs path: the catalogue's metadata database".into(),
                );
            };
            let path = ducklake_catalogue(path);
            let local = kind.is_local_file(Some(path));
            attach_target = format!("ducklake:{}", local_path(protocol_dir, path, local));
            let data_path = option("data_path").map(|p| {
                let local = ConnectionType::Duckdb.is_local_file(Some(p));
                local_path(protocol_dir, p, local)
            });
            if let Some(data_path) = &data_path {
                attach_options.push(format!("DATA_PATH {}", sql_lit(data_path)));
            }
            if is_http_or_s3(path) || data_path.as_deref().is_some_and(is_http_or_s3) {
                needs.push(HTTPFS);
            }
            if !creds.is_empty() {
                // An unscoped S3 secret would answer every S3 read in the process, so
                // two lakes' keys could cross. The scope is what ties it to this lake.
                let Some(scope) = data_path.as_deref().filter(|p| p.starts_with("s3://")) else {
                    return Err(
                        "credentials: on a ducklake connection need options.data_path set to \
                         the lake's remote data location (s3://...), which scopes the keys \
                         to this lake alone"
                            .into(),
                    );
                };
                // The ATTACH names no secret: DuckDB picks an S3 secret for each read by
                // the longest SCOPE that prefixes the path, which this one does.
                secret.push("TYPE s3".into());
                push_aws_keys(&mut secret, &creds);
                push_param(&mut secret, "SCOPE", Some(scope));
                secrets.extend(creds.values().cloned());
                needs.push(HTTPFS);
            }
        }
        ConnectionType::Motherduck => {
            // Path before database, skipping a blank one; a name already carrying `md:` or
            // `motherduck:`, in any case, is written once as `md:<name>`.
            fn named(v: &Option<String>) -> Option<&str> {
                v.as_deref().map(str::trim).filter(|v| !v.is_empty())
            }
            let Some(name) = named(&conn.path).or_else(|| named(&conn.database)) else {
                return Err("a motherduck connection needs database: or path:".into());
            };
            let bare = ["md:", "motherduck:"]
                .iter()
                .find_map(|prefix| {
                    name.get(..prefix.len())
                        .filter(|head| head.eq_ignore_ascii_case(prefix))
                        .map(|_| &name[prefix.len()..])
                })
                .unwrap_or(name);
            attach_target = format!("md:{bare}");
            // Without a token the motherduck extension opens a browser login, which an
            // unattended run must never do.
            let token = creds.get("token").or_else(|| {
                env.get("MOTHERDUCK_TOKEN")
                    .or_else(|| env.get("motherduck_token"))
            });
            let Some(token) = token else {
                return Err(
                    "no MotherDuck token is set; name the variable holding one under \
                    credentials.token, or set MOTHERDUCK_TOKEN"
                        .into(),
                );
            };
            env_vars.push(("MOTHERDUCK_TOKEN".into(), token.clone()));
            secrets.push(token.clone());
        }
        ConnectionType::Bigquery => {
            let Some(project) = conn.database.as_deref() else {
                return Err(
                    "a bigquery connection needs database: the Google Cloud project".into(),
                );
            };
            let mut pairs = vec![("project", project.to_string())];
            if let Some(dataset) = &conn.schema {
                pairs.push(("dataset", dataset.clone()));
            }
            if let Some(billing) = option("billing_project") {
                pairs.push(("billing_project", billing.to_string()));
            }
            attach_target = conninfo(&pairs);
            attach_options.push("TYPE bigquery".into());
            one_of(&["service_account_path", "service_account_json"])?;
            let scope = format!("bq://{project}");
            let mut cred_clause: Option<String> = None;
            if let Some(path) = creds.get("service_account_path") {
                secret.push("TYPE bigquery".into());
                push_param(&mut secret, "SCOPE", Some(&scope));
                push_param(&mut secret, "SERVICE_ACCOUNT_PATH", Some(path));
                cred_clause = Some(format!("SERVICE_ACCOUNT_PATH {}", sql_lit(path)));
            } else if let Some(json) = creds.get("service_account_json") {
                secret.push("TYPE bigquery".into());
                push_param(&mut secret, "SCOPE", Some(&scope));
                if json.trim_start().starts_with('{') {
                    push_param(&mut secret, "SERVICE_ACCOUNT_JSON", Some(json));
                    cred_clause = Some(format!("SERVICE_ACCOUNT_JSON {}", sql_lit(json)));
                    secrets.push(json.clone());
                    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(json)
                        && let Some(private_key) =
                            parsed.get("private_key").and_then(|v| v.as_str())
                        && !private_key.is_empty()
                    {
                        secrets.push(private_key.to_string());
                    }
                } else {
                    push_param(&mut secret, "SERVICE_ACCOUNT_PATH", Some(json));
                    cred_clause = Some(format!("SERVICE_ACCOUNT_PATH {}", sql_lit(json)));
                }
            }
            let existing = bigquery_scopes_from_prelude(so_far);
            check_bigquery_scope_clash(&existing, name, project, cred_clause.as_deref())?;
        }
        ConnectionType::Databricks => {
            let Some(host) = conn.host.as_deref().filter(|v| !v.trim().is_empty()) else {
                return Err("a databricks connection needs host: the workspace's host name".into());
            };
            let host = super::databricks_host(host).map_err(|why| format!("host: {why}"))?;
            let Some(catalogue) = conn
                .database
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            else {
                return Err(
                    "a databricks connection needs database: the catalogue to attach".into(),
                );
            };
            let Some(warehouse) = option("warehouse_id")
                .map(str::trim)
                .filter(|v| !v.is_empty())
            else {
                return Err(
                    "a databricks connection needs options.warehouse_id: the SQL \
                            warehouse that runs its queries"
                        .into(),
                );
            };
            secret.push("TYPE databricks".into());
            push_param(&mut secret, "HOST", Some(&host));
            push_param(&mut secret, "WAREHOUSE_ID", Some(warehouse));
            match (
                creds.get("token"),
                creds.get("client_id"),
                creds.get("client_secret"),
            ) {
                (Some(token), None, None) => push_param(&mut secret, "TOKEN", Some(token)),
                (None, Some(id), Some(key)) => {
                    push_param(&mut secret, "CLIENT_ID", Some(id));
                    push_param(&mut secret, "CLIENT_SECRET", Some(key));
                }
                _ => {
                    return Err(
                        "a databricks connection needs either credentials.token, or \
                                both credentials.client_id and credentials.client_secret"
                            .into(),
                    );
                }
            }
            for slot in ["token", "client_secret"] {
                secrets.extend(creds.get(slot).cloned());
            }
            attach_target = catalogue.to_string();
            attach_options.push("TYPE databricks".into());
            attach_options.push(format!("SECRET {secret_name}"));
            push_param(&mut attach_options, "SCHEMA", conn.schema.as_deref());
        }
        ConnectionType::Snowflake => {
            let Some(account) = conn.host.as_deref() else {
                return Err("a snowflake connection needs host: the account identifier".into());
            };
            one_of(&["password", "private_key", "token", "refresh_token"])?;
            let cred = |slot: &str| creds.get(slot).map(String::as_str);
            if cred("refresh_token").is_some() {
                return Err(
                    "a snowflake refresh_token must be exchanged for an access token before attaching"
                        .into(),
                );
            }
            secret.push("TYPE snowflake".into());
            push_param(&mut secret, "ACCOUNT", Some(account));
            // DuckDB's snowflake extension requires the USER field on CREATE SECRET even
            // for OAuth; passing an empty string lets Snowflake identify the user from the
            // OAuth access token when `credentials.user` is not set.
            if let Some(user) = cred("user") {
                push_param(&mut secret, "USER", Some(user));
            } else if cred("token").is_some() {
                push_param(&mut secret, "USER", Some(""));
            }
            if cred("private_key").is_some() {
                secret.push("AUTH_TYPE 'key_pair'".into());
                push_param(&mut secret, "PRIVATE_KEY", cred("private_key"));
                push_param(
                    &mut secret,
                    "PRIVATE_KEY_PASSPHRASE",
                    cred("private_key_password"),
                );
            } else if cred("token").is_some() {
                secret.push("AUTH_TYPE 'oauth'".into());
                push_param(&mut secret, "TOKEN", cred("token"));
            } else {
                push_param(&mut secret, "PASSWORD", cred("password"));
            }
            push_param(&mut secret, "DATABASE", conn.database.as_deref());
            push_param(&mut secret, "SCHEMA", conn.schema.as_deref());
            push_param(&mut secret, "WAREHOUSE", option("warehouse"));
            push_param(&mut secret, "ROLE", option("role"));
            for slot in ["password", "private_key", "private_key_password", "token"] {
                secrets.extend(creds.get(slot).cloned());
            }
            attach_options.push("TYPE snowflake".into());
            attach_options.push(format!("SECRET {secret_name}"));
            attach_options.push("enable_pushdown true".into());
        }
        ConnectionType::Athena | ConnectionType::Redshift => {
            secret.push("TYPE aws".into());
            if creds.is_empty() {
                secret.push("PROVIDER credential_chain".into());
            }
            push_aws_keys(&mut secret, &creds);
            push_param(&mut secret, "REGION", option("region"));
            needs.push(AWS);
            secrets.extend(creds.values().cloned());
            attach_target = conn
                .path
                .clone()
                .or_else(|| conn.database.clone())
                .unwrap_or_default();
            attach_options.push(format!("TYPE {type_name}"));
            attach_options.push(format!("SECRET {secret_name}"));
            push_param(&mut attach_options, "WORKGROUP", option("workgroup"));
        }
        ConnectionType::Mongodb => {
            // MongoDB is reached through Python (`pymongo`) rather than a DuckDB extension,
            // so the DuckDB session prelude attaches nothing. Credentials declared under
            // `credentials:` were still checked above and any password is kept for scrubbing.
            secrets.extend(creds.get("password").cloned());
            return Ok(Attached {
                extensions: Vec::new(),
                statements: Vec::new(),
                env_vars: Vec::new(),
                temp_files: Vec::new(),
                secrets,
            });
        }
    }

    // A Redshift handle takes no READ_ONLY, and needs READ_WRITE to attach from a
    // read-only DuckDB database.
    if kind == ConnectionType::Redshift {
        if options.force_read_only {
            attach_options.push("READ_WRITE".into());
        }
    } else if read_only {
        attach_options.push("READ_ONLY".into());
    }

    // An implicit connection authenticates from the environment, and dotenv: values
    // reach the DuckDB process only through env_vars.
    if implicit {
        // Implicit Snowflake reads its one chosen sign-in into its secret; the others stay
        // out of the process.
        let secret_vars = if kind == ConnectionType::Snowflake {
            &[]
        } else {
            ambient_secret_env_vars(kind)
        };
        for var in ambient_setting_env_vars(kind).iter().chain(secret_vars) {
            if let Some(value) = env.get(*var) {
                env_vars.push((var.to_string(), value.clone()));
                if secret_vars.contains(var) {
                    secrets.push(value.clone());
                }
            }
        }
    }

    for (var, value) in env_vars
        .iter()
        .map(|(var, value)| (var.as_str(), value.as_str()))
        .chain(
            temp_files
                .iter()
                .map(|f| (f.env_var.as_str(), f.contents.as_str())),
        )
    {
        if so_far.bound(var).is_some_and(|bound| bound != value) {
            return Err(format!(
                "another connection already sets {var} to a different value, and one DuckDB \
                 process holds only one; attach them in separate steps"
            ));
        }
    }

    let mut extensions = Vec::new();
    for ext in needs {
        let linked = ext
            .aliases
            .iter()
            .any(|a| options.statically_linked.contains(*a));
        if !options.include_install
            && !linked
            && let Some(installed) = &options.installed_extensions
            && !ext.aliases.iter().any(|a| installed.contains(*a))
        {
            return Err(format!(
                "the {} extension it needs is not installed; `arc run` installs it",
                ext.name
            ));
        }
        let install = match (options.include_install && !linked, ext.repository) {
            (false, _) => String::new(),
            (true, "core") => format!("INSTALL {};", ext.name),
            (true, repository) => format!("INSTALL {} FROM {repository};", ext.name),
        };
        let required = RequiredExtension {
            name: ext.name.to_string(),
            repository: ext.repository.to_string(),
            min_duckdb: ext.min_duckdb.map(str::to_string),
            connection: name.to_string(),
        };
        if !extensions
            .iter()
            .any(|(_, r): &(String, RequiredExtension)| r == &required)
        {
            extensions.push((install, required));
        }
    }

    let mut statements = Vec::new();
    // Bound SQL Server connect, attach validation and query timeouts when a per-request
    // limit is supplied (`arc database`); otherwise lift the mssql extension's 30-second
    // default query timeout so arc's own step `timeout_sec:` is the one limit.
    if kind == ConnectionType::Mssql {
        if let Some(ms) = pg.statement_timeout_ms {
            let secs = ms.div_ceil(1_000).clamp(1, i32::MAX as u64);
            let connect_secs = secs.min(10);
            statements.push(format!("SET mssql_connection_timeout = {connect_secs};"));
            statements.push(format!(
                "SET mssql_attach_validation_timeout = {connect_secs};"
            ));
            statements.push(format!("SET mssql_query_timeout = {secs};"));
        } else {
            statements.push("SET mssql_query_timeout = 0;".to_string());
        }
    }
    if kind == ConnectionType::Databricks
        && let Some(bundle) = ca_bundle(env, cfg!(target_os = "linux"), |path| path.is_file())
    {
        statements.push(format!("SET dbx_ca_cert = {};", sql_lit(&bundle)));
    }
    // `arc database` bounds each Databricks statement and each HTTP request behind it. A
    // run sets no limit here, so that its step's `timeout_sec:` is the one there is.
    if kind == ConnectionType::Databricks
        && let Some(ms) = pg.statement_timeout_ms
    {
        statements.push(databricks_statement_timeout(ms));
        statements.push(format!("SET dbx_http_timeout_ms = {DATABRICKS_HTTP_MS};"));
        statements.push("SET dbx_http_retries = 1;".to_string());
    }
    if !secret.is_empty() {
        statements.push(format!(
            "CREATE TEMP SECRET {secret_name} ({});",
            secret.join(", ")
        ));
    }
    let attach_options = if attach_options.is_empty() {
        String::new()
    } else {
        format!(" ({})", attach_options.join(", "))
    };
    statements.push(format!(
        "ATTACH {} AS {alias}{attach_options};",
        sql_lit(&attach_target)
    ));
    // Drop the temporary secret as soon as the database is attached so step SQL cannot
    // reuse it to attach another host, keeping it only where the extension still looks it
    // up after ATTACH (Snowflake's `snowflake_query`, DuckLake's scoped S3 reads, and
    // BigQuery's scoped storage/query calls).
    if !secret.is_empty()
        && !matches!(
            kind,
            ConnectionType::Snowflake | ConnectionType::Ducklake | ConnectionType::Bigquery
        )
    {
        statements.push(format!("DROP TEMP SECRET {secret_name};"));
    }

    Ok(Attached {
        extensions,
        statements,
        env_vars,
        temp_files,
        secrets,
    })
}

/// Extract `(connection_name, project, optional_credential_clause)` for every attached
/// BigQuery connection already recorded in `prelude`.
fn bigquery_scopes_from_prelude(
    prelude: &ConnectionPrelude,
) -> Vec<(String, String, Option<String>)> {
    prelude
        .descriptors
        .iter()
        .filter(|d| d.r#type == ConnectionType::Bigquery)
        .filter_map(|d| {
            let attach_marker = format!(" AS {} (", sql_ident(&d.name));
            if !prelude
                .attach_statements
                .iter()
                .any(|stmt| stmt.starts_with("ATTACH ") && stmt.contains(&attach_marker))
            {
                return None;
            }
            let project = d.database.as_deref()?;
            let prefix = format!("CREATE TEMP SECRET __arc_conn_{} (", d.name);
            let cred = prelude.attach_statements.iter().find_map(|stmt| {
                let body = stmt.strip_prefix(&prefix)?.strip_suffix(");")?;
                let scope_prefix = format!(
                    "TYPE bigquery, SCOPE {}, ",
                    sql_lit(&format!("bq://{project}"))
                );
                body.strip_prefix(&scope_prefix).map(str::to_string)
            });
            Some((d.name.clone(), project.to_string(), cred))
        })
        .collect()
}

/// Refuse when two BigQuery connections attached in the same DuckDB process target the
/// same project (or prefix-overlapping scopes where a keyed secret would match the other
/// connection) with different credentials.
fn check_bigquery_scope_clash(
    existing: &[(String, String, Option<String>)],
    name: &str,
    project: &str,
    cred: Option<&str>,
) -> std::result::Result<(), String> {
    let incoming_low = project.to_ascii_lowercase();
    for (other_name, other_project, other_cred) in existing {
        if other_cred.as_deref() == cred {
            continue;
        }
        let other_low = other_project.to_ascii_lowercase();
        let same_project = incoming_low == other_low;
        // DuckDB selects the longest matching secret scope, so two different projects
        // that each carry their own secret do not cross; a prefix clash only leaks when
        // the longer project has no secret of its own and would inherit the shorter one's.
        let prefix_overlap =
            (incoming_low.starts_with(&other_low) && other_cred.is_some() && cred.is_none())
                || (other_low.starts_with(&incoming_low) && cred.is_some() && other_cred.is_none());
        if same_project || prefix_overlap {
            return Err(format!(
                "connection '{name}' targets BigQuery project '{project}' whose DuckDB secret \
                 scope overlaps connection '{other_name}' ('{other_project}') with different \
                 credentials; attach them in separate steps"
            ));
        }
    }
    Ok(())
}

/// Verify that a second prelude (such as `database_write@1`'s destination) does not clash
/// with BigQuery secret scopes already attached in the same DuckDB connection.
pub(crate) fn check_bigquery_prelude_overlap(
    first: &ConnectionPrelude,
    second: &ConnectionPrelude,
) -> std::result::Result<(), String> {
    let existing = bigquery_scopes_from_prelude(first);
    if existing.is_empty() {
        return Ok(());
    }
    for (name, project, cred) in bigquery_scopes_from_prelude(second) {
        check_bigquery_scope_clash(&existing, &name, &project, cred.as_deref())?;
    }
    Ok(())
}

/// Push an AWS-style key's `KEY_ID`, `SECRET` and `SESSION_TOKEN`, where set.
fn push_aws_keys(params: &mut Vec<String>, creds: &BTreeMap<&str, String>) {
    for (slot, key) in [
        ("key_id", "KEY_ID"),
        ("secret", "SECRET"),
        ("session_token", "SESSION_TOKEN"),
    ] {
        push_param(params, key, creds.get(slot).map(String::as_str));
    }
}

/// Push `KEY 'value'` onto a secret's or an `ATTACH`'s parameter list, when there is one.
fn push_param(params: &mut Vec<String>, key: &str, value: Option<&str>) {
    if let Some(value) = value {
        params.push(format!("{key} {}", sql_lit(value)));
    }
}

/// A relative local path joined to the Protocol's folder, lexically; anything else as
/// written.
fn local_path(protocol_dir: &Path, path: &str, local: bool) -> String {
    if local && !Path::new(path).is_absolute() && !is_windows_path(path) {
        protocol_dir.join(path).to_string_lossy().into_owned()
    } else {
        path.to_string()
    }
}

/// The connection string setting that has a Postgres server stop a statement after
/// `ms` milliseconds: libpq's `options`, carrying `statement_timeout`. Nothing for
/// another type or when no limit is asked for.
fn statement_timeout(postgres: bool, ms: Option<u64>) -> Option<(&'static str, String)> {
    ms.filter(|_| postgres)
        .map(|ms| ("options", format!("-c statement_timeout={ms}")))
}

/// libpq's `application_name` for a PostgreSQL browsing session, so a second connection
/// can find and cancel its running backends without affecting any other client.
fn pg_application_name(postgres: bool, name: Option<&str>) -> Option<(&'static str, String)> {
    name.filter(|_| postgres)
        .map(|name| ("application_name", name.to_string()))
}

/// A `key=value key=value` connection string, each value quoted libpq's way when it is
/// empty or holds whitespace, a control character, a quote or a backslash (libpq splits
/// on any whitespace).
fn conninfo(pairs: &[(&str, String)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| {
            let plain =
                |c: char| !(c.is_whitespace() || c.is_control() || matches!(c, '\'' | '\\'));
            if !value.is_empty() && value.chars().all(plain) {
                format!("{key}={value}")
            } else {
                let escaped = value.replace('\\', "\\\\").replace('\'', "\\'");
                format!("{key}='{escaped}'")
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A SQL string literal, `'` doubled.
fn sql_lit(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// A SQL identifier, `"` doubled.
fn sql_ident(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "name: shop\nsteps:\n  - name: a\n    sql: a.sql\n";

    fn load(yaml: &str) -> Result<Manifest> {
        Manifest::from_yaml_str(yaml)
    }

    fn with_connection(block: &str) -> String {
        format!("name: shop\nconnections:\n{block}steps:\n  - name: a\n    sql: a.sql\n")
    }

    const PROTOCOL_DIR: &str = "/work/shop";

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn strict() -> PreludeOptions {
        PreludeOptions {
            mode: PreludeMode::Strict,
            force_read_only: false,
            include_install: true,
            statically_linked: BTreeSet::new(),
            installed_extensions: None,
        }
    }

    fn best_effort() -> PreludeOptions {
        PreludeOptions {
            mode: PreludeMode::BestEffort,
            ..strict()
        }
    }

    fn prelude(
        yaml: &str,
        vars: &[(&str, &str)],
        options: &PreludeOptions,
    ) -> Result<ConnectionPrelude> {
        let manifest = load(yaml).expect("manifest loads");
        connection_prelude(&manifest, Path::new(PROTOCOL_DIR), &env(vars), options)
    }

    fn attaches(p: &ConnectionPrelude) -> Vec<&str> {
        p.attach_statements
            .iter()
            .map(String::as_str)
            .filter(|s| s.starts_with("ATTACH"))
            .collect()
    }

    const POSTGRES_WITH_CREDENTIALS: &str = "name: shop
connections:
  app_db:
    type: postgres
    host: db.internal
    port: 5432
    database: app
    credentials:
      user: PG_USER
      password: PG_PASSWORD
steps:
  - name: a
    sql: a.sql
";

    #[test]
    fn postgres_prelude_uses_temp_secret_never_inline_password() {
        let password = "s3cr'et";
        let p = prelude(
            POSTGRES_WITH_CREDENTIALS,
            &[("PG_USER", "analyst"), ("PG_PASSWORD", password)],
            &strict(),
        )
        .expect("builds");
        assert_eq!(p.install_statements, ["INSTALL postgres;"]);
        assert_eq!(
            p.attach_statements,
            [
                "LOAD postgres;",
                "CREATE TEMP SECRET __arc_conn_app_db (TYPE postgres, HOST 'db.internal', \
                 PORT 5432, DATABASE 'app', USER 'analyst', PASSWORD 's3cr''et');",
                "ATTACH '' AS \"app_db\" (TYPE postgres, SECRET __arc_conn_app_db, READ_ONLY);",
                "DROP TEMP SECRET __arc_conn_app_db;",
            ]
        );
        assert_eq!(p.secret_values, [password]);
        for attach in attaches(&p) {
            assert!(!attach.contains("s3cr"), "password in ATTACH: {attach}");
        }
        assert!(
            !format!("{:?}", p.descriptors).contains("s3cr"),
            "password in descriptors"
        );
        assert_eq!(
            p.descriptors,
            [ConnectionDescriptor {
                name: "app_db".into(),
                r#type: ConnectionType::Postgres,
                read_only: true,
                host: Some("db.internal".into()),
                port: Some(5432),
                database: Some("app".into()),
                schema: None,
                path: None,
                options: BTreeMap::new(),
            }]
        );
        assert_eq!(
            p.required_extensions,
            [RequiredExtension {
                name: "postgres".into(),
                repository: "core".into(),
                min_duckdb: None,
                connection: "app_db".into(),
            }]
        );
        assert!(p.env_vars.is_empty() && p.temp_files.is_empty() && p.skipped.is_empty());
    }

    #[test]
    fn postgres_ambient_auth_allowed_when_credentials_omitted() {
        let yaml = "name: shop
connections:
  app_db:
    type: postgres
    host: db.internal
    port: 5432
    database: app
    schema: public
    options:
      sslmode: require
steps:
  - name: a
    sql: a.sql
";
        let p = prelude(yaml, &[], &strict()).expect("ambient auth builds in Strict mode");
        assert_eq!(
            p.attach_statements,
            [
                "LOAD postgres;",
                "ATTACH 'host=db.internal port=5432 dbname=app sslmode=require' AS \"app_db\" \
                 (TYPE postgres, SCHEMA 'public', READ_ONLY);",
            ]
        );
        assert!(p.secret_values.is_empty());
    }

    #[test]
    fn declared_credential_missing_fails_in_strict_and_skips_in_best_effort() {
        let vars = [("PG_USER", "analyst")];
        let err = prelude(POSTGRES_WITH_CREDENTIALS, &vars, &strict())
            .expect_err("a declared credential that is unset fails fast")
            .to_string();
        for needle in ["app_db", "password", "PG_PASSWORD", "ambient auth"] {
            assert!(err.contains(needle), "names {needle}: {err}");
        }

        let p = prelude(POSTGRES_WITH_CREDENTIALS, &vars, &best_effort()).expect("skips");
        assert_eq!(p.skipped.len(), 1);
        assert_eq!(p.skipped[0].name, "app_db");
        assert!(
            p.skipped[0].reason.contains("PG_PASSWORD"),
            "{:?}",
            p.skipped
        );
        assert!(p.install_statements.is_empty() && p.attach_statements.is_empty());
        assert!(p.required_extensions.is_empty() && p.secret_values.is_empty());
        assert_eq!(
            p.descriptors.len(),
            1,
            "a skipped connection is still described"
        );
    }

    #[test]
    fn statically_linked_extension_omits_install_and_best_effort_skips_uninstalled() {
        let vars = [("PG_USER", "u"), ("PG_PASSWORD", "p")];
        let linked = PreludeOptions {
            statically_linked: BTreeSet::from(["postgres".to_string()]),
            ..strict()
        };
        let p = prelude(POSTGRES_WITH_CREDENTIALS, &vars, &linked).expect("builds");
        assert!(
            p.install_statements.is_empty(),
            "{:?}",
            p.install_statements
        );
        assert_eq!(p.attach_statements[0], "LOAD postgres;");

        let offline = |mode, installed: &[&str]| PreludeOptions {
            mode,
            include_install: false,
            installed_extensions: Some(installed.iter().map(|s| s.to_string()).collect()),
            ..strict()
        };
        let p = prelude(
            POSTGRES_WITH_CREDENTIALS,
            &vars,
            &offline(PreludeMode::BestEffort, &[]),
        )
        .expect("skips");
        assert_eq!(p.skipped.len(), 1);
        assert_eq!(p.skipped[0].name, "app_db");
        assert!(p.skipped[0].reason.contains("postgres"), "{:?}", p.skipped);
        assert!(p.attach_statements.is_empty() && p.install_statements.is_empty());

        let err = prelude(
            POSTGRES_WITH_CREDENTIALS,
            &vars,
            &offline(PreludeMode::Strict, &[]),
        )
        .expect_err("Strict refuses an extension that is not installed")
        .to_string();
        assert!(err.contains("app_db") && err.contains("postgres"), "{err}");

        // DuckDB lists the extension under its scanner name.
        let p = prelude(
            POSTGRES_WITH_CREDENTIALS,
            &vars,
            &offline(PreludeMode::BestEffort, &["postgres_scanner"]),
        )
        .expect("attaches");
        assert!(p.skipped.is_empty(), "{:?}", p.skipped);
        assert!(p.install_statements.is_empty(), "include_install: false");
        assert_eq!(attaches(&p).len(), 1);
    }

    #[test]
    fn a_bigquery_key_goes_into_a_scoped_secret() {
        let yaml = |slot: &str| {
            format!(
                "name: shop
connections:
  bq:
    type: bigquery
    database: my-proj
    credentials:
      {slot}: GCP_KEY
steps:
  - name: a
    sql: a.sql
"
            )
        };
        let p = prelude(
            &yaml("service_account_path"),
            &[("GCP_KEY", "/keys/sa.json")],
            &strict(),
        )
        .expect("builds");
        assert_eq!(p.install_statements, ["INSTALL bigquery FROM community;"]);
        assert_eq!(
            p.attach_statements,
            [
                "LOAD bigquery;",
                "CREATE TEMP SECRET __arc_conn_bq (TYPE bigquery, SCOPE 'bq://my-proj', \
                 SERVICE_ACCOUNT_PATH '/keys/sa.json');",
                "ATTACH 'project=my-proj' AS \"bq\" (TYPE bigquery, READ_ONLY);",
            ]
        );
        assert!(p.env_vars.is_empty(), "{:?}", p.env_vars);
        assert!(p.temp_files.is_empty(), "{:?}", p.temp_files);
        assert_eq!(p.required_extensions[0].repository, "community");

        let json = r#"{"type":"service_account","private_key":"-----BEGIN KEY-----"}"#;
        let p = prelude(
            &yaml("service_account_json"),
            &[("GCP_KEY", json)],
            &strict(),
        )
        .expect("builds");
        assert_eq!(
            p.attach_statements,
            [
                "LOAD bigquery;",
                &format!(
                    "CREATE TEMP SECRET __arc_conn_bq (TYPE bigquery, SCOPE 'bq://my-proj', \
                     SERVICE_ACCOUNT_JSON '{json}');"
                ),
                "ATTACH 'project=my-proj' AS \"bq\" (TYPE bigquery, READ_ONLY);",
            ]
        );
        assert!(p.env_vars.is_empty(), "{:?}", p.env_vars);
        assert!(p.temp_files.is_empty(), "{:?}", p.temp_files);
        assert!(p.secret_values.contains(&json.to_string()));
        assert!(p.secret_values.contains(&"-----BEGIN KEY-----".to_string()));
        assert!(attaches(&p).iter().all(|s| !s.contains("BEGIN KEY")));

        // Two BigQuery projects with different keys attach together in one process.
        let two = "name: shop
connections:
  proj_a:
    type: bigquery
    database: alpha-proj
    credentials:
      service_account_path: KEY_A
  proj_b:
    type: bigquery
    database: beta-proj
    credentials:
      service_account_json: KEY_B
steps:
  - name: a
    sql: a.sql
";
        let p = prelude(
            two,
            &[("KEY_A", "/keys/a.json"), ("KEY_B", json)],
            &strict(),
        )
        .expect("two bigquery projects attach together");
        assert!(
            p.attach_statements.iter().any(
                |s| s.contains("SCOPE 'bq://alpha-proj'") && s.contains("SERVICE_ACCOUNT_PATH")
            )
        );
        assert!(
            p.attach_statements
                .iter()
                .any(|s| s.contains("SCOPE 'bq://beta-proj'") && s.contains("SERVICE_ACCOUNT_JSON"))
        );
        assert!(p.env_vars.is_empty() && p.temp_files.is_empty());

        // Two BigQuery connections on the SAME project with the SAME key succeed.
        let same_key = "name: shop
connections:
  bq_a:
    type: bigquery
    database: shared-proj
    credentials:
      service_account_path: KEY_A
  bq_b:
    type: bigquery
    database: shared-proj
    credentials:
      service_account_path: KEY_B
steps:
  - name: a
    sql: a.sql
";
        prelude(
            same_key,
            &[("KEY_A", "/keys/same.json"), ("KEY_B", "/keys/same.json")],
            &strict(),
        )
        .expect("same project with identical key attaches");

        // Two BigQuery connections on the SAME project with DIFFERENT keys are refused.
        let err = prelude(
            same_key,
            &[("KEY_A", "/keys/read.json"), ("KEY_B", "/keys/write.json")],
            &strict(),
        )
        .expect_err("same project with different keys must fail")
        .to_string();
        assert!(
            err.contains("shared-proj") && err.contains("separate steps"),
            "{err}"
        );

        // Prefix-overlapping scopes (bq://acme vs bq://acme-prod without its own key)
        // are refused so one connection's secret never leaks into another project.
        let prefix_clash = "name: shop
connections:
  bq_short:
    type: bigquery
    database: acme
    credentials:
      service_account_path: KEY_A
  bq_long:
    type: bigquery
    database: acme-prod
steps:
  - name: a
    sql: a.sql
";
        let err = prelude(prefix_clash, &[("KEY_A", "/keys/a.json")], &strict())
            .expect_err("prefix-overlapping BigQuery scopes must fail")
            .to_string();
        assert!(
            err.contains("acme-prod") && err.contains("bq_short"),
            "{err}"
        );

        // Reverse declaration order (longer unkeyed project first, shorter keyed project
        // second) is also refused.
        let prefix_clash_rev = "name: shop
connections:
  bq_long:
    type: bigquery
    database: acme-prod
  bq_short:
    type: bigquery
    database: acme
    credentials:
      service_account_path: KEY_A
steps:
  - name: a
    sql: a.sql
";
        let err = prelude(prefix_clash_rev, &[("KEY_A", "/keys/a.json")], &strict())
            .expect_err("reverse prefix-overlapping BigQuery scopes must fail")
            .to_string();
        assert!(err.contains("acme") && err.contains("bq_long"), "{err}");

        // Prefix-overlapping projects that EACH carry their own key attach together,
        // since DuckDB selects the longest matching secret scope.
        let prefix_both_keyed = "name: shop
connections:
  bq_short:
    type: bigquery
    database: acme
    credentials:
      service_account_path: KEY_A
  bq_long:
    type: bigquery
    database: acme-prod
    credentials:
      service_account_path: KEY_B
steps:
  - name: a
    sql: a.sql
";
        prelude(
            prefix_both_keyed,
            &[("KEY_A", "/keys/a.json"), ("KEY_B", "/keys/b.json")],
            &strict(),
        )
        .expect("prefix projects with distinct keys attach together");

        // Cross-prelude check catches the same clash between separately built preludes
        // (such as database_write@1's source and destination preludes).
        let src_p = prelude(
            &yaml("service_account_path"),
            &[("GCP_KEY", "/keys/read.json")],
            &strict(),
        )
        .expect("source builds");
        let dst_p = prelude(
            &yaml("service_account_path"),
            &[("GCP_KEY", "/keys/write.json")],
            &strict(),
        )
        .expect("dest builds");
        let err = check_bigquery_prelude_overlap(&src_p, &dst_p)
            .expect_err("overlapping preludes must fail");
        assert!(err.contains("my-proj"), "{err}");
        check_bigquery_prelude_overlap(&src_p, &src_p).expect("same key across preludes passes");
        let non_bq = prelude(
            &with_connection("  pg:\n    type: postgres\n"),
            &[],
            &strict(),
        )
        .expect("pg builds");
        check_bigquery_prelude_overlap(&non_bq, &dst_p).expect("non-bq source passes");
    }

    #[test]
    fn snowflake_motherduck_athena_redshift_and_sqlite_preludes() {
        let one = |block: &str, vars: &[(&str, &str)], options: &PreludeOptions| {
            prelude(&with_connection(block), vars, options).expect("builds")
        };

        let p = one(
            "  sf:
    type: snowflake
    host: xy12345
    database: ANALYTICS
    options:
      warehouse: wh
      role: analyst
    credentials:
      user: SF_USER
      password: SF_PASSWORD
",
            &[("SF_USER", "u"), ("SF_PASSWORD", "sfpw")],
            &strict(),
        );
        assert_eq!(p.install_statements, ["INSTALL snowflake FROM community;"]);
        assert_eq!(
            p.attach_statements,
            [
                "LOAD snowflake;",
                "CREATE TEMP SECRET __arc_conn_sf (TYPE snowflake, ACCOUNT 'xy12345', \
                 USER 'u', PASSWORD 'sfpw', DATABASE 'ANALYTICS', WAREHOUSE 'wh', \
                 ROLE 'analyst');",
                "ATTACH '' AS \"sf\" (TYPE snowflake, SECRET __arc_conn_sf, enable_pushdown true, READ_ONLY);",
            ]
        );
        assert_eq!(p.secret_values, ["sfpw"]);

        let p = one(
            "  md:\n    type: motherduck\n    database: sales\n    credentials:\n      token: MD_TOKEN\n",
            &[("MD_TOKEN", "mdtok")],
            &strict(),
        );
        assert_eq!(p.install_statements, ["INSTALL motherduck;"]);
        assert_eq!(
            p.attach_statements,
            [
                "LOAD motherduck;",
                "ATTACH 'md:sales' AS \"md\" (READ_ONLY);"
            ]
        );
        assert_eq!(
            p.env_vars,
            BTreeMap::from([("MOTHERDUCK_TOKEN".to_string(), "mdtok".to_string())])
        );
        assert_eq!(p.secret_values, ["mdtok"]);

        let p = one(
            "  ath:
    type: athena
    options:
      region: us-east-1
      workgroup: primary
    credentials:
      key_id: AWS_KEY
      secret: AWS_SECRET
",
            &[("AWS_KEY", "AKIAEXAMPLE"), ("AWS_SECRET", "awssecret")],
            &strict(),
        );
        assert_eq!(
            p.install_statements,
            ["INSTALL athena FROM aws;", "INSTALL aws;"]
        );
        assert_eq!(
            p.attach_statements,
            [
                "LOAD athena;",
                "LOAD aws;",
                "CREATE TEMP SECRET __arc_conn_ath (TYPE aws, KEY_ID 'AKIAEXAMPLE', \
                 SECRET 'awssecret', REGION 'us-east-1');",
                "ATTACH '' AS \"ath\" (TYPE athena, SECRET __arc_conn_ath, \
                 WORKGROUP 'primary', READ_ONLY);",
                "DROP TEMP SECRET __arc_conn_ath;",
            ]
        );
        assert_eq!(
            p.required_extensions,
            [
                RequiredExtension {
                    name: "athena".into(),
                    repository: "aws".into(),
                    min_duckdb: Some("2.0.1".into()),
                    connection: "ath".into(),
                },
                RequiredExtension {
                    name: "aws".into(),
                    repository: "core".into(),
                    min_duckdb: None,
                    connection: "ath".into(),
                },
            ]
        );
        assert!(p.secret_values.contains(&"awssecret".to_string()));
        assert!(attaches(&p).iter().all(|s| !s.contains("awssecret")));

        let redshift = "  rs:\n    type: redshift\n    path: my-cluster/dev\n    options:\n      region: us-east-1\n";
        let p = one(redshift, &[], &strict());
        assert_eq!(p.required_extensions[0].repository, "aws");
        assert_eq!(
            p.required_extensions[0].min_duckdb.as_deref(),
            Some("2.0.1")
        );
        assert_eq!(
            p.attach_statements,
            [
                "LOAD redshift;",
                "LOAD aws;",
                "CREATE TEMP SECRET __arc_conn_rs (TYPE aws, PROVIDER credential_chain, \
                 REGION 'us-east-1');",
                "ATTACH 'my-cluster/dev' AS \"rs\" (TYPE redshift, SECRET __arc_conn_rs);",
                "DROP TEMP SECRET __arc_conn_rs;",
            ]
        );
        let forced = PreludeOptions {
            force_read_only: true,
            ..strict()
        };
        let p = one(redshift, &[], &forced);
        assert_eq!(
            attaches(&p),
            [
                "ATTACH 'my-cluster/dev' AS \"rs\" (TYPE redshift, SECRET __arc_conn_rs, READ_WRITE);"
            ]
        );
        assert!(p.attach_statements.iter().all(|s| !s.contains("READ_ONLY")));

        let p = one(
            "  crm:\n    type: sqlite\n    path: data/crm.sqlite\n",
            &[],
            &strict(),
        );
        assert_eq!(p.install_statements, ["INSTALL sqlite;"]);
        assert_eq!(
            p.attach_statements,
            [
                "LOAD sqlite;",
                "ATTACH '/work/shop/data/crm.sqlite' AS \"crm\" (TYPE sqlite, READ_ONLY);",
            ]
        );
        assert_eq!(
            p.descriptors[0].path.as_deref(),
            Some("data/crm.sqlite"),
            "the descriptor keeps the path as written"
        );
        let writable =
            "  crm:\n    type: sqlite\n    path: /abs/crm.sqlite\n    read_only: false\n";
        let p = one(writable, &[], &strict());
        assert_eq!(
            attaches(&p),
            ["ATTACH '/abs/crm.sqlite' AS \"crm\" (TYPE sqlite);"]
        );
        let p = one(writable, &[], &forced);
        assert_eq!(
            attaches(&p),
            ["ATTACH '/abs/crm.sqlite' AS \"crm\" (TYPE sqlite, READ_ONLY);"]
        );
    }

    #[test]
    fn connections_attach_in_declaration_order_loading_each_extension_once() {
        let yaml = "name: shop
connections:
  zeta:
    type: postgres
  crm:
    type: sqlite
    path: crm.sqlite
  alpha:
    type: postgres
    host: other
  lake:
    type: duckdb
    path: lake.duckdb
steps:
  - name: a
    sql: a.sql
";
        let p = prelude(yaml, &[], &strict()).expect("builds");
        assert_eq!(
            p.install_statements,
            ["INSTALL postgres;", "INSTALL sqlite;"]
        );
        assert_eq!(
            p.attach_statements,
            [
                "LOAD postgres;",
                "ATTACH '' AS \"zeta\" (TYPE postgres, READ_ONLY);",
                "LOAD sqlite;",
                "ATTACH '/work/shop/crm.sqlite' AS \"crm\" (TYPE sqlite, READ_ONLY);",
                "ATTACH 'host=other' AS \"alpha\" (TYPE postgres, READ_ONLY);",
                "ATTACH '/work/shop/lake.duckdb' AS \"lake\" (READ_ONLY);",
            ]
        );
        let names: Vec<_> = p.descriptors.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["zeta", "crm", "alpha", "lake"]);
        let required: Vec<_> = p
            .required_extensions
            .iter()
            .map(|r| (r.name.as_str(), r.connection.as_str()))
            .collect();
        assert_eq!(
            required,
            [
                ("postgres", "zeta"),
                ("sqlite", "crm"),
                ("postgres", "alpha")
            ]
        );
    }

    #[test]
    fn implicit_engine_shorthand_synthesis() {
        // A top-level postgres engine with a sql: step and no connections.postgres.
        let yaml = "name: shop\nengine: postgres\nsteps:\n  - name: a\n    sql: a.sql\n  - name: c\n    check: c.sql\n    risk: drift\n";
        let manifest = load(yaml).expect("loads");
        assert_eq!(
            resolved_step_connection(&manifest, &manifest.top_level_steps()[0]),
            Some((IMPLICIT_ENGINE_ALIAS, ConnectionType::Postgres))
        );
        assert_eq!(
            resolved_step_connection(&manifest, &manifest.top_level_steps()[1]),
            None,
            "a check runs on the local DuckDB database"
        );
        let p = prelude(yaml, &[], &strict()).expect("builds");
        assert_eq!(
            p.attach_statements,
            [
                "LOAD postgres;",
                "ATTACH '' AS \"_engine\" (TYPE postgres, READ_ONLY);",
            ]
        );
        assert_eq!(p.descriptors[0].name, "_engine");

        // engine: sqlite reads ARC_SQLITE_PATH and never manifest.db.
        let sqlite = "name: shop\nengine: sqlite\ndb: build/shop.duckdb\nsteps:\n  - name: a\n    sql: a.sql\n";
        let p =
            prelude(sqlite, &[("ARC_SQLITE_PATH", "data/src.sqlite")], &strict()).expect("builds");
        assert_eq!(
            attaches(&p),
            ["ATTACH '/work/shop/data/src.sqlite' AS \"_engine\" (TYPE sqlite, READ_ONLY);"]
        );
        assert!(
            p.attach_statements
                .iter()
                .all(|s| !s.contains("shop.duckdb")),
            "manifest.db is the local working database"
        );
        let err = prelude(sqlite, &[], &strict())
            .expect_err("ARC_SQLITE_PATH is required")
            .to_string();
        assert!(
            err.contains("ARC_SQLITE_PATH") && err.contains("_engine"),
            "{err}"
        );

        // Every sql: step names its connection: no _engine.
        let explicit = "name: shop
engine: postgres
connections:
  prod:
    type: postgres
steps:
  - name: a
    connection: prod
    sql: a.sql
";
        let manifest = load(explicit).expect("loads");
        assert_eq!(
            resolved_step_connection(&manifest, &manifest.top_level_steps()[0]),
            Some(("prod", ConnectionType::Postgres))
        );
        let p = prelude(explicit, &[], &strict()).expect("builds");
        let names: Vec<_> = p.descriptors.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["prod"]);
        assert!(p.attach_statements.iter().all(|s| !s.contains("_engine")));

        // A connection named after the engine stands in for it.
        let named = "name: shop
engine: postgresql
connections:
  postgres:
    type: postgres
steps:
  - name: a
    sql: a.sql
";
        let manifest = load(named).expect("loads");
        assert_eq!(
            resolved_step_connection(&manifest, &manifest.top_level_steps()[0]),
            Some(("postgres", ConnectionType::Postgres))
        );
        let p = prelude(named, &[], &strict()).expect("builds");
        assert_eq!(p.descriptors.len(), 1);

        // A DuckDB Protocol resolves no connection for an unnamed step.
        let manifest = load(HEAD).expect("loads");
        assert_eq!(
            resolved_step_connection(&manifest, &manifest.top_level_steps()[0]),
            None
        );
        let p = prelude(HEAD, &[], &strict()).expect("builds");
        assert!(p.descriptors.is_empty() && p.attach_statements.is_empty());
    }

    #[test]
    fn ambient_secret_variables_are_named_per_type() {
        let postgres = ambient_secret_env_vars(ConnectionType::Postgres);
        assert!(postgres.contains(&"PGPASSWORD"), "{postgres:?}");
        assert_eq!(
            ambient_secret_env_vars(ConnectionType::Mysql),
            ["MYSQL_PWD"]
        );
        let aws = ambient_secret_env_vars(ConnectionType::Redshift);
        assert!(aws.contains(&"AWS_SECRET_ACCESS_KEY"), "{aws:?}");
        assert!(ambient_secret_env_vars(ConnectionType::Sqlite).is_empty());
        // Each stands in for a slot its type declares.
        for kind in [
            ConnectionType::Postgres,
            ConnectionType::Mysql,
            ConnectionType::Motherduck,
            ConnectionType::Snowflake,
            ConnectionType::Ducklake,
            ConnectionType::Athena,
            ConnectionType::Redshift,
        ] {
            for var in ambient_secret_env_vars(kind) {
                assert!(
                    kind.credential_slots().contains(&ambient_secret_slot(var)),
                    "{kind:?} {var}"
                );
            }
        }
    }

    fn engine_yaml(engine: &str) -> String {
        format!("name: shop\nengine: {engine}\nsteps:\n  - name: a\n    sql: a.sql\n")
    }

    fn reason(p: &ConnectionPrelude) -> &str {
        assert_eq!(p.skipped.len(), 1, "{:?}", p.skipped);
        &p.skipped[0].reason
    }

    #[test]
    fn motherduck_without_a_token_is_refused_never_left_to_a_browser_login() {
        let yaml = with_connection("  md:\n    type: motherduck\n    database: sales\n");
        let err = prelude(&yaml, &[], &strict())
            .expect_err("no token")
            .to_string();
        assert!(
            err.contains("'md'") && err.contains("MOTHERDUCK_TOKEN"),
            "{err}"
        );
        assert!(
            err.contains("holding one under credentials.token"),
            "one space before credentials.token: {err}"
        );
        let p = prelude(&yaml, &[], &best_effort()).expect("skips");
        assert!(reason(&p).contains("token"), "{:?}", p.skipped);
        assert!(p.attach_statements.is_empty());
    }

    #[test]
    fn a_hand_built_duckdb_or_ducklake_connection_to_motherduck_is_never_attached() {
        for (kind, path, data_path) in [
            ("duckdb", "md:sales", None),
            ("ducklake", "ducklake:md:meta", None),
            ("ducklake", "DuckLake:md:meta", None),
            ("ducklake", "  ducklake:MD:meta", None),
            ("duckdb", "  md:sales", None),
            ("ducklake", "meta.ducklake", Some("md:files")),
        ] {
            let yaml = with_connection(&format!("  c:\n    type: {kind}\n    path: x.db\n"));
            let mut manifest = load(&yaml).expect("manifest loads");
            let conn = manifest.connections.get_mut("c").expect("declared");
            conn.path = Some(path.into());
            if let Some(data_path) = data_path {
                conn.options.insert("data_path".into(), data_path.into());
            }
            let err = connection_prelude(&manifest, Path::new(PROTOCOL_DIR), &env(&[]), &strict())
                .expect_err("refused")
                .to_string();
            assert!(err.contains("type: motherduck"), "{kind} {path}: {err}");
        }
    }

    #[test]
    fn debug_output_never_shows_a_secret() {
        let yaml = with_connection(
            "  md:\n    type: motherduck\n    database: sales\n  bq:\n    type: bigquery\n    \
             database: proj\n    credentials:\n      service_account_json: BQ_JSON\n",
        );
        let p = prelude(
            &yaml,
            &[
                ("MOTHERDUCK_TOKEN", "mdtok-s3cr3t"),
                ("BQ_JSON", "{\"private_key\": \"bq-s3cr3t\"}"),
            ],
            &strict(),
        )
        .expect("builds");
        assert!(!p.secret_values.is_empty());
        let shown = format!("{p:?}");
        assert!(!shown.contains("s3cr3t"), "{shown}");
        assert!(shown.contains("MOTHERDUCK_TOKEN"), "keeps names: {shown}");

        let temp = PreludeTempFile {
            env_var: "SECRET_FILE".into(),
            contents: "top-s3cr3t".into(),
        };
        let shown_temp = format!("{temp:?}");
        assert!(!shown_temp.contains("s3cr3t"), "{shown_temp}");
        assert!(shown_temp.contains("SECRET_FILE"), "{shown_temp}");
    }

    #[test]
    fn a_motherduck_target_is_written_once_as_md_name() {
        for (fields, target) in [
            ("database: sales", "md:sales"),
            ("path: sales", "md:sales"),
            ("path: md:sales", "md:sales"),
            ("path: MD:sales", "md:sales"),
            ("path: motherduck:sales", "md:sales"),
            ("path: MotherDuck:sales", "md:sales"),
            ("database: md:sales", "md:sales"),
            ("path: \"  \"\n    database: sales", "md:sales"),
            ("path: \" md:sales \"", "md:sales"),
        ] {
            let yaml = with_connection(&format!("  md:\n    type: motherduck\n    {fields}\n"));
            let p = prelude(&yaml, &[("MOTHERDUCK_TOKEN", "tok")], &strict()).expect("builds");
            let attach = attaches(&p);
            assert_eq!(attach.len(), 1, "{fields}: {attach:?}");
            assert!(
                attach[0].starts_with(&format!("ATTACH '{target}' AS")),
                "{fields}: {}",
                attach[0]
            );
        }
    }

    #[test]
    fn a_sqlite_connection_never_loads_httpfs() {
        // Validation refuses a sqlite URL; a hand-built one still gets no httpfs.
        let yaml = with_connection("  crm:\n    type: sqlite\n    path: data/crm.sqlite\n");
        let mut manifest = load(&yaml).expect("manifest loads");
        manifest.connections.get_mut("crm").unwrap().path = Some("https://h/crm.sqlite".into());
        let p = connection_prelude(&manifest, Path::new(PROTOCOL_DIR), &env(&[]), &strict())
            .expect("builds");
        let names: Vec<&str> = p
            .required_extensions
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(names, ["sqlite"]);
        let duck = with_connection("  lake:\n    type: duckdb\n    path: https://h/x.duckdb\n");
        let p = prelude(&duck, &[], &strict()).expect("builds");
        assert!(p.required_extensions.iter().any(|e| e.name == "httpfs"));
    }

    #[test]
    fn a_ducklake_catalogue_attaches_the_same_with_or_without_its_prefix() {
        let mut targets = Vec::new();
        for path in [
            "ducklake:meta.ducklake",
            "DuckLake:meta.ducklake",
            "meta.ducklake",
        ] {
            let yaml = with_connection(&format!("  lake:\n    type: ducklake\n    path: {path}\n"));
            let p = prelude(&yaml, &[], &strict()).expect("builds");
            targets.push(attaches(&p)[0].to_string());
        }
        assert!(
            targets[0].contains("'ducklake:/work/shop/meta.ducklake'"),
            "{targets:?}"
        );
        assert!(targets.iter().all(|t| *t == targets[0]), "{targets:?}");
    }

    #[test]
    fn a_blank_value_counts_as_unset() {
        // A blank MotherDuck token, however it is named, is refused, never attached.
        let md = with_connection("  md:\n    type: motherduck\n    database: sales\n");
        let declared = with_connection(
            "  md:\n    type: motherduck\n    database: sales\n    credentials:\n      \
             token: MD_TOKEN\n",
        );
        for (yaml, var) in [
            (&md, "MOTHERDUCK_TOKEN"),
            (&md, "motherduck_token"),
            (&declared, "MD_TOKEN"),
        ] {
            for blank in ["", "   ", "\t\n"] {
                let err = prelude(yaml, &[(var, blank)], &strict())
                    .expect_err("a blank token is missing")
                    .to_string();
                assert!(err.contains("'md'"), "{var}={blank:?}: {err}");
                if var == "MD_TOKEN" {
                    assert!(err.contains("credentials.token names MD_TOKEN"), "{err}");
                } else {
                    assert!(err.contains("MOTHERDUCK_TOKEN"), "{err}");
                }
                let p = prelude(yaml, &[(var, blank)], &best_effort()).expect("skips");
                assert_eq!(p.skipped.len(), 1, "{var}={blank:?}");
                assert!(p.attach_statements.is_empty() && p.env_vars.is_empty());
            }
        }

        // A blank implicit setting is not set: ARC_SQLITE_PATH, and AWS_REGION falls
        // through to AWS_DEFAULT_REGION.
        let p = prelude(
            &engine_yaml("sqlite"),
            &[("ARC_SQLITE_PATH", " ")],
            &best_effort(),
        )
        .expect("skips");
        assert!(reason(&p).contains("ARC_SQLITE_PATH"), "{:?}", p.skipped);
        let p = prelude(
            &engine_yaml("athena"),
            &[("AWS_REGION", ""), ("AWS_DEFAULT_REGION", "eu-west-1")],
            &best_effort(),
        )
        .expect("builds");
        assert!(p.skipped.is_empty(), "{:?}", p.skipped);
        assert_eq!(p.descriptors[0].options["region"], "eu-west-1");
    }

    #[test]
    fn motherduck_token_from_the_environment_reaches_env_vars_and_secret_values() {
        let yaml = with_connection("  md:\n    type: motherduck\n    database: sales\n");
        for var in ["MOTHERDUCK_TOKEN", "motherduck_token"] {
            let p = prelude(&yaml, &[(var, "envtok")], &strict()).expect("builds");
            assert_eq!(p.env_vars["MOTHERDUCK_TOKEN"], "envtok", "{var}");
            assert_eq!(p.secret_values, ["envtok"], "{var}");
        }
    }

    #[test]
    fn ducklake_scopes_its_s3_secret_to_the_data_path() {
        let yaml = with_connection(
            "  lake:
    type: ducklake
    path: ducklake:meta.ducklake
    options:
      data_path: s3://bucket/lake/
    credentials:
      key_id: LAKE_KEY
      secret: LAKE_SECRET
",
        );
        let p = prelude(
            &yaml,
            &[("LAKE_KEY", "AKLAKE"), ("LAKE_SECRET", "lakesecret")],
            &strict(),
        )
        .expect("builds");
        assert_eq!(
            p.install_statements,
            ["INSTALL ducklake;", "INSTALL httpfs;"]
        );
        assert_eq!(
            p.attach_statements,
            [
                "LOAD ducklake;",
                "LOAD httpfs;",
                "CREATE TEMP SECRET __arc_conn_lake (TYPE s3, KEY_ID 'AKLAKE', \
                 SECRET 'lakesecret', SCOPE 's3://bucket/lake/');",
                "ATTACH 'ducklake:/work/shop/meta.ducklake' AS \"lake\" \
                 (DATA_PATH 's3://bucket/lake/', READ_ONLY);",
            ]
        );
        assert!(p.secret_values.contains(&"lakesecret".to_string()));
    }

    #[test]
    fn ducklake_local_data_path_with_colon_joins_protocol_dir() {
        let yaml = with_connection(
            "  lake:
    type: ducklake
    path: ducklake:meta.ducklake
    options:
      data_path: data/2026:01/
",
        );
        let p = prelude(&yaml, &[], &strict()).expect("builds");
        assert_eq!(
            p.attach_statements,
            [
                "LOAD ducklake;",
                "ATTACH 'ducklake:/work/shop/meta.ducklake' AS \"lake\" \
                 (DATA_PATH '/work/shop/data/2026:01/', READ_ONLY);",
            ]
        );
    }

    #[test]
    fn ducklake_credentials_without_a_remote_data_path_are_refused() {
        let yaml = "name: shop
connections:
  lake_a:
    type: ducklake
    path: a.ducklake
    credentials:
      key_id: A_KEY
      secret: A_SECRET
  lake_b:
    type: ducklake
    path: b.ducklake
    options:
      data_path: data/b
    credentials:
      key_id: B_KEY
      secret: B_SECRET
  lake_c:
    type: ducklake
    path: c.ducklake
    options:
      data_path: file:///x/
    credentials:
      key_id: C_KEY
      secret: C_SECRET
steps:
  - name: a
    sql: a.sql
";
        let vars = [
            ("A_KEY", "ka"),
            ("A_SECRET", "sa"),
            ("B_KEY", "kb"),
            ("B_SECRET", "sb"),
            ("C_KEY", "kc"),
            ("C_SECRET", "sc"),
        ];
        let err = prelude(yaml, &vars, &strict())
            .expect_err("an unscoped S3 secret")
            .to_string();
        assert!(
            err.contains("lake_a") && err.contains("options.data_path"),
            "{err}"
        );
        let p = prelude(yaml, &vars, &best_effort()).expect("skips both");
        let skipped: Vec<_> = p.skipped.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(skipped, ["lake_a", "lake_b", "lake_c"]);
        assert!(p.attach_statements.is_empty() && p.secret_values.is_empty());
    }

    #[test]
    fn mysql_with_and_without_credentials() {
        let block = |creds: &str| {
            with_connection(&format!(
                "  m:\n    type: mysql\n    host: h\n    port: 3306\n    database: app\n    options:\n      ssl_mode: required\n{creds}"
            ))
        };
        let p = prelude(&block(""), &[], &strict()).expect("builds");
        assert_eq!(
            attaches(&p),
            [
                "ATTACH 'host=h port=3306 database=app ssl_mode=required' AS \"m\" \
              (TYPE mysql, READ_ONLY);"
            ]
        );
        let p = prelude(
            &block("    credentials:\n      user: MY_USER\n      password: MY_PWD\n"),
            &[("MY_USER", "u"), ("MY_PWD", "mypw")],
            &strict(),
        )
        .expect("builds");
        assert_eq!(
            p.attach_statements,
            [
                "LOAD mysql;",
                "CREATE TEMP SECRET __arc_conn_m (TYPE mysql, HOST 'h', PORT 3306, \
                 DATABASE 'app', USER 'u', PASSWORD 'mypw', SSL_MODE 'required');",
                "ATTACH '' AS \"m\" (TYPE mysql, SECRET __arc_conn_m, READ_ONLY);",
                "DROP TEMP SECRET __arc_conn_m;",
            ]
        );
        assert_eq!(p.secret_values, ["mypw"]);
    }

    #[test]
    fn snowflake_key_pair_and_oauth_secrets() {
        let block = |creds: &str| {
            with_connection(&format!(
                "  sf:\n    type: snowflake\n    host: acct\n    credentials:\n      user: SF_USER\n{creds}"
            ))
        };
        let p = prelude(
            &block("      private_key: SF_KEY\n      private_key_password: SF_PASS\n"),
            &[("SF_USER", "u"), ("SF_KEY", "-----KEY"), ("SF_PASS", "pp")],
            &strict(),
        )
        .expect("builds");
        assert_eq!(
            p.attach_statements[1],
            "CREATE TEMP SECRET __arc_conn_sf (TYPE snowflake, ACCOUNT 'acct', USER 'u', \
             AUTH_TYPE 'key_pair', PRIVATE_KEY '-----KEY', PRIVATE_KEY_PASSPHRASE 'pp');"
        );
        assert_eq!(p.secret_values, ["-----KEY", "pp"]);

        let p = prelude(
            &block("      token: SF_TOKEN\n"),
            &[("SF_USER", "u"), ("SF_TOKEN", "oauthtok")],
            &strict(),
        )
        .expect("builds");
        assert_eq!(
            p.attach_statements[1],
            "CREATE TEMP SECRET __arc_conn_sf (TYPE snowflake, ACCOUNT 'acct', USER 'u', \
             AUTH_TYPE 'oauth', TOKEN 'oauthtok');"
        );
    }

    #[test]
    fn two_exclusive_credential_slots_are_refused() {
        let yaml = with_connection(
            "  pg:\n    type: postgres\n    credentials:\n      password: PW\n      oauth_token: TOK\n",
        );
        let err = prelude(&yaml, &[("PW", "a"), ("TOK", "b")], &strict())
            .expect_err("both slots")
            .to_string();
        assert!(
            err.contains("password and oauth_token") && err.contains("only one"),
            "{err}"
        );
    }

    #[test]
    fn two_connections_needing_one_process_variable_differently_are_refused() {
        let yaml = "name: shop
connections:
  md_a:
    type: motherduck
    database: a
    credentials:
      token: TOKEN_A
  md_b:
    type: motherduck
    database: b
    credentials:
      token: TOKEN_B
steps:
  - name: a
    sql: a.sql
";
        let vars = [("TOKEN_A", "tok-alpha"), ("TOKEN_B", "tok-beta")];
        let err = prelude(yaml, &vars, &strict())
            .expect_err("conflict")
            .to_string();
        assert!(
            err.contains("md_b") && err.contains("MOTHERDUCK_TOKEN"),
            "{err}"
        );
        assert!(!err.contains("tok-"), "never echoes a token: {err}");
        let p = prelude(yaml, &vars, &best_effort()).expect("skips the second");
        assert_eq!(p.skipped[0].name, "md_b");
        assert_eq!(p.env_vars["MOTHERDUCK_TOKEN"], "tok-alpha");
    }

    #[test]
    fn implicit_postgres_passes_ambient_environment_to_the_process() {
        let p = prelude(
            &engine_yaml("postgres"),
            &[("PGPASSWORD", "pgsecret"), ("PGHOST", "db"), ("HOME", "/h")],
            &strict(),
        )
        .expect("builds");
        assert_eq!(p.env_vars["PGPASSWORD"], "pgsecret");
        assert_eq!(p.env_vars["PGHOST"], "db");
        assert!(!p.env_vars.contains_key("HOME"), "only known variables");
        assert_eq!(p.secret_values, ["pgsecret"], "PGHOST is no secret");
    }

    #[test]
    fn declared_connections_do_not_copy_ambient_environment() {
        let yaml = with_connection("  pg:\n    type: postgres\n");
        let p = prelude(&yaml, &[("PGPASSWORD", "pgsecret")], &strict()).expect("builds");
        assert!(p.env_vars.is_empty() && p.secret_values.is_empty());
    }

    #[test]
    fn implicit_bigquery_snowflake_athena_and_redshift() {
        let p = prelude(
            &engine_yaml("bigquery"),
            &[
                ("GOOGLE_CLOUD_PROJECT", "proj"),
                ("GOOGLE_APPLICATION_CREDENTIALS", "/tmp/wif.json"),
            ],
            &strict(),
        )
        .expect("builds");
        assert_eq!(
            attaches(&p),
            ["ATTACH 'project=proj' AS \"_engine\" (TYPE bigquery, READ_ONLY);"]
        );
        // Implicit `engine: bigquery` passes GOOGLE_APPLICATION_CREDENTIALS via env so
        // application default credentials (including workload identity federation and
        // authorized_user files, not only service-account keys) work as before.
        assert_eq!(
            p.env_vars
                .get("GOOGLE_APPLICATION_CREDENTIALS")
                .map(String::as_str),
            Some("/tmp/wif.json")
        );
        assert!(
            p.attach_statements
                .iter()
                .all(|s| !s.contains("SERVICE_ACCOUNT_PATH")),
            "implicit bigquery should not force SERVICE_ACCOUNT_PATH secret: {:?}",
            p.attach_statements
        );
        let err = prelude(&engine_yaml("bigquery"), &[], &strict())
            .expect_err("no project")
            .to_string();
        assert!(err.contains("GOOGLE_CLOUD_PROJECT"), "{err}");

        let p = prelude(
            &engine_yaml("snowflake"),
            &[("SNOWFLAKE_ACCOUNT", "acct"), ("SNOWFLAKE_PASSWORD", "pw")],
            &strict(),
        )
        .expect("builds");
        assert_eq!(
            p.attach_statements[1],
            "CREATE TEMP SECRET __arc_conn__engine (TYPE snowflake, ACCOUNT 'acct', \
             PASSWORD 'pw');"
        );

        let p = prelude(
            &engine_yaml("athena"),
            &[
                ("AWS_REGION", "eu-west-1"),
                ("ARC_ATHENA_WORKGROUP", "wg"),
                ("AWS_PROFILE", "dev"),
            ],
            &strict(),
        )
        .expect("builds");
        assert!(
            p.attach_statements.contains(
                &"CREATE TEMP SECRET __arc_conn__engine (TYPE aws, PROVIDER credential_chain, \
              REGION 'eu-west-1');"
                    .to_string()
            )
        );
        assert_eq!(
            attaches(&p),
            [
                "ATTACH '' AS \"_engine\" (TYPE athena, SECRET __arc_conn__engine, \
              WORKGROUP 'wg', READ_ONLY);"
            ]
        );
        assert_eq!(p.env_vars["AWS_PROFILE"], "dev");
        let err = prelude(&engine_yaml("athena"), &[], &strict())
            .expect_err("no region")
            .to_string();
        assert!(err.contains("AWS_REGION"), "{err}");

        let p = prelude(
            &engine_yaml("redshift"),
            &[
                ("AWS_DEFAULT_REGION", "us-east-1"),
                ("ARC_REDSHIFT_TARGET", "wg/dev"),
            ],
            &strict(),
        )
        .expect("builds");
        assert_eq!(
            attaches(&p),
            ["ATTACH 'wg/dev' AS \"_engine\" (TYPE redshift, SECRET __arc_conn__engine);"]
        );
        let err = prelude(
            &engine_yaml("redshift"),
            &[("AWS_REGION", "us-east-1")],
            &strict(),
        )
        .expect_err("no target")
        .to_string();
        assert!(err.contains("ARC_REDSHIFT_TARGET"), "{err}");
    }

    #[test]
    fn best_effort_skips_an_implicit_connection_missing_a_setting() {
        let p = prelude(&engine_yaml("sqlite"), &[], &best_effort()).expect("skips");
        assert_eq!(p.skipped[0].name, IMPLICIT_ENGINE_ALIAS);
        assert!(reason(&p).contains("ARC_SQLITE_PATH"), "{:?}", p.skipped);
        assert_eq!(p.descriptors.len(), 1, "still described");
    }

    #[test]
    fn implicit_snowflake_picks_one_sign_in_by_precedence() {
        let all = [
            ("SNOWFLAKE_ACCOUNT", "acct"),
            ("SNOWFLAKE_PASSWORD", "pw"),
            ("SNOWFLAKE_TOKEN", "tok"),
            ("SNOWFLAKE_PRIVATE_KEY", "key"),
        ];
        let secret = |vars: &[(&str, &str)]| {
            prelude(&engine_yaml("snowflake"), vars, &strict())
                .expect("builds")
                .attach_statements[1]
                .clone()
        };
        assert!(secret(&all).contains("PRIVATE_KEY 'key'"));
        assert!(!secret(&all).contains("'pw'") && !secret(&all).contains("'tok'"));
        assert!(secret(&all[..3]).contains("TOKEN 'tok'"));
        assert!(secret(&all[..2]).contains("PASSWORD 'pw'"));
        // No sign-in reaches the process environment; the chosen one is still a secret.
        let p = prelude(&engine_yaml("snowflake"), &all, &strict()).expect("builds");
        for var in [
            "SNOWFLAKE_PASSWORD",
            "SNOWFLAKE_PRIVATE_KEY",
            "SNOWFLAKE_TOKEN",
        ] {
            assert!(!p.env_vars.contains_key(var), "{var} in {:?}", p.env_vars);
        }
        assert!(p.secret_values.contains(&"key".to_string()));
        assert!(!p.secret_values.iter().any(|v| v == "pw" || v == "tok"));
    }

    #[test]
    fn redshift_descriptor_reports_how_the_handle_is_attached() {
        let yaml = with_connection("  rs:\n    type: redshift\n    path: c/dev\n");
        for options in [
            strict(),
            PreludeOptions {
                force_read_only: true,
                ..strict()
            },
        ] {
            let p = prelude(&yaml, &[("AWS_REGION", "x")], &options).expect("builds");
            assert!(
                !p.descriptors[0].read_only,
                "a Redshift handle is never READ_ONLY (force: {})",
                options.force_read_only
            );
        }
    }

    #[test]
    fn conninfo_quotes_values_holding_whitespace_or_control_characters() {
        for (db, quoted) in [
            // The libpq quotes are doubled again inside the SQL literal.
            ("my db", "dbname=''my db''"),
            ("a\nb", "dbname=''a\nb''"),
        ] {
            let yaml = with_connection(&format!(
                "  pg:\n    type: postgres\n    database: {:?}\n",
                db
            ));
            let p = prelude(&yaml, &[], &strict()).expect("builds");
            assert_eq!(
                attaches(&p),
                [format!(
                    "ATTACH '{quoted}' AS \"pg\" (TYPE postgres, READ_ONLY);"
                )]
            );
        }
    }

    #[test]
    fn statement_timeout_reaches_postgres_connection_strings_and_not_mysql() {
        let within = |yaml: &str, vars: &[(&str, &str)], ms: Option<u64>| {
            let manifest = load(yaml).expect("manifest loads");
            connection_prelude_within(
                &manifest,
                Path::new(PROTOCOL_DIR),
                &env(vars),
                &strict(),
                PostgresSession {
                    statement_timeout_ms: ms,
                    application_name: None,
                },
            )
            .expect("builds")
        };

        // Postgres with ambient auth: carries the limit when asked, and not when none is given.
        let pg_ambient = with_connection(
            "  app_db:\n    type: postgres\n    host: db.internal\n    port: 5432\n    \
             database: app\n    options:\n      sslmode: require\n",
        );
        let p = within(&pg_ambient, &[], Some(3_000));
        assert_eq!(
            attaches(&p),
            [
                "ATTACH 'host=db.internal port=5432 dbname=app sslmode=require \
                 options=''-c statement_timeout=3000''' AS \"app_db\" (TYPE postgres, READ_ONLY);"
            ]
        );
        let p = within(&pg_ambient, &[], None);
        assert_eq!(
            attaches(&p),
            [
                "ATTACH 'host=db.internal port=5432 dbname=app sslmode=require' \
                 AS \"app_db\" (TYPE postgres, READ_ONLY);"
            ]
        );

        // Postgres with credentials: credentials stay in the secret while the limit rides in ATTACH.
        let pg_creds_vars = [("PG_USER", "analyst"), ("PG_PASSWORD", "pw")];
        let p = within(POSTGRES_WITH_CREDENTIALS, &pg_creds_vars, Some(3_000));
        assert_eq!(
            attaches(&p),
            [
                "ATTACH 'options=''-c statement_timeout=3000''' AS \"app_db\" \
                 (TYPE postgres, SECRET __arc_conn_app_db, READ_ONLY);"
            ]
        );
        let p = within(POSTGRES_WITH_CREDENTIALS, &pg_creds_vars, None);
        assert_eq!(
            attaches(&p),
            ["ATTACH '' AS \"app_db\" (TYPE postgres, SECRET __arc_conn_app_db, READ_ONLY);"]
        );

        // MySQL never receives PostgreSQL's statement_timeout option, with or without credentials.
        let mysql_ambient = with_connection(
            "  m:\n    type: mysql\n    host: h\n    port: 3306\n    database: app\n",
        );
        let p = within(&mysql_ambient, &[], Some(3_000));
        assert_eq!(
            attaches(&p),
            ["ATTACH 'host=h port=3306 database=app' AS \"m\" (TYPE mysql, READ_ONLY);"]
        );
        let mysql_creds = with_connection(
            "  m:\n    type: mysql\n    host: h\n    port: 3306\n    database: app\n    \
             credentials:\n      user: MY_USER\n      password: MY_PWD\n",
        );
        let p = within(
            &mysql_creds,
            &[("MY_USER", "u"), ("MY_PWD", "mypw")],
            Some(3_000),
        );
        assert_eq!(
            attaches(&p),
            ["ATTACH '' AS \"m\" (TYPE mysql, SECRET __arc_conn_m, READ_ONLY);"]
        );
    }

    #[test]
    fn httpfs_and_aws_are_required_and_their_absence_skips_offline() {
        let yaml = with_connection("  remote:\n    type: duckdb\n    path: s3://bucket/x.duckdb\n");
        let p = prelude(&yaml, &[], &strict()).expect("builds");
        let required: Vec<_> = p
            .required_extensions
            .iter()
            .map(|r| (r.name.as_str(), r.repository.as_str()))
            .collect();
        assert_eq!(required, [("httpfs", "core")]);

        let offline = PreludeOptions {
            mode: PreludeMode::BestEffort,
            include_install: false,
            installed_extensions: Some(BTreeSet::from(["athena".to_string()])),
            ..strict()
        };
        let athena = with_connection("  ath:\n    type: athena\n");
        let p = prelude(&athena, &[], &offline).expect("skips");
        assert!(reason(&p).contains("aws extension"), "{:?}", p.skipped);
        let p = prelude(&yaml, &[], &offline).expect("skips");
        assert!(reason(&p).contains("httpfs"), "{:?}", p.skipped);
    }

    #[test]
    fn mssql_prelude_builds_secret_options_and_community_install() {
        let yaml = with_connection(
            "  sqlsrv:\n    type: mssql\n    host: 127.0.0.1\n    port: 14333\n    \
             database: arc_test\n    schema: sales\n    options:\n      encrypt: \"true\"\n      \
             trust_server_certificate: \"true\"\n    credentials:\n      user: MS_USER\n      \
             password: MS_PW\n",
        );
        if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
            let err = prelude(
                &yaml,
                &[("MS_USER", "arc"), ("MS_PW", "s3cr'et")],
                &strict(),
            )
            .expect_err("Intel Mac must refuse mssql")
            .to_string();
            assert!(err.contains("Apple silicon"), "{err}");
            return;
        }
        let p = prelude(
            &yaml,
            &[("MS_USER", "arc"), ("MS_PW", "s3cr'et")],
            &strict(),
        )
        .expect("builds");
        assert_eq!(p.install_statements, ["INSTALL mssql FROM community;"]);
        assert_eq!(
            p.required_extensions
                .iter()
                .map(|r| (r.name.as_str(), r.repository.as_str()))
                .collect::<Vec<_>>(),
            [("mssql", "community")]
        );
        assert_eq!(p.attach_statements[0], "LOAD mssql;");
        assert_eq!(p.attach_statements[1], "SET mssql_query_timeout = 0;");
        assert!(
            p.attach_statements[2].contains("TYPE mssql")
                && p.attach_statements[2].contains("HOST '127.0.0.1'")
                && p.attach_statements[2].contains("PORT 14333")
                && p.attach_statements[2].contains("DATABASE 'arc_test'")
                && p.attach_statements[2].contains("USER 'arc'")
                && p.attach_statements[2].contains("PASSWORD 's3cr''et'")
                && p.attach_statements[2].contains("USE_ENCRYPT true")
                && p.attach_statements[2].contains("TRUST_SERVER_CERTIFICATE true")
                && p.attach_statements[2].contains("DEFAULT_SCHEMA 'sales'")
                && p.attach_statements[2].contains("SCHEMA_FILTER '^sales$'"),
            "{}",
            p.attach_statements[2]
        );
        assert_eq!(
            p.attach_statements[3],
            "ATTACH '' AS \"sqlsrv\" (TYPE mssql, SECRET __arc_conn_sqlsrv, READ_ONLY);"
        );
        assert_eq!(
            p.attach_statements[4],
            "DROP TEMP SECRET __arc_conn_sqlsrv;"
        );
        assert_eq!(p.secret_values, ["s3cr'et"]);

        let manifest = load(&yaml).expect("manifest loads");
        let bounded = connection_prelude_within(
            &manifest,
            Path::new(PROTOCOL_DIR),
            &env(&[("MS_USER", "arc"), ("MS_PW", "s3cr'et")]),
            &strict(),
            PostgresSession {
                statement_timeout_ms: Some(4_000),
                application_name: None,
            },
        )
        .expect("builds bounded prelude");
        assert_eq!(bounded.attach_statements[0], "LOAD mssql;");
        assert_eq!(
            bounded.attach_statements[1],
            "SET mssql_connection_timeout = 4;"
        );
        assert_eq!(
            bounded.attach_statements[2],
            "SET mssql_attach_validation_timeout = 4;"
        );
        assert_eq!(bounded.attach_statements[3], "SET mssql_query_timeout = 4;");

        let unset_err = prelude(&yaml, &[("MS_USER", "arc")], &strict())
            .expect_err("unset MS_PW must fail")
            .to_string();
        assert!(
            unset_err.contains("MS_PW") && !unset_err.contains("ambient auth"),
            "{unset_err}"
        );

        let no_creds = with_connection(
            "  sqlsrv:\n    type: mssql\n    host: 127.0.0.1\n    database: arc_test\n",
        );
        let err = prelude(&no_creds, &[], &strict())
            .expect_err("mssql without credentials must be refused")
            .to_string();
        assert!(
            err.contains("credentials.user") && err.contains("credentials.password"),
            "{err}"
        );
    }

    #[test]
    fn databricks_prelude_takes_one_way_to_sign_in_and_drops_its_secret() {
        let with = |credentials: &str| {
            with_connection(&format!(
                "  dbx:\n    type: databricks\n    host: https://shop.cloud.databricks.com\n    \
                 database: sales\n    schema: shop\n    options:\n      warehouse_id: abc123\n{credentials}"
            ))
        };
        let token = with("    credentials:\n      token: DBX_TOKEN\n");
        let vars = [
            ("DBX_TOKEN", "t'ok"),
            ("DBX_ID", "app-id"),
            ("DBX_SECRET", "s3cret"),
        ];
        if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
            let err = prelude(&token, &vars, &strict()).unwrap_err().to_string();
            assert!(err.contains("Apple silicon"), "{err}");
            return;
        }
        let p = prelude(&token, &vars, &strict()).expect("builds");
        assert_eq!(p.install_statements, ["INSTALL databricks FROM community;"]);
        // Linux also names its file of trusted certificates.
        let but_certificates = |p: &ConnectionPrelude| -> Vec<String> {
            p.attach_statements
                .iter()
                .filter(|statement| !statement.starts_with("SET dbx_ca_cert"))
                .cloned()
                .collect()
        };
        assert_eq!(
            but_certificates(&p),
            [
                "LOAD databricks;",
                "CREATE TEMP SECRET __arc_conn_dbx (TYPE databricks, \
                 HOST 'shop.cloud.databricks.com', WAREHOUSE_ID 'abc123', TOKEN 't''ok');",
                "ATTACH 'sales' AS \"dbx\" (TYPE databricks, SECRET __arc_conn_dbx, \
                 SCHEMA 'shop', READ_ONLY);",
                "DROP TEMP SECRET __arc_conn_dbx;",
            ]
        );
        assert_eq!(p.secret_values, ["t'ok"]);

        let client =
            with("    credentials:\n      client_id: DBX_ID\n      client_secret: DBX_SECRET\n");
        let p = prelude(&client, &vars, &strict()).expect("builds");
        assert!(
            but_certificates(&p)[1].contains("CLIENT_ID 'app-id', CLIENT_SECRET 's3cret'"),
            "{:?}",
            p.attach_statements
        );
        assert_eq!(p.secret_values, ["s3cret"]);

        // Browsing bounds each statement; a run leaves that to the step's own limit.
        let bounded = connection_prelude_within(
            &load(&token).unwrap(),
            Path::new(PROTOCOL_DIR),
            &env(&vars),
            &strict(),
            PostgresSession {
                statement_timeout_ms: Some(14_000),
                application_name: None,
            },
        )
        .expect("builds");
        assert_eq!(
            but_certificates(&bounded)[1],
            "SET dbx_statement_timeout_ms = 4000;"
        );
        assert_eq!(
            databricks_statement_timeout(3_000),
            "SET dbx_statement_timeout_ms = 1;",
            "nought would be no limit at all"
        );

        for credentials in [
            "",
            "    credentials:\n      client_id: DBX_ID\n",
            "    credentials:\n      token: DBX_TOKEN\n      client_id: DBX_ID\n      \
             client_secret: DBX_SECRET\n",
        ] {
            let err = prelude(&with(credentials), &vars, &strict())
                .expect_err("refused")
                .to_string();
            assert!(err.contains("credentials."), "{credentials}: {err}");
        }
        let unset = prelude(&token, &[], &strict()).unwrap_err().to_string();
        assert!(
            unset.contains("DBX_TOKEN") && !unset.contains("ambient auth"),
            "{unset}"
        );
    }

    #[test]
    fn databricks_is_given_the_systems_certificates_on_linux() {
        let named = env(&[("SSL_CERT_FILE", "/work/corp.pem")]);
        let none = env(&[]);
        let red_hat = |path: &Path| path == Path::new("/etc/pki/tls/certs/ca-bundle.crt");
        for (env, linux, found) in [
            (&none, true, Some("/etc/pki/tls/certs/ca-bundle.crt")),
            (&none, false, None),
            (&named, true, Some("/work/corp.pem")),
            (&named, false, Some("/work/corp.pem")),
        ] {
            assert_eq!(ca_bundle(env, linux, red_hat).as_deref(), found);
        }
        assert_eq!(ca_bundle(&none, true, |_| false), None);
    }
}
