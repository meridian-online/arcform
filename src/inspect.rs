//! Look inside a Protocol's database without changing it: the one place a read-only
//! connection is opened, and the verbs built on it: `arc table describe` and
//! `arc sql query`.
//!
//! The database is opened with DuckDB's read-only access mode, so nothing here can
//! write to it, and a file that is not there is refused rather than created.
//! `arc table describe` and `arc sql query` also attach the Protocol's connections to
//! it, read-only and where they can be ([`open_with_connections`]).

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use duckdb::{AccessMode, Config, Connection};
use serde_json::{Value, json};

#[cfg(test)]
use crate::connection::connection_prelude;
use crate::connection::{
    IMPLICIT_ENGINE_ALIAS, PostgresSession, PreludeMode, PreludeOptions, SkippedConnection,
    connection_prelude_within,
};
use crate::error::{Error, Result};

/// How many rows `describe_table` samples.
const SAMPLE_ROWS: usize = 5;

/// Open the Protocol's database in `dir` read-only, and say where it is: the database a
/// run on `target` uses, or a run on no target when it is `None`.
///
/// The manifest names the database (the target's `db:`, else the top-level `db:`, else
/// arc's data folder). A target the manifest does not declare is refused. A database that
/// does not exist yet is refused, since a read-only open would not make it and the
/// reader should be told to run the Protocol. A file another process holds for
/// writing is refused with a message that says to try again.
///
/// DuckDB's external access stays on, so a view over a Parquet or CSV file, and a
/// query naming a file or a URL, can be read. Installing an extension DuckDB knows
/// is off: an extension already installed may still load, but none is fetched.
pub(crate) fn open_read_only(dir: &Path, target: Option<&str>) -> Result<(Connection, PathBuf)> {
    let (_, conn, path) = open_local(dir, target)?;
    Ok((conn, path))
}

/// The Protocol's database opened read-only, as [`open_read_only`] opens it, with the
/// Protocol's connections attached to it where they can be, once [`Inspection::attach`]
/// has run: what `arc sql query` and `arc table describe` read through, so a view over an
/// attached catalogue can be read.
pub(crate) struct Inspection {
    pub(crate) conn: Connection,
    pub(crate) path: PathBuf,
    manifest: crate::manifest::Manifest,
    dir: PathBuf,
    /// Whether the manifest declares a connection, or its `engine:` implies one.
    has_connections: bool,
    attached: bool,
    /// The connections left unattached, and why.
    pub(crate) skipped: Vec<SkippedConnection>,
    /// Every credential the attached connections were given, and every ambient one their
    /// extensions read by themselves, scrubbed from what DuckDB says back.
    secrets: Vec<String>,
}

/// [`open_read_only`], with nothing attached yet.
fn open_inspection(dir: &Path, target: Option<&str>) -> Result<Inspection> {
    let (manifest, conn, path) = open_local(dir, target)?;
    let has_connections = !manifest.connections.is_empty() || implies_a_connection(&manifest);
    Ok(Inspection {
        conn,
        path,
        manifest,
        dir: dir.to_path_buf(),
        has_connections,
        attached: false,
        skipped: Vec::new(),
        secrets: Vec::new(),
    })
}

/// [`open_read_only`], then each of the manifest's connections attached on a best-effort
/// basis: see [`attach_connections`]. A Protocol with no connection is opened exactly as
/// [`open_read_only`] opens it, and nothing more is run.
pub(crate) fn open_with_connections(dir: &Path, target: Option<&str>) -> Result<Inspection> {
    let mut inspection = open_inspection(dir, target)?;
    inspection.attach();
    Ok(inspection)
}

/// What DuckDB in this process has on hand to load a connection's extension with, and to
/// check it against its pin.
struct ExtensionsOnHand {
    /// Installed, lowercased; `None` when DuckDB cannot say, which the prelude reads as
    /// "do not check".
    installed: Option<BTreeSet<String>>,
    /// Linked into this DuckDB, lowercased.
    linked: BTreeSet<String>,
    /// Where each installed extension's file is, by lowercased name.
    paths: HashMap<String, PathBuf>,
    /// This DuckDB's version and platform, as a pin is keyed.
    version: Option<semver::Version>,
    platform: Option<String>,
}

impl ExtensionsOnHand {
    fn read(conn: &Connection) -> Self {
        let rows = |sql: &str| -> Option<Vec<(String, Option<String>)>> {
            let mut stmt = conn.prepare(sql).ok()?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))
                .ok()?;
            rows.collect::<std::result::Result<_, _>>().ok()
        };
        let installed = rows(
            "SELECT lower(extension_name), install_path FROM duckdb_extensions() WHERE installed",
        );
        let linked = rows(
            "SELECT lower(extension_name), NULL FROM duckdb_extensions() \
             WHERE install_mode = 'STATICALLY_LINKED'",
        )
        .unwrap_or_default();
        let one = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, String>(0)).ok();
        Self {
            paths: installed
                .iter()
                .flatten()
                .filter_map(|(name, path)| Some((name.clone(), PathBuf::from(path.as_ref()?))))
                .collect(),
            installed: installed.map(|rows| rows.into_iter().map(|(name, _)| name).collect()),
            linked: linked.into_iter().map(|(name, _)| name).collect(),
            version: one("SELECT version()")
                .and_then(|v| semver::Version::parse(v.trim_start_matches('v')).ok()),
            platform: one("SELECT platform FROM pragma_platform()"),
        }
    }
}

/// How long a Postgres connection being inspected waits to connect, in seconds, when
/// neither the manifest (`options.connect_timeout`) nor the environment
/// (`PGCONNECT_TIMEOUT`, for the connection `engine: postgres` implies) sets one: an
/// unreachable host is skipped rather than holding the command.
const INSPECT_CONNECT_TIMEOUT: &str = "5";

/// `env` as inspection reads it: with `PGCONNECT_TIMEOUT` at [`INSPECT_CONNECT_TIMEOUT`]
/// when neither the `dotenv:` files nor the process environment set it, which the
/// connection `engine: postgres` implies takes into its connection string.
fn inspection_env(env: &HashMap<String, String>) -> HashMap<String, String> {
    let mut env = env.clone();
    env.entry("PGCONNECT_TIMEOUT".to_string())
        .or_insert_with(|| INSPECT_CONNECT_TIMEOUT.to_string());
    env
}

/// What [`attach_connections`] left behind.
struct Attachments {
    skipped: Vec<SkippedConnection>,
    secrets: Vec<String>,
}

/// Whether a `sql:` step of `manifest` runs on the connection its top-level `engine:`
/// implies, which the prelude then attaches as [`IMPLICIT_ENGINE_ALIAS`].
fn implies_a_connection(manifest: &crate::manifest::Manifest) -> bool {
    manifest.leaves().into_iter().any(|step| {
        matches!(
            crate::connection::resolved_step_connection(manifest, step),
            Some((IMPLICIT_ENGINE_ALIAS, _))
        )
    })
}

/// The manifest cut down to each connection the prelude attaches, one at a time, each
/// named, so one connection's failure leaves the others attached. A declared Postgres
/// connection with no `connect_timeout` is given [`INSPECT_CONNECT_TIMEOUT`].
fn one_connection_each(
    manifest: &crate::manifest::Manifest,
) -> Vec<(String, crate::manifest::Manifest)> {
    let mut out = Vec::new();
    for (name, connection) in &manifest.connections {
        let mut connection = connection.clone();
        if connection.r#type == crate::connection::ConnectionType::Postgres {
            connection
                .options
                .entry("connect_timeout".to_string())
                .or_insert_with(|| INSPECT_CONNECT_TIMEOUT.to_string());
        }
        let mut one = manifest.clone();
        one.connections = [(name.clone(), connection)].into_iter().collect();
        // With no step, no connection is implied by `engine:`.
        // top level: every entry goes, and a block's steps with it.
        *one.top_level_steps_mut() = Vec::new();
        out.push((name.clone(), one));
    }
    if implies_a_connection(manifest) {
        // A step resolves to the implied connection only when no declared one is named
        // after the engine, so clearing the declared ones changes no step's connection.
        let mut one = manifest.clone();
        one.connections.clear();
        out.push((IMPLICIT_ENGINE_ALIAS.to_string(), one));
    }
    out
}

/// Why inspection will not load a connection's extensions, if it will not. It makes the
/// repository and vetting check `arc run` makes
/// ([`crate::engine::admit_connection_extensions`]), then checks each vetted extension's
/// file against its pin under the manifest's `extensions:` for this DuckDB and platform.
/// An extension with no pin, whose file can be found, is admitted, as `arc run` admits it
/// with a warning, and so is one linked into DuckDB, which has no file.
///
/// Inspection is stricter than `arc run` here: it refuses an extension it cannot compare
/// with a pin even when the extension has no pin, as when this DuckDB's version or
/// platform, the list of installed extensions, or the extension's file cannot be read.
/// `arc run` loads an unpinned extension in those cases with a warning. Inspection runs
/// unattended inside other tools, where nobody reads a warning, so it skips the connection
/// rather than load an extension it cannot vouch for. Nothing is installed: an extension
/// that is not installed is left to the prelude, which skips its connection.
fn refused_extensions(
    required: &[crate::connection::RequiredExtension],
    pins: &crate::engine::ExtensionPins,
    on_hand: &ExtensionsOnHand,
) -> Option<String> {
    let vetted =
        match crate::engine::admit_connection_extensions(required, on_hand.version.as_ref()) {
            Ok(vetted) => vetted,
            Err(Error::ExtensionRefused { refusals }) => return Some(refusals.join("; ")),
            Err(e) => return Some(e.to_string()),
        };
    // Failing closed, more strictly than `check_extension_pins` in `arc run`: an extension
    // that cannot be compared with a pin is not loaded, even with no pin, where a run
    // would load an unpinned one with a warning.
    let to_load: Vec<_> = vetted
        .into_iter()
        .filter(|entry| !on_hand.linked.contains(&entry.name.to_lowercase()))
        .collect();
    let first = to_load.first()?;
    let (Some(version), Some(platform)) = (&on_hand.version, &on_hand.platform) else {
        return Some(format!(
            "{} needs checking against its pin, and arc could not read this DuckDB's \
             version and platform to choose one",
            first.name
        ));
    };
    for entry in to_load {
        let name = entry.name.to_lowercase();
        let Some(path) = on_hand.paths.get(&name) else {
            match &on_hand.installed {
                None => {
                    return Some(format!(
                        "arc could not read which extensions DuckDB has installed, so it \
                         cannot find {}'s file to compare with its pin",
                        entry.name
                    ));
                }
                Some(installed) if installed.contains(&name) => {
                    return Some(format!(
                        "{} is installed, and DuckDB names no file for it, so arc cannot \
                         compare it with its pin",
                        entry.name
                    ));
                }
                // Not installed: the prelude skips the connection, naming that.
                Some(_) => continue,
            }
        };
        let pin = pins
            .get(entry.name)
            .and_then(|by_version| by_version.get(&format!("v{version}")))
            .and_then(|by_platform| by_platform.get(platform));
        let Some(pin) = pin else {
            continue;
        };
        let at = format!("{} on DuckDB v{version}, {platform}", entry.name);
        match crate::fetch_cache::hash_file(path) {
            Ok(found) if found == *pin => {}
            Ok(found) => {
                return Some(format!(
                    "{at}: pinned {pin}, and the installed file {} hashes to {found}; \
                     `arc upgrade {}` installs the build it pins",
                    path.display(),
                    entry.name
                ));
            }
            Err(e) => {
                return Some(format!(
                    "{at}: arc could not read {} to compare it with its pin: {e}",
                    path.display()
                ));
            }
        }
    }
    None
}

/// Attach each of `manifest`'s connections to `conn`, read-only, on a best-effort basis.
///
/// Each connection's prelude is built by [`connection_prelude`] in
/// [`PreludeMode::BestEffort`], forced read-only and with no `INSTALL`, from `env` (the
/// process environment, then the manifest's `dotenv:` files). A connection is skipped, never
/// fatal, and the reason recorded, when the prelude skips it (a declared credential
/// unset, its extension not installed); when `arc run` would refuse its extension (a
/// repository arc has pinned no key for, an extension not vetted, an installed file
/// unequal to its pin: see [`refused_extensions`]); when it needs an environment variable
/// or a credential file handed to DuckDB (DuckDB runs inside this process here, whose
/// environment arc does not change, so a variable is usable only when `process_env`
/// already holds the same value); or when one of its statements fails (the host is
/// unreachable, the file is not a database). Nothing is written to disk.
fn attach_connections(
    conn: &Connection,
    manifest: &crate::manifest::Manifest,
    dir: &Path,
    env: &HashMap<String, String>,
    process_env: &dyn Fn(&str) -> Option<String>,
    on_hand: &ExtensionsOnHand,
    pg: PostgresSession<'_>,
) -> Attachments {
    attach_connections_with(conn, manifest, dir, env, process_env, on_hand, pg, false)
}

#[allow(clippy::too_many_arguments)]
fn attach_connections_with(
    conn: &Connection,
    manifest: &crate::manifest::Manifest,
    dir: &Path,
    env: &HashMap<String, String>,
    process_env: &dyn Fn(&str) -> Option<String>,
    on_hand: &ExtensionsOnHand,
    pg: PostgresSession<'_>,
    allow_snowflake: bool,
) -> Attachments {
    let options = |installed: Option<BTreeSet<String>>| PreludeOptions {
        mode: PreludeMode::BestEffort,
        force_read_only: true,
        include_install: false,
        statically_linked: on_hand.linked.clone(),
        installed_extensions: installed,
    };
    let env = inspection_env(env);
    let mut skipped: Vec<SkippedConnection> = Vec::new();
    let mut attached_secrets: Vec<String> = Vec::new();
    let mut attached_preludes: Vec<crate::connection::ConnectionPrelude> = Vec::new();
    let mut skip = |name: &str, reason: String| {
        skipped.push(SkippedConnection {
            name: name.to_string(),
            reason,
        })
    };
    for (name, one) in one_connection_each(manifest) {
        // MongoDB has no SQL interface or DuckDB extension; mark it skipped with the
        // standard refusal so `Inspection::explain` points queries naming it at
        // `mongodb_read`, while queries against Protocol tables run cleanly.
        if one
            .connections
            .get(&name)
            .is_some_and(|c| c.r#type == crate::connection::ConnectionType::Mongodb)
        {
            skip(&name, crate::connection::mongodb_sql_refusal(&name));
            continue;
        }
        // Snowflake needs its pinned ADBC driver path (which inspection must neither
        // download nor set in the process environment) and OAuth refresh-token exchange
        // (whose rotated token inspection has no channel to save). Skip both declared
        // Snowflake connections and an implicit `engine: snowflake` connection up front
        // in `arc sql query` / `arc table describe`, while `attach_one_read_only`
        // (called by `arc database`, which prepares both) passes `allow_snowflake = true`.
        let is_declared_snowflake = one
            .connections
            .get(&name)
            .is_some_and(|c| c.r#type == crate::connection::ConnectionType::Snowflake);
        let is_implicit_snowflake = name == crate::connection::IMPLICIT_ENGINE_ALIAS
            && crate::connection::ConnectionType::from_engine_name(&one.engine)
                == Some(crate::connection::ConnectionType::Snowflake);
        if !allow_snowflake && (is_declared_snowflake || is_implicit_snowflake) {
            let suggestion = if is_implicit_snowflake {
                "a Protocol step or a declared connection with `arc database query`".to_string()
            } else {
                format!("`arc database query --connection {name}` or a Protocol step")
            };
            skip(
                &name,
                format!(
                    "connection '{name}' is Snowflake, which arc sql query and arc table \
                     describe do not attach (it requires the pinned ADBC driver and OAuth \
                     token handling); use {suggestion}"
                ),
            );
            continue;
        }
        // Built first as though every extension were installed, so an extension `arc run`
        // would refuse is named as `arc run` names it, installed or not.
        let build = |installed| connection_prelude_within(&one, dir, &env, &options(installed), pg);
        let prelude = build(None).and_then(|probe| {
            match refused_extensions(&probe.required_extensions, &manifest.extensions, on_hand) {
                Some(reason) if probe.skipped.is_empty() => Ok(Err(reason)),
                _ => build(on_hand.installed.clone()).map(Ok),
            }
        });
        let prelude = match prelude {
            Ok(Ok(prelude)) => prelude,
            Ok(Err(reason)) => {
                skip(&name, reason);
                continue;
            }
            Err(e) => {
                skip(&name, e.to_string());
                continue;
            }
        };
        if let Some(left) = prelude.skipped.first() {
            skip(&name, left.reason.clone());
            continue;
        }
        if let Some(file) = prelude.temp_files.first() {
            skip(
                &name,
                format!(
                    "its credential is handed to DuckDB as a file named by {}, which arc \
                     cannot give the database it opens inside its own process; set {} in \
                     the environment to the path of a key file to inspect through it",
                    file.env_var, file.env_var
                ),
            );
            continue;
        }
        if let Some((var, _)) = prelude
            .env_vars
            .iter()
            .find(|(var, value)| process_env(var).as_ref() != Some(*value))
        {
            skip(
                &name,
                format!(
                    "it reads {var} from DuckDB's environment, and that value comes from \
                     dotenv: or a credential, which arc cannot give the database it opens \
                     inside its own process; set {var} in the environment to inspect \
                     through it"
                ),
            );
            continue;
        }
        if let Some(reason) = attached_preludes.iter().find_map(|prev| {
            crate::connection::check_bigquery_prelude_overlap(prev, &prelude).err()
        }) {
            skip(&name, reason);
            continue;
        }
        let lookup = env.clone();
        let secrets = crate::runner::connection_scrub_list(&one, &lookup, &prelude);
        let failed = prelude
            .attach_statements
            .iter()
            .find_map(|statement| conn.execute_batch(statement).err());
        match failed {
            None => {
                attached_secrets.extend(secrets);
                attached_preludes.push(prelude);
            }
            Some(e) => {
                // A secret made before the ATTACH failed is dropped, so nothing of this
                // connection is left in the session.
                let _ = conn.execute_batch(&format!(
                    "DROP TEMP SECRET IF EXISTS {};",
                    quote(&format!("__arc_conn_{name}"))
                ));
                // Scrubbed of every credential handed to DuckDB so far, this one's too.
                let mut all = attached_secrets.clone();
                all.extend(secrets);
                let said = crate::engine::scrub_secrets(&e.to_string(), &all);
                skip(&name, format!("DuckDB could not attach it: {said}"));
            }
        }
    }
    attached_secrets.sort();
    attached_secrets.dedup();
    Attachments {
        skipped,
        secrets: attached_secrets,
    }
}

/// Attach one connection to `conn` under `name`, read-only whatever its `read_only:`
/// says, as inspection attaches a Protocol's ([`attach_connections`]): what `arc database`
/// reads a database through. `env` is where its credentials are read from. A Postgres
/// server is told to stop any statement after `statement_timeout_ms`.
///
/// Nothing is installed: see [`install_for_one`]. Returns every credential DuckDB was
/// handed, to scrub from what it says back, or the reason the connection could not be
/// attached, already scrubbed.
pub(crate) fn attach_one_read_only(
    conn: &Connection,
    name: &str,
    connection: &crate::connection::Connection,
    dir: &Path,
    env: &HashMap<String, String>,
    pg: PostgresSession<'_>,
    pins: &crate::engine::ExtensionPins,
) -> std::result::Result<Vec<String>, String> {
    let manifest = one_connection_manifest(name, connection, pins);
    let on_hand = ExtensionsOnHand::read(conn);
    let process_env = |var: &str| std::env::var(var).ok();
    let attached =
        attach_connections_with(conn, &manifest, dir, env, &process_env, &on_hand, pg, true);
    match attached.skipped.into_iter().next() {
        Some(skipped) => Err(skipped.reason),
        None => Ok(attached.secrets),
    }
}

/// A manifest declaring `connection` alone, as `name`, carrying `pins` so vetted
/// third-party extensions (such as `mssql`) are checked against the Protocol's pins
/// before loading.
fn one_connection_manifest(
    name: &str,
    connection: &crate::connection::Connection,
    pins: &crate::engine::ExtensionPins,
) -> crate::manifest::Manifest {
    let mut manifest = crate::manifest::Manifest::new_project("arc_database");
    manifest.connections = [(name.to_string(), connection.clone())]
        .into_iter()
        .collect();
    manifest.extensions = pins.clone();
    manifest
}

/// Validate that `connection`'s prelude and required extensions pass local vetting and
/// `pins` before installing or exchanging remote credentials (such as Snowflake OAuth).
pub(crate) fn check_one_extensions_for_open(
    conn: &Connection,
    name: &str,
    connection: &crate::connection::Connection,
    dir: &Path,
    env: &HashMap<String, String>,
    pins: &crate::engine::ExtensionPins,
) -> std::result::Result<(), String> {
    let manifest = one_connection_manifest(name, connection, pins);
    let on_hand = ExtensionsOnHand::read(conn);
    let options = PreludeOptions {
        mode: PreludeMode::BestEffort,
        force_read_only: true,
        include_install: true,
        statically_linked: on_hand.linked.clone(),
        installed_extensions: None,
    };
    let probe =
        connection_prelude_within(&manifest, dir, env, &options, PostgresSession::default())
            .map_err(|e| e.to_string())?;
    if let Some(skipped) = probe.skipped.first() {
        return Err(skipped.reason.clone());
    }
    if let Some(reason) =
        refused_extensions(&probe.required_extensions, &manifest.extensions, &on_hand)
    {
        return Err(reason);
    }
    Ok(())
}

/// Install the extension `connection` needs where DuckDB does not hold it and a run
/// would admit it, before [`attach_one_read_only`]: someone who asks to see a database
/// has asked for what reaches it, where a Protocol only being read has not. Also honours
/// an explicit `offline` flag (such as `arc run --offline`) in addition to
/// `ARCFORM_OFFLINE`. Returns the reason it could not be installed when offline or the
/// download fails.
pub(crate) fn install_for_one(
    conn: &Connection,
    name: &str,
    connection: &crate::connection::Connection,
    dir: &Path,
    env: &HashMap<String, String>,
    pins: &crate::engine::ExtensionPins,
    offline: bool,
) -> std::result::Result<(), String> {
    let manifest = one_connection_manifest(name, connection, pins);
    install_missing(
        conn,
        &manifest,
        dir,
        env,
        &ExtensionsOnHand::read(conn),
        offline,
    )
}

/// Install each extension `manifest`'s connections need that DuckDB does not hold, where
/// a run would admit it ([`refused_extensions`]) and arc may use the network. One that is
/// refused, or cannot be read, is left for [`attach_connections`] to name.
fn install_missing(
    conn: &Connection,
    manifest: &crate::manifest::Manifest,
    dir: &Path,
    env: &HashMap<String, String>,
    on_hand: &ExtensionsOnHand,
    offline: bool,
) -> std::result::Result<(), String> {
    let Some(installed) = &on_hand.installed else {
        return Ok(());
    };
    let options = PreludeOptions {
        mode: PreludeMode::BestEffort,
        force_read_only: true,
        include_install: true,
        statically_linked: on_hand.linked.clone(),
        installed_extensions: None,
    };
    let Ok(probe) =
        connection_prelude_within(manifest, dir, env, &options, PostgresSession::default())
    else {
        return Ok(());
    };
    let missing: Vec<&str> = probe
        .required_extensions
        .iter()
        .map(|required| required.name.as_str())
        .filter(|name| {
            let name = name.to_lowercase();
            // DuckDB lists the scanners under a longer name than `INSTALL` takes.
            let scanner = format!("{name}_scanner");
            ![&name, &scanner]
                .iter()
                .any(|n| installed.contains(*n) || on_hand.linked.contains(*n))
        })
        .collect();
    if missing.is_empty()
        || !probe.skipped.is_empty()
        || refused_extensions(&probe.required_extensions, &manifest.extensions, on_hand).is_some()
    {
        return Ok(());
    }
    if crate::local_assets::run_plan::offline_from_env() {
        return Err(format!(
            "it needs the {} extension, which DuckDB does not hold, and ARCFORM_OFFLINE \
             is set; unset ARCFORM_OFFLINE once to let arc install the extension",
            missing.join(" and ")
        ));
    }
    if offline {
        return Err(format!(
            "it needs the {} extension, which DuckDB does not hold, and arc is offline; \
             run online once to let arc install the extension",
            missing.join(" and ")
        ));
    }
    for statement in &probe.install_statements {
        conn.execute_batch(statement).map_err(|e| {
            format!(
                "DuckDB could not install the {} extension it needs: {e}",
                missing.join(" and ")
            )
        })?;
    }
    Ok(())
}

impl Inspection {
    /// Attach the Protocol's connections, once: see [`attach_connections`]. Nothing is
    /// run for a Protocol with no connection.
    fn attach(&mut self) {
        if self.attached || !self.has_connections {
            return;
        }
        self.attached = true;
        let dotenv = crate::runner::load_dotenv_files(&self.dir, &self.manifest.dotenv);
        let lookup = crate::runner::connection_lookup(&dotenv);
        let on_hand = ExtensionsOnHand::read(&self.conn);
        let attached = attach_connections(
            &self.conn,
            &self.manifest,
            &self.dir,
            &lookup,
            &|var| std::env::var(var).ok(),
            &on_hand,
            PostgresSession::default(),
        );
        self.skipped = attached.skipped;
        self.secrets = attached.secrets;
        // What a declared connection's extension reads from the environment by itself
        // (`PGPASSWORD` for one naming no password), from the longer floor.
        self.secrets.extend(
            crate::runner::ambient_connection_secrets(&self.manifest, &dotenv)
                .into_iter()
                .filter(|v| v.len() >= crate::engine::MIN_HEURISTIC_SECRET_LEN),
        );
        self.secrets.sort();
        self.secrets.dedup();
    }

    /// Whether `table`, as a reader names it, starts with a connection's name: the
    /// catalogue it would be attached as.
    fn names_a_connection(&self, table: &str) -> bool {
        table.split_once('.').is_some_and(|(first, _)| {
            let first = first.trim_matches('"');
            first.eq_ignore_ascii_case(IMPLICIT_ENGINE_ALIAS)
                || self
                    .manifest
                    .connections
                    .keys()
                    .any(|name| name.eq_ignore_ascii_case(first))
        })
    }

    /// `message`, from DuckDB or a refusal of arc's, with every credential of an attached
    /// connection scrubbed, and the reason each skipped connection it names was not
    /// attached added. `table`, when given, is the name the reader asked for, whose first
    /// part may name a skipped connection's catalogue.
    fn explain(&self, message: &str, table: Option<&str>) -> String {
        let mut out = crate::engine::scrub_secrets(message, &self.secrets);
        let lower = out.to_lowercase();
        // `app_db.orders` asked for by name: its first part is the catalogue.
        let named_in_table = |name: &str| {
            table
                .and_then(|t| t.split_once('.'))
                .is_some_and(|(first, _)| first.trim_matches('"').eq_ignore_ascii_case(name))
        };
        for skipped in &self.skipped {
            let name = skipped.name.to_lowercase();
            let named = lower.contains(&format!("\"{name}\""))
                || lower.contains(&format!("\"{name}."))
                || named_in_table(&name);
            if named {
                out.push_str(&format!(
                    "\nconnection '{}' is not attached: {}",
                    skipped.name, skipped.reason
                ));
            }
        }
        out
    }

    /// `e` as [`Inspection::explain`] words it, as a refusal.
    fn explain_error(&self, e: Error, table: Option<&str>) -> Error {
        match e {
            Error::Io(io) => refusal(self.explain(&io.to_string(), table)),
            other => other,
        }
    }
}

/// The Protocol's manifest, and its database opened read-only: see [`open_read_only`].
fn open_local(
    dir: &Path,
    target: Option<&str>,
) -> Result<(crate::manifest::Manifest, Connection, PathBuf)> {
    let manifest = crate::manifest::Manifest::load_on_target(dir, target)?;
    let path = manifest.db_path(dir)?;
    if !path.is_file() {
        let run = match target {
            Some(name) => format!("arc run --target {name}"),
            None => "arc run".to_string(),
        };
        return Err(refusal(format!(
            "no database for this Protocol yet at {}: run the Protocol ({run}) to make it",
            path.display()
        )));
    }
    let config = Config::default()
        .access_mode(AccessMode::ReadOnly)
        .and_then(|c| c.with("autoinstall_known_extensions", "false"))
        .map_err(db_error)?;
    let conn = crate::scratch_duckdb::open_with_flags(&path, config).map_err(|e| {
        if is_lock_error(&e.to_string()) {
            lock_refusal(&path)
        } else {
            db_error(e)
        }
    })?;
    Ok((manifest, conn, path))
}

/// The refusal for a database file another process holds.
fn lock_refusal(path: &Path) -> Error {
    refusal(format!(
        "the Protocol's database at {} is in use by another process; try again when the run or app holding it has finished",
        path.display()
    ))
}

/// DuckDB's own wording when another process holds the file.
const LOCK_WORDING: [&str; 2] = ["Could not set lock on file", "Conflicting lock is held"];

fn is_lock_error(message: &str) -> bool {
    LOCK_WORDING.iter().any(|w| message.contains(w))
}

/// A refusal printed as its message alone: `Error::Io`'s text has no prefix, and a
/// missing database or a missing table is not an invalid manifest.
fn refusal(message: String) -> Error {
    Error::Io(std::io::Error::other(message))
}

fn db_error(e: duckdb::Error) -> Error {
    refusal(format!("database: {e}"))
}

/// A SQL identifier, quoted: wrapped in `"` with each `"` inside doubled.
pub(crate) fn quote(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// The select-list expression that gives the value of `expr`, a column of DuckDB
/// type `ty`, as JSON text. A HUGEINT or UHUGEINT at the top level of a row comes
/// back as a JSON number while it lies within ±2^53, where a double holds every
/// integer exactly, and as a JSON string of its exact digits outside that range. A
/// DECIMAL of more than 15 digits at the top level of a row is always cast to text,
/// so it comes back as a string of its exact digits rather than a rounded number. A
/// value nested in a LIST, STRUCT or MAP is written as DuckDB's `to_json` writes it.
fn json_value_sql(expr: &str, ty: &str) -> String {
    const EXACT: u64 = 1 << 53;
    // A UHUGEINT is compared with no negative bound: DuckDB reads a negative literal
    // beside one as a HUGEINT, which the widest UHUGEINTs overflow.
    let exact = match ty.trim().to_ascii_uppercase().as_str() {
        "HUGEINT" => format!("{expr} BETWEEN -{EXACT} AND {EXACT}"),
        "UHUGEINT" => format!("{expr} <= {EXACT}"),
        _ if is_wide_decimal(ty) => return format!("to_json({expr}::VARCHAR)"),
        _ => return format!("to_json({expr})"),
    };
    format!("CASE WHEN {exact} THEN to_json({expr}::BIGINT) ELSE to_json({expr}::VARCHAR) END")
}

/// Whether a column of DuckDB type `ty` is a DECIMAL whose numbers a double cannot
/// hold exactly.
fn is_wide_decimal(ty: &str) -> bool {
    let ty = ty.trim().to_ascii_uppercase();
    // A DECIMAL at the top level of a row: its type ends at the `)` of its
    // precision and scale. `DECIMAL(38,2)[]` or a STRUCT holding one is a nested
    // value, written as DuckDB's `to_json` writes it.
    if !ty.ends_with(')') {
        return false;
    }
    let precision = ty
        .strip_prefix("DECIMAL(")
        .or_else(|| ty.strip_prefix("NUMERIC("))
        .and_then(|rest| rest.split([',', ')']).next())
        .and_then(|p| p.trim().parse::<u32>().ok());
    precision.is_some_and(|p| p > 15)
}

/// One cell of `to_json` text as a JSON value. DuckDB writes a non-finite double as
/// a bare `NaN`, `Infinity` or `-Infinity`, which is not JSON; a cell that does not
/// parse is kept as a JSON string of DuckDB's text, never an error.
fn cell_value(text: Option<&str>) -> Value {
    match text {
        None => Value::Null,
        Some(text) => {
            serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string()))
        }
    }
}

/// Read one string cell from an Arrow column produced by DuckDB's `to_json` projection.
fn arrow_string_cell(
    column: &duckdb::arrow::array::ArrayRef,
    column_index: usize,
    row: usize,
) -> std::result::Result<Option<&str>, duckdb::Error> {
    use duckdb::arrow::array::{LargeStringArray, StringArray, StringViewArray};
    use duckdb::arrow::datatypes::DataType;

    if column.is_null(row) {
        return Ok(None);
    }
    match column.data_type() {
        DataType::Utf8 => column
            .as_any()
            .downcast_ref::<StringArray>()
            .map(|a| Some(a.value(row)))
            .ok_or_else(|| {
                duckdb::Error::InvalidColumnType(
                    column_index,
                    "Utf8".into(),
                    duckdb::types::Type::Text,
                )
            }),
        DataType::LargeUtf8 => column
            .as_any()
            .downcast_ref::<LargeStringArray>()
            .map(|a| Some(a.value(row)))
            .ok_or_else(|| {
                duckdb::Error::InvalidColumnType(
                    column_index,
                    "LargeUtf8".into(),
                    duckdb::types::Type::Text,
                )
            }),
        DataType::Utf8View => column
            .as_any()
            .downcast_ref::<StringViewArray>()
            .map(|a| Some(a.value(row)))
            .ok_or_else(|| {
                duckdb::Error::InvalidColumnType(
                    column_index,
                    "Utf8View".into(),
                    duckdb::types::Type::Text,
                )
            }),
        DataType::Null => Ok(None),
        other => Err(duckdb::Error::InvalidColumnType(
            column_index,
            format!("{other:?}"),
            duckdb::types::Type::Text,
        )),
    }
}

/// The rows `sql` returns, each an array of its `width` cells read by [`cell_value`].
/// Each cell of `sql`'s select list is one `to_json` text, as [`json_value_sql`]
/// writes it.
fn json_rows(
    conn: &Connection,
    sql: &str,
    width: usize,
) -> std::result::Result<Vec<Value>, duckdb::Error> {
    let mut stmt = conn.prepare(sql)?;
    stmt.query_map([], |r| {
        (0..width)
            .map(|i| {
                r.get::<_, Option<String>>(i)
                    .map(|text| cell_value(text.as_deref()))
            })
            .collect::<std::result::Result<Vec<_>, _>>()
            .map(Value::Array)
    })?
    .collect()
}

/// What the table or view `table` holds: its row count, each column's name, type and
/// null count, and up to five rows, each an array of the row's values as DuckDB's
/// `to_json` writes them, in the order of `columns`. A value JSON cannot carry as
/// DuckDB writes it (`NaN`, `Infinity`) and a number a double cannot hold exactly
/// come back as strings: see [`json_value_sql`] and [`cell_value`].
///
/// `table` is `schema.table` or a bare name. A bare name is the one in `main` if
/// there is one, else the one schema that holds it. Only the Protocol's own database is
/// looked in: a connection's attached catalogue never answers for a name, so a table it
/// shares a name with is not described, and a view over it is.
///
/// The name is found before any connection is attached, so no attached catalogue is
/// listed for it. A base table is then described with nothing attached, since it reads
/// nothing remote; a view is described with the connections attached, since it may read
/// one. A name that is not found and starts with a connection's name has the
/// connections attached only to say why that one is not.
pub(crate) fn describe_table(dir: &Path, table: &str, target: Option<&str>) -> Result<Value> {
    describe_with(&mut open_inspection(dir, target)?, table)
}

/// [`describe_table`] on an open inspection, attaching its connections only if needed.
fn describe_with(inspection: &mut Inspection, table: &str) -> Result<Value> {
    let described = match find_table(&inspection.conn, table, &inspection.path) {
        Ok((schema, name)) => {
            if is_view(&inspection.conn, &schema, &name).unwrap_or(true) {
                inspection.attach();
            }
            describe_in(&inspection.conn, &inspection.path, table, &schema, &name)
        }
        Err(e) => {
            if inspection.names_a_connection(table) {
                inspection.attach();
            }
            Err(e)
        }
    };
    described
        .map_err(|e| match e {
            DescribeError::Ours(e) => e,
            DescribeError::Duck(e) => db_error(e),
        })
        .map_err(|e| inspection.explain_error(e, Some(table)))
}

/// Whether `schema.name` in the database DuckDB opened is a view.
fn is_view(
    conn: &Connection,
    schema: &str,
    name: &str,
) -> std::result::Result<bool, duckdb::Error> {
    conn.query_row(
        "SELECT count(*) > 0 FROM information_schema.tables \
         WHERE table_catalog = current_database() AND table_schema = ? AND table_name = ? \
         AND table_type = 'VIEW'",
        [schema, name],
        |r| r.get(0),
    )
}

enum DescribeError {
    Ours(Error),
    Duck(duckdb::Error),
}

impl From<duckdb::Error> for DescribeError {
    fn from(e: duckdb::Error) -> Self {
        DescribeError::Duck(e)
    }
}

fn ours(message: String) -> DescribeError {
    DescribeError::Ours(refusal(message))
}

/// The name that can be passed back: bare in `main`, `schema.table` elsewhere.
fn display(schema: &str, name: &str) -> String {
    if schema == "main" {
        name.to_string()
    } else {
        format!("{schema}.{name}")
    }
}

/// Which `(schema, table)` the caller means, or why it cannot be told.
fn resolve(
    entries: &[(String, String)],
    table: &str,
    path: &Path,
) -> std::result::Result<(String, String), DescribeError> {
    let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    if let Some((schema, name)) = table.split_once('.')
        && let Some((s, n)) = entries
            .iter()
            .find(|(s, n)| same(s, schema) && same(n, name))
    {
        return Ok((s.clone(), n.clone()));
    }
    let candidates: Vec<&(String, String)> =
        entries.iter().filter(|(_, n)| same(n, table)).collect();
    if let Some((s, n)) = candidates.iter().find(|(s, _)| s == "main") {
        return Ok((s.clone(), n.clone()));
    }
    match candidates.as_slice() {
        [(s, n)] => Ok((s.clone(), n.clone())),
        [] => {
            let mut names: Vec<String> = entries.iter().map(|(s, n)| display(s, n)).collect();
            names.sort();
            names.dedup();
            Err(ours(format!(
                "no table or view named {table} in {}; the tables are: {}",
                path.display(),
                names.join(", ")
            )))
        }
        several => {
            let mut names: Vec<String> = several.iter().map(|(s, n)| format!("{s}.{n}")).collect();
            names.sort();
            Err(ours(format!(
                "{table} is in more than one schema in {}; name one of: {}",
                path.display(),
                names.join(", ")
            )))
        }
    }
}

/// Which `(schema, table)` of the database `table` names, or why none does. Only the
/// database DuckDB opened is read (`current_database()`), never a catalogue attached
/// beside it.
fn find_table(
    conn: &Connection,
    table: &str,
    path: &Path,
) -> std::result::Result<(String, String), DescribeError> {
    let mut stmt = conn.prepare(
        "SELECT table_schema, table_name FROM information_schema.tables \
         WHERE table_catalog = current_database() \
         AND table_schema NOT IN ('information_schema', 'pg_catalog') \
         AND NOT starts_with(table_schema, '_arcform_')",
    )?;
    let entries: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    resolve(&entries, table, path)
}

/// The table `table` names in the Protocol's database `conn` is open on, as its
/// quoted `schema.table`, or the refusal.
pub(crate) fn locate_table(
    conn: &Connection,
    table: &str,
    path: &Path,
) -> Result<(String, String)> {
    find_table(conn, table, path).map_err(|e| match e {
        DescribeError::Ours(e) => e,
        DescribeError::Duck(e) => db_error(e),
    })
}

/// What `schema.name`, found for the name `table` a reader asked for, holds.
fn describe_in(
    conn: &Connection,
    path: &Path,
    table: &str,
    schema: &str,
    name: &str,
) -> std::result::Result<Value, DescribeError> {
    // Named in full, so a catalogue attached under the schema's name cannot answer.
    let database: String = conn.query_row("SELECT current_database()", [], |r| r.get(0))?;
    let quoted = format!("{}.{}.{}", quote(&database), quote(schema), quote(name));

    let mut stmt = conn.prepare(&format!(
        "SELECT column_name, column_type FROM (DESCRIBE {quoted})"
    ))?;
    let described: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;

    let mut select = String::from("SELECT count(*)");
    for (column, _) in &described {
        select.push_str(&format!(", count(*) - count({})", quote(column)));
    }
    select.push_str(&format!(" FROM {quoted}"));
    let counts: Vec<i64> = conn.query_row(&select, [], |r| {
        (0..=described.len()).map(|i| r.get::<_, i64>(i)).collect()
    })?;

    let columns: Vec<Value> = described
        .iter()
        .zip(&counts[1..])
        .map(|((column, ty), nulls)| json!({ "name": column, "type": ty, "null_count": nulls }))
        .collect();

    // Each value is converted on its own, with no alias for the row, so a column
    // named like the alias cannot shadow it, and the values keep the column order.
    let values: Vec<String> = described
        .iter()
        .map(|(column, ty)| json_value_sql(&quote(column), ty))
        .collect();
    let sample = json_rows(
        conn,
        &format!(
            "SELECT {} FROM {quoted} LIMIT {SAMPLE_ROWS}",
            values.join(", ")
        ),
        described.len(),
    )?;

    Ok(json!({
        "table": table,
        "database": path.display().to_string(),
        "row_count": counts[0],
        "columns": columns,
        "sample": sample,
    }))
}

/// What `arc sql query` and the `sql_query` tool give after the results: how to
/// keep a query as a step, from the command line and from `arc mcp`.
const KEEP: &str =
    "to keep a query as a step: `arc sql record '<statement>' --name <name>` (MCP: sql_record)";

/// The start of every refusal the gate makes.
const GATE_REFUSAL: &str =
    "only read-only SELECT statements can be queried; refused before anything ran";

/// The most rows `query` returns for each statement.
pub(crate) const MAX_LIMIT: usize = 100_000;

/// How many rows past `limit` [`query`] counts in the same pass before stopping
/// and reporting a lower bound (`rows_held_back_exact: false`).
const HELD_BACK_BOUND: usize = 100_000;

/// The query nodes a SELECT statement is made of, as `json_serialize_sql` names them:
/// a plain SELECT, a UNION and its kin, and a WITH.
const SELECT_NODES: [&str; 4] = [
    "SELECT_NODE",
    "SET_OPERATION_NODE",
    "CTE_NODE",
    "RECURSIVE_CTE_NODE",
];

/// Run the SELECT statements in `sql` against the Protocol's database in `dir`,
/// read-only, and return each one's columns and up to `limit` rows.
///
/// **The gate.** Before anything runs, the whole text is handed to DuckDB's
/// `json_serialize_sql` on the read-only connection. It serialises SELECT statements
/// alone, so if it reports an error (a statement of another kind, or text it cannot
/// parse), or a statement in it is not a SELECT, the whole text is refused and none
/// of it runs. The read-only connection is the backstop for a SELECT that would
/// still write, such as one calling `nextval`. A SELECT may still read the files
/// and URLs it names (see [`open_read_only`]); the database is never written.
///
/// **Each statement.** The statements are the ones DuckDB's parse split the text
/// into for the gate, each turned back into SQL by `json_deserialize_sql`. One nested
/// past the 256 levels that function reads runs as typed instead, once DuckDB reads
/// its text as the tree the gate admitted (see [`as_typed`]). Each statement's
/// columns and types come from `DESCRIBE`, and its rows from the statement wrapped
/// as a subquery whose columns are renamed by position, so a column name cannot
/// shadow another, each value read as [`describe_table`]'s sample is. The statement
/// runs once in a single bounded streaming pass: only the first `limit` rows are
/// converted to JSON, and rows past `limit` are counted up to [`HELD_BACK_BOUND`]
/// (100,000) more rows. When more than `limit` rows come back, `capped` is true,
/// `rows_held_back` says how many rows past `limit` were counted, and
/// `rows_held_back_exact` says whether that count is exact (`false` when the count
/// hits the 100,000-row bound, making `rows_held_back` a lower bound). If counting
/// fails after the `limit` rows have been fetched and `capped` is known to be true,
/// the fetched rows are kept with `rows_held_back` null, `rows_held_back_exact`
/// false, and `rows_held_back_error` carrying the scrubbed message.
///
/// **Connections.** The Protocol's connections are attached read-only where they can
/// be ([`open_with_connections`]), so a statement may read `<connection>.<table>` and a
/// view over one. For a Protocol with connections, the gate also refuses a statement
/// calling a function that can send SQL to a connection's database
/// ([`sends_sql_to_a_connection`]). A connection left unattached is not an error until a statement
/// names its catalogue; that statement's error then says why it was left.
///
/// **Errors.** A statement that fails while fetching its rows (or before capping is
/// observed) gives `{"statement": n, "error": <DuckDB's message>}` in its place,
/// and the others' results are kept. When a statement fails in a later chunk while
/// counting rows past `limit` after the `limit` rows were fetched and capping is
/// already observed, those rows are kept with `capped: true`, `rows_held_back: null`,
/// `rows_held_back_exact: false`, and `rows_held_back_error` carrying the scrubbed
/// message (not listed by [`failed_statements`]). DuckDB's message has every
/// credential of an attached connection scrubbed.
/// The `Err` this returns is a refusal before anything ran: the gate, a `limit`
/// above [`MAX_LIMIT`], a database that is missing or held by another process.
pub(crate) fn query(dir: &Path, sql: &str, limit: usize, target: Option<&str>) -> Result<Value> {
    if limit > MAX_LIMIT {
        return Err(refusal(format!(
            "the limit is at most {MAX_LIMIT} rows for each statement; {limit} was asked for"
        )));
    }
    let inspection = open_with_connections(dir, target)?;
    let conn = &inspection.conn;
    // Keep DuckDB's streaming result buffer small so `run_statement` receives
    // chunks incrementally instead of pre-buffering up to 10 MiB before
    // yielding the first chunk; a failure while counting later chunks then
    // leaves the already-fetched rows intact.
    conn.execute_batch("SET streaming_buffer_size = '1KB'")
        .map_err(db_error)?;
    let statements = gate(conn, sql, inspection.has_connections)
        .map_err(|e| inspection.explain_error(e, None))?;
    let explain = |message: &str| inspection.explain(message, None);
    let results: Vec<Value> = statements
        .iter()
        .enumerate()
        .map(|(index, statement)| {
            // DuckDB plans a nested statement by recursion too, on the stack it is called on.
            crate::sql_tree::on_deep_stack(|| {
                run_statement(conn, index + 1, statement, limit, &explain)
            })
            .unwrap_or_else(|e| {
                json!({
                    "statement": index + 1,
                    "error": explain(&e.to_string()),
                })
            })
        })
        .collect();
    Ok(json!({ "results": results, "keep": KEEP }))
}

/// The numbers of the statements in a [`query`] answer that failed while running.
pub(crate) fn failed_statements(answer: &Value) -> Vec<u64> {
    answer["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r.get("error").is_some())
        .filter_map(|r| r["statement"].as_u64())
        .collect()
}

/// The prefixes of the functions a connection's extension adds, each of which may send
/// SQL to the connection's database, reach it outside the read-only catalogue, or write
/// to it (`postgres_query`, `postgres_execute`, `mysql_query`, `sqlite_scan`,
/// `sqlite_attach`, `bigquery_execute`, `snowflake_query`, `ducklake_expire_snapshots`,
/// `ducklake_cleanup_old_files`, `mssql_exec`, `databricks_query`, and their kin).
const CONNECTION_FUNCTION_PREFIXES: [&str; 11] = [
    "postgres_",
    "mysql_",
    "sqlite_",
    "bigquery_",
    "snowflake_",
    "athena_",
    "redshift_",
    "ducklake_",
    "md_",
    "mssql_",
    "databricks_",
];

/// Words in a function's name that mark one which may run SQL or a plan handed to it
/// as an argument, which the gate cannot read into, beyond [`crate::engine::RUNS_SQL`]:
/// DuckDB 2.0.1's `query_table` and `json_serialize_plan` (which binds, so plans the
/// remote query) among them, and any later one named alike. Failing
/// closed: a harmless function so named (`current_query`) is refused too.
const RUNS_SQL_WORDS: [&str; 5] = ["execute", "query", "serializ", "substrait", "prepare"];

/// The functions named like [`RUNS_SQL_WORDS`] that only parse SQL text into a tree or
/// back, and run nothing.
const PARSES_ONLY: [&str; 2] = ["json_serialize_sql", "json_deserialize_sql"];

/// Whether a call of `function` may send SQL to a connection's database: any function a
/// connection's extension adds ([`CONNECTION_FUNCTION_PREFIXES`]), each function the
/// extension guard knows runs SQL held in its argument ([`crate::engine::RUNS_SQL`]), and
/// any whose name says it may run SQL or a plan given to it ([`RUNS_SQL_WORDS`]), save
/// the parse-only ones ([`PARSES_ONLY`]).
fn sends_sql_to_a_connection(function: &str) -> bool {
    let function = function.to_ascii_lowercase();
    crate::engine::RUNS_SQL.contains(&function.as_str())
        || CONNECTION_FUNCTION_PREFIXES
            .iter()
            .any(|prefix| function.starts_with(prefix))
        || (RUNS_SQL_WORDS.iter().any(|word| function.contains(word))
            && !PARSES_ONLY.contains(&function.as_str()))
}

/// The first function or table function called anywhere in a statement's serialised
/// tree (a subquery, a CTE, an argument) that [`sends_sql_to_a_connection`].
fn connection_call(node: &Value) -> Option<String> {
    match node {
        Value::Object(map) => {
            if let Some(Value::String(name)) = map.get("function_name")
                && sends_sql_to_a_connection(name)
            {
                return Some(name.clone());
            }
            map.values().find_map(connection_call)
        }
        Value::Array(items) => items.iter().find_map(connection_call),
        _ => None,
    }
}

/// The SQL of each statement in `sql`, or the gate's refusal: see [`query`]. With
/// `connections` (the Protocol attaches some), a statement calling a function that
/// sends SQL to a connection is refused too: the connections are attached read-only,
/// and such a call would reach their databases past that.
fn gate(conn: &Connection, sql: &str, connections: bool) -> Result<Vec<String>> {
    crate::sql_tree::on_deep_stack(|| gate_on_deep_stack(conn, sql, connections))
}

fn gate_on_deep_stack(conn: &Connection, sql: &str, connections: bool) -> Result<Vec<String>> {
    let serialised: String = conn
        .query_row("SELECT json_serialize_sql(?::VARCHAR)", [sql], |r| r.get(0))
        .map_err(db_error)?;
    let refuse = |why: String| refusal(format!("{GATE_REFUSAL}: {why}"));
    let parsed = crate::sql_tree::parse(&serialised).map_err(refuse)?;
    if parsed["error"] != Value::Bool(false) {
        let message = parsed["error_message"]
            .as_str()
            .unwrap_or("DuckDB could not read the text");
        // DuckDB's own wording here names its serialiser, not the query; a parser
        // error is passed through as DuckDB gives it.
        if message.contains("Only SELECT statements can be serialized") {
            return Err(refuse("a statement is not a SELECT".to_string()));
        }
        return Err(refuse(message.to_string()));
    }
    let statements = parsed["statements"].as_array().cloned().unwrap_or_default();
    if statements.is_empty() {
        return Err(refuse("the text holds no SQL statement".to_string()));
    }
    for (index, statement) in statements.iter().enumerate() {
        let node = statement["node"]["type"].as_str().unwrap_or("");
        if !SELECT_NODES.contains(&node) {
            return Err(refuse(format!(
                "statement {} is not a SELECT (DuckDB reads it as {node})",
                index + 1
            )));
        }
        if connections && let Some(function) = connection_call(statement) {
            return Err(refuse(format!(
                "statement {} calls {function}, which can send SQL to a connection's \
                 database; read the attached catalogue as <connection>.<schema>.<table> \
                 instead",
                index + 1
            )));
        }
    }
    statements
        .iter()
        .map(|statement| {
            let one = json!({ "error": false, "statements": [statement] }).to_string();
            conn.query_row("SELECT json_deserialize_sql(?::JSON)", [one], |r| {
                r.get::<_, String>(0)
            })
            .or_else(|e| as_typed(conn, sql, statement).ok_or_else(|| db_error(e)))
        })
        .collect()
}

/// The text in `sql` of the statement whose tree is `gated`, for one `json_deserialize_sql`
/// cannot write back: it stops at 256 levels of JSON, which 84 subtractions pass.
///
/// DuckDB's tree says where its nodes start in `sql`, so the text runs from a `;` before the
/// first of them to a `;` after the last. A `;` may be inside a comment there, so the pairs
/// are tried nearest first, and only a text DuckDB reads as `gated`, the tree the gate admitted, is
/// answered: nothing runs that the gate did not read. Found without `sql_tokenize`, which the
/// DuckDB compiled into a release build does not have.
fn as_typed(conn: &Connection, sql: &str, gated: &Value) -> Option<String> {
    /// The most texts tried, so that text full of `;` is not parsed without end.
    const TRIED: usize = 64;
    let (first, last) = located(gated)?;
    let semicolons = || sql.match_indices(';').map(|(at, _)| at);
    let mut starts: Vec<usize> = semicolons().map(|at| at + 1).collect();
    starts.retain(|at| *at <= first);
    starts.insert(0, 0);
    starts.reverse();
    let ends: Vec<usize> = semicolons()
        .filter(|at| *at > last)
        .chain([sql.len()])
        .collect();
    let shape = crate::record::unlocated(gated);
    let text = (0..starts.len() + ends.len())
        .flat_map(|away| (0..=away).map(move |back| (back, away - back)))
        .filter_map(|(start, end)| sql.get(*starts.get(start)?..*ends.get(end)?))
        .take(TRIED)
        .find(|text| {
            conn.query_row("SELECT json_serialize_sql(?::VARCHAR)", [text], |r| {
                r.get::<_, String>(0)
            })
            .ok()
            .and_then(|json| crate::sql_tree::parse(&json).ok())
            .is_some_and(|tree| {
                tree["statements"].as_array().is_some_and(|statements| {
                    matches!(statements.as_slice(), [one] if crate::record::unlocated(one) == shape)
                })
            })
        })?;
    // The new line ends a comment the text closes with, which would hide what follows it.
    Some(format!("{}\n", text.trim()))
}

/// Where the first and the last node of `tree` that has a place start, in bytes of the text
/// DuckDB parsed. DuckDB gives a node with no place the largest 64-bit number.
fn located(tree: &Value) -> Option<(usize, usize)> {
    let widest = |a: (usize, usize), b: (usize, usize)| (a.0.min(b.0), a.1.max(b.1));
    match tree {
        Value::Object(node) => {
            let own = node
                .get("query_location")
                .and_then(Value::as_u64)
                .filter(|at| *at != u64::MAX)
                .and_then(|at| usize::try_from(at).ok())
                .map(|at| (at, at));
            node.values().filter_map(located).chain(own).reduce(widest)
        }
        Value::Array(items) => items.iter().filter_map(located).reduce(widest),
        _ => None,
    }
}

/// Gate `sql` as a single read-only DuckDB `SELECT` statement: refuses anything that is
/// not one `SELECT`, and when `connections` is true refuses any call that could send SQL
/// to a connection outside its read-only catalogue.
pub(crate) fn gate_single_select(
    conn: &Connection,
    sql: &str,
    connections: bool,
) -> Result<String> {
    let mut statements = gate(conn, sql, connections)?;
    if statements.len() != 1 {
        return Err(refusal(format!(
            "{GATE_REFUSAL}: expected one SELECT statement, found {}",
            statements.len()
        )));
    }
    Ok(statements.remove(0))
}

/// Read every column and row of a Parquet file into the same JSON shapes [`query`]
/// returns: `(columns, rows)` where each column is `{"name": ..., "type": ...}` and each
/// row is an array of JSON values in column order.
#[cfg(feature = "mcp")]
pub(crate) fn read_parquet_json(path: &Path) -> Result<(Vec<Value>, Vec<Value>)> {
    let conn = crate::scratch_duckdb::open_in_memory().map_err(db_error)?;
    let path_str = path.to_str().ok_or_else(|| {
        refusal(format!(
            "cannot read parquet path {}: not valid UTF-8",
            path.display()
        ))
    })?;
    let lit = format!("'{}'", path_str.replace('\'', "''"));
    let select = format!("SELECT * FROM read_parquet({lit})");
    let mut desc_stmt = conn
        .prepare(&format!(
            "SELECT column_name, column_type FROM (DESCRIBE ({select}))"
        ))
        .map_err(db_error)?;
    let described: Vec<(String, String)> = desc_stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(db_error)?
        .collect::<std::result::Result<_, _>>()
        .map_err(db_error)?;

    let columns: Vec<Value> = described
        .iter()
        .map(|(name, ty)| json!({ "name": name, "type": ty }))
        .collect();
    if described.is_empty() {
        return Ok((columns, Vec::new()));
    }

    let renamed: Vec<String> = (0..described.len()).map(|i| format!("c{i}")).collect();
    let values: Vec<String> = described
        .iter()
        .zip(&renamed)
        .map(|((_, ty), col)| json_value_sql(&format!("q.{col}"), ty))
        .collect();
    let sql = format!(
        "SELECT {} FROM ({select}) AS q({})",
        values.join(", "),
        renamed.join(", ")
    );
    let mut rows = Vec::new();
    let mut stmt = conn.prepare(&sql).map_err(db_error)?;
    let stream = stmt.stream_arrow([]).map_err(db_error)?;
    for batch_result in stream {
        let batch = batch_result.map_err(db_error)?;
        for r in 0..batch.num_rows() {
            let mut row_vals = Vec::with_capacity(described.len());
            for c in 0..described.len() {
                let cell = arrow_string_cell(batch.column(c), c, r).map_err(db_error)?;
                row_vals.push(cell_value(cell));
            }
            rows.push(Value::Array(row_vals));
        }
    }
    Ok((columns, rows))
}

/// One statement's result: see [`query`].
fn run_statement(
    conn: &Connection,
    number: usize,
    statement: &str,
    limit: usize,
    explain: &dyn Fn(&str) -> String,
) -> std::result::Result<Value, duckdb::Error> {
    run_statement_bounded(conn, number, statement, limit, HELD_BACK_BOUND, explain)
}

/// Build the single-pass bounded SQL for `statement`: renames columns by position
/// (`c0`, `c1`, ...), applies `LIMIT fetch` directly over the statement so DuckDB
/// keeps Top-N eligibility on `ORDER BY` queries, numbers the bounded rows, and
/// converts only the first `limit` rows to JSON.
fn bounded_query_sql(
    statement: &str,
    described: &[(String, String)],
    limit: usize,
    fetch: usize,
) -> String {
    let renamed: Vec<String> = (0..described.len()).map(|i| format!("c{i}")).collect();
    let values: Vec<String> = described
        .iter()
        .zip(&renamed)
        .map(|((_, ty), column)| {
            format!(
                "CASE WHEN q.__arc_rn <= {limit} THEN {} END",
                json_value_sql(&format!("q.{column}"), ty)
            )
        })
        .collect();
    let wrapped = format!("({statement}) AS q({})", renamed.join(", "));
    format!(
        "SELECT {} FROM (SELECT *, row_number() OVER () AS __arc_rn FROM (SELECT * FROM {wrapped} LIMIT {fetch})) AS q",
        values.join(", ")
    )
}

/// [`run_statement`] with an explicit held-back counting bound (passed
/// [`HELD_BACK_BOUND`] in production and smaller values in unit tests when needed).
fn run_statement_bounded(
    conn: &Connection,
    number: usize,
    statement: &str,
    limit: usize,
    held_back_bound: usize,
    explain: &dyn Fn(&str) -> String,
) -> std::result::Result<Value, duckdb::Error> {
    let mut stmt = conn.prepare(&format!(
        "SELECT column_name, column_type FROM (DESCRIBE ({statement}))"
    ))?;
    let described: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;

    let fetch = limit.saturating_add(held_back_bound).saturating_add(1);
    let sql = bounded_query_sql(statement, &described, limit, fetch);

    let mut rows: Vec<Value> = Vec::new();
    let mut total_seen: usize = 0;
    let mut count_error: Option<String> = None;

    let mut run_stmt = conn.prepare(&sql)?;
    let stream = run_stmt.stream_arrow([])?;
    for batch_result in stream {
        let batch = match batch_result {
            Ok(batch) => batch,
            Err(e) if total_seen > limit => {
                count_error = Some(explain(&e.to_string()));
                break;
            }
            Err(e) => return Err(e),
        };
        let batch_rows = batch.num_rows();
        if rows.len() < limit {
            let take = (limit - rows.len()).min(batch_rows);
            for r in 0..take {
                let mut row_vals = Vec::with_capacity(described.len());
                for c in 0..described.len() {
                    let cell = arrow_string_cell(batch.column(c), c, r)?;
                    row_vals.push(cell_value(cell));
                }
                rows.push(Value::Array(row_vals));
            }
        }
        total_seen = total_seen.saturating_add(batch_rows);
        if total_seen >= fetch {
            break;
        }
    }

    let capped = total_seen > limit;
    let (held_back, held_back_exact) = if !capped {
        (Value::Null, true)
    } else if count_error.is_some() {
        (Value::Null, false)
    } else {
        let over = total_seen - limit;
        if over > held_back_bound {
            (json!(held_back_bound), false)
        } else {
            (json!(over), true)
        }
    };
    let columns: Vec<Value> = described
        .iter()
        .map(|(name, ty)| json!({ "name": name, "type": ty }))
        .collect();
    let mut out = json!({
        "statement": number,
        "columns": columns,
        "row_count": rows.len(),
        "rows": rows,
        "capped": capped,
        "rows_held_back": held_back,
        "rows_held_back_exact": held_back_exact,
    });
    if let Some(message) = count_error
        && let Some(obj) = out.as_object_mut()
    {
        obj.insert("rows_held_back_error".to_string(), Value::String(message));
    }
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// profile and validate
// ─────────────────────────────────────────────────────────────────────────────

/// The rows `profile_table` copies when it is not told how many: FineType's own
/// default sample.
const DEFAULT_SAMPLE_SIZE: usize = 100;

/// What `finetype profile` writes for a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProfileFormat {
    /// Each column's type, confidence and transform.
    Json,
    /// A table-level JSON Schema that the table's rows pass.
    JsonSchema,
}

impl ProfileFormat {
    fn finetype_word(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::JsonSchema => "json-schema",
        }
    }
}

/// A folder made for one profile, outside the Protocol, that is removed when it
/// goes out of scope.
pub(crate) struct ScratchDir(PathBuf);

impl ScratchDir {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    /// A new, empty folder in the temporary directory: one that already exists is
    /// never reused.
    pub(crate) fn new() -> Result<Self> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        for attempt in 0..100u32 {
            let path = std::env::temp_dir().join(format!(
                "arc-profile-{}-{stamp}-{attempt}",
                std::process::id()
            ));
            #[cfg_attr(not(unix), allow(unused_mut))]
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                // Owner only: the folder holds copied rows.
                builder.mode(0o700);
            }
            match builder.create(&path) {
                Ok(()) => return Ok(ScratchDir(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(refusal(
            "could not make a temporary folder for the profile".to_string(),
        ))
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Profile the table or view `table` of the Protocol's database with FineType.
///
/// Up to `sample_size` rows (FineType's default of 100 when none is given) are
/// copied to a temporary CSV outside the Protocol, through a read-only
/// connection, and `finetype profile` is run over it. The answer is FineType's
/// JSON with `table` and `rows_profiled` added; for `JsonSchema` it is the schema
/// alone, its `$id` naming the table. A table with no rows is not an error
/// for `Json`: the answer says so, and FineType is not run; for `JsonSchema`
/// there is nothing to infer a schema from, and it is refused.
pub(crate) fn profile_table(
    dir: &Path,
    table: &str,
    format: ProfileFormat,
    sample_size: Option<usize>,
    target: Option<&str>,
) -> Result<Value> {
    if sample_size == Some(0) {
        return Err(refusal(
            "sample_size must be at least 1: a sample of no rows profiles nothing".to_string(),
        ));
    }
    let limit = sample_size.unwrap_or(DEFAULT_SAMPLE_SIZE);
    let (conn, path) = open_read_only(dir, target)?;
    let (schema, name) = locate_table(&conn, table, &path)?;
    let quoted = format!("{}.{}", quote(&schema), quote(&name));
    let rows = format!("SELECT * FROM {quoted} LIMIT {limit}");
    let copied: i64 = conn
        .query_row(&format!("SELECT count(*) FROM ({rows})"), [], |r| r.get(0))
        .map_err(db_error)?;
    if copied == 0 {
        if format == ProfileFormat::JsonSchema {
            return Err(refusal(format!(
                "{table} has no rows to infer a schema from; load some, or profile it with format json"
            )));
        }
        return Ok(json!({
            "table": table,
            "rows_profiled": 0,
            "message": format!("{table} has no rows to profile"),
        }));
    }

    let bin = crate::finetype_cli::finetype_bin();
    crate::finetype_cli::ensure_min_version(&bin).map_err(refusal)?;
    let scratch = ScratchDir::new()?;
    let csv = scratch.0.join("table.csv");
    conn.execute_batch(&format!(
        "COPY ({rows}) TO '{}' (HEADER)",
        csv.display().to_string().replace('\'', "''")
    ))
    .map_err(db_error)?;

    let mut args = vec![
        "profile".to_string(),
        "--file".to_string(),
        csv.display().to_string(),
        "--output".to_string(),
        format.finetype_word().to_string(),
    ];
    if let Some(n) = sample_size {
        args.push("--sample-size".to_string());
        args.push(n.to_string());
    }
    let stdout = crate::finetype_cli::run_cli(&bin, &args, None).map_err(refusal)?;
    let mut profile: Value = serde_json::from_str(&stdout)
        .map_err(|e| refusal(format!("finetype profile did not give JSON: {e}")))?;
    let Some(object) = profile.as_object_mut() else {
        return Err(refusal(
            "finetype profile did not give a JSON object".to_string(),
        ));
    };
    match format {
        ProfileFormat::Json => {
            object.insert("table".to_string(), json!(table));
            object.insert("rows_profiled".to_string(), json!(copied));
        }
        // A schema is kept as FineType wrote it, so what is saved is a clean JSON
        // Schema; only the `$id`, which names the scratch file, is made to name the table.
        ProfileFormat::JsonSchema => {
            if object.contains_key("$id") {
                object.insert("$id".to_string(), json!(format!("finetype://{table}")));
            }
        }
    }
    Ok(profile)
}

/// Validate the table or view `table` of the Protocol's database against the
/// JSON Schema file `schema` (relative to `dir`, and inside it) in DuckDB with
/// FineType's extension loaded: the database is attached read-only to an
/// in-memory connection and validated via [`crate::table_validate::ft_validate_report`],
/// which evaluates numeric, boolean, and string JSON Schema constraints natively
/// in DuckDB SQL and delegates extension-only checks (`x-finetype-label` check
/// digits, non-RE2 patterns, complex combinators) to `finetype_validate_text`
/// once per distinct non-null value. The answer is `{table, schema, valid, columns}`,
/// each column with `column_name`, `total`, `rejects` and `sample_message`;
/// `valid` is true when no row of any column is rejected.
pub(crate) fn validate_table(
    dir: &Path,
    table: &str,
    schema: &Path,
    target: Option<&str>,
) -> Result<Value> {
    let outside = || {
        refusal(format!(
            "{} is outside the Protocol folder {}; name a file inside it",
            schema.display(),
            dir.display()
        ))
    };
    if !crate::protocol_files::stays_inside_by_name(schema) {
        return Err(outside());
    }
    let schema_path = dir.join(schema);
    if !crate::protocol_files::resolves_inside(dir, &schema_path)? {
        return Err(outside());
    }
    if !schema_path.is_file() {
        return Err(refusal(format!(
            "no schema file at {}; write one with `arc protocol write-file` or `arc table profile --format json-schema`",
            schema_path.display()
        )));
    }
    // Canonicalise once the containment check above has verified the file lives inside `dir`.
    let schema_path = schema_path.canonicalize()?;

    // The read-only open finds the table and refuses a database that is missing or
    // held by another process; it is closed before the database is attached again.
    let (conn, path) = open_read_only(dir, target)?;
    let (found_schema, found_name) = locate_table(&conn, table, &path)?;
    drop(conn);
    let report = table_report(&path, &found_schema, &found_name, &schema_path)?;

    let valid = report.iter().all(|c| c.rejects == 0);
    let columns: Vec<Value> = report
        .into_iter()
        .map(|c| {
            json!({
                "column_name": c.column,
                "total": c.total,
                "rejects": c.rejects,
                "sample_message": c.message,
            })
        })
        .collect();
    Ok(json!({
        "table": table,
        "schema": schema.display().to_string(),
        "valid": valid,
        "columns": columns,
    }))
}

/// Check every row of the table `schema`.`name`, in the database file at `path`, against
/// the JSON Schema file at `schema_path`: the check `arc table validate` prints, and the
/// one `describe_write` holds the schema it writes to. The caller has closed its own
/// connection to the database, which is attached here read-only.
pub(crate) fn table_report(
    path: &Path,
    schema: &str,
    name: &str,
    schema_path: &Path,
) -> Result<Vec<crate::table_validate::FtColumnReport>> {
    let ext = crate::operator::resolve_finetype_ext(None, None).map_err(|(_, m)| refusal(m))?;
    let conn = crate::operator::open_finetype_connection(&ext).map_err(refusal)?;
    // As `open_read_only` does: a view over a remote file must not fetch an extension.
    conn.execute_batch("SET autoinstall_known_extensions = false")
        .map_err(db_error)?;
    conn.execute_batch(&format!(
        "ATTACH '{}' AS arc_protocol (READ_ONLY); \
         CREATE TEMP VIEW _arc_table AS SELECT * FROM arc_protocol.{}.{};",
        path.display().to_string().replace('\'', "''"),
        quote(schema),
        quote(name)
    ))
    .map_err(|e| {
        if is_lock_error(&e.to_string()) {
            lock_refusal(path)
        } else {
            db_error(e)
        }
    })?;
    crate::table_validate::ft_validate_report(&conn, "_arc_table", schema_path).map_err(refusal)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Protocol folder whose manifest is `db: data.duckdb` followed by `rest`, and whose
    /// database is made by `setup`, run on a writable connection to it, with `{dir}` in it
    /// standing for the folder.
    fn protocol(rest: &str, setup: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("arcform.yaml"),
            format!("name: p\nengine: duckdb\ndb: data.duckdb\n{rest}"),
        )
        .unwrap();
        let conn = crate::scratch_duckdb::open(&dir.path().join("data.duckdb")).unwrap();
        let folder = dir.path().display().to_string().replace('\'', "''");
        conn.execute_batch(&setup.replace("{dir}", &folder))
            .unwrap();
        drop(conn);
        dir
    }

    fn statement_error(answer: &Value) -> String {
        answer["results"][0]["error"]
            .as_str()
            .unwrap_or_else(|| panic!("the statement did not fail: {answer}"))
            .to_string()
    }

    fn attached_catalogues(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT database_name FROM duckdb_databases() WHERE NOT internal ORDER BY 1")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap()
    }

    /// A nested statement is planned on the stack arc gives it, not the caller's: `arc mcp`
    /// must outlive a query that would overflow a thread's.
    #[test]
    fn a_nested_query_runs_from_a_thread_with_a_small_stack() {
        let dir = protocol("steps: []\n", "CREATE TABLE t AS SELECT 1 AS a;");
        let sql = format!(
            "{}SELECT a FROM t{}",
            "WITH a AS (".repeat(990),
            ") SELECT * FROM a".repeat(990)
        );
        let answer = std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(move || query(dir.path(), &sql, 10, None).unwrap())
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(answer["results"][0]["rows"], json!([[1]]), "{answer}");
    }

    /// The `;` in the comment is the nearest before the nested expression, and more `;`
    /// follow it than texts are tried, so each start has to be tried with the nearest ends.
    #[test]
    fn a_nested_statement_is_found_among_many_semicolons() {
        let dir = protocol("steps: []\n", "CREATE TABLE t AS SELECT 1 AS a;");
        let sql = format!(
            "SELECT 7; SELECT /* ; */ 1{}; SELECT '{}'",
            " - 1".repeat(100),
            ";".repeat(200)
        );
        let answer = query(dir.path(), &sql, 10, None).unwrap();
        assert_eq!(answer["results"][1]["rows"], json!([[-99]]), "{answer}");
        assert_eq!(answer["results"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn a_protocol_without_connections_attaches_nothing() {
        let dir = protocol("steps: []\n", "CREATE TABLE t AS SELECT 1 AS a;");
        let inspection = open_with_connections(dir.path(), None).unwrap();
        assert!(inspection.skipped.is_empty());
        assert!(inspection.secrets.is_empty());
        assert_eq!(attached_catalogues(&inspection.conn), ["data"]);
        let secrets: i64 = inspection
            .conn
            .query_row("SELECT count(*) FROM duckdb_secrets()", [], |r| r.get(0))
            .unwrap();
        assert_eq!(secrets, 0);
        assert_eq!(
            describe_table(dir.path(), "t", None).unwrap()["row_count"],
            1
        );
    }

    /// Review focus: a remote connection whose credential is unset leaves the local
    /// tables readable, and a query naming it says which variable is missing.
    #[test]
    fn describe_and_query_local_table_succeed_offline_with_missing_remote_creds() {
        let dir = protocol(
            "connections:\n  app_db:\n    type: postgres\n    host: 127.0.0.1\n    \
             credentials:\n      password: MISSING_PG_PW\nsteps: []\n",
            "CREATE TABLE recent_orders AS SELECT * FROM range(3) t(id);",
        );
        let described = describe_table(dir.path(), "recent_orders", None).unwrap();
        assert_eq!(described["row_count"], 3);

        let counted = query(dir.path(), "SELECT count(*) FROM recent_orders", 10, None).unwrap();
        assert_eq!(counted["results"][0]["rows"], json!([[3]]));

        let remote = query(dir.path(), "SELECT * FROM app_db.orders", 10, None).unwrap();
        let error = statement_error(&remote);
        assert!(error.contains("app_db"), "{error}");
        assert!(error.contains("MISSING_PG_PW"), "{error}");

        let err = describe_table(dir.path(), "app_db.orders", None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("MISSING_PG_PW"), "{err}");
    }

    /// Review focus: a bare name is the local table, whatever an attached catalogue holds.
    fn bare_name_is_local(connection: &str, attach: &str) {
        let dir = protocol(
            &format!("connections:\n  crm:\n{connection}steps: []\n"),
            &format!(
                "{attach}
                 CREATE TABLE crm.orders AS SELECT * FROM range(7) t(id);
                 CREATE TABLE crm.leads AS SELECT * FROM range(7) t(id);
                 DETACH crm;
                 CREATE TABLE orders AS SELECT * FROM range(2) t(id);
                 CREATE SCHEMA staging;
                 CREATE TABLE staging.leads AS SELECT * FROM range(2) t(id);"
            ),
        );
        let inspection = open_with_connections(dir.path(), None).unwrap();
        assert!(inspection.skipped.is_empty(), "{:?}", inspection.skipped);
        assert_eq!(attached_catalogues(&inspection.conn), ["crm", "data"]);
        drop(inspection);

        let described = describe_table(dir.path(), "orders", None).unwrap();
        assert_eq!(described["row_count"], 2);
        // The attached catalogue's `main` does not take precedence over a local schema.
        let described = describe_table(dir.path(), "leads", None).unwrap();
        assert_eq!(described["row_count"], 2);
        let remote = query(dir.path(), "SELECT count(*) FROM crm.orders", 10, None).unwrap();
        assert_eq!(remote["results"][0]["rows"], json!([[7]]));
    }

    #[test]
    fn describe_bare_local_table_ignores_attached_duckdb_file_with_same_table_name() {
        bare_name_is_local(
            "    type: duckdb\n    path: crm.duckdb\n",
            "ATTACH '{dir}/crm.duckdb' AS crm;",
        );
    }

    #[test]
    #[ignore = "needs DuckDB's sqlite extension installed"]
    fn describe_bare_local_table_ignores_attached_catalog_with_same_table_name() {
        bare_name_is_local(
            "    type: sqlite\n    path: crm.sqlite\n",
            "LOAD sqlite; ATTACH '{dir}/crm.sqlite' AS crm (TYPE sqlite);",
        );
    }

    fn view_over_attached_reads(connection: &str, attach: &str) {
        let dir = protocol(
            &format!("connections:\n  local_crm:\n{connection}steps: []\n"),
            &format!(
                "{attach}
                 CREATE TABLE local_crm.customers AS SELECT * FROM range(4) t(id);
                 CREATE VIEW v_customers AS SELECT * FROM local_crm.customers;
                 DETACH local_crm;"
            ),
        );
        let described = describe_table(dir.path(), "v_customers", None).unwrap();
        assert_eq!(described["row_count"], 4);
        let rows = query(dir.path(), "SELECT * FROM v_customers", 10, None).unwrap();
        assert_eq!(rows["results"][0]["row_count"], 4);
    }

    #[test]
    fn describe_local_view_over_attached_duckdb_file_succeeds() {
        view_over_attached_reads(
            "    type: duckdb\n    path: crm.duckdb\n",
            "ATTACH '{dir}/crm.duckdb' AS local_crm;",
        );
    }

    #[test]
    #[ignore = "needs DuckDB's sqlite extension installed"]
    fn describe_local_view_over_attached_sqlite_succeeds() {
        view_over_attached_reads(
            "    type: sqlite\n    path: crm.sqlite\n",
            "LOAD sqlite; ATTACH '{dir}/crm.sqlite' AS local_crm (TYPE sqlite);",
        );
    }

    #[test]
    fn a_connection_that_cannot_attach_is_skipped_and_the_rest_still_attach() {
        let dir = protocol(
            "connections:\n  broken:\n    type: duckdb\n    path: broken.duckdb\n  \
             crm:\n    type: duckdb\n    path: crm.duckdb\nsteps: []\n",
            "ATTACH '{dir}/crm.duckdb' AS crm; CREATE TABLE crm.people AS SELECT 1 AS id; DETACH crm;
             CREATE TABLE t AS SELECT 1 AS a;",
        );
        std::fs::write(dir.path().join("broken.duckdb"), "not a database").unwrap();
        let inspection = open_with_connections(dir.path(), None).unwrap();
        assert_eq!(inspection.skipped.len(), 1, "{:?}", inspection.skipped);
        assert_eq!(inspection.skipped[0].name, "broken");
        assert!(
            inspection.skipped[0]
                .reason
                .starts_with("DuckDB could not attach it:"),
            "{:?}",
            inspection.skipped
        );
        assert_eq!(attached_catalogues(&inspection.conn), ["crm", "data"]);
        drop(inspection);

        assert_eq!(
            describe_table(dir.path(), "t", None).unwrap()["row_count"],
            1
        );
        let answer = query(dir.path(), "SELECT * FROM broken.t", 10, None).unwrap();
        let error = statement_error(&answer);
        assert!(
            error.contains("connection 'broken' is not attached: DuckDB could not attach it"),
            "{error}"
        );
    }

    /// A manifest loaded from a folder holding `yaml` and the step file it names.
    fn manifest(yaml: &str) -> (tempfile::TempDir, crate::manifest::Manifest) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("arcform.yaml"), yaml).unwrap();
        std::fs::write(dir.path().join("a.sql"), "SELECT 1").unwrap();
        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        (dir, manifest)
    }

    /// A DuckDB with `names` installed, at no path, of no version arc can read.
    fn installed(names: &[&str]) -> ExtensionsOnHand {
        ExtensionsOnHand {
            installed: Some(names.iter().map(|n| n.to_string()).collect()),
            linked: BTreeSet::new(),
            paths: HashMap::new(),
            version: Some(semver::Version::new(2, 0, 1)),
            platform: Some("osx_arm64".into()),
        }
    }

    /// A value from `dotenv:` cannot reach a database opened inside arc's own process, so
    /// the connection reading it is skipped before any statement runs.
    #[test]
    fn a_setting_from_dotenv_is_not_handed_to_the_in_process_database() {
        let (dir, manifest) = manifest(
            "name: p\nengine: postgres\ndb: data.duckdb\nsteps:\n  - name: a\n    sql: a.sql\n",
        );
        let env: HashMap<String, String> = [("PGHOST", "127.0.0.1"), ("PGPORT", "1")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let attached = attach_connections(
            &conn,
            &manifest,
            dir.path(),
            &env,
            &|_| None,
            &installed(&["postgres"]),
            PostgresSession::default(),
        );
        assert_eq!(attached.skipped.len(), 1);
        assert_eq!(attached.skipped[0].name, IMPLICIT_ENGINE_ALIAS);
        assert!(
            attached.skipped[0].reason.contains("PGHOST"),
            "{:?}",
            attached.skipped
        );
        assert_eq!(attached_catalogues(&conn), ["memory"]);
    }

    /// A connection whose extension `arc run` does not admit is not loaded: Athena's AWS
    /// repository has no pinned public key yet, so it is skipped with `arc run`'s reason,
    /// before its secret is handed to DuckDB.
    #[test]
    fn a_connection_extension_arc_run_does_not_admit_is_skipped() {
        let (dir, manifest) = manifest(
            "name: p\ndb: data.duckdb\nconnections:\n  wh:\n    type: athena\n    \
             database: lake\n    options:\n      region: ap-southeast-2\n    \
             credentials:\n      key_id: AWS_KEY\n      secret: AWS_SECRET\nsteps: []\n",
        );
        let env: HashMap<String, String> = [
            ("AWS_KEY".to_string(), "AKIAEXAMPLE".to_string()),
            ("AWS_SECRET".to_string(), "k-123456".to_string()),
        ]
        .into();
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let before = std::fs::read_dir(dir.path()).unwrap().count();
        let attached = attach_connections(
            &conn,
            &manifest,
            dir.path(),
            &env,
            &|_| None,
            &installed(&["athena"]),
            PostgresSession::default(),
        );
        assert_eq!(attached.skipped.len(), 1);
        let reason = &attached.skipped[0].reason;
        assert!(
            reason.contains("connection 'wh' needs the athena extension")
                && reason.contains("pinned no public key"),
            "{reason}"
        );
        assert!(!reason.contains("k-123456"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), before);
        assert_eq!(attached_catalogues(&conn), ["memory"]);
    }

    /// Athena and Redshift are refused by `arc run` (arc has pinned no key for their
    /// repository), so inspection never loads them, installed or not, and never attaches
    /// Redshift `READ_WRITE`.
    #[test]
    fn athena_and_redshift_are_skipped_as_arc_run_refuses_them() {
        let (dir, manifest) = manifest(
            "name: p\ndb: data.duckdb\nconnections:\n  lake:\n    type: athena\n    \
             database: analytics\n    options:\n      region: us-east-1\n  \
             wh:\n    type: redshift\n    path: my-workgroup\n    options:\n      \
             region: us-east-1\nsteps: []\n",
        );
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let attached = attach_connections(
            &conn,
            &manifest,
            dir.path(),
            &HashMap::new(),
            &|_| None,
            &installed(&["athena", "redshift", "aws"]),
            PostgresSession::default(),
        );
        let names: Vec<&str> = attached.skipped.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["lake", "wh"]);
        for skipped in &attached.skipped {
            assert!(
                skipped
                    .reason
                    .contains("arc has pinned no public key for the"),
                "{skipped:?}"
            );
        }
        assert_eq!(attached_catalogues(&conn), ["memory"]);
    }

    /// A vetted connection extension whose installed file is not its pin is refused, as
    /// `arc run` refuses it; one equal to its pin, or with no pin, is admitted.
    #[test]
    fn a_connection_extension_unequal_to_its_pin_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("zipfs.duckdb_extension");
        std::fs::write(&file, b"zipfs binary").unwrap();
        let hash = crate::fetch_cache::hash_file(&file).unwrap();
        let required = [crate::connection::RequiredExtension {
            name: "zipfs".into(),
            repository: "community".into(),
            min_duckdb: None,
            connection: "c".into(),
        }];
        let mut on_hand = installed(&["zipfs"]);
        on_hand.paths.insert("zipfs".into(), file.clone());
        let pins = |pin: &str| {
            let mut pins = crate::engine::ExtensionPins::new();
            pins.entry("zipfs".into())
                .or_default()
                .entry("v2.0.1".into())
                .or_default()
                .insert("osx_arm64".into(), pin.to_string());
            pins
        };
        assert_eq!(refused_extensions(&required, &pins(&hash), &on_hand), None);
        assert_eq!(
            refused_extensions(&required, &crate::engine::ExtensionPins::new(), &on_hand),
            None
        );
        let refused = refused_extensions(&required, &pins("0000"), &on_hand).unwrap();
        assert!(refused.contains("pinned 0000"), "{refused}");
        assert!(refused.contains(&hash), "{refused}");
    }

    /// Failing closed, more strictly than `arc run`: an extension that cannot be told equal
    /// to its pin is refused; one linked into DuckDB, with no file, is admitted.
    #[test]
    fn a_connection_extension_that_cannot_be_checked_is_refused() {
        let required = [crate::connection::RequiredExtension {
            name: "zipfs".into(),
            repository: "community".into(),
            min_duckdb: None,
            connection: "c".into(),
        }];
        let none = crate::engine::ExtensionPins::new();

        let mut no_platform = installed(&["zipfs"]);
        no_platform.paths.insert(
            "zipfs".into(),
            PathBuf::from("/nowhere/zipfs.duckdb_extension"),
        );
        no_platform.platform = None;
        let refused = refused_extensions(&required, &none, &no_platform).unwrap();
        assert!(
            refused.contains("could not read this DuckDB's version and platform"),
            "{refused}"
        );

        let mut no_version = installed(&["zipfs"]);
        no_version.version = None;
        assert!(refused_extensions(&required, &none, &no_version).is_some());

        // Installed, and DuckDB names no file for it.
        let refused = refused_extensions(&required, &none, &installed(&["zipfs"])).unwrap();
        assert!(refused.contains("names no file for it"), "{refused}");

        // DuckDB's list of installed extensions could not be read.
        let mut unreadable = installed(&["zipfs"]);
        unreadable.installed = None;
        let refused = refused_extensions(&required, &none, &unreadable).unwrap();
        assert!(
            refused.contains("could not read which extensions DuckDB has installed"),
            "{refused}"
        );
        assert!(!refused.contains("is installed"), "{refused}");

        // Linked in: nothing to hash, admitted even with nothing else readable.
        let mut linked = installed(&["zipfs"]);
        linked.linked.insert("zipfs".into());
        linked.version = None;
        linked.platform = None;
        assert_eq!(refused_extensions(&required, &none, &linked), None);

        // Not installed: left to the prelude, which skips the connection by that.
        assert_eq!(refused_extensions(&required, &none, &installed(&[])), None);
    }

    /// An unreachable Postgres host does not hold the command: each declared Postgres
    /// connection is given a short connect timeout unless it sets its own.
    #[test]
    fn a_postgres_connection_is_given_a_short_connect_timeout() {
        let (dir, manifest) = manifest(
            "name: p\ndb: data.duckdb\nconnections:\n  a:\n    type: postgres\n    \
             host: db.example\n  b:\n    type: postgres\n    host: db.example\n    \
             options:\n      connect_timeout: '30'\nsteps: []\n",
        );
        let options = PreludeOptions {
            mode: PreludeMode::BestEffort,
            force_read_only: true,
            include_install: false,
            statically_linked: BTreeSet::new(),
            installed_extensions: None,
        };
        let attaches: Vec<String> = one_connection_each(&manifest)
            .iter()
            .map(|(_, one)| {
                let prelude =
                    connection_prelude(one, dir.path(), &HashMap::new(), &options).unwrap();
                prelude.attach_statements.last().unwrap().clone()
            })
            .collect();
        assert!(attaches[0].contains("connect_timeout=5"), "{attaches:?}");
        assert!(attaches[1].contains("connect_timeout=30"), "{attaches:?}");
        assert!(
            attaches.iter().all(|a| a.contains("READ_ONLY")),
            "{attaches:?}"
        );
    }

    /// A Protocol with one DuckDB-file connection `crm` holding `orders` (3 rows).
    fn protocol_with_crm() -> tempfile::TempDir {
        protocol(
            "connections:\n  crm:\n    type: duckdb\n    path: crm.duckdb\nsteps: []\n",
            "ATTACH '{dir}/crm.duckdb' AS crm;
             CREATE TABLE crm.orders AS SELECT * FROM range(3) t(id);
             CREATE VIEW v AS SELECT * FROM crm.orders;
             DETACH crm;
             CREATE TABLE t AS SELECT 1 AS a;",
        )
    }

    /// Review focus: with connections attached, a statement calling a function that sends
    /// SQL to a connection is refused before anything runs, wherever the call sits and
    /// however its name is written; the attached catalogue is still read.
    #[test]
    fn the_gate_refuses_a_call_that_sends_sql_to_a_connection() {
        let dir = protocol_with_crm();
        for (sql, function) in [
            (
                "SELECT * FROM postgres_execute('app_db', 'DELETE FROM t')",
                "postgres_execute",
            ),
            (
                "SELECT * FROM (SELECT * FROM postgres_query('app_db', 'COMMIT; DELETE FROM t'))",
                "postgres_query",
            ),
            (
                "SELECT * FROM \"Postgres_Query\"('app_db', 'SELECT 1')",
                "postgres_query",
            ),
            (
                "SELECT * FROM POSTGRES_EXECUTE('app_db', 'SELECT 1')",
                "postgres_execute",
            ),
            (
                "WITH m AS (SELECT * FROM mysql_query('shop', 'SELECT 1')) SELECT * FROM m",
                "mysql_query",
            ),
            (
                "SELECT * FROM mysql_execute('shop', 'DROP TABLE t')",
                "mysql_execute",
            ),
            (
                "SELECT * FROM sqlite_scan('crm.sqlite', 't')",
                "sqlite_scan",
            ),
            (
                "SELECT * FROM sqlite_query('crm', 'SELECT 1')",
                "sqlite_query",
            ),
            (
                "SELECT 1 WHERE 1 IN (SELECT * FROM bigquery_query('wh', 'SELECT 1'))",
                "bigquery_query",
            ),
            (
                "SELECT * FROM bigquery_execute('wh', 'DROP TABLE d.t')",
                "bigquery_execute",
            ),
            (
                "SELECT * FROM mssql_exec('wh', 'DELETE FROM t')",
                "mssql_exec",
            ),
            (
                "SELECT * FROM databricks_query('wh', 'SELECT 1')",
                "databricks_query",
            ),
            (
                "SELECT * FROM snowflake_query('wh', 'SELECT 1')",
                "snowflake_query",
            ),
            (
                "SELECT * FROM athena_query('lake', 'SELECT 1')",
                "athena_query",
            ),
            (
                "SELECT * FROM redshift_query('wh', 'SELECT 1')",
                "redshift_query",
            ),
            ("SELECT * FROM query('SELECT * FROM t')", "query"),
            (
                "SELECT * FROM json_execute_serialized_sql(json_serialize_sql('SELECT * FROM query(''SELECT 42 AS x'')'))",
                "json_execute_serialized_sql",
            ),
            (
                "SELECT * FROM json_execute_serialized_sql(json_serialize_sql('SELECT * FROM postgres_execute(''app_db'', ''DELETE FROM t'')'))",
                "json_execute_serialized_sql",
            ),
            (
                "SELECT json_serialize_plan('SELECT 1')",
                "json_serialize_plan",
            ),
            ("SELECT * FROM query_table('t')", "query_table"),
            (
                "SELECT * FROM from_substrait('\\x00'::BLOB)",
                "from_substrait",
            ),
            (
                "SELECT * FROM ducklake_expire_snapshots('lake')",
                "ducklake_expire_snapshots",
            ),
            (
                "SELECT * FROM ducklake_cleanup_old_files('lake')",
                "ducklake_cleanup_old_files",
            ),
            ("SELECT * FROM md_run_query('x')", "md_run_query"),
            (
                "SELECT upper(x) FROM (SELECT any_execute('a') AS x)",
                "any_execute",
            ),
        ] {
            let err = query(dir.path(), sql, 10, None).unwrap_err().to_string();
            assert!(err.starts_with(GATE_REFUSAL), "{sql}: {err}");
            assert!(
                err.contains(&format!("calls {function}, which can send SQL")),
                "{sql}: {err}"
            );
            assert!(
                err.contains("<connection>.<schema>.<table>"),
                "{sql}: {err}"
            );
        }
        let read = query(dir.path(), "SELECT count(*) FROM crm.main.orders", 10, None).unwrap();
        assert_eq!(read["results"][0]["rows"], json!([[3]]));
        // Parse-only functions stay admitted, and so does a name merely starting `md`.
        let parsed = query(
            dir.path(),
            "SELECT json_serialize_sql('SELECT 1') IS NOT NULL, md5('a') IS NOT NULL",
            10,
            None,
        )
        .unwrap();
        assert_eq!(parsed["results"][0]["rows"], json!([[true, true]]));
    }

    /// The passthrough refusal is for a Protocol whose connections are attached: one with
    /// none queries as it did before.
    #[test]
    fn the_gate_admits_query_for_a_protocol_without_connections() {
        let dir = protocol("steps: []\n", "CREATE TABLE t AS SELECT 1 AS a;");
        let answer = query(dir.path(), "SELECT * FROM query('SELECT 2 AS b')", 10, None).unwrap();
        assert_eq!(answer["results"][0]["rows"], json!([[2]]));
        let answer = query(
            dir.path(),
            "SELECT * FROM json_execute_serialized_sql(json_serialize_sql('SELECT 3 AS c'))",
            10,
            None,
        )
        .unwrap();
        assert_eq!(answer["results"][0]["rows"], json!([[3]]));
    }

    /// A local base table is found and described with nothing attached; a view, which may
    /// read a connection, is described with the connections attached.
    #[test]
    fn a_local_table_is_described_without_attaching_and_a_view_with() {
        let dir = protocol_with_crm();
        let mut inspection = open_inspection(dir.path(), None).unwrap();
        assert_eq!(describe_with(&mut inspection, "t").unwrap()["row_count"], 1);
        assert!(!inspection.attached);
        assert_eq!(attached_catalogues(&inspection.conn), ["data"]);

        let mut inspection = open_inspection(dir.path(), None).unwrap();
        assert_eq!(describe_with(&mut inspection, "v").unwrap()["row_count"], 3);
        assert!(inspection.attached);
        assert_eq!(attached_catalogues(&inspection.conn), ["crm", "data"]);

        let mut inspection = open_inspection(dir.path(), None).unwrap();
        assert!(describe_with(&mut inspection, "nothing").is_err());
        assert!(!inspection.attached);
    }

    /// The connection `engine: postgres` implies is bounded as a declared one is, and a
    /// PGCONNECT_TIMEOUT the environment sets is kept.
    #[test]
    fn the_implied_postgres_connection_is_given_a_short_connect_timeout() {
        let (dir, manifest) = manifest(
            "name: p\nengine: postgres\ndb: data.duckdb\nsteps:\n  - name: a\n    sql: a.sql\n",
        );
        let options = PreludeOptions {
            mode: PreludeMode::BestEffort,
            force_read_only: true,
            include_install: false,
            statically_linked: BTreeSet::new(),
            installed_extensions: None,
        };
        let attach = |env: &HashMap<String, String>| {
            let (name, one) = one_connection_each(&manifest).pop().unwrap();
            assert_eq!(name, IMPLICIT_ENGINE_ALIAS);
            let prelude =
                connection_prelude(&one, dir.path(), &inspection_env(env), &options).unwrap();
            prelude.attach_statements.last().unwrap().clone()
        };
        let default = attach(&HashMap::new());
        assert!(default.contains("connect_timeout=5"), "{default}");
        assert!(default.contains("READ_ONLY"), "{default}");
        let set = attach(&[("PGCONNECT_TIMEOUT".to_string(), "12".to_string())].into());
        assert!(set.contains("connect_timeout=12"), "{set}");
    }

    /// Every local-file connection is attached read-only whatever the manifest says.
    #[test]
    fn local_file_connections_are_attached_read_only() {
        let (dir, manifest) = manifest(
            "name: p\ndb: data.duckdb\nconnections:\n  a:\n    type: sqlite\n    \
             path: a.sqlite\n    read_only: false\n  b:\n    type: duckdb\n    path: b.duckdb\n    \
             read_only: false\n  c:\n    type: ducklake\n    path: c.ducklake\n    \
             read_only: false\nsteps: []\n",
        );
        let options = PreludeOptions {
            mode: PreludeMode::BestEffort,
            force_read_only: true,
            include_install: false,
            statically_linked: BTreeSet::new(),
            installed_extensions: None,
        };
        for (name, one) in one_connection_each(&manifest) {
            let prelude = connection_prelude(&one, dir.path(), &HashMap::new(), &options).unwrap();
            assert!(prelude.skipped.is_empty(), "{name}: {:?}", prelude.skipped);
            let attach = prelude.attach_statements.last().unwrap();
            assert!(
                attach.starts_with("ATTACH ") && attach.contains("READ_ONLY"),
                "{name}: {attach}"
            );
        }
    }

    /// A value an extension reads from the environment by itself, which arc did not
    /// write, is scrubbed from the longer floor only: the implied connection's ambient
    /// password, and a declared connection's.
    #[test]
    fn ambient_credentials_are_scrubbed_from_the_longer_floor() {
        let (dir, manifest) = manifest(
            "name: p\nengine: postgres\ndb: data.duckdb\nsteps:\n  - name: a\n    sql: a.sql\n",
        );
        let options = PreludeOptions {
            mode: PreludeMode::BestEffort,
            force_read_only: true,
            include_install: false,
            statically_linked: BTreeSet::new(),
            installed_extensions: None,
        };
        let scrubbed = |password: &str| {
            let env: HashMap<String, String> =
                [("PGPASSWORD".to_string(), password.to_string())].into();
            let (_, one) = one_connection_each(&manifest).pop().unwrap();
            let prelude = connection_prelude(&one, dir.path(), &env, &options).unwrap();
            assert!(prelude.secret_values.contains(&password.to_string()));
            crate::runner::connection_scrub_list(&one, &env, &prelude)
        };
        assert!(!scrubbed("abc12").contains(&"abc12".to_string()));
        assert!(scrubbed("abcdef1234").contains(&"abcdef1234".to_string()));

        // A declared connection naming no password reads PGPASSWORD from the dotenv file.
        let dir = protocol(
            "dotenv: [.env]\nconnections:\n  app_db:\n    type: postgres\n    host: 127.0.0.1\n    \
             port: 1\nsteps: []\n",
            "CREATE TABLE t AS SELECT 1 AS a;",
        );
        std::fs::write(dir.path().join(".env"), "PGPASSWORD=longer-ambient-pw\n").unwrap();
        let inspection = open_with_connections(dir.path(), None).unwrap();
        assert!(
            inspection
                .secrets
                .contains(&"longer-ambient-pw".to_string()),
            "{:?}",
            inspection.skipped
        );
    }

    #[test]
    fn an_error_is_scrubbed_and_names_why_its_connection_was_skipped() {
        let (dir, manifest) = manifest("name: p\ndb: data.duckdb\nsteps: []\n");
        let inspection = Inspection {
            conn: crate::scratch_duckdb::open_in_memory().unwrap(),
            path: PathBuf::from("data.duckdb"),
            manifest,
            dir: dir.path().to_path_buf(),
            has_connections: true,
            attached: true,
            skipped: vec![SkippedConnection {
                name: "app_db".into(),
                reason: "credentials.password names PW".into(),
            }],
            secrets: vec!["hunter22".into()],
        };
        let said = inspection.explain(
            "Catalog Error: Table with name \"app_db.orders\" does not exist; hunter22",
            None,
        );
        assert!(!said.contains("hunter22"), "{said}");
        assert!(
            said.ends_with("\nconnection 'app_db' is not attached: credentials.password names PW"),
            "{said}"
        );
        let unrelated = inspection.explain("Catalog Error: \"app_dbx.t\" does not exist", None);
        assert!(!unrelated.contains("not attached"), "{unrelated}");
    }

    /// A capped statement executes once, not twice, and stops reading once the
    /// held-back bound is reached.
    #[test]
    fn run_statement_executes_once_and_stops_at_the_bound() {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let identity = |m: &str| m.to_string();
        conn.execute_batch("CREATE SEQUENCE run_once; CREATE SEQUENCE rows_evaluated;")
            .unwrap();

        // A materialised CTE advances `run_once` once per statement execution.
        let got = run_statement(
            &conn,
            1,
            "WITH once AS MATERIALIZED (SELECT nextval('run_once') AS run_id) \
             SELECT run_id, range AS n FROM once, range(150)",
            10,
            &identity,
        )
        .unwrap();
        assert_eq!(got["row_count"], 10);
        assert_eq!(got["capped"], true);
        assert_eq!(got["rows_held_back"], 140);
        assert_eq!(got["rows_held_back_exact"], true);
        assert!(got.get("rows_held_back_error").is_none(), "{got}");
        let executions: i64 = conn
            .query_row(
                "SELECT last_value FROM duckdb_sequences() WHERE sequence_name = 'run_once'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(executions, 1, "capped statement ran more than once");

        // Over 250,000 rows with a bound of 5,000, the pass stops well before the end.
        let got = run_statement_bounded(
            &conn,
            1,
            "SELECT nextval('rows_evaluated') AS n FROM range(250000)",
            10,
            5_000,
            &identity,
        )
        .unwrap();
        assert_eq!(got["row_count"], 10);
        assert_eq!(got["capped"], true);
        assert_eq!(got["rows_held_back"], 5_000);
        assert_eq!(got["rows_held_back_exact"], false);
        assert!(got.get("rows_held_back_error").is_none(), "{got}");
        let evaluated: i64 = conn
            .query_row(
                "SELECT last_value FROM duckdb_sequences() WHERE sequence_name = 'rows_evaluated'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        // DuckDB pulls 2048-row vectors up to the LIMIT (5011), nowhere near 250,000.
        assert!(
            evaluated <= 10_000,
            "expected bounded scan, but evaluated {evaluated} rows"
        );
    }

    /// A statement whose columns include `__arc_rn` still works because the subquery
    /// renames every column by position before numbering rows.
    #[test]
    fn run_statement_handles_column_named_like_internal_row_number() {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let identity = |m: &str| m.to_string();
        let got = run_statement(
            &conn,
            1,
            "SELECT 42 AS __arc_rn, 'ok' AS label FROM range(5)",
            2,
            &identity,
        )
        .unwrap();
        assert_eq!(
            got["columns"],
            json!([
                {"name": "__arc_rn", "type": "INTEGER"},
                {"name": "label", "type": "VARCHAR"}
            ])
        );
        assert_eq!(got["rows"], json!([[42, "ok"], [42, "ok"]]));
        assert_eq!(got["capped"], true);
        assert_eq!(got["rows_held_back"], 3);
        assert_eq!(got["rows_held_back_exact"], true);
    }

    /// A failure in a later chunk while counting held-back rows keeps the fetched
    /// rows, reports `capped: true`, `rows_held_back: null`,
    /// `rows_held_back_exact: false`, and scrubbed `rows_held_back_error`, and
    /// leaves the connection usable for the next statement.
    #[test]
    fn run_statement_keeps_rows_when_a_later_chunk_fails() {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let scrub = |m: &str| m.replace("secret-token-123", "[REDACTED]");
        conn.execute_batch("SET streaming_buffer_size = '1KB'; SET threads = 1;")
            .unwrap();
        let got = run_statement(
            &conn,
            1,
            "SELECT range AS n FROM range(10000) \
             WHERE CASE WHEN range = 5000 THEN error('late boom: secret-token-123') ELSE true END",
            10,
            &scrub,
        )
        .unwrap();
        assert_eq!(got["row_count"], 10);
        assert_eq!(got["rows"][0], json!([0]));
        assert_eq!(got["rows"][9], json!([9]));
        assert_eq!(got["capped"], true);
        assert_eq!(got["rows_held_back"], Value::Null);
        assert_eq!(got["rows_held_back_exact"], false);
        let count_err = got["rows_held_back_error"]
            .as_str()
            .expect("late count failure should report rows_held_back_error");
        assert!(count_err.contains("late boom"), "{count_err}");
        assert!(!count_err.contains("secret-token-123"), "{count_err}");
        assert!(count_err.contains("[REDACTED]"), "{count_err}");

        // Next statement on the same connection succeeds and has no count error.
        let next = run_statement(&conn, 2, "SELECT 2 AS b", 10, &scrub).unwrap();
        assert_eq!(next["rows"], json!([[2]]));
        assert_eq!(next["capped"], false);
        assert_eq!(next["rows_held_back"], Value::Null);
        assert_eq!(next["rows_held_back_exact"], true);
        assert!(next.get("rows_held_back_error").is_none(), "{next}");
    }

    /// Placing `LIMIT {fetch}` directly over the statement before `row_number() OVER ()`
    /// preserves DuckDB's Top-N rewrite and sort order on `ORDER BY` queries.
    #[test]
    fn bounded_limit_sits_below_row_number_for_top_n() {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let identity = |m: &str| m.to_string();
        let sql = bounded_query_sql(
            "SELECT range AS n FROM range(1000000) ORDER BY n DESC",
            &[("n".to_string(), "BIGINT".to_string())],
            10,
            500,
        );
        let plan: String = conn
            .query_row(&format!("EXPLAIN {sql}"), [], |r| r.get(1))
            .unwrap();
        assert!(
            plan.contains("TOP_N") || plan.contains("Top N"),
            "expected Top-N plan below Streaming Window, got:\n{plan}"
        );

        // Execute an ORDER BY DESC query through the Top-N path and confirm row order
        // and bounded held-back count.
        let got = run_statement_bounded(
            &conn,
            1,
            "SELECT range AS n FROM range(1000) ORDER BY n DESC",
            3,
            5,
            &identity,
        )
        .unwrap();
        assert_eq!(got["rows"], json!([[999], [998], [997]]));
        assert_eq!(got["row_count"], 3);
        assert_eq!(got["capped"], true);
        assert_eq!(got["rows_held_back"], 5);
        assert_eq!(got["rows_held_back_exact"], false);
        assert!(got.get("rows_held_back_error").is_none(), "{got}");
    }

    #[test]
    fn inspection_explains_mongodb_connection_refusal_and_keeps_local_queries_working() {
        let dir = protocol(
            "connections:\n  docs:\n    type: mongodb\n    host: 127.0.0.1\n    database: app\n\
             steps: []\n",
            "CREATE TABLE local AS SELECT 1 AS n;",
        );

        // Querying the Protocol's own table succeeds with no error.
        let ok = query(dir.path(), "SELECT n FROM local", 10, None).unwrap();
        assert_eq!(ok["results"][0]["rows"], json!([[1]]), "{ok}");

        // Querying the MongoDB connection names `mongodb_read` in the error.
        let answer = query(dir.path(), "SELECT * FROM docs.orders", 10, None).unwrap();
        let err = statement_error(&answer);
        assert!(
            err.contains("mongodb_read"),
            "expected refusal pointing at mongodb_read: {err}"
        );
    }

    #[test]
    fn inspection_skips_snowflake_with_actionable_message_and_keeps_local_queries_working() {
        let dir = protocol(
            "connections:\n  wh:\n    type: snowflake\n    host: acme-acct\n    \
             database: ANALYTICS\n    credentials:\n      refresh_token: SF_RT\n\
             steps: []\n",
            "CREATE TABLE local AS SELECT 42 AS n;",
        );

        // Local queries still work even though Snowflake is declared.
        let ok = query(dir.path(), "SELECT n FROM local", 10, None).unwrap();
        assert_eq!(ok["results"][0]["rows"], json!([[42]]), "{ok}");

        // Querying Snowflake points at `arc database query` or a Protocol step.
        let answer = query(dir.path(), "SELECT * FROM wh.public.orders", 10, None).unwrap();
        let err = statement_error(&answer);
        assert!(
            err.contains("arc database query"),
            "expected actionable Snowflake skip message: {err}"
        );
    }

    #[test]
    fn inspection_skips_implicit_engine_snowflake_without_attaching() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("arcform.yaml"),
            "name: sf_engine_test\nengine: snowflake\nsteps:\n  - name: pull\n    sql: pull.sql\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("pull.sql"), "SELECT 1 AS n;").unwrap();
        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        let env: HashMap<String, String> = [
            ("SNOWFLAKE_ACCOUNT".to_string(), "acme-acct".to_string()),
            (
                "SNOWFLAKE_TOKEN".to_string(),
                "tok_secret_12345".to_string(),
            ),
        ]
        .into();
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let on_hand = ExtensionsOnHand::read(&conn);
        let attached = attach_connections(
            &conn,
            &manifest,
            dir.path(),
            &env,
            &|_| None,
            &on_hand,
            PostgresSession::default(),
        );
        assert_eq!(attached.skipped.len(), 1, "{:?}", attached.skipped);
        assert_eq!(
            attached.skipped[0].name,
            crate::connection::IMPLICIT_ENGINE_ALIAS
        );
        assert!(
            attached.skipped[0].reason.contains("Snowflake"),
            "{}",
            attached.skipped[0].reason
        );
        assert!(
            attached.secrets.is_empty(),
            "implicit engine: snowflake must not attach or collect secrets during inspection"
        );
    }
}
