//! Named connections to databases other than the Protocol's own: the schema a
//! manifest's `connections:` block is read into, and the rules that block must meet.
//!
//! A connection holds no secret. Its non-secret settings sit in the manifest; each
//! credential slot names the environment variable that holds the value, which a run
//! reads from `dotenv:` and the process environment. This module is pure: it opens no
//! database, reads no environment and writes nothing.
//!
//! The session prelude that attaches them in a DuckDB process lives in the `prelude`
//! submodule and is re-exported here; the reading of a passthrough step's SQL, and the
//! DuckDB SQL that runs it on its connection, live in `passthrough`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::contract::is_secret_key;
use crate::error::{Error, Result};
use crate::manifest::{Manifest, Step, check_protocol_name};

mod needs;
mod passthrough;
mod prelude;
pub(crate) mod snowflake_signin;

pub(crate) use needs::{
    Definitions, ItemViewAnalysis, Needs, SessionCatalog, all_connection_names,
    database_session_objects, item_created_views, mongodb_connections_named, needed, prelude_for,
    step_needs, step_reaches_via_definitions,
};
pub(crate) use passthrough::{
    ByteOffsets, PassthroughRejection, databricks_write_refusal, extract_passthrough_query,
    extract_passthrough_select, extract_passthrough_select_classified, extract_single_select,
    placed_tokens, query_writes, render_check_passthrough_expr, render_passthrough_sql,
    render_passthrough_sql_in_schema, snowflake_write_refusal,
};
pub use prelude::{
    ConnectionDescriptor, ConnectionPrelude, IMPLICIT_ENGINE_ALIAS, PreludeMode, PreludeOptions,
    PreludeTempFile, RequiredExtension, SkippedConnection, connection_prelude,
};
pub(crate) use prelude::{
    DATABRICKS_SUBMIT_MS, PostgresSession, check_bigquery_prelude_overlap,
    connection_prelude_within, databricks_statement_timeout, resolved_step_connection,
};
pub(crate) use prelude::{ambient_secret_env_vars, ambient_secret_slot};

/// The kind of database a connection reaches, which decides the DuckDB extension that
/// runs it, the credential slots it takes and the dialect its own SQL is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionType {
    Postgres,
    Mysql,
    Mssql,
    Sqlite,
    Duckdb,
    Ducklake,
    Motherduck,
    Bigquery,
    Databricks,
    Snowflake,
    Athena,
    Redshift,
    Mongodb,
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
pub(crate) const RESERVED_NAMES: [&str; 4] = ["memory", "temp", "system", "main"];

impl ConnectionType {
    /// The type an `engine:` name stands for, in any case, or `None` for a name that is
    /// no connection type. `postgresql` is `postgres` and `sqlite3` is `sqlite`.
    pub fn from_engine_name(name: &str) -> Option<Self> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "postgres" | "postgresql" => Self::Postgres,
            "mysql" => Self::Mysql,
            "mssql" | "sqlserver" => Self::Mssql,
            "sqlite" | "sqlite3" => Self::Sqlite,
            "duckdb" => Self::Duckdb,
            "ducklake" => Self::Ducklake,
            "motherduck" => Self::Motherduck,
            "bigquery" => Self::Bigquery,
            "databricks" => Self::Databricks,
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
            Self::Mssql => "mssql",
            Self::Sqlite => "sqlite",
            Self::Duckdb => "duckdb",
            Self::Ducklake => "ducklake",
            Self::Motherduck => "motherduck",
            Self::Bigquery => "bigquery",
            Self::Databricks => "databricks",
            Self::Snowflake => "snowflake",
            Self::Athena => "athena",
            Self::Redshift => "redshift",
            Self::Mongodb => "mongodb",
        }
    }

    /// The SQL dialect a query sent to this type's own engine is read in. DuckDB-backed
    /// types read as DuckDB; a type with no parser dialect of its own reads as `generic`.
    pub fn dialect_name(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Mysql => "mysql",
            Self::Mssql => "mssql",
            Self::Sqlite => "sqlite",
            Self::Duckdb | Self::Ducklake | Self::Motherduck => "duckdb",
            Self::Bigquery => "bigquery",
            Self::Databricks => "databricks",
            Self::Snowflake => "snowflake",
            Self::Redshift => "redshift",
            Self::Athena | Self::Mongodb => "generic",
        }
    }

    /// The SQL dialect a passthrough step on this type is read in: DuckDB's for the types
    /// DuckDB runs the query of itself (`sqlite`, `duckdb`, `ducklake`, `motherduck`),
    /// which have no `*_query` function, and [`Self::dialect_name`] for the rest.
    pub(crate) fn passthrough_dialect(self) -> &'static str {
        match self {
            Self::Sqlite | Self::Duckdb | Self::Ducklake | Self::Motherduck => "duckdb",
            _ => self.dialect_name(),
        }
    }

    /// Whether a connection of this type with `path` reads a file on this machine, which
    /// the asset graph then tracks as a file. A `sqlite` connection always does (a URL is
    /// refused at validation); a `duckdb` one does when its path names no URL or other
    /// scheme, and a `ducklake` one when its catalogue path, read without an optional
    /// `ducklake:` prefix ([`ducklake_catalogue`]), names none.
    ///
    /// A Unix path containing a colon (such as `data/2026:01.duckdb`, `./a:b.duckdb` or
    /// `/tmp/dir:1/app.duckdb`) is still a local file: only a URI scheme (`scheme://...`)
    /// or a DuckDB storage extension prefix (`<ident>:...` starting with an ASCII letter)
    /// marks a path as remote.
    pub fn is_local_file(&self, path: Option<&str>) -> bool {
        let local = |p: &str| !p.is_empty() && (is_windows_path(p) || !has_remote_prefix(p));
        match self {
            Self::Sqlite => true,
            Self::Duckdb => path.is_some_and(|p| local(p.trim())),
            Self::Ducklake => path.is_some_and(|p| local(ducklake_catalogue(p))),
            _ => false,
        }
    }

    /// The credential slots a connection of this type may name.
    pub(crate) fn credential_slots(self) -> &'static [&'static str] {
        match self {
            Self::Postgres => &["user", "password", "oauth_token"],
            Self::Mysql | Self::Mssql => &["user", "password"],
            Self::Sqlite | Self::Duckdb => &[],
            Self::Ducklake | Self::Athena | Self::Redshift => {
                &["key_id", "secret", "session_token"]
            }
            Self::Motherduck => &["token"],
            Self::Bigquery => &["service_account_path", "service_account_json"],
            Self::Databricks => &["token", "client_id", "client_secret"],
            Self::Snowflake => &[
                "user",
                "password",
                "private_key",
                "private_key_password",
                "token",
                "refresh_token",
            ],
            Self::Mongodb => &["user", "password"],
        }
    }

    /// The non-secret `options:` keys a connection of this type may set. Short on
    /// purpose: a key joins only once the type's DuckDB extension is known to take it
    /// as a plain setting.
    pub(crate) fn option_keys(self) -> &'static [&'static str] {
        match self {
            Self::Postgres => &["sslmode", "connect_timeout"],
            Self::Mysql => &["ssl_mode", "ssl_ca"],
            Self::Mssql => &["encrypt", "trust_server_certificate"],
            Self::Sqlite | Self::Duckdb | Self::Motherduck => &[],
            Self::Ducklake => &["data_path"],
            Self::Bigquery => &["billing_project"],
            Self::Databricks => &["warehouse_id"],
            Self::Snowflake => &["warehouse", "role"],
            Self::Athena => &["workgroup", "region"],
            Self::Redshift => &["region"],
            Self::Mongodb => &["auth_source", "replica_set", "tls", "srv"],
        }
    }

    /// A plain human-readable name for the database, used in user-facing messages.
    pub(crate) fn display_name(self) -> &'static str {
        match self {
            Self::Postgres => "PostgreSQL",
            Self::Mysql => "MySQL",
            Self::Mssql => "SQL Server",
            Self::Sqlite => "SQLite",
            Self::Duckdb => "DuckDB",
            Self::Ducklake => "DuckLake",
            Self::Motherduck => "MotherDuck",
            Self::Bigquery => "BigQuery",
            Self::Databricks => "Databricks",
            Self::Snowflake => "Snowflake",
            Self::Athena => "Athena",
            Self::Redshift => "Redshift",
            Self::Mongodb => "MongoDB",
        }
    }
}

/// Whether a connection of `kind` has no DuckDB extension build for Intel Macs, and
/// therefore requires a Mac with Apple silicon on macOS.
pub fn needs_apple_silicon(kind: ConnectionType) -> bool {
    matches!(
        kind,
        ConnectionType::Mssql | ConnectionType::Databricks | ConnectionType::Snowflake
    )
}

/// Refusal message when `kind` requires Apple silicon and `intel_mac` is true.
pub(crate) fn apple_silicon_refusal_for(kind: ConnectionType, intel_mac: bool) -> Option<String> {
    (intel_mac && needs_apple_silicon(kind))
        .then(|| format!("{} needs a Mac with Apple silicon", kind.display_name()))
}

/// Refusal message on this host when `kind` requires Apple silicon on macOS.
pub(crate) fn apple_silicon_refusal(kind: ConnectionType) -> Option<String> {
    apple_silicon_refusal_for(kind, cfg!(all(target_os = "macos", target_arch = "x86_64")))
}

/// The bare host name of a Databricks workspace, from `host:` written with or without
/// `https://`. Anything else is refused. DuckDB's extension would take an `http://`
/// address and send the access token to it unencrypted, and would drop a path without
/// saying so.
pub(crate) fn databricks_host(host: &str) -> std::result::Result<String, String> {
    let host = host.trim();
    let bare = match host.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") => rest,
        Some(_) => {
            return Err(
                "a databricks connection is reached over https:// only, so that its \
                 credential is never sent unencrypted"
                    .to_string(),
            );
        }
        None => host,
    };
    let bare = bare.strip_suffix('/').unwrap_or(bare);
    if bare.is_empty()
        || !bare
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
    {
        return Err(
            "give the workspace's host name alone, as in dbc-example.cloud.databricks.com"
                .to_string(),
        );
    }
    Ok(bare.to_ascii_lowercase())
}

/// Parse a boolean option string (`true`/`false`, `yes`/`no`, `1`/`0`, any case) for
/// `mssql` options such as `encrypt` and `trust_server_certificate`.
pub(crate) fn parse_bool_option(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" => Some(true),
        "false" | "no" | "0" => Some(false),
        _ => None,
    }
}

/// What a table read or written through a connection is in the asset graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConnectionAssetTarget {
    /// A table on another machine: kept as `<conn>.<table>`, an `AssetKind::Remote` asset.
    Remote,
    /// A database file on this machine, by its path as the manifest writes it: tracked
    /// as that file, an `AssetKind::File` asset.
    LocalFile(String),
}

/// A Protocol's connections as SQL reading needs them: each alias, lowercased, to what a
/// table on it is in the asset graph.
pub(crate) type ConnectionCatalog = BTreeMap<String, ConnectionAssetTarget>;

/// The catalogue of `manifest`'s connections, with the implicit [`IMPLICIT_ENGINE_ALIAS`]
/// connection where a step resolves to it. The implicit connection is remote whatever its
/// type: its settings come from the environment, which reading a Protocol does not see.
pub(crate) fn connection_catalog(manifest: &Manifest) -> ConnectionCatalog {
    let mut catalog: ConnectionCatalog = manifest
        .connections
        .iter()
        .map(|(name, conn)| {
            let target = match &conn.path {
                Some(path) if conn.r#type.is_local_file(Some(path)) => {
                    // A ducklake catalogue is the file without its `ducklake:` prefix.
                    let file = if conn.r#type == ConnectionType::Ducklake {
                        ducklake_catalogue(path).to_string()
                    } else {
                        path.clone()
                    };
                    ConnectionAssetTarget::LocalFile(file)
                }
                _ => ConnectionAssetTarget::Remote,
            };
            (name.to_ascii_lowercase(), target)
        })
        .collect();
    let implicit = manifest.leaves().into_iter().any(|step| {
        matches!(
            resolved_step_connection(manifest, step),
            Some((IMPLICIT_ENGINE_ALIAS, _))
        )
    });
    if implicit {
        catalog.insert(
            IMPLICIT_ENGINE_ALIAS.to_string(),
            ConnectionAssetTarget::Remote,
        );
    }
    catalog
}

/// Whether arc can run a Protocol whose `engine:` is `engine`: DuckDB, or an engine a
/// connection type stands for. Any other name is only read, in its own dialect.
pub(crate) fn engine_is_runnable(engine: &str) -> bool {
    crate::introspect::engine_is_duckdb(engine)
        || ConnectionType::from_engine_name(engine).is_some()
}

/// The engines arc can run, as a refusal lists them.
const RUNNABLE_ENGINES: &str = "duckdb, postgres, mysql, mssql, sqlite, ducklake, motherduck, \
                                bigquery, databricks, snowflake, athena, redshift";

/// Refuse to run a Protocol that holds SQL and whose `engine:` is not one arc can run
/// ([`engine_is_runnable`]): such SQL is only read, in its own dialect. `also_sql` is
/// whether there is SQL to run beyond the manifest's own, as a test's breaks and inline
/// checks are. Checked before DuckDB is asked anything.
pub(crate) fn refuse_unrunnable_engine(manifest: &Manifest, also_sql: bool) -> Result<()> {
    if engine_is_runnable(&manifest.engine) || !(manifest.has_sql_to_run() || also_sql) {
        return Ok(());
    }
    Err(Error::ManifestValidation(format!(
        "engine '{}': arc cannot run SQL on this engine, only read it. Set engine: to one \
         arc runs ({RUNNABLE_ENGINES}), or reach the database through connections:",
        manifest.engine.trim()
    )))
}

/// A Windows drive path (`C:\data\x.db`), whose colon is not a URL scheme.
fn is_windows_path(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// Whether `p` starts with a URI scheme (`scheme://...`), a DuckDB in-memory database
/// name (`:memory:` or `:memory:<name>`), or a DuckDB storage extension prefix
/// (`<ident>:...` starting with an ASCII letter). A Unix file path carrying a colon
/// (such as `data/2026:01.duckdb`, `./a:b.duckdb`, `/tmp/dir:1/app.duckdb` or
/// `2026:01.duckdb`) has none of these and is treated as a local file.
fn has_remote_prefix(p: &str) -> bool {
    if p.get(..8)
        .is_some_and(|head| head.eq_ignore_ascii_case(":memory:"))
    {
        return true;
    }
    if let Some((scheme, _)) = p.split_once("://")
        && !scheme.is_empty()
        && !scheme.contains('/')
        && !scheme.contains('\\')
    {
        return true;
    }
    if let Some((prefix, _)) = p.split_once(':') {
        let mut bytes = prefix.bytes();
        return bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
            && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
    }
    false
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
/// string, a path segment or a connection string, whose key names a credential. Narrow
/// on purpose: plain URLs, `md:name`, file paths and host names pass.
pub(crate) fn holds_inline_secret(value: &str) -> bool {
    if let Some((_, rest)) = value.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.contains('@') {
            return true;
        }
    } else if !value.contains(['/', '\\']) && value.contains('@') {
        return true;
    }
    value
        .split(|c: char| {
            c.is_whitespace() || c.is_control() || matches!(c, '&' | ';' | '?' | '/' | '\\')
        })
        .filter_map(|pair| pair.split_once('='))
        .any(|(key, _)| is_credential_key(key))
}

/// Whether the key of a `key=value` pair in a free-text field names a credential. The
/// caller splits on `/` first, so a partition folder such as `data/author=x/` gives the
/// key `author`. Within the key, split into words on anything not a letter or digit, a
/// word counts when it starts with `auth` (`auth`, `authorization`, `authkey`), save a
/// word such as `author` or `authors`, or ends with it (`oauth`, `basicauth`).
fn is_credential_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    let auth = key.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| {
        let starts = word.starts_with("auth")
            && (!word.starts_with("author") || word.starts_with("authoriz"));
        starts || word.ends_with("auth")
    });
    // Every other word `is_secret_key` looks for still counts anywhere in the key.
    auth || is_secret_key(&key.replace("auth", ""))
}

fn refuse(message: String) -> Error {
    Error::ManifestValidation(message)
}

/// Refusal when SQL names a MongoDB connection, pointing at `mongodb_read`.
pub(crate) fn mongodb_sql_refusal(name: &str) -> String {
    format!(
        "'{name}' is a MongoDB connection, which SQL cannot read. Use a mongodb_read step \
         to bring its rows in"
    )
}

/// A ducklake connection's catalogue path: trimmed, without an optional `ducklake:`
/// prefix in any case, so `ducklake:meta.ducklake`, `DuckLake:meta.ducklake` and
/// `meta.ducklake` name one file.
pub(crate) fn ducklake_catalogue(path: &str) -> &str {
    let path = path.trim();
    path.get(..9)
        .filter(|head| head.eq_ignore_ascii_case("ducklake:"))
        .map_or(path, |_| path[9..].trim_start())
}

/// Whether a path names a MotherDuck database (`md:` or `motherduck:`, in any case).
fn names_motherduck(path: &str) -> bool {
    let path = path.trim();
    ["md:", "motherduck:"].iter().any(|prefix| {
        path.get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    })
}

/// The field of a `duckdb` or `ducklake` connection that names a MotherDuck database, if
/// any: a duckdb `path`, or a ducklake `path` (with or without `ducklake:`, in any case)
/// or `options.data_path`. Through either type DuckDB would attach MotherDuck without the
/// token check a `motherduck` connection makes, and with no token it opens a browser
/// login, which a pipeline run must never do. Validation and the prelude both ask this.
pub(crate) fn motherduck_field(conn: &Connection) -> Option<&'static str> {
    let path = conn.path.as_deref().map(str::trim);
    match conn.r#type {
        ConnectionType::Duckdb => path.is_some_and(names_motherduck).then_some("path"),
        ConnectionType::Ducklake => {
            let catalogue = path.map(ducklake_catalogue);
            if catalogue.is_some_and(names_motherduck) {
                Some("path")
            } else if conn
                .options
                .get("data_path")
                .is_some_and(|p| names_motherduck(p))
            {
                Some("options.data_path")
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Check the manifest's `connections:` block and every step's `connection:`.
pub(crate) fn validate_connections(manifest: &Manifest) -> Result<()> {
    for (name, conn) in &manifest.connections {
        validate_connection(manifest, name, conn)?;
    }

    // A block's own `connection:` is refused with the block's other settings.
    for step in manifest.leaves() {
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

/// Check one connection that sits in no manifest, under the name it will be attached as,
/// by the rules [`validate_connections`] holds a manifest's to: what `arc database` is
/// handed as `--connection-json`.
pub(crate) fn validate_standalone(name: &str, conn: &Connection) -> Result<()> {
    // No connection can be named as this manifest is: a connection's name holds no `-`.
    validate_connection(&Manifest::new_project("arc-database"), name, conn)
}

fn validate_step_connection(manifest: &Manifest, step: &Step, label: &str) -> Result<()> {
    // An operator names its connection in its own `with:`.
    if let Some(uses) = crate::operator::step_connection(step) {
        let Some(declared_conn) = manifest.connections.get(uses.name) else {
            let declared: Vec<&str> = manifest.connections.keys().map(String::as_str).collect();
            return Err(refuse(format!(
                "{label}: connection '{}' is not declared under connections:, which declares \
                 {}; declare it there or name one that is",
                uses.name,
                if declared.is_empty() {
                    "none".to_string()
                } else {
                    declared.join(", ")
                }
            )));
        };
        if step
            .op
            .as_deref()
            .is_some_and(|op| op == "mongodb_read" || op.starts_with("mongodb_read@"))
            && declared_conn.r#type != ConnectionType::Mongodb
        {
            return Err(refuse(format!(
                "{label}: mongodb_read requires a mongodb connection, and '{}' is {}",
                uses.name,
                declared_conn.r#type.canonical_name()
            )));
        }
        if step
            .op
            .as_deref()
            .is_some_and(|op| op == "database_write" || op.starts_with("database_write@"))
            && declared_conn.r#type == ConnectionType::Snowflake
        {
            return Err(refuse(format!(
                "{label}: connection '{}' is a {} database, which database_write cannot write \
                 to: it writes to postgres, mysql, mssql, sqlite, duckdb, bigquery, databricks \
                 and mongodb connections",
                uses.name,
                declared_conn.r#type.canonical_name()
            )));
        }
    }
    let Some(name) = step.connection.as_deref() else {
        return Ok(());
    };
    if step.wait.is_some() {
        // A wait takes no connection: the wait's own check says so.
        return Ok(());
    }
    if step.op.is_some() || step.command.is_some() {
        let kind = if step.op.is_some() { "op" } else { "command" };
        return Err(refuse(format!(
            "{label}: connection: is for a sql, check or measure step; \
             remove it from this {kind} step"
        )));
    }
    let Some(declared) = manifest.connections.get(name) else {
        return Err(refuse(format!(
            "{label}: connection '{name}' is not declared under connections:; declare it \
             there or name one that is"
        )));
    };
    if declared.r#type == ConnectionType::Mongodb {
        return Err(refuse(format!("{label}: {}", mongodb_sql_refusal(name))));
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
        if !kind.option_keys().contains(&key.as_str()) && is_secret_key(key) {
            return Err(refuse(format!(
                "{at}.options.{key}: an option that looks like a secret cannot sit in the \
                 manifest; name an environment variable under credentials: instead"
            )));
        }
        if conn
            .options
            .get(key)
            .is_some_and(|value| holds_inline_secret(value))
        {
            return Err(refuse(format!(
                "{at}.options.{key}: the value carries a password, token or login; keep it \
                 out of the manifest and name an environment variable under credentials: \
                 instead"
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

    // A SQLite path is always a file in the Protocol's folder, so only a duckdb or
    // ducklake connection can reach MotherDuck.
    if let Some(field) = motherduck_field(conn) {
        return Err(refuse(format!(
            "{at}.{field}: the value names a MotherDuck database; declare it as its own \
             connection with type: motherduck, which checks for a token before attaching"
        )));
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
            if kind == ConnectionType::Sqlite
                && conn.path.as_deref().is_some_and(|p| p.contains("://"))
            {
                return Err(refuse(format!(
                    "{at}.path: a sqlite connection reads a file on this machine, not a URL; \
                     download the file first, or use a duckdb connection for a remote \
                     DuckDB file"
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
        ConnectionType::Motherduck if blank(&conn.database) && blank(&conn.path) => {
            return Err(refuse(format!(
                "{at}: a motherduck connection needs database: or path: to say which \
                 database to attach"
            )));
        }
        ConnectionType::Mssql => {
            for key in ["encrypt", "trust_server_certificate"] {
                if let Some(value) = conn.options.get(key)
                    && parse_bool_option(value).is_none()
                {
                    return Err(refuse(format!("{at}.options.{key}: must be true or false")));
                }
            }
        }
        ConnectionType::Databricks => {
            for (missing, what) in [
                (blank(&conn.host), "host: the workspace's host name"),
                (blank(&conn.database), "database: the catalogue to attach"),
                (
                    conn.options
                        .get("warehouse_id")
                        .is_none_or(|v| v.trim().is_empty()),
                    "options.warehouse_id: the SQL warehouse that runs its queries",
                ),
            ] {
                if missing {
                    return Err(refuse(format!(
                        "{at}: a databricks connection needs {what}"
                    )));
                }
            }
            if let Err(why) = databricks_host(conn.host.as_deref().unwrap_or_default()) {
                return Err(refuse(format!("{at}.host: {why}")));
            }
            if conn.port.is_some() {
                return Err(refuse(format!(
                    "{at}.port: a databricks connection is always reached over HTTPS on its \
                     usual port; remove it"
                )));
            }
        }
        ConnectionType::Mongodb => {
            for key in ["tls", "srv"] {
                if let Some(value) = conn.options.get(key)
                    && !matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "false")
                {
                    return Err(refuse(format!(
                        "{at}.options.{key}: must be \"true\" or \"false\", not {value:?}"
                    )));
                }
            }
            if conn
                .options
                .get("srv")
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
                && conn.port.is_some()
            {
                return Err(refuse(format!(
                    "{at}.port: a mongodb connection with options.srv: true (mongodb+srv://) \
                     cannot set port:; remove it"
                )));
            }
        }
        _ => {}
    }
    Ok(())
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
        assert_eq!(
            manifest.top_level_steps()[0].connection.as_deref(),
            Some("app_db")
        );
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
            ("path", "dbname=meta\\npassword=p4ss"),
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
    fn a_motherduck_database_behind_another_connection_type_is_refused() {
        let cases = [
            ("duckdb", "path: md:sales", "path"),
            ("duckdb", "path: \"  MD:sales\"", "path"),
            ("duckdb", "path: motherduck:sales", "path"),
            ("duckdb", "path: MotherDuck:sales", "path"),
            ("ducklake", "path: md:lake_meta", "path"),
            ("ducklake", "path: ducklake:md:lake_meta", "path"),
            ("ducklake", "path: DuckLake:MD:lake_meta", "path"),
            (
                "ducklake",
                "path: meta.ducklake\n    options:\n      data_path: md:files",
                "options.data_path",
            ),
        ];
        for (kind, field, named) in cases {
            let yaml = with_connection(&format!("  c:\n    type: {kind}\n    {field}\n"));
            let err = refused(&yaml);
            assert!(
                err.contains(&format!("connections.c.{named}")),
                "{kind} {field}: {err}"
            );
            assert!(err.contains("type: motherduck"), "{kind} {field}: {err}");
        }
    }

    #[test]
    fn local_and_remote_paths_that_are_not_motherduck_still_load() {
        for (kind, field) in [
            ("duckdb", "path: data/md_sales.duckdb"),
            ("duckdb", "path: s3://bucket/md:x.duckdb"),
            ("ducklake", "path: ducklake:meta.ducklake"),
            (
                "ducklake",
                "path: meta.ducklake\n    options:\n      data_path: s3://lake/files",
            ),
            ("sqlite", "path: md:crm.sqlite"),
        ] {
            let yaml = with_connection(&format!("  c:\n    type: {kind}\n    {field}\n"));
            load(&yaml).unwrap_or_else(|e| panic!("{kind} {field} should load: {e}"));
        }
    }

    #[test]
    fn a_partition_folder_whose_name_holds_auth_is_not_a_secret() {
        for value in [
            "data/author=x/file.duckdb",
            "s3://bucket/authors=all/lake.duckdb",
            "data/year=2024/author=jo/x.duckdb",
            "https://host/file.duckdb?author=jo",
        ] {
            let yaml = with_connection(&format!("  c:\n    type: duckdb\n    path: \"{value}\"\n"));
            load(&yaml).unwrap_or_else(|e| panic!("{value} should load: {e}"));
        }
    }

    #[test]
    fn a_credential_key_is_refused_wherever_it_sits_in_a_path() {
        for value in [
            "https://host/file.duckdb?auth=s3cr3t",
            "https://host/file.duckdb?x=1&auth_token=s3cr3t",
            "https://host/file.duckdb?Authorization=s3cr3t",
            "https://host/file.duckdb?oauth_token=s3cr3t",
            "https://host/file.duckdb?oauth=s3cr3t",
            "https://host/file.duckdb?x-auth-key=s3cr3t",
            "https://host/file.duckdb?authkey=s3cr3t",
            "https://host/file.duckdb?authcode=s3cr3t",
            "https://host/file.duckdb?proxyauth=s3cr3t",
            "https://host/file.duckdb?basicauth=s3cr3t",
            "https://host/file.duckdb?authpass=s3cr3t",
            "https://host/file.duckdb?x-auth=s3cr3t",
            "data/password=s3cr3t/file.duckdb",
            "data/year=2024/api_key=s3cr3t/file.duckdb",
            "dbname=meta auth=s3cr3t",
        ] {
            let yaml = with_connection(&format!("  c:\n    type: duckdb\n    path: \"{value}\"\n"));
            let err = refused(&yaml);
            assert!(err.contains("connections.c.path"), "{value}: {err}");
            assert!(!err.contains("s3cr3t"), "echoed: {err}");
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
        assert!(d.is_local_file(Some("data/2026:01.duckdb")));
        assert!(d.is_local_file(Some("./a:b.duckdb")));
        assert!(d.is_local_file(Some("/tmp/dir:1/app.duckdb")));
        assert!(d.is_local_file(Some("2026:01.duckdb")));
        assert!(d.is_local_file(Some("データ.duckdb")));
        assert!(d.is_local_file(Some("data/abé.duckdb")));
        assert!(!d.is_local_file(Some("s3://bucket/x.duckdb")));
        assert!(!d.is_local_file(Some("https://host/x.duckdb")));
        assert!(!d.is_local_file(Some("md:my_db")));
        assert!(!d.is_local_file(Some(":memory:")));
        assert!(!d.is_local_file(Some(":memory:shared")));
        assert!(!d.is_local_file(None));
        assert!(!ConnectionType::Postgres.is_local_file(Some("x")));
        assert!(!ConnectionType::Ducklake.is_local_file(Some("postgres:dbname=meta")));
        assert!(ConnectionType::Ducklake.is_local_file(Some("lake.ducklake")));
        assert!(ConnectionType::Ducklake.is_local_file(Some("ducklake:data/2026:01.ducklake")));
    }

    // The catalogue lists each connection by its alias: a file on this machine by its
    // path as written, anything else as remote; the implicit engine connection is listed
    // only when a step runs on it.
    #[test]
    fn the_connection_catalogue_names_local_files_and_remote_connections() {
        let manifest = load(
            "name: shop\nengine: postgres\nconnections:\n  \
             crm:\n    type: sqlite\n    path: data/crm.sqlite\n  \
             lake:\n    type: duckdb\n    path: https://example.com/lake.duckdb\n  \
             local_lake:\n    type: duckdb\n    path: build/lake.duckdb\n  \
             app_db:\n    type: postgres\nsteps:\n  - name: a\n    sql: a.sql\n",
        )
        .unwrap();
        let catalog = connection_catalog(&manifest);
        assert_eq!(
            catalog,
            ConnectionCatalog::from([
                (
                    IMPLICIT_ENGINE_ALIAS.to_string(),
                    ConnectionAssetTarget::Remote
                ),
                ("app_db".to_string(), ConnectionAssetTarget::Remote),
                (
                    "crm".to_string(),
                    ConnectionAssetTarget::LocalFile("data/crm.sqlite".to_string())
                ),
                ("lake".to_string(), ConnectionAssetTarget::Remote),
                (
                    "local_lake".to_string(),
                    ConnectionAssetTarget::LocalFile("build/lake.duckdb".to_string())
                ),
            ])
        );

        let duckdb = load(HEAD).unwrap();
        assert!(connection_catalog(&duckdb).is_empty());
    }

    #[test]
    fn a_ducklake_catalogue_reads_the_same_with_or_without_its_prefix() {
        for path in [
            "ducklake:meta.ducklake",
            "DuckLake:meta.ducklake",
            " meta.ducklake ",
        ] {
            assert!(ConnectionType::Ducklake.is_local_file(Some(path)), "{path}");
            let manifest = load(&with_connection(&format!(
                "  lake:\n    type: ducklake\n    path: \"{path}\"\n"
            )))
            .unwrap();
            assert_eq!(
                connection_catalog(&manifest)["lake"],
                ConnectionAssetTarget::LocalFile("meta.ducklake".to_string()),
                "{path}"
            );
        }
        for path in ["ducklake:postgres:dbname=meta", "s3://bucket/meta.ducklake"] {
            assert!(
                !ConnectionType::Ducklake.is_local_file(Some(path)),
                "{path}"
            );
            let manifest = load(&with_connection(&format!(
                "  lake:\n    type: ducklake\n    path: \"{path}\"\n"
            )))
            .unwrap();
            assert_eq!(
                connection_catalog(&manifest)["lake"],
                ConnectionAssetTarget::Remote,
                "{path}"
            );
        }
    }

    #[test]
    fn a_sqlite_url_is_refused() {
        for path in [
            "https://host/crm.sqlite",
            "s3://bucket/crm.sqlite",
            "http://h/x.db",
        ] {
            let err = refused(&with_connection(&format!(
                "  crm:\n    type: sqlite\n    path: \"{path}\"\n"
            )));
            assert!(err.contains("connections.crm.path"), "{path}: {err}");
            assert!(err.contains("not a URL"), "{path}: {err}");
        }
        load(&with_connection(
            "  crm:\n    type: duckdb\n    path: https://h/x.duckdb\n",
        ))
        .expect("a duckdb connection may read a remote file");
    }

    #[test]
    fn an_option_value_carrying_a_secret_is_refused_without_echoing_it() {
        for (kind, key, value) in [
            ("ducklake", "data_path", "https://user:p4ss@host/lake"),
            ("ducklake", "data_path", "s3://bucket/lake?token=p4ss"),
            ("postgres", "sslmode", "require password=p4ss"),
        ] {
            let path = if kind == "ducklake" {
                "    path: meta.ducklake\n"
            } else {
                ""
            };
            let err = refused(&with_connection(&format!(
                "  c:\n    type: {kind}\n{path}    options:\n      {key}: \"{value}\"\n"
            )));
            assert!(
                err.contains(&format!("connections.c.options.{key}")),
                "{err}"
            );
            assert!(err.contains("credentials:"), "{err}");
            assert!(!err.contains("p4ss"), "echoed: {err}");
        }
        for (kind, key, value) in [
            ("ducklake", "data_path", "s3://bucket/lake/"),
            ("ducklake", "data_path", "data/author=x/"),
            ("postgres", "sslmode", "require"),
            ("mysql", "ssl_ca", "/etc/ssl/certs/ca.pem"),
        ] {
            let path = if kind == "ducklake" {
                "    path: meta.ducklake\n"
            } else {
                ""
            };
            load(&with_connection(&format!(
                "  c:\n    type: {kind}\n{path}    options:\n      {key}: \"{value}\"\n"
            )))
            .unwrap_or_else(|e| panic!("{key}={value} should load: {e}"));
        }
    }

    #[test]
    fn duckdb_and_connection_engines_are_runnable_and_others_are_not() {
        for engine in [
            "duckdb",
            " DuckDB ",
            "postgres",
            "postgresql",
            "mssql",
            "sqlserver",
            "sqlite3",
            "bigquery",
            "databricks",
        ] {
            assert!(engine_is_runnable(engine), "{engine}");
        }
        for engine in ["custom", "oracle", ""] {
            assert!(!engine_is_runnable(engine), "{engine}");
        }
    }

    #[test]
    fn mssql_connection_validates_options_and_apple_silicon_requirement() {
        let yaml = with_connection(
            "  sqlsrv:\n    type: mssql\n    host: db.internal\n    port: 1433\n    \
             database: sales\n    options:\n      encrypt: \"true\"\n      \
             trust_server_certificate: \"false\"\n    credentials:\n      user: MSSQL_USER\n      \
             password: MSSQL_PASSWORD\n",
        );
        let manifest = load(&yaml).expect("valid mssql connection loads");
        let conn = &manifest.connections["sqlsrv"];
        assert_eq!(conn.r#type, ConnectionType::Mssql);
        assert_eq!(conn.r#type.canonical_name(), "mssql");
        assert_eq!(conn.r#type.dialect_name(), "mssql");

        let bad_opt = with_connection(
            "  sqlsrv:\n    type: mssql\n    host: h\n    database: d\n    \
             options:\n      encrypt: maybe\n",
        );
        let err = refused(&bad_opt);
        assert!(err.contains("connections.sqlsrv.options.encrypt"), "{err}");

        assert!(needs_apple_silicon(ConnectionType::Mssql));
        assert!(!needs_apple_silicon(ConnectionType::Postgres));
        assert!(!needs_apple_silicon(ConnectionType::Mysql));
        assert_eq!(
            apple_silicon_refusal_for(ConnectionType::Mssql, true).as_deref(),
            Some("SQL Server needs a Mac with Apple silicon")
        );
        assert_eq!(
            apple_silicon_refusal_for(ConnectionType::Mssql, false),
            None
        );
        assert_eq!(
            apple_silicon_refusal_for(ConnectionType::Postgres, true),
            None
        );
    }

    #[test]
    fn mongodb_accepts_documented_options_including_auth_source_and_refuses_secret_options() {
        let m = load(&with_connection(
            "  docs:\n    type: mongodb\n    host: db.example\n    port: 27017\n    \
             database: app\n    options:\n      auth_source: app_auth\n      \
             replica_set: rs0\n      tls: \"true\"\n      srv: \"false\"\n",
        ))
        .expect("all four documented mongodb options should validate");
        let conn = m.connections.get("docs").unwrap();
        assert_eq!(
            conn.options.get("auth_source").map(String::as_str),
            Some("app_auth")
        );

        let err = load(&with_connection(
            "  docs:\n    type: mongodb\n    host: db.example\n    database: app\n    \
             options:\n      auth_token: abc\n",
        ))
        .expect_err("secret-looking unknown option must still be refused")
        .to_string();
        assert!(
            err.contains("connections.docs.options.auth_token") && err.contains("credentials:"),
            "{err}"
        );
    }

    #[test]
    fn databricks_needs_a_warehouse_and_an_https_host() {
        let with = |settings: &str| {
            with_connection(&format!(
                "  dbx:\n    type: databricks\n{settings}    credentials:\n      token: DBX_TOKEN\n"
            ))
        };
        let manifest = load(&with(
            "    host: https://Shop.cloud.databricks.com/\n    database: sales\n    \
             schema: shop\n    options:\n      warehouse_id: abc123\n",
        ))
        .expect("a full databricks connection loads");
        let conn = &manifest.connections["dbx"];
        assert_eq!(conn.r#type.canonical_name(), "databricks");
        assert_eq!(
            databricks_host(conn.host.as_deref().unwrap()).as_deref(),
            Ok("shop.cloud.databricks.com")
        );

        let rest = "    database: sales\n    options:\n      warehouse_id: abc123\n";
        for (settings, said) in [
            (rest.to_string(), "host"),
            (
                "    host: h.example\n    options:\n      warehouse_id: abc123\n".to_string(),
                "database",
            ),
            (
                "    host: h.example\n    database: sales\n".to_string(),
                "options.warehouse_id",
            ),
            (
                format!("    host: h.example\n    port: 443\n{rest}"),
                "port",
            ),
            // The access token would go over the network unencrypted.
            (format!("    host: http://h.example\n{rest}"), "https://"),
            (format!("    host: HTTP://h.example\n{rest}"), "https://"),
            (
                format!("    host: h.example/sql/1.0\n{rest}"),
                "host name alone",
            ),
            (format!("    host: user@h.example\n{rest}"), "login"),
            (
                format!("    host: h.example:8443\n{rest}"),
                "host name alone",
            ),
        ] {
            let err = refused(&with(&settings));
            assert!(err.contains(said), "{settings}: {err}");
        }

        assert!(needs_apple_silicon(ConnectionType::Databricks));
        assert_eq!(
            apple_silicon_refusal_for(ConnectionType::Databricks, true).as_deref(),
            Some("Databricks needs a Mac with Apple silicon")
        );
        assert_eq!(
            apple_silicon_refusal_for(ConnectionType::Databricks, false),
            None
        );
    }

    #[test]
    fn snowflake_is_refused_on_an_intel_mac() {
        assert!(needs_apple_silicon(ConnectionType::Snowflake));
        assert_eq!(
            apple_silicon_refusal_for(ConnectionType::Snowflake, true).as_deref(),
            Some("Snowflake needs a Mac with Apple silicon")
        );
        assert_eq!(
            apple_silicon_refusal_for(ConnectionType::Snowflake, false),
            None
        );
    }
}
