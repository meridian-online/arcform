//! Named connections to databases other than the Protocol's own: the schema a
//! manifest's `connections:` block is read into, and the rules that block must meet.
//!
//! A connection holds no secret. Its non-secret settings sit in the manifest; each
//! credential slot names the environment variable that holds the value, which a run
//! reads from `dotenv:` and the process environment. This module is pure: it opens no
//! database, reads no environment and writes nothing.
//!
//! It also builds the session prelude: the SQL, environment and temp-file contents a
//! DuckDB process runs first to reach those connections, from an environment its caller
//! resolves and passes in.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::contract::is_secret_key;
use crate::error::{Error, Result};
use crate::manifest::{Manifest, Step, check_protocol_name};

/// The kind of database a connection reaches, which decides the DuckDB extension that
/// runs it, the credential slots it takes and the dialect its own SQL is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionType {
    Postgres,
    Mysql,
    Sqlite,
    Duckdb,
    Ducklake,
    Motherduck,
    Bigquery,
    Snowflake,
    Athena,
    Redshift,
}

/// One entry of `connections:`. It holds no secret: `credentials:` maps each logical
/// slot to the name of an environment variable, and a field that would hold a secret
/// is refused as unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    /// The kind of database. Written as `type:`.
    #[serde(rename = "type")]
    pub r#type: ConnectionType,
    /// The server's host name, where the type has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The server's port, where the type has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// The database (or project, or catalogue) to attach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// The schema to attach, where the type filters by one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// The file or location: the database file of a `sqlite`, `duckdb` or `ducklake`
    /// connection (relative to the Protocol's folder, or absolute), or a MotherDuck
    /// target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Whether the connection is attached read-only. Unset means read-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    /// Non-secret settings for the type's DuckDB extension, from a short allowlist per type.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, String>,
    /// Credential slot to the name of the environment variable holding its value.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub credentials: BTreeMap<String, String>,
}

/// Names DuckDB uses for its own catalogues, which a connection cannot take.
const RESERVED_NAMES: [&str; 4] = ["memory", "temp", "system", "main"];

impl ConnectionType {
    /// The type an `engine:` name stands for, in any case, or `None` for a name that is
    /// no connection type. `postgresql` is `postgres` and `sqlite3` is `sqlite`.
    pub fn from_engine_name(name: &str) -> Option<Self> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "postgres" | "postgresql" => Self::Postgres,
            "mysql" => Self::Mysql,
            "sqlite" | "sqlite3" => Self::Sqlite,
            "duckdb" => Self::Duckdb,
            "ducklake" => Self::Ducklake,
            "motherduck" => Self::Motherduck,
            "bigquery" => Self::Bigquery,
            "snowflake" => Self::Snowflake,
            "athena" => Self::Athena,
            "redshift" => Self::Redshift,
            _ => return None,
        })
    }

    /// The name the type is written as in `type:`.
    pub fn canonical_name(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Mysql => "mysql",
            Self::Sqlite => "sqlite",
            Self::Duckdb => "duckdb",
            Self::Ducklake => "ducklake",
            Self::Motherduck => "motherduck",
            Self::Bigquery => "bigquery",
            Self::Snowflake => "snowflake",
            Self::Athena => "athena",
            Self::Redshift => "redshift",
        }
    }

    /// The SQL dialect a query sent to this type's own engine is read in. DuckDB-backed
    /// types read as DuckDB; a type with no parser dialect of its own reads as `generic`.
    pub fn dialect_name(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Mysql => "mysql",
            Self::Sqlite => "sqlite",
            Self::Duckdb | Self::Ducklake | Self::Motherduck => "duckdb",
            Self::Bigquery => "bigquery",
            Self::Snowflake => "snowflake",
            Self::Redshift => "redshift",
            Self::Athena => "generic",
        }
    }

    /// Whether a connection of this type with `path` reads a file on this machine, which
    /// the asset graph then tracks as a file. A `sqlite` connection always does; a
    /// `duckdb` or `ducklake` one does when its path names no URL or other scheme.
    pub fn is_local_file(&self, path: Option<&str>) -> bool {
        match self {
            Self::Sqlite => true,
            Self::Duckdb | Self::Ducklake => path.is_some_and(|p| {
                let p = p.trim();
                !p.is_empty() && (is_windows_path(p) || !p.contains(':'))
            }),
            _ => false,
        }
    }

    /// The credential slots a connection of this type may name.
    pub(crate) fn credential_slots(self) -> &'static [&'static str] {
        match self {
            Self::Postgres => &["user", "password", "oauth_token"],
            Self::Mysql => &["user", "password"],
            Self::Sqlite | Self::Duckdb => &[],
            Self::Ducklake | Self::Athena | Self::Redshift => {
                &["key_id", "secret", "session_token"]
            }
            Self::Motherduck => &["token"],
            Self::Bigquery => &["service_account_path", "service_account_json"],
            Self::Snowflake => &[
                "user",
                "password",
                "private_key",
                "private_key_password",
                "token",
            ],
        }
    }

    /// The non-secret `options:` keys a connection of this type may set. Short on
    /// purpose: a key joins only once the type's DuckDB extension is known to take it
    /// as a plain setting.
    pub(crate) fn option_keys(self) -> &'static [&'static str] {
        match self {
            Self::Postgres => &["sslmode", "connect_timeout"],
            Self::Mysql => &["ssl_mode", "ssl_ca"],
            Self::Sqlite | Self::Duckdb | Self::Motherduck => &[],
            Self::Ducklake => &["data_path"],
            Self::Bigquery => &["billing_project"],
            Self::Snowflake => &["warehouse", "role"],
            Self::Athena => &["workgroup", "region"],
            Self::Redshift => &["region"],
        }
    }
}

/// A Windows drive path (`C:\data\x.db`), whose colon is not a URL scheme.
fn is_windows_path(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// Whether `name` is a valid environment variable name, `[A-Za-z_][A-Za-z0-9_]*`.
fn is_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whether a free-text field carries a secret inline: login details before the host
/// (`//user:pw@host`, or `user:pw@host` as a host), or a `key=value` pair, in a query
/// string or a connection string, whose key looks like a secret. Narrow on purpose:
/// plain URLs, `md:name`, file paths and host names pass.
fn holds_inline_secret(value: &str) -> bool {
    if let Some((_, rest)) = value.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.contains('@') {
            return true;
        }
    } else if !value.contains(['/', '\\']) && value.contains('@') {
        return true;
    }
    value
        .split([' ', '\t', '&', ';', '?'])
        .filter_map(|pair| pair.split_once('='))
        .any(|(key, _)| is_secret_key(key))
}

fn refuse(message: String) -> Error {
    Error::ManifestValidation(message)
}

/// Check the manifest's `connections:` block and every step's `connection:`.
pub(crate) fn validate_connections(manifest: &Manifest) -> Result<()> {
    for (name, conn) in &manifest.connections {
        validate_connection(manifest, name, conn)?;
    }

    for step in &manifest.steps {
        validate_step_connection(manifest, step, &format!("step '{}'", step.name))?;
    }
    let hooks = [
        ("hooks.on_init", &manifest.hooks.on_init),
        ("hooks.on_success", &manifest.hooks.on_success),
        ("hooks.on_failure", &manifest.hooks.on_failure),
        ("hooks.on_exit", &manifest.hooks.on_exit),
    ];
    for (label, hook) in hooks {
        if let Some(hook) = hook
            && hook.connection.is_some()
        {
            return Err(refuse(format!(
                "{label}: a lifecycle hook cannot take connection:; a hook runs on the \
                 Protocol's own database, so remove it"
            )));
        }
    }
    Ok(())
}

fn validate_step_connection(manifest: &Manifest, step: &Step, label: &str) -> Result<()> {
    let Some(name) = step.connection.as_deref() else {
        return Ok(());
    };
    if step.op.is_some() || step.command.is_some() {
        let kind = if step.op.is_some() { "op" } else { "command" };
        return Err(refuse(format!(
            "{label}: connection: is for a sql, check or measure step; \
             remove it from this {kind} step"
        )));
    }
    if !manifest.connections.contains_key(name) {
        return Err(refuse(format!(
            "{label}: connection '{name}' is not declared under connections:; declare it \
             there or name one that is"
        )));
    }
    Ok(())
}

fn validate_connection(manifest: &Manifest, name: &str, conn: &Connection) -> Result<()> {
    let at = format!("connections.{name}");
    if check_protocol_name(name).is_err() {
        return Err(refuse(format!(
            "{at}: a connection's name must match [a-z][a-z0-9_]*: a lowercase letter, then \
             lowercase letters, digits or underscores"
        )));
    }
    if RESERVED_NAMES.contains(&name) || name == manifest.name {
        return Err(refuse(format!(
            "{at}: '{name}' is a name DuckDB or this Protocol already uses for a database; \
             choose another name for the connection"
        )));
    }

    let kind = conn.r#type;
    // A file-backed connection takes no credentials at all: say that once, before the
    // slot check would name a slot it never had.
    if matches!(kind, ConnectionType::Sqlite | ConnectionType::Duckdb)
        && !conn.credentials.is_empty()
    {
        return Err(refuse(format!(
            "{at}: a {} connection reads a file and takes no credentials; remove it",
            kind.canonical_name()
        )));
    }
    for (field, value) in [
        ("host", &conn.host),
        ("database", &conn.database),
        ("schema", &conn.schema),
        ("path", &conn.path),
    ] {
        if value.as_deref().is_some_and(holds_inline_secret) {
            return Err(refuse(format!(
                "{at}.{field}: the value carries a password, token or login; keep it out of \
                 the manifest and name an environment variable under credentials: instead"
            )));
        }
    }
    for (slot, var) in &conn.credentials {
        if !kind.credential_slots().contains(&slot.as_str()) {
            let allowed = if kind.credential_slots().is_empty() {
                "it takes none".to_string()
            } else {
                format!("it takes {}", kind.credential_slots().join(", "))
            };
            return Err(refuse(format!(
                "{at}.credentials.{slot}: a {} connection has no '{slot}' slot; {allowed}",
                kind.canonical_name()
            )));
        }
        if !is_env_var_name(var) {
            return Err(refuse(format!(
                "{at}.credentials.{slot}: the value must be the name of an environment \
                 variable (letters, digits and underscores), never the secret itself"
            )));
        }
    }
    for key in conn.options.keys() {
        if is_secret_key(key) {
            return Err(refuse(format!(
                "{at}.options.{key}: an option that looks like a secret cannot sit in the \
                 manifest; name an environment variable under credentials: instead"
            )));
        }
        if !kind.option_keys().contains(&key.as_str()) {
            let allowed = if kind.option_keys().is_empty() {
                "it takes none".to_string()
            } else {
                format!("it takes {}", kind.option_keys().join(", "))
            };
            return Err(refuse(format!(
                "{at}.options.{key}: a {} connection has no '{key}' option; {allowed}",
                kind.canonical_name()
            )));
        }
    }

    let blank = |value: &Option<String>| value.as_deref().is_none_or(|v| v.trim().is_empty());
    match kind {
        ConnectionType::Sqlite | ConnectionType::Duckdb => {
            let type_name = kind.canonical_name();
            if blank(&conn.path) {
                return Err(refuse(format!(
                    "{at}: a {type_name} connection needs path: the database file"
                )));
            }
            for (set, field) in [(conn.host.is_some(), "host"), (conn.port.is_some(), "port")] {
                if set {
                    return Err(refuse(format!(
                        "{at}: a {type_name} connection reads a file and takes no {field}; \
                         remove it"
                    )));
                }
            }
        }
        ConnectionType::Motherduck => {
            if blank(&conn.database) && blank(&conn.path) {
                return Err(refuse(format!(
                    "{at}: a motherduck connection needs database: or path: to say which \
                     database to attach"
                )));
            }
        }
        _ => {}
    }
    Ok(())
}

// ---------------------------------------------------------------- the session prelude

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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreludeTempFile {
    /// Env var to bind to the written temp file path (for example
    /// `GOOGLE_APPLICATION_CREDENTIALS`).
    pub env_var: String,
    /// File contents (for example raw BigQuery service-account JSON); callers write with
    /// mode 0600 inside their temp dir.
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
/// so every process that reads an attached catalogue runs this first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionPrelude {
    /// Extension repository + `INSTALL` statements (empty when `include_install == false`
    /// or all required extensions are statically linked).
    pub install_statements: Vec<String>,
    /// `LOAD`, `CREATE TEMP SECRET`, and `ATTACH` statements, in manifest connection order.
    pub attach_statements: Vec<String>,
    /// Environment variables callers must inject into the DuckDB process (for example
    /// `MOTHERDUCK_TOKEN`, `GOOGLE_APPLICATION_CREDENTIALS`).
    pub env_vars: BTreeMap<String, String>,
    /// Temp files callers must materialise at mode 0600 before running the prelude (for
    /// example raw BigQuery `service_account_json`).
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

/// The DuckDB extension a connection type runs on.
struct ExtensionSpec {
    name: &'static str,
    repository: &'static str,
    min_duckdb: Option<&'static str>,
    /// Every name DuckDB may list it under in `duckdb_extensions()`.
    aliases: &'static [&'static str],
}

fn extension_for(kind: ConnectionType) -> Option<ExtensionSpec> {
    let spec = |name, repository, min_duckdb, aliases| {
        Some(ExtensionSpec {
            name,
            repository,
            min_duckdb,
            aliases,
        })
    };
    match kind {
        ConnectionType::Duckdb => None,
        ConnectionType::Postgres => {
            spec("postgres", "core", None, &["postgres", "postgres_scanner"])
        }
        ConnectionType::Mysql => spec("mysql", "core", None, &["mysql", "mysql_scanner"]),
        ConnectionType::Sqlite => spec(
            "sqlite",
            "core",
            None,
            &["sqlite", "sqlite_scanner", "sqlite3"],
        ),
        ConnectionType::Ducklake => spec("ducklake", "core", None, &["ducklake"]),
        ConnectionType::Motherduck => spec("motherduck", "core", None, &["motherduck"]),
        ConnectionType::Bigquery => spec("bigquery", "community", None, &["bigquery"]),
        ConnectionType::Snowflake => spec("snowflake", "community", None, &["snowflake"]),
        ConnectionType::Athena => spec("athena", "aws", Some("2.0.1"), &["athena"]),
        ConnectionType::Redshift => spec("redshift", "aws", Some("2.0.1"), &["redshift"]),
    }
}

/// The environment variables whose values a connection of `conn_type` may take from the
/// process when the manifest names none, which a run must treat as secrets.
// Wired into run-record redaction by the runner; until then only the tests read it.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn ambient_secret_env_vars(conn_type: ConnectionType) -> &'static [&'static str] {
    match conn_type {
        ConnectionType::Postgres => &["PGPASSWORD", "PGOAUTHTOKEN"],
        ConnectionType::Mysql => &["MYSQL_PWD"],
        ConnectionType::Motherduck => &["MOTHERDUCK_TOKEN"],
        ConnectionType::Snowflake => &[
            "SNOWFLAKE_PASSWORD",
            "SNOWFLAKE_PRIVATE_KEY",
            "SNOWFLAKE_TOKEN",
        ],
        ConnectionType::Ducklake | ConnectionType::Athena | ConnectionType::Redshift => {
            &["AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN"]
        }
        ConnectionType::Sqlite | ConnectionType::Duckdb | ConnectionType::Bigquery => &[],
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
/// joined to `protocol_dir` without touching the filesystem. Secret values go into
/// `CREATE TEMP SECRET`, `env_vars` or `temp_files`, never into an `ATTACH` string or a
/// descriptor, and each is listed in `secret_values`.
pub fn connection_prelude(
    manifest: &Manifest,
    protocol_dir: &Path,
    env: &HashMap<String, String>,
    options: &PreludeOptions,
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
            None => attach(name, &conn, protocol_dir, env, options, &out),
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
    extension: Option<(String, RequiredExtension)>,
    statements: Vec<String>,
    env_vars: Vec<(String, String)>,
    temp_files: Vec<PreludeTempFile>,
    secrets: Vec<String>,
}

impl ConnectionPrelude {
    fn absorb(&mut self, attached: Attached) {
        if let Some((install, required)) = attached.extension {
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
    let kind =
        manifest
            .steps
            .iter()
            .find_map(|step| match resolved_step_connection(manifest, step) {
                Some((IMPLICIT_ENGINE_ALIAS, kind)) => Some(kind),
                _ => None,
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
            for (slot, name) in [
                ("user", "SNOWFLAKE_USER"),
                ("password", "SNOWFLAKE_PASSWORD"),
                ("private_key", "SNOWFLAKE_PRIVATE_KEY"),
                ("token", "SNOWFLAKE_TOKEN"),
            ] {
                if env.contains_key(name) {
                    conn.credentials.insert(slot.into(), name.into());
                }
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
        ConnectionType::Duckdb | ConnectionType::Ducklake | ConnectionType::Motherduck => {
            Some(format!(
                "engine: {engine} has no settings arc can take from the environment; \
                 declare connections.{engine}"
            ))
        }
    };
    Some((conn, missing))
}

fn descriptor(name: &str, conn: &Connection, options: &PreludeOptions) -> ConnectionDescriptor {
    ConnectionDescriptor {
        name: name.to_string(),
        r#type: conn.r#type,
        read_only: options.force_read_only || conn.read_only.unwrap_or(true),
        host: conn.host.clone(),
        port: conn.port,
        database: conn.database.clone(),
        schema: conn.schema.clone(),
        path: conn.path.clone(),
        options: conn.options.clone(),
    }
}

/// Build one connection's part of the prelude, or say why it cannot be attached.
fn attach(
    name: &str,
    conn: &Connection,
    protocol_dir: &Path,
    env: &HashMap<String, String>,
    options: &PreludeOptions,
    so_far: &ConnectionPrelude,
) -> std::result::Result<Attached, String> {
    let kind = conn.r#type;
    let type_name = kind.canonical_name();
    let extension = match extension_for(kind) {
        None => None,
        Some(ext) => {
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
            Some((
                install,
                RequiredExtension {
                    name: ext.name.to_string(),
                    repository: ext.repository.to_string(),
                    min_duckdb: ext.min_duckdb.map(str::to_string),
                    connection: name.to_string(),
                },
            ))
        }
    };

    // Every declared slot must resolve: a slot left out is how ambient auth is asked for.
    let mut creds: BTreeMap<&str, String> = BTreeMap::new();
    for (slot, var) in &conn.credentials {
        match env.get(var) {
            Some(value) => {
                creds.insert(slot.as_str(), value.clone());
            }
            None => {
                return Err(format!(
                    "credentials.{slot} names {var}, which is set in neither dotenv: nor the \
                     environment; set it, or remove the slot to let the {type_name} extension \
                     use ambient auth"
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
    let read_only = options.force_read_only || conn.read_only.unwrap_or(true);
    let alias = sql_ident(name);
    let option = |key: &str| conn.options.get(key).map(String::as_str);
    let mut secret: Vec<String> = Vec::new();
    let mut attach_target = String::new();
    let mut attach_options: Vec<String> = Vec::new();
    let mut env_vars: Vec<(String, String)> = Vec::new();
    let mut temp_files: Vec<PreludeTempFile> = Vec::new();
    let mut secrets: Vec<String> = Vec::new();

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
        ConnectionType::Sqlite | ConnectionType::Duckdb => {
            let Some(path) = conn.path.as_deref() else {
                return Err(format!("a {type_name} connection needs path:"));
            };
            attach_target = local_path(protocol_dir, path, kind.is_local_file(Some(path)));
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
            let path = path.strip_prefix("ducklake:").unwrap_or(path);
            let local = kind.is_local_file(Some(path));
            attach_target = format!("ducklake:{}", local_path(protocol_dir, path, local));
            let data_path = option("data_path").map(|p| {
                let local = !p.contains(':') || is_windows_path(p);
                local_path(protocol_dir, p, local)
            });
            if let Some(data_path) = &data_path {
                attach_options.push(format!("DATA_PATH {}", sql_lit(data_path)));
            }
            if !creds.is_empty() {
                secret.push("TYPE s3".into());
                push_param(
                    &mut secret,
                    "KEY_ID",
                    creds.get("key_id").map(String::as_str),
                );
                push_param(
                    &mut secret,
                    "SECRET",
                    creds.get("secret").map(String::as_str),
                );
                push_param(
                    &mut secret,
                    "SESSION_TOKEN",
                    creds.get("session_token").map(String::as_str),
                );
                // Scoped to the lake's data so two lakes' keys never cross.
                push_param(
                    &mut secret,
                    "SCOPE",
                    data_path.as_deref().filter(|p| p.contains("://")),
                );
                secrets.extend(creds.values().cloned());
            }
        }
        ConnectionType::Motherduck => {
            attach_target = match (conn.path.as_deref(), conn.database.as_deref()) {
                (Some(path), _) if path.starts_with("md:") => path.to_string(),
                (Some(path), _) => format!("md:{path}"),
                (None, Some(db)) => format!("md:{db}"),
                (None, None) => {
                    return Err("a motherduck connection needs database: or path:".into());
                }
            };
            if let Some(token) = creds.get("token") {
                env_vars.push(("MOTHERDUCK_TOKEN".into(), token.clone()));
                secrets.push(token.clone());
            }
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
            let key = "GOOGLE_APPLICATION_CREDENTIALS";
            if let Some(path) = creds.get("service_account_path") {
                env_vars.push((key.into(), path.clone()));
            } else if let Some(json) = creds.get("service_account_json") {
                if json.trim_start().starts_with('{') {
                    temp_files.push(PreludeTempFile {
                        env_var: key.into(),
                        contents: json.clone(),
                    });
                    secrets.push(json.clone());
                } else {
                    env_vars.push((key.into(), json.clone()));
                }
            }
        }
        ConnectionType::Snowflake => {
            let Some(account) = conn.host.as_deref() else {
                return Err("a snowflake connection needs host: the account identifier".into());
            };
            one_of(&["password", "private_key", "token"])?;
            let cred = |slot: &str| creds.get(slot).map(String::as_str);
            secret.push("TYPE snowflake".into());
            push_param(&mut secret, "ACCOUNT", Some(account));
            push_param(&mut secret, "USER", cred("user"));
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
        }
        ConnectionType::Athena | ConnectionType::Redshift => {
            secret.push("TYPE aws".into());
            if creds.is_empty() {
                secret.push("PROVIDER credential_chain".into());
            }
            push_param(
                &mut secret,
                "KEY_ID",
                creds.get("key_id").map(String::as_str),
            );
            push_param(
                &mut secret,
                "SECRET",
                creds.get("secret").map(String::as_str),
            );
            push_param(
                &mut secret,
                "SESSION_TOKEN",
                creds.get("session_token").map(String::as_str),
            );
            push_param(&mut secret, "REGION", option("region"));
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

    for (var, value) in env_vars
        .iter()
        .map(|(var, value)| (var, value))
        .chain(temp_files.iter().map(|f| (&f.env_var, &f.contents)))
    {
        if so_far.bound(var).is_some_and(|bound| bound != value) {
            return Err(format!(
                "another connection already sets {var} to a different value, and one DuckDB \
                 process holds only one; attach them in separate steps"
            ));
        }
    }

    let mut statements = Vec::new();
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

    Ok(Attached {
        extension,
        statements,
        env_vars,
        temp_files,
        secrets,
    })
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

/// A `key=value key=value` connection string, each value quoted libpq's way when it is
/// empty or holds a space, quote or backslash.
fn conninfo(pairs: &[(&str, String)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| {
            if !value.is_empty() && !value.contains([' ', '\t', '\'', '\\']) {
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

    fn refused(yaml: &str) -> String {
        load(yaml)
            .expect_err("manifest should be refused")
            .to_string()
    }

    fn with_connection(block: &str) -> String {
        format!("name: shop\nconnections:\n{block}steps:\n  - name: a\n    sql: a.sql\n")
    }

    #[test]
    fn valid_postgres_and_sqlite_connections_load() {
        let yaml = "name: shop
connections:
  app_db:
    type: postgres
    host: db.internal
    port: 5432
    database: app
    options:
      sslmode: require
    credentials:
      user: PG_USER
      password: PG_PASSWORD
  local_crm:
    type: sqlite
    path: data/crm.sqlite
steps:
  - name: recent_orders
    connection: app_db
    sql: models/recent_orders.sql
";
        let manifest = load(yaml).expect("loads");
        assert_eq!(manifest.connections.len(), 2);
        let keys: Vec<_> = manifest.connections.keys().map(String::as_str).collect();
        assert_eq!(keys, ["app_db", "local_crm"], "declaration order is kept");
        let app = &manifest.connections["app_db"];
        assert_eq!(app.r#type, ConnectionType::Postgres);
        assert_eq!(app.port, Some(5432));
        assert_eq!(app.credentials["password"], "PG_PASSWORD");
        assert_eq!(manifest.steps[0].connection.as_deref(), Some("app_db"));
    }

    #[test]
    fn inline_secret_field_on_connection_is_refused() {
        let yaml = with_connection("  app_db:\n    type: postgres\n    password: hunter2\n");
        let err = refused(&yaml);
        assert!(err.contains("password"), "names the field: {err}");
        assert!(!err.contains("hunter2"), "never echoes the value: {err}");
    }

    #[test]
    fn inline_secret_value_in_credentials_is_refused() {
        let yaml = with_connection(
            "  app_db:\n    type: postgres\n    credentials:\n      password: \"postgres://u:p@h/db\"\n",
        );
        let err = refused(&yaml);
        assert!(
            err.contains("connections.app_db.credentials.password"),
            "{err}"
        );
        assert!(err.contains("environment variable"), "{err}");
        assert!(!err.contains("u:p@h"), "never echoes the value: {err}");
    }

    #[test]
    fn secret_looking_key_in_options_is_refused() {
        let yaml =
            with_connection("  app_db:\n    type: postgres\n    options:\n      api_token: raw\n");
        let err = refused(&yaml);
        assert!(
            err.contains("connections.app_db.options.api_token"),
            "{err}"
        );
        assert!(err.contains("secret"), "{err}");
    }

    #[test]
    fn reserved_or_invalid_connection_names_are_refused() {
        for bad in [
            "memory", "temp", "system", "main", "Upper", "bad-name", "shop",
        ] {
            let yaml =
                with_connection(&format!("  {bad}:\n    type: sqlite\n    path: x.sqlite\n"));
            let err = refused(&yaml);
            assert!(
                err.contains(&format!("connections.{bad}")),
                "{bad} should be refused naming the connection: {err}"
            );
        }
    }

    #[test]
    fn unknown_credential_slot_and_unknown_option_are_refused() {
        let slot =
            with_connection("  app_db:\n    type: postgres\n    credentials:\n      token: X\n");
        let err = refused(&slot);
        assert!(err.contains("credentials.token"), "{err}");
        assert!(
            err.contains("user, password, oauth_token"),
            "lists the slots: {err}"
        );

        let option =
            with_connection("  app_db:\n    type: postgres\n    options:\n      bogus: \"1\"\n");
        let err = refused(&option);
        assert!(err.contains("options.bogus"), "{err}");
        assert!(err.contains("sslmode"), "lists the options: {err}");
    }

    #[test]
    fn step_connection_rules_enforced() {
        let conns = "connections:\n  app_db:\n    type: postgres\n";
        let step = |body: &str| format!("name: shop\n{conns}steps:\n  - name: s\n{body}");

        let err = refused(&step("    connection: nope\n    sql: a.sql\n"));
        assert!(err.contains("'nope' is not declared"), "{err}");

        let err = refused(&step("    connection: app_db\n    op: fetch\n"));
        assert!(err.contains("this op step"), "{err}");
        let err = refused(&step("    connection: app_db\n    command: echo hi\n"));
        assert!(err.contains("command step"), "{err}");

        let hook = format!(
            "name: shop\n{conns}hooks:\n  on_init:\n    name: h\n    sql: h.sql\n    connection: app_db\n"
        );
        let err = refused(&hook);
        assert!(err.contains("hooks.on_init"), "{err}");

        for body in [
            "    connection: app_db\n    sql: a.sql\n",
            "    connection: app_db\n    check: c.sql\n    risk: totals drift\n",
            "    connection: app_db\n    measure: m.sql\n",
        ] {
            load(&step(body)).unwrap_or_else(|e| panic!("{body} should load: {e}"));
        }
    }

    #[test]
    fn sqlite_and_duckdb_require_path_and_forbid_host_or_credentials() {
        for kind in ["sqlite", "duckdb"] {
            let missing = with_connection(&format!("  c:\n    type: {kind}\n"));
            assert!(refused(&missing).contains("needs path"), "{kind}");
            let blank = with_connection(&format!("  c:\n    type: {kind}\n    path: \" \"\n"));
            assert!(refused(&blank).contains("needs path"), "{kind}");
            let host = with_connection(&format!(
                "  c:\n    type: {kind}\n    path: x.db\n    host: h\n"
            ));
            assert!(refused(&host).contains("no host"), "{kind}");
            let port = with_connection(&format!(
                "  c:\n    type: {kind}\n    path: x.db\n    port: 5432\n"
            ));
            assert!(refused(&port).contains("no port"), "{kind}");
            let creds = with_connection(&format!(
                "  c:\n    type: {kind}\n    path: x.db\n    credentials:\n      user: U\n"
            ));
            let err = refused(&creds);
            assert!(
                err.contains("reads a file and takes no credentials"),
                "{kind}: {err}"
            );
        }
        let ok = with_connection("  c:\n    type: duckdb\n    path: data/x.duckdb\n");
        load(&ok).expect("a duckdb connection with a path loads");
    }

    #[test]
    fn inline_secrets_in_free_text_fields_are_refused() {
        let cases = [
            ("path", "md:db?motherduck_token=abc123"),
            ("path", "postgres://u:p4ss@h/db"),
            ("path", "https://user@host/file.duckdb"),
            ("path", "dbname=meta host=h password=p4ss"),
            ("host", "user:p4ss@h"),
            ("database", "app?password=p4ss"),
            ("schema", "public&api_key=p4ss"),
        ];
        for (field, value) in cases {
            let yaml = with_connection(&format!(
                "  c:\n    type: postgres\n    {field}: \"{value}\"\n"
            ));
            let err = refused(&yaml);
            assert!(
                err.contains(&format!("connections.c.{field}")),
                "{value}: {err}"
            );
            assert!(err.contains("credentials:"), "{value}: {err}");
            assert!(
                !err.contains("p4ss") && !err.contains("abc123"),
                "echoed: {err}"
            );
        }
    }

    #[test]
    fn ordinary_values_in_free_text_fields_pass() {
        for (field, value) in [
            ("path", "s3://bucket/lake"),
            ("path", "https://host/file.duckdb"),
            ("path", "md:my_db"),
            ("path", "data/crm.sqlite"),
            ("path", "C:\\\\data\\\\crm.sqlite"),
            ("path", "data/year=2024/x.parquet"),
            ("host", "db.internal"),
            ("host", "10.0.0.5"),
            ("database", "app"),
            ("schema", "public"),
        ] {
            let yaml = with_connection(&format!(
                "  c:\n    type: postgres\n    {field}: \"{value}\"\n"
            ));
            load(&yaml).unwrap_or_else(|e| panic!("{field}={value} should pass: {e}"));
        }
    }

    #[test]
    fn motherduck_needs_database_or_path() {
        let err = refused(&with_connection("  md:\n    type: motherduck\n"));
        assert!(err.contains("database: or path:"), "{err}");
        for field in ["database: sales", "path: md:sales"] {
            load(&with_connection(&format!(
                "  md:\n    type: motherduck\n    {field}\n"
            )))
            .unwrap_or_else(|e| panic!("{field}: {e}"));
        }
    }

    #[test]
    fn a_manifest_without_connections_is_unchanged() {
        let manifest = load(HEAD).expect("loads");
        assert!(manifest.connections.is_empty());
        let out = serde_yaml::to_string(&manifest).expect("serialises");
        assert!(!out.contains("connection"), "nothing is written: {out}");
    }

    #[test]
    fn engine_names_map_to_types_and_back() {
        assert_eq!(
            ConnectionType::from_engine_name("PostgreSQL"),
            Some(ConnectionType::Postgres)
        );
        assert_eq!(
            ConnectionType::from_engine_name("sqlite3"),
            Some(ConnectionType::Sqlite)
        );
        assert_eq!(ConnectionType::from_engine_name("oracle"), None);
        assert_eq!(ConnectionType::Postgres.canonical_name(), "postgres");
        assert_eq!(ConnectionType::Motherduck.dialect_name(), "duckdb");
        assert_eq!(ConnectionType::Athena.dialect_name(), "generic");
    }

    #[test]
    fn local_file_connections_are_told_from_remote_ones() {
        let t = ConnectionType::Sqlite;
        assert!(t.is_local_file(Some("data/crm.sqlite")));
        let d = ConnectionType::Duckdb;
        assert!(d.is_local_file(Some("data/x.duckdb")));
        assert!(d.is_local_file(Some("/abs/x.duckdb")));
        assert!(!d.is_local_file(Some("s3://bucket/x.duckdb")));
        assert!(!d.is_local_file(Some("https://host/x.duckdb")));
        assert!(!d.is_local_file(None));
        assert!(!ConnectionType::Postgres.is_local_file(Some("x")));
        assert!(!ConnectionType::Ducklake.is_local_file(Some("postgres:dbname=meta")));
        assert!(ConnectionType::Ducklake.is_local_file(Some("lake.ducklake")));
    }

    // ------------------------------------------------------------ the session prelude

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
        for needle in ["app_db", "password", "PG_PASSWORD"] {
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
    fn bigquery_path_vs_raw_json_credential() {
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
                "ATTACH 'project=my-proj' AS \"bq\" (TYPE bigquery, READ_ONLY);",
            ]
        );
        assert_eq!(
            p.env_vars,
            BTreeMap::from([(
                "GOOGLE_APPLICATION_CREDENTIALS".to_string(),
                "/keys/sa.json".to_string()
            )])
        );
        assert!(p.temp_files.is_empty());
        assert_eq!(p.required_extensions[0].repository, "community");

        let json = r#"{"type":"service_account","private_key":"-----BEGIN KEY-----"}"#;
        let p = prelude(
            &yaml("service_account_json"),
            &[("GCP_KEY", json)],
            &strict(),
        )
        .expect("builds");
        assert_eq!(
            p.temp_files,
            [PreludeTempFile {
                env_var: "GOOGLE_APPLICATION_CREDENTIALS".into(),
                contents: json.into(),
            }]
        );
        assert!(p.env_vars.is_empty(), "{:?}", p.env_vars);
        assert_eq!(p.secret_values, [json]);
        assert!(p.attach_statements.iter().all(|s| !s.contains("BEGIN KEY")));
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
                "ATTACH '' AS \"sf\" (TYPE snowflake, SECRET __arc_conn_sf, READ_ONLY);",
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
        assert_eq!(p.install_statements, ["INSTALL athena FROM aws;"]);
        assert_eq!(
            p.attach_statements,
            [
                "LOAD athena;",
                "CREATE TEMP SECRET __arc_conn_ath (TYPE aws, KEY_ID 'AKIAEXAMPLE', \
                 SECRET 'awssecret', REGION 'us-east-1');",
                "ATTACH '' AS \"ath\" (TYPE athena, SECRET __arc_conn_ath, \
                 WORKGROUP 'primary', READ_ONLY);",
            ]
        );
        assert_eq!(
            p.required_extensions,
            [RequiredExtension {
                name: "athena".into(),
                repository: "aws".into(),
                min_duckdb: Some("2.0.1".into()),
                connection: "ath".into(),
            }]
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
                "CREATE TEMP SECRET __arc_conn_rs (TYPE aws, PROVIDER credential_chain, \
                 REGION 'us-east-1');",
                "ATTACH 'my-cluster/dev' AS \"rs\" (TYPE redshift, SECRET __arc_conn_rs);",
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
            resolved_step_connection(&manifest, &manifest.steps[0]),
            Some((IMPLICIT_ENGINE_ALIAS, ConnectionType::Postgres))
        );
        assert_eq!(
            resolved_step_connection(&manifest, &manifest.steps[1]),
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
            resolved_step_connection(&manifest, &manifest.steps[0]),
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
            resolved_step_connection(&manifest, &manifest.steps[0]),
            Some(("postgres", ConnectionType::Postgres))
        );
        let p = prelude(named, &[], &strict()).expect("builds");
        assert_eq!(p.descriptors.len(), 1);

        // A DuckDB Protocol resolves no connection for an unnamed step.
        let manifest = load(HEAD).expect("loads");
        assert_eq!(
            resolved_step_connection(&manifest, &manifest.steps[0]),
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
    }
}
