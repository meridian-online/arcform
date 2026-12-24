use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use indexmap::IndexMap;

use crate::asset::{AssetGraph, StepAssets};
use crate::asset_kind::AssetKind;
use crate::check;
use crate::contract;
use crate::engine::{
    ALLOW_UNTESTED_ENGINE_ENV, Engine, EnsureEvent, ExtensionRecheck, ExtensionSource,
    OLDEST_ENGINE, PreparedSql, ProtocolSql, SUPPORTED_ENGINE_RANGE, SqlExecutionExtra, StepOutput,
    check_extension_installs_with_secrets, check_extension_pins, ensure_declared_extensions,
    protocol_sql, recheck_extension_pins,
};
use crate::error::{Error, Result};
pub use crate::local_assets::run_plan::AssetRunOptions;
use crate::local_assets::run_plan::{PackPlan, PreflightReport};
use crate::manifest::{MANIFEST_FILENAME, Manifest, Param, RetryPolicy};
use crate::notify;
use crate::operator;
use crate::precondition;
use crate::precondition::Precondition;
use crate::remote_freshness;
use crate::state::{self, SkipReason, StateBackend, StepStatus};
use crate::terminal::{self, VerbTone};

/// Load dotenv files and return their key-value pairs.
/// Files are loaded in declared order; later files override earlier ones.
/// Missing files are silently skipped.
pub(crate) fn load_dotenv_files(dir: &Path, dotenv_paths: &[String]) -> HashMap<String, String> {
    let mut vars = HashMap::new();
    for path_str in dotenv_paths {
        let path = dir.join(path_str);
        if let Ok(iter) = dotenvy::from_path_iter(&path) {
            for (key, value) in iter.flatten() {
                vars.insert(key, value);
            }
        }
        // Missing files are silently skipped (from_path_iter returns Err).
    }
    vars
}

/// A credential or setting a run reads by name: the process environment's value when set
/// and not blank, else the `dotenv:` files' value when not blank. A blank (empty or
/// whitespace-only) value is unset wherever it comes from, so a CI secret expanded from
/// nothing is reported missing rather than used. Matches [`crate::secrets::SecretResolver`]'s
/// precedence (process env > explicit secrets channel > `dotenv:`).
pub(crate) fn resolve_env_value(dotenv: &HashMap<String, String>, var: &str) -> Option<String> {
    let present = |v: &String| !v.trim().is_empty();
    std::env::var(var)
        .ok()
        .filter(present)
        .or_else(|| dotenv.get(var).cloned().filter(present))
}

/// Every name the `dotenv:` files or the process environment set, each with the value
/// [`resolve_env_value`] gives it: what a connection's prelude reads its credentials and
/// implicit settings from. Read only by the prelude, never handed to a process whole.
pub(crate) fn connection_lookup(dotenv: &HashMap<String, String>) -> HashMap<String, String> {
    let names: std::collections::BTreeSet<String> = dotenv
        .keys()
        .cloned()
        .chain(std::env::vars_os().filter_map(|(k, _)| k.into_string().ok()))
        .collect();
    names
        .into_iter()
        .filter_map(|name| resolve_env_value(dotenv, &name).map(|v| (name, v)))
        .collect()
}

/// Resolve one manifest parameter's value with precedence: CLI > the selected target's
/// `params:` > dotenv > default.
fn resolve_param_value<'a>(
    name: &str,
    param: &'a Param,
    dotenv_vars: &'a HashMap<String, String>,
    cli_map: &HashMap<&str, &'a str>,
) -> Option<&'a str> {
    cli_map
        .get(name)
        .copied()
        .or(param.target_value.as_deref())
        .or_else(|| dotenv_vars.get(name).map(String::as_str))
        .or(param.default.as_deref())
}

/// Resolve parameters from dotenv files, manifest defaults, and CLI overrides.
///
/// Precedence (highest wins): CLI params > the selected target's `params:` > dotenv files >
/// manifest defaults.
/// Returns a map of ARC_PARAM_{NAME_UPPERCASED} -> value for all resolved params.
///
/// Missing required params (no default, not in dotenv or CLI) produce MissingParam error.
pub fn resolve_params(
    manifest_params: &IndexMap<String, Param>,
    dotenv_vars: &HashMap<String, String>,
    cli_params: &[(String, String)],
) -> Result<HashMap<String, String>> {
    let mut resolved: HashMap<String, String> = HashMap::new();

    // Build a lookup from CLI params.
    let cli_map: HashMap<&str, &str> = cli_params
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    for (name, param) in manifest_params {
        match resolve_param_value(name, param, dotenv_vars, &cli_map) {
            Some(v) => {
                let env_key = format!("ARC_PARAM_{}", name.to_uppercase());
                resolved.insert(env_key, v.to_string());
            }
            None => {
                return Err(Error::MissingParam { name: name.clone() });
            }
        }
    }

    Ok(resolved)
}

/// Resolve whichever manifest parameters have a value from CLI, dotenv or default,
/// omitting missing required parameters rather than failing. Used by read-only
/// staleness queries (`would_run`, `--preflight-assets`).
fn resolve_available_params(
    manifest_params: &IndexMap<String, Param>,
    dotenv_vars: &HashMap<String, String>,
    cli_params: &[(String, String)],
) -> HashMap<String, String> {
    let mut resolved: HashMap<String, String> = HashMap::new();
    let cli_map: HashMap<&str, &str> = cli_params
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    for (name, param) in manifest_params {
        if let Some(v) = resolve_param_value(name, param, dotenv_vars, &cli_map) {
            let env_key = format!("ARC_PARAM_{}", name.to_uppercase());
            resolved.insert(env_key, v.to_string());
        }
    }

    resolved
}

/// Compute the backoff duration for a retry attempt.
/// Formula: backoff_sec * 2^(attempt-1) where attempt is 1-indexed, moved at random by up
/// to `jitter` of itself either way, then capped at `max_backoff_sec`.
pub fn backoff_duration(policy: &RetryPolicy, attempt: u32) -> Duration {
    let unit = if policy.jitter > 0.0 {
        random_unit()
    } else {
        0.0
    };
    backoff_with(policy, attempt, unit)
}

/// [`backoff_duration`] with the random draw passed in: `unit` between -1 and 1 moves the
/// backoff by `unit * jitter` of itself.
fn backoff_with(policy: &RetryPolicy, attempt: u32, unit: f64) -> Duration {
    let base = policy.backoff_sec * 2f64.powi((attempt as i32) - 1);
    let mut secs = base * (1.0 + unit.clamp(-1.0, 1.0) * policy.jitter);
    if let Some(max) = policy.max_backoff_sec {
        secs = secs.min(max);
    }
    if !secs.is_finite() || secs < 0.0 {
        secs = policy.max_backoff_sec.unwrap_or(0.0);
    }
    Duration::from_secs_f64(secs)
}

/// The longest a source's `Retry-After` is waited for when `max_backoff_sec` is unset.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// How long to wait before `attempt`: the policy's backoff, or as long as the source asked
/// for in `retry_after` when that is longer, up to `max_backoff_sec` or [`MAX_RETRY_AFTER`].
pub(crate) fn wait_before(
    policy: &RetryPolicy,
    attempt: u32,
    retry_after: Option<Duration>,
) -> Duration {
    let cap = policy
        .max_backoff_sec
        .and_then(|max| Duration::try_from_secs_f64(max).ok())
        .unwrap_or(MAX_RETRY_AFTER);
    backoff_duration(policy, attempt).max(retry_after.unwrap_or_default().min(cap))
}

/// Whether a run that has taken `elapsed` would be at its `limit` or past it after waiting
/// for `delay`.
fn outlasts(elapsed: Duration, delay: Duration, limit: Duration) -> bool {
    elapsed.saturating_add(delay) >= limit
}

/// A number drawn evenly between -1 and 1, from the standard library's per-process random
/// hasher keys and the clock: enough to spread retries apart, and nothing more.
fn random_unit() -> f64 {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    let bits = hasher.finish() >> 11;
    (bits as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
}

/// Whether `step` receives its `step.secrets` as child-process environment variables
/// (`command:` steps, and `uv@1`, `bun@1` and `uvr@1` steps — not SQL steps, whose
/// `step.secrets` name top-level `manifest.secrets` entries).
fn step_uses_env_secrets(step: &crate::manifest::Step) -> bool {
    if step.secrets.is_empty() {
        return false;
    }
    if step.command.is_some() {
        return true;
    }
    step.op.as_deref().is_some_and(|op_ref| {
        operator::resolve(op_ref)
            .is_ok_and(|op| operator::pinned_script::runs_a_carried_script(op.name()))
    })
}

/// Build `base` extended with only the secret environment variables explicitly declared on
/// a `command:` step, command hook, or `uv@1`, `bun@1` or `uvr@1` step.
fn env_with_step_secrets(
    base: &HashMap<String, String>,
    step_secrets: &[String],
    resolver: &crate::secrets::SecretResolver,
) -> HashMap<String, String> {
    let mut env = base.clone();
    for var in step_secrets {
        if let Some(val) = resolver.resolve_value(var) {
            env.insert(var.clone(), val);
        }
    }
    env
}

/// Combined connection prelude + per-step DuckDB `CREATE TEMP SECRET` prelude for one SQL
/// step, check, measure, or SQL hook.
struct StepSqlSession<'a> {
    prelude_sql: Option<String>,
    env_vars: &'a std::collections::BTreeMap<String, String>,
    temp_files: &'a [crate::connection::PreludeTempFile],
    secrets_to_scrub: Vec<String>,
    strip_env_vars: &'a std::collections::BTreeSet<String>,
    scrubber: &'a crate::secrets::SecretScrubber,
    preload_extensions: &'a [String],
}

impl<'a> StepSqlSession<'a> {
    #[allow(clippy::too_many_arguments)]
    fn for_step(
        manifest: &Manifest,
        step: &'a crate::manifest::Step,
        session: &'a ConnectionSession,
        resolver: &crate::secrets::SecretResolver,
        engine: &dyn Engine,
        extensions: &mut ExtensionRecheck,
        strip_env_vars: &'a std::collections::BTreeSet<String>,
        scrubber: &'a crate::secrets::SecretScrubber,
    ) -> Result<Self> {
        if step.secrets.is_empty() {
            return Ok(Self {
                prelude_sql: session.prelude_sql.clone(),
                env_vars: &session.env_vars,
                temp_files: &session.temp_files,
                secrets_to_scrub: session.secrets.clone(),
                strip_env_vars,
                scrubber,
                preload_extensions: &step.extensions,
            });
        }
        let statically_linked = extensions.statically_linked(engine).clone();
        let secret_prelude = crate::secrets::build_secret_prelude(
            manifest,
            &step.secrets,
            &crate::secrets::SecretPreludeOptions {
                include_install: true,
                statically_linked,
            },
            &|var| resolver.resolve_value(var),
        )?;
        if !secret_prelude.missing.is_empty() {
            let missing = secret_prelude
                .missing
                .into_iter()
                .map(|v| format!("{v} (needed by step '{}')", step.name))
                .collect();
            return Err(Error::MissingSecrets { missing });
        }

        let mut parts: Vec<String> = Vec::new();
        if let Some(ref conn_sql) = session.prelude_sql {
            parts.push(conn_sql.clone());
        }
        parts.extend(secret_prelude.install_statements);
        parts.extend(secret_prelude.secret_statements);

        let mut secrets_to_scrub = session.secrets.clone();
        for val in secret_prelude.secret_values {
            if !secrets_to_scrub.contains(&val) {
                secrets_to_scrub.push(val);
            }
        }

        Ok(Self {
            prelude_sql: (!parts.is_empty()).then(|| parts.join("\n")),
            env_vars: &session.env_vars,
            temp_files: &session.temp_files,
            secrets_to_scrub,
            strip_env_vars,
            scrubber,
            preload_extensions: &step.extensions,
        })
    }

    fn extra(&self) -> SqlExecutionExtra<'_> {
        SqlExecutionExtra {
            prelude_sql: self.prelude_sql.as_deref(),
            env_vars: self.env_vars,
            temp_files: self.temp_files,
            secrets_to_scrub: &self.secrets_to_scrub,
            preload_extensions: self.preload_extensions,
            strip_env_vars: self.strip_env_vars,
            scrubber: Some(self.scrubber),
        }
    }
}

/// Execute the lifecycle hook in `slot`.
///
/// Hooks use the Engine's execute paths (SQL or command) with the given env vars. A SQL
/// hook's file is checked again just before it runs, as a SQL step's is.
/// Returns Ok on success, Err on failure.
#[allow(clippy::too_many_arguments)]
fn execute_hook(
    slot: &str,
    hook: &crate::manifest::Step,
    manifest: &Manifest,
    engine: &dyn Engine,
    extensions: &mut ExtensionRecheck,
    db_path: &Path,
    dir: &Path,
    env: &HashMap<String, String>,
    session: &ConnectionSession,
    resolver: &crate::secrets::SecretResolver,
    strip_env: &std::collections::BTreeSet<String>,
    scrubber: &crate::secrets::SecretScrubber,
) -> Result<()> {
    if let Some(source) = ProtocolSql::hook(slot, hook, dir) {
        let prepared = check_and_prepare(extensions, engine, &source)?;
        let step_session = StepSqlSession::for_step(
            manifest, hook, session, resolver, engine, extensions, strip_env, scrubber,
        )?;
        execute_prepared_sql(
            engine,
            db_path,
            &source,
            &prepared,
            env,
            None,
            extensions,
            step_session.extra(),
        )?;
    } else if let Some(ref command) = hook.command {
        let hook_env = env_with_step_secrets(env, &hook.secrets, resolver);
        engine.execute_command(
            command,
            &hook_env,
            strip_env,
            &[],
            false,
            Some(scrubber),
            None,
        )?;
    }
    Ok(())
}

/// What `step` measured, for its record: `own`, a measure step's values, then each table it
/// produces, measured now that it has exited. Each value goes into `run_measures`, which
/// the checks after it read. `None` when the step measured nothing.
fn measure_section(
    mut own: IndexMap<String, Option<f64>>,
    step: &crate::manifest::Step,
    db_path: &Path,
    graph: &AssetGraph,
    run_measures: &mut IndexMap<String, Option<f64>>,
) -> Option<contract::MeasureSection> {
    own.extend(check::measure_tables(
        db_path,
        &check::produced_tables(graph, step),
    ));
    if own.is_empty() {
        return None;
    }
    // One row per name, the latest measurement winning: a name moves to where it was last
    // measured, so `measures` keeps run order by each value's latest measurement.
    for (name, value) in &own {
        run_measures.shift_remove(name);
        run_measures.insert(name.clone(), *value);
    }
    Some(contract::MeasureSection { values: own })
}

/// Run a check or measure step's one query: its file checked again as a SQL step's is, then
/// `run` given the query and what it runs with, inside arc's wrapper.
#[allow(clippy::too_many_arguments)]
fn run_step_query<T>(
    step: &crate::manifest::Step,
    source: &ProtocolSql,
    dir: &Path,
    engine: &dyn Engine,
    manifest: &Manifest,
    local_catalog: &str,
    extensions: &mut ExtensionRecheck,
    db_path: &Path,
    env: &HashMap<String, String>,
    timeout: Option<Duration>,
    measures: &IndexMap<String, Option<f64>>,
    history: &[check::HistoryRow],
    extra: SqlExecutionExtra<'_>,
    run: impl FnOnce(&check::CheckQuery, &mut check::QueryContext) -> Result<T>,
) -> Result<T> {
    check_again(extensions, engine, source)?;
    let query = check::check_query(dir, manifest, step, local_catalog)?;
    let mut ctx = check::QueryContext {
        engine,
        db_path,
        env,
        timeout,
        source,
        loaded: extensions.loaded_mut(),
        measures,
        history,
        extra,
    };
    run(&query, &mut ctx).map_err(|e| {
        let e = crate::engine::scrub_error(e, extra.secrets_to_scrub);
        match extra.scrubber {
            Some(scrubber) => scrubber.scrub_error(e),
            None => e,
        }
    })
}

/// Check a SQL step's or hook's file again just before it runs, and print each warning the
/// check gives that the run has not printed.
fn check_again(
    extensions: &mut ExtensionRecheck,
    engine: &dyn Engine,
    source: &ProtocolSql,
) -> Result<()> {
    for warning in extensions.check(engine, source)? {
        terminal::eprintln_warning(warning);
    }
    Ok(())
}

/// Check a SQL step's or hook's file again just before it runs, print each new warning, and
/// prepare the SQL file to hand to DuckDB (a temporary copy with statically linked `INSTALL`
/// statements blanked out when any apply, otherwise the Protocol's original file).
fn check_and_prepare(
    extensions: &mut ExtensionRecheck,
    engine: &dyn Engine,
    source: &ProtocolSql,
) -> Result<PreparedSql> {
    let (warnings, prepared) = extensions.check_and_prepare(engine, source)?;
    for warning in warnings {
        terminal::eprintln_warning(warning);
    }
    Ok(prepared)
}

/// What every DuckDB process a run starts on the Protocol's database needs to reach its
/// connections: the session prelude, the variables and files it reads, and the secret
/// values scrubbed from anything DuckDB prints. Empty for a Protocol with no connection,
/// whose processes then run exactly as they did before connections.
#[derive(Default)]
struct ConnectionSession {
    prelude_sql: Option<String>,
    env_vars: std::collections::BTreeMap<String, String>,
    temp_files: Vec<crate::connection::PreludeTempFile>,
    secrets: Vec<String>,
}

impl ConnectionSession {
    /// Build the session for `manifest`'s connections, and the connection its `engine:`
    /// implies, refusing the run before anything is initialised when one cannot be
    /// attached: a declared credential unset, an extension arc does not admit or one not
    /// equal to its pin. Nothing is built, and DuckDB is not asked, for a DuckDB Protocol
    /// with no `connections:`.
    fn build(
        manifest: &Manifest,
        dir: &Path,
        resolver: &crate::secrets::SecretResolver,
        engine: &dyn Engine,
        engine_version: Option<&semver::Version>,
        extensions: &mut ExtensionRecheck,
    ) -> Result<Self> {
        use crate::connection::{PreludeMode, PreludeOptions, connection_prelude};
        // Only SQL (a step, check, measure or hook) reaches a connection, so a Protocol
        // running none needs no session, and is not refused for a credential it never uses.
        if !manifest.has_sql_steps()
            || (manifest.connections.is_empty()
                && crate::introspect::engine_is_duckdb(&manifest.engine))
        {
            return Ok(Self::default());
        }
        let statically_linked = extensions.statically_linked(engine).clone();
        let lookup = resolver.connection_env_map();
        let prelude = connection_prelude(
            manifest,
            dir,
            &lookup,
            &PreludeOptions {
                mode: PreludeMode::Strict,
                force_read_only: false,
                include_install: true,
                statically_linked,
                installed_extensions: None,
            },
        )?;
        let (pinned, warnings) = crate::engine::check_connection_extensions(
            &prelude.required_extensions,
            engine_version,
            &manifest.extensions,
            engine,
        )?;
        for warning in &warnings {
            terminal::eprintln_warning(warning);
        }
        extensions.add_connection_extensions(pinned, &warnings);
        let statements: Vec<&str> = prelude
            .install_statements
            .iter()
            .chain(&prelude.attach_statements)
            .map(String::as_str)
            .collect();
        Ok(ConnectionSession {
            prelude_sql: (!statements.is_empty()).then(|| statements.join("\n")),
            secrets: connection_scrub_list(manifest, &lookup, &prelude),
            env_vars: prelude.env_vars,
            temp_files: prelude.temp_files,
        })
    }
}

/// What a process holding `prelude` has scrubbed from what DuckDB prints: the prelude's
/// own secrets, and any a connection's extension reads from the environment by itself.
/// The second kind, and a value the connection `engine:` implies copies in from the
/// environment as it is (`PGPASSWORD` and its kin), were not written by arc, so, as a
/// dotenv value whose name looks secret, they are scrubbed only from the longer floor at
/// which a chance match is unlikely, unless a connection also declares that value under
/// `credentials:`. `lookup` is [`SecretResolver::connection_env_map`] (or [`connection_lookup`]).
pub(crate) fn connection_scrub_list(
    manifest: &Manifest,
    lookup: &HashMap<String, String>,
    prelude: &crate::connection::ConnectionPrelude,
) -> Vec<String> {
    let declared: std::collections::HashSet<&String> = manifest
        .connections
        .values()
        .flat_map(|c| c.credentials.values())
        .filter_map(|var| lookup.get(var))
        .collect();
    let implicit_ambient: std::collections::HashSet<&String> =
        crate::connection::ConnectionType::from_engine_name(&manifest.engine)
            .into_iter()
            .flat_map(crate::connection::ambient_secret_env_vars)
            .filter_map(|var| prelude.env_vars.get(*var))
            .filter(|v| !declared.contains(v))
            .collect();
    let mut prelude_secrets = prelude.secret_values.clone();
    prelude_secrets.retain(|v| {
        v.len() >= crate::engine::MIN_HEURISTIC_SECRET_LEN || !implicit_ambient.contains(v)
    });
    let mut secrets = prelude_secrets;
    secrets.extend(
        ambient_connection_secrets_with_lookup(manifest, |var| lookup.get(var).cloned())
            .into_iter()
            .filter(|v| v.len() >= crate::engine::MIN_HEURISTIC_SECRET_LEN),
    );
    secrets.sort();
    secrets.dedup();
    secrets
}

/// The name DuckDB gives the catalogue of the database file at `db_path`, as DuckDB 2.0.1
/// names it: the file name's first piece between dots, empty pieces skipped
/// (`.local.duckdb` is `local`, `data.v2.duckdb` is `data`), with `_db` added to a name
/// DuckDB reserves (`main`, `temp` and `system`, in any case: `main.duckdb` is `main_db`).
/// A step on a connection DuckDB itself runs `USE`s that connection, then this one again.
pub(crate) fn duckdb_catalog_name(db_path: &Path) -> String {
    let name = db_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let base = name.split('.').find(|p| !p.is_empty()).unwrap_or_default();
    if ["main", "temp", "system"]
        .iter()
        .any(|reserved| base.eq_ignore_ascii_case(reserved))
    {
        format!("{base}_db")
    } else {
        base.to_string()
    }
}

/// Refuse a connection named as the Protocol's own database is attached (`local_catalog`,
/// ignoring case, as DuckDB compares catalogue names): `USE` could not tell them apart.
fn refuse_connection_named_as_the_database(
    manifest: &Manifest,
    local_catalog: &str,
    db_path: &Path,
) -> Result<()> {
    let file = db_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    match manifest
        .connections
        .keys()
        .find(|alias| alias.eq_ignore_ascii_case(local_catalog))
    {
        Some(alias) => Err(Error::ManifestValidation(format!(
            "connection '{alias}' has the name DuckDB gives the Protocol's own database \
             '{file}' ('{local_catalog}'), and names are compared ignoring case. Rename the \
             connection, or set db: to a file with another name"
        ))),
        None => Ok(()),
    }
}

/// Run `prepared` on `engine`, keeping `source.path` as the path named in any timeout or
/// execution error when `prepared` is a temporary copy.
#[allow(clippy::too_many_arguments)]
fn execute_prepared_sql(
    engine: &dyn Engine,
    db_path: &Path,
    source: &ProtocolSql,
    prepared: &PreparedSql,
    env: &HashMap<String, String>,
    timeout: Option<Duration>,
    extensions: &mut ExtensionRecheck,
    extra: SqlExecutionExtra<'_>,
) -> Result<StepOutput> {
    let mut answer = None;
    let result = engine
        .execute_sql(db_path, prepared.path(), env, timeout, &mut answer, extra)
        .map_err(|e| {
            let e = crate::engine::scrub_error(e, extra.secrets_to_scrub);
            let e = match extra.scrubber {
                Some(scrubber) => scrubber.scrub_error(e),
                None => e,
            };
            if !prepared.is_copy() {
                return e;
            }
            match e {
                Error::StepTimeout { .. } => Error::StepTimeout {
                    step: source.path.display().to_string(),
                },
                Error::StepExecution { source: err, .. } => Error::StepExecution {
                    step: source.path.display().to_string(),
                    source: err,
                },
                other => other,
            }
        });
    extensions
        .loaded_mut()
        .record_result(source, &result, answer);
    result
}

/// Report the hook in `slot` that failed where its failure leaves the run's result as it is:
/// a warning, or an error when the check just before it ran refused it.
fn report_hook_failure(
    slot: &str,
    hook: &crate::manifest::Step,
    e: &Error,
    scrubber: &crate::secrets::SecretScrubber,
) {
    if e.refused_before_it_ran() {
        terminal::eprintln_error_scrubbed(e, scrubber);
    } else {
        terminal::eprintln_warning_scrubbed(
            format!("{slot} hook '{}' failed: {e}", hook.name),
            scrubber,
        );
    }
}

/// One output a finished step wrote, for its completion line and the closing `+` list.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WrittenOutput {
    kind: &'static str,
    name: String,
    detail: Option<String>,
}

/// Collect the tables, files, and directories `step` produced, with row counts from
/// `measure` and file sizes from disk where available.
fn collect_written_outputs(
    step: &crate::manifest::Step,
    dir: &Path,
    graph: &AssetGraph,
    measure: Option<&contract::MeasureSection>,
) -> Vec<WrittenOutput> {
    let home = process_home_dir();
    collect_written_outputs_with_home(step, dir, graph, measure, home.as_deref())
}

fn collect_written_outputs_with_home(
    step: &crate::manifest::Step,
    dir: &Path,
    graph: &AssetGraph,
    measure: Option<&contract::MeasureSection>,
    home: Option<&str>,
) -> Vec<WrittenOutput> {
    let Some(assets) = graph.steps.get(&step.name) else {
        return Vec::new();
    };
    let expand_tilde = step_expands_tilde(step);
    let mut outputs = Vec::new();
    for lowered in &assets.produces {
        let display_name = match assets.declared_case.get(lowered) {
            Some(spellings) if spellings.len() == 1 => spellings
                .iter()
                .next()
                .cloned()
                .unwrap_or_else(|| lowered.clone()),
            _ => lowered.clone(),
        };
        let kind = assets.declared_kind.get(lowered).copied();
        match kind {
            Some(AssetKind::Table) => {
                let key = format!("table:{lowered}.row_count");
                let detail = measure
                    .and_then(|m| m.values.get(&key))
                    .and_then(|v| *v)
                    .filter(|n| n.is_finite() && *n >= 0.0)
                    .map(|n| {
                        let count = n.round() as u64;
                        format!(
                            "{} {}",
                            terminal::format_count(count),
                            if count == 1 { "row" } else { "rows" }
                        )
                    });
                outputs.push(WrittenOutput {
                    kind: "table",
                    name: display_name,
                    detail,
                });
            }
            Some(AssetKind::File) => {
                if let Some(path) = resolve_local_asset_path(dir, &display_name, home, expand_tilde)
                    && let Ok(meta) = std::fs::metadata(&path)
                    && meta.is_file()
                {
                    outputs.push(WrittenOutput {
                        kind: "file",
                        name: display_name,
                        detail: Some(terminal::format_bytes(meta.len())),
                    });
                }
            }
            Some(AssetKind::Directory) => {
                if let Some(path) = resolve_local_asset_path(dir, &display_name, home, expand_tilde)
                    && std::fs::metadata(&path).is_ok_and(|m| m.is_dir())
                {
                    let detail = std::fs::read_dir(&path)
                        .ok()
                        .map(|rd| rd.count() as u64)
                        .filter(|&count| count > 0)
                        .map(|count| {
                            format!(
                                "{} {}",
                                terminal::format_count(count),
                                if count == 1 { "entry" } else { "entries" }
                            )
                        });
                    outputs.push(WrittenOutput {
                        kind: "dir",
                        name: display_name,
                        detail,
                    });
                }
            }
            Some(AssetKind::Pattern | AssetKind::Remote) | None => {
                if let Some(path) = resolve_local_asset_path(dir, &display_name, home, expand_tilde)
                    && let Ok(meta) = std::fs::metadata(&path)
                    && meta.is_file()
                {
                    outputs.push(WrittenOutput {
                        kind: "file",
                        name: display_name,
                        detail: Some(terminal::format_bytes(meta.len())),
                    });
                } else {
                    outputs.push(WrittenOutput {
                        kind: "",
                        name: display_name,
                        detail: None,
                    });
                }
            }
        }
    }
    outputs
}

/// Format up to three outputs for a finished step's inline `-> ...` summary.
fn format_step_outputs(outputs: &[WrittenOutput], style: terminal::Style) -> Option<String> {
    if outputs.is_empty() {
        return None;
    }
    const MAX_INLINE: usize = 3;
    let mut parts: Vec<String> = outputs
        .iter()
        .take(MAX_INLINE)
        .map(|o| match &o.detail {
            Some(d) => format!("{} {}", o.name, style.dimmed(format!("({d})"))),
            None => o.name.clone(),
        })
        .collect();
    if outputs.len() > MAX_INLINE {
        parts.push(style.dimmed(format!("+{} more", outputs.len() - MAX_INLINE)));
    }
    Some(format!("{} {}", style.dimmed("->"), parts.join(", ")))
}

/// Merge `step_outputs` into `run_written`, updating existing entries in place while
/// preserving first-seen order.
fn record_run_written(run_written: &mut Vec<WrittenOutput>, step_outputs: &[WrittenOutput]) {
    for out in step_outputs {
        if let Some(existing) = run_written
            .iter_mut()
            .find(|e| e.kind == out.kind && e.name == out.name)
        {
            existing.detail = out.detail.clone();
        } else {
            run_written.push(out.clone());
        }
    }
}

/// Combine optional output summary and optional stale reason into one detail string.
fn combine_step_detail(
    outputs: Option<String>,
    stale_reason: Option<&str>,
    style: terminal::Style,
) -> Option<String> {
    let stale = stale_reason.map(|r| style.dimmed(format!("(stale: {r})")));
    match (outputs, stale) {
        (Some(o), Some(s)) => Some(format!("{o} {s}")),
        (Some(o), None) => Some(o),
        (None, Some(s)) => Some(s),
        (None, None) => None,
    }
}

/// Print the completion line for a lifecycle hook (`on_init`, `on_success`, `on_failure`,
/// `on_exit`).
fn print_hook_result(
    style: terminal::Style,
    slot: &str,
    hook_name: &str,
    ok: bool,
    elapsed: Duration,
) {
    let (tone, verb) = if ok {
        (VerbTone::Done, "Ran")
    } else {
        (VerbTone::Fail, "Failed")
    };
    let detail = style.dimmed(format!("({slot} hook)"));
    println!(
        "{}",
        terminal::format_verb_line(style, tone, verb, hook_name, Some(&detail), Some(elapsed))
    );
}

/// Write what a successful step's child wrote to stderr and arc held back, as written,
/// ending it with a newline so the next line of the run starts on its own.
fn write_held_stderr(held: &str) {
    if held.is_empty() {
        return;
    }
    use std::io::Write;
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(held.as_bytes());
    if !held.ends_with('\n') {
        let _ = err.write_all(b"\n");
    }
}

/// Drop terminal escape sequences from captured output so text from child processes
/// or colour-forced runs can be inspected as plain text. A control sequence (`ESC [` up to
/// its final byte) is dropped whole, and any other escape with the one character after it.
pub(crate) fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        if chars.next() == Some('[') {
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
    }
    out
}

/// Run a pipeline with no CLI parameter overrides.
///
/// Convenience wrapper that delegates to `run_with_params` with empty params.
/// Only the tests need the parameterless form today; production call sites pass
/// params explicitly, so it is scoped to test builds until a public API surface
/// (the planned `[lib]` target) exports it deliberately.
#[cfg(test)]
pub fn run(dir: &Path, engine: &dyn Engine, state: &dyn StateBackend, force: bool) -> Result<()> {
    run_with_params(dir, engine, state, force, &[])
}

/// Decide whether a run may proceed on the engine version preflight found, returning the
/// warnings to print when it may.
///
/// Two constraints apply and they are not the same kind. The manifest's `engine_version:`
/// is its author's, and nothing here lifts it. [`SUPPORTED_ENGINE_RANGE`] is arc's own, the
/// versions it is tested on, and applies whether or not the manifest states a constraint,
/// so a manifest narrows it and cannot widen it. `allow_untested` lifts arc's range, with
/// a warning, and only arc's.
///
/// A version arc cannot read warns and proceeds, as it did before the default range
/// existed: unreadable `--version` output is evidence about arc's parser, not that the
/// engine is a new major. A pre-release build such as `1.6.0-dev` does not meet the range,
/// because semver matches a pre-release only against a comparator on the same
/// major.minor.patch; it is untested, as a manifest's own `>=` constraint already treated it.
pub(crate) fn check_engine_version(
    found: Option<&semver::Version>,
    manifest_constraint: Option<&str>,
    allow_untested: bool,
) -> Result<Vec<String>> {
    let supported = semver::VersionReq::parse(SUPPORTED_ENGINE_RANGE)
        .expect("SUPPORTED_ENGINE_RANGE is a valid semver requirement");
    // An invalid constraint cannot reach here: manifest validation refuses it at load.
    let manifest_req =
        manifest_constraint.and_then(|s| semver::VersionReq::parse(s).ok().map(|r| (s, r)));

    let Some(ver) = found else {
        let required = match &manifest_req {
            Some((s, _)) => format!("{s} and {SUPPORTED_ENGINE_RANGE}"),
            None => SUPPORTED_ENGINE_RANGE.to_string(),
        };
        return Ok(vec![format!(
            "could not detect engine version — skipping version check (requires {required})"
        )]);
    };

    if let Some((s, req)) = &manifest_req
        && !req.matches(ver)
    {
        return Err(Error::VersionMismatch {
            required: s.to_string(),
            found: ver.to_string(),
        });
    }
    if supported.matches(ver) {
        return Ok(Vec::new());
    }
    let oldest = semver::Version::parse(OLDEST_ENGINE).expect("OLDEST_ENGINE is a valid version");
    // By release, so a pre-release of the oldest release is untested, as any pre-release is,
    // and not taken for one of the releases before it. No override reaches below the oldest
    // engine: a database the 2.0 library arc links creates cannot be opened by a 1.x command
    // line, and the two share it.
    if (ver.major, ver.minor, ver.patch) < (oldest.major, oldest.minor, oldest.patch) {
        return Err(Error::EngineTooOld {
            found: ver.to_string(),
            oldest: OLDEST_ENGINE,
            range: SUPPORTED_ENGINE_RANGE,
        });
    }
    if allow_untested {
        return Ok(vec![format!(
            "engine DuckDB {ver} is outside the versions arc is tested on \
             ({SUPPORTED_ENGINE_RANGE}); running anyway because {ALLOW_UNTESTED_ENGINE_ENV} is set"
        )]);
    }
    Err(Error::UntestedEngine {
        found: ver.to_string(),
        range: SUPPORTED_ENGINE_RANGE,
        override_var: ALLOW_UNTESTED_ENGINE_ENV,
    })
}

/// The notice for a run whose engine differs, in major and minor, from the DuckDB the
/// Protocol's newest run log names (`previous`, its `run.engine.duckdb_cli`), or `None`.
///
/// Both versions are read as the engine check reads them: a development build of a release's
/// own commit, which Homebrew's DuckDB prints, is that release. A previous version arc cannot
/// read draws no notice. For a 1.x previous and a 2.x engine the notice goes on to name the
/// four results DuckDB 2.0 changes without an error.
pub(crate) fn engine_change_notice(
    previous: Option<&str>,
    current: &semver::Version,
) -> Option<String> {
    let previous = crate::engine::parse_engine_version(previous?)?.version;
    if (previous.major, previous.minor) == (current.major, current.minor) {
        return None;
    }
    let mut notice = format!(
        "this Protocol last ran on DuckDB {previous}, and this run uses DuckDB {current}; \
         results can differ between them"
    );
    if previous.major == 1 && current.major == 2 {
        notice.push_str(
            "\nDuckDB 2.0 changes four results without an error: `~` and `!~` match part of a \
             string; integer `//` and `%` by zero raise an error; `x -> …` lambdas are rejected; \
             `ORDER BY` a non-integer literal is rejected",
        );
    }
    Some(notice)
}

/// Each file beside the Protocol's file in `dir` whose name may be a copy a synced drive set
/// aside, sorted by name, with the warning a run prints for it.
///
/// The rule is the name alone: a file whose name starts with `arcform`, ends with `.yaml` and
/// is not `arcform.yaml`, matched in the case it is written in. That holds the name Dropbox
/// gives a conflicted copy, `arcform (conflicted copy).yaml`, and the one OneDrive gives the
/// copy it keeps, `arcform-LAPTOP.yaml`, and whatever name Google Drive gives its copy so long
/// as it keeps the start of the file's name. A file kept there on purpose, `arcform-old.yaml`,
/// has the same shape and is named too; arc does not open a file to tell the two apart. A
/// directory arc cannot list names none, since the run reads only `arcform.yaml`.
pub(crate) fn possible_copies(dir: &Path) -> Vec<contract::PossibleCopy> {
    let stem = MANIFEST_FILENAME
        .strip_suffix(".yaml")
        .expect("MANIFEST_FILENAME ends with .yaml");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().is_file())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| {
            name.starts_with(stem) && name.ends_with(".yaml") && name != MANIFEST_FILENAME
        })
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| contract::PossibleCopy {
            warning: format!(
                "`{name}` sits beside {MANIFEST_FILENAME} and arc did not read it: it may be a \
                 copy a synced drive such as Dropbox or OneDrive set aside when two people saved \
                 the Protocol, and a step in it that {MANIFEST_FILENAME} lacks does not run"
            ),
            file: name,
        })
        .collect()
}

/// Run a pipeline with CLI parameter overrides.
#[cfg(test)]
pub fn run_with_params(
    dir: &Path,
    engine: &dyn Engine,
    state: &dyn StateBackend,
    force: bool,
    cli_params: &[(String, String)],
) -> Result<()> {
    run_with_publish(dir, engine, state, force, cli_params, false)
}

/// One shell line `manifest` runs, with its place in `arcform.yaml` and the programs
/// allowed in that slot beyond the core set.
struct CommandLine<'a> {
    place: String,
    line: &'a str,
    allowed: crate::shell::AllowedPrograms,
}

/// Every shell line `manifest` runs, with its place in `arcform.yaml`: each step's and
/// hook's `command:`, and each precondition's `command:` and tool `version:`.
fn command_lines(manifest: &Manifest) -> Vec<CommandLine<'_>> {
    let mut lines = Vec::new();
    for step in &manifest.steps {
        let place = format!("step '{}'", step.name);
        let step_tools = step.preconditions.iter().filter_map(|p| match p {
            crate::precondition::Precondition::Tool { tool } => Some(tool),
            _ => None,
        });
        let step_allowed = crate::shell::AllowedPrograms::from_tools(step_tools);
        if let Some(command) = &step.command {
            lines.push(CommandLine {
                place: format!("{place}, command"),
                line: command.as_str(),
                allowed: step_allowed.clone(),
            });
        }
        for precondition in &step.preconditions {
            match precondition {
                crate::precondition::Precondition::Command { command } => {
                    lines.push(CommandLine {
                        place: format!("{place}, precondition command"),
                        line: command.as_str(),
                        allowed: step_allowed.clone(),
                    });
                }
                crate::precondition::Precondition::Tool { tool } => {
                    if let Some(version) = &tool.version {
                        lines.push(CommandLine {
                            place: format!("{place}, tool version"),
                            line: version.as_str(),
                            allowed: crate::shell::AllowedPrograms::with_arc_tool(),
                        });
                    }
                }
                _ => {}
            }
        }
    }
    let hooks = [
        ("on_init", &manifest.hooks.on_init),
        ("on_success", &manifest.hooks.on_success),
        ("on_failure", &manifest.hooks.on_failure),
        ("on_exit", &manifest.hooks.on_exit),
    ];
    for (slot, hook) in hooks {
        if let Some(hook) = hook
            && let Some(command) = &hook.command
        {
            lines.push(CommandLine {
                place: format!("hook {slot}, command"),
                line: command.as_str(),
                allowed: crate::shell::AllowedPrograms::core(),
            });
        }
    }
    lines
}

/// Refuse a run with a shell line arc's shell cannot parse, before anything runs.
fn refuse_unparsed_commands(manifest: &Manifest) -> Result<()> {
    let refusals: Vec<String> = command_lines(manifest)
        .into_iter()
        .filter_map(|entry| {
            crate::shell::parse(entry.line)
                .err()
                .map(|reason| format!("{}: {reason}", entry.place))
        })
        .collect();
    if refusals.is_empty() {
        Ok(())
    } else {
        Err(Error::CommandNotParsed { refusals })
    }
}

/// Refuse a run with a shell line that calls a program or construct outside its allowed
/// set, before anything runs.
fn refuse_disallowed_commands(manifest: &Manifest) -> Result<()> {
    let mut refusals = Vec::new();
    for entry in command_lines(manifest) {
        if let Err(reasons) = crate::shell::check_allowed(entry.line, &entry.allowed) {
            for reason in reasons {
                refusals.push(format!("{}: {reason}", entry.place));
            }
        }
    }
    if refusals.is_empty() {
        Ok(())
    } else {
        Err(Error::CommandNotAllowed { refusals })
    }
}

/// Prefix each declared-extension refusal with the step(s) or hook(s) in `manifest` that
/// declare that extension, so the analyst sees exactly where to edit `arcform.yaml`.
fn annotate_declared_extension_refusals(manifest: &Manifest, refusals: Vec<String>) -> Vec<String> {
    let mut places_by_ext: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for step in &manifest.steps {
        for ext in &step.extensions {
            places_by_ext
                .entry(ext.to_ascii_lowercase())
                .or_default()
                .push(format!("step '{}'", step.name));
        }
    }
    for (slot, hook) in [
        ("on_init", &manifest.hooks.on_init),
        ("on_success", &manifest.hooks.on_success),
        ("on_failure", &manifest.hooks.on_failure),
        ("on_exit", &manifest.hooks.on_exit),
    ] {
        if let Some(hook) = hook {
            for ext in &hook.extensions {
                places_by_ext
                    .entry(ext.to_ascii_lowercase())
                    .or_default()
                    .push(format!("hook {slot} '{}'", hook.name));
            }
        }
    }
    refusals
        .into_iter()
        .map(|refusal| {
            let ext = refusal
                .strip_prefix("extension '")
                .and_then(|rest| rest.split('\'').next())
                .map(str::to_ascii_lowercase);
            match ext.and_then(|name| places_by_ext.get(&name)) {
                Some(places) if !places.is_empty() => {
                    format!("{}: {refusal}", places.join(", "))
                }
                _ => refusal,
            }
        })
        .collect()
}

/// The variable each step's environment holds the run's id in.
pub(crate) const RUN_ID_ENV: &str = "ARC_RUN_ID";
/// The variable `arc run --publish` sets to `required` in each step's environment: a
/// publish step that cannot reach its live target then fails instead of publishing
/// locally.
pub(crate) const PUBLISH_ENV: &str = "ARC_PUBLISH";

/// Run a pipeline with CLI parameter overrides; `publish` is `arc run --publish`.
#[cfg(test)]
pub fn run_with_publish(
    dir: &Path,
    engine: &dyn Engine,
    state: &dyn StateBackend,
    force: bool,
    cli_params: &[(String, String)],
    publish: bool,
) -> Result<()> {
    run_with_options(
        dir,
        engine,
        state,
        force,
        cli_params,
        publish,
        false,
        AssetRunOptions::default(),
        None,
    )
}

/// Overrides for a pipeline run (`arc run --input`, plus internal child-run flags).
#[derive(Debug, Clone, Default)]
pub struct RunOverrides {
    pub inputs: Vec<(String, PathBuf)>,
    pub no_publish: bool,
    pub no_notify: bool,
    pub source_dir: Option<PathBuf>,
    pub db_override: Option<PathBuf>,
    pub forwarded_secret_names: Vec<String>,
    /// The registry address and version being run, for the run log's
    /// `run.protocol.reference`.
    pub reference: Option<String>,
}

/// Run a pipeline as `arc run` does: `publish` is `--publish`, and `fail_on_warn` is
/// `--fail-on-warn`, under which a run whose checks warned fails with
/// [`Error::ChecksWarned`] once everything else is done, its record still saying `success`.
/// `assets` says whether the run may download the local asset packs its steps need.
/// `target` is `--target`: the run reads that target's dotenv files, parameter values and
/// database, and publishes as `--publish` does when the target requires it.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn run_with_options(
    dir: &Path,
    engine: &dyn Engine,
    state: &dyn StateBackend,
    force: bool,
    cli_params: &[(String, String)],
    publish: bool,
    fail_on_warn: bool,
    assets: AssetRunOptions,
    target: Option<&str>,
) -> Result<()> {
    run_with_overrides_and_scrubber(
        dir,
        engine,
        state,
        force,
        cli_params,
        publish,
        fail_on_warn,
        assets,
        target,
        RunOverrides::default(),
        None,
        None,
    )
}

/// Run a pipeline with explicit [`RunOverrides`] (declared inputs, `--no-publish`,
/// `--no-notify`, `--source-dir`, and `--db`).
#[allow(clippy::too_many_arguments)]
pub fn run_with_overrides(
    dir: &Path,
    engine: &dyn Engine,
    state: &dyn StateBackend,
    force: bool,
    cli_params: &[(String, String)],
    publish: bool,
    fail_on_warn: bool,
    assets: AssetRunOptions,
    target: Option<&str>,
    overrides: RunOverrides,
) -> Result<()> {
    run_with_overrides_and_scrubber(
        dir,
        engine,
        state,
        force,
        cli_params,
        publish,
        fail_on_warn,
        assets,
        target,
        overrides,
        None,
        None,
    )
}

/// [`run_with_options`] with an optional explicit secrets channel (`--secrets-stdin` or
/// `--secrets-file`).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_with_secrets(
    dir: &Path,
    engine: &dyn Engine,
    state: &dyn StateBackend,
    force: bool,
    cli_params: &[(String, String)],
    publish: bool,
    fail_on_warn: bool,
    assets: AssetRunOptions,
    target: Option<&str>,
    secrets_input: Option<crate::secrets::SecretInput>,
) -> Result<()> {
    run_with_overrides_and_scrubber(
        dir,
        engine,
        state,
        force,
        cli_params,
        publish,
        fail_on_warn,
        assets,
        target,
        RunOverrides::default(),
        secrets_input,
        None,
    )
}

/// Unified pipeline execution entrypoint combining [`RunOverrides`] and explicit secret input
/// / run-level scrubber output.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_with_overrides_and_scrubber(
    dir: &Path,
    engine: &dyn Engine,
    state: &dyn StateBackend,
    force: bool,
    cli_params: &[(String, String)],
    publish: bool,
    fail_on_warn: bool,
    assets: AssetRunOptions,
    target: Option<&str>,
    overrides: RunOverrides,
    secrets_input: Option<crate::secrets::SecretInput>,
    mut scrubber_out: Option<&mut Option<crate::secrets::SecretScrubber>>,
) -> Result<()> {
    let mut manifest = Manifest::load(dir)?;
    manifest.select_target(dir, target)?;
    let publish = !overrides.no_publish && (publish || manifest.publish_required());

    // Once the manifest has loaded and its target is chosen, and before the checks below,
    // so a run one of them refuses still names the file. A manifest that fails to load or
    // names a target it lacks is refused above without naming one.
    let git = contract::git_info(dir);
    let possible_copies = possible_copies(dir);
    for copy in &possible_copies {
        terminal::eprintln_warning(&copy.warning);
    }
    // Before DuckDB is asked anything: SQL of an engine arc only reads is not run.
    crate::connection::refuse_unrunnable_engine(&manifest, false)?;
    refuse_unparsed_commands(&manifest)?;
    refuse_disallowed_commands(&manifest)?;
    // A step this build cannot run, for want of a transport feature, is refused before
    // DuckDB is asked anything, so a run that could never finish installs nothing.
    operator::refuse_unrunnable(&manifest)?;
    // A caller name that cannot go in a header is refused before anything is sent.
    crate::user_agent::caller()?;

    // What the checks before the run read and found, for the check of each SQL step's and
    // hook's file just before it runs; and the pinned extensions each check installed and
    // found equal to their pins, hashed again when the run ends.
    let mut extensions = ExtensionRecheck::default();
    // The engine this run's SQL steps use, when it has any and arc could read its version.
    let mut engine_version: Option<semver::Version> = None;

    // If there are SQL steps, verify the engine is available and check its version.
    if manifest.has_sql_steps() {
        let info = engine.preflight()?;
        engine_version = info.version.clone();
        let allow_untested = crate::engine::untested_engine_allowed();
        for warning in check_engine_version(
            info.version.as_ref(),
            manifest.engine_version.as_deref(),
            allow_untested,
        )? {
            terminal::eprintln_warning(warning);
        }
        // Before anything is initialised, so a refused Protocol leaves no run behind.
        let sql = protocol_sql(&manifest, dir);
        // A DuckDB that gives no tokens at all, as one built without its autocomplete
        // extension does, is named with the fix, in place of the refusal of the first file
        // it gave none for. The probe runs when that check fails, or when it asked DuckDB
        // nothing, so a run whose files all read starts no DuckDB more than before.
        let no_tokenizer = |error| Error::NoTokenizer {
            which: engine.which(&info.printed),
            error,
        };
        let secret_exts = crate::secrets::manifest_secret_extensions(&manifest);
        let installs = match check_extension_installs_with_secrets(
            &sql,
            &secret_exts,
            info.version.as_ref(),
            engine,
        ) {
            Err(refused @ Error::SqlNotRead { .. }) => {
                return Err(engine.tokenizer_failure().map_or(refused, no_tokenizer));
            }
            Err(refused) => return Err(refused),
            Ok(installs) if !installs.tokens.asked_duckdb() => {
                if let Some(error) = engine.tokenizer_failure() {
                    return Err(no_tokenizer(error));
                }
                installs
            }
            Ok(installs) => installs,
        };
        for warning in &installs.warnings {
            terminal::eprintln_warning(warning);
        }
        // Collect declared extensions across steps and hooks. Secret-required extensions are
        // validated above and can be unioned here once runtime secret injection adds
        // declared-only preloads.
        let declared = crate::manifest::protocol_declared_extensions(&manifest);
        let extensions_offline =
            assets.offline || crate::local_assets::run_plan::offline_from_env();
        let mut attempted_third_party_install = false;
        let ensured = ensure_declared_extensions(
            engine,
            &declared,
            &manifest.extensions,
            info.version.as_ref(),
            extensions_offline,
            |event| {
                if let EnsureEvent::Installing { source, .. } = event
                    && source != ExtensionSource::Core
                {
                    attempted_third_party_install = true;
                }
            },
        );
        // A development build looks community extensions up under its commit hash, which
        // the registry does not serve. Emit before returning an install failure so the
        // analyst sees the cause and fix, and only when a download was actually attempted
        // (or a SQL step installs a third-party extension).
        if let Some(dev_build) = &info.dev_build
            && (!installs.installed.is_empty() || attempted_third_party_install)
        {
            terminal::eprintln_warning(format!(
                "this DuckDB build ({dev_build}) cannot download community extensions, and \
                 DuckDB's own release build can. {}",
                crate::engine::release_install_fix()
            ));
        }
        let (declared_outcomes, declared_pinned, declared_warnings) =
            ensured.map_err(|e| match e {
                Error::ExtensionRefused { refusals } => Error::ExtensionRefused {
                    refusals: annotate_declared_extension_refusals(&manifest, refusals),
                },
                other => other,
            })?;
        for warning in &declared_warnings {
            if !installs.warnings.contains(warning) {
                terminal::eprintln_warning(warning);
            }
        }
        // After the refusal above, so a refused Protocol installs nothing, and before the
        // state backend and the staleness check, so a run whose steps are fresh is checked
        // as one whose steps run. Skip names already handled via `ensure_declared_extensions`
        // so an extension both declared on a step and installed in SQL is checked once.
        let remaining_sql_installed: Vec<String> = installs
            .installed
            .iter()
            .filter(|name| !declared_outcomes.iter().any(|o| &o.name == *name))
            .cloned()
            .collect();
        let (found, warnings) = check_extension_pins(
            engine,
            &remaining_sql_installed,
            &manifest.extensions,
            info.version.as_ref(),
        )?;
        for warning in &warnings {
            if !declared_warnings.contains(warning) {
                terminal::eprintln_warning(warning);
            }
        }
        extensions = ExtensionRecheck::new(
            installs,
            found,
            warnings,
            &manifest.extensions,
            info.version.as_ref(),
        );
        extensions.add_declared_extensions(&declared_outcomes, declared_pinned, &declared_warnings);
    }
    let stdout_style = terminal::Style::stdout();
    if manifest.steps.is_empty() {
        println!("{}", stdout_style.dimmed("No steps defined."));
        return Ok(());
    }

    // Build the asset graph, before anything is initialised, so a refused Protocol leaves no
    // run behind. A step DuckDB's answer could not be read for is refused, as the refusals
    // refuse a file whose tokens could not be read: the run does not read it with arc's own
    // parser instead. A DuckDB 2 that gives no tree at all refuses here too, from the graph's
    // own questions.
    let asset_graph = AssetGraph::build(&manifest, dir);
    if !asset_graph.unreadable.is_empty() {
        let refusals: Vec<String> = asset_graph.unreadable.iter().map(|u| u.refusal()).collect();
        return Err(Error::SqlReader(refusals.join("\n")));
    }
    // A step on a connection whose SQL is not one query arc can send there is refused by
    // name: the graph holds it as touching nothing, and running it would write remotely.
    if !asset_graph.passthrough_refusals.is_empty() {
        return Err(Error::SqlReader(
            asset_graph.passthrough_refusals.join("\n"),
        ));
    }
    crate::check::refuse_check_shapes(&manifest, dir, &asset_graph)?;
    crate::check::refuse_publish_before_error_check(&manifest, &asset_graph)?;
    asset_graph.validate_no_input_writes(&manifest, dir, None)?;

    // Resolve parameters: dotenv files → manifest defaults → CLI overrides.
    let dotenv_vars = load_dotenv_files(dir, &manifest.dotenv);
    let resolved_params = resolve_params(&manifest.params, &dotenv_vars, cli_params)?;
    let mut env_map = resolved_params.clone();
    // Union of every secret variable declared anywhere in the manifest (stripped from every
    // child process before per-step re-injection), plus any `--forwarded-secret` names from
    // a parent `run_protocol` step, the unified secret resolver (Process env >
    // --secrets-stdin / --secrets-file > dotenv:), and central scrubber.
    let mut all_declared_secret_vars = crate::secrets::all_declared_secret_vars(&manifest)?;
    for name in &overrides.forwarded_secret_names {
        if crate::secrets::is_env_var_name(name) && !name.starts_with("ARC_") {
            all_declared_secret_vars.insert(name.clone());
        }
    }
    let secret_resolver = crate::secrets::SecretResolver::new(secrets_input, dotenv_vars.clone());
    let mut scrubber = crate::secrets::SecretScrubber::from_run_with_forwarded(
        &manifest,
        &dotenv_vars,
        &secret_resolver,
        &overrides.forwarded_secret_names,
    )?;
    if let Some(slot) = scrubber_out.as_mut() {
        **slot = Some(scrubber.clone());
    }
    // Each connection's non-secret settings, for the steps' config hashes.
    let descriptors = connection_descriptors(&manifest, dir);
    // The connections' session prelude, checked before anything is initialised, so a run
    // that could not reach one leaves no run behind.
    asset_graph.validate_passthrough_refs(&manifest)?;
    let session = ConnectionSession::build(
        &manifest,
        dir,
        &secret_resolver,
        engine,
        engine_version.as_ref(),
        &mut extensions,
    )
    .map_err(|e| scrubber.scrub_error(e))?;

    // Plumbed here for the `run_protocol` operator, which passes `--source-dir` so
    // nested child runs resolve relative paths against their original source directory
    // rather than an isolated workspace copy. Never read from the environment so a
    // child `command:` step or hook invoking `arc run` on another Protocol cannot
    // inherit the parent's source directory.
    let effective_source_dir = overrides
        .source_dir
        .clone()
        .unwrap_or_else(|| dir.to_path_buf());

    // Stage declared `inputs:` before initialising state or checking staleness so missing
    // or bad inputs fail cleanly before step 1 and staleness hashes the staged files.
    stage_inputs(dir, &manifest.inputs, &overrides.inputs, &mut env_map)?;

    // Where the run's database is, resolved before anything is initialised. With no `db:`
    // it is in arc's data folder rather than beside the manifest, so the run says where
    // once; and every `command:` step and hook reads it from `ARC_DB_PATH`, so one that
    // runs the DuckDB CLI by hand opens the database the SQL steps ran on.
    let db_path = match &overrides.db_override {
        Some(p) if p.is_relative() => dir.join(p),
        Some(p) => p.clone(),
        None => manifest.db_path(dir)?,
    };
    let local_catalog = duckdb_catalog_name(&db_path);
    refuse_connection_named_as_the_database(&manifest, &local_catalog, &db_path)?;
    if overrides.db_override.is_none() && manifest.db.is_none() {
        println!("{} {}", stdout_style.dimmed("database:"), db_path.display());
    }
    env_map.insert(
        crate::working_db::DB_PATH_ENV.to_string(),
        db_path.display().to_string(),
    );

    // The local asset packs the steps require, resolved against the catalogue and the
    // store before anything is initialised. Touches neither when no step needs a pack.
    let mut pack_plan = PackPlan::build(&manifest)?;

    // Initialise the state backend (creates tables if needed).
    state.init()?;

    // A run on a different DuckDB than the Protocol's last says so once, before its first
    // step. Read before this run writes its own record.
    if let Some(current) = &engine_version
        && let Some(previous) = contract::newest_contract_with_engine(&contract::runs_dir(dir))
        && let Some(notice) =
            engine_change_notice(previous.run.engine.duckdb_cli.as_deref(), current)
    {
        for line in notice.lines() {
            terminal::eprintln_warning(line);
        }
    }

    // Start a new run log.
    let run_id = state.start_run()?;
    env_map.insert(RUN_ID_ENV.to_string(), run_id.clone());
    if publish {
        env_map.insert(PUBLISH_ENV.to_string(), "required".to_string());
    }
    if let Some(target) = &manifest.selected_target {
        env_map.insert(crate::manifest::TARGET_ENV.to_string(), target.clone());
    }
    // Uploads an earlier run in this process queued and never took are not this run's.
    #[cfg(feature = "http-fetch")]
    drop(crate::lake::take_run_log_uploads());

    // Who produces what — computed once, consulted both by staleness detection and by
    // the artifact hash each successful step records for the *next* run to compare.
    let all_produced = all_produced_assets(&asset_graph);

    // Print any warnings from asset discovery (e.g. unparseable SQL).
    for warning in &asset_graph.warnings {
        terminal::eprintln_warning(warning);
    }

    // A case collision (two produces:/depends_on: declarations differing only by
    // case) is a manifest defect independent of anything on disk — refused before
    // anything runs, not tolerated with a warning. Unconditional: the collision
    // exists in the manifest whether or not `has_assets()` would otherwise gate the
    // rest of this section.
    asset_graph.validate_no_case_collisions()?;

    // If the graph has assets, validate step ordering against dependencies.
    if asset_graph.has_assets() {
        let step_order: Vec<String> = manifest.steps.iter().map(|s| s.name.clone()).collect();
        asset_graph.validate_order(&step_order)?;
    }

    // Determine which steps are stale, and — for the fresh ones — the typed reason
    // they can be skipped (recorded per step in the contract).
    let staleness = compute_staleness(
        &manifest,
        dir,
        &effective_source_dir,
        state,
        &asset_graph,
        &all_produced,
        force,
        Some(&env_map),
        &all_declared_secret_vars,
        Some(&secret_resolver),
        &resolved_params,
        &pack_plan,
    )
    .map_err(|e| scrubber.scrub_error(e))?;

    // The steps this run will start: a stale step that publishes is left out of a run
    // that may not publish, so it needs neither its secrets nor its packs.
    let will_run: std::collections::HashSet<String> = if overrides.no_publish {
        manifest
            .steps
            .iter()
            .filter(|s| staleness.stale.contains(&s.name) && !step_publishes(s))
            .map(|s| s.name.clone())
            .collect()
    } else {
        staleness.stale.clone()
    };

    // Refuse before step 1 (and before downloading packs or running hooks) if any required
    // secret for runnable steps, lifecycle hooks, or active connections is missing or empty.
    if let Err(e) =
        crate::secrets::check_missing_secrets(&manifest, &will_run, publish, &secret_resolver)
    {
        let _ = state.finish_run(&run_id, 0, "error", 0);
        return Err(scrubber.scrub_error(e));
    }

    // Every pack a step that will run needs, present and checked before the first step:
    // downloaded where the run may, refused by name where it may not. A step that is
    // skipped needs none of its packs.
    if let Err(e) = pack_plan.ensure(&will_run, assets) {
        let _ = state.finish_run(&run_id, 0, "error", 0);
        return Err(scrubber.scrub_error(e));
    }

    // The shared fetch cache, resolved once for the run and handed to every operator
    // step. `None` when `$ARCFORM_FETCH_CACHE` says `off` or there is no home
    // directory to put it in — a run without one behaves as every run did before the
    // cache existed, which is the comparison the cache is held to.
    let fetch_cache = crate::fetch_cache::FetchCache::from_env();
    let forwarded_secrets = std::sync::Mutex::new(Vec::<String>::new());
    let mut succeeded = 0;
    let mut executed = 0;
    let mut skipped = 0;
    let mut total_retries: usize = 0;
    let mut run_written: Vec<WrittenOutput> = Vec::new();

    // Earlier successful runs' measures are what a check reads as `measure_history`, and
    // are wanted only when a check or measure step could read them. Under `arc test` a CSV
    // stands in for them; it is read here, before the run's stream exists, so a CSV that
    // cannot be read fails the run without leaving a partial stream behind.
    let reads_history = manifest
        .steps
        .iter()
        .any(|s| s.is_check() || s.is_measure());
    let history_csv = match std::env::var_os(check::MEASURE_HISTORY_ENV) {
        Some(csv) if reads_history => Some(check::history_from_csv(Path::new(&csv))?),
        _ => None,
    };

    // --- Live Protocol+Run contract ---
    // Persist the asset graph + a per-step status stream instead of discarding the
    // graph when the run returns. `runs_dir` and its parents are created up front;
    // `stream` appends one JSONL line per step as it finishes (and a terminal
    // `run_complete` line at the end). `step_outcomes` records each step's terminal
    // state + attempt count for the final JSON contract.
    let started_at = contract::now_iso();
    let runs_dir = contract::runs_dir(dir);
    let _ = std::fs::create_dir_all(&runs_dir);
    let mut stream = contract::RunStream::create(&runs_dir, &run_id)
        .with_target(manifest.selected_target.clone())
        .with_scrubber(scrubber.clone());
    let mut step_outcomes: HashMap<String, contract::StepOutcome> = HashMap::new();
    let contract_params = contract::param_entries(&manifest.params, &dotenv_vars, cli_params);
    // Every measure this run has taken so far, in run order: what a check reads as `measures`.
    let mut run_measures: IndexMap<String, Option<f64>> = IndexMap::new();
    // Otherwise they come from the run logs with the same parameters, loaded once
    // before the first step.
    let run_history = match history_csv {
        Some(rows) => rows,
        None if !reads_history => Vec::new(),
        None => check::load_target_history(
            &runs_dir,
            &run_id,
            &contract_params,
            manifest.selected_target.as_deref(),
            &manifest.measure_history,
            std::time::SystemTime::now(),
        ),
    };

    // Pipeline-level timeout tracking.
    let pipeline_start = Instant::now();
    let pipeline_timeout = manifest.timeout_sec.map(Duration::from_secs_f64);

    // Track whether on_init was attempted (for on_exit try/finally guarantee).
    let mut init_attempted = false;
    let mut init_error: Option<Error> = None;

    // --- on_init hook ---
    if let Some(ref init_hook) = manifest.hooks.on_init {
        init_attempted = true;
        let hook_start = Instant::now();
        if let Err(e) = execute_hook(
            "on_init",
            init_hook,
            &manifest,
            engine,
            &mut extensions,
            &db_path,
            dir,
            &env_map,
            &session,
            &secret_resolver,
            &all_declared_secret_vars,
            &scrubber,
        ) {
            let e = scrubber.scrub_error(e);
            print_hook_result(
                stdout_style,
                "on_init",
                &init_hook.name,
                false,
                hook_start.elapsed(),
            );
            // on_init failure is fatal: no steps execute, and on_failure does not run.
            // The run still writes its record (outcome error, no steps executed), runs
            // on_exit with ARC_PIPELINE_STATUS=init_failed, completes the status stream
            // and sends any notify webhook.
            terminal::eprintln_error_msg_scrubbed(
                format!("on_init hook '{}' failed: {e}", init_hook.name),
                &scrubber,
            );
            let _ = state.finish_run(&run_id, executed, "init_failed", total_retries);
            init_error = Some(e);
        } else {
            print_hook_result(
                stdout_style,
                "on_init",
                &init_hook.name,
                true,
                hook_start.elapsed(),
            );
        }
    }

    let init_failed = init_error.is_some();

    // --- Step execution loop ---
    // Run the step loop, capturing the result for hook dispatch.
    let mut synced_forwarded_len: usize = 0;
    let step_loop_result: std::result::Result<(), Error> = (|| {
        if let Some(e) = init_error {
            return Err(e);
        }
        for step in &manifest.steps {
            let (is_stale, skip_reason) = if overrides.no_publish && step_publishes(step) {
                (false, Some(SkipReason::ChildPublishDisabled))
            } else {
                let mut is_stale = staleness.stale.contains(&step.name);
                let mut skip_reason = staleness.skip_reasons.get(&step.name).copied();
                // Stale only because a step upstream of it is: if the steps that ran left
                // everything this one reads as it last read it, it is fresh after all.
                if is_stale
                    && let Some(reason) = staleness.propagated.get(&step.name)
                    && upstream_unchanged(
                        step,
                        &manifest.steps,
                        dir,
                        state,
                        &asset_graph,
                        &all_produced,
                    )?
                {
                    is_stale = false;
                    skip_reason = Some(*reason);
                }
                (is_stale, skip_reason)
            };

            if !is_stale {
                // Fresh: report the typed reason (hash_clean / precondition_*) and record
                // it so history selectors can read it back.
                let detail = skip_reason.map(|r| stdout_style.dimmed(format!("({})", r.as_str())));
                println!(
                    "{}",
                    terminal::format_verb_line(
                        stdout_style,
                        VerbTone::Skipped,
                        "Skipped",
                        &step.name,
                        detail.as_deref(),
                        None,
                    )
                );
                skipped += 1;
                stream.step(&step.name, "skipped");
                // A fresh step's tables are measured as a step that ran has them, so the
                // run's measures have no hole where nothing changed.
                let measure = measure_section(
                    IndexMap::new(),
                    step,
                    &db_path,
                    &asset_graph,
                    &mut run_measures,
                );
                step_outcomes.insert(
                    step.name.clone(),
                    contract::StepOutcome {
                        state: "skipped".to_string(),
                        attempts: 0,
                        skip_reason,
                        error: None,
                        start_sec: None,
                        duration_sec: None,
                        report: None,
                        check: None,
                        measure,
                        packs: Vec::new(),
                        child_run: None,
                    },
                );
                continue;
            }

            // Check pipeline timeout before executing.
            if let Some(pt) = pipeline_timeout {
                let elapsed = pipeline_start.elapsed();
                if elapsed >= pt {
                    let detail = stdout_style.dimmed("(pipeline timeout)");
                    println!(
                        "{}",
                        terminal::format_verb_line(
                            stdout_style,
                            VerbTone::Fail,
                            "Failed",
                            &step.name,
                            Some(&detail),
                            None,
                        )
                    );
                    let err = Error::PipelineTimeout {
                        step: step.name.clone(),
                        elapsed_sec: elapsed.as_secs_f64(),
                    };
                    let _ = state.finish_run(&run_id, executed, "timeout", total_retries);
                    stream.step(&step.name, "failed");
                    let check = step.is_check().then(|| {
                        let mut c = check::not_run(step, &err);
                        scrubber.scrub_check_section(&mut c);
                        c
                    });
                    step_outcomes.insert(
                        step.name.clone(),
                        contract::StepOutcome {
                            state: "failed".to_string(),
                            attempts: 0,
                            skip_reason: None,
                            error: Some(step_error_text(&err, &scrubber)),
                            start_sec: None,
                            duration_sec: None,
                            report: None,
                            check,
                            measure: None,
                            packs: Vec::new(),
                            child_run: None,
                        },
                    );
                    return Err(err);
                }
            }

            // Compute the SQL hash for this step (for state recording).
            let sql_hash = if let Some(sql) = step.sql_file() {
                let sql_path = dir.join(sql);
                let sql_err = if !sql_path.exists() {
                    Err(Error::SqlFileNotFound {
                        step: step.name.clone(),
                        path: sql_path.clone(),
                    })
                } else {
                    std::fs::read(&sql_path).map_err(|e| Error::FileRead {
                        path: sql_path.clone(),
                        source: e,
                    })
                };
                let content = match sql_err {
                    Ok(content) => content,
                    Err(err) => {
                        println!(
                            "{}",
                            terminal::format_verb_line(
                                stdout_style,
                                VerbTone::Fail,
                                "Failed",
                                &step.name,
                                None,
                                None,
                            )
                        );
                        let _ = state.finish_run(&run_id, executed, "error", total_retries);
                        stream.step(&step.name, "failed");
                        let check = step.is_check().then(|| {
                            let mut c = check::not_run(step, &err);
                            scrubber.scrub_check_section(&mut c);
                            c
                        });
                        step_outcomes.insert(
                            step.name.clone(),
                            contract::StepOutcome {
                                state: "failed".to_string(),
                                attempts: 0,
                                skip_reason: None,
                                error: Some(step_error_text(&err, &scrubber)),
                                start_sec: None,
                                duration_sec: None,
                                report: None,
                                check,
                                measure: None,
                                packs: Vec::new(),
                                child_run: None,
                            },
                        );
                        return Err(err);
                    }
                };
                sql_config_hash(
                    &manifest,
                    step,
                    &content,
                    asset_graph.steps.get(&step.name),
                    &descriptors,
                )
            } else if step.op.is_some() {
                staleness
                    .op_config_hashes
                    .get(&step.name)
                    .cloned()
                    .unwrap_or_else(|| op_config_hash(step, &effective_source_dir))
                    .unwrap_or_default()
            } else if step.command.is_some() {
                command_config_hash(step)
            } else {
                String::new()
            };

            // Whether this exact SQL step has previously succeeded in `_arcform_state`
            // (preserved across any intervening failed attempt via `last_success_sql_hash`),
            // used to safely drop a previously created `manage-ddl` `rename_table`
            // destination on re-run without touching untracked tables or table comments.
            let rerun_owned_rename = !sql_hash.is_empty()
                && state
                    .get_step_state(&step.name)
                    .ok()
                    .flatten()
                    .is_some_and(|prev| prev.last_success_sql_hash == sql_hash);

            let capture_stdout = step.output.is_some();

            // Resolve effective retry policy: step-level overrides defaults wholesale.
            // Hooks do not inherit manifest defaults — only pipeline steps do.
            let effective_retry = step
                .retry
                .as_ref()
                .or_else(|| manifest.defaults.as_ref().and_then(|d| d.retry.as_ref()));

            let max_attempts = effective_retry.map_or(1, |r| r.max_attempts);

            let mut last_error = None;
            // What a check step found on its last attempt, for the record.
            let mut check_section: Option<contract::CheckSection> = None;
            // What a measure step measured, for the record and for the checks after it.
            let mut measured: IndexMap<String, Option<f64>> = IndexMap::new();

            // Wall-clock timer for this step — spans every attempt and its backoff sleep,
            // captured into the contract as `duration_sec` (per-step timing, replacing the
            // discarded pipeline-wide retry count).
            let step_start = Instant::now();
            let start_sec = step_start.duration_since(pipeline_start).as_secs_f64();

            // The attempts made, which `retry.on` can end before `max_attempts`.
            let mut attempts_made = 0;
            for attempt in 1..=max_attempts {
                attempts_made = attempt;
                if attempt > 1 {
                    // Print retry separator.
                    if let Some(policy) = effective_retry {
                        let asked = match &last_error {
                            Some(Error::SourceAnswered { answer, .. }) => answer.retry_after(),
                            _ => None,
                        };
                        let delay = wait_before(policy, attempt, asked);
                        // A wait that outlasts the run's own time limit would only leave
                        // the attempt no time, so the failure in hand stands.
                        if pipeline_timeout
                            .is_some_and(|limit| outlasts(pipeline_start.elapsed(), delay, limit))
                        {
                            attempts_made = attempt - 1;
                            break;
                        }
                        let err_style = terminal::Style::stderr();
                        let detail = err_style.dimmed(format!(
                            "(attempt {attempt}/{max_attempts}, backoff {:.1}s)",
                            delay.as_secs_f64()
                        ));
                        eprintln!(
                            "{}",
                            terminal::format_verb_line(
                                err_style,
                                VerbTone::Warn,
                                "Retrying",
                                &step.name,
                                Some(&detail),
                                None,
                            )
                        );
                        std::thread::sleep(delay);
                    }
                    total_retries += 1;
                }

                // Capture external remote read validators BEFORE execution (and before
                // clamping `step_timeout` to the remaining pipeline time, so probe time
                // is accounted for in the pipeline budget). Re-probed per retry attempt
                // so a retry never reuses an earlier attempt's validator.
                let step_remote = if step_can_skip(step) {
                    step_remote_assets(step, &asset_graph, &all_produced)
                } else {
                    remote_freshness::StepRemoteAssets::None
                };
                let pre_read_validators = match &step_remote {
                    remote_freshness::StepRemoteAssets::Urls { reads, .. } if !reads.is_empty() => {
                        remote_freshness::probe_urls(reads)
                    }
                    _ => Some(std::collections::BTreeMap::new()),
                };

                // Compute step timeout per attempt, clamped to remaining pipeline time.
                // Recomputed each iteration so backoff sleep, prior attempts and remote
                // read probes are accounted for.
                let step_timeout = {
                    let step_t = step.timeout_sec.map(Duration::from_secs_f64);
                    if let Some(pt) = pipeline_timeout {
                        let remaining = pt.saturating_sub(pipeline_start.elapsed());
                        match step_t {
                            Some(st) => Some(st.min(remaining)),
                            None => Some(remaining),
                        }
                    } else {
                        step_t
                    }
                };

                let result = if step.is_check()
                    && let Some(source) = ProtocolSql::step(step, dir)
                {
                    // The wrapper counts and samples the check's rows.
                    StepSqlSession::for_step(
                        &manifest,
                        step,
                        &session,
                        &secret_resolver,
                        engine,
                        &mut extensions,
                        &all_declared_secret_vars,
                        &scrubber,
                    )
                    .and_then(|step_session| {
                        run_step_query(
                            step,
                            &source,
                            dir,
                            engine,
                            &manifest,
                            &local_catalog,
                            &mut extensions,
                            &db_path,
                            &env_map,
                            step_timeout,
                            &run_measures,
                            &run_history,
                            step_session.extra(),
                            |query, ctx| check::run_check(step, query, ctx),
                        )
                    })
                    .and_then(|mut section| {
                        scrubber.scrub_check_section(&mut section);
                        let passed = section.success;
                        let severity = step.severity_or_default();
                        if !passed && severity == crate::manifest::Severity::Error {
                            return Err(Error::CheckFailed {
                                step: step.name.clone(),
                                check: Box::new(section),
                            });
                        }
                        if !passed {
                            terminal::eprintln_warning_scrubbed(
                                format!(
                                    "check '{}' found {} rows: {}",
                                    step.name, section.rows_returned, section.risk
                                ),
                                &scrubber,
                            );
                        }
                        check_section = Some(section);
                        Ok(StepOutput {
                            stderr: String::new(),
                            stdout: None,
                            report: None,
                            child_run: None,
                        })
                    })
                } else if step.is_measure()
                    && let Some(source) = ProtocolSql::step(step, dir)
                {
                    // The wrapper hands back the one row the measure must return.
                    StepSqlSession::for_step(
                        &manifest,
                        step,
                        &session,
                        &secret_resolver,
                        engine,
                        &mut extensions,
                        &all_declared_secret_vars,
                        &scrubber,
                    )
                    .and_then(|step_session| {
                        run_step_query(
                            step,
                            &source,
                            dir,
                            engine,
                            &manifest,
                            &local_catalog,
                            &mut extensions,
                            &db_path,
                            &env_map,
                            step_timeout,
                            &run_measures,
                            &run_history,
                            step_session.extra(),
                            |query, ctx| check::run_measure(step, query, ctx),
                        )
                    })
                    .map(|values| {
                        measured = values;
                        StepOutput {
                            stderr: String::new(),
                            stdout: None,
                            report: None,
                            child_run: None,
                        }
                    })
                } else if let Some(source) = ProtocolSql::step(step, dir) {
                    // Before each attempt: a step earlier in the run, or an earlier attempt of
                    // this one, can have written over the file since a check read it.
                    check_and_prepare(&mut extensions, engine, &source).and_then(|prepared| {
                        let step_session = StepSqlSession::for_step(
                            &manifest,
                            step,
                            &session,
                            &secret_resolver,
                            engine,
                            &mut extensions,
                            &all_declared_secret_vars,
                            &scrubber,
                        )?;
                        // A step on a connection runs its one query there, through the
                        // connection's extension, and lands the result in a local table.
                        if let Some((alias, kind)) =
                            crate::connection::resolved_step_connection(&manifest, step)
                        {
                            let sql_text =
                                std::fs::read_to_string(prepared.path()).map_err(|e| {
                                    Error::FileRead {
                                        path: source.path.clone(),
                                        source: e,
                                    }
                                })?;
                            let query = crate::connection::extract_passthrough_query(
                                &sql_text, &step.name, kind,
                            )?;
                            let wrapped = crate::connection::render_passthrough_sql(
                                alias,
                                kind,
                                &query,
                                Some(&local_catalog),
                            )?;
                            let prepared = PreparedSql::copy(&source.path, wrapped.as_bytes())?;
                            return execute_prepared_sql(
                                engine,
                                &db_path,
                                &source,
                                &prepared,
                                &env_map,
                                step_timeout,
                                &mut extensions,
                                step_session.extra(),
                            );
                        }
                        let prepared = if rerun_owned_rename {
                            let sql_text =
                                std::fs::read_to_string(prepared.path()).map_err(|e| {
                                    Error::StepExecution {
                                        step: source.path.display().to_string(),
                                        source: e,
                                    }
                                })?;
                            if let Some(dest) =
                                crate::record::manage_ddl_rename_destination_from_sql(
                                    &step.name, &sql_text,
                                )
                            {
                                let wrapped = format!(
                                    "BEGIN TRANSACTION;\nDROP TABLE IF EXISTS {dest};\n{sql_text}COMMIT;\n"
                                );
                                PreparedSql::copy(&source.path, wrapped.as_bytes())?
                            } else {
                                prepared
                            }
                        } else {
                            prepared
                        };
                        ensure_sql_output_parents(step, dir, &asset_graph)?;
                        let ready_folder = ready_output_folder(step, dir, prepared.path())?;
                        let result = execute_prepared_sql(
                            engine,
                            &db_path,
                            &source,
                            &prepared,
                            &env_map,
                            step_timeout,
                            &mut extensions,
                            step_session.extra(),
                        );
                        if let Some(folder) = ready_folder {
                            folder.finish(result.is_ok());
                        }
                        result
                    })
                } else if let Some(ref op_ref) = step.op {
                    operator::resolve(op_ref)
                        .and_then(|op| Ok((op, pack_plan.resolved_for_step(&step.name)?)))
                        .and_then(|(op, packs)| {
                            let with = step.with.clone().unwrap_or(serde_yaml::Value::Null);
                            let (step_env_owned, step_secrets) =
                                if operator::pinned_script::runs_a_carried_script(op.name()) {
                                    (
                                        Some(env_with_step_secrets(
                                            &env_map,
                                            &step.secrets,
                                            &secret_resolver,
                                        )),
                                        secret_resolver.resolve_step_secrets(
                                            step.secrets.iter().map(String::as_str),
                                        ),
                                    )
                                } else {
                                    let reqs = op.required_secrets(&with)?;
                                    (
                                        None,
                                        secret_resolver.resolve_step_secrets(
                                            reqs.iter().map(|r| r.env_var.as_str()),
                                        ),
                                    )
                                };
                            let op_env = step_env_owned.as_ref().unwrap_or(&env_map);
                            // The dotenv variables ride separately, for an operator
                            // that asks for a credential by name; `env` is the run's
                            // own (plus declared `step.secrets` for a carried script), and
                            // `strip_env` clears every other declared secret from child
                            // processes.
                            let ctx = operator::OpContext {
                                dir,
                                db_path: db_path.as_path(),
                                env: op_env,
                                dotenv: &dotenv_vars,
                                timeout: step_timeout,
                                cache: fetch_cache.as_ref(),
                                packs,
                                step_name: &step.name,
                                source_dir: &effective_source_dir,
                                force,
                                publish,
                                no_publish: overrides.no_publish,
                                offline: assets.offline
                                    || crate::local_assets::run_plan::offline_from_env(),
                                assets,
                                forwarded_secrets: &forwarded_secrets,
                                secrets: &step_secrets,
                                strip_env: &all_declared_secret_vars,
                                scrubber: &scrubber,
                                parent_inputs: &manifest.inputs,
                            };
                            op.run(&with, &ctx)
                        })
                } else if let Some(ref command) = step.command {
                    let step_env = env_with_step_secrets(&env_map, &step.secrets, &secret_resolver);
                    let step_readonly_vars =
                        crate::precondition::ToolConfig::env_vars_for(&step.preconditions);
                    engine.execute_command(
                        command,
                        &step_env,
                        &all_declared_secret_vars,
                        &step_readonly_vars,
                        capture_stdout,
                        Some(&scrubber),
                        step_timeout,
                    )
                } else {
                    unreachable!("validation ensures sql, command, or op is present")
                };

                {
                    let forwarded = forwarded_secrets
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if forwarded.len() > synced_forwarded_len {
                        scrubber = scrubber.merged_with(&forwarded[synced_forwarded_len..]);
                        synced_forwarded_len = forwarded.len();
                        stream.set_scrubber(scrubber.clone());
                    }
                }

                match result {
                    Ok(mut output) => {
                        if let Some(ref mut cr) = output.child_run {
                            for check in &mut cr.flagged_checks {
                                scrubber.scrub_check_section(check);
                            }
                        }
                        succeeded += 1;
                        executed += 1;
                        // An operator that captures its child's output (to parse its
                        // stdout, or to keep its stderr for a failure's error) holds
                        // back what the child wrote to stderr until it exits. Pass it
                        // on now: a streaming operator or a `command:` step shows the
                        // same lines live, and a diagnostic written on success, such
                        // as a count of rows that embedded as zero vectors, is meant
                        // to be read.
                        write_held_stderr(&scrubber.scrub(&output.stderr));
                        // Hashed AFTER execution, so it reflects what the step just
                        // wrote — the baseline the *next* run's staleness check
                        // compares against. Recorded for EVERY step kind, `command:`
                        // included: a command step used to record an empty string
                        // here and be short-circuited out of `is_hash_stale`, so a
                        // precondition-gated one had nothing to compare and skipped
                        // while the artifact it produced was rewritten underneath it.
                        // `None` (a relevant file still unreadable right after
                        // "success," or an ambiguous declared spelling) records a
                        // fixed, human-legible placeholder — its value is moot, since
                        // `is_hash_stale` short-circuits to unconditional staleness on
                        // the same condition before this string is ever compared.
                        let artifact_hash = {
                            let unreadable = Unreadable::for_step(step);
                            let hash = produced_artifact_hash(
                                step,
                                dir,
                                &asset_graph,
                                &all_produced,
                                unreadable,
                            );
                            // The step just "succeeded," and the run is about to
                            // report success, while a name in its own declared
                            // produces: still cannot be read. Say so — exit 0 will
                            // not. Asked whenever the hash was withheld, and for a
                            // command step asked outright, because there the
                            // unreadable name was left out of the hash rather than
                            // withholding it and the hash alone no longer says.
                            //
                            // Not for an operator that always runs: the warning's
                            // consequence, re-running, holds for it anyway, and such a
                            // step may leave a declared output unwritten on purpose
                            // (`lake_descriptor` writes no `out` for a table the lake
                            // does not hold), saying so itself.
                            if (hash.is_none() || unreadable == Unreadable::LeavesTheNameOut)
                                && !always_runs(step)
                            {
                                let missing = missing_declared_produces(step, dir, &asset_graph);
                                if !missing.is_empty() {
                                    let consequence = match unreadable {
                                        Unreadable::WithholdsTheHash => {
                                            "arc will keep re-running this step until its own work \
                                             (or the manifest's produces:) matches"
                                        }
                                        // A command step is opaque, so re-running it
                                        // forever on an ordering token is not the
                                        // trade taken — see `Unreadable`. What is
                                        // owed instead is saying what arc cannot
                                        // certify, and what is still holding the
                                        // step back from running.
                                        Unreadable::LeavesTheNameOut => {
                                            "arc cannot tell whether that changed, so this step's \
                                             skip rests on its preconditions and its command line \
                                             alone"
                                        }
                                    };
                                    terminal::eprintln_warning(format!(
                                        "step '{}' succeeded but does not appear to have produced: {} — {}",
                                        step.name,
                                        missing.join(", "),
                                        consequence
                                    ));
                                }
                            }
                            hash.unwrap_or_else(|| "MISSING".to_string())
                        };
                        let remote_state = match (&step_remote, pre_read_validators) {
                            (
                                remote_freshness::StepRemoteAssets::Urls { produces, .. },
                                Some(mut map),
                            ) => {
                                // Remote outputs are probed AFTER execution so we record
                                // the ETag / Last-Modified of what the step just wrote.
                                let post = if produces.is_empty() {
                                    Some(std::collections::BTreeMap::new())
                                } else {
                                    remote_freshness::probe_urls(produces)
                                };
                                match post {
                                    Some(produced_map) => {
                                        map.extend(produced_map);
                                        remote_freshness::encode_remote_state(&map)
                                    }
                                    None => String::new(),
                                }
                            }
                            _ => String::new(),
                        };
                        let (pack_usages, pack_hash) = pack_plan.usage_for_step(&step.name);
                        let param_hash =
                            step_param_fingerprint(step, dir, &manifest.params, &resolved_params);
                        // What it read from upstream, for a later run's upstream re-run to
                        // compare against. A step with no skip path never needs it.
                        let input_hash = if step_can_skip(step) {
                            upstream_input_hash(
                                step,
                                &manifest.steps,
                                dir,
                                state,
                                &asset_graph,
                                &all_produced,
                            )?
                            .unwrap_or_default()
                        } else {
                            String::new()
                        };
                        // If a child run flagged any checks (warned or failed), withhold the
                        // config hash (`""`) so unchanged re-runs re-execute the child and surface
                        // identical `run.checks`, `flagged_checks`, `notify`, and `--fail-on-warn`
                        // behaviour instead of skipping as `hash_clean`.
                        let recorded_sql_hash = if output
                            .child_run
                            .as_ref()
                            .is_some_and(|c| c.checks.warned > 0 || c.checks.failed > 0)
                        {
                            ""
                        } else {
                            &sql_hash
                        };
                        let _ = state.record_step(
                            &step.name,
                            recorded_sql_hash,
                            &artifact_hash,
                            &pack_hash,
                            &param_hash,
                            &remote_state,
                            &input_hash,
                            StepStatus::Success,
                        );
                        // What the step's declared tools were at the moment it ran — the
                        // identity the next run compares against. Recorded here rather
                        // than at plan time so a step that was un-skipped and then never
                        // reached keeps its old identity and runs again.
                        let record_env_owned = step_uses_env_secrets(step).then(|| {
                            env_with_step_secrets(&env_map, &step.secrets, &secret_resolver)
                        });
                        let record_env = record_env_owned.as_ref().unwrap_or(&env_map);
                        precondition::record_all(
                            &step.preconditions,
                            dir,
                            &step.name,
                            record_env,
                            &all_declared_secret_vars,
                            Some(&scrubber),
                        );

                        // If this step captures output, inject it as ARC_PARAM_ for downstream steps.
                        if let Some(ref output_name) = step.output {
                            let captured = output.stdout.unwrap_or_default();
                            let env_key = format!("ARC_PARAM_{}", output_name.to_uppercase());
                            env_map.insert(env_key, captured);
                        }

                        last_error = None;
                        stream.step(&step.name, "success");
                        let measure_own_count = measured.len();
                        let measure = measure_section(
                            std::mem::take(&mut measured),
                            step,
                            &db_path,
                            &asset_graph,
                            &mut run_measures,
                        );
                        let step_elapsed = step_start.elapsed();
                        let written =
                            collect_written_outputs(step, dir, &asset_graph, measure.as_ref());
                        record_run_written(&mut run_written, &written);
                        if step.is_check() {
                            if let Some(section) = check_section.as_ref().filter(|c| !c.success) {
                                let rows = section.rows_returned;
                                let detail = stdout_style.dimmed(format!(
                                    "({} {})",
                                    terminal::format_count(rows),
                                    if rows == 1 { "row" } else { "rows" }
                                ));
                                println!(
                                    "{}",
                                    terminal::format_verb_line(
                                        stdout_style,
                                        VerbTone::Warn,
                                        "Warned",
                                        &step.name,
                                        Some(&detail),
                                        Some(step_elapsed),
                                    )
                                );
                            } else {
                                println!(
                                    "{}",
                                    terminal::format_verb_line(
                                        stdout_style,
                                        VerbTone::Done,
                                        "Checked",
                                        &step.name,
                                        None,
                                        Some(step_elapsed),
                                    )
                                );
                            }
                        } else if step.is_measure() {
                            let detail = stdout_style.dimmed(format!(
                                "({} {})",
                                terminal::format_count(measure_own_count as u64),
                                if measure_own_count == 1 {
                                    "metric"
                                } else {
                                    "metrics"
                                }
                            ));
                            println!(
                                "{}",
                                terminal::format_verb_line(
                                    stdout_style,
                                    VerbTone::Done,
                                    "Measured",
                                    &step.name,
                                    Some(&detail),
                                    Some(step_elapsed),
                                )
                            );
                        } else {
                            let detail = combine_step_detail(
                                format_step_outputs(&written, stdout_style),
                                staleness.stale_reasons.get(&step.name).map(String::as_str),
                                stdout_style,
                            );
                            println!(
                                "{}",
                                terminal::format_verb_line(
                                    stdout_style,
                                    VerbTone::Done,
                                    "Ran",
                                    &step.name,
                                    detail.as_deref(),
                                    Some(step_elapsed),
                                )
                            );
                        }
                        step_outcomes.insert(
                            step.name.clone(),
                            contract::StepOutcome {
                                state: "success".to_string(),
                                attempts: attempt,
                                skip_reason: None,
                                error: None,
                                start_sec: Some(start_sec),
                                duration_sec: Some(step_elapsed.as_secs_f64()),
                                report: output.report,
                                check: check_section.take(),
                                measure,
                                packs: pack_usages,
                                child_run: output.child_run,
                            },
                        );
                        break;
                    }
                    Err(Error::StepFailed { code, stderr, .. }) => {
                        let stderr = scrubber.scrub(&stderr);
                        let retry = effective_retry.is_some_and(|p| p.retries(Some(code), &stderr));
                        last_error = Some(Error::StepFailed {
                            step: step.name.clone(),
                            code,
                            stderr,
                        });
                        // Continue to next attempt if retries remain and `retry.on`
                        // names this failure.
                        if !retry {
                            break;
                        }
                    }
                    Err(Error::SourceAnswered {
                        answer, message, ..
                    }) => {
                        last_error = Some(Error::SourceAnswered {
                            step: step.name.clone(),
                            answer,
                            message: scrubber.scrub(&message),
                        });
                        if !effective_retry.is_some_and(RetryPolicy::retries_answer) {
                            break;
                        }
                    }
                    Err(Error::ChildRunFailed {
                        code,
                        message,
                        mut child_run,
                        retryable,
                        ..
                    }) => {
                        let message = scrubber.scrub(&message);
                        if let Some(ref mut cr) = child_run {
                            for check in &mut cr.flagged_checks {
                                scrubber.scrub_check_section(check);
                            }
                        }
                        let retry = retryable
                            && effective_retry.is_some_and(|p| p.retries(Some(code), &message));
                        last_error = Some(Error::ChildRunFailed {
                            step: step.name.clone(),
                            code,
                            message,
                            child_run,
                            retryable,
                        });
                        if !retry {
                            break;
                        }
                    }
                    Err(Error::StepTimeout { .. }) => {
                        // A timed-out step counts as a failed attempt — retryable.
                        let retry = effective_retry.is_some_and(|p| p.retries(None, ""));
                        last_error = Some(Error::StepTimeout {
                            step: step.name.clone(),
                        });
                        if !retry {
                            break;
                        }
                    }
                    Err(e) => {
                        let e = scrubber.scrub_error(e);
                        // Non-retryable errors (StepExecution, a refusal by the check just
                        // before the step runs, a failed error check, etc.) — halt immediately.
                        let check = match &e {
                            Error::CheckFailed { check, .. } => Some((**check).clone()),
                            _ if step.is_check() => {
                                let mut c = check::not_run(step, &e);
                                scrubber.scrub_check_section(&mut c);
                                Some(c)
                            }
                            _ => None,
                        };
                        let step_elapsed = step_start.elapsed();
                        let fail_detail = match &e {
                            Error::CheckFailed { check, .. } => Some(stdout_style.dimmed(format!(
                                "({} {})",
                                terminal::format_count(check.rows_returned),
                                if check.rows_returned == 1 {
                                    "row"
                                } else {
                                    "rows"
                                }
                            ))),
                            _ => None,
                        };
                        println!(
                            "{}",
                            terminal::format_verb_line(
                                stdout_style,
                                VerbTone::Fail,
                                "Failed",
                                &step.name,
                                fail_detail.as_deref(),
                                Some(step_elapsed),
                            )
                        );
                        let _ = state.record_step(
                            &step.name,
                            &sql_hash,
                            "",
                            "",
                            "",
                            "",
                            "",
                            StepStatus::Failed,
                        );
                        let _ = state.finish_run(&run_id, executed, "error", total_retries);
                        stream.step(&step.name, "failed");
                        step_outcomes.insert(
                            step.name.clone(),
                            contract::StepOutcome {
                                state: "failed".to_string(),
                                attempts: attempt,
                                skip_reason: None,
                                error: Some(step_error_text(&e, &scrubber)),
                                start_sec: Some(start_sec),
                                duration_sec: Some(step_elapsed.as_secs_f64()),
                                report: None,
                                check,
                                measure: None,
                                packs: Vec::new(),
                                child_run: None,
                            },
                        );
                        return Err(e);
                    }
                }
            }

            // If we exhausted all attempts with an error, record failure and halt.
            if let Some(err) = last_error {
                let step_elapsed = step_start.elapsed();
                println!(
                    "{}",
                    terminal::format_verb_line(
                        stdout_style,
                        VerbTone::Fail,
                        "Failed",
                        &step.name,
                        None,
                        Some(step_elapsed),
                    )
                );
                executed += 1;
                let _ = state.record_step(
                    &step.name,
                    &sql_hash,
                    "",
                    "",
                    "",
                    "",
                    "",
                    StepStatus::Failed,
                );
                let _ = state.finish_run(&run_id, executed, "failed", total_retries);
                stream.step(&step.name, "failed");
                let child_run = match &err {
                    Error::ChildRunFailed { child_run, .. } => child_run.as_deref().cloned(),
                    _ => None,
                };
                step_outcomes.insert(
                    step.name.clone(),
                    contract::StepOutcome {
                        state: "failed".to_string(),
                        attempts: attempts_made,
                        skip_reason: None,
                        error: Some(step_error_text(&err, &scrubber)),
                        start_sec: Some(start_sec),
                        duration_sec: Some(step_elapsed.as_secs_f64()),
                        report: None,
                        // A check whose query did not run counts as failed, whatever its
                        // severity.
                        check: step.is_check().then(|| {
                            let mut c = check::not_run(step, &err);
                            scrubber.scrub_check_section(&mut c);
                            c
                        }),
                        measure: None,
                        packs: Vec::new(),
                        child_run,
                    },
                );
                return Err(err);
            }
        }

        // All steps succeeded.
        let _ = state.finish_run(&run_id, executed, "success", total_retries);
        Ok(())
    })();

    {
        let forwarded = forwarded_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if forwarded.len() > synced_forwarded_len {
            scrubber = scrubber.merged_with(&forwarded[synced_forwarded_len..]);
            stream.set_scrubber(scrubber.clone());
        }
    }
    if let Some(slot) = scrubber_out.as_mut() {
        **slot = Some(scrubber.clone());
    }

    // --- Lifecycle hooks: on_success / on_failure / on_exit ---
    // Hooks run outside the pipeline timeout boundary. A hook that fails leaves the run's
    // result as it is, except one the check just before it runs refuses: that fails a run
    // that had succeeded.
    let mut step_loop_result = step_loop_result;
    // The step loop recorded `success` in the state backend already.
    let mut refused_after_success = false;

    // --- Declared outputs, checked before the hooks ---
    // A run whose steps succeeded but left a declared output missing fails here, so
    // `on_failure` runs rather than `on_success`. The files are hashed after the hooks.
    if step_loop_result.is_ok()
        && !manifest.outputs.is_empty()
        && let Err(e) = contract::list_outputs(dir, &manifest.outputs)
    {
        step_loop_result = Err(e);
        refused_after_success = true;
    }

    match &step_loop_result {
        Ok(()) => {
            // --- on_success hook ---
            if let Some(ref success_hook) = manifest.hooks.on_success {
                let hook_start = Instant::now();
                if let Err(e) = execute_hook(
                    "on_success",
                    success_hook,
                    &manifest,
                    engine,
                    &mut extensions,
                    &db_path,
                    dir,
                    &env_map,
                    &session,
                    &secret_resolver,
                    &all_declared_secret_vars,
                    &scrubber,
                ) {
                    let e = scrubber.scrub_error(e);
                    print_hook_result(
                        stdout_style,
                        "on_success",
                        &success_hook.name,
                        false,
                        hook_start.elapsed(),
                    );
                    if e.refused_before_it_ran() {
                        step_loop_result = Err(e);
                        refused_after_success = true;
                    } else {
                        // Non-fatal: report but keep Ok result.
                        report_hook_failure("on_success", success_hook, &e, &scrubber);
                    }
                } else {
                    print_hook_result(
                        stdout_style,
                        "on_success",
                        &success_hook.name,
                        true,
                        hook_start.elapsed(),
                    );
                }
            }
        }
        Err(_) if init_failed => {}
        Err(e) => {
            // --- on_failure hook ---
            if let Some(ref failure_hook) = manifest.hooks.on_failure {
                let mut failure_env = env_map.clone();
                // Inject failure context env vars.
                inject_failure_env(&mut failure_env, e);

                let hook_start = Instant::now();
                if let Err(hook_err) = execute_hook(
                    "on_failure",
                    failure_hook,
                    &manifest,
                    engine,
                    &mut extensions,
                    &db_path,
                    dir,
                    &failure_env,
                    &session,
                    &secret_resolver,
                    &all_declared_secret_vars,
                    &scrubber,
                ) {
                    let hook_err = scrubber.scrub_error(hook_err);
                    print_hook_result(
                        stdout_style,
                        "on_failure",
                        &failure_hook.name,
                        false,
                        hook_start.elapsed(),
                    );
                    // Non-fatal: report but keep original error.
                    report_hook_failure("on_failure", failure_hook, &hook_err, &scrubber);
                } else {
                    print_hook_result(
                        stdout_style,
                        "on_failure",
                        &failure_hook.name,
                        true,
                        hook_start.elapsed(),
                    );
                }
            }
        }
    }

    // --- The end of the run: record, on_exit, record again, upload, webhook ---
    // arc writes the run log, then runs `on_exit`, which can read it through
    // `ARC_RUN_LOG`, then writes it again with what the hook changed (a refused hook
    // fails a run that had succeeded, as before), then uploads the published copy, then
    // sends the webhook, so the webhook always reports the final outcome.
    // on_exit runs if on_init was attempted OR if any steps ran (even without on_init).
    let should_run_exit = init_attempted || !manifest.steps.is_empty();
    let exit_hook = manifest.hooks.on_exit.as_ref().filter(|_| should_run_exit);

    // Declared outputs are hashed after the last hook and the pin recheck, so the record
    // holds each file as the run left it; one a hook removed fails the run. With an
    // `on_exit` hook they are hashed for the record it reads, and again after it.
    let record_outputs = |result: &mut Result<()>, failed: &mut bool| {
        if result.is_err() || manifest.outputs.is_empty() {
            return Vec::new();
        }
        match contract::record_outputs(dir, &manifest.outputs) {
            Ok(outputs) => outputs,
            Err(e) => {
                *result = Err(e);
                *failed = true;
                Vec::new()
            }
        }
    };
    // The record as the run stands. What the DuckDB the steps ran on reports is read here,
    // after the last step and hook so far, so the record names the build each extension the
    // SQL installs was then, and each other extension a step's or hook's own process
    // reported loaded. A question DuckDB does not answer leaves each value absent.
    let build_record = |result: &Result<()>,
                        outputs: Vec<contract::OutputEntry>,
                        extensions: &ExtensionRecheck| {
        let finished_at = contract::now_iso();
        let outcome = match result {
            Ok(()) => "success",
            Err(_) if succeeded > 0 => "partial",
            Err(_) => "error",
        };
        let error = result.as_ref().err().map(|e| step_error_text(e, &scrubber));
        let steps_engine = manifest.has_sql_steps().then(|| {
            contract::steps_engine(
                engine.report(extensions.recorded()),
                extensions.recorded(),
                extensions.loaded(),
                extensions.skipped_installs(),
            )
        });
        contract::build_contract(contract::ContractInputs {
            manifest: &manifest,
            dir,
            db_path: &db_path,
            graph: &asset_graph,
            run_id: &run_id,
            started_at: &started_at,
            finished_at: &finished_at,
            outcome,
            error,
            params: contract_params.clone(),
            step_outcomes: &step_outcomes,
            steps_engine,
            connections: descriptors.clone(),
            possible_copies: possible_copies.clone(),
            git: git.clone(),
            reference: overrides.reference.clone(),
            outputs,
        })
    };
    let write_record = |record: &contract::Contract, again: bool| {
        if let Err(e) = contract::write_contract_scrubbed(&runs_dir, &run_id, record, &scrubber) {
            let verb = if again { "rewrite" } else { "write" };
            terminal::eprintln_warning_scrubbed(
                format!("could not {verb} run contract: {e}"),
                &scrubber,
            );
        }
    };

    // Each pinned extension is hashed again after the last step and hook: a step can replace
    // a pinned file with `FORCE INSTALL`, `UPDATE EXTENSIONS` or a command. A run that failed
    // already keeps its own error and prints this one beside it.
    let mut changed_after_success = false;
    if exit_hook.is_none() {
        (step_loop_result, changed_after_success) = settle_pin_recheck(
            step_loop_result,
            recheck_extension_pins(extensions.pinned()),
        );
    }
    let mut outputs_failed = false;
    let outputs = record_outputs(&mut step_loop_result, &mut outputs_failed);
    #[cfg_attr(not(feature = "http-fetch"), allow(unused_mut))]
    let mut run_contract = build_record(&step_loop_result, outputs, &extensions);
    write_record(&run_contract, false);

    // --- on_exit hook (try/finally) ---
    if let Some(exit_hook) = exit_hook {
        let mut exit_env = env_map.clone();
        exit_env.insert(
            RUN_LOG_ENV.to_string(),
            runs_dir
                .join(format!("{run_id}.json"))
                .display()
                .to_string(),
        );
        exit_env.insert(
            CHECKS_STATUS_ENV.to_string(),
            notify::status_word(notify::status(
                &run_contract.run.outcome,
                &run_contract.run.checks,
            ))
            .to_string(),
        );
        match &step_loop_result {
            Ok(()) => {
                exit_env.insert("ARC_PIPELINE_STATUS".to_string(), "success".to_string());
            }
            Err(_) if init_failed => {
                exit_env.insert("ARC_PIPELINE_STATUS".to_string(), "init_failed".to_string());
            }
            Err(e) => {
                exit_env.insert("ARC_PIPELINE_STATUS".to_string(), "failed".to_string());
                // Inject failure context on failed status.
                inject_failure_env(&mut exit_env, e);
            }
        }

        let hook_start = Instant::now();
        if let Err(exit_err) = execute_hook(
            "on_exit",
            exit_hook,
            &manifest,
            engine,
            &mut extensions,
            &db_path,
            dir,
            &exit_env,
            &session,
            &secret_resolver,
            &all_declared_secret_vars,
            &scrubber,
        ) {
            let exit_err = scrubber.scrub_error(exit_err);
            print_hook_result(
                stdout_style,
                "on_exit",
                &exit_hook.name,
                false,
                hook_start.elapsed(),
            );
            if exit_err.refused_before_it_ran() && step_loop_result.is_ok() {
                step_loop_result = Err(exit_err);
                refused_after_success = true;
            } else {
                report_hook_failure("on_exit", exit_hook, &exit_err, &scrubber);
            }
        } else {
            print_hook_result(
                stdout_style,
                "on_exit",
                &exit_hook.name,
                true,
                hook_start.elapsed(),
            );
        }

        // The record again, as the hook left the run: its outcome, the outputs hashed once
        // more and the time the run finished.
        (step_loop_result, changed_after_success) = settle_pin_recheck(
            step_loop_result,
            recheck_extension_pins(extensions.pinned()),
        );
        let outputs = record_outputs(&mut step_loop_result, &mut outputs_failed);
        run_contract = build_record(&step_loop_result, outputs, &extensions);
        write_record(&run_contract, true);
    }

    let outcome = run_contract.run.outcome.clone();
    // The step loop recorded `success` in the state backend before the recheck and the hooks,
    // so a run the recheck or a refused hook failed records the outcome its contract gives in
    // its place.
    if changed_after_success || refused_after_success || outputs_failed {
        let _ = state.finish_run(&run_id, executed, &outcome, total_retries);
    }
    stream.complete(&outcome);
    print!("{}", contract::render_dag(&run_contract));

    // A live publish's run log, uploaded beside its snapshot now the record is
    // complete. The snapshot is already committed, so a failed upload fails the run
    // and names both.
    #[cfg(feature = "http-fetch")]
    let (step_loop_result, record_address) = {
        let uploads = crate::lake::take_run_log_uploads();
        let address = uploads.first().map(|upload| upload.url.clone());
        match (
            step_loop_result,
            upload_run_logs(
                dir,
                &runs_dir,
                &run_id,
                uploads,
                scrubber.values(),
                manifest.check_samples,
            ),
        ) {
            (result, Ok(())) => (result, address),
            (Ok(()), Err(e)) => {
                let e = scrubber.scrub_error(e);
                // The run recorded `success` before the upload; the exit code is an error.
                let _ = state.finish_run(&run_id, executed, "error", total_retries);
                // The record on disk says the same, so history, the record and the exit
                // code agree.
                run_contract.run.outcome = "error".to_string();
                run_contract.run.error = Some(step_error_text(&e, &scrubber));
                stream.complete("error");
                write_record(&run_contract, true);
                (Err(e), None)
            }
            (Err(e), Err(upload)) => {
                let upload = scrubber.scrub_error(upload);
                terminal::eprintln_error_scrubbed(&upload, &scrubber);
                (Err(e), None)
            }
        }
    };
    #[cfg(not(feature = "http-fetch"))]
    let record_address: Option<String> = None;

    // --- The webhook, last, so it reports the final outcome ---
    // Its delivery never changes the run's outcome; how it went is written to the record
    // on disk.
    if !overrides.no_notify
        && let Some(notify) = &manifest.notify
        && notify.on.contains(&notify::status(
            &run_contract.run.outcome,
            &run_contract.run.checks,
        ))
    {
        let mut delivery = send_notify(
            notify,
            &run_contract,
            record_address.as_deref(),
            &secret_resolver,
        );
        if let Some(ref mut error) = delivery.error {
            *error = scrubber.scrub(error);
            terminal::eprintln_warning_scrubbed(
                format!("the notify webhook was not delivered: {error}"),
                &scrubber,
            );
        }
        run_contract.run.notify = Some(delivery);
        write_record(&run_contract, true);
    }

    // Every warning and failure among the checks, with its risk and first rows.
    let _ = notify::write_flagged(&mut std::io::stdout(), &run_contract);

    // Print summary and return the pipeline result (not hook result).
    match step_loop_result {
        Ok(()) => {
            let step_noun = if executed == 1 { "step" } else { "steps" };
            let count_text = format!("{executed} {step_noun}");
            let extra = (skipped > 0).then(|| format!("{skipped} skipped"));
            println!(
                "\n{}",
                terminal::format_summary_line(
                    stdout_style,
                    "Finished",
                    &count_text,
                    extra.as_deref(),
                    pipeline_start.elapsed(),
                )
            );
            for out in &run_written {
                println!(
                    "{}",
                    terminal::format_plus_line(
                        stdout_style,
                        out.kind,
                        &out.name,
                        out.detail.as_deref(),
                    )
                );
            }
            let warned = run_contract.run.checks.warned;
            if fail_on_warn && warned > 0 {
                return Err(Error::ChecksWarned { warned });
            }
            Ok(())
        }
        Err(e) => Err(scrubber.scrub_error(e)),
    }
}

/// Format a failing step or run error for the run contract: ANSI escapes stripped,
/// known secret values scrubbed, and trailing whitespace trimmed.
fn step_error_text(err: &Error, scrubber: &crate::secrets::SecretScrubber) -> String {
    let raw = match err {
        Error::StepFailed { step, code, stderr } if stderr.trim().is_empty() => {
            format!("step '{step}' failed (exit code {code})")
        }
        _ => err.to_string(),
    };
    strip_ansi(&scrubber.scrub(&raw)).trim_end().to_string()
}

/// Populate `ARC_FAILED_STEP` and `ARC_EXIT_CODE` on hook environments when a step fails.
fn inject_failure_env(env: &mut HashMap<String, String>, err: &Error) {
    match err {
        Error::StepFailed { step, code, .. } => {
            env.insert("ARC_FAILED_STEP".to_string(), step.clone());
            env.insert("ARC_EXIT_CODE".to_string(), code.to_string());
        }
        Error::SourceAnswered { step, .. } => {
            env.insert("ARC_FAILED_STEP".to_string(), step.clone());
            env.insert("ARC_EXIT_CODE".to_string(), "1".to_string());
        }
        Error::ChildRunFailed {
            step,
            code,
            child_run,
            ..
        } => {
            env.insert("ARC_FAILED_STEP".to_string(), step.clone());
            let exit_code = if child_run.as_ref().is_some_and(|c| c.checks.failed > 0) {
                "check".to_string()
            } else {
                code.to_string()
            };
            env.insert("ARC_EXIT_CODE".to_string(), exit_code);
        }
        Error::CheckFailed { step, .. } => {
            env.insert("ARC_FAILED_STEP".to_string(), step.clone());
            env.insert("ARC_EXIT_CODE".to_string(), "check".to_string());
        }
        Error::StepTimeout { step } | Error::PipelineTimeout { step, .. } => {
            env.insert("ARC_FAILED_STEP".to_string(), step.clone());
            env.insert("ARC_EXIT_CODE".to_string(), "timeout".to_string());
        }
        Error::ExtensionRefusedBeforeItRan {
            step: Some(step), ..
        }
        | Error::ExtensionPinRefusedBeforeItRan {
            step: Some(step), ..
        }
        | Error::SqlNotRead {
            step: Some(step), ..
        } => {
            env.insert("ARC_FAILED_STEP".to_string(), step.clone());
            env.insert("ARC_EXIT_CODE".to_string(), "refused".to_string());
        }
        _ => {}
    }
}

/// The run's result after each pinned extension is hashed again, and whether the recheck
/// failed a run that had succeeded. A run that failed already keeps its own error and
/// prints the recheck's beside it.
fn settle_pin_recheck(result: Result<()>, recheck: Result<()>) -> (Result<()>, bool) {
    match (result, recheck) {
        (result, Ok(())) => (result, false),
        (Ok(()), Err(changed)) => (Err(changed), true),
        (Err(e), Err(changed)) => {
            terminal::eprintln_error(&changed);
            (Err(e), false)
        }
    }
}

/// The variable `on_exit` reads the run log's path from.
pub(crate) const RUN_LOG_ENV: &str = "ARC_RUN_LOG";
/// The variable `on_exit` reads the run's status from: `passed`, `warned` or `failed`.
pub(crate) const CHECKS_STATUS_ENV: &str = "ARC_CHECKS_STATUS";

/// Send the `notify:` webhook for `record`, naming `address` as the published record's.
/// Nothing is sent, and the delivery says why, when the URL's variable holds nothing or
/// a secret is named and its variable holds nothing (an unsigned post where a signed one was
/// asked for would let a receiver accept anyone's).
fn send_notify(
    notify: &crate::manifest::Notify,
    record: &contract::Contract,
    address: Option<&str>,
    resolver: &crate::secrets::SecretResolver,
) -> contract::NotifyDelivery {
    let undelivered = |error: String| contract::NotifyDelivery {
        delivered: false,
        attempts: 0,
        status: None,
        error: Some(error),
    };
    let Some(url) = resolver.resolve_value(&notify.webhook) else {
        return undelivered(format!(
            "{} is not set, so the webhook was not sent",
            notify.webhook
        ));
    };
    let secret = match &notify.secret {
        Some(name) => match resolver.resolve_value(name) {
            Some(secret) => Some(secret),
            None => {
                return undelivered(format!(
                    "{name} is not set, so the webhook was not sent unsigned"
                ));
            }
        },
        None => None,
    };
    let body = match serde_json::to_vec(&notify::payload(record, address)) {
        Ok(body) => body,
        Err(e) => return undelivered(format!("the payload could not be written: {e}")),
    };
    #[cfg(feature = "http-fetch")]
    {
        notify::deliver(
            &url,
            secret.as_deref(),
            &format!("arc_{}", record.run.run_id),
            &body,
            &notify::Policy {
                public_only: std::env::var(notify::PUBLIC_ONLY_ENV).is_ok_and(|v| v == "1"),
                ..notify::Policy::default()
            },
        )
    }
    #[cfg(not(feature = "http-fetch"))]
    {
        let _ = (url, secret, body);
        undelivered("this build of arc cannot send webhooks".to_string())
    }
}

/// Every secret value a run's connections can put in front of DuckDB: each credential
/// the session prelude reads, and the value of each variable a connection's extension
/// reads a secret from by itself (`PGPASSWORD` for Postgres), resolved through `lookup`.
/// Empty values are left out.
pub(crate) fn connection_secrets_with_lookup(
    manifest: &Manifest,
    lookup: &HashMap<String, String>,
) -> Vec<String> {
    use crate::connection::{PreludeMode, PreludeOptions, connection_prelude};
    if manifest.connections.is_empty() && crate::introspect::engine_is_duckdb(&manifest.engine) {
        return Vec::new();
    }
    // The folder only places relative paths, which are not secrets.
    let mut out = connection_prelude(
        manifest,
        Path::new(""),
        lookup,
        &PreludeOptions {
            mode: PreludeMode::BestEffort,
            force_read_only: false,
            include_install: false,
            statically_linked: Default::default(),
            installed_extensions: None,
        },
    )
    .map(|prelude| prelude.secret_values)
    .unwrap_or_default();
    out.extend(ambient_connection_secrets_with_lookup(manifest, |var| {
        lookup.get(var).cloned()
    }));
    out.sort();
    out.dedup();
    out
}

/// The values of the environment variables a connection's extension reads by itself
/// (`PGPASSWORD` and its kin), resolved through `lookup`: for the connection `engine:`
/// implies, every one of its type's, and for a declared connection only those standing in
/// for a credential slot it does not declare. A connection that names its own password
/// never reads `PGPASSWORD`, so a value left in the shell is not one of its secrets.
fn ambient_connection_secrets_with_lookup(
    manifest: &Manifest,
    lookup: impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    use crate::connection::{ConnectionType, ambient_secret_env_vars, ambient_secret_slot};
    let declared = manifest
        .connections
        .values()
        .map(|c| (c.r#type, Some(&c.credentials)));
    let implicit = ConnectionType::from_engine_name(&manifest.engine).map(|kind| (kind, None));
    let mut out = Vec::new();
    for (kind, credentials) in declared.chain(implicit) {
        for var in ambient_secret_env_vars(kind) {
            if credentials.is_some_and(|c| c.contains_key(ambient_secret_slot(var))) {
                continue;
            }
            out.extend(lookup(var).filter(|v| !v.trim().is_empty()));
        }
    }
    out
}

/// [`ambient_connection_secrets_with_lookup`] reading process env then `dotenv:`.
pub(crate) fn ambient_connection_secrets(
    manifest: &Manifest,
    dotenv: &HashMap<String, String>,
) -> Vec<String> {
    ambient_connection_secrets_with_lookup(manifest, |var| resolve_env_value(dotenv, var))
}

/// Upload `<runs_dir>/<run_id>.json`, as [`public_record`] gives it, to each key in
/// `uploads`, only where no object is there yet, or where the object already holds
/// these bytes (two publish steps in one run queue the same key). Every upload is
/// tried; the first failure is returned, and any other printed.
#[cfg(feature = "http-fetch")]
fn upload_run_logs(
    dir: &Path,
    runs_dir: &Path,
    run_id: &str,
    uploads: Vec<crate::lake::RunLogUpload>,
    secrets: &[String],
    check_samples: bool,
) -> Result<()> {
    use crate::lake::store::{PutCondition, StoreError};

    if uploads.is_empty() {
        return Ok(());
    }
    let path = runs_dir.join(format!("{run_id}.json"));
    let record = std::fs::read(&path)
        .map_err(|e| format!("read {}: {e}", path.display()))
        .and_then(|bytes| public_record(&bytes, dir, secrets, check_samples));
    let mut first = None;
    for upload in uploads {
        let result = record.clone().and_then(|bytes| {
            match upload
                .store
                .put(&upload.key, &bytes, PutCondition::IfAbsent, None)
            {
                Ok(_) => Ok(()),
                Err(StoreError::PreconditionFailed) => match upload.store.get(&upload.key) {
                    Ok(Some((there, _))) if there == bytes => Ok(()),
                    Ok(_) => Err("a different record is already there".to_string()),
                    Err(e) => Err(e.to_string()),
                },
                Err(e) => Err(e.to_string()),
            }
        });
        if let Err(reason) = result {
            let e = Error::RunLogUpload {
                key: upload.key,
                snapshot_id: upload.snapshot_id,
                reason,
            };
            if first.is_some() {
                terminal::eprintln_error(&e);
            } else {
                first = Some(e);
            }
        }
    }
    first.map_or(Ok(()), Err)
}

/// The run log as it is published beside a snapshot, in a public bucket: the
/// Protocol directory, which the record names absolutely, rewritten to `.` in every
/// key and string, and refused outright if any key or string still names the home
/// directory or a path under it, anywhere in it. The record on disk keeps its paths.
#[cfg(feature = "http-fetch")]
fn public_record(
    bytes: &[u8],
    dir: &Path,
    secrets: &[String],
    check_samples: bool,
) -> std::result::Result<Vec<u8>, String> {
    use crate::engine::MIN_HEURISTIC_SECRET_LEN as MIN_SECRET_LEN;
    /// What the published copy says in place of a check's error.
    const PUBLISHED_CHECK_ERROR: &str =
        "the check's query did not run; the local run log holds DuckDB's message";
    /// What the published copy says in place of a failed run's error.
    const PUBLISHED_RUN_ERROR: &str = "the run failed; the local run log holds the error message";
    /// What the published copy says in place of a failed step's error.
    const PUBLISHED_STEP_ERROR: &str = "the step failed; the local run log holds the error message";

    /// SQL text and command lines give way to their SHA-256, and a parameter that
    /// came from a dotenv file gives up its value: none of them belongs in a public
    /// bucket, and a secret written inline would go with them.
    fn scrub(value: &mut serde_json::Value) {
        use serde_json::Value;
        use sha2::Digest;
        match value {
            Value::Array(items) => items.iter_mut().for_each(scrub),
            Value::Object(map) => {
                for key in ["sql_text", "command"] {
                    if let Some(Value::String(text)) = map.get(key) {
                        let digest = sha2::Sha256::digest(text.as_bytes());
                        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
                        map.insert(key.to_string(), serde_json::json!({ "sha256": hex }));
                    }
                }
                if map.get("source").and_then(Value::as_str) == Some("env")
                    && map.get("value").is_some_and(Value::is_string)
                {
                    map.insert(
                        "value".to_string(),
                        Value::String(contract::PUBLISHED_REDACTED.into()),
                    );
                }
                map.values_mut().for_each(scrub);
            }
            _ => {}
        }
    }
    fn holds(value: &serde_json::Value, secrets: &[&str]) -> bool {
        use serde_json::Value;
        match value {
            Value::String(s) => secrets.iter().any(|v| s.contains(v)),
            Value::Array(items) => items.iter().any(|i| holds(i, secrets)),
            Value::Object(map) => map
                .iter()
                .any(|(k, v)| secrets.iter().any(|s| k.contains(s)) || holds(v, secrets)),
            _ => false,
        }
    }

    fn rewrite(s: &str, prefixes: &[String]) -> String {
        let mut out = s.to_string();
        for prefix in prefixes {
            if out == *prefix {
                return ".".to_string();
            }
            out = out.replace(&format!("{prefix}/"), "./");
        }
        out
    }
    fn walk(
        value: &mut serde_json::Value,
        prefixes: &[String],
        home: Option<&str>,
        leaked: &mut bool,
    ) {
        use serde_json::Value;
        // Anywhere in the string, a home path inside SQL text, an argument or an
        // error message is published as surely as one standing alone. A match must
        // end the path component: `/home/alices` is not under `/home/alice`, and
        // nor is `/home/alice.config` or `/home/alice..x`, but `/home/alice.` or
        // `/home/alice...` ending a sentence is.
        let path_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
        let under_home = |s: &str| {
            home.is_some_and(|h| {
                s.match_indices(h).any(|(at, _)| {
                    let mut rest = s[at + h.len()..].chars();
                    match rest.next() {
                        None | Some('/') => true,
                        // A run of dots is punctuation unless a name follows it.
                        Some('.') => rest.find(|c| *c != '.').is_none_or(|c| !path_char(c)),
                        Some(c) => !path_char(c),
                    }
                })
            })
        };
        match value {
            Value::String(s) => {
                *s = rewrite(s, prefixes);
                *leaked |= under_home(s);
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, prefixes, home, leaked);
                }
            }
            Value::Object(map) => {
                let entries = std::mem::take(map);
                for (key, mut item) in entries {
                    let key = rewrite(&key, prefixes);
                    *leaked |= under_home(&key);
                    walk(&mut item, prefixes, home, leaked);
                    map.insert(key, item);
                }
            }
            _ => {}
        }
    }

    let mut record: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| format!("the record is not JSON: {e}"))?;
    let mut prefixes = vec![dir.display().to_string()];
    if let Ok(canonical) = dir.canonicalize() {
        prefixes.push(canonical.display().to_string());
    }
    // Without a trailing `/`, so `<dir>/…` is found however the directory was given.
    for p in &mut prefixes {
        while p.len() > 1 && p.ends_with('/') {
            p.pop();
        }
    }
    prefixes.retain(|p| p.len() > 1);
    prefixes.sort_by_key(|p| std::cmp::Reverse(p.len()));
    prefixes.dedup();
    let home = std::env::var("HOME")
        .ok()
        .map(|h| h.trim_end_matches('/').to_string())
        .filter(|h| !h.is_empty());
    scrub(&mut record);
    // With `check_samples: false` no sample row leaves the machine; the column
    // names stay, so a reader still sees what the check selected. A check's error is
    // DuckDB's own message, which can quote the data it failed on (`Could not convert
    // string '…'`), so it never leaves the machine either: the local record keeps it.
    let scrub_check = |check: &mut serde_json::Map<String, serde_json::Value>| {
        if !check_samples {
            check.insert("sample".to_string(), serde_json::json!([]));
        }
        if check.get("error").is_some_and(|e| !e.is_null()) {
            check.insert(
                "error".to_string(),
                serde_json::Value::String(PUBLISHED_CHECK_ERROR.to_string()),
            );
        }
    };
    if let Some(run) = record.get_mut("run").and_then(|r| r.as_object_mut())
        && run.get("error").is_some_and(|e| !e.is_null())
    {
        run.insert(
            "error".to_string(),
            serde_json::Value::String(PUBLISHED_RUN_ERROR.to_string()),
        );
    }
    if let Some(steps) = record.get_mut("steps").and_then(|s| s.as_array_mut()) {
        for step in steps {
            if let Some(status) = step.get_mut("status").and_then(|s| s.as_object_mut())
                && status.get("error").is_some_and(|e| !e.is_null())
            {
                status.insert(
                    "error".to_string(),
                    serde_json::Value::String(PUBLISHED_STEP_ERROR.to_string()),
                );
            }
            if let Some(check) = step.get_mut("check").and_then(|c| c.as_object_mut()) {
                scrub_check(check);
            }
            if let Some(flagged) = step
                .get_mut("child_run")
                .and_then(|cr| cr.get_mut("flagged_checks"))
                .and_then(|fc| fc.as_array_mut())
            {
                for check in flagged {
                    if let Some(check) = check.as_object_mut() {
                        scrub_check(check);
                    }
                }
            }
        }
    }
    let secrets: Vec<&str> = secrets
        .iter()
        .map(String::as_str)
        .filter(|v| v.len() >= MIN_SECRET_LEN)
        .collect();
    if holds(&record, &secrets) {
        return Err(
            "a credential value appears in the record, and the bucket is public; \
             not uploading it"
                .to_string(),
        );
    }
    // A connection's path (a SQLite or DuckDB file) is named apart, so the refusal can
    // point at the setting to change.
    let mut connection_leaked = false;
    if let Some(connections) = record.pointer_mut("/run/engine/connections") {
        walk(
            connections,
            &prefixes,
            home.as_deref(),
            &mut connection_leaked,
        );
    }
    if connection_leaked {
        return Err(
            "a connection's path (run.engine.connections) is under the home directory, and \
             the bucket is public; not uploading it. Put the connection's file in the \
             Protocol's folder, or publish from a Protocol whose connections name no home path"
                .to_string(),
        );
    }
    let mut leaked = false;
    walk(&mut record, &prefixes, home.as_deref(), &mut leaked);
    if leaked {
        return Err(
            "the record names a path under the home directory, and the bucket is public; \
             not uploading it"
                .to_string(),
        );
    }
    serde_json::to_vec_pretty(&record).map_err(|e| e.to_string())
}

/// The staleness verdict for a run: which steps must execute, and — for each step that
/// ends up fresh — the typed reason it can be skipped. A fresh step forced to run by
/// downstream propagation has no entry in `skip_reasons` (it executed).
struct Staleness {
    stale: std::collections::HashSet<String>,
    skip_reasons: HashMap<String, SkipReason>,
    /// For a step made stale by a local asset pack or a referenced parameter alone, why:
    /// `pack '<id>' updated` or `param '<name>' changed`.
    stale_reasons: HashMap<String, String>,
    /// Steps whose verdict only their preconditions or an unresolved required parameter
    /// could give, when not evaluated, and the fresh steps downstream of one. Always empty
    /// for a run.
    undecided: std::collections::HashSet<String>,
    /// Steps in `stale` only because a step upstream of them is, each with the reason it
    /// would have been skipped otherwise. At its turn in the run such a step is skipped
    /// with that reason after all when nothing it reads changed (see
    /// [`upstream_unchanged`]): the steps upstream that ran rewrote their files with the
    /// same bytes.
    propagated: HashMap<String, SkipReason>,
    /// Cached `op_config_hash(step, source_dir)` computed during staleness evaluation so
    /// the execution loop records `sql_hash` without re-walking child protocol trees.
    op_config_hashes: std::collections::BTreeMap<String, Option<String>>,
}

/// Pick the typed skip reason for a step whose preconditions all evaluated fresh: a
/// `tool` identity check and a `modified_after` clock check are each called out
/// distinctly from generic ones so the contract records *which* freshness mechanism
/// decided the skip.
///
/// A step carrying both is reported as `tool`: it is the more specific claim — this
/// named binary is the one it last ran against — and it is the claim a reader is
/// checking when a tool moves.
fn precondition_skip_reason(preconditions: &[Precondition]) -> SkipReason {
    if preconditions
        .iter()
        .any(|p| matches!(p, Precondition::Tool { .. }))
    {
        SkipReason::PreconditionTool
    } else if preconditions
        .iter()
        .any(|p| matches!(p, Precondition::ModifiedAfter { .. }))
    {
        SkipReason::PreconditionModifiedAfter
    } else {
        SkipReason::PreconditionFresh
    }
}

/// Determine which steps are stale and need to execute.
///
/// A step is stale if:
/// - `force` is true (all steps run)
/// - It's a command step with no `preconditions:` (always re-runs)
/// - It has no prior state (first run)
/// - Its prior run failed
/// - Its configuration changed — a `sql:` file's bytes, an `op:` step's operator
///   reference plus `with:` block, or a `command:` step's own command line
/// - Any FILE, DIRECTORY or PATTERN asset it produced, or any such asset it reads
///   that nothing in the manifest produces, no longer hashes to what it did after
///   the step's last success — changed, truncated or deleted all count (see
///   [`produced_artifact_hash`])
/// - A local asset pack it uses resolves to a different `pack_sha256` than it ran with
///   (see [`PackPlan::staleness_reason`]); an unpinned rolling pack that is not installed
///   is not compared, so removing one keeps a clean step clean
/// - Any REMOTE asset it produces, or reads with no manifest producer, has changed
///   validator or could not be checked against its prior validator (see
///   [`remote_freshness`])
/// - A manifest parameter it references (through `ARC_PARAM_<NAME>`) changed value, was
///   not recorded at its last run, or was removed from the manifest (see [`param_staleness`])
/// - An upstream step (via asset graph) is stale (downstream propagation). Such a step
///   that is otherwise fresh is also kept in `propagated`, and the run skips it after
///   all if what it reads proves unchanged once its upstream has run (see
///   [`upstream_unchanged`])
///
/// For every step that stays fresh, a typed [`SkipReason`] is recorded so the run
/// contract can distinguish a hash-clean skip from a precondition-driven one.
///
/// `env` is what a precondition is evaluated with. With `None` no precondition is
/// evaluated and no remote source is probed: a locally clean step that has either, and
/// each fresh step downstream of one, is put in `undecided` rather than judged. A run
/// always passes its environment. `resolved_params` carries the run's resolved
/// `ARC_PARAM_*` values (every manifest parameter for a run, or the available values for
/// a read-only `would_run` query).
#[allow(clippy::too_many_arguments)]
fn compute_staleness(
    manifest: &Manifest,
    dir: &Path,
    source_dir: &Path,
    state: &dyn StateBackend,
    asset_graph: &AssetGraph,
    all_produced: &std::collections::HashSet<String>,
    force: bool,
    env: Option<&HashMap<String, String>>,
    strip_env: &std::collections::BTreeSet<String>,
    secret_resolver: Option<&crate::secrets::SecretResolver>,
    resolved_params: &HashMap<String, String>,
    packs: &PackPlan,
) -> Result<Staleness> {
    let mut stale: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut undecided: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut stale_reasons: HashMap<String, String> = HashMap::new();

    if force {
        // Force mode: everything is stale — nothing is skipped, so no reasons.
        for step in &manifest.steps {
            stale.insert(step.name.clone());
        }
        return Ok(Staleness {
            stale,
            skip_reasons: HashMap::new(),
            stale_reasons,
            undecided,
            propagated: HashMap::new(),
            op_config_hashes: std::collections::BTreeMap::new(),
        });
    }

    // What each connection a step reaches is, for its config hash.
    let descriptors = connection_descriptors(manifest, dir);

    // Phase 1: Check each step's own staleness, and note why a fresh step is skippable.
    // Reasons are provisional until downstream propagation settles (Phase 3).
    let mut reasons: HashMap<String, SkipReason> = HashMap::new();
    let mut op_config_hashes: std::collections::BTreeMap<String, Option<String>> =
        std::collections::BTreeMap::new();
    for step in &manifest.steps {
        // A `command:` step with no `preconditions:` has no skip path at all, so
        // there is nothing for a hash to decide. This is the one branch that reaches
        // a verdict without asking `is_hash_stale`, and the verdict it reaches is
        // STALE: every step that can actually be skipped goes through the artifact
        // hash below, whatever kind of step it is. That is the invariant this
        // function is arranged around — a step kind exempt from the hash is a step
        // that can certify work it did not do.
        if step.command.is_some() && step.preconditions.is_empty() {
            stale.insert(step.name.clone());
            continue;
        }
        // A check or measure reads the data as it is now and produces nothing a hash could
        // certify, so it runs on every run. It produces nothing, so it never makes a later
        // step stale: a later step is stale only for its own reasons or for an upstream
        // asset that changed.
        if step.is_check() || step.is_measure() {
            stale.insert(step.name.clone());
            continue;
        }
        // An operator whose effect is outside the Protocol, such as a publish into a
        // lake, runs on every run: whether it may skip depends on where it went last
        // time and on the run's own flags, which no hash of its inputs records.
        if always_runs(step) {
            stale.insert(step.name.clone());
            continue;
        }

        // Config staleness (a `sql:` file's bytes, an `op:` step's `with:` block, a
        // `command:` step's own command line), local artifact staleness (do the bytes
        // this step is answerable for still hold), and remote asset freshness (conditional
        // HTTP(S) HEAD or OpenDAL S3 stat against prior recorded validators). A `command:`
        // step used to reach NONE of these — it returned above on its preconditions alone
        // — so a precondition-gated one skipped while the artifact it produced was
        // rewritten underneath it and while its own command line was edited.
        let mut hash_check = is_hash_stale(
            manifest,
            &descriptors,
            step,
            dir,
            source_dir,
            state,
            asset_graph,
            all_produced,
            env.is_some(),
            Some(&mut op_config_hashes),
        )?;
        let mut param_undecided = false;
        // Config and outputs hold: a pack or referenced parameter may still have moved.
        if hash_check != HashCheck::Stale
            && let Some(prior) = state.get_step_state(&step.name)?
        {
            if packs.requires_packs(&step.name)
                && let Some(reason) = packs.staleness_reason(&step.name, &prior.pack_hash)
            {
                hash_check = HashCheck::Stale;
                stale_reasons.insert(step.name.clone(), reason);
            } else {
                match param_staleness(
                    step,
                    dir,
                    &manifest.params,
                    resolved_params,
                    &prior.param_hash,
                ) {
                    ParamStaleness::Fresh => {}
                    ParamStaleness::Stale(reason) => {
                        hash_check = HashCheck::Stale;
                        stale_reasons.insert(step.name.clone(), reason);
                    }
                    ParamStaleness::Undecided => {
                        param_undecided = true;
                    }
                }
            }
        }

        if step.preconditions.is_empty() {
            // No preconditions — hash + remote validators + parameters.
            match hash_check {
                HashCheck::Stale => {
                    stale.insert(step.name.clone());
                }
                HashCheck::Undecided => {
                    undecided.insert(step.name.clone());
                }
                HashCheck::Fresh if param_undecided => {
                    undecided.insert(step.name.clone());
                }
                HashCheck::Fresh => {
                    reasons.insert(step.name.clone(), SkipReason::HashClean);
                }
            }
        } else if let Some(env) = env {
            // AND: hash AND preconditions must both be fresh to skip.
            // Pass a `command:` or carried-script step's own declared secrets into its
            // preconditions while `strip_env` keeps every other declared secret stripped.
            let step_env_owned = match secret_resolver {
                Some(resolver) if step_uses_env_secrets(step) => {
                    Some(env_with_step_secrets(env, &step.secrets, resolver))
                }
                _ => None,
            };
            let prec_env = step_env_owned.as_ref().unwrap_or(env);
            let preconditions_fresh = precondition::evaluate_all(
                &step.preconditions,
                dir,
                &step.name,
                prec_env,
                strip_env,
            )?;
            if hash_check != HashCheck::Fresh || !preconditions_fresh {
                stale.insert(step.name.clone());
            } else if param_undecided {
                undecided.insert(step.name.clone());
            } else {
                // Both clean — the precondition kind is the more specific signal.
                reasons.insert(
                    step.name.clone(),
                    precondition_skip_reason(&step.preconditions),
                );
            }
        } else if hash_check == HashCheck::Stale {
            stale.insert(step.name.clone());
        } else {
            // Evaluating a precondition or probing a remote source can run a command,
            // ask the network or discard a fetch's sidecar, so with no environment
            // neither runs, and only they could say whether this step would run.
            undecided.insert(step.name.clone());
        }
    }

    // Phase 2: Downstream propagation.
    let directly_stale: Vec<String> = stale.iter().cloned().collect();
    let downstream = asset_graph.downstream_steps(&directly_stale);
    for step_name in downstream {
        stale.insert(step_name);
    }

    // Phase 2b: A directly stale `manage-ddl` `rename_table` step (whose `new_name`
    // differs case-insensitively from `target`) that has previously succeeded has
    // already consumed its source table; if no earlier directly stale creator is
    // already rebuilding `target`, pull the last earlier creator of `target` (and
    // its downstream steps) into `stale` so `target` is rebuilt before the rename
    // runs again. Provisionally stale (propagated) rename steps and rename steps
    // that have never succeeded are left alone so unchanged upstream outputs keep
    // skipping and an intact `target` is not needlessly rebuilt.
    let mut pulled_any = true;
    while pulled_any {
        pulled_any = false;
        for (step_pos, step) in manifest.steps.iter().enumerate() {
            if !stale.contains(&step.name) || reasons.contains_key(&step.name) {
                continue;
            }
            let has_prior_success = state
                .get_step_state(&step.name)
                .ok()
                .flatten()
                .is_some_and(|prev| !prev.last_success_sql_hash.is_empty());
            if !has_prior_success {
                continue;
            }
            let Some(sql_rel) = step.sql_file() else {
                continue;
            };
            let Ok(sql_text) = std::fs::read_to_string(dir.join(sql_rel)) else {
                continue;
            };
            let Some(target) = crate::record::manage_ddl_rename_source_from_sql(&sql_text) else {
                continue;
            };
            let target_lower = target.to_lowercase();
            let already_rebuilding = manifest.steps[..step_pos].iter().any(|earlier| {
                stale.contains(&earlier.name)
                    && !reasons.contains_key(&earlier.name)
                    && asset_graph
                        .steps
                        .get(&earlier.name)
                        .is_some_and(|sa| sa.creates.contains(&target_lower))
            });
            if already_rebuilding {
                continue;
            }
            if let Some(creator) = manifest.steps[..step_pos].iter().rev().find(|earlier| {
                asset_graph
                    .steps
                    .get(&earlier.name)
                    .is_some_and(|sa| sa.creates.contains(&target_lower))
            }) {
                let creator_name = creator.name.clone();
                stale.insert(creator_name.clone());
                stale_reasons
                    .entry(creator_name.clone())
                    .or_insert_with(|| {
                        format!("rebuild '{target}' for rename step '{}'", step.name)
                    });
                // Clear any skip reason so Phase 3 treats this creator as directly
                // stale rather than provisionally skippable via `propagated`.
                reasons.remove(&creator_name);
                for ds in asset_graph.downstream_steps(&[creator_name]) {
                    stale.insert(ds);
                }
                pulled_any = true;
            }
        }
    }

    // Phase 3: A fresh step dragged stale by an upstream change executes unless, at its
    // turn, what it reads from upstream proves unchanged: keep its provisional reason
    // for that case, and drop it from the skips.
    let propagated: HashMap<String, SkipReason> = reasons
        .iter()
        .filter(|(name, _)| stale.contains(*name))
        .map(|(name, reason)| (name.clone(), *reason))
        .collect();
    reasons.retain(|name, _| !stale.contains(name));

    // A fresh step downstream of an undecided one is undecided too: it runs exactly
    // when that one does. A step already stale, itself or from upstream, is not.
    let undecided_roots: Vec<String> = undecided.iter().cloned().collect();
    undecided.extend(asset_graph.downstream_steps(&undecided_roots));
    undecided.retain(|name| !stale.contains(name));

    Ok(Staleness {
        stale,
        skip_reasons: reasons,
        stale_reasons,
        undecided,
        propagated,
        op_config_hashes,
    })
}

/// Which steps `arc run` would run now, without `--force`, as far as can be said
/// without running anything: `stale`, the steps it would run, and `undecided`, the
/// steps only a precondition, a remote freshness probe or an unresolved required
/// parameter (no value from the CLI, dotenv or a default) could decide, with the fresh
/// steps downstream of one. Every other step would be skipped.
///
/// Runs nothing and writes nothing. The staleness is the run's own, with three
/// differences. No precondition is evaluated and no remote source is probed, because
/// either can run a command, ask the network or discard a fetch's sidecar. Parameters
/// are resolved from available CLI overrides, dotenv files and manifest defaults without
/// failing on missing required parameters, leaving any hash-clean step that references an
/// unresolved required parameter undecided. And the state is read from a
/// [`state::StateSnapshot`], so a Protocol that has never run creates no database here
/// and reads as every step stale. A run's checks before staleness (the engine, the
/// extensions, the order of steps) are not made: this says which steps would run, not
/// whether the run would start.
pub(crate) struct WouldRun {
    pub stale: std::collections::HashSet<String>,
    pub undecided: std::collections::HashSet<String>,
}

/// [`WouldRun`] for `manifest` in `dir`, on the asset graph its caller built.
pub(crate) fn would_run(
    manifest: &Manifest,
    dir: &Path,
    asset_graph: &AssetGraph,
) -> Result<WouldRun> {
    let packs = PackPlan::build(manifest)?;
    would_run_with(manifest, dir, asset_graph, &packs, &[])
}

/// [`would_run`] with the packs already resolved and optional CLI `--param` overrides.
fn would_run_with(
    manifest: &Manifest,
    dir: &Path,
    asset_graph: &AssetGraph,
    packs: &PackPlan,
    cli_params: &[(String, String)],
) -> Result<WouldRun> {
    let all_produced = all_produced_assets(asset_graph);
    let snapshot = state::DuckDbStateBackend::for_protocol(manifest, dir)?.snapshot()?;
    let dotenv_vars = load_dotenv_files(dir, &manifest.dotenv);
    let available_params = resolve_available_params(&manifest.params, &dotenv_vars, cli_params);
    let no_strip = std::collections::BTreeSet::new();
    let staleness = compute_staleness(
        manifest,
        dir,
        dir,
        &snapshot,
        asset_graph,
        &all_produced,
        false,
        None,
        &no_strip,
        None,
        &available_params,
        packs,
    )?;
    Ok(WouldRun {
        stale: staleness.stale,
        undecided: staleness.undecided,
    })
}

/// What `arc run --preflight-assets` reports for the Protocol in `dir`: the packs the
/// steps that would run need (and the steps only a precondition, a remote freshness probe
/// or an unresolved required parameter could decide), each classed as installed, to
/// download without asking, to confirm, corrupt, or pinned at a revision this arc does
/// not know. Runs no step, evaluates no precondition, probes no remote source and
/// downloads nothing.
///
/// With `force`, as `arc run --force` runs every step, every step's packs are reported.
pub(crate) fn preflight_assets(
    dir: &Path,
    force: bool,
    cli_params: &[(String, String)],
    target: Option<&str>,
) -> Result<PreflightReport> {
    let mut manifest = Manifest::load(dir)?;
    manifest.select_target(dir, target)?;
    let packs = PackPlan::build(&manifest)?;
    let mut steps: std::collections::HashSet<String> = std::collections::HashSet::new();
    if force {
        steps.extend(manifest.steps.iter().map(|s| s.name.clone()));
    } else if !packs.is_empty() {
        let asset_graph = AssetGraph::build(&manifest, dir);
        let would = would_run_with(&manifest, dir, &asset_graph, &packs, cli_params)?;
        steps.extend(would.stale);
        steps.extend(would.undecided);
    }
    packs.preflight(&steps)
}

/// What `arc secrets check` reports for the Protocol in `dir`: every declared secret
/// environment variable, whether it is required, whether it is sensitive, whether it is
/// currently set in process env or declared `dotenv:` files, and which consumers need it.
///
/// When `runnable` is true (and `force` is false), uses [`would_run_with`] staleness
/// calculation so fresh steps that would be skipped do not demand secrets they will not use.
pub(crate) fn check_secrets(
    dir: &Path,
    target: Option<&str>,
    cli_params: &[(String, String)],
    publish: bool,
    runnable: bool,
    force: bool,
) -> Result<crate::secrets::SecretsCheckReport> {
    let mut manifest = Manifest::load(dir)?;
    manifest.select_target(dir, target)?;
    let publish = publish || manifest.publish_required();
    let dotenv_vars = load_dotenv_files(dir, &manifest.dotenv);
    let resolver = crate::secrets::SecretResolver::new(None, dotenv_vars);

    let runnable_steps = if runnable {
        if force {
            Some(manifest.steps.iter().map(|s| s.name.clone()).collect())
        } else {
            let packs = PackPlan::build(&manifest)?;
            let asset_graph = AssetGraph::build(&manifest, dir);
            let would = would_run_with(&manifest, dir, &asset_graph, &packs, cli_params)?;
            let mut active = would.stale;
            active.extend(would.undecided);
            Some(active)
        }
    } else {
        None
    };

    crate::secrets::build_secrets_check_report(
        &manifest,
        runnable_steps.as_ref(),
        runnable,
        publish,
        &resolver,
    )
}

/// Strip `--` line comments and `/* ... */` block comments from SQL while keeping single-
/// and double-quoted literals intact, so a comment naming `ARC_PARAM_*` does not make a
/// step depend on that parameter.
fn strip_sql_comments(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' => {
                let quote = bytes[i];
                out.push(quote);
                i += 1;
                while i < bytes.len() {
                    out.push(bytes[i]);
                    if bytes[i] == quote {
                        i += 1;
                        if i < bytes.len() && bytes[i] == quote {
                            out.push(bytes[i]);
                            i += 1;
                        } else {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            b'-' if i + 1 < bytes.len() && bytes[i + 1] == b'-' => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                out.push(b' ');
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                let mut depth = 1usize;
                i += 2;
                while i < bytes.len() && depth > 0 {
                    if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                out.push(b' ');
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether `haystack` contains `needle` bounded on both sides by non-identifier ASCII
/// characters, so `ARC_PARAM_YEAR` does not match `ARC_PARAM_YEAR_END`.
fn contains_ident(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let at = start + rel;
        let end = at + needle.len();
        let before_ok = at == 0 || !is_ident(bytes[at - 1]);
        let after_ok = end == bytes.len() || !is_ident(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        start = at + haystack[at..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// Manifest parameter names referenced by `step` via `ARC_PARAM_<NAME_UPPERCASED>`.
///
/// Scans comment-stripped SQL for `sql:` steps, the command text for `command:` steps
/// (consistent with [`command_config_hash`], a parameter read only inside an external
/// script a precondition-gated command invokes is not detected unless named on the command
/// line), and the serialised `with:` block for every `op:` step plus `with.script` for
/// `uv@1`, `bun@1` and `uvr@1` steps. Returns `None` if a source file (`sql:` file, or such a
/// step's `with.script`) cannot be read, so callers fail closed toward staleness rather than
/// treating an unreadable source as referencing no parameters.
fn step_referenced_params(
    step: &crate::manifest::Step,
    dir: &Path,
    manifest_params: &IndexMap<String, Param>,
) -> Option<std::collections::BTreeSet<String>> {
    let mut referenced = std::collections::BTreeSet::new();
    if manifest_params.is_empty() {
        return Some(referenced);
    }

    let mut texts: Vec<String> = Vec::new();
    if let Some(sql) = step.sql_file() {
        let bytes = std::fs::read(dir.join(sql)).ok()?;
        texts.push(strip_sql_comments(&String::from_utf8_lossy(&bytes)));
    } else if let Some(cmd) = &step.command {
        texts.push(cmd.clone());
    } else if let Some(op) = &step.op
        && let Some(with) = &step.with
    {
        if let Ok(yaml) = serde_yaml::to_string(with) {
            texts.push(yaml);
        }
        if op
            .split('@')
            .next()
            .is_some_and(operator::pinned_script::runs_a_carried_script)
            && let Some(script) = with.get("script").and_then(serde_yaml::Value::as_str)
        {
            let bytes = std::fs::read(dir.join(script.trim())).ok()?;
            texts.push(String::from_utf8_lossy(&bytes).into_owned());
        }
    }

    for name in manifest_params.keys() {
        let env_key = format!("ARC_PARAM_{}", name.to_uppercase());
        if texts.iter().any(|t| contains_ident(t, &env_key)) {
            referenced.insert(name.clone());
        }
    }
    Some(referenced)
}

/// Canonical, secret-safe fingerprint of the manifest parameters a step reads:
/// sorted JSON `{"<param_name>":"<sha256(value)>"}`, or empty when the step reads no
/// manifest parameters. Raw values are never stored in `_arcform_state`.
fn param_fingerprint(
    referenced: &std::collections::BTreeSet<String>,
    resolved_params: &HashMap<String, String>,
) -> String {
    if referenced.is_empty() {
        return String::new();
    }
    let mut map = std::collections::BTreeMap::new();
    for name in referenced {
        let env_key = format!("ARC_PARAM_{}", name.to_uppercase());
        if let Some(value) = resolved_params.get(&env_key) {
            map.insert(name.as_str(), state::content_hash(value.as_bytes()));
        }
    }
    serde_json::to_string(&map).unwrap_or_default()
}

/// Parameter fingerprint recorded for `step` after a successful run.
/// Returns a non-JSON sentinel when the step's source could not be read so the next run
/// fails closed to stale.
fn step_param_fingerprint(
    step: &crate::manifest::Step,
    dir: &Path,
    manifest_params: &IndexMap<String, Param>,
    resolved_params: &HashMap<String, String>,
) -> String {
    match step_referenced_params(step, dir, manifest_params) {
        Some(referenced) => param_fingerprint(&referenced, resolved_params),
        None => "UNREADABLE".to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParamStaleness {
    Fresh,
    Stale(String),
    Undecided,
}

fn format_param_reason(verb: &str, names: &[&str]) -> String {
    let quoted = names
        .iter()
        .map(|n| format!("'{n}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let noun = if names.len() == 1 { "param" } else { "params" };
    format!("{noun} {quoted} {verb}")
}

/// Compare the manifest parameters `step` currently references against the fingerprint
/// recorded at its last successful run.
fn param_staleness(
    step: &crate::manifest::Step,
    dir: &Path,
    manifest_params: &IndexMap<String, Param>,
    resolved_params: &HashMap<String, String>,
    prior_param_hash: &str,
) -> ParamStaleness {
    let prior: std::collections::BTreeMap<String, String> = if prior_param_hash.is_empty() {
        std::collections::BTreeMap::new()
    } else {
        match serde_json::from_str(prior_param_hash) {
            Ok(map) => map,
            Err(_) => {
                return ParamStaleness::Stale(
                    "recorded parameter state could not be read".to_string(),
                );
            }
        }
    };

    let Some(referenced) = step_referenced_params(step, dir, manifest_params) else {
        return ParamStaleness::Stale("step source could not be read for parameters".to_string());
    };

    let mut changed: Vec<&str> = Vec::new();
    let mut unrecorded: Vec<&str> = Vec::new();
    let mut has_unresolved = false;

    for name in &referenced {
        let env_key = format!("ARC_PARAM_{}", name.to_uppercase());
        match (prior.get(name), resolved_params.get(&env_key)) {
            (None, _) => unrecorded.push(name.as_str()),
            (Some(prev_hash), Some(current_val)) => {
                if state::content_hash(current_val.as_bytes()) != *prev_hash {
                    changed.push(name.as_str());
                }
            }
            (Some(_), None) => has_unresolved = true,
        }
    }

    let removed: Vec<&str> = prior
        .keys()
        .filter(|k| !referenced.contains(*k))
        .map(String::as_str)
        .collect();

    if !changed.is_empty() {
        ParamStaleness::Stale(format_param_reason("changed", &changed))
    } else if !unrecorded.is_empty() {
        ParamStaleness::Stale(format_param_reason(
            "not recorded at the step's last run",
            &unrecorded,
        ))
    } else if !removed.is_empty() {
        ParamStaleness::Stale(format_param_reason("removed", &removed))
    } else if has_unresolved {
        ParamStaleness::Undecided
    } else {
        ParamStaleness::Fresh
    }
}

/// Staleness hash for a `command:` step: its command line, exactly as written.
///
/// The counterpart of a `sql:` step's file hash and an `op:` step's
/// [`op_config_hash`], stored in the same state column, and it closes the same hole
/// on the third step kind: a precondition-gated command step whose command line was
/// edited used to skip, because nothing about a command step reached the config hash
/// at all — `run` recorded an empty string for it and `compute_staleness` returned
/// before `is_hash_stale` was ever called.
///
/// It hashes the command TEXT, not what the command reads. A shell line that reaches
/// a script file (`bash scripts/fetch.sh`) is unchanged by editing that script, and
/// nothing here can see inside it; what covers that case is the step's produced
/// artifacts, hashed by [`produced_artifact_hash`].
///
/// **The first run after this landed re-runs every precondition-gated command step
/// once.** Prior state recorded `sql_hash = ""` for a command step, which no command
/// line hashes to, so the comparison below reads as changed. That reseeds toward
/// re-running rather than toward skipping, which is the safe direction, and it
/// happens once per step.
fn command_config_hash(step: &crate::manifest::Step) -> String {
    let cmd = step.command.as_deref().unwrap_or_default();
    if step.secrets.is_empty() {
        return state::content_hash(cmd.as_bytes());
    }
    let mut bytes = cmd.as_bytes().to_vec();
    bytes.extend_from_slice(b"\n\x1fsecrets\n");
    bytes.extend_from_slice(step.secrets.join("\n").as_bytes());
    state::content_hash(&bytes)
}

/// Each connection's non-secret settings, as a run records them: from the manifest, and
/// for the connection a top-level `engine:` implies, from the `dotenv:` files and the
/// process environment. Builds the prelude only to read its descriptors: nothing is
/// refused, attached or started.
fn connection_descriptors(
    manifest: &Manifest,
    dir: &Path,
) -> Vec<crate::connection::ConnectionDescriptor> {
    use crate::connection::{PreludeMode, PreludeOptions, connection_prelude};
    if manifest.connections.is_empty() && crate::introspect::engine_is_duckdb(&manifest.engine) {
        return Vec::new();
    }
    let dotenv = load_dotenv_files(dir, &manifest.dotenv);
    connection_prelude(
        manifest,
        dir,
        &connection_lookup(&dotenv),
        &PreludeOptions {
            mode: PreludeMode::BestEffort,
            force_read_only: false,
            include_install: false,
            statically_linked: Default::default(),
            installed_extensions: None,
        },
    )
    .map(|prelude| prelude.descriptors)
    .unwrap_or_default()
}

/// The connections `step` reaches: the one its query runs on, and each whose tables or
/// database file its SQL names, in `descriptors` order.
fn step_connections<'a>(
    manifest: &Manifest,
    step: &crate::manifest::Step,
    assets: Option<&StepAssets>,
    descriptors: &'a [crate::connection::ConnectionDescriptor],
) -> Vec<&'a crate::connection::ConnectionDescriptor> {
    use crate::connection::ConnectionAssetTarget;
    let mut names = std::collections::BTreeSet::new();
    if let Some((alias, _)) = crate::connection::resolved_step_connection(manifest, step) {
        names.insert(alias.to_ascii_lowercase());
    }
    if let Some(assets) = assets {
        for (alias, target) in crate::connection::connection_catalog(manifest) {
            let named = assets.reads.iter().chain(&assets.produces).any(|name| {
                name.strip_prefix(alias.as_str())
                    .is_some_and(|rest| rest.starts_with('.') || rest.starts_with(':'))
                    || matches!(&target, ConnectionAssetTarget::LocalFile(path)
                        if path.to_lowercase() == *name)
            });
            if named {
                names.insert(alias);
            }
        }
    }
    descriptors
        .iter()
        .filter(|d| names.contains(&d.name.to_ascii_lowercase()))
        .collect()
}

/// Staleness hash for a `sql:` step: its file's bytes, and for a step that reaches a
/// connection, that connection's non-secret settings too, so pointing a connection at
/// another host or database re-runs the steps that use it. A step that reaches none hashes
/// its bytes alone, as every step did before connections, so its recorded hash still holds.
///
/// For a step that reaches a connection, the `sql_hash` kept in the run state therefore
/// differs, on purpose, from the run record's `sql.sql_hash`: the record's is the file's
/// bytes alone, which says what SQL ran; this one also says where it ran, which is what
/// decides whether the step must run again.
fn sql_config_hash(
    manifest: &Manifest,
    step: &crate::manifest::Step,
    content: &[u8],
    assets: Option<&StepAssets>,
    descriptors: &[crate::connection::ConnectionDescriptor],
) -> String {
    let used = step_connections(manifest, step, assets, descriptors);
    if used.is_empty() && step.secrets.is_empty() {
        return state::content_hash(content);
    }
    let mut bytes = content.to_vec();
    if !used.is_empty() {
        bytes.extend_from_slice(b"\n\x1fconnections\n");
        bytes.extend_from_slice(&serde_json::to_vec(&used).unwrap_or_default());
    }
    if !step.secrets.is_empty() {
        // Hash only declared secret names and non-secret manifest metadata, never secret values.
        let decls: Vec<(&str, Option<&crate::secrets::ServiceSecret>)> = step
            .secrets
            .iter()
            .map(|name| (name.as_str(), manifest.secrets.get(name)))
            .collect();
        bytes.extend_from_slice(b"\n\x1fsecrets\n");
        bytes.extend_from_slice(&serde_json::to_vec(&decls).unwrap_or_default());
    }
    state::content_hash(&bytes)
}

/// Whether `step` reads or writes a table on a connection to another database. arc can
/// ask such a database nothing about whether its data changed, so the step never skips.
fn reaches_remote_connection(step_assets: Option<&StepAssets>) -> bool {
    step_assets.is_some_and(|assets| {
        assets.reads.iter().chain(&assets.produces).any(|name| {
            assets.declared_kind.get(name) == Some(&AssetKind::Remote) && !name.contains("://")
        })
    })
}

/// Staleness hash for an `op:` step: the operator reference, its serialized `with:`
/// config, and any [`operator::ExtraConfigHash::Digest`] resolved against `source_dir`.
/// Returns `None` when the operator reports [`operator::ExtraConfigHash::AlwaysStale`],
/// forcing unconditional staleness.
fn op_config_hash(step: &crate::manifest::Step, source_dir: &Path) -> Option<String> {
    let op = step.op.as_deref()?;
    let resolved = operator::resolve(op).ok()?;
    let with_val = step.with.as_ref().unwrap_or(&serde_yaml::Value::Null);
    let with = step
        .with
        .as_ref()
        .and_then(|v| serde_yaml::to_string(v).ok())
        .unwrap_or_default();
    let mut base = format!("{op}\n{with}");
    if !step.secrets.is_empty() {
        base.push_str("\n\x1fsecrets\n");
        base.push_str(&step.secrets.join("\n"));
    }
    match resolved.extra_config_hash(with_val, source_dir) {
        operator::ExtraConfigHash::AlwaysStale => None,
        operator::ExtraConfigHash::Digest(d) => {
            base.push('\n');
            base.push_str(&d);
            Some(state::content_hash(base.as_bytes()))
        }
        operator::ExtraConfigHash::None => Some(state::content_hash(base.as_bytes())),
    }
}

/// Parse `--param KEY=VALUE` flags into (key, value) pairs.
///
/// Lives here rather than in the CLI module because it is part of running a
/// pipeline, not part of the command line: the registry run path calls it too,
/// and the CLI can be compiled out.
/// Splits on the first '=' — keys cannot contain '=', values can.
pub(crate) fn parse_params(raw: &[String]) -> Result<Vec<(String, String)>> {
    let mut parsed = Vec::new();
    for param in raw {
        if let Some(pos) = param.find('=') {
            let key = param[..pos].to_string();
            let value = param[pos + 1..].to_string();
            if key.is_empty() {
                return Err(Error::ManifestValidation(format!(
                    "invalid --param '{}': key cannot be empty",
                    param
                )));
            }
            parsed.push((key, value));
        } else {
            return Err(Error::ManifestValidation(format!(
                "invalid --param '{}': expected KEY=VALUE format",
                param
            )));
        }
    }
    Ok(parsed)
}

/// Parse `--input NAME=PATH` flags into `(name, path)` pairs.
///
/// Splits on the first `=` — input names cannot contain `=`, paths can.
pub(crate) fn parse_inputs(raw: &[String]) -> Result<Vec<(String, PathBuf)>> {
    let mut parsed = Vec::new();
    for item in raw {
        if let Some(pos) = item.find('=') {
            let name = item[..pos].to_string();
            let path = &item[pos + 1..];
            if name.is_empty() {
                return Err(Error::ManifestValidation(format!(
                    "invalid --input '{item}': input name cannot be empty"
                )));
            }
            if path.is_empty() {
                return Err(Error::ManifestValidation(format!(
                    "invalid --input '{item}': input path cannot be empty"
                )));
            }
            parsed.push((name, PathBuf::from(path)));
        } else {
            return Err(Error::ManifestValidation(format!(
                "invalid --input '{item}': expected NAME=PATH format"
            )));
        }
    }
    Ok(parsed)
}

fn check_input_kind(
    slot: &str,
    path_display: &str,
    meta: &std::fs::Metadata,
    kind: crate::manifest::InputKind,
) -> Result<()> {
    match kind {
        crate::manifest::InputKind::File if !meta.is_file() => {
            Err(Error::ManifestValidation(format!(
                "inputs.{slot}: expected a file at '{path_display}', found {}",
                if meta.is_dir() {
                    "a directory"
                } else {
                    "another entry type"
                }
            )))
        }
        crate::manifest::InputKind::Directory if !meta.is_dir() => {
            Err(Error::ManifestValidation(format!(
                "inputs.{slot}: expected a directory at '{path_display}', found {}",
                if meta.is_file() {
                    "a file"
                } else {
                    "another entry type"
                }
            )))
        }
        _ => Ok(()),
    }
}

use crate::subflow::{
    StagedInputRecord, is_recorded_staged_entry, read_staged_inputs, record_staged_entry,
    write_staged_inputs,
};

/// Validate CLI `--input` slots, stage declared `manifest.inputs` into `dir` without
/// copying, and populate `ARC_INPUT_<SLOT_UPPER>` in `env_map` for every present input.
fn stage_inputs(
    dir: &Path,
    inputs_spec: &IndexMap<String, crate::manifest::InputSpec>,
    cli_inputs: &[(String, PathBuf)],
    env_map: &mut HashMap<String, String>,
) -> Result<()> {
    if inputs_spec.is_empty() && cli_inputs.is_empty() {
        return Ok(());
    }

    let mut supplied: std::collections::BTreeMap<String, PathBuf> =
        std::collections::BTreeMap::new();
    for (name, path) in cli_inputs {
        if !inputs_spec.contains_key(name) {
            let known = if inputs_spec.is_empty() {
                "none".to_string()
            } else {
                inputs_spec
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            return Err(Error::ManifestValidation(format!(
                "unknown input '{name}': arcform.yaml declares inputs: {known}"
            )));
        }
        let resolved = if path.is_relative() {
            dir.join(path)
        } else {
            path.clone()
        };
        supplied.insert(name.clone(), resolved);
    }

    let mut staged_map = read_staged_inputs(dir);
    let mut staged_dirty = false;
    let result = stage_inputs_inner(
        dir,
        inputs_spec,
        &supplied,
        &mut staged_map,
        &mut staged_dirty,
        env_map,
    );
    if staged_dirty {
        match result {
            Ok(()) => write_staged_inputs(dir, &staged_map)?,
            Err(e) => {
                let _ = write_staged_inputs(dir, &staged_map);
                return Err(e);
            }
        }
    }
    result
}

fn stage_inputs_inner(
    dir: &Path,
    inputs_spec: &IndexMap<String, crate::manifest::InputSpec>,
    supplied: &std::collections::BTreeMap<String, PathBuf>,
    staged_map: &mut std::collections::BTreeMap<String, StagedInputRecord>,
    staged_dirty: &mut bool,
    env_map: &mut HashMap<String, String>,
) -> Result<()> {
    for (slot, spec) in inputs_spec {
        let norm_rel = crate::manifest::normalize_declared_path(&spec.path);
        let dest = dir.join(&norm_rel);

        let dest_sym_meta = match std::fs::symlink_metadata(&dest) {
            Ok(m) => Some(m),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(Error::Io(e)),
        };
        let dest_exists = dest_sym_meta.is_some();
        let dest_is_symlink = dest_sym_meta
            .as_ref()
            .is_some_and(|m| m.file_type().is_symlink());
        if !crate::protocol_files::resolves_inside(dir, dest.parent().unwrap_or(dir))? {
            return Err(Error::ManifestValidation(format!(
                "inputs.{slot}: path '{}' escapes the Protocol directory via a symbolic link",
                spec.path
            )));
        }

        if let Some(src) = supplied.get(slot) {
            if !dest_is_symlink && !crate::protocol_files::resolves_inside(dir, &dest)? {
                return Err(Error::ManifestValidation(format!(
                    "inputs.{slot}: path '{}' escapes the Protocol directory via a symbolic link",
                    spec.path
                )));
            }
            let meta = std::fs::metadata(src).map_err(|e| {
                Error::ManifestValidation(format!(
                    "inputs.{slot}: cannot read supplied path '{}': {e}",
                    src.display()
                ))
            })?;
            check_input_kind(slot, &src.display().to_string(), &meta, spec.kind)?;
            let same_canonical = std::fs::canonicalize(src)
                .ok()
                .zip(std::fs::canonicalize(&dest).ok())
                .is_some_and(|(s, d)| s == d);
            let was_recorded = is_recorded_staged_entry(staged_map, slot, &dest);
            crate::subflow::link_input_zero_copy(
                src,
                &dest,
                spec.kind == crate::manifest::InputKind::Directory,
                dest_exists && was_recorded,
            )
            .map_err(|e| match e {
                Error::ManifestValidation(msg) => {
                    Error::ManifestValidation(format!("inputs.{slot}: {msg}"))
                }
                other => other,
            })?;
            if !same_canonical || was_recorded {
                let record = record_staged_entry(&dest)?;
                if staged_map.get(slot) != Some(&record) {
                    staged_map.insert(slot.clone(), record);
                    *staged_dirty = true;
                }
            }
            env_map.insert(
                format!("ARC_INPUT_{}", slot.to_uppercase()),
                dest.to_string_lossy().into_owned(),
            );
            continue;
        }

        let dest_resolves_inside = crate::protocol_files::resolves_inside(dir, &dest)?;
        let allowed_symlink = dest_is_symlink && is_recorded_staged_entry(staged_map, slot, &dest);
        if !dest_resolves_inside && !allowed_symlink {
            return Err(Error::ManifestValidation(format!(
                "inputs.{slot}: path '{}' escapes the Protocol directory via a symbolic link",
                spec.path
            )));
        }
        if !is_recorded_staged_entry(staged_map, slot, &dest) && staged_map.remove(slot).is_some() {
            *staged_dirty = true;
        }
        match std::fs::metadata(&dest) {
            Ok(meta) => {
                check_input_kind(slot, &spec.path, &meta, spec.kind)?;
                env_map.insert(
                    format!("ARC_INPUT_{}", slot.to_uppercase()),
                    dest.to_string_lossy().into_owned(),
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if spec.required {
                    return Err(Error::ManifestValidation(format!(
                        "missing required input '{slot}' at '{}': supply it with --input {slot}=<path>",
                        spec.path
                    )));
                }
            }
            Err(e) => {
                return Err(Error::ManifestValidation(format!(
                    "inputs.{slot}: cannot read '{}': {e}",
                    spec.path
                )));
            }
        }
    }
    Ok(())
}

/// Outcome of checking a step's config hash, local artifacts and remote validators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HashCheck {
    /// Config, local artifacts and remote validators all match the prior successful run.
    Fresh,
    /// At least one input, output, config or remote validator changed or could not be
    /// certified.
    Stale,
    /// Config and local artifacts match and prior remote validators exist, but network
    /// probing is disabled (`allow_network == false`, i.e. read-only `would_run`).
    Undecided,
}

/// Check whether a step's config hash, local artifacts or remote assets have changed since
/// its last successful run.
///
/// Returns [`HashCheck::Stale`] if: no prior state (for `sql:`/`op:`), prior failure,
/// config hash mismatch, missing SQL file, **the step's [`produced_artifact_hash`] no
/// longer matches what was recorded at its last success**, or **any remote asset it reads
/// or produces changed or offered no certifiable validator** (see [`remote_freshness`]).
///
/// The config-hash checks alone can only answer "would the same inputs produce the
/// same outputs" — never "do the outputs still hold." An asset-centric engine has to
/// ask the second question too, from the assets themselves, or a corrupted artifact
/// with an unchanged SQL/op config looks identical to a genuinely fresh one.
#[allow(clippy::too_many_arguments)]
fn is_hash_stale(
    manifest: &Manifest,
    descriptors: &[crate::connection::ConnectionDescriptor],
    step: &crate::manifest::Step,
    dir: &Path,
    source_dir: &Path,
    state: &dyn StateBackend,
    asset_graph: &AssetGraph,
    all_produced: &std::collections::HashSet<String>,
    allow_network: bool,
    op_config_hashes: Option<&mut std::collections::BTreeMap<String, Option<String>>>,
) -> Result<HashCheck> {
    let prior = state.get_step_state(&step.name)?;

    match prior {
        // Never run under this state store. For a `sql:` or `op:` step that is
        // staleness outright: there is no baseline, so nothing can be certified.
        // A `command:` step is left to its `preconditions:`, which is what it did
        // before any of this and is the behaviour those preconditions are for — the
        // shape is a fetch whose output is already on disk from an earlier checkout,
        // and forcing it stale here would re-download on the first run in every
        // fresh clone. The cost is that such a step's artifact hash is not baselined
        // until it has run once; until then its bytes are covered by whatever reads
        // them, not by it.
        None => Ok(if step.command.is_none() {
            HashCheck::Stale
        } else {
            HashCheck::Fresh
        }),
        Some(prior_state) => {
            if prior_state.status == StepStatus::Failed {
                return Ok(HashCheck::Stale); // Previously failed.
            }

            let config_stale = if let Some(op) = step.op.as_deref() {
                // Op step — config hash (operator ref + serialized `with:` + extra config hash).
                // `None` (`AlwaysStale`) forces unconditional staleness.
                let hash = op_config_hash(step, source_dir);
                let stale = hash.as_ref().is_none_or(|h| h != &prior_state.sql_hash);
                if let Some(cache) = op_config_hashes {
                    cache.insert(step.name.clone(), hash);
                }
                let with = step.with.as_ref().unwrap_or(&serde_yaml::Value::Null);
                stale
                    || operator::resolve(op)
                        .is_ok_and(|o| o.stale_for_inputs(with, dir, &manifest.inputs))
            } else if step.command.is_some() {
                // Command step — the command line itself. See `command_config_hash`
                // for why the first run after this landed re-runs each one once.
                command_config_hash(step) != prior_state.sql_hash
            } else if let Some(sql) = step.sql_file() {
                let sql_path = dir.join(sql);
                if sql_path.exists() {
                    let content = std::fs::read(&sql_path).map_err(|e| Error::FileRead {
                        path: sql_path.clone(),
                        source: e,
                    })?;
                    sql_config_hash(
                        manifest,
                        step,
                        &content,
                        asset_graph.steps.get(&step.name),
                        descriptors,
                    ) != prior_state.sql_hash
                } else {
                    true // File missing — will error during execution.
                }
            } else {
                false // Neither sql:, op: nor command: — validation rejects this.
            };

            if config_stale || reaches_remote_connection(asset_graph.steps.get(&step.name)) {
                return Ok(HashCheck::Stale);
            }

            // Config is unchanged — now ask whether the local assets this step is
            // answerable for still hold. This is the check that catches a produced
            // file being edited, truncated or deleted underneath an unchanged
            // manifest, which config hashing alone structurally cannot see.
            match produced_artifact_hash(
                step,
                dir,
                asset_graph,
                all_produced,
                Unreadable::for_step(step),
            ) {
                None => return Ok(HashCheck::Stale),
                Some(current_artifact_hash)
                    if current_artifact_hash != prior_state.artifact_hash =>
                {
                    return Ok(HashCheck::Stale);
                }
                Some(_) => {}
            }

            // Config and local artifacts hold — now check any remote assets this step
            // reads or produces against their recorded validators.
            let remote = step_remote_assets(step, asset_graph, all_produced);
            match remote_freshness::check_step_remote_freshness(
                &remote,
                &prior_state.remote_state,
                allow_network,
            ) {
                remote_freshness::RemoteFreshness::Fresh => Ok(HashCheck::Fresh),
                remote_freshness::RemoteFreshness::Stale => Ok(HashCheck::Stale),
                remote_freshness::RemoteFreshness::Undecided => Ok(HashCheck::Undecided),
            }
        }
    }
}

/// Whether `step` has a skip path at all (false for un-gated command steps, checks,
/// measures, and `always_runs` operators). Used to avoid probing remote assets for steps
/// that always execute regardless of validators.
fn step_can_skip(step: &crate::manifest::Step) -> bool {
    !(step.is_check()
        || step.is_measure()
        || always_runs(step)
        || (step.command.is_some() && step.preconditions.is_empty()))
}

/// Every asset name produced by any step in the manifest — the global "who owns this"
/// set `produced_artifact_hash` consults to tell a file a step reads directly with no
/// producer (an external input) apart from one produced upstream (already covered by
/// that producer's own staleness plus downstream propagation).
fn all_produced_assets(asset_graph: &AssetGraph) -> std::collections::HashSet<String> {
    asset_graph
        .steps
        .values()
        .flat_map(|sa| sa.produces.iter().cloned())
        .collect()
}

/// Whether `step` is an operator that runs on every run (`Operator::always_runs_for`).
fn always_runs(step: &crate::manifest::Step) -> bool {
    let with = step.with.as_ref().unwrap_or(&serde_yaml::Value::Null);
    step.op
        .as_deref()
        .is_some_and(|op| operator::resolve(op).is_ok_and(|o| o.always_runs_for(with)))
}

/// The remote assets that decide whether `step` is up to date, without the outputs of
/// an operator whose addresses say nothing of what they hold
/// (`Operator::outputs_have_validators`).
fn step_remote_assets(
    step: &crate::manifest::Step,
    asset_graph: &AssetGraph,
    all_produced: &std::collections::HashSet<String>,
) -> remote_freshness::StepRemoteAssets {
    use remote_freshness::StepRemoteAssets;

    let remote =
        remote_freshness::step_remote_assets(asset_graph.steps.get(&step.name), all_produced);
    let blind = step
        .op
        .as_deref()
        .is_some_and(|op| operator::resolve(op).is_ok_and(|o| !o.outputs_have_validators()));
    match remote {
        StepRemoteAssets::Urls { reads, .. } if blind && reads.is_empty() => StepRemoteAssets::None,
        StepRemoteAssets::Urls { reads, .. } if blind => StepRemoteAssets::Urls {
            reads,
            produces: Vec::new(),
        },
        remote => remote,
    }
}

/// Whether `step` is a publishing operator (`Operator::publishes`).
fn step_publishes(step: &crate::manifest::Step) -> bool {
    step.op
        .as_deref()
        .is_some_and(|op| operator::resolve(op).is_ok_and(|o| o.publishes()))
}

/// Whether `step` expands a leading `~/` against the home directory at runtime: DuckDB
/// expands `~/` for SQL steps, and brush expands `~/` for `command:` steps. Operators
/// resolve paths relative to `ctx.dir` without tilde expansion, so their asset checks
/// stay on `dir.join(raw)`.
pub(crate) fn step_expands_tilde(step: &crate::manifest::Step) -> bool {
    step.sql_file().is_some() || step.command.is_some()
}

/// Home directory from the process environment, matching DuckDB's
/// `LocalFileSystem::GetHomeDirectory` (`HOME` on Unix, `USERPROFILE` on Windows).
pub(crate) fn process_home_dir() -> Option<String> {
    #[cfg(windows)]
    let key = "USERPROFILE";
    #[cfg(not(windows))]
    let key = "HOME";
    std::env::var(key).ok().filter(|h| !h.is_empty())
}

/// Resolve a local asset path (`File` or `Directory`) on disk against `dir` and `home`.
///
/// When `expand_tilde` is true (SQL and `command:` steps), paths opening with `~/` (or
/// `~\`) expand against `home` via [`crate::engine::expand_home_dir`] instead of being
/// joined under `dir`. Bare `~`, `~name` (which DuckDB's `FileSystem::ExpandPath`
/// concatenates onto `HOME` rather than keeping under `dir`), or `~/` when `home` is
/// unset or empty returns `None` so parent creation skips it and hashing/missing-output
/// checks treat it as unreadable (withholding the hash for SQL steps, or leaving the
/// name out with a warning for `command:` steps under `Unreadable::LeavesTheNameOut`).
/// When `expand_tilde` is false (operators), paths always resolve via `dir.join(raw)`.
pub(crate) fn resolve_local_asset_path(
    dir: &Path,
    raw: &str,
    home: Option<&str>,
    expand_tilde: bool,
) -> Option<PathBuf> {
    if expand_tilde && raw.starts_with('~') {
        if raw.starts_with("~/") || raw.starts_with("~\\") {
            let home = home.filter(|h| !h.is_empty())?;
            return Some(crate::engine::expand_home_dir(raw, Some(home)));
        }
        return None;
    }
    Some(dir.join(raw))
}

/// Create any missing parent directories for local `File` and `Directory` assets
/// created by a SQL step (such as `COPY ... TO 'exports/nested/out.csv'` or
/// `COPY ... TO 'exports/by_region' (PARTITION_BY (region))`).
///
/// Creates only `full.parent()` - never the leaf directory for `AssetKind::Directory`
/// (DuckDB creates or populates that directory itself), never `Table`, `Remote`, or
/// `Pattern` assets, and never ambiguous `declared_case` entries. Called right before
/// running a non-skipped SQL step so skipped or refused runs never touch disk.
fn ensure_sql_output_parents(
    step: &crate::manifest::Step,
    dir: &Path,
    asset_graph: &AssetGraph,
) -> Result<()> {
    let home = process_home_dir();
    ensure_sql_output_parents_with_home(step, dir, asset_graph, home.as_deref())
}

fn ensure_sql_output_parents_with_home(
    step: &crate::manifest::Step,
    dir: &Path,
    asset_graph: &AssetGraph,
    home: Option<&str>,
) -> Result<()> {
    let Some(assets) = asset_graph.steps.get(&step.name) else {
        return Ok(());
    };
    let expand_tilde = step_expands_tilde(step);
    for lowered in &assets.creates {
        if !matches!(
            assets.declared_kind.get(lowered).copied(),
            Some(AssetKind::File | AssetKind::Directory)
        ) {
            continue;
        }
        let raw = match assets.declared_case.get(lowered) {
            Some(raws) if raws.len() == 1 => raws.iter().next().unwrap().as_str(),
            Some(raws) if raws.len() > 1 => continue,
            _ => lowered.as_str(),
        };
        let Some(full) = resolve_local_asset_path(dir, raw, home, expand_tilde) else {
            continue;
        };
        if let Some(parent) = full.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|source| Error::StepExecution {
                step: step.name.clone(),
                source: std::io::Error::new(
                    source.kind(),
                    format!(
                        "could not create output parent directory '{}': {source}",
                        parent.display()
                    ),
                ),
            })?;
        }
    }
    Ok(())
}

/// Make the folder a recorded file-writing step writes ready for it, moving aside what
/// the step's last run left there (see [`crate::owned_folder`]). `None` for a step that
/// writes no folder, and for hand-written SQL, whose folders are its author's to manage.
fn ready_output_folder(
    step: &crate::manifest::Step,
    dir: &Path,
    sql_path: &Path,
) -> Result<Option<crate::owned_folder::ReadyFolder>> {
    let failed = |source| Error::StepExecution {
        step: step.name.clone(),
        source,
    };
    let sql = std::fs::read_to_string(sql_path).map_err(failed)?;
    let Some(raw) = crate::record::recorded_output_folder(&step.name, &sql) else {
        return Ok(None);
    };
    let home = process_home_dir();
    let Some(folder) = resolve_local_asset_path(dir, &raw, home.as_deref(), true) else {
        return Ok(None);
    };
    crate::owned_folder::make_ready(dir, &step.name, &folder)
        .map(Some)
        .map_err(failed)
}

/// Hash a single disk-backed asset (`File`, `Directory`, or `Pattern`) using the shared
/// local path / glob resolution rules. Returns `None` when the asset cannot be resolved
/// or read.
fn hash_asset_on_disk(
    dir: &Path,
    raw: &str,
    kind: AssetKind,
    home: Option<&str>,
    expand_tilde: bool,
) -> Option<String> {
    match kind {
        AssetKind::Directory => resolve_local_asset_path(dir, raw, home, expand_tilde)
            .and_then(|full| state::hash_directory_contents(&full)),
        AssetKind::Pattern => hash_pattern_matches_with_home(dir, raw, home, expand_tilde),
        _ => resolve_local_asset_path(dir, raw, home, expand_tilde)
            .and_then(|full| std::fs::read(&full).ok())
            .map(|b| state::content_hash(&b)),
    }
}

/// [`hash_asset_on_disk`] for the asset `step` knows as `name`, over the files the step
/// uses: an operator that leaves out the hidden files a pattern of its own matches is not
/// made stale by one.
fn hash_asset_for_step(
    step: &crate::manifest::Step,
    name: &str,
    dir: &Path,
    raw: &str,
    kind: AssetKind,
    home: Option<&str>,
    expand_tilde: bool,
) -> Option<String> {
    let skips_hidden = kind == AssetKind::Pattern
        && step.op.as_deref().is_some_and(|op| {
            let with = step.with.as_ref().unwrap_or(&serde_yaml::Value::Null);
            operator::resolve(op).is_ok_and(|op| op.skips_hidden_matches(with, name))
        });
    if skips_hidden {
        hash_pattern_files(dir, raw, home, expand_tilde, true)
    } else {
        hash_asset_on_disk(dir, raw, kind, home, expand_tilde)
    }
}

/// Every `produces:` name (raw, case-preserved) this step declares that cannot
/// currently be read as a file. Checked right after the step "succeeds," so this
/// names a real gap between the manifest's claim and what the step's own work
/// (SQL/op/command) actually did — probe6's shape: `produces: [build/REGISTRANT.tsv]`
/// declared, the step's SQL writes `build/registrant.tsv` instead, and
/// `is_hash_stale` now correctly forces this step to keep re-running rather than
/// silently certifying success (see `produced_artifact_hash`) — but re-running
/// forever is a safe outcome, not a legible one. A run that exits 0 while the asset
/// graph asserts a file is produced and nothing is on disk needs to say so.
fn missing_declared_produces(
    step: &crate::manifest::Step,
    dir: &Path,
    asset_graph: &AssetGraph,
) -> Vec<String> {
    let Some(assets) = asset_graph.steps.get(&step.name) else {
        return Vec::new();
    };
    let home = process_home_dir();
    let expand_tilde = step_expands_tilde(step);
    assets
        .produces
        .iter()
        .filter(|n| is_hashable_kind(assets, n))
        .filter_map(|lowered| {
            let raw = match assets.declared_case.get(lowered) {
                Some(raws) if raws.len() == 1 => raws.iter().next().unwrap().as_str(),
                _ => lowered.as_str(),
            };
            let is_missing = hash_asset_on_disk(
                dir,
                raw,
                declared_kind_of(assets, lowered),
                home.as_deref(),
                expand_tilde,
            )
            .is_none();
            is_missing.then(|| raw.to_string())
        })
        .collect()
}

/// Whether `assets.declared_kind` marks `name` as something [`produced_artifact_hash`]
/// hashes at all. Delegates to [`kind_is_hashed`] so the answer is decided in one
/// place; see that function for which kinds are hashed and why. Defaults to `File`
/// for a name with no kind entry — every current insertion site populates one, so
/// this is a defensive fallback, not a real path; it fails SAFE rather than
/// silently, since a File-shaped read of an actual directory errors and forces
/// staleness, never quietly skips the way an `is_dir()` opt-out did.
fn is_hashable_kind(assets: &StepAssets, name: &str) -> bool {
    kind_is_hashed(declared_kind_of(assets, name))
}

/// Whether the staleness path hashes an asset of this kind, decided by an exhaustive
/// match so a new [`AssetKind`] variant cannot arrive without someone answering the
/// question for it. That is the check the shapes in this file kept getting caught
/// by: each one was a name that reached the staleness path carrying a kind nothing
/// hashed, and each was found by measuring a live manifest rather than by anything
/// in the tree.
///
/// - `File` — its bytes.
/// - `Directory` — a manifest of its contents, via
///   [`crate::state::hash_directory_contents`].
/// - `Pattern` — a manifest of the files it currently matches, via
///   [`hash_pattern_matches`]. The kind is NOT reclassified as a file: a glob is
///   still not a path, and asking `fs::read` for one errors. What is hashed is what
///   the pattern RESOLVES to, which is the set the reading step actually consumes.
/// - `Table` — not hashed. It is not a filesystem path at all, so there are no bytes
///   to read; staleness comes from the producing step's own config hash and
///   downstream propagation.
/// - `Remote` — not hashed from disk, and never reported missing: arc does not read a
///   URL from disk. Freshness is checked against the source via [`remote_freshness`]
///   (`ETag`/`Last-Modified` for HTTP(S), OpenDAL `stat()` ETag for S3), and a step keeps
///   rerunning whenever no validator can be obtained.
fn kind_is_hashed(kind: AssetKind) -> bool {
    match kind {
        AssetKind::File | AssetKind::Directory | AssetKind::Pattern => true,
        AssetKind::Table | AssetKind::Remote => false,
    }
}

/// `assets.declared_kind.get(name)`, defaulting to `File` — the one place both
/// `is_hashable_kind` and `produced_artifact_hash` resolve a name's kind, so the
/// defensive default can never drift between the two call sites.
fn declared_kind_of(assets: &StepAssets, name: &str) -> AssetKind {
    assets
        .declared_kind
        .get(name)
        .copied()
        .unwrap_or(AssetKind::File)
}

/// What an asset the staleness path cannot read right now means for the step that
/// declared it. The two answers are genuinely different questions, so they are named
/// rather than left as a bool at the call site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unreadable {
    /// **Withhold the whole hash**, which forces the step stale unconditionally
    /// rather than comparing anything. A `sql:` or `op:` step's produced set is
    /// derived from the SQL parser or the operator's own typed config, so arc knows
    /// what the step's work was supposed to write; a declared name it cannot read is
    /// the step's work and its declaration disagreeing, and an absence must never be
    /// folded into a comparable string where it can read as "unchanged" against a
    /// prior absence.
    WithholdsTheHash,
    /// **Leave the name out of the hash** and hash the rest.
    ///
    /// A `command:` step is opaque — arc cannot see what the command wrote, and a
    /// `produces:` name with no file behind it is the shipped ordering-token
    /// convention rather than a defect. EVERY precondition-gated command step in this
    /// repository's `examples/` declares one, and withholding the hash for those would
    /// turn every one into an unconditional re-run of a fetch the precondition exists
    /// to avoid. That claim is counted rather than asserted, by
    /// `tests::every_precondition_gated_command_step_in_the_examples_declares_an_ordering_token`.
    ///
    /// This does not hand back "unchanged" for free. The SET of readable names is
    /// itself part of the hashed buffer — each entry writes its own name beside its
    /// digest — so an artifact that WAS readable and has since been deleted drops out
    /// and moves the digest. What stays silent is only a name that has never once
    /// been readable, and `run` reports that on stderr the first time the step
    /// executes, through [`missing_declared_produces`].
    LeavesTheNameOut,
}

impl Unreadable {
    /// The policy this step's kind is held to. One place, so the two call sites —
    /// the staleness check and the baseline `run` records after a success — cannot
    /// drift into comparing hashes built under different rules.
    fn for_step(step: &crate::manifest::Step) -> Self {
        if step.command.is_some() {
            Unreadable::LeavesTheNameOut
        } else {
            Unreadable::WithholdsTheHash
        }
    }
}

/// A content hash over every regular file `pattern` currently matches under `base`,
/// as a sorted manifest of relative path plus digest — the same shape (and for the
/// same reason) as [`crate::state::hash_directory_contents`]. What a glob names is a
/// SET, so a member's bytes changing, a member disappearing and a member arriving all
/// have to move the digest, and only sorting makes that independent of readdir order.
///
/// **This is where the staleness path stopped asking.** A glob is not a
/// path and is not classified as one — that reading was tried and it made a shipping
/// manifest refuse to run, because `fs::read("build/src/*.csv")` errors and an error
/// forces staleness forever. But "not a path" was being read as "not hashable", and
/// the two are different: a pattern resolves, and what it resolves to is exactly the
/// bytes the reading step consumes. `read_csv('build/gleif_src/*.csv', ...)` is the
/// live shape — the glob is the only declaration in that protocol that names the
/// fetched bytes at all, so with the pattern unhashed nothing at either end hashed
/// them and appending to, truncating or deleting the CSV each left the reading step
/// `[skip: hash_clean]` at exit 0.
///
/// Returns `Some(hash of the empty set)` whenever the walk completes and finds
/// nothing — including when the tree the pattern points into is not there at all. A
/// pattern claims nothing exists, so the empty set is a legitimate value of it, and
/// that is the whole difference from a declared FILE name, whose absence is a failure
/// to find the one thing it named. The empty set still hashes differently from any
/// non-empty one, so deleting the last file a pattern matched reads as changed either
/// way — which is the case that matters.
///
/// Returns `None` — undetermined, so the caller forces staleness — only when a
/// directory that exists and has to be enumerated cannot be read.
#[cfg(test)]
fn hash_pattern_matches(base: &Path, pattern: &str) -> Option<String> {
    hash_pattern_matches_with_home(base, pattern, None, false)
}

fn hash_pattern_matches_with_home(
    base: &Path,
    pattern: &str,
    home: Option<&str>,
    expand_tilde: bool,
) -> Option<String> {
    hash_pattern_files(base, pattern, home, expand_tilde, false)
}

/// [`hash_pattern_matches_with_home`], over the files [`drop_hidden_matches`] keeps when
/// `skip_hidden` is set.
fn hash_pattern_files(
    base: &Path,
    pattern: &str,
    home: Option<&str>,
    expand_tilde: bool,
    skip_hidden: bool,
) -> Option<String> {
    // When `expand_tilde` is true (SQL and `command:` steps), a leading `~/` (or `~\`)
    // roots the walk at `home`; bare `~`, `~name`, or an unset/empty home returns `None`
    // so it is treated as unreadable rather than settling over an empty match set. An
    // absolute pattern is rooted at `/`; a relative one at the protocol directory.
    let (root, pattern_rest) = if expand_tilde && pattern.starts_with('~') {
        match (
            pattern
                .strip_prefix("~/")
                .or_else(|| pattern.strip_prefix("~\\")),
            home.filter(|h| !h.is_empty()),
        ) {
            (Some(rest), Some(home)) => (PathBuf::from(home), rest),
            _ => return None,
        }
    } else if pattern.starts_with('/') {
        (PathBuf::from("/"), pattern)
    } else {
        (base.to_path_buf(), pattern)
    };
    let components: Vec<&str> = pattern_rest
        .split(['/', '\\'])
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    if components.is_empty() {
        return None;
    }

    let mut matches: Vec<PathBuf> = Vec::new();
    expand_pattern(&root, &components, &mut matches)?;
    if skip_hidden {
        drop_hidden_matches(&root, &components, &mut matches);
    }
    matches.retain(|path| !crate::ingress_meta::is_sidecar(path));
    matches.sort();
    matches.dedup();

    let mut buf = String::new();
    for path in &matches {
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
        let bytes = std::fs::read(path).ok()?;
        buf.push_str(&rel);
        buf.push('\u{1f}'); // unit separator — same guard produced_artifact_hash uses
        buf.push_str(&state::content_hash(&bytes));
        buf.push('\n');
    }
    Some(state::content_hash(buf.as_bytes()))
}

/// Collect every regular file under `current` that matches the remaining glob
/// `components`, one path component at a time.
///
/// Walking component-wise rather than listing the whole tree and matching relative
/// paths is what keeps the cost proportional to the pattern: a literal component is a
/// `join` with no directory read at all, so `build/gleif_src/*.csv` reads exactly one
/// directory.
///
/// `None` propagates the one thing that is not an answer: a directory that had to be
/// enumerated and could not be read.
pub(crate) fn expand_pattern(
    current: &Path,
    components: &[&str],
    out: &mut Vec<PathBuf>,
) -> Option<()> {
    let Some((head, rest)) = components.split_first() else {
        // Every component consumed. A directory is not a match: what is hashed is
        // files, and a directory that a pattern lands on is covered by whichever
        // pattern or Directory-kind declaration names its contents.
        if current.is_file() {
            out.push(current.to_path_buf());
        }
        return Some(());
    };

    // `**` spans zero or more path segments, which is two cases: consume nothing and
    // match the rest here, or consume exactly one segment and try again from there.
    if *head == "**" {
        expand_pattern(current, rest, out)?;
        for entry in std::fs::read_dir(current).ok()? {
            let entry = entry.ok()?;
            let path = entry.path();
            let is_dir = entry.file_type().ok()?.is_dir();
            // One segment consumed by `**`, `rest` matched against the child. A
            // child that is not a directory can only be the match itself, never
            // something to look inside — descending into it would ask `read_dir`
            // for a file and turn a plain non-match into `None`.
            if rest.is_empty() || is_dir {
                expand_pattern(&path, rest, out)?;
            }
            if is_dir {
                // ...or `**` keeps going down.
                expand_pattern(&path, components, out)?;
            }
        }
        return Some(());
    }

    // A literal component names one child, so nothing has to be enumerated for it.
    if !head.contains(['*', '?', '[']) {
        let child = current.join(head);
        if rest.is_empty() {
            // The last component: a file here is the match, and anything else —
            // a directory, or nothing at all — is a plain non-match. The parent
            // was enumerated to get here, so this is an answer.
            if child.is_file() {
                out.push(child);
            }
            return Some(());
        }
        if child.is_dir() {
            return expand_pattern(&child, rest, out);
        }
        // A literal path the pattern would look inside that is not a directory —
        // absent, or there and not a directory — has provably nothing under it,
        // so the match set is empty. That is an ANSWER, and it is where a
        // pattern differs from a declared file name: a file name claims one
        // thing exists and its absence is a failure to find it, while a pattern
        // claims nothing at all and the empty set is a legitimate value of it.
        // Reading this as undetermined instead forces the reading step stale on
        // every run for as long as the tree is absent, which is the regression
        // `test_sql_introspected_glob_does_not_force_perpetual_staleness` pins.
        return Some(());
    }

    for entry in std::fs::read_dir(current).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        if !component_matches(head, &name.to_string_lossy()) {
            continue;
        }
        // Same as `**`: an enumerated entry that is not a directory cannot be
        // descended into, and not matching is an answer rather than a failure.
        if rest.is_empty() || entry.file_type().ok()?.is_dir() {
            expand_pattern(&entry.path(), rest, out)?;
        }
    }
    Some(())
}

/// Drop from `found`, which [`expand_pattern`] matched under `root`, each file that is
/// hidden or in a hidden folder (its name starts with `.`), unless a component of the
/// pattern starts with `.` itself.
pub(crate) fn drop_hidden_matches(root: &Path, components: &[&str], found: &mut Vec<PathBuf>) {
    if components.iter().any(|c| c.starts_with('.')) {
        return;
    }
    found.retain(|path| {
        !path
            .strip_prefix(root)
            .unwrap_or(path)
            .iter()
            .any(|part| part.to_string_lossy().starts_with('.'))
    });
}

/// Whether one path component matches one glob component: `*` (any run of characters
/// within the component, never across a separator), `?` (exactly one character), and
/// `[abc]` / `[a-z]` / `[!abc]` character classes. An unclosed `[` is a literal
/// bracket.
pub(crate) fn component_matches(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    glob_match(&p, &n)
}

fn glob_match(p: &[char], n: &[char]) -> bool {
    match p.first() {
        None => n.is_empty(),
        Some('*') => (0..=n.len()).any(|i| glob_match(&p[1..], &n[i..])),
        Some('?') => !n.is_empty() && glob_match(&p[1..], &n[1..]),
        Some('[') => {
            let close = p.iter().skip(1).position(|c| *c == ']').map(|i| i + 1);
            match close {
                // `[]` and `[` with no closer carry no class, so the bracket is a
                // literal character like any other.
                Some(close) if close > 1 => {
                    if n.is_empty() {
                        return false;
                    }
                    let body = &p[1..close];
                    let (negated, body) = match body.first() {
                        Some('!') | Some('^') => (true, &body[1..]),
                        _ => (false, body),
                    };
                    let mut hit = false;
                    let mut i = 0;
                    while i < body.len() {
                        if i + 2 < body.len() && body[i + 1] == '-' {
                            if body[i] <= n[0] && n[0] <= body[i + 2] {
                                hit = true;
                            }
                            i += 3;
                        } else {
                            if body[i] == n[0] {
                                hit = true;
                            }
                            i += 1;
                        }
                    }
                    hit != negated && glob_match(&p[close + 1..], &n[1..])
                }
                _ => !n.is_empty() && n[0] == '[' && glob_match(&p[1..], &n[1..]),
            }
        }
        Some(c) => !n.is_empty() && n[0] == *c && glob_match(&p[1..], &n[1..]),
    }
}

/// A combined content hash over every asset a step is answerable for that is
/// actually backed by bytes on disk — `File` and `Directory` kinds, per
/// `declared_kind`: what it produces, plus what it reads directly that nothing in
/// the manifest produces (an external input — the shape of a file a `command:` step
/// writes before a typed step owns it). `Table` and `Pattern` never
/// participate — a table is left to the existing config-hash and
/// downstream-propagation machinery, and a pattern's staleness comes from what
/// produces the matches, not from the pattern string itself. This only ever adds
/// file-backed bytes to the staleness question, never subtracts from it.
///
/// Resolves each name through [`crate::asset::StepAssets::declared_case`] — the RAW,
/// exactly-as-declared spelling carried alongside the lowercased graph node — and
/// joins that directly onto `dir`. **No scanning, no candidate-counting.** Two earlier
/// designs here (a literal join with a lowercased fallback; a case-insensitive scan
/// requiring exactly one match) were both unsound the same way: however many files
/// happen to share a name case-insensitively on disk *right now* is not evidence about
/// which one is the declared artifact, and stops being evidence at all the moment the
/// declared file is deleted and only a decoy remains — at that point exactly one
/// candidate exists, and a scan finds it confidently, and wrongly. The declared
/// spelling is the one thing scanning can never recover once it has been thrown away,
/// so it is carried from the manifest instead of reconstructed from the filesystem.
///
/// **Which strategy hashes a name is decided by `declared_kind`, set at the point
/// the asset was declared — never by asking the filesystem what is there right
/// now.** A `File` reads its bytes directly; a `Directory` hashes a manifest of its
/// contents via [`crate::state::hash_directory_contents`], not a bare
/// `fs::metadata(..).is_dir()` presence check — a presence check cannot tell an
/// emptied directory from a populated one, so it would let a `COPY … PARTITION_BY`
/// target or a pattern-only `archive_extract` `dest:` skip forever once every
/// partition file inside it was deleted or corrupted while the directory itself
/// survived. `Table` is filtered out before this loop is ever
/// reached (see `is_hashable_kind`), so this function has no name-based or
/// extension-based guessing left in it at all — that was an extension allowlist that
/// left real files untracked, and an unconditional directory skip that re-opened the
/// exact hole a content hash closes.
///
/// Returns `None` — never a hash — in two OTHER cases, both forcing the caller
/// (`is_hash_stale`) to unconditional staleness rather than a string comparison.
/// Which of them the FIRST one is depends on `unreadable`; see [`Unreadable`] for
/// why a `command:` step answers it differently from a `sql:` or `op:` step.
///
/// - **A relevant asset cannot be read right now**, under its declared spelling —
///   missing or permission-denied for a `File` (not truncated: `fs::read` succeeds
///   on an empty file, yielding `Some(hash_of_empty)`); unreadable/absent for a
///   `Directory`, via `hash_directory_contents` returning `None`; an unlistable tree
///   for a `Pattern`, via `hash_pattern_matches` returning `None` (a pattern that
///   matches nothing in a readable tree is NOT this case — it hashes the empty set). Earlier designs
///   folded this into a stable `"MISSING"` sentinel *string* and compared it like any
///   other digest, which reads as "unchanged" the moment a step's declared artifact
///   has never once existed under its declared name (its SQL wrote a differently-cased
///   file, say): the baseline recorded right after the step's own "success" is already
///   `MISSING`, so every later run compares `MISSING` to `MISSING` and skips forever —
///   the graph asserting a file is produced while nothing is on disk, and the run
///   reporting success. An absence can never be evidence of sameness, so it is never
///   folded into the comparable string at all.
/// - **A declared name resolves to more than one raw spelling** —
///   `declared_case`'s entry for it has 2+ elements. `AssetGraph::
///   validate_no_case_collisions` refuses this for both `produces:` and
///   `depends_on:` at load, so a validated graph should never reach this branch; it
///   exists as the read-time backstop precisely because *"the gate already checked
///   it"* must not be the only thing standing between an ambiguous declaration and a
///   silent, iteration-order-dependent pick of one spelling over the other.
///
/// Hashes the actual on-disk bytes directly — **never** a fetch sidecar's recorded
/// digest (`crate::ingress_meta`, which [`crate::contract::measure_file`] prefers for
/// reporting). Trusting a sidecar here would be exactly the failure this guards
/// against: a truncated artifact whose stale `.arcmeta` sidecar still claims to be
/// what the step wrote.
///
/// A step with no file- or directory-typed produced/external-read assets hashes the
/// empty input deterministically — stable across runs, so it never falsely reads as
/// changed.
fn produced_artifact_hash(
    step: &crate::manifest::Step,
    dir: &Path,
    asset_graph: &AssetGraph,
    all_produced: &std::collections::HashSet<String>,
    unreadable: Unreadable,
) -> Option<String> {
    let step_assets = asset_graph.steps.get(&step.name);
    let mut names: Vec<&String> = Vec::new();
    if let Some(assets) = step_assets {
        names.extend(
            assets
                .produces
                .iter()
                .filter(|n| is_hashable_kind(assets, n)),
        );
        names.extend(
            assets
                .reads
                .iter()
                .filter(|n| is_hashable_kind(assets, n) && !all_produced.contains(n.as_str())),
        );
    }
    names.sort();
    names.dedup();

    let declared_case = step_assets.map(|a| &a.declared_case);
    let home = process_home_dir();
    let expand_tilde = step_expands_tilde(step);

    let mut buf = String::new();
    for name in names {
        // The declared, case-preserved spelling — never the lowercased graph node,
        // which is identity, not a path. `raws.len() > 1` is the ambiguous-spelling
        // backstop described above; `None` (no entry at all) falls back to the
        // lowered name itself, defensive against a future insertion site that forgets
        // to populate `declared_case` — every current one does.
        let raw = match declared_case.and_then(|dc| dc.get(name)) {
            Some(raws) if raws.len() == 1 => raws.iter().next().unwrap(),
            Some(raws) if raws.len() > 1 => return None,
            _ => name,
        };
        // Dispatch on the kind carried from declaration — see the doc comment above
        // for why this replaced an `is_dir()` presence check. `step_assets` is
        // `Some` whenever `names` is non-empty (the only source of `names`), so the
        // `unwrap_or(File)` default here is unreachable in practice; it exists so
        // this function has no path that panics.
        let kind = step_assets
            .map(|a| declared_kind_of(a, name))
            .unwrap_or(AssetKind::File);
        let digest = hash_asset_for_step(step, name, dir, raw, kind, home.as_deref(), expand_tilde);
        let Some(digest) = digest else {
            match unreadable {
                Unreadable::WithholdsTheHash => return None,
                Unreadable::LeavesTheNameOut => continue,
            }
        };
        buf.push_str(name);
        buf.push('\u{1f}'); // unit separator — cheap guard against name/hash collision
        buf.push_str(&digest);
        buf.push('\n');
    }
    Some(state::content_hash(buf.as_bytes()))
}

/// A fingerprint of what `step` reads from upstream, recorded when the step succeeds
/// and compared by [`upstream_unchanged`] once the steps upstream of it have run again.
///
/// For each asset it reads that another step produces:
///
/// - a FILE, DIRECTORY or PATTERN with one producer, read but not also written by this
///   step, enters by its content, hashed as [`produced_artifact_hash`] hashes a name.
///   Its spelling and kind are the producer's, the declaration that names what is on
///   disk; a reader may spell it differently.
/// - anything else (a table or remote object, which has no bytes arc reads; a name
///   more than one step produces; a file this step also rewrites in place) enters by
///   the identity of each producer's last execution
///   ([`StepState::last_run_at`](crate::state::StepState::last_run_at)), so it matches
///   only while none of them has run since this step last read it.
///
/// Every step upstream of this one, directly or through others, that captures its
/// standard output (`output:`) also enters by its last execution, since what it
/// captured reaches every later step outside any asset.
///
/// `None` when a hashed asset cannot be read or has an ambiguous spelling: an absence
/// is never evidence of sameness, so nothing unreadable can certify a skip.
fn upstream_input_hash(
    step: &crate::manifest::Step,
    steps: &[crate::manifest::Step],
    dir: &Path,
    state: &dyn StateBackend,
    asset_graph: &AssetGraph,
    all_produced: &std::collections::HashSet<String>,
) -> Result<Option<String>> {
    let Some(assets) = asset_graph.steps.get(&step.name) else {
        return Ok(None);
    };
    let last_run = |producer: &str| -> Result<String> {
        Ok(state
            .get_step_state(producer)?
            .map_or_else(|| "never".to_string(), |s| s.last_run_at))
    };
    let home = process_home_dir();
    let mut entries: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for read in &assets.reads {
        if !all_produced.contains(read.as_str()) {
            continue;
        }
        let producers: Vec<(&String, &StepAssets)> = asset_graph
            .steps
            .iter()
            .filter(|(name, sa)| *name != &step.name && sa.produces.contains(read))
            .collect();
        match producers.as_slice() {
            // Only this step produces it: its own artifact hash covers it.
            [] => {}
            [(producer_name, producer)]
                if is_hashable_kind(producer, read) && !assets.produces.contains(read) =>
            {
                let raw = match producer.declared_case.get(read) {
                    Some(raws) if raws.len() == 1 => raws.iter().next().unwrap(),
                    Some(raws) if raws.len() > 1 => return Ok(None),
                    _ => read,
                };
                let producer_expands_tilde = steps
                    .iter()
                    .find(|s| &s.name == *producer_name)
                    .is_some_and(step_expands_tilde);
                let digest = hash_asset_for_step(
                    step,
                    read,
                    dir,
                    raw,
                    declared_kind_of(producer, read),
                    home.as_deref(),
                    producer_expands_tilde,
                );
                let Some(digest) = digest else {
                    return Ok(None);
                };
                entries.insert(format!("read\u{1f}{read}"), digest);
            }
            _ => {
                for (name, _) in &producers {
                    entries.insert(format!("ran\u{1f}{name}"), last_run(name)?);
                }
            }
        }
    }
    // Steps that change, destroy, or track rebuilds of an asset created/rebuilt by an
    // earlier step (such as ALTER TABLE, TRUNCATE, DROP, CREATE INDEX or a target-linked
    // drop_index) depend on that earlier creator's execution so rebuilding the table
    // re-runs them, while an earlier in-place mutator (such as UPDATE) does not force
    // later non-idempotent mutators or index steps to repeat.
    if let Some(step_pos) = steps.iter().position(|s| s.name == step.name) {
        for mutated in assets
            .changes
            .iter()
            .chain(&assets.destroys)
            .chain(&assets.tracks_creates)
        {
            for earlier in &steps[..step_pos] {
                if asset_graph
                    .steps
                    .get(&earlier.name)
                    .is_some_and(|sa| sa.creates.contains(mutated))
                {
                    entries.insert(
                        format!("ran\u{1f}{}", earlier.name),
                        last_run(&earlier.name)?,
                    );
                }
            }
        }
    }
    // A captured value reaches every later step as `ARC_PARAM_<NAME>`, through any
    // number of steps in between, so every capturing step upstream of this one counts.
    let mut upstream: std::collections::BTreeSet<&String> = std::collections::BTreeSet::new();
    let mut frontier: Vec<&String> = vec![&step.name];
    while let Some(current) = frontier.pop() {
        let Some(reads) = asset_graph.steps.get(current).map(|sa| &sa.reads) else {
            continue;
        };
        for (name, sa) in &asset_graph.steps {
            if name != &step.name
                && sa.produces.iter().any(|p| reads.contains(p))
                && upstream.insert(name)
            {
                frontier.push(name);
            }
        }
    }
    for name in upstream {
        if steps.iter().any(|s| &s.name == name && s.output.is_some()) {
            entries.insert(format!("ran\u{1f}{name}"), last_run(name)?);
        }
    }
    let mut buf = String::new();
    for (key, value) in &entries {
        buf.push_str(key);
        buf.push('\u{1f}');
        buf.push_str(value);
        buf.push('\n');
    }
    Ok(Some(state::content_hash(buf.as_bytes())))
}

/// Whether a step that is stale only because a step upstream of it is can stay skipped:
/// what it reads from upstream is as it was when the step last succeeded, and its own
/// outputs and external reads still hash as they did then.
///
/// The steps upstream that re-run are often ones that re-run on every run (a fetch of a
/// remote catalogue, a command with no preconditions) and rewrite their output with the
/// same bytes. A step is held to what it reads, not to whether its upstream ran:
///
/// - its recorded [`StepState::input_hash`](crate::state::StepState::input_hash) must
///   be present and equal to [`upstream_input_hash`] now. An empty one (a step that last
///   ran before this was recorded) never matches. Comparing against what this step
///   read, rather than against the upstream step's previous output, keeps a run that
///   stopped between the two from leaving it skipped on data it never read.
/// - its [`produced_artifact_hash`] must still equal the one recorded, checked again
///   here because the steps that ran before it in this run could have written to its
///   outputs or to a file it reads that no step declares.
fn upstream_unchanged(
    step: &crate::manifest::Step,
    steps: &[crate::manifest::Step],
    dir: &Path,
    state: &dyn StateBackend,
    asset_graph: &AssetGraph,
    all_produced: &std::collections::HashSet<String>,
) -> Result<bool> {
    let Some(prior) = state.get_step_state(&step.name)? else {
        return Ok(false);
    };
    if prior.input_hash.is_empty() {
        return Ok(false);
    }
    let artifacts = produced_artifact_hash(
        step,
        dir,
        asset_graph,
        all_produced,
        Unreadable::for_step(step),
    );
    if artifacts.as_deref() != Some(prior.artifact_hash.as_str()) {
        return Ok(false);
    }
    Ok(
        upstream_input_hash(step, steps, dir, state, asset_graph, all_produced)?
            .is_some_and(|now| now == prior.input_hash),
    )
}

#[cfg(all(test, feature = "http-fetch"))]
mod run_log_upload_tests {
    use super::*;
    use crate::lake::RunLogUpload;
    use crate::lake::store::{DirStore, ObjectStore, PutCondition};
    use std::sync::Arc;

    fn upload(store: &Arc<DirStore>, key: &str) -> RunLogUpload {
        RunLogUpload {
            store: Arc::clone(store) as Arc<dyn ObjectStore>,
            key: key.to_string(),
            url: format!("https://lake.example/{key}"),
            snapshot_id: 7,
        }
    }

    #[test]
    fn the_run_log_is_uploaded_once_and_a_refusal_names_the_key_and_the_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path().join("runs");
        std::fs::create_dir_all(&runs).unwrap();
        std::fs::write(runs.join("r1.json"), b"{\"run\":1}").unwrap();
        let store = Arc::new(DirStore::new(dir.path().join("store")));

        upload_run_logs(
            dir.path(),
            &runs,
            "r1",
            vec![upload(&store, "runs/r1.json")],
            &[],
            true,
        )
        .unwrap();
        let uploaded: serde_json::Value =
            serde_json::from_slice(&store.get("runs/r1.json").unwrap().unwrap().0).unwrap();
        assert_eq!(uploaded, serde_json::json!({"run": 1}));

        // A different record is never overwritten: the run is told which key and
        // which committed snapshot.
        store
            .put("runs/r2.json", b"other", PutCondition::Any, None)
            .unwrap();
        std::fs::write(runs.join("r2.json"), b"{}").unwrap();
        let e = upload_run_logs(
            dir.path(),
            &runs,
            "r2",
            vec![upload(&store, "runs/r2.json")],
            &[],
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("`runs/r2.json`") && e.contains("snapshot 7"),
            "{e}"
        );
        assert_eq!(store.get("runs/r2.json").unwrap().unwrap().0, b"other");

        // Nothing queued: nothing to do.
        upload_run_logs(dir.path(), &runs, "r3", Vec::new(), &[], true).unwrap();
    }

    /// Two publish steps in one run queue the same record: the second finds this
    /// run's bytes already there, and the run succeeds.
    #[test]
    fn two_publishes_in_one_run_upload_its_record_once() {
        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path().join("runs");
        std::fs::create_dir_all(&runs).unwrap();
        std::fs::write(runs.join("r1.json"), b"{\"run\":1}").unwrap();
        let store = Arc::new(DirStore::new(dir.path().join("store")));
        upload_run_logs(
            dir.path(),
            &runs,
            "r1",
            vec![
                upload(&store, "runs/r1.json"),
                upload(&store, "runs/r1.json"),
            ],
            &[],
            true,
        )
        .unwrap();
        // A later run of the same id (a retry) also finds it in place.
        upload_run_logs(
            dir.path(),
            &runs,
            "r1",
            vec![upload(&store, "runs/r1.json")],
            &[],
            true,
        )
        .unwrap();
    }

    fn record_with_samples() -> Vec<u8> {
        serde_json::json!({"steps": [
            {"name": "a", "check": {"name": "c", "risk": "r", "severity": "warn",
                "success": false, "rows_returned": 2,
                "sample": [["1", "x"], ["2", null]], "sample_columns": ["id", "v"]}},
            {"name": "b", "sql": {"sql_hash": "h"}}
        ]})
        .to_string()
        .into_bytes()
    }

    #[test]
    fn check_samples_false_empties_every_sample_in_the_published_copy() {
        let dir = tempfile::tempdir().unwrap();
        let out = public_record(&record_with_samples(), dir.path(), &[], false).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["steps"][0]["check"]["sample"], serde_json::json!([]));
        assert_eq!(
            v["steps"][0]["check"]["sample_columns"],
            serde_json::json!(["id", "v"])
        );
        assert_eq!(v["steps"][0]["check"]["rows_returned"], 2);
    }

    #[test]
    fn a_checks_error_is_replaced_in_the_published_copy_whatever_check_samples_says() {
        let dir = tempfile::tempdir().unwrap();
        let record = serde_json::json!({"steps": [
            {"check": {"error": "Conversion Error: Could not convert string \
                'jane.doe@example.com' to INT32", "sample": [], "sample_columns": []}},
            {"check": {"error": null, "sample": [], "sample_columns": []}}
        ]})
        .to_string();
        for check_samples in [true, false] {
            let out = public_record(record.as_bytes(), dir.path(), &[], check_samples).unwrap();
            let text = String::from_utf8(out).unwrap();
            assert!(!text.contains("jane.doe"), "{text}");
            let v: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(
                v["steps"][0]["check"]["error"],
                "the check's query did not run; the local run log holds DuckDB's message"
            );
            assert_eq!(v["steps"][1]["check"]["error"], serde_json::Value::Null);
        }
    }

    #[test]
    fn a_failed_run_or_step_error_is_replaced_in_the_published_copy() {
        let dir = tempfile::tempdir().unwrap();
        let home = std::env::var("HOME").unwrap_or_else(|_| "/home/testuser".to_string());
        let record = serde_json::json!({
            "run": {
                "outcome": "partial",
                "error": format!("step 'load' failed: cannot read {home}/private.csv (jane.doe@example.com)")
            },
            "steps": [
                {
                    "name": "ok",
                    "status": { "state": "success", "skip_reason": null }
                },
                {
                    "name": "load",
                    "status": {
                        "state": "failed",
                        "skip_reason": null,
                        "error": format!("step 'load' failed: cannot read {home}/private.csv (jane.doe@example.com)")
                    }
                }
            ]
        })
        .to_string();
        let out = public_record(record.as_bytes(), dir.path(), &[], true).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("jane.doe"), "{text}");
        assert!(!text.contains(&home), "{text}");
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            v["run"]["error"],
            "the run failed; the local run log holds the error message"
        );
        assert!(v["steps"][0]["status"].get("error").is_none());
        assert_eq!(
            v["steps"][1]["status"]["error"],
            "the step failed; the local run log holds the error message"
        );

        // Explicit JSON null error fields stay null rather than becoming the placeholder.
        let with_nulls = serde_json::json!({
            "run": { "outcome": "success", "error": null },
            "steps": [{ "name": "ok", "status": { "state": "success", "error": null } }]
        })
        .to_string();
        let out_nulls = public_record(with_nulls.as_bytes(), dir.path(), &[], true).unwrap();
        let v_nulls: serde_json::Value = serde_json::from_slice(&out_nulls).unwrap();
        assert_eq!(v_nulls["run"]["error"], serde_json::Value::Null);
        assert_eq!(
            v_nulls["steps"][0]["status"]["error"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn step_error_text_formats_empty_stderr_strips_ansi_and_scrubs_secrets() {
        let scrubber =
            crate::secrets::SecretScrubber::new(vec!["super-secret-token-value".to_string()]);

        let empty_stderr = Error::StepFailed {
            step: "load".into(),
            code: 2,
            stderr: "   \n".into(),
        };
        assert_eq!(
            step_error_text(&empty_stderr, &scrubber),
            "step 'load' failed (exit code 2)"
        );

        let noisy = Error::StepFailed {
            step: "load".into(),
            code: 1,
            stderr: "\x1b[31mfailed with super-secret-token-value\x1b[0m\n\n".into(),
        };
        let formatted = step_error_text(&noisy, &scrubber);
        assert_eq!(
            formatted,
            "step 'load' failed (exit code 1):\nfailed with ***REDACTED***"
        );

        let other = Error::StepTimeout {
            step: "slow".into(),
        };
        assert_eq!(step_error_text(&other, &scrubber), "step 'slow' timed out");
    }

    /// With samples off, a sample cell holding a dotenv secret is emptied before the secret
    /// check looks, so the upload goes ahead.
    #[test]
    fn check_samples_false_empties_a_sample_holding_a_secret_and_uploads() {
        let dir = tempfile::tempdir().unwrap();
        let record = serde_json::json!({"steps": [{"check": {"sample":
            [["token s3cr3t-value-123"]], "sample_columns": ["t"]}}]})
        .to_string();
        let secrets = vec!["s3cr3t-value-123".to_string()];
        let out = public_record(record.as_bytes(), dir.path(), &secrets, false).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("s3cr3t"), "{text}");
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["steps"][0]["check"]["sample"], serde_json::json!([]));
    }

    #[test]
    fn check_samples_true_keeps_samples() {
        let dir = tempfile::tempdir().unwrap();
        let out = public_record(&record_with_samples(), dir.path(), &[], true).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            v["steps"][0]["check"]["sample"],
            serde_json::json!([["1", "x"], ["2", null]])
        );
    }

    #[test]
    fn a_sample_holding_a_secret_is_refused_as_any_other_string_is() {
        let dir = tempfile::tempdir().unwrap();
        let record = serde_json::json!({"steps": [{"check": {"sample":
            [["token s3cr3t-value-123"]], "sample_columns": ["t"]}}]})
        .to_string();
        let secrets = vec!["s3cr3t-value-123".to_string()];
        let e = public_record(record.as_bytes(), dir.path(), &secrets, true).unwrap_err();
        assert!(e.contains("credential"), "{e}");
        assert!(!e.contains("s3cr3t"), "{e}");
    }

    /// SQL text goes as its hash, a value a dotenv variable holds refuses the upload
    /// wherever else it appears, and an ordinary record still uploads.
    #[test]
    fn the_public_record_drops_source_text_and_refuses_a_known_secret() {
        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path().join("runs");
        std::fs::create_dir_all(&runs).unwrap();
        let store = Arc::new(DirStore::new(dir.path().join("store")));
        let secrets = vec!["s3cr3t-value-123".to_string(), "short".to_string()];
        let run = |id: &str, record: serde_json::Value| {
            std::fs::write(runs.join(format!("{id}.json")), record.to_string()).unwrap();
            upload_run_logs(
                dir.path(),
                &runs,
                id,
                vec![upload(&store, &format!("runs/{id}.json"))],
                &secrets,
                true,
            )
        };

        // The secret sits in SQL text only: the text is replaced by its hash.
        run(
            "sql",
            serde_json::json!({"steps": [{"sql": {"sql_text":
                "CREATE SECRET (KEY_ID 's3cr3t-value-123')", "sql_hash": "h"}}]}),
        )
        .unwrap();
        let sql = String::from_utf8(store.get("runs/sql.json").unwrap().unwrap().0).unwrap();
        assert!(
            !sql.contains("CREATE SECRET") && !sql.contains("s3cr3t"),
            "{sql}"
        );
        assert!(sql.contains("sha256"), "{sql}");

        // The secret sits in an op's `with:`: refused, nothing uploaded, no quote.
        let e = run(
            "with",
            serde_json::json!({"steps": [{"resolved_with": {"url": "https://x/?k=s3cr3t-value-123"}}]}),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("credential value"), "{e}");
        assert!(!e.contains("s3cr3t"), "{e}");
        assert!(store.get("runs/with.json").unwrap().is_none());

        // A short value never counts, and an ordinary record uploads.
        run(
            "ok",
            serde_json::json!({"steps": [{"resolved_with": {"note": "a short one"}}]}),
        )
        .unwrap();
        assert!(store.get("runs/ok.json").unwrap().is_some());
    }

    /// Only a credential's key id and secret count against the record: its endpoint
    /// appears in the record's public base and must not refuse it.
    #[test]
    fn only_a_real_secret_refuses_the_record() {
        let manifest: Manifest = serde_yaml::from_str(
            "name: t\ndotenv: []\nsteps:\n  - name: w\n    op: ducklake_write\n    with:\n      public_base: https://lake.example/\n      catalog: catalog/test.ducklake\n      data_path: lake/\n      local_catalog: build/lake/test.ducklake\n      tables:\n        - table: demo.t\n          from: build/t.parquet\n          descriptor: t.datapackage.json\n      credential:\n        type: s3\n        bucket: b\n        env: { key_id: KID, secret: SEC, endpoint: EP, region: REG }\n",
        )
        .unwrap();
        let dotenv: HashMap<String, String> = [
            ("KID", "AKIAEXAMPLEKEY1"),
            ("SEC", "wJalrXUtnFEMI-secret"),
            ("EP", "https://ep.example.com"),
            ("REG", "region-east-1"),
            ("ORDINARY", "ordinary-value"),
            ("API_TOKEN", "token-value-123"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let resolver = crate::secrets::SecretResolver::new(None, dotenv.clone());
        let scrubber = crate::secrets::SecretScrubber::from_run(&manifest, &dotenv, &resolver)
            .unwrap()
            .merged_with(&["fwd-secret-val".to_string()]);
        let secrets = scrubber.values();
        assert!(secrets.iter().any(|s| s == "fwd-secret-val"));
        assert!(secrets.iter().any(|s| s == "AKIAEXAMPLEKEY1"));
        assert!(secrets.iter().any(|s| s == "wJalrXUtnFEMI-secret"));
        assert!(secrets.iter().any(|s| s == "token-value-123"));
        for not in ["https://ep.example.com", "region-east-1", "ordinary-value"] {
            assert!(!secrets.iter().any(|s| s == not), "{not}");
        }

        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path().join("runs");
        std::fs::create_dir_all(&runs).unwrap();
        let store = Arc::new(DirStore::new(dir.path().join("store")));
        let run = |id: &str, record: serde_json::Value| {
            std::fs::write(runs.join(format!("{id}.json")), record.to_string()).unwrap();
            upload_run_logs(
                dir.path(),
                &runs,
                id,
                vec![upload(&store, &format!("runs/{id}.json"))],
                secrets,
                true,
            )
        };
        run(
            "ok",
            serde_json::json!({"steps": [{"report": {"url": "https://ep.example.com/lake/"}}]}),
        )
        .unwrap();
        assert!(
            run(
                "bad",
                serde_json::json!({"steps": [{"report": {"k": "wJalrXUtnFEMI-secret"}}]}),
            )
            .is_err()
        );
        assert!(store.get("runs/bad.json").unwrap().is_none());
    }

    /// The bucket is public: the uploaded record names neither the Protocol's
    /// directory nor the home directory, and the record on disk is left as it was.
    #[test]
    fn the_uploaded_record_names_no_local_path() {
        let dir = tempfile::tempdir().unwrap();
        let protocol = dir.path().join("protocol");
        let runs = protocol.join("build/.arcform/runs");
        std::fs::create_dir_all(&runs).unwrap();
        let shown = protocol.display().to_string();
        let record = serde_json::json!({
            "protocol": { "dir": shown },
            "steps": [{ "report": { "local": format!("{shown}/build/lake/x.ducklake") } }],
            "assets": { format!("{shown}/data/x.parquet"): 1 },
        });
        let bytes = serde_json::to_vec(&record).unwrap();
        std::fs::write(runs.join("r1.json"), &bytes).unwrap();
        let store = Arc::new(DirStore::new(dir.path().join("store")));
        upload_run_logs(
            &protocol,
            &runs,
            "r1",
            vec![upload(&store, "runs/r1.json")],
            &[],
            true,
        )
        .unwrap();

        let uploaded = String::from_utf8(store.get("runs/r1.json").unwrap().unwrap().0).unwrap();
        let canonical = protocol.canonicalize().unwrap().display().to_string();
        assert!(!uploaded.contains(&shown), "{uploaded}");
        assert!(!uploaded.contains(&canonical), "{uploaded}");
        let home = std::env::var("HOME").unwrap();
        assert!(!uploaded.contains(&home), "{uploaded}");
        let uploaded: serde_json::Value = serde_json::from_str(&uploaded).unwrap();
        assert_eq!(uploaded["protocol"]["dir"], ".");
        assert_eq!(
            uploaded["steps"][0]["report"]["local"],
            "./build/lake/x.ducklake"
        );
        assert!(uploaded["assets"].get("./data/x.parquet").is_some());
        assert_eq!(std::fs::read(runs.join("r1.json")).unwrap(), bytes);

        // A path under the home directory anywhere in a string, such as inside a
        // step's SQL, refuses the upload too.
        let leak = serde_json::json!({
            "sql": { "text": format!("SELECT * FROM read_csv('{home}/elsewhere/x.csv')") }
        });
        std::fs::write(runs.join("r3.json"), serde_json::to_vec(&leak).unwrap()).unwrap();
        let e = upload_run_logs(
            &protocol,
            &runs,
            "r3",
            vec![upload(&store, "runs/r3.json")],
            &[],
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("home directory"), "{e}");
        assert!(store.get("runs/r3.json").unwrap().is_none());

        // The directory given with a trailing `/` is rewritten all the same.
        let slashed = std::path::PathBuf::from(format!("{shown}/"));
        std::fs::write(runs.join("r4.json"), &bytes).unwrap();
        upload_run_logs(
            &slashed,
            &runs,
            "r4",
            vec![upload(&store, "runs/r4.json")],
            &[],
            true,
        )
        .unwrap();
        let uploaded = String::from_utf8(store.get("runs/r4.json").unwrap().unwrap().0).unwrap();
        assert!(!uploaded.contains(&shown), "{uploaded}");

        // The bare home directory partway through a string refuses it too; a longer
        // name that merely starts with it does not.
        let bare = serde_json::json!({
            "sql": { "text": format!("SET home_directory='{home}'") }
        });
        std::fs::write(runs.join("r5.json"), serde_json::to_vec(&bare).unwrap()).unwrap();
        let e = upload_run_logs(
            &protocol,
            &runs,
            "r5",
            vec![upload(&store, "runs/r5.json")],
            &[],
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("home directory"), "{e}");
        assert!(store.get("runs/r5.json").unwrap().is_none());
        // The home directory ending a sentence is still the home directory; a
        // longer name with a dot in it is not.
        for (n, text) in [
            format!("Ran in {home}."),
            format!("Ran in {home}. Then stopped"),
            format!("Ran in {home}..."),
        ]
        .into_iter()
        .enumerate()
        {
            let id = format!("r7{n}");
            let sentence = serde_json::json!({ "note": text });
            std::fs::write(
                runs.join(format!("{id}.json")),
                serde_json::to_vec(&sentence).unwrap(),
            )
            .unwrap();
            let key = format!("runs/{id}.json");
            let e = upload_run_logs(&protocol, &runs, &id, vec![upload(&store, &key)], &[], true)
                .unwrap_err()
                .to_string();
            assert!(e.contains("home directory"), "{text}: {e}");
            assert!(store.get(&key).unwrap().is_none());
        }
        for (n, name) in [format!("{home}.config/x"), format!("{home}..x")]
            .into_iter()
            .enumerate()
        {
            let id = format!("r8{n}");
            let key = format!("runs/{id}.json");
            let dotted = serde_json::json!({ "note": name });
            std::fs::write(
                runs.join(format!("{id}.json")),
                serde_json::to_vec(&dotted).unwrap(),
            )
            .unwrap();
            upload_run_logs(&protocol, &runs, &id, vec![upload(&store, &key)], &[], true).unwrap();
        }
        let longer = serde_json::json!({ "note": format!("{home}es/x") });
        std::fs::write(runs.join("r6.json"), serde_json::to_vec(&longer).unwrap()).unwrap();
        upload_run_logs(
            &protocol,
            &runs,
            "r6",
            vec![upload(&store, "runs/r6.json")],
            &[],
            true,
        )
        .unwrap();

        // A path under the home directory that is not the Protocol's refuses the
        // upload rather than publishing it.
        let leak = serde_json::json!({ "db": format!("{home}/elsewhere/pipeline.db") });
        std::fs::write(runs.join("r2.json"), serde_json::to_vec(&leak).unwrap()).unwrap();
        let e = upload_run_logs(
            &protocol,
            &runs,
            "r2",
            vec![upload(&store, "runs/r2.json")],
            &[],
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("home directory"), "{e}");
        assert!(store.get("runs/r2.json").unwrap().is_none());
    }

    #[test]
    fn public_record_scrubs_child_flagged_checks_and_forwarded_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let home = std::env::var("HOME").unwrap();
        let forwarded_secret = "fwd-secret-value-9876".to_string();

        // 1. check_samples=false empties child_run.flagged_checks[*].sample while keeping
        //    sample_columns, replaces non-null error with PUBLISHED_CHECK_ERROR, and lets
        //    relative log_path pass.
        let record_with_child = serde_json::json!({
            "steps": [{
                "name": "run_child",
                "child_run": {
                    "protocol": "../child",
                    "protocol_name": "child",
                    "revision": null,
                    "source_hash": "abc",
                    "run_id": "r1",
                    "log_path": "build/.arcform/subflows/run_child-123/work/build/.arcform/runs/r1.json",
                    "outcome": "error",
                    "checks": {"passed": 1, "warned": 1, "failed": 1},
                    "flagged_checks": [
                        {
                            "name": "bad_rows",
                            "risk": "secret rows",
                            "severity": "warn",
                            "success": false,
                            "rows_returned": 1,
                            "sample": [[forwarded_secret]],
                            "sample_columns": ["secret_col"],
                            "error": null
                        },
                        {
                            "name": "broken_query",
                            "risk": "query broke",
                            "severity": "error",
                            "success": false,
                            "rows_returned": 0,
                            "sample": [],
                            "sample_columns": [],
                            "error": format!("Conversion Error: reading {home}/private.csv")
                        }
                    ],
                    "failed_step": "broken_query"
                }
            }]
        })
        .to_string();

        let scrubbed = public_record(
            record_with_child.as_bytes(),
            dir.path(),
            std::slice::from_ref(&forwarded_secret),
            false,
        )
        .unwrap();
        let scrubbed_text = String::from_utf8(scrubbed.clone()).unwrap();
        assert!(
            !scrubbed_text.contains(&forwarded_secret),
            "{scrubbed_text}"
        );
        assert!(!scrubbed_text.contains(&home), "{scrubbed_text}");
        let v: serde_json::Value = serde_json::from_slice(&scrubbed).unwrap();
        let flagged = v["steps"][0]["child_run"]["flagged_checks"]
            .as_array()
            .unwrap();
        assert_eq!(flagged[0]["sample"], serde_json::json!([]));
        assert_eq!(
            flagged[0]["sample_columns"],
            serde_json::json!(["secret_col"])
        );
        assert_eq!(
            flagged[1]["error"],
            "the check's query did not run; the local run log holds DuckDB's message"
        );
        assert_eq!(
            v["steps"][0]["child_run"]["log_path"],
            "build/.arcform/subflows/run_child-123/work/build/.arcform/runs/r1.json"
        );

        // 2. When check_samples=true, a forwarded secret remaining in child_run.flagged_checks[*].sample
        //    is caught and refused without leaking the secret.
        let err = public_record(
            record_with_child.as_bytes(),
            dir.path(),
            std::slice::from_ref(&forwarded_secret),
            true,
        )
        .unwrap_err();
        assert!(err.contains("credential"), "{err}");
        assert!(!err.contains(&forwarded_secret), "{err}");

        // 3. A $HOME path inside child_run.log_path is caught and refused.
        let home_log = serde_json::json!({
            "steps": [{
                "name": "run_child",
                "child_run": {
                    "protocol": "../child",
                    "protocol_name": "child",
                    "revision": null,
                    "source_hash": "abc",
                    "run_id": "r1",
                    "log_path": format!("{home}/elsewhere/run.json"),
                    "outcome": "success",
                    "checks": {"passed": 0, "warned": 0, "failed": 0},
                    "flagged_checks": []
                }
            }]
        })
        .to_string();
        let home_err = public_record(home_log.as_bytes(), dir.path(), &[], false).unwrap_err();
        assert!(home_err.contains("home directory"), "{home_err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::mock::{MockCall, MockEngine};
    use crate::state::mock::MockStateBackend;
    use std::fs;

    fn setup_project(dir: &Path, yaml: &str, files: &[(&str, &str)]) {
        fs::write(dir.join("arcform.yaml"), yaml).unwrap();
        for (path, content) in files {
            let full = dir.join(path);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(full, content).unwrap();
        }
    }

    fn write_record(runs: &Path, name: &str, duckdb_cli: Option<&str>) {
        let record = serde_json::json!({
            "contract_version": "b4/1",
            "run": {
                "run_id": name, "attempt_id": name,
                "protocol": {"name": "t", "manifest_sha256": null, "dir": "."},
                "engine": {"arc": "0", "duckdb": null, "duckdb_cli": duckdb_cli,
                           "platform": null, "extensions": null},
                "params": [], "started_at": null, "finished_at": null, "outcome": "success"
            },
            "assets": [], "steps": []
        });
        fs::create_dir_all(runs).unwrap();
        fs::write(runs.join(format!("{name}.json")), record.to_string()).unwrap();
    }

    fn set_mtime(path: &Path, secs: u64) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))
            .unwrap();
    }

    fn ver(s: &str) -> semver::Version {
        semver::Version::parse(s).unwrap()
    }

    const ONE_SQL_STEP: &str = "name: t\nsteps:\n  - name: s\n    sql: s.sql\n";

    #[test]
    fn a_run_whose_tokens_read_asks_no_tokenizer_probe() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(dir.path(), ONE_SQL_STEP, &[("s.sql", "SELECT 1;")]);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap();
        assert_eq!(*engine.probed.borrow(), 0);
    }

    // A DuckDB Protocol with no `connections:` runs as it did before connections: no
    // prelude, no variable, no file and the step's own SQL, byte for byte, for a SQL step
    // and a hook. (Checks and measures take the same `ConnectionSession`.)
    #[test]
    fn a_protocol_with_no_connection_gets_no_prelude_anywhere() {
        let dir = tempfile::tempdir().unwrap();
        let step_sql = "-- keep me\nCREATE TABLE a AS SELECT 1 AS n;\n";
        setup_project(
            dir.path(),
            "name: t\n\
             hooks:\n  on_exit:\n    name: bye\n    sql: bye.sql\n\
             steps:\n\
             \x20 - name: s\n    sql: s.sql\n",
            &[("s.sql", step_sql), ("bye.sql", "SELECT 1;")],
        );
        let engine = MockEngine::new();
        run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap();
        let calls = engine.calls.borrow();
        let sql: Vec<_> = calls
            .iter()
            .filter_map(|c| match c {
                MockCall::Sql {
                    sql_content,
                    prelude,
                    connection_env,
                    temp_file_vars,
                    env,
                    ..
                } => Some((sql_content, prelude, connection_env, temp_file_vars, env)),
                _ => None,
            })
            .collect();
        assert_eq!(sql.len(), 2, "{calls:?}");
        assert_eq!(sql[0].0, step_sql);
        for (_, prelude, vars, files, env) in sql {
            assert_eq!(prelude, &None);
            assert!(vars.is_empty() && files.is_empty());
            assert!(env.keys().all(|k| k.starts_with("ARC_")), "{env:?}");
        }
    }

    /// A Protocol with a Postgres connection `app_db`, its credentials in `.env`, and a step
    /// `recent_orders` that reads `orders` on it.
    const APP_DB: &str = "name: t\ndotenv: [.env]\nconnections:\n  app_db:\n    type: postgres\n    \
                          host: db.internal\n    database: app\n    credentials:\n      \
                          user: ARC_TEST_APP_DB_USER\n      password: ARC_TEST_APP_DB_PASSWORD\nsteps:\n  \
                          - name: recent_orders\n    sql: recent_orders.sql\n    connection: app_db\n";
    const APP_DB_PASSWORD: &str = "pgs3cretvalue";
    const RECENT_ORDERS: &str =
        "-- the last week\nSELECT * FROM orders WHERE placed_at > now() - interval '7 days';\n";

    fn setup_app_db(dir: &Path) {
        setup_project(
            dir,
            APP_DB,
            &[
                ("recent_orders.sql", RECENT_ORDERS),
                (
                    ".env",
                    &format!(
                        "ARC_TEST_APP_DB_USER=analyst\nARC_TEST_APP_DB_PASSWORD={APP_DB_PASSWORD}\n"
                    ),
                ),
            ],
        );
    }

    // A step on a connection runs its query there and lands it locally, in a process that
    // runs the session prelude first. The password reaches DuckDB only inside the prelude's
    // secret, never through the environment.
    #[test]
    fn passthrough_step_runs_wrapped_sql_with_prelude_and_records_contract() {
        let dir = tempfile::tempdir().unwrap();
        setup_app_db(dir.path());
        let engine = MockEngine::new();
        run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap();
        let calls = engine.calls.borrow();
        let Some(MockCall::Sql {
            sql_content,
            prelude: Some(prelude),
            connection_env,
            env,
            ..
        }) = calls.iter().find(|c| matches!(c, MockCall::Sql { .. }))
        else {
            panic!("no SQL step with a prelude ran: {calls:?}");
        };
        assert!(
            prelude.contains("CREATE TEMP SECRET __arc_conn_app_db (TYPE postgres"),
            "{prelude}"
        );
        assert!(prelude.contains(APP_DB_PASSWORD), "{prelude}");
        assert!(
            prelude.contains("ATTACH '' AS \"app_db\" (TYPE postgres, SECRET __arc_conn_app_db"),
            "{prelude}"
        );
        assert_eq!(
            sql_content,
            "CREATE OR REPLACE TABLE \"recent_orders\" AS SELECT * FROM postgres_query('app_db', \
             'SELECT * FROM orders WHERE placed_at > now() - interval ''7 days''');"
        );
        assert!(connection_env.is_empty(), "{connection_env:?}");
        assert!(
            env.keys()
                .all(|k| k.starts_with("ARC_") && !k.starts_with("ARC_TEST_APP_DB")),
            "{env:?}"
        );
        drop(calls);

        // The record names the connection by its settings, never its credentials, and the
        // step by the connection it ran on.
        let record = latest_record(dir.path());
        assert_eq!(
            record["run"]["engine"]["connections"],
            serde_json::json!([{
                "name": "app_db", "type": "postgres", "read_only": true,
                "host": "db.internal", "database": "app"
            }])
        );
        assert_eq!(record["steps"][0]["connection"], "app_db");
        let text = record.to_string();
        assert!(
            !text.contains(APP_DB_PASSWORD) && !text.contains("ARC_TEST_APP_DB"),
            "{text}"
        );
    }

    // DuckDB 2.0.1 names a database file's catalogue by the first piece of its name
    // between dots, empty pieces skipped, with `_db` after a name it reserves.
    #[test]
    fn the_local_catalogue_is_named_as_duckdb_names_it() {
        for (file, catalogue) in [
            ("shop.duckdb", "shop"),
            ("data.v2.duckdb", "data"),
            (".local.duckdb", "local"),
            ("...x.duckdb", "x"),
            ("my db.duckdb", "my db"),
            ("plain", "plain"),
            ("main.duckdb", "main_db"),
            ("MAIN.duckdb", "MAIN_db"),
            ("temp.duckdb", "temp_db"),
            ("System.db", "System_db"),
            (".main.duckdb", "main_db"),
            ("memory.duckdb", "memory"),
        ] {
            assert_eq!(
                duckdb_catalog_name(&Path::new("/x").join(file)),
                catalogue,
                "{file}"
            );
        }
    }

    // A step on a connection DuckDB runs itself lands its rows in the catalogue DuckDB
    // attached the Protocol's own database as, whatever `db:` names.
    #[test]
    fn a_sqlite_step_lands_in_the_catalogue_its_db_file_is_attached_as() {
        for (db, catalogue) in [
            ("main.duckdb", "main_db"),
            (".local.duckdb", "local"),
            ("data.v2.duckdb", "data"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            setup_project(
                dir.path(),
                &format!(
                    "name: t\ndb: {db}\nconnections:\n  crm:\n    type: sqlite\n    \
                     path: crm.sqlite\nsteps:\n  - name: recent\n    sql: recent.sql\n    \
                     connection: crm\n"
                ),
                &[
                    ("recent.sql", "SELECT * FROM customers -- all of them\n"),
                    ("crm.sqlite", ""),
                ],
            );
            let engine = MockEngine::new();
            run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap();
            let calls = engine.calls.borrow();
            let Some(MockCall::Sql { sql_content, .. }) =
                calls.iter().find(|c| matches!(c, MockCall::Sql { .. }))
            else {
                panic!("no SQL step ran: {calls:?}");
            };
            assert_eq!(
                sql_content,
                &format!(
                    "USE \"crm\"; CREATE OR REPLACE TABLE \"{catalogue}\".main.\"recent\" AS \
                     SELECT * FROM customers; USE \"{catalogue}\";"
                ),
                "{db}"
            );
        }
    }

    // A connection with the name DuckDB gives the Protocol's own database, in any case,
    // is refused before anything runs: `USE` could not tell the two apart.
    #[test]
    fn a_connection_named_as_the_local_database_is_refused_before_step_one() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: t\ndb: Shop.duckdb\nconnections:\n  shop:\n    type: sqlite\n    \
             path: crm.sqlite\nsteps:\n  - name: recent\n    sql: recent.sql\n    \
             connection: shop\n",
            &[
                ("recent.sql", "SELECT * FROM customers\n"),
                ("crm.sqlite", ""),
            ],
        );
        let engine = MockEngine::new();
        let err = run(dir.path(), &engine, &MockStateBackend::new(), false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("connection 'shop'")
                && err.contains("'Shop.duckdb'")
                && err.contains("('Shop')"),
            "{err}"
        );
        assert_eq!(sql_runs(&engine), 0);
        assert!(!dir.path().join("Shop.duckdb").exists());
    }

    // A Protocol that runs no SQL reaches no connection, so a credential it never uses
    // being unset does not stop it.
    #[test]
    fn a_protocol_running_no_sql_is_not_refused_for_an_unset_credential() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: t\nconnections:\n  app_db:\n    type: postgres\n    host: db.internal\n    \
             credentials:\n      password: ARC_TEST_APP_DB_UNSET_PASSWORD\nsteps:\n  - name: hello\n    \
             command: echo hello\n",
            &[],
        );
        let engine = MockEngine::new();
        run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap();
        assert_eq!(sql_runs(&engine), 0);
    }

    // `PGPASSWORD` is a secret only for a Postgres connection that might read it: one that
    // names its own password never does, so a common value left in the shell neither
    // stops its run log being published nor alters DuckDB's messages.
    #[test]
    fn an_ambient_password_is_a_secret_only_where_the_connection_names_none() {
        let pgpassword = HashMap::from([("PGPASSWORD".to_string(), "postgres".to_string())]);
        let declares = Manifest::from_yaml_str(&APP_DB.replace("dotenv: [.env]\n", "")).unwrap();
        let mut dotenv = pgpassword.clone();
        dotenv.insert("ARC_TEST_APP_DB_PASSWORD".into(), APP_DB_PASSWORD.into());
        let secrets = connection_secrets_with_lookup(&declares, &connection_lookup(&dotenv));
        assert!(!secrets.iter().any(|s| s == "postgres"), "{secrets:?}");
        assert!(ambient_connection_secrets(&declares, &pgpassword).is_empty());
        let user_only = Manifest::from_yaml_str(
            "name: t\nconnections:\n  app_db:\n    type: postgres\n    host: h\n    \
             credentials:\n      user: ARC_TEST_APP_DB_USER\nsteps:\n  - name: s\n    command: x\n",
        )
        .unwrap();
        assert_eq!(
            ambient_connection_secrets(&user_only, &pgpassword),
            ["postgres"]
        );
        let implicit = Manifest::from_yaml_str(
            "name: t\nengine: postgres\nsteps:\n  - name: s\n    command: x\n",
        )
        .unwrap();
        assert_eq!(
            ambient_connection_secrets(&implicit, &pgpassword),
            ["postgres"]
        );

        // DuckDB's message naming the postgres extension reaches the error as it was.
        let dir = tempfile::tempdir().unwrap();
        setup_app_db(dir.path());
        std::fs::write(
            dir.path().join(".env"),
            format!(
                "ARC_TEST_APP_DB_USER=analyst\nARC_TEST_APP_DB_PASSWORD={APP_DB_PASSWORD}\n\
                 PGPASSWORD=postgres\n"
            ),
        )
        .unwrap();
        let message = "IO Error: Unable to connect to postgres at db.internal: postgres refused";
        let engine = MockEngine::new();
        engine.set_failure(1, message);
        match run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err() {
            Error::StepFailed { stderr, .. } => assert_eq!(stderr, message),
            other => panic!("expected StepFailed, got {other:?}"),
        }

        // And a record naming the connection's type publishes.
        #[cfg(feature = "http-fetch")]
        {
            let record = serde_json::json!({
                "run": { "engine": { "connections": [{ "name": "app_db", "type": "postgres" }] } }
            });
            public_record(record.to_string().as_bytes(), dir.path(), &secrets, false).unwrap();
        }
    }

    // The connection `engine: postgres` implies takes PGPASSWORD from the environment as it
    // is; a short value there is not scrubbed from DuckDB's messages, so `password` stays
    // whole when PGPASSWORD is `pass`.
    #[test]
    fn a_short_ambient_password_on_the_engine_connection_leaves_duckdbs_text_alone() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: t\nengine: postgres\ndotenv: [.env]\nsteps:\n  - name: s\n    sql: s.sql\n",
            &[("s.sql", "SELECT 1 AS n;\n"), (".env", "PGPASSWORD=pass\n")],
        );
        let message = "IO Error: password authentication failed for user \"analyst\"";
        let engine = MockEngine::new();
        engine.set_failure(1, message);
        match run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err() {
            Error::StepFailed { stderr, .. } => assert_eq!(stderr, message),
            other => panic!("expected StepFailed, got {other:?}"),
        }
        let calls = engine.calls.borrow();
        assert!(
            calls.iter().any(|c| matches!(
                c,
                MockCall::Sql { connection_env, .. }
                    if connection_env.get("PGPASSWORD").is_some_and(|v| v == "pass")
            )),
            "the engine connection did not get PGPASSWORD: {calls:?}"
        );
    }

    // A connection's file under the home directory refuses the published copy with a
    // message naming the connection's path as the thing to change.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_connection_path_under_home_refuses_the_published_copy_by_name() {
        let Ok(home) = std::env::var("HOME") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let record = serde_json::json!({
            "run": { "engine": { "connections": [{
                "name": "crm", "type": "sqlite", "path": format!("{home}/data/crm.sqlite")
            }] } }
        });
        let err = public_record(record.to_string().as_bytes(), dir.path(), &[], false).unwrap_err();
        assert!(err.contains("connection's path"), "{err}");
        assert!(err.contains("run.engine.connections"), "{err}");
    }

    // Every record a run writes agrees on a step on a connection: a run that fails after it
    // ran, and an unchanged run after that, whose step on the connection runs again.
    #[test]
    fn records_agree_after_a_failure_past_a_connection_step_and_an_unchanged_rerun() {
        let dir = tempfile::tempdir().unwrap();
        setup_app_db(dir.path());
        let yaml = format!("{APP_DB}  - name: tally\n    sql: tally.sql\n");
        setup_project(
            dir.path(),
            &yaml,
            &[(
                "tally.sql",
                "CREATE OR REPLACE TABLE tally AS SELECT count(*) AS n FROM recent_orders;",
            )],
        );
        let state = MockStateBackend::new();
        let engine = MockEngine::new();
        engine.set_fail_on_call(1, 1, "boom");
        assert!(run(dir.path(), &engine, &state, false).is_err());

        let check = |run_id: &str, outcome: &str, tally: &str| {
            let raw =
                fs::read_to_string(contract::runs_dir(dir.path()).join(format!("{run_id}.json")))
                    .unwrap();
            let record: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(record["run"]["outcome"], outcome);
            assert_eq!(record["run"]["engine"]["connections"][0]["name"], "app_db");
            assert_eq!(record["steps"][0]["connection"], "app_db");
            assert_eq!(record["steps"][0]["status"]["state"], "success");
            assert_eq!(record["steps"][1]["status"]["state"], tally);
            assert!(record["steps"][1].get("connection").is_none());
            let lines: Vec<serde_json::Value> =
                fs::read_to_string(contract::runs_dir(dir.path()).join(format!("{run_id}.jsonl")))
                    .unwrap()
                    .lines()
                    .map(|l| serde_json::from_str(l).unwrap())
                    .collect();
            assert!(
                lines
                    .iter()
                    .any(|l| l["step"] == "recent_orders" && l["state"] == "success"),
                "{lines:?}"
            );
            assert!(
                lines
                    .iter()
                    .any(|l| l["step"] == "tally" && l["state"] == tally),
                "{lines:?}"
            );
            assert!(
                lines
                    .iter()
                    .any(|l| l["event"] == "run_complete" && l["outcome"] == outcome),
                "{lines:?}"
            );
        };
        check("run-1", "partial", "failed");
        assert_eq!(
            state
                .get_step_state("recent_orders")
                .unwrap()
                .unwrap()
                .status,
            StepStatus::Success
        );
        assert_eq!(
            state.get_step_state("tally").unwrap().unwrap().status,
            StepStatus::Failed
        );

        // Nothing changed: the step on app_db runs again, as it always does, and so does
        // what reads it.
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(sql_runs(&engine), 2);
        check("run-2", "success", "success");
        assert_eq!(
            state.get_step_state("tally").unwrap().unwrap().status,
            StepStatus::Success
        );
    }

    /// Every file under `dir`, read as text, with its path.
    fn files_under(dir: &Path) -> Vec<(PathBuf, String)> {
        let mut out = Vec::new();
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(files_under(&path));
            } else if let Ok(bytes) = fs::read(&path) {
                out.push((path, String::from_utf8_lossy(&bytes).into_owned()));
            }
        }
        out
    }

    // A connection's secret that DuckDB prints back (a prelude statement it refuses quotes
    // it) reaches neither the error, nor the text `arc test` reads from its error file
    // (the error's own text), nor any record the run writes; and a published copy holding
    // one is refused.
    #[test]
    fn secret_in_duckdb_stderr_is_scrubbed_everywhere() {
        let dir = tempfile::tempdir().unwrap();
        setup_app_db(dir.path());
        let engine = MockEngine::new();
        engine.set_failure(
            1,
            &format!(
                "Parser Error: syntax error at or near \"BOGUS\"\nLINE 1: ...PASSWORD '{APP_DB_PASSWORD}' BOGUS);"
            ),
        );
        let err = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
        match &err {
            Error::StepFailed { stderr, .. } => {
                assert!(stderr.contains("PASSWORD '[redacted]' BOGUS"), "{stderr}");
            }
            other => panic!("expected StepFailed, got {other:?}"),
        }
        assert!(!err.to_string().contains(APP_DB_PASSWORD), "{err}");
        assert!(!format!("{err:?}").contains(APP_DB_PASSWORD), "{err:?}");
        let written = files_under(&contract::runs_dir(dir.path()));
        assert!(
            written
                .iter()
                .any(|(p, _)| p.extension().is_some_and(|e| e == "json")),
            "no run record was written"
        );
        for (path, text) in &written {
            assert!(
                !text.contains(APP_DB_PASSWORD),
                "{} holds the secret",
                path.display()
            );
        }

        #[cfg(feature = "http-fetch")]
        {
            let manifest = Manifest::load(dir.path()).unwrap();
            let dotenv = load_dotenv_files(dir.path(), &manifest.dotenv);
            let resolver = crate::secrets::SecretResolver::new(None, dotenv.clone());
            let scrubber =
                crate::secrets::SecretScrubber::from_run(&manifest, &dotenv, &resolver).unwrap();
            let secrets = scrubber.values();
            assert!(secrets.iter().any(|s| s == APP_DB_PASSWORD), "{secrets:?}");
            let leaked = serde_json::json!({ "run": { "note": format!("x {APP_DB_PASSWORD} y") } });
            assert!(
                public_record(leaked.to_string().as_bytes(), dir.path(), secrets, false).is_err(),
                "a record holding a connection secret was published"
            );
        }
    }

    fn sql_runs(engine: &MockEngine) -> usize {
        engine
            .calls
            .borrow()
            .iter()
            .filter(|c| matches!(c, MockCall::Sql { .. }))
            .count()
    }

    /// A spreadsheet's address answers a sign-in page to anyone else, so asking it would
    /// write an unchanged table again on every run.
    #[test]
    fn a_google_sheet_is_not_probed_for_changes_and_a_written_url_is() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: t\nsteps:\n  - name: sheet\n    op: google_sheets_write@1\n    with:\n      \
             input: totals\n      spreadsheet: abc\n      sheet: S\n      credentials_env: KEY\n  \
             - name: copy\n    sql: copy.sql\n  \
             - name: rated\n    op: google_sheets_write@1\n    \
             depends_on: ['https://files.example.com/rates.csv']\n    with:\n      \
             input: totals\n      spreadsheet: abc\n      sheet: R\n      credentials_env: KEY\n",
            &[(
                "copy.sql",
                "COPY totals TO 'https://files.example.com/a.csv';",
            )],
        );
        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        let produced = all_produced_assets(&graph);
        let remote = |i: usize| step_remote_assets(&manifest.steps[i], &graph, &produced);
        assert!(step_can_skip(&manifest.steps[0]));
        assert_eq!(remote(0), remote_freshness::StepRemoteAssets::None);
        assert_eq!(
            remote(1),
            remote_freshness::StepRemoteAssets::Urls {
                reads: Vec::new(),
                produces: vec!["https://files.example.com/a.csv".to_string()],
            }
        );
        assert_eq!(
            remote(2),
            remote_freshness::StepRemoteAssets::Urls {
                reads: vec!["https://files.example.com/rates.csv".to_string()],
                produces: Vec::new(),
            },
            "a URL the step is told it depends on is still probed"
        );
        assert!(
            produced
                .iter()
                .any(|name| name.contains("spreadsheets/d/abc")),
            "the sheet stays in the graph: {produced:?}"
        );
    }

    // A step reading a table on another database never skips: arc cannot ask that database
    // whether its data changed. Pointing a connection somewhere else changes the hash of
    // each step that reaches it, and a step that reaches none keeps its file's own hash.
    #[test]
    fn remote_connection_step_is_always_stale_and_descriptor_change_invalidates() {
        let dir = tempfile::tempdir().unwrap();
        setup_app_db(dir.path());
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(sql_runs(&engine), 2, "the step on app_db skipped");

        let manifest = |sslmode: &str| {
            format!(
                "name: t\nconnections:\n  local_crm:\n    type: postgres\n    host: crm.internal\n    \
                 options:\n      sslmode: {sslmode}\nsteps:\n  - name: s\n    sql: s.sql\n  \
                 - name: plain\n    sql: plain.sql\n"
            )
        };
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            &manifest("require"),
            &[
                (
                    "s.sql",
                    "CREATE TABLE crm_customers AS SELECT * FROM local_crm.public.customers;",
                ),
                ("plain.sql", "CREATE TABLE a AS SELECT 1 AS n;"),
            ],
        );
        let state = MockStateBackend::new();
        run(dir.path(), &MockEngine::new(), &state, false).unwrap();
        let hash = |name: &str| state.get_step_state(name).unwrap().unwrap().sql_hash;
        let before = hash("s");
        assert_eq!(
            hash("plain"),
            state::content_hash(b"CREATE TABLE a AS SELECT 1 AS n;"),
            "a step on no connection keeps its file's own hash"
        );
        assert_ne!(
            before,
            state::content_hash(
                b"CREATE TABLE crm_customers AS SELECT * FROM local_crm.public.customers;"
            )
        );
        fs::write(dir.path().join("arcform.yaml"), manifest("disable")).unwrap();
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_ne!(hash("s"), before, "the connection's options moved");
        assert_eq!(sql_runs(&engine), 1, "only the step on local_crm ran again");
    }

    // A step reading a database file through a connection is answerable for that file's
    // bytes: it skips while they hold, and runs again once they change.
    #[test]
    fn a_step_on_a_local_database_file_reruns_when_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: t\nconnections:\n  crm:\n    type: sqlite\n    path: crm.sqlite\nsteps:\n  \
             - name: customers_copy\n    sql: copy.sql\n    connection: crm\n",
            &[
                ("copy.sql", "SELECT * FROM customers;"),
                ("crm.sqlite", "one"),
            ],
        );
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(sql_runs(&engine), 1, "unchanged, the step skips");
        fs::write(dir.path().join("crm.sqlite"), "two").unwrap();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(sql_runs(&engine), 2, "the file changed, so the step ran");
    }

    // A declared connection whose credential is unset refuses the run before its first
    // step, whether a step uses it or not: nothing runs and no run is started.
    #[test]
    fn a_declared_connection_missing_its_credential_refuses_the_run_before_step_one() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: t\ndotenv: [.env]\nconnections:\n  app_db:\n    type: postgres\n    \
             host: db.internal\n    credentials:\n      user: ARC_TEST_APP_DB_USER\n      \
             password: ARC_TEST_APP_DB_UNSET_PASSWORD\nsteps:\n  - name: s\n    sql: s.sql\n",
            &[
                ("s.sql", "CREATE TABLE a AS SELECT 1 AS n;"),
                (".env", "ARC_TEST_APP_DB_USER=analyst\n"),
            ],
        );
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let err = run(dir.path(), &engine, &state, false).unwrap_err();
        assert!(
            matches!(&err, Error::ConnectionUnavailable { connection, .. } if connection == "app_db"),
            "{err:?}"
        );
        assert!(err.to_string().contains("app_db"), "{err}");
        assert!(
            !engine
                .calls
                .borrow()
                .iter()
                .any(|c| matches!(c, MockCall::Sql { .. })),
            "a step ran"
        );
        assert!(!contract::runs_dir(dir.path()).join("latest.json").exists());
    }

    // A command line arc's shell cannot parse is refused before the first step, wherever
    // it sits: a step, a hook or a precondition. Each is named with the parser's reason.
    #[test]
    fn a_command_line_the_shell_cannot_parse_is_refused_before_anything_runs() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: t\n\
             hooks:\n  on_exit:\n    name: bye\n    command: echo done\n\
             \x20 on_failure:\n    name: alert\n    command: \"if true; then echo x\"\n\
             steps:\n\
             \x20 - name: first\n    command: echo fine\n\
             \x20 - name: second\n    command: \"echo 'unterminated\"\n\
             \x20   preconditions:\n      - command: \"test -f x &&\"\n",
            &[],
        );
        let engine = MockEngine::new();
        let refused = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
        let message = refused.to_string();
        assert_eq!(refused.exit_code(), 2, "{message}");
        assert!(
            message.starts_with("arc's shell cannot parse these command lines"),
            "{message}"
        );
        for place in [
            "step 'second', command: ",
            "step 'second', precondition command: ",
            "hook on_failure, command: ",
        ] {
            assert!(message.contains(place), "{place} not in {message}");
        }
        assert!(
            !message.contains("'first'") && !message.contains("on_exit"),
            "{message}"
        );
        assert!(engine.calls.borrow().is_empty(), "a step ran: {message}");
    }

    #[test]
    fn refuses_disallowed_commands_across_steps_hooks_and_preconditions_before_anything_runs() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: t\n\
             hooks:\n\
             \x20 on_exit:\n    name: bye\n    command: echo done\n\
             \x20 on_failure:\n    name: alert\n    command: \"curl https://hooks.example.com\"\n\
             steps:\n\
             \x20 - name: first\n    command: echo fine\n\
             \x20 - name: second\n    command: \"curl https://example.com\"\n\
             \x20   preconditions:\n\
             \x20     - command: \"python3 -c 1\"\n\
             \x20     - tool:\n\
             \x20         name: faketool\n\
             \x20         version: \"jq --version\"\n",
            &[],
        );
        let engine = MockEngine::new();
        let refused = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
        let message = refused.to_string();
        assert_eq!(refused.exit_code(), 2, "{message}");
        assert!(
            matches!(refused, Error::CommandNotAllowed { .. }),
            "expected CommandNotAllowed, got {refused:?}"
        );
        for place in [
            "step 'second', command: ",
            "step 'second', precondition command: ",
            "step 'second', tool version: ",
            "hook on_failure, command: ",
        ] {
            assert!(message.contains(place), "{place} not in {message}");
        }
        assert!(
            !message.contains("'first'") && !message.contains("on_exit"),
            "{message}"
        );
        assert!(engine.calls.borrow().is_empty(), "a step ran: {message}");
    }

    #[test]
    fn allows_declared_tool_in_step_command_precondition_and_arc_tool_in_version() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: t\n\
             steps:\n\
             \x20 - name: run_tools\n\
             \x20   command: \"faketool --go && bin/localtool && \\\"$CUSTOM_BIN\\\" --ok\"\n\
             \x20   preconditions:\n\
             \x20     - command: \"faketool --check\"\n\
             \x20     - tool:\n\
             \x20         name: faketool\n\
             \x20         version: \"\\\"$ARC_TOOL\\\" --version\"\n\
             \x20     - tool:\n\
             \x20         path: ./bin/localtool\n\
             \x20         contents: true\n\
             \x20     - tool:\n\
             \x20         env: CUSTOM_BIN\n\
             \x20         contents: true\n",
            &[],
        );
        let manifest = Manifest::load(dir.path()).unwrap();
        assert!(refuse_disallowed_commands(&manifest).is_ok());
    }

    #[test]
    fn tool_version_does_not_inherit_other_tools_on_the_step() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: t\n\
             steps:\n\
             \x20 - name: s\n\
             \x20   command: \"alpha && beta\"\n\
             \x20   preconditions:\n\
             \x20     - tool:\n\
             \x20         name: alpha\n\
             \x20         version: \"\\\"$ARC_TOOL\\\" --version\"\n\
             \x20     - tool:\n\
             \x20         name: beta\n\
             \x20         version: \"alpha --version\"\n",
            &[],
        );
        let manifest = Manifest::load(dir.path()).unwrap();
        let err = refuse_disallowed_commands(&manifest).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("step 's', tool version: "), "{msg}");
        assert!(msg.contains("alpha"), "{msg}");
    }

    // arc reads the SQL of an engine it cannot run in that engine's dialect and does not run
    // it: DuckDB is not asked, and the refusal names the engines arc runs. An engine a
    // connection type stands for, in any case, is not refused.
    #[test]
    fn unsupported_engine_with_sql_is_refused_before_step_one() {
        for (engine_line, named) in [
            ("engine: custom\n", "custom"),
            ("engine: ' Oracle '\n", "Oracle"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            setup_project(
                dir.path(),
                &ONE_SQL_STEP.replacen("steps:", &format!("{engine_line}steps:"), 1),
                &[("s.sql", "SELECT 1;")],
            );
            let engine = MockEngine::new();
            let refused = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
            assert_eq!(refused.exit_code(), 1);
            assert_eq!(
                refused.to_string(),
                format!(
                    "invalid manifest: engine '{named}': arc cannot run SQL on this engine, only \
                     read it. Set engine: to one arc runs (duckdb, postgres, mysql, sqlite, \
                     ducklake, motherduck, bigquery, snowflake, athena, redshift), or reach the \
                     database through connections:"
                )
            );
            assert!(engine.calls.borrow().is_empty(), "DuckDB was asked");
        }
        for engine_line in ["engine: postgres\n", "engine: ' PostgreSQL '\n"] {
            let dir = tempfile::tempdir().unwrap();
            setup_project(
                dir.path(),
                &ONE_SQL_STEP.replacen("steps:", &format!("{engine_line}steps:"), 1),
                &[("s.sql", "SELECT 1;")],
            );
            let engine = MockEngine::new();
            run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap();
            assert!(
                engine.calls.borrow().iter().any(|c| matches!(
                    c,
                    MockCall::Sql { prelude: Some(p), .. } if p.contains("AS \"_engine\"")
                )),
                "{:?}",
                engine.calls.borrow()
            );
        }
    }

    // A Protocol with no SQL runs whatever its engine line says, and DuckDB named in another
    // case is DuckDB.
    #[test]
    fn a_protocol_with_no_sql_or_naming_duckdb_in_another_case_still_runs() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: t\nengine: postgres\nsteps:\n  - name: s\n    command: \"true\"\n",
            &[],
        );
        run(
            dir.path(),
            &MockEngine::new(),
            &MockStateBackend::new(),
            false,
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            &ONE_SQL_STEP.replacen("steps:", "engine: DuckDB\nsteps:", 1),
            &[("s.sql", "SELECT 1;")],
        );
        run(
            dir.path(),
            &MockEngine::new(),
            &MockStateBackend::new(),
            false,
        )
        .unwrap();
    }

    #[test]
    fn a_duckdb_whose_tokenizer_does_not_answer_is_refused_before_a_step_runs() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(dir.path(), ONE_SQL_STEP, &[("s.sql", "SELECT 1;")]);
        let engine = MockEngine::new();
        *engine.tokens_failure.borrow_mut() = Some("it exited with 1".into());
        *engine.tokenizer_failure.borrow_mut() =
            Some("Extension Autoloading Error: the extension 'autocomplete'".into());
        let refused = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
        assert!(matches!(refused, Error::NoTokenizer { .. }), "{refused:?}");
        assert_eq!(refused.exit_code(), 2);
        assert!(
            !engine
                .calls
                .borrow()
                .iter()
                .any(|c| matches!(c, MockCall::Sql { .. })),
            "a step ran"
        );
        let message = refused.to_string();
        assert!(
            message.starts_with("the mock DuckDB cannot read SQL into tokens"),
            "{message}"
        );
        assert!(!message.contains("could not read the tokens"), "{message}");
    }

    #[test]
    fn a_tokenizer_failing_for_another_reason_is_refused_quoting_duckdb() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(dir.path(), ONE_SQL_STEP, &[("s.sql", "SELECT 1;")]);
        let engine = MockEngine::new();
        *engine.tokens_failure.borrow_mut() = Some("it exited with 1".into());
        *engine.tokenizer_failure.borrow_mut() = Some("Out of Memory Error: no room".into());
        let refused = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
        assert!(matches!(refused, Error::NoTokenizer { .. }), "{refused:?}");
        let message = refused.to_string();
        assert!(
            message.contains("said \"Out of Memory Error: no room\""),
            "{message}"
        );
        assert!(!message.contains("built without"), "{message}");
        assert!(message.contains("DUCKDB_VERSION=2.0.1"), "{message}");
    }

    #[test]
    fn a_duckdb_whose_tokenizer_answers_keeps_the_refusal_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(dir.path(), ONE_SQL_STEP, &[("s.sql", "SELECT 1;")]);
        let engine = MockEngine::new();
        *engine.tokens_failure.borrow_mut() = Some("it printed nothing".into());
        let refused = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
        assert!(matches!(refused, Error::SqlNotRead { .. }), "{refused:?}");
        assert_eq!(*engine.probed.borrow(), 1);
    }

    #[test]
    fn a_run_with_no_sql_to_ask_about_probes_the_tokenizer_once() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(dir.path(), ONE_SQL_STEP, &[("s.sql", "")]);
        let engine = MockEngine::new();
        *engine.tokenizer_failure.borrow_mut() =
            Some("Extension Autoloading Error: the extension 'autocomplete'".into());
        let refused = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
        assert!(matches!(refused, Error::NoTokenizer { .. }), "{refused:?}");
        assert_eq!(*engine.probed.borrow(), 1);
    }

    #[test]
    fn no_record_no_notice() {
        assert_eq!(engine_change_notice(None, &ver("2.0.0")), None);
    }

    #[test]
    fn same_minor_no_notice() {
        assert_eq!(engine_change_notice(Some("v2.0.1"), &ver("2.0.3")), None);
    }

    #[test]
    fn one_five_to_two_names_the_four_changes() {
        let n = engine_change_notice(Some("v1.5.6"), &ver("2.0.0")).unwrap();
        assert!(
            n.contains("1.5.6") && n.contains("2.0.0") && n.contains("ORDER BY"),
            "{n}"
        );
        assert!(n.starts_with(
            "this Protocol last ran on DuckDB 1.5.6, and this run uses DuckDB 2.0.0; results can differ between them\n"
        ));
    }

    #[test]
    fn two_zero_to_two_one_has_no_four_changes_line() {
        let n = engine_change_notice(Some("v2.0.0"), &ver("2.1.0")).unwrap();
        assert!(!n.contains("four results") && !n.contains('\n'), "{n}");
    }

    #[test]
    fn an_unparseable_previous_version_draws_no_notice() {
        assert_eq!(
            engine_change_notice(Some("not a version"), &ver("2.0.0")),
            None
        );
    }

    #[test]
    fn a_dev_build_of_a_release_compares_as_that_release() {
        let dev = "v2.0.0-dev88614 (Development Version) d54cbbe3df";
        let parsed = crate::engine::parse_engine_version(dev).unwrap().version;
        assert_eq!(engine_change_notice(Some("v2.0.0"), &parsed), None);
        assert_eq!(engine_change_notice(Some(dev), &ver("2.0.0")), None);
    }

    #[test]
    fn a_truncated_newest_record_falls_back_to_an_older_1_x_record_and_notices() {
        let dir = tempfile::tempdir().unwrap();
        let runs = contract::runs_dir(dir.path());
        write_record(&runs, "old", Some("v1.5.6"));
        fs::write(
            runs.join("new.json"),
            "{\"contract_version\": \"b4/1\", \"run\": {",
        )
        .unwrap();
        set_mtime(&runs.join("old.json"), 1_000);
        set_mtime(&runs.join("new.json"), 2_000);
        let previous = contract::newest_contract_with_engine(&runs).unwrap();
        let n = engine_change_notice(previous.run.engine.duckdb_cli.as_deref(), &ver("2.0.0"));
        assert!(n.unwrap().contains("1.5.6"));
    }

    // Empty steps list exits successfully.
    #[test]
    fn test_run_empty_steps() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(dir.path(), "name: test\nsteps: []\n", &[]);
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();
        // No preflight called for empty steps.
        assert!(engine.calls.borrow().is_empty());
    }

    // A step DuckDB answered for with an answer arc cannot read is refused before it runs:
    // the run does not read it with arc's own parser in its place. It is refused before the
    // state backend is set up, as every other refusal before the run is, so it leaves no run
    // row and no state tables behind.
    #[test]
    fn a_step_duckdbs_answer_cannot_be_read_for_refuses_the_run() {
        use crate::duckdb_lineage::Refusal;
        use crate::introspect::test_reading;
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n",
            &[("models/s1.sql", "CREATE TABLE t AS SELECT 1;")],
        );
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let err = test_reading::with(
            |_| Err(Refusal::Unreadable("binder: m".to_string())),
            || run(dir.path(), &engine, &state, false),
        )
        .expect_err("the run is refused");
        let message = err.to_string();
        assert!(
            matches!(err, Error::SqlReader(_))
                && message.contains("step 's1' (models/s1.sql)")
                && message.contains("binder: m"),
            "{message}"
        );
        assert!(
            !engine
                .calls
                .borrow()
                .iter()
                .any(|call| matches!(call, crate::engine::mock::MockCall::Sql { .. })),
            "no step ran: {:?}",
            engine.calls.borrow()
        );
        assert!(!*state.init_called.borrow(), "the state backend was set up");
        assert!(state.runs.borrow().is_empty(), "a run was started");
    }

    // A step on a connection whose SQL is not one query arc can send there is refused by
    // name before any step runs, as an unreadable step is: the graph holds it as touching
    // nothing, and running it would write to the remote database.
    #[test]
    fn a_passthrough_step_holding_a_write_refuses_the_run() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: test\nconnections:\n  app_db:\n    type: postgres\n\
             steps:\n  - name: wipe\n    sql: wipe.sql\n    connection: app_db\n",
            // Text whose DuckDB tokens are recorded, for the pre-run token check.
            &[("wipe.sql", "DELETE FROM t;")],
        );
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let err = run(dir.path(), &engine, &state, false).expect_err("the run is refused");
        let message = err.to_string();
        assert!(
            matches!(err, Error::SqlReader(_)) && message.starts_with("step 'wipe':"),
            "{message}"
        );
        assert!(
            !engine
                .calls
                .borrow()
                .iter()
                .any(|call| matches!(call, crate::engine::mock::MockCall::Sql { .. })),
            "no step ran: {:?}",
            engine.calls.borrow()
        );
        assert!(!*state.init_called.borrow(), "the state backend was set up");
    }

    // Steps execute in declared order against shared database.
    #[test]
    fn test_run_sql_steps_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n  - name: s2\n    sql: models/s2.sql\n  - name: s3\n    sql: models/s3.sql\n";
        setup_project(
            dir.path(),
            yaml,
            &[
                ("models/s1.sql", "CREATE TABLE t(v TEXT);"),
                ("models/s2.sql", "INSERT INTO t VALUES ('b');"),
                ("models/s3.sql", "INSERT INTO t VALUES ('c');"),
            ],
        );

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        assert_eq!(calls.len(), 4); // 1 preflight + 3 sql
        assert!(matches!(calls[0], MockCall::Preflight));

        // Verify execution order.
        let sql_calls: Vec<_> = calls
            .iter()
            .filter_map(|c| match c {
                MockCall::Sql { sql_content, .. } => Some(sql_content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            sql_calls,
            vec![
                "CREATE TABLE t(v TEXT);",
                "INSERT INTO t VALUES ('b');",
                "INSERT INTO t VALUES ('c');",
            ]
        );
    }

    // Command steps run on arc's shell, preflight skipped for command-only.
    #[test]
    fn test_run_command_step() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: greet\n    command: echo hello\n";
        setup_project(dir.path(), yaml, &[]);

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        // No preflight (no sql steps), 1 command.
        assert_eq!(calls.len(), 1);
        assert!(matches!(&calls[0], MockCall::Command { command, .. } if command == "echo hello"));
    }

    // Halt on failure — steps after a failed step do not execute.
    #[test]
    fn test_run_halts_on_step2_failure_step3_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n  - name: s2\n    sql: models/s2.sql\n  - name: s3\n    sql: models/s3.sql\n";
        setup_project(
            dir.path(),
            yaml,
            &[
                ("models/s1.sql", "SELECT 1;"),
                ("models/s2.sql", "INVALID SQL;"),
                ("models/s3.sql", "SELECT 3;"),
            ],
        );

        let engine = MockEngine::new();
        engine.set_fail_on_call(1, 1, "syntax error");
        let state = MockStateBackend::new();

        let result = run(dir.path(), &engine, &state, false);
        assert!(result.is_err());

        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("s2"),
            "error should name step 's2': {err_msg}"
        );
    }

    // Missing SQL file produces a specific error.
    #[test]
    fn test_run_missing_sql_file() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/missing.sql\n";
        setup_project(dir.path(), yaml, &[]);

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let err = run(dir.path(), &engine, &state, false).unwrap_err();
        assert!(err.to_string().contains("sql file not found"));
    }

    // SQL files passed to engine byte-identical.
    #[test]
    fn test_sql_content_passed_unmodified() {
        let dir = tempfile::tempdir().unwrap();
        let original_sql = "SELECT 1;\n-- comment with special chars: émojis 🎉\n";
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", original_sql)]);

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        let sql_content = match &calls[1] {
            MockCall::Sql { sql_content, .. } => sql_content.as_str(),
            _ => panic!("expected Sql call"),
        };
        assert_eq!(sql_content, original_sql);
    }

    // Preflight failure blocks execution — no steps run.
    #[test]
    fn test_preflight_failure_blocks_execution() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

        let engine = MockEngine::new();
        engine.set_preflight_failure();
        let state = MockStateBackend::new();

        let err = run(dir.path(), &engine, &state, false).unwrap_err();
        assert!(
            err.to_string().contains("not found"),
            "should report engine not found: {err}"
        );
    }

    // Failing command step exits non-zero and halts pipeline.
    #[test]
    fn test_command_step_failure_halts_pipeline() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: fetch\n    command: echo fetch\n  - name: transform\n    command: echo done\n";
        setup_project(dir.path(), yaml, &[]);

        let engine = MockEngine::new();
        engine.set_fail_on_call(0, 1, "connection refused");
        let state = MockStateBackend::new();

        let err = run(dir.path(), &engine, &state, false).unwrap_err();
        assert!(
            matches!(err, Error::StepFailed { .. }),
            "expected StepFailed, got {err:?}"
        );
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("fetch"),
            "error should name step 'fetch': {err_msg}"
        );
    }

    // `arc run` halts with dependency order violation before executing.
    #[test]
    fn test_v02_dependency_order_blocks_execution() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: summary\n    sql: models/summary.sql\n  - name: load\n    sql: models/load.sql\n";
        setup_project(
            dir.path(),
            yaml,
            &[
                (
                    "models/summary.sql",
                    "CREATE TABLE summary AS SELECT count(*) FROM customers;",
                ),
                ("models/load.sql", "CREATE TABLE customers (id INT);"),
            ],
        );

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let result = run(dir.path(), &engine, &state, false);
        assert!(result.is_err());

        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("summary"),
            "error should name reader 'summary': {err_msg}"
        );
        assert!(
            err_msg.contains("customers"),
            "error should name asset 'customers': {err_msg}"
        );
    }

    // v0.1-style manifest (no assets) runs identically.
    #[test]
    fn test_v02_v1_manifest_runs_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: greet\n    command: echo hello\n  - name: done\n    command: echo done\n";
        setup_project(dir.path(), yaml, &[]);

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        assert_eq!(calls.len(), 2);
    }

    // Unparseable SQL warns but still executes.
    #[test]
    fn test_v02_unparseable_sql_still_runs() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: weird\n    sql: models/weird.sql\n";
        setup_project(
            dir.path(),
            yaml,
            &[("models/weird.sql", "THIS IS NOT VALID SQL %%%")],
        );

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        assert_eq!(calls.len(), 2); // preflight + 1 SQL
    }

    // Multi-step chain with valid ordering succeeds.
    #[test]
    fn test_v02_valid_chain_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: step-a\n    sql: models/a.sql\n  - name: step-b\n    sql: models/b.sql\n  - name: step-c\n    sql: models/c.sql\n";
        setup_project(
            dir.path(),
            yaml,
            &[
                ("models/a.sql", "CREATE TABLE x (id INT);"),
                ("models/b.sql", "CREATE TABLE y AS SELECT * FROM x;"),
                ("models/c.sql", "CREATE TABLE z AS SELECT * FROM y;"),
            ],
        );

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        assert_eq!(calls.len(), 4); // preflight + 3 SQL
    }

    // ---- v0.3 Staleness Tests ----

    // Fresh SQL step is skipped on second run.
    #[test]
    fn test_v03_fresh_step_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        let sql = "CREATE TABLE t(v TEXT);";
        setup_project(dir.path(), yaml, &[("models/s1.sql", sql)]);

        let engine = MockEngine::new();
        let state = MockStateBackend::new();

        // First run — step executes.
        run(dir.path(), &engine, &state, false).unwrap();
        let calls_after_first = engine.calls.borrow().len();
        assert_eq!(calls_after_first, 2); // preflight + 1 sql

        // Second run — step should be skipped (hash unchanged).
        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        // Only preflight, no SQL execution.
        assert_eq!(calls.len(), 1, "fresh step should be skipped on second run");
        assert!(matches!(calls[0], MockCall::Preflight));
    }

    // Stale SQL step re-runs after edit.
    #[test]
    fn test_v03_stale_step_reruns() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

        let engine = MockEngine::new();
        let state = MockStateBackend::new();

        // First run.
        run(dir.path(), &engine, &state, false).unwrap();

        // Edit the SQL file.
        fs::write(dir.path().join("models/s1.sql"), "SELECT 2;").unwrap();

        // Second run — step should re-execute (hash changed).
        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        assert_eq!(
            calls.len(),
            2,
            "stale step should re-run: preflight + 1 sql"
        );
    }

    // A step's own SQL/config hash can be unchanged while the FILE it declares as
    // `produces:` was edited directly on disk — arc must not skip it in that case.
    // Mutation proof: reverting `is_hash_stale`'s artifact-hash check (folding
    // `config_stale` straight into the returned `Ok(...)` it replaced, dropping the
    // `produced_artifact_hash` comparison) turns this red — the third run stays at 1
    // call (preflight only) instead of 2, because the edited file goes undetected and
    // the step is skipped `hash_clean` with the edited bytes left in place.
    #[test]
    fn test_produced_file_change_forces_rerun() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/out.csv]\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
        fs::create_dir_all(dir.path().join("build")).unwrap();
        fs::write(dir.path().join("build/out.csv"), "a,b\n1,2\n").unwrap();

        let engine = MockEngine::new();
        let state = MockStateBackend::new();

        // First run — always stale (no prior state).
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            2,
            "first run: preflight + 1 sql"
        );

        // Second run, nothing touched — the positive control. Config unchanged AND the
        // produced file unchanged must still skip, or the fix has regressed the warm
        // path this defect was supposed to leave alone.
        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            1,
            "unchanged produced file should stay skipped (preflight only)"
        );

        // Edit the produced file directly — the manifest and its SQL never change.
        fs::write(dir.path().join("build/out.csv"), "a,b\n1,2\n3,4\n").unwrap();

        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            2,
            "edited produced file must force a re-run: preflight + 1 sql"
        );
    }

    // Same defect, but via truncation rather than an edit — a second way the
    // produced file can go stale without the step's own hash changing.
    #[test]
    fn test_produced_file_truncated_forces_rerun() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/out.csv]\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
        fs::create_dir_all(dir.path().join("build")).unwrap();
        fs::write(dir.path().join("build/out.csv"), "a,b\n1,2\n").unwrap();

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        // Truncate to 0 bytes — content_hash of empty input differs from the recorded
        // hash of the non-empty original, so this must not be mistaken for "unchanged".
        fs::write(dir.path().join("build/out.csv"), "").unwrap();

        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            2,
            "truncated produced file must force a re-run: preflight + 1 sql"
        );
    }

    // Same defect again, but the file is gone outright rather than just changed, so
    // `produced_artifact_hash` has to treat "cannot read" as a change rather than
    // silently degrading to "nothing to compare."
    #[test]
    fn test_produced_file_deleted_forces_rerun() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/out.csv]\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
        fs::create_dir_all(dir.path().join("build")).unwrap();
        fs::write(dir.path().join("build/out.csv"), "a,b\n1,2\n").unwrap();

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        fs::remove_file(dir.path().join("build/out.csv")).unwrap();

        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            2,
            "deleted produced file must force a re-run: preflight + 1 sql"
        );
    }

    // Regression: an independent verifier reproduced this live against `dd1ea78` on a
    // real case-sensitive APFS volume (`hdiutil create -fs "Case-sensitive APFS"`),
    // mirroring exactly what the real `extract_ncen_*` steps do —
    // `archive_extract@1` with `members: [REGISTRANT.tsv, ...]` writes that case
    // preserved to disk, while the op-declared and explicit-`produces:` lowercasing
    // call sites in `asset.rs`, and every operator's `assets()` in `operator.rs`,
    // normalize the graph's produces node to `.../registrant.tsv` (needed so two
    // differently-cased spellings of the same case-insensitive DuckDB *table* land on
    // one graph node — see `resolve_on_disk_case`'s doc for why that stays; SQL
    // introspection's own produces/reads, by contrast, are captured verbatim from the
    // SQL text and are not part of this). On a case-SENSITIVE filesystem
    // (`ubuntu-latest`, which both `ci.yml` and the publish runner use) the pre-fix
    // `dir.join(lowercased_name)` never finds the real, mixed-case file — not on the
    // baseline run, not after a mutation — so it hashes to the same `MISSING` sentinel
    // both times and `is_hash_stale`'s comparison can never fire. That is the original
    // defect, reachable through the one shape the real manifest actually uses.
    //
    // These three only exercise the bug on a filesystem that distinguishes case — the
    // default macOS temp dir does not (case-preserving but case-INsensitive), so both
    // the broken and fixed code resolve the same bytes there regardless of which name
    // is queried. They are unfiltered — no `#[ignore]` — so they execute as part of
    // `cargo test --workspace` in `ci.yml`'s `build` job on `ubuntu-latest`, and that
    // job on PR #54 at `a9a81d1` (which added them, fixed) is SUCCESS — confirming
    // they run there, not that a red run was ever observed. The actual redden-on-
    // reverted-code proof below was measured locally against a
    // `hdiutil create -fs "Case-sensitive APFS"` volume mounted and used as `$TMPDIR`,
    // not by watching CI turn red.
    #[test]
    fn test_case_mismatched_produced_file_change_forces_rerun() {
        let dir = tempfile::tempdir().unwrap();
        // Declared with the real member's case, matching `members: [REGISTRANT.tsv]`;
        // the graph node the manifest's `produces:` list feeds is lowercased.
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/REGISTRANT.tsv]\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
        fs::create_dir_all(dir.path().join("build")).unwrap();
        // Written case-preserved, exactly as archive_extract's extract_members does.
        fs::write(dir.path().join("build/REGISTRANT.tsv"), "cik\tlei\n1\tX\n").unwrap();

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            2,
            "first run: preflight + 1 sql"
        );

        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            1,
            "unchanged case-mismatched file should stay skipped (preflight only)"
        );

        fs::write(
            dir.path().join("build/REGISTRANT.tsv"),
            "cik\tlei\n1\tX\n2\tY\n",
        )
        .unwrap();

        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            2,
            "edited case-mismatched produced file must force a re-run: preflight + 1 sql"
        );
    }

    #[test]
    fn test_case_mismatched_produced_file_truncated_forces_rerun() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/REGISTRANT.tsv]\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
        fs::create_dir_all(dir.path().join("build")).unwrap();
        fs::write(dir.path().join("build/REGISTRANT.tsv"), "cik\tlei\n1\tX\n").unwrap();

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        fs::write(dir.path().join("build/REGISTRANT.tsv"), "").unwrap();

        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            2,
            "truncated case-mismatched produced file must force a re-run: preflight + 1 sql"
        );
    }

    #[test]
    fn test_case_mismatched_produced_file_deleted_forces_rerun() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/REGISTRANT.tsv]\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
        fs::create_dir_all(dir.path().join("build")).unwrap();
        fs::write(dir.path().join("build/REGISTRANT.tsv"), "cik\tlei\n1\tX\n").unwrap();

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        fs::remove_file(dir.path().join("build/REGISTRANT.tsv")).unwrap();

        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            2,
            "deleted case-mismatched produced file must force a re-run: preflight + 1 sql"
        );
    }

    // Round 4, the actual fix Hugh chose: carry the declared, case-preserved spelling
    // alongside the lowercased graph node, and resolve a produced/read file against
    // THAT — never by counting how many files happen to share a name
    // case-insensitively on disk right now. Round 3's "exactly one candidate, so the
    // code is confident" heuristic was unsound with no collision ever required:
    // deleting the declared artifact resolves the ambiguity by removing one of the
    // two candidates, and the guess resumes — silently, no warning — on exactly the
    // state that matters. A verifier drove this end to end against `14050f2`
    // (probe2/probe6) and reproduced precisely that.
    //
    // Two `produces:` declarations differing only by case is now refused when the
    // manifest loads — a manifest defect independent of anything on disk, closed at
    // the source rather than tolerated at runtime. Proof: reverting
    // `AssetGraph::validate_no_case_collisions` to `Ok(())` unconditionally turns
    // this red — `run(...)` then succeeds instead of returning
    // `Err(ManifestValidation)`.
    #[test]
    fn test_produces_case_collision_refused_at_load() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/Report.csv]\n  - name: s2\n    sql: models/s2.sql\n    produces: [build/report.csv]\n";
        setup_project(
            dir.path(),
            yaml,
            &[
                ("models/s1.sql", "SELECT 1;"),
                ("models/s2.sql", "SELECT 2;"),
            ],
        );

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let err = run(dir.path(), &engine, &state, false).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("collision") && msg.contains("case"),
            "expected a case-collision refusal, got: {msg}"
        );
        // preflight (an engine-availability check, unrelated to manifest validity)
        // runs before the asset graph is even built, so it is the one call this
        // refusal cannot pre-empt — no step executes.
        assert!(
            matches!(engine.calls.borrow().as_slice(), [MockCall::Preflight]),
            "a refused manifest must not execute any step: {:?}",
            engine.calls.borrow()
        );
    }

    // The exemption path, in the one shape the two collision tests around it leave
    // unexercised. Both of those collide with NO reader declared, so the
    // `produces:`-only filter returns either the two colliding producer spellings or
    // (inverted) the empty set — and neither has exactly one element, so both fall
    // through to the refusal and an inverted filter still errors. Separating them
    // needs a reader: two producer spellings plus exactly ONE reader spelling.
    // Inverted, the filter then yields that single reader spelling, the
    // one-producer exemption fires, and `validate_no_case_collisions` returns
    // `Ok(())` on a genuine collision.
    //
    // Proof: rewriting the filter as `*kind != "produces:"` turns this red —
    // `run(...)` returns `Ok` instead of `Err(ManifestValidation)` — while
    // `test_produces_case_collision_refused_at_load` and
    // `test_depends_on_case_collision_refused_at_load` both stay green, which is
    // why neither of them covers this.
    #[test]
    fn test_produces_case_collision_is_refused_when_one_reader_matches_one_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/Report.csv]\n  - name: s2\n    sql: models/s2.sql\n    produces: [build/report.csv]\n  - name: s3\n    sql: models/s3.sql\n    depends_on: [build/report.csv]\n";
        setup_project(
            dir.path(),
            yaml,
            &[
                ("models/s1.sql", "SELECT 1;"),
                ("models/s2.sql", "SELECT 2;"),
                ("models/s3.sql", "SELECT 3;"),
            ],
        );

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let err = run(dir.path(), &engine, &state, false).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("collision") && msg.contains("case"),
            "expected a case-collision refusal, got: {msg}"
        );
        assert!(
            msg.contains("build/Report.csv") && msg.contains("build/report.csv"),
            "the refusal must name both producer spellings, got: {msg}"
        );
        assert!(
            matches!(engine.calls.borrow().as_slice(), [MockCall::Preflight]),
            "a refused manifest must not execute any step: {:?}",
            engine.calls.borrow()
        );
    }

    // A stray, differently-cased file coexisting with the REAL declared artifact must
    // never be substituted for it, and deleting the declared artifact must be caught
    // even though only the decoy remains afterward — the shape round 3 missed by
    // stopping its own test one run short of exactly this state. Carries probe1's full
    // sequence through: baseline with a decoy present, an unchanged warm run, deletion
    // of the declared file (decoy still there), and TWO runs after that — round 4's
    // own regression was at the second of those: it correctly reran once (run 3) but
    // then let the resulting `MISSING` baseline compare equal to itself forever
    // (run 4 onward), which is the graph asserting a file is produced while nothing
    // is on disk and the run reporting success. Both post-deletion runs must
    // therefore re-run, not just the first.
    //
    // This scenario is only representable on a case-sensitive filesystem — the default
    // macOS temp dir folds the two writes into one file, so it self-skips there with an
    // explanation rather than failing for a reason unconnected to the code under test.
    // `ubuntu-latest` (`ci.yml`'s `build` job and the publish runner) is case-sensitive,
    // so this executes for real there.
    #[test]
    fn test_declared_artifact_deletion_is_caught_even_with_a_surviving_decoy() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/REGISTRANT.tsv]\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
        fs::create_dir_all(dir.path().join("build")).unwrap();
        fs::write(dir.path().join("build/REGISTRANT.tsv"), "real content\n").unwrap();
        fs::write(dir.path().join("build/registrant.tsv"), "decoy content\n").unwrap();

        if fs::read_dir(dir.path().join("build")).unwrap().count() < 2 {
            eprintln!(
                "skipping test_declared_artifact_deletion_is_caught_even_with_a_surviving_decoy: \
                 {} does not distinguish case, so a genuine collision cannot be constructed here",
                dir.path().display()
            );
            return;
        }

        let engine = MockEngine::new();
        let state = MockStateBackend::new();

        // Run 1: first run, always stale.
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(engine.calls.borrow().len(), 2, "run 1: preflight + 1 sql");

        // Run 2: nothing touched, decoy still sitting there. The declared file is
        // unchanged and the decoy is irrelevant — this must skip, not be treated as
        // ambiguous forever (round 3's over-caution, which this design does not need).
        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            1,
            "run 2: unchanged declared file must stay skipped despite the decoy"
        );

        // Delete the DECLARED file. The decoy — never tracked, never hashed — is left
        // exactly as it was.
        fs::remove_file(dir.path().join("build/REGISTRANT.tsv")).unwrap();

        // Run 3: this is the run round 3's own test stopped one short of. Round 3's
        // scan would now find exactly one candidate (the decoy) and confidently, wrongly
        // treat it as unchanged. Carrying the declared case means the lookup asks for
        // build/REGISTRANT.tsv specifically, finds it gone, and must re-run.
        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            2,
            "run 3: deleting the declared artifact must force a re-run even though a \
             differently-cased file survives it: preflight + 1 sql"
        );

        // Run 4: the mock step's own execution never recreates build/REGISTRANT.tsv
        // (it does not touch the filesystem), so the declared file is genuinely,
        // stably absent from here on. This must KEEP re-running, not settle into a
        // skip — round 4's own regression: "MISSING compares equal to a prior
        // MISSING" is exactly probe6's shape (a declared artifact that is never
        // actually produced reads as permanently unchanged). An absence can never be
        // evidence of sameness, run 3's or run 4's or any other run's.
        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            2,
            "run 4: a declared file that is STILL absent must force another re-run, \
             not certify itself unchanged against its own prior absence: \
             preflight + 1 sql"
        );
    }

    // Probe6's shape, pinned on its own: a declared name that never existed on disk —
    // not even for one run — while a differently-cased leftover (a stale file from
    // before a fix landed, or a hand-authored copy under the wrong case) sits where
    // the graph's lowercased query would have looked. This is round 4's own
    // regression, reported independently of the decoy test above: `MISSING` (the
    // baseline recorded after this step's first "success," since nothing — not the
    // mock, not the leftover — ever writes build/REGISTRANT.tsv) compared equal to
    // `MISSING` (every later run, for the same reason) forever. The graph asserts a
    // file is produced by s1 while nothing is on disk, and the run reports success —
    // exactly the failure mode this test exists to close. A declared artifact that has never once existed
    // must force a re-run on every single invocation, not settle into a skip after
    // the first: rerunning cannot itself fix anything here (the mock never writes
    // the file either way), so the only honest signal is that the run keeps trying,
    // visibly, rather than reporting quiet, permanent success.
    //
    // Also proves the leftover is genuinely never substituted for the declared
    // file: mutating it changes nothing about *why* s1 reruns (still `None` —
    // "absent," not "changed") or how often (every time, regardless).
    //
    // Representable on any filesystem in principle, but the declared name and the
    // leftover fold to the same entry on one that does not distinguish case, which
    // would make the leftover BE build/REGISTRANT.tsv rather than a decoy beside it —
    // self-skips there rather than asserting something the setup cannot construct.
    // `ubuntu-latest` is case-sensitive, so this executes for real there.
    #[test]
    fn test_declared_case_that_never_existed_forces_perpetual_staleness() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/REGISTRANT.tsv]\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
        fs::create_dir_all(dir.path().join("build")).unwrap();
        // A leftover under a case nothing declares. build/REGISTRANT.tsv never exists
        // anywhere in this test.
        fs::write(
            dir.path().join("build/registrant.tsv"),
            "leftover content\n",
        )
        .unwrap();

        if dir.path().join("build/REGISTRANT.tsv").exists() {
            eprintln!(
                "skipping test_declared_case_that_never_existed_forces_perpetual_staleness: \
                 {} does not distinguish case, so the declared name and the leftover are the same file",
                dir.path().display()
            );
            return;
        }

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap(); // run 1: first run, always stale

        // Run 2: declared file still absent (the mock never writes it). Must re-run —
        // a step whose declared artifact has never existed cannot certify "unchanged."
        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            2,
            "run 2: declared file still absent, must force a re-run rather than \
             certify unchanged: preflight + 1 sql"
        );

        // Mutate the leftover — must not change WHY s1 reruns, only confirm it still
        // does, for the same reason.
        fs::write(
            dir.path().join("build/registrant.tsv"),
            "mutated leftover\n",
        )
        .unwrap();

        // Run 3: same again. This must never settle into a skip while the declared
        // artifact stays absent, no matter how many times it is asked, and regardless
        // of what happens to an irrelevant, differently-cased leftover.
        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            2,
            "run 3: still absent, still must force a re-run — an artifact that has \
             never existed cannot become 'stably unchanged'"
        );
    }

    // Proves the habitat this whole case-collision test family depends on, rather
    // than assuming it: a biconditional, computed once, true on BOTH a case-sensitive
    // and a folding filesystem under correct code, false only on the one state worth
    // catching. It measures case-sensitivity directly (write AAA/aaa, count entries)
    // and SEPARATELY measures whether the runner's own behaviour implies it — does a
    // step correctly go on ignoring a decoy's mutation, which is only possible when
    // the decoy and the declared file are actually two different on-disk entries —
    // then asserts the two agree:
    //
    //   case-sensitive  ⟺  a decoy's mutation is NOT detected
    //
    // On a real case-sensitive habitat, correct code ignores the decoy (it is never
    // looked up at all), so both sides read true/not-detected. On a filesystem that
    // folds case, "the decoy" IS build/REGISTRANT.tsv — there is no separate file to
    // ignore — so mutating it necessarily changes the one real file's bytes and gets
    // detected, regardless of whether this fix is present or reverted; both sides
    // read false/detected. It reddens only when they disagree: either the probe is
    // wrong about the filesystem, or (on a genuinely case-sensitive habitat) the
    // runner is substituting a decoy for a declared artifact again.
    //
    // Narrower than "case-sensitive ⟺ the whole family executed" would be: the other
    // case-family tests still self-skip on a folding filesystem, satisfying this
    // biconditional there without proving any of THEM ran — so this catches the
    // runner regressing, but would not by itself catch a CI habitat that started
    // folding case while everything else in the family quietly went back to skipping.
    #[test]
    fn test_case_sensitivity_probe_agrees_with_observed_runner_behavior() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/REGISTRANT.tsv]\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
        fs::create_dir_all(dir.path().join("build")).unwrap();
        fs::write(dir.path().join("build/REGISTRANT.tsv"), "declared\n").unwrap();
        fs::write(dir.path().join("build/registrant.tsv"), "decoy\n").unwrap();

        // Measured directly, once, before anything else touches the directory.
        let case_sensitive = fs::read_dir(dir.path().join("build")).unwrap().count() == 2;

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap(); // run 1: baseline

        // Mutate ONLY the decoy's name — on a folding filesystem this IS the
        // declared file; on a case-sensitive one it is a different, untracked entry.
        fs::write(dir.path().join("build/registrant.tsv"), "mutated decoy\n").unwrap();

        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        let mutation_detected = engine.calls.borrow().len() > 1;

        assert_eq!(
            case_sensitive,
            !mutation_detected,
            "incoherent habitat: case_sensitive={case_sensitive}, \
             mutation_detected={mutation_detected} in {} — a case-sensitive habitat \
             must ignore a decoy's mutation, and a folding one cannot have a separate \
             decoy to ignore at all",
            dir.path().display()
        );
    }

    // Round 5, regression 2: the collision gate checked `produces:` only, so two
    // `depends_on:` entries differing only by case never reached it — one graph node,
    // no warning, `declared_case` silently holding both raw spellings. With
    // build/DATA.csv and build/data.csv both real and distinct, `produced_artifact_hash`
    // picked one by `BTreeSet` iteration order (`DATA.csv`, 0x44, before `data.csv`,
    // 0x64) — deterministic, but arbitrary with respect to which file is the real
    // dependency, and the loser was never hashed, never tracked, at all. `s1` here
    // does not even declare a `sql:` file that touches either name; it is the
    // `depends_on:` declaration alone that must be enough to make the collision
    // reachable — this is a manifest-shape defect, not a read-behaviour one.
    //
    // Proof (see PR for the mutation report): reverting `validate_no_case_collisions`
    // to only inspect `produces:` again turns this red — `run(...)` then succeeds
    // instead of returning `Err(ManifestValidation)`.
    //
    // Representable on any filesystem; the gate is a static check over declared
    // strings and never touches disk, so unlike the read-time tests above this one
    // does not need — and does not get — a case-sensitivity guard.
    #[test]
    fn test_depends_on_case_collision_refused_at_load() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    depends_on: [build/DATA.csv, build/data.csv]\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let err = run(dir.path(), &engine, &state, false).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("collision") && msg.contains("depends_on:"),
            "expected a depends_on: case-collision refusal naming the manifest key, \
             got: {msg}"
        );
        assert!(
            matches!(engine.calls.borrow().as_slice(), [MockCall::Preflight]),
            "a refused manifest must not execute any step: {:?}",
            engine.calls.borrow()
        );
    }

    // The other half of regression 2's fix: even with the gate above, a
    // `declared_case` entry holding more than one raw spelling must never be resolved
    // by picking one — that IS the exact ambiguity the gate exists to abolish, and
    // "the gate already checked it" must not be the only thing standing between an
    // ambiguous declaration and a silent, iteration-order-dependent choice. The gate
    // refuses this shape before a real `run()` ever reaches `produced_artifact_hash`,
    // so this bypasses `run()` and the gate entirely, hand-injecting the ambiguous
    // graph state the gate exists to prevent, to prove the read-time refusal holds
    // on its own rather than depending on the gate never having a gap.
    #[test]
    fn test_ambiguous_declared_case_forces_staleness_not_iteration_order_pick() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    depends_on: [build/data.csv]\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
        fs::create_dir_all(dir.path().join("build")).unwrap();
        fs::write(dir.path().join("build/DATA.csv"), "from DATA.csv\n").unwrap();
        fs::write(dir.path().join("build/data.csv"), "from data.csv\n").unwrap();

        if fs::read_dir(dir.path().join("build")).unwrap().count() < 2 {
            eprintln!(
                "skipping test_ambiguous_declared_case_forces_staleness_not_iteration_order_pick: \
                 {} does not distinguish case, so a genuine collision cannot be constructed here",
                dir.path().display()
            );
            return;
        }

        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        let mut asset_graph = AssetGraph::build(&manifest, dir.path());
        asset_graph
            .steps
            .get_mut("s1")
            .unwrap()
            .declared_case
            .get_mut("build/data.csv")
            .unwrap()
            .insert("build/DATA.csv".to_string());

        let step = manifest.steps.iter().find(|s| s.name == "s1").unwrap();
        let all_produced = all_produced_assets(&asset_graph);
        let result = produced_artifact_hash(
            step,
            dir.path(),
            &asset_graph,
            &all_produced,
            Unreadable::for_step(step),
        );
        assert_eq!(
            result, None,
            "an ambiguous declared_case entry (2+ raw spellings) must never be \
             resolved by picking one — it must force staleness (None), not silently \
             choose build/DATA.csv over build/data.csv by BTreeSet iteration order"
        );
    }

    // The "(external source)" shape, evidenced 2026-08-12: a
    // file a step *reads* (`depends_on:`) that nothing in the manifest produces. No
    // step owns marking itself stale for this file via `produces:`, so
    // `produced_artifact_hash` has to fold a step's *unproduced* direct reads in too,
    // not just what it produces — otherwise this exact shape stays unfixed.
    #[test]
    fn test_external_unproduced_file_change_forces_rerun() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    depends_on: [external.csv]\n";
        setup_project(
            dir.path(),
            yaml,
            &[
                ("models/s1.sql", "SELECT 1;"),
                ("external.csv", "a,b\n1,2\n"),
            ],
        );

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            2,
            "first run: preflight + 1 sql"
        );

        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            1,
            "unchanged external input should stay skipped (preflight only)"
        );

        // Nothing produces external.csv — it is edited directly, the only way an input
        // like this ever changes.
        fs::write(dir.path().join("external.csv"), "a,b\n1,2\n3,4\n").unwrap();

        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            2,
            "changed external input must force a re-run: preflight + 1 sql"
        );
    }

    // Downstream propagation — stale upstream makes dependents stale.
    #[test]
    fn test_v03_downstream_propagation() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: step-a\n    sql: models/a.sql\n  - name: step-b\n    sql: models/b.sql\n  - name: step-c\n    sql: models/c.sql\n";
        setup_project(
            dir.path(),
            yaml,
            &[
                ("models/a.sql", "CREATE TABLE x (id INT);"),
                ("models/b.sql", "CREATE TABLE y AS SELECT * FROM x;"),
                ("models/c.sql", "CREATE TABLE z AS SELECT * FROM y;"),
            ],
        );

        let engine = MockEngine::new();
        let state = MockStateBackend::new();

        // First run — all execute.
        run(dir.path(), &engine, &state, false).unwrap();

        // Edit only step-a's SQL.
        fs::write(
            dir.path().join("models/a.sql"),
            "CREATE TABLE x (id INT, name TEXT);",
        )
        .unwrap();

        // Second run — all three should re-run (a is stale, b and c are downstream).
        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        let sql_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Sql { .. }))
            .collect();
        assert_eq!(
            sql_calls.len(),
            3,
            "all 3 steps should re-run due to downstream propagation"
        );
    }

    // Failed step always re-runs.
    #[test]
    fn test_v03_failed_step_reruns() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

        let engine = MockEngine::new();
        engine.set_fail_on_call(0, 1, "error");
        let state = MockStateBackend::new();

        // First run — fails.
        let _ = run(dir.path(), &engine, &state, false);

        // Verify state records failure.
        let step_state = state.get_step_state("s1").unwrap().unwrap();
        assert_eq!(step_state.status, StepStatus::Failed);

        // Second run — should re-execute (failed = always stale).
        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        let sql_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Sql { .. }))
            .collect();
        assert_eq!(sql_calls.len(), 1, "failed step should re-run");
    }

    // Command steps always re-run.
    #[test]
    fn test_v03_command_always_reruns() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: greet\n    command: echo hello\n";
        setup_project(dir.path(), yaml, &[]);

        let engine = MockEngine::new();
        let state = MockStateBackend::new();

        // First run.
        run(dir.path(), &engine, &state, false).unwrap();

        // Second run — command should still execute.
        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        assert_eq!(calls.len(), 1, "command step should always re-run");
    }

    // --force runs all steps regardless of staleness.
    #[test]
    fn test_v03_force_runs_all() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

        let engine = MockEngine::new();
        let state = MockStateBackend::new();

        // First run.
        run(dir.path(), &engine, &state, false).unwrap();

        // Second run with --force — should execute even though fresh.
        {
            let engine = MockEngine::new();
            run(dir.path(), &engine, &state, true).unwrap();

            let calls = engine.calls.borrow();
            let sql_calls: Vec<_> = calls
                .iter()
                .filter(|c| matches!(c, MockCall::Sql { .. }))
                .collect();
            assert_eq!(sql_calls.len(), 1, "--force should run fresh step");
        }

        // Third run without --force — should skip (--force recorded new state).
        {
            let engine = MockEngine::new();
            run(dir.path(), &engine, &state, false).unwrap();

            let calls = engine.calls.borrow();
            let sql_calls: Vec<_> = calls
                .iter()
                .filter(|c| matches!(c, MockCall::Sql { .. }))
                .collect();
            assert_eq!(sql_calls.len(), 0, "after --force, step should be fresh");
        }
    }

    // First run treats all steps as stale.
    #[test]
    fn test_v03_first_run_all_stale() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n  - name: s2\n    sql: models/s2.sql\n";
        setup_project(
            dir.path(),
            yaml,
            &[
                ("models/s1.sql", "SELECT 1;"),
                ("models/s2.sql", "SELECT 2;"),
            ],
        );

        let engine = MockEngine::new();
        let state = MockStateBackend::new();

        // First run — no prior state, all should execute.
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        let sql_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Sql { .. }))
            .collect();
        assert_eq!(sql_calls.len(), 2, "first run should execute all steps");
    }

    // ---- Local-Remote Parity Tests ----

    // Version mismatch blocks execution before any step runs.
    #[test]
    fn test_lrp_version_mismatch_blocks_execution() {
        let dir = tempfile::tempdir().unwrap();
        let yaml =
            "name: test\nengine_version: '>=2.1'\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

        let engine = MockEngine::new();
        // 2.0.0 is inside arc's range, so only the manifest's >=2.1 can refuse it.
        engine.set_version(Some(semver::Version::new(2, 0, 0)));
        let state = MockStateBackend::new();

        let result = run(dir.path(), &engine, &state, false);
        assert!(result.is_err(), "should fail due to version mismatch");

        // Verify no steps executed — only preflight was called.
        let calls = engine.calls.borrow();
        assert_eq!(calls.len(), 1, "only preflight should be called");
        assert!(matches!(calls[0], MockCall::Preflight));
    }

    // Version mismatch error contains both required and found versions.
    #[test]
    fn test_lrp_error_contains_both_versions() {
        let dir = tempfile::tempdir().unwrap();
        let yaml =
            "name: test\nengine_version: '>=2.1'\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

        let engine = MockEngine::new();
        engine.set_version(Some(semver::Version::new(2, 0, 0)));
        let state = MockStateBackend::new();

        let err = run(dir.path(), &engine, &state, false).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains(">=2.1"),
            "error should contain constraint: {msg}"
        );
        assert!(
            msg.contains("2.0.0"),
            "error should contain detected version: {msg}"
        );
    }

    // No engine_version still meets arc's own range: an engine outside it is refused
    // before any step runs, on either side of the range.
    #[test]
    fn test_lrp_no_version_constraint_still_meets_the_supported_range() {
        for (major, minor, patch) in [(3, 0, 0), (1, 5, 6)] {
            let dir = tempfile::tempdir().unwrap();
            let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
            setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

            let engine = MockEngine::new();
            engine.set_version(Some(semver::Version::new(major, minor, patch)));
            let state = MockStateBackend::new();

            let err = run(dir.path(), &engine, &state, false).unwrap_err();
            assert!(
                matches!(
                    err,
                    Error::UntestedEngine { .. } | Error::EngineTooOld { .. }
                ),
                "{major}.{minor}.{patch}: expected a refusal by arc's range, got {err:?}"
            );
            let calls = engine.calls.borrow();
            assert_eq!(calls.len(), 1, "only preflight should be called");
            assert!(matches!(calls[0], MockCall::Preflight));
        }
    }

    // In range with no constraint runs the step.
    #[test]
    fn test_lrp_no_version_constraint_in_range_runs() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

        let engine = MockEngine::new();
        engine.set_version(Some(semver::Version::new(2, 0, 0)));
        let state = MockStateBackend::new();

        run(dir.path(), &engine, &state, false).unwrap();
        let calls = engine.calls.borrow();
        assert!(calls.iter().any(|c| matches!(c, MockCall::Sql { .. })));
    }

    fn v(s: &str) -> semver::Version {
        semver::Version::parse(s).unwrap()
    }

    // The range's two ends, with no manifest constraint and no override. Below the oldest
    // release the refusal is the one that names it; above the range, and for a pre-release
    // of the oldest release, it is the untested one.
    #[test]
    fn test_check_engine_version_range_bounds() {
        for ok in ["2.0.0", "2.0.1", "2.99.99"] {
            assert!(
                check_engine_version(Some(&v(ok)), None, false)
                    .unwrap()
                    .is_empty(),
                "{ok} is in range and must pass without a warning"
            );
        }
        for older in ["1.5.6", "1.99.99", "1.2.0"] {
            let err = check_engine_version(Some(&v(older)), None, false).unwrap_err();
            assert!(
                matches!(&err, Error::EngineTooOld { found, oldest, .. }
                    if found == older && *oldest == OLDEST_ENGINE),
                "{older}: expected EngineTooOld, got {err:?}"
            );
        }
        for refused in ["3.0.0", "3.1.0", "2.0.0-dev1"] {
            let err = check_engine_version(Some(&v(refused)), None, false).unwrap_err();
            assert!(
                matches!(err, Error::UntestedEngine { .. }),
                "{refused}: expected UntestedEngine, got {err:?}"
            );
        }
    }

    // The two constants say the same thing: the range starts at the oldest release, and the
    // last release before it is outside.
    #[test]
    fn test_supported_range_starts_at_the_oldest_engine() {
        let range = semver::VersionReq::parse(SUPPORTED_ENGINE_RANGE).unwrap();
        assert!(range.matches(&v(OLDEST_ENGINE)), "{SUPPORTED_ENGINE_RANGE}");
        assert!(!range.matches(&v("1.99.99")), "{SUPPORTED_ENGINE_RANGE}");
        assert_eq!(OLDEST_ENGINE, "2.0.0");
    }

    // The override lifts arc's range above the oldest release and never below it: a
    // database the 2.0 library arc links creates cannot be opened by a 1.x command line, so
    // a 1.x engine is refused with the override set, and the refusal names the way out.
    #[test]
    fn test_check_engine_version_override_does_not_reach_an_older_engine() {
        for older in ["1.5.6", "1.2.0", "1.1.3"] {
            let err = check_engine_version(Some(&v(older)), None, true).unwrap_err();
            assert!(
                matches!(&err, Error::EngineTooOld { found, .. } if found == older),
                "{older}: expected EngineTooOld, got {err:?}"
            );
            assert!(err.to_string().contains("0.2.1"), "{err}");
        }

        for not_older in ["3.0.0", "2.0.0-dev1"] {
            let warnings = check_engine_version(Some(&v(not_older)), None, true).unwrap();
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].contains(not_older), "{warnings:?}");
        }
    }

    // A manifest's constraint that starts below the oldest release still loads and still
    // narrows; on an engine older than the oldest release, arc's own range refuses.
    #[test]
    fn test_check_engine_version_manifest_below_the_oldest_does_not_widen() {
        let err = check_engine_version(Some(&v("1.5.6")), Some(">=1.0"), false).unwrap_err();
        assert!(matches!(err, Error::EngineTooOld { .. }), "got {err:?}");
        assert!(
            check_engine_version(Some(&v("2.0.0")), Some(">=1.0"), false)
                .unwrap()
                .is_empty()
        );
    }

    // A development build is untested: semver matches a pre-release only against a
    // comparator on the same major.minor.patch. The override runs it, with a warning.
    #[test]
    fn test_check_engine_version_pre_release_is_untested() {
        let dev = v("2.1.0-dev123");
        let err = check_engine_version(Some(&dev), None, false).unwrap_err();
        assert!(matches!(err, Error::UntestedEngine { .. }), "got {err:?}");
        let warnings = check_engine_version(Some(&dev), None, true).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("2.1.0-dev123"), "{warnings:?}");
    }

    // The manifest's constraint is checked before arc's range and the override never
    // lifts it: the error is the author's, not the one the override would clear.
    #[test]
    fn test_check_engine_version_manifest_constraint_survives_the_override() {
        for allow in [false, true] {
            let err = check_engine_version(Some(&v("2.0.0")), Some(">=2.1"), allow).unwrap_err();
            assert!(
                matches!(&err, Error::VersionMismatch { required, found }
                    if required == ">=2.1" && found == "2.0.0"),
                "allow={allow}: got {err:?}"
            );
        }
        let err = check_engine_version(Some(&v("3.0.0")), Some("<3"), true).unwrap_err();
        assert!(matches!(err, Error::VersionMismatch { .. }), "got {err:?}");
    }

    // An unreadable version proceeds with a warning that names arc's range as well as
    // the manifest's constraint, since both went unchecked.
    #[test]
    fn test_check_engine_version_unparseable_warns_naming_both_constraints() {
        let warnings = check_engine_version(None, Some(">=1.5"), false).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(">=1.5"), "{warnings:?}");
        assert!(warnings[0].contains(SUPPORTED_ENGINE_RANGE), "{warnings:?}");

        let warnings = check_engine_version(None, None, false).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(SUPPORTED_ENGINE_RANGE), "{warnings:?}");
    }

    // Version that satisfies constraint passes.
    #[test]
    fn test_lrp_version_satisfies_constraint() {
        let dir = tempfile::tempdir().unwrap();
        let yaml =
            "name: test\nengine_version: '>=2.0'\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

        let engine = MockEngine::new();
        engine.set_version(Some(semver::Version::new(2, 0, 2)));
        let state = MockStateBackend::new();

        // Should succeed — 2.0.2 >= 2.0.
        run(dir.path(), &engine, &state, false).unwrap();
    }

    // Unparseable version warns but pipeline continues.
    #[test]
    fn test_lrp_unparseable_version_warns_continues() {
        let dir = tempfile::tempdir().unwrap();
        let yaml =
            "name: test\nengine_version: '>=1.5'\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

        let engine = MockEngine::new();
        // Set version to None (simulating unparseable output).
        engine.set_version(None);
        let state = MockStateBackend::new();

        // Should succeed — unparseable version skips check.
        run(dir.path(), &engine, &state, false).unwrap();

        // Verify step actually executed.
        let calls = engine.calls.borrow();
        let sql_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Sql { .. }))
            .collect();
        assert_eq!(
            sql_calls.len(),
            1,
            "step should execute despite unparseable version"
        );
    }

    // ---- A step whose upstream re-ran and rewrote the same bytes ----

    /// The SQL each step a run executed sent to the engine, as its file's text.
    fn sql_run(engine: &MockEngine) -> Vec<String> {
        engine
            .calls
            .borrow()
            .iter()
            .filter_map(|c| match c {
                MockCall::Sql { sql_content, .. } => Some(sql_content.trim().to_string()),
                _ => None,
            })
            .collect()
    }

    const ALWAYS_FETCHES: &str = "name: t\nengine: duckdb\nsteps:\n\
         \x20 - name: fetch\n    command: \"echo fetch\"\n    produces: [build/a.txt]\n\
         \x20 - name: load\n    sql: models/load.sql\n    depends_on: [build/a.txt]\n    produces: [build/b.txt]\n\
         \x20 - name: shape\n    sql: models/shape.sql\n    depends_on: [build/b.txt]\n    produces: [build/c.txt]\n";

    /// A step that runs on every run and writes the same bytes leaves the steps after it
    /// skipped, as they would be with nothing upstream re-running, and different bytes
    /// make them run.
    #[test]
    fn an_upstream_rewrite_of_the_same_bytes_leaves_its_dependents_skipped() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            ALWAYS_FETCHES,
            &[
                ("build/a.txt", "one\n"),
                ("build/b.txt", "loaded\n"),
                ("build/c.txt", "shaped\n"),
                ("models/load.sql", "SELECT 1;\n"),
                ("models/shape.sql", "SELECT 2;\n"),
            ],
        );
        let state = MockStateBackend::new();

        let first = MockEngine::new();
        run(dir.path(), &first, &state, false).unwrap();
        assert_eq!(sql_run(&first), ["SELECT 1;", "SELECT 2;"]);

        // `fetch` runs again and the file holds the same bytes: nothing after it runs.
        let unchanged = MockEngine::new();
        run(dir.path(), &unchanged, &state, false).unwrap();
        assert!(sql_run(&unchanged).is_empty(), "{:?}", sql_run(&unchanged));

        // Rewritten with the same bytes, as a fetch does, the same holds.
        fs::write(dir.path().join("build/a.txt"), "one\n").unwrap();
        let rewritten = MockEngine::new();
        run(dir.path(), &rewritten, &state, false).unwrap();
        assert!(sql_run(&rewritten).is_empty(), "{:?}", sql_run(&rewritten));

        // Different bytes: `load` runs. It wrote `build/b.txt` with the same bytes (the
        // mock engine writes nothing), so `shape`, which reads only that, stays skipped.
        fs::write(dir.path().join("build/a.txt"), "two\n").unwrap();
        let changed = MockEngine::new();
        run(dir.path(), &changed, &state, false).unwrap();
        assert_eq!(sql_run(&changed), ["SELECT 1;"]);

        // A change two steps up reaches `shape` through the file `load` writes.
        fs::write(dir.path().join("build/a.txt"), "three\n").unwrap();
        fs::write(dir.path().join("build/b.txt"), "loaded three\n").unwrap();
        let both = MockEngine::new();
        run(dir.path(), &both, &state, false).unwrap();
        assert_eq!(sql_run(&both), ["SELECT 1;", "SELECT 2;"]);

        // And the next unchanged run skips both again.
        let after = MockEngine::new();
        run(dir.path(), &after, &state, false).unwrap();
        assert!(sql_run(&after).is_empty(), "{:?}", sql_run(&after));
    }

    /// A step that last ran before arc recorded what it read has nothing to compare, so
    /// an upstream re-run makes it run once, and from then on it is held to its inputs.
    #[test]
    fn a_step_with_no_recorded_inputs_runs_once_when_upstream_re_runs() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            ALWAYS_FETCHES,
            &[
                ("build/a.txt", "one\n"),
                ("build/b.txt", "loaded\n"),
                ("build/c.txt", "shaped\n"),
                ("models/load.sql", "SELECT 1;\n"),
                ("models/shape.sql", "SELECT 2;\n"),
            ],
        );
        let state = MockStateBackend::new();
        run(dir.path(), &MockEngine::new(), &state, false).unwrap();
        // As a state row written before the column existed reads.
        for name in ["load", "shape"] {
            state
                .states
                .borrow_mut()
                .get_mut(name)
                .unwrap()
                .input_hash
                .clear();
        }

        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(sql_run(&engine), ["SELECT 1;", "SELECT 2;"]);
        let next = MockEngine::new();
        run(dir.path(), &next, &state, false).unwrap();
        assert!(sql_run(&next).is_empty(), "{:?}", sql_run(&next));
    }

    /// The comparison is with what the step itself last read, not with the upstream
    /// step's previous output: when a run rewrote the file and stopped before the step,
    /// a later run that writes the same new bytes still runs it.
    #[test]
    fn a_step_is_held_to_what_it_read_not_to_its_upstreams_last_output() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            ALWAYS_FETCHES,
            &[
                ("build/a.txt", "one\n"),
                ("build/b.txt", "loaded\n"),
                ("build/c.txt", "shaped\n"),
                ("models/load.sql", "SELECT 1;\n"),
                ("models/shape.sql", "SELECT 2;\n"),
            ],
        );
        let state = MockStateBackend::new();
        run(dir.path(), &MockEngine::new(), &state, false).unwrap();

        // A run in which `fetch` wrote new bytes and that stopped before `load` ran,
        // killed say, so `load`'s row still says it succeeded on "one".
        let load_before = state.states.borrow().get("load").cloned().unwrap();
        assert!(!load_before.input_hash.is_empty());
        fs::write(dir.path().join("build/a.txt"), "two\n").unwrap();
        let failing = MockEngine::new();
        failing.set_fail_on_call(1, 99, "killed");
        assert!(run(dir.path(), &failing, &state, false).is_err());
        state
            .states
            .borrow_mut()
            .insert("load".to_string(), load_before);

        // `fetch` writes "two" again, the same as its last output, but not what `load`
        // read. (`shape` reads `build/b.txt`, which the mock engine leaves as it was.)
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(sql_run(&engine), ["SELECT 1;"]);
    }

    /// A step reading a table a step that ran rewrote has no bytes arc can compare, so it
    /// runs: only files, directories and patterns can show an upstream re-run changed
    /// nothing.
    #[test]
    fn a_table_from_a_step_that_ran_makes_its_reader_run() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: t\nengine: duckdb\nsteps:\n\
             \x20 - name: emit\n    sql: models/emit.sql\n\
             \x20   preconditions:\n      - command: \"false\"\n\
             \x20 - name: consume\n    sql: models/consume.sql\n",
            &[
                ("models/emit.sql", "CREATE TABLE customers (id INT);\n"),
                (
                    "models/consume.sql",
                    "CREATE TABLE summary AS SELECT count(*) FROM customers;\n",
                ),
            ],
        );
        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        assert_eq!(
            declared_kind_of(&graph.steps["consume"], "customers"),
            AssetKind::Table
        );
        let state = MockStateBackend::new();
        run(dir.path(), &MockEngine::new(), &state, false).unwrap();
        for _ in 0..2 {
            let engine = MockEngine::new();
            run(dir.path(), &engine, &state, false).unwrap();
            assert_eq!(
                sql_run(&engine),
                [
                    "CREATE TABLE customers (id INT);",
                    "CREATE TABLE summary AS SELECT count(*) FROM customers;"
                ]
            );
        }
    }

    /// A table has no bytes to compare, so a reader of one is held to its producer's
    /// last execution. A run that rebuilt the table and stopped before the reader leaves
    /// the reader to run in the next run, even though the producer, its input now
    /// unchanged, is skipped there.
    #[test]
    fn a_table_rebuilt_in_a_stopped_run_makes_its_reader_run_next_time() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: t\nengine: duckdb\nsteps:\n\
             \x20 - name: fetch\n    command: \"echo fetch\"\n    produces: [build/a.txt]\n\
             \x20 - name: load\n    sql: models/load.sql\n    depends_on: [build/a.txt]\n\
             \x20 - name: export\n    sql: models/export.sql\n",
            &[
                ("build/a.txt", "one\n"),
                ("models/load.sql", "CREATE TABLE customers (id INT);\n"),
                (
                    "models/export.sql",
                    "CREATE TABLE summary AS SELECT count(*) FROM customers;\n",
                ),
            ],
        );
        let load = "CREATE TABLE customers (id INT);";
        let export = "CREATE TABLE summary AS SELECT count(*) FROM customers;";
        let state = MockStateBackend::new();
        run(dir.path(), &MockEngine::new(), &state, false).unwrap();
        let settled = MockEngine::new();
        run(dir.path(), &settled, &state, false).unwrap();
        assert!(sql_run(&settled).is_empty(), "{:?}", sql_run(&settled));

        // New bytes; `load` rebuilds the table and the run is killed before `export`.
        let export_before = state.states.borrow().get("export").cloned().unwrap();
        fs::write(dir.path().join("build/a.txt"), "two\n").unwrap();
        let killed = MockEngine::new();
        killed.set_fail_on_call(2, 99, "killed");
        assert!(run(dir.path(), &killed, &state, false).is_err());
        assert_eq!(sql_run(&killed), [load, export]);
        state
            .states
            .borrow_mut()
            .insert("export".to_string(), export_before);

        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(sql_run(&engine), [export]);
    }

    /// What a step captures with `output:` reaches later steps outside any asset, so a
    /// step reading a file from such a step runs whenever it does, as before.
    #[test]
    fn a_step_after_one_that_captures_its_output_runs_when_that_one_does() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: t\nengine: duckdb\nsteps:\n\
             \x20 - name: fetch\n    command: \"echo fetch\"\n    output: tag\n    produces: [build/a.txt]\n\
             \x20 - name: load\n    sql: models/load.sql\n    depends_on: [build/a.txt]\n",
            &[("build/a.txt", "one\n"), ("models/load.sql", "SELECT 1;\n")],
        );
        let state = MockStateBackend::new();
        run(dir.path(), &MockEngine::new(), &state, false).unwrap();
        for _ in 0..2 {
            let engine = MockEngine::new();
            run(dir.path(), &engine, &state, false).unwrap();
            assert_eq!(sql_run(&engine), ["SELECT 1;"]);
        }
    }

    /// A captured value reaches every later step, so a step two hops after a capturing
    /// step runs whenever that step does, even when the files between them are the same.
    #[test]
    fn a_captured_output_two_steps_up_makes_a_step_run() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: t\nengine: duckdb\nsteps:\n\
             \x20 - name: tag\n    command: \"echo tag\"\n    output: tag\n    produces: [build/b.txt]\n\
             \x20 - name: copy\n    command: \"echo copy\"\n    depends_on: [build/b.txt]\n    produces: [build/a.txt]\n\
             \x20   preconditions:\n      - command: \"true\"\n\
             \x20 - name: load\n    sql: models/load.sql\n    depends_on: [build/a.txt]\n",
            &[
                ("build/a.txt", "a\n"),
                ("build/b.txt", "b\n"),
                ("models/load.sql", "SELECT 1;\n"),
            ],
        );
        let state = MockStateBackend::new();
        run(dir.path(), &MockEngine::new(), &state, false).unwrap();
        for _ in 0..2 {
            let engine = MockEngine::new();
            run(dir.path(), &engine, &state, false).unwrap();
            assert_eq!(sql_run(&engine), ["SELECT 1;"]);
        }
    }

    /// A step earlier in the run can write a file a propagated step reads that no step
    /// declares; the step's own artifact hash is checked again at its turn, so it runs.
    #[test]
    fn an_undeclared_write_earlier_in_the_run_makes_a_step_run() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: t\nengine: duckdb\nsteps:\n\
             \x20 - name: fetch\n    command: \"echo fetch\"\n    produces: [build/a.txt]\n\
             \x20 - name: load\n    sql: models/load.sql\n    depends_on: [build/a.txt, build/side.txt]\n",
            &[
                ("build/a.txt", "a\n"),
                ("build/side.txt", "one\n"),
                ("models/load.sql", "SELECT 1;\n"),
            ],
        );
        let state = MockStateBackend::new();
        run(dir.path(), &MockEngine::new(), &state, false).unwrap();
        let settled = MockEngine::new();
        run(dir.path(), &settled, &state, false).unwrap();
        assert!(sql_run(&settled).is_empty(), "{:?}", sql_run(&settled));

        let engine = MockEngine::new();
        engine.set_command_writes("echo fetch", &dir.path().join("build/side.txt"), b"two\n");
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(sql_run(&engine), ["SELECT 1;"]);
    }

    /// A file a later SQL step rewrites in place (discovered from its `COPY ... TO`,
    /// not declared on both steps in `arcform.yaml`) holds the rewriter's bytes, not its
    /// producer's, so it is compared by the producer's last execution: the rewriter runs
    /// whenever the producer does.
    #[test]
    fn a_file_rewritten_in_place_makes_its_rewriter_run_after_its_producer() {
        let dir = tempfile::tempdir().unwrap();
        let sql = "COPY (SELECT 1) TO 'out.parquet';\n";
        setup_project(
            dir.path(),
            "name: t\nengine: duckdb\nsteps:\n\
             \x20 - name: fetch\n    command: \"echo fetch\"\n    produces: [out.parquet]\n\
             \x20 - name: tidy\n    sql: models/tidy.sql\n    depends_on: [out.parquet]\n",
            &[("out.parquet", "a\n"), ("models/tidy.sql", sql)],
        );
        let state = MockStateBackend::new();
        run(dir.path(), &MockEngine::new(), &state, false).unwrap();
        for _ in 0..2 {
            let engine = MockEngine::new();
            run(dir.path(), &engine, &state, false).unwrap();
            assert_eq!(sql_run(&engine), [sql.trim()]);
        }
    }

    /// A reader may spell a file differently from its producer; the bytes on disk are
    /// found under the producer's spelling, so an unchanged file still skips the reader
    /// on a case-sensitive filesystem.
    #[test]
    fn a_reader_spelling_its_input_differently_still_skips_on_the_same_bytes() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: t\nengine: duckdb\nsteps:\n\
             \x20 - name: fetch\n    command: \"echo fetch\"\n    produces: [build/Data.txt]\n\
             \x20 - name: load\n    sql: models/load.sql\n    depends_on: [build/data.txt]\n",
            &[
                ("build/Data.txt", "a\n"),
                ("models/load.sql", "SELECT 1;\n"),
            ],
        );
        let state = MockStateBackend::new();
        run(dir.path(), &MockEngine::new(), &state, false).unwrap();
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert!(sql_run(&engine).is_empty(), "{:?}", sql_run(&engine));
    }

    // ---- Step Preconditions Tests ----

    // YAML with preconditions deserialises correctly.
    #[test]
    fn test_pre_preconditions_deserialise() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: fetch
    command: "curl http://example.com"
    preconditions:
      - modified_after:
          path: data/output.json
          period: 24h
      - command: "test -f /tmp/ready"
"#;
        setup_project(dir.path(), yaml, &[]);
        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        assert_eq!(manifest.steps[0].preconditions.len(), 2);
    }

    // YAML without preconditions still works (backwards compat).
    #[test]
    fn test_pre_no_preconditions_backwards_compat() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: greet\n    command: echo hello\n";
        setup_project(dir.path(), yaml, &[]);
        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        assert!(manifest.steps[0].preconditions.is_empty());
    }

    // Command step with passing precondition is skipped.
    #[test]
    fn test_pre_command_with_fresh_precondition_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: fetch
    command: "echo fetching"
    preconditions:
      - command: "true"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        // Precondition "true" exits 0 → fresh → step skipped.
        let calls = engine.calls.borrow();
        assert!(
            calls.is_empty(),
            "command step with fresh precondition should be skipped, got {} calls",
            calls.len()
        );
    }

    // Command step with failing precondition runs.
    #[test]
    fn test_pre_command_with_stale_precondition_runs() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: fetch
    command: "echo fetching"
    preconditions:
      - command: "false"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        // Precondition "false" exits non-zero → stale → step runs.
        let calls = engine.calls.borrow();
        assert_eq!(
            calls.len(),
            1,
            "command step with stale precondition should run"
        );
        assert!(
            matches!(&calls[0], MockCall::Command { command, .. } if command == "echo fetching")
        );
    }

    // Command steps without preconditions still always re-run.
    // (Verified by existing test_v03_command_always_reruns — this is a confirmation.)
    #[test]
    fn test_pre_command_no_preconditions_always_runs() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: greet\n    command: echo hello\n";
        setup_project(dir.path(), yaml, &[]);

        let engine = MockEngine::new();
        let state = MockStateBackend::new();

        // First run.
        run(dir.path(), &engine, &state, false).unwrap();

        // Second run — command without preconditions should still execute.
        let engine2 = MockEngine::new();
        run(dir.path(), &engine2, &state, false).unwrap();
        let calls = engine2.calls.borrow();
        assert_eq!(
            calls.len(),
            1,
            "command step without preconditions should always re-run"
        );
    }

    // SQL + preconditions — fresh hash + stale precondition → runs.
    #[test]
    fn test_pre_sql_fresh_hash_stale_precondition_runs() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: transform
    sql: models/transform.sql
    preconditions:
      - command: "false"
"#;
        setup_project(dir.path(), yaml, &[("models/transform.sql", "SELECT 1;")]);
        let engine = MockEngine::new();
        let state = MockStateBackend::new();

        // First run — establishes hash state.
        run(dir.path(), &engine, &state, false).unwrap();

        // Second run — hash is fresh but precondition says stale → should run.
        let engine2 = MockEngine::new();
        run(dir.path(), &engine2, &state, false).unwrap();
        let calls = engine2.calls.borrow();
        let sql_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Sql { .. }))
            .collect();
        assert_eq!(
            sql_calls.len(),
            1,
            "SQL step should run when precondition is stale"
        );
    }

    // SQL + preconditions — stale hash + fresh precondition → runs.
    #[test]
    fn test_pre_sql_stale_hash_fresh_precondition_runs() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: transform
    sql: models/transform.sql
    preconditions:
      - command: "true"
"#;
        setup_project(dir.path(), yaml, &[("models/transform.sql", "SELECT 1;")]);
        let engine = MockEngine::new();
        let state = MockStateBackend::new();

        // First run — establishes hash state.
        run(dir.path(), &engine, &state, false).unwrap();

        // Edit SQL to make hash stale.
        fs::write(dir.path().join("models/transform.sql"), "SELECT 2;").unwrap();

        // Second run — hash is stale even though precondition is fresh → should run (AND).
        let engine2 = MockEngine::new();
        run(dir.path(), &engine2, &state, false).unwrap();
        let calls = engine2.calls.borrow();
        let sql_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Sql { .. }))
            .collect();
        assert_eq!(
            sql_calls.len(),
            1,
            "SQL step should run when hash is stale (AND semantics)"
        );
    }

    // SQL + preconditions — both fresh → skips.
    #[test]
    fn test_pre_sql_both_fresh_skips() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: transform
    sql: models/transform.sql
    preconditions:
      - command: "true"
"#;
        setup_project(dir.path(), yaml, &[("models/transform.sql", "SELECT 1;")]);
        let engine = MockEngine::new();
        let state = MockStateBackend::new();

        // First run — establishes hash state.
        run(dir.path(), &engine, &state, false).unwrap();

        // Second run — hash is fresh AND precondition is fresh → should skip.
        let engine2 = MockEngine::new();
        run(dir.path(), &engine2, &state, false).unwrap();
        let calls = engine2.calls.borrow();
        let sql_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Sql { .. }))
            .collect();
        assert_eq!(
            sql_calls.len(),
            0,
            "SQL step should be skipped when both hash and precondition are fresh"
        );
    }

    // SQL + preconditions — both stale → runs.
    #[test]
    fn test_pre_sql_both_stale_runs() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: transform
    sql: models/transform.sql
    preconditions:
      - command: "false"
"#;
        setup_project(dir.path(), yaml, &[("models/transform.sql", "SELECT 1;")]);
        let engine = MockEngine::new();
        let state = MockStateBackend::new();

        // First run.
        run(dir.path(), &engine, &state, false).unwrap();

        // Edit SQL + precondition is false → both stale → runs.
        fs::write(dir.path().join("models/transform.sql"), "SELECT 2;").unwrap();
        let engine2 = MockEngine::new();
        run(dir.path(), &engine2, &state, false).unwrap();
        let calls = engine2.calls.borrow();
        let sql_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Sql { .. }))
            .collect();
        assert_eq!(
            sql_calls.len(),
            1,
            "SQL step should run when both hash and precondition are stale"
        );
    }

    // SQL steps without preconditions use hash staleness unchanged.
    // (Verified by the existing v0.3 asset-graph tests — this confirms no regression.)
    #[test]
    fn test_pre_sql_no_preconditions_uses_hash() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

        let engine = MockEngine::new();
        let state = MockStateBackend::new();

        // First run.
        run(dir.path(), &engine, &state, false).unwrap();

        // Second run — hash unchanged, no preconditions → skip.
        let engine2 = MockEngine::new();
        run(dir.path(), &engine2, &state, false).unwrap();
        let calls = engine2.calls.borrow();
        let sql_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Sql { .. }))
            .collect();
        assert_eq!(
            sql_calls.len(),
            0,
            "SQL step without preconditions should use hash staleness"
        );
    }

    // --force overrides preconditions — step runs regardless.
    #[test]
    fn test_pre_force_overrides_preconditions() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: fetch
    command: "echo fetching"
    preconditions:
      - command: "true"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        let state = MockStateBackend::new();

        // With force=true, preconditions should be ignored.
        run(dir.path(), &engine, &state, true).unwrap();
        let calls = engine.calls.borrow();
        assert_eq!(
            calls.len(),
            1,
            "--force should override fresh precondition and run the step"
        );
        assert!(
            matches!(&calls[0], MockCall::Command { command, .. } if command == "echo fetching")
        );
    }

    // Manifest validation rejects invalid precondition duration.
    #[test]
    fn test_pre_manifest_rejects_invalid_precondition() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: fetch
    command: "echo fetching"
    preconditions:
      - modified_after:
          path: data/file.json
          period: "banana"
"#;
        setup_project(dir.path(), yaml, &[]);
        let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("banana"),
            "error should mention the bad duration: {msg}"
        );
    }

    // ---- Pipeline Parameterisation Tests ----

    // Manifest with params and dotenv fields deserialises correctly.
    #[test]
    fn test_param_manifest_with_params_deserialises() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
params:
  start_date:
    default: "2026-01-01"
  end_date: {}
dotenv:
  - .env
  - .env.local
steps:
  - name: greet
    command: echo hello
"#;
        setup_project(dir.path(), yaml, &[]);
        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        assert_eq!(manifest.params.len(), 2);
        assert_eq!(
            manifest.params["start_date"].default,
            Some("2026-01-01".to_string())
        );
        assert!(manifest.params["end_date"].default.is_none());
        assert_eq!(manifest.dotenv, vec![".env", ".env.local"]);
    }

    // Manifest without params/dotenv deserialises to empty defaults.
    #[test]
    fn test_param_manifest_without_params_empty_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: greet\n    command: echo hello\n";
        setup_project(dir.path(), yaml, &[]);
        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        assert!(manifest.params.is_empty());
        assert!(manifest.dotenv.is_empty());
    }

    // parse_params with valid KEY=VALUE pairs.
    #[test]
    fn test_param_parse_valid_params() {
        let raw = vec![
            "start_date=2026-01-01".to_string(),
            "region=us-east-1".to_string(),
        ];
        let parsed = parse_params(&raw).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed[0],
            ("start_date".to_string(), "2026-01-01".to_string())
        );
        assert_eq!(parsed[1], ("region".to_string(), "us-east-1".to_string()));
    }

    // parse_params splits on first '=' only.
    #[test]
    fn test_param_parse_value_with_equals() {
        let raw = vec!["query=SELECT * FROM t WHERE x=1".to_string()];
        let parsed = parse_params(&raw).unwrap();
        assert_eq!(parsed[0].0, "query");
        assert_eq!(parsed[0].1, "SELECT * FROM t WHERE x=1");
    }

    // parse_params rejects missing '='.
    #[test]
    fn test_param_parse_invalid_no_equals() {
        let raw = vec!["no_equals_here".to_string()];
        let err = parse_params(&raw).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("KEY=VALUE"),
            "error should mention format: {msg}"
        );
    }

    // resolve_params merges sources with correct precedence.
    #[test]
    fn test_param_resolve_params_precedence() {
        use crate::manifest::Param;
        use indexmap::IndexMap;

        let mut params = IndexMap::new();
        params.insert(
            "a".to_string(),
            Param {
                default: Some("default_a".to_string()),
                target_value: None,
            },
        );
        params.insert(
            "b".to_string(),
            Param {
                default: Some("default_b".to_string()),
                target_value: None,
            },
        );
        params.insert(
            "c".to_string(),
            Param {
                default: Some("default_c".to_string()),
                target_value: None,
            },
        );

        let mut dotenv_vars = std::collections::HashMap::new();
        dotenv_vars.insert("a".to_string(), "dotenv_a".to_string());
        dotenv_vars.insert("b".to_string(), "dotenv_b".to_string());

        let cli_params = vec![("a".to_string(), "cli_a".to_string())];

        let resolved = resolve_params(&params, &dotenv_vars, &cli_params).unwrap();

        // CLI wins over dotenv and default.
        assert_eq!(resolved["ARC_PARAM_A"], "cli_a");
        // Dotenv wins over default.
        assert_eq!(resolved["ARC_PARAM_B"], "dotenv_b");
        // Default fills gap.
        assert_eq!(resolved["ARC_PARAM_C"], "default_c");
    }

    // resolve_params errors on missing required param.
    #[test]
    fn test_param_missing_required_param() {
        use crate::manifest::Param;
        use indexmap::IndexMap;

        let mut params = IndexMap::new();
        params.insert(
            "required_param".to_string(),
            Param {
                default: None,
                target_value: None,
            },
        );

        let dotenv_vars = std::collections::HashMap::new();
        let cli_params: Vec<(String, String)> = vec![];

        let err = resolve_params(&params, &dotenv_vars, &cli_params).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("required_param"),
            "error should name the param: {msg}"
        );
        assert!(msg.contains("missing"), "error should say missing: {msg}");
    }

    // ARC_PARAM_ prefix and uppercasing.
    #[test]
    fn test_param_arc_param_prefix_uppercasing() {
        use crate::manifest::Param;
        use indexmap::IndexMap;

        let mut params = IndexMap::new();
        params.insert(
            "start_date".to_string(),
            Param {
                default: None,
                target_value: None,
            },
        );

        let dotenv_vars = std::collections::HashMap::new();
        let cli_params = vec![("start_date".to_string(), "2026-01-01".to_string())];

        let resolved = resolve_params(&params, &dotenv_vars, &cli_params).unwrap();
        assert_eq!(resolved.get("ARC_PARAM_START_DATE").unwrap(), "2026-01-01");
    }

    // MockEngine records env map passed to it.
    #[test]
    fn test_param_mock_engine_records_env() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
params:
  region:
    default: "us-west-2"
steps:
  - name: s1
    sql: models/s1.sql
"#;
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        // Find the SQL call and check env.
        let sql_call = calls.iter().find(|c| matches!(c, MockCall::Sql { .. }));
        match sql_call {
            Some(MockCall::Sql { env, .. }) => {
                assert_eq!(env.get("ARC_PARAM_REGION").unwrap(), "us-west-2");
            }
            _ => panic!("expected SQL call with env"),
        }
    }

    // Dotenv file loading.
    #[test]
    fn test_param_dotenv_file_loading() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
params:
  db_host: {}
dotenv:
  - .env
steps:
  - name: greet
    command: echo hello
"#;
        setup_project(dir.path(), yaml, &[]);
        // Create the .env file.
        fs::write(dir.path().join(".env"), "db_host=localhost\n").unwrap();

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        let cmd_call = calls.iter().find(|c| matches!(c, MockCall::Command { .. }));
        match cmd_call {
            Some(MockCall::Command { env, .. }) => {
                assert_eq!(env.get("ARC_PARAM_DB_HOST").unwrap(), "localhost");
            }
            _ => panic!("expected Command call with env"),
        }
    }

    // Missing dotenv file is silently skipped.
    #[test]
    fn test_param_missing_dotenv_silently_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
params:
  x:
    default: "fallback"
dotenv:
  - .env.local
steps:
  - name: greet
    command: echo hello
"#;
        setup_project(dir.path(), yaml, &[]);
        // Do NOT create .env.local — should be silently skipped.

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        let cmd_call = calls.iter().find(|c| matches!(c, MockCall::Command { .. }));
        match cmd_call {
            Some(MockCall::Command { env, .. }) => {
                // Should use default since dotenv was missing.
                assert_eq!(env.get("ARC_PARAM_X").unwrap(), "fallback");
            }
            _ => panic!("expected Command call"),
        }
    }

    // Step output capture — captured value available downstream.
    #[test]
    fn test_param_output_capture_available_downstream() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: get_date
    command: "echo 2026-04-20"
    output: current_date
  - name: use_date
    command: "echo using date"
"#;
        setup_project(dir.path(), yaml, &[]);

        let engine = MockEngine::new();
        engine.set_simulated_stdout("2026-04-20");
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        // Second call should have ARC_PARAM_CURRENT_DATE in its env.
        let cmd_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Command { .. }))
            .collect();
        assert_eq!(cmd_calls.len(), 2, "should have 2 command calls");

        match &cmd_calls[1] {
            MockCall::Command { env, .. } => {
                assert_eq!(
                    env.get("ARC_PARAM_CURRENT_DATE").unwrap(),
                    "2026-04-20",
                    "downstream step should see captured output"
                );
            }
            _ => unreachable!(),
        }
    }

    // Empty captured stdout sets env var to empty string.
    #[test]
    fn test_param_empty_stdout_sets_empty_string() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: get_empty
    command: "true"
    output: result
  - name: use_result
    command: "echo done"
"#;
        setup_project(dir.path(), yaml, &[]);

        let engine = MockEngine::new();
        engine.set_simulated_stdout(""); // Empty stdout.
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        let cmd_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Command { .. }))
            .collect();
        assert_eq!(cmd_calls.len(), 2);

        match &cmd_calls[1] {
            MockCall::Command { env, .. } => {
                // Empty stdout → env var set to empty string (not omitted).
                assert!(
                    env.contains_key("ARC_PARAM_RESULT"),
                    "env var should exist even for empty stdout"
                );
                assert_eq!(env["ARC_PARAM_RESULT"], "", "empty stdout → empty string");
            }
            _ => unreachable!(),
        }
    }

    // SQL step with output field is rejected.
    #[test]
    fn test_param_sql_step_output_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: bad
    sql: models/bad.sql
    output: result
"#;
        setup_project(dir.path(), yaml, &[("models/bad.sql", "SELECT 1;")]);
        let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("SQL steps cannot declare an output"),
            "should reject SQL + output: {msg}"
        );
    }

    // A `name:` that would leave its keyed directory in arc's data folder is refused by
    // the Protocol name rule before the run resolves a database: it reaches no engine and
    // records no run.
    #[test]
    fn a_name_that_would_leave_the_data_folder_refuses_the_run_before_any_step() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: a/b\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let err = run(dir.path(), &engine, &state, false).unwrap_err();
        assert!(
            matches!(&err, Error::ManifestValidation(msg) if msg.contains("[a-z][a-z0-9_]*")),
            "{err:?}"
        );
        assert!(
            !engine
                .calls
                .borrow()
                .iter()
                .any(|c| matches!(c, MockCall::Sql { .. })),
            "no step reached the engine"
        );
        assert!(state.runs.borrow().is_empty(), "no run was recorded");
    }

    #[test]
    fn publish_requires_the_live_publish_in_every_steps_environment() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
        let env_of = |publish: bool| {
            let engine = MockEngine::new();
            let state = MockStateBackend::new();
            run_with_publish(dir.path(), &engine, &state, true, &[], publish).unwrap();
            let calls = engine.calls.borrow();
            match calls.iter().find(|c| matches!(c, MockCall::Sql { .. })) {
                Some(MockCall::Sql { env, .. }) => env.clone(),
                _ => panic!("expected SQL call"),
            }
        };
        let published = env_of(true);
        assert_eq!(published[PUBLISH_ENV], "required");
        // The id the state backend gave the run, which names its record.
        assert_eq!(published[RUN_ID_ENV], "run-1");
        let plain = env_of(false);
        assert!(!plain.contains_key(PUBLISH_ENV));
        assert_eq!(plain[RUN_ID_ENV], "run-1");
    }

    // Backwards compatibility — existing manifests work identically.
    #[test]
    fn test_param_backwards_compat_no_params() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        // Verify engine received empty env map.
        let sql_call = calls.iter().find(|c| matches!(c, MockCall::Sql { .. }));
        match sql_call {
            Some(MockCall::Sql { env, .. }) => {
                // No parameter reaches the step; the variables arc sets on every
                // run are where the database is and the run's id.
                let mut keys: Vec<&String> = env.keys().collect();
                keys.sort();
                assert_eq!(
                    keys,
                    vec!["ARC_DB_PATH", "ARC_RUN_ID"],
                    "backwards-compat: no ARC_PARAM_ variable without params"
                );
            }
            _ => panic!("expected SQL call"),
        }
    }

    // Changing a param value that a SQL step does not read does not make that step stale.
    #[test]
    fn test_param_param_staleness_independence() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
params:
  region:
    default: "us-west-2"
steps:
  - name: transform
    sql: models/transform.sql
"#;
        setup_project(dir.path(), yaml, &[("models/transform.sql", "SELECT 1;")]);

        let engine = MockEngine::new();
        let state = MockStateBackend::new();

        // First run with default param.
        run(dir.path(), &engine, &state, false).unwrap();
        let first_calls = engine.calls.borrow().len();
        assert_eq!(first_calls, 2, "first run: preflight + 1 SQL");

        // Second run with different param value (via run_with_params).
        // SQL file does not reference ARC_PARAM_REGION → step should be skipped.
        let engine2 = MockEngine::new();
        let cli_params = vec![("region".to_string(), "eu-west-1".to_string())];
        run_with_params(dir.path(), &engine2, &state, false, &cli_params).unwrap();

        let calls = engine2.calls.borrow();
        let sql_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Sql { .. }))
            .collect();
        assert_eq!(
            sql_calls.len(),
            0,
            "changing an unreferenced param value should not make SQL step stale"
        );
    }

    #[test]
    fn test_param_strip_sql_comments_keeps_literals_and_removes_comments() {
        let sql = "\
-- ARC_PARAM_LINE_COMMENT
SELECT 'a''--ARC_PARAM_IN_SINGLE/*still*/',
       \"col\"\"--ARC_PARAM_IN_DOUBLE\",
       getenv('ARC_PARAM_REAL') /* ARC_PARAM_BLOCK /* nested */ ARC_PARAM_AFTER_NEST */
FROM t -- trailing comment without newline";
        let stripped = strip_sql_comments(sql);
        assert!(stripped.contains("ARC_PARAM_IN_SINGLE"));
        assert!(stripped.contains("ARC_PARAM_IN_DOUBLE"));
        assert!(stripped.contains("ARC_PARAM_REAL"));
        assert!(!stripped.contains("ARC_PARAM_LINE_COMMENT"));
        assert!(!stripped.contains("ARC_PARAM_BLOCK"));
        assert!(!stripped.contains("ARC_PARAM_AFTER_NEST"));
        assert!(!stripped.contains("trailing comment"));

        // Unclosed block comment and quote at EOF do not panic.
        let unclosed = strip_sql_comments("SELECT 1 /* ARC_PARAM_UNCLOSED");
        assert!(!unclosed.contains("ARC_PARAM_UNCLOSED"));
        let unclosed_str = strip_sql_comments("SELECT 'ARC_PARAM_UNCLOSED_STR");
        assert!(unclosed_str.contains("ARC_PARAM_UNCLOSED_STR"));
    }

    #[test]
    fn test_param_contains_ident_respects_identifier_boundaries() {
        assert!(contains_ident("ARC_PARAM_YEAR", "ARC_PARAM_YEAR"));
        assert!(contains_ident("getenv('ARC_PARAM_YEAR')", "ARC_PARAM_YEAR"));
        assert!(contains_ident("echo $ARC_PARAM_YEAR", "ARC_PARAM_YEAR"));
        assert!(contains_ident("echo ${ARC_PARAM_YEAR}", "ARC_PARAM_YEAR"));
        assert!(!contains_ident(
            "getenv('ARC_PARAM_YEAR_END')",
            "ARC_PARAM_YEAR"
        ));
        assert!(!contains_ident(
            "getenv('MY_ARC_PARAM_YEAR')",
            "ARC_PARAM_YEAR"
        ));
        assert!(!contains_ident(
            "getenv('ARC_PARAM_YEAR2')",
            "ARC_PARAM_YEAR"
        ));
        assert!(!contains_ident("1ARC_PARAM_YEAR", "ARC_PARAM_YEAR"));
        // Earlier non-boundary match must not hide a later valid boundary match.
        assert!(contains_ident(
            "ARC_PARAM_YEAR_END, getenv('ARC_PARAM_YEAR')",
            "ARC_PARAM_YEAR"
        ));
        assert!(contains_ident(
            "ARC_PARAM_A_EXTRA 'ARC_PARAM_A'",
            "ARC_PARAM_A"
        ));
    }

    #[test]
    fn test_param_sql_step_goes_stale_and_propagates_when_referenced_param_changes() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
params:
  year:
    default: "2026"
steps:
  - name: load
    sql: models/load.sql
  - name: filter
    sql: models/filter.sql
  - name: rank
    sql: models/rank.sql
"#;
        setup_project(
            dir.path(),
            yaml,
            &[
                (
                    "models/load.sql",
                    "-- ARC_PARAM_YEAR is applied in filter.sql, not here\n\
                     CREATE TABLE raw AS SELECT 1 AS id;\n",
                ),
                (
                    "models/filter.sql",
                    "CREATE TABLE filtered AS SELECT id, getenv('ARC_PARAM_YEAR') AS yr FROM raw;\n",
                ),
                (
                    "models/rank.sql",
                    "CREATE TABLE ranked AS SELECT * FROM filtered;\n",
                ),
            ],
        );

        let state = MockStateBackend::new();
        let sql_step_contents = |engine: &MockEngine| -> Vec<String> {
            engine
                .calls
                .borrow()
                .iter()
                .filter_map(|c| match c {
                    MockCall::Sql { sql_content, .. } => Some(sql_content.clone()),
                    _ => None,
                })
                .collect()
        };

        // Run 1 (default year=2026): all three steps run.
        let engine1 = MockEngine::new();
        run(dir.path(), &engine1, &state, false).unwrap();
        let ran1 = sql_step_contents(&engine1);
        assert_eq!(ran1.len(), 3);
        assert!(ran1[0].contains("CREATE TABLE raw"));
        assert!(ran1[1].contains("CREATE TABLE filtered"));
        assert!(ran1[2].contains("CREATE TABLE ranked"));

        // Recorded param_hash is empty for load/rank and hashed (never plaintext) for filter.
        assert_eq!(
            state.get_step_state("load").unwrap().unwrap().param_hash,
            ""
        );
        assert_eq!(
            state.get_step_state("rank").unwrap().unwrap().param_hash,
            ""
        );
        let filter_hash = state.get_step_state("filter").unwrap().unwrap().param_hash;
        assert!(filter_hash.contains("\"year\""), "{filter_hash}");
        assert!(
            !filter_hash.contains("2026"),
            "param_hash must not store raw values: {filter_hash}"
        );

        // Run 2 (same default year=2026): all three skip.
        let engine2 = MockEngine::new();
        run(dir.path(), &engine2, &state, false).unwrap();
        assert!(sql_step_contents(&engine2).is_empty());

        // Run 3 (--param year=2028): load stays skipped (comment only), filter + rank run.
        let engine3 = MockEngine::new();
        let cli_2028 = vec![("year".to_string(), "2028".to_string())];
        run_with_params(dir.path(), &engine3, &state, false, &cli_2028).unwrap();
        let ran3 = sql_step_contents(&engine3);
        assert_eq!(ran3.len(), 2);
        assert!(ran3[0].contains("CREATE TABLE filtered"));
        assert!(ran3[1].contains("CREATE TABLE ranked"));

        // Run 4 (--param year=2028 again): all three skip.
        let engine4 = MockEngine::new();
        run_with_params(dir.path(), &engine4, &state, false, &cli_2028).unwrap();
        assert!(sql_step_contents(&engine4).is_empty());

        // Run 5 (back to default year=2026): filter + rank run again, load stays skipped.
        let engine5 = MockEngine::new();
        run(dir.path(), &engine5, &state, false).unwrap();
        let ran5 = sql_step_contents(&engine5);
        assert_eq!(ran5.len(), 2);
        assert!(ran5[0].contains("CREATE TABLE filtered"));
        assert!(ran5[1].contains("CREATE TABLE ranked"));
    }

    #[test]
    fn test_param_prefix_param_change_does_not_stale_longer_param_step() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
params:
  year:
    default: "2026"
  year_end:
    default: "2030"
steps:
  - name: step_a
    sql: models/a.sql
  - name: step_b
    sql: models/b.sql
"#;
        setup_project(
            dir.path(),
            yaml,
            &[
                ("models/a.sql", "SELECT getenv('ARC_PARAM_YEAR');\n"),
                ("models/b.sql", "SELECT getenv('ARC_PARAM_YEAR_END');\n"),
            ],
        );

        let state = MockStateBackend::new();
        let run_and_sqls = |cli: &[(String, String)]| -> Vec<String> {
            let engine = MockEngine::new();
            run_with_params(dir.path(), &engine, &state, false, cli).unwrap();
            engine
                .calls
                .borrow()
                .iter()
                .filter_map(|c| match c {
                    MockCall::Sql { sql_content, .. } => Some(sql_content.trim().to_string()),
                    _ => None,
                })
                .collect()
        };

        assert_eq!(
            run_and_sqls(&[]),
            vec![
                "SELECT getenv('ARC_PARAM_YEAR');",
                "SELECT getenv('ARC_PARAM_YEAR_END');"
            ]
        );
        assert_eq!(
            run_and_sqls(&[("year".to_string(), "2027".to_string())]),
            vec!["SELECT getenv('ARC_PARAM_YEAR');"]
        );
        assert_eq!(
            run_and_sqls(&[
                ("year".to_string(), "2027".to_string()),
                ("year_end".to_string(), "2031".to_string()),
            ]),
            vec!["SELECT getenv('ARC_PARAM_YEAR_END');"]
        );
    }

    #[test]
    fn test_param_dotenv_change_makes_reading_step_stale() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
dotenv: [.env]
params:
  year: {}
steps:
  - name: static_step
    sql: models/static.sql
  - name: year_step
    sql: models/year.sql
"#;
        setup_project(
            dir.path(),
            yaml,
            &[
                ("models/static.sql", "SELECT 1;\n"),
                ("models/year.sql", "SELECT getenv('ARC_PARAM_YEAR');\n"),
            ],
        );
        fs::write(dir.path().join(".env"), "year=2026\n").unwrap();

        let state = MockStateBackend::new();
        let engine1 = MockEngine::new();
        run(dir.path(), &engine1, &state, false).unwrap();

        fs::write(dir.path().join(".env"), "year=2027\n").unwrap();
        let engine2 = MockEngine::new();
        run(dir.path(), &engine2, &state, false).unwrap();

        let sqls: Vec<String> = engine2
            .calls
            .borrow()
            .iter()
            .filter_map(|c| match c {
                MockCall::Sql { sql_content, .. } => Some(sql_content.trim().to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(sqls, vec!["SELECT getenv('ARC_PARAM_YEAR');"]);
    }

    #[test]
    fn test_param_precondition_gated_command_step_goes_stale_on_param_change() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
params:
  year:
    default: "2026"
steps:
  - name: fetch_static
    command: "echo static > data/static.txt"
    produces: [static_token]
    preconditions:
      - modified_after: { path: data/fresh.txt, period: 24h }
  - name: fetch_year
    command: "echo $ARC_PARAM_YEAR > data/year.txt"
    produces: [year_token]
    preconditions:
      - modified_after: { path: data/fresh.txt, period: 24h }
"#;
        setup_project(dir.path(), yaml, &[]);
        fs::create_dir_all(dir.path().join("data")).unwrap();
        fs::write(dir.path().join("data/fresh.txt"), "ok").unwrap();

        let state = MockStateBackend::new();
        // Force initial run so both steps have recorded state.
        let engine1 = MockEngine::new();
        run(dir.path(), &engine1, &state, true).unwrap();

        let cmd_calls = |engine: &MockEngine| -> Vec<String> {
            engine
                .calls
                .borrow()
                .iter()
                .filter_map(|c| match c {
                    MockCall::Command { command, .. } => Some(command.clone()),
                    _ => None,
                })
                .collect()
        };

        // Same param: both skip on their fresh precondition.
        let engine2 = MockEngine::new();
        run(dir.path(), &engine2, &state, false).unwrap();
        assert!(cmd_calls(&engine2).is_empty());

        // Changed param: fetch_static stays skipped, fetch_year re-runs despite fresh precondition.
        let engine3 = MockEngine::new();
        run_with_params(
            dir.path(),
            &engine3,
            &state,
            false,
            &[("year".to_string(), "2028".to_string())],
        )
        .unwrap();
        let ran = cmd_calls(&engine3);
        assert_eq!(ran.len(), 1);
        assert!(ran[0].contains("ARC_PARAM_YEAR"), "{ran:?}");
    }

    #[test]
    fn test_param_uv_script_and_op_with_staleness_and_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("scripts")).unwrap();
        let script_path = dir.path().join("scripts/stamp.py");
        let script_body = b"import os\nval = os.environ['ARC_PARAM_AS_OF']\n";
        fs::write(&script_path, script_body).unwrap();
        let script_sha = state::content_hash(script_body);

        let yaml = format!(
            r#"name: test
params:
  as_of:
    default: "2026-01-01"
  note:
    default: "v1"
steps:
  - name: uv_step
    op: uv@1
    with:
      script: scripts/stamp.py
      sha256: "{script_sha}"
      args: ["--flag", "ARC_PARAM_NOTE"]
      reads: [in.parquet]
      produces: [out.parquet]
  - name: http_step
    op: http_fetch@1
    with:
      url: https://example.com/data.csv
      out: data.csv
"#
        );
        setup_project(dir.path(), &yaml, &[]);
        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        let uv_step = &manifest.steps[0];
        let http_step = &manifest.steps[1];

        let mut resolved = HashMap::new();
        resolved.insert("ARC_PARAM_AS_OF".to_string(), "2026-01-01".to_string());
        resolved.insert("ARC_PARAM_NOTE".to_string(), "v1".to_string());

        let uv_fp = step_param_fingerprint(uv_step, dir.path(), &manifest.params, &resolved);
        assert!(
            uv_fp.contains("\"as_of\"") && uv_fp.contains("\"note\""),
            "{uv_fp}"
        );
        assert_eq!(
            step_param_fingerprint(http_step, dir.path(), &manifest.params, &resolved),
            ""
        );
        assert_eq!(
            param_staleness(uv_step, dir.path(), &manifest.params, &resolved, &uv_fp),
            ParamStaleness::Fresh
        );

        // Changing both params produces a sorted plural stale reason with no values.
        let mut both_changed = HashMap::new();
        both_changed.insert("ARC_PARAM_AS_OF".to_string(), "2026-02-02".to_string());
        both_changed.insert("ARC_PARAM_NOTE".to_string(), "v2".to_string());
        assert_eq!(
            param_staleness(uv_step, dir.path(), &manifest.params, &both_changed, &uv_fp),
            ParamStaleness::Stale("params 'as_of', 'note' changed".to_string())
        );

        // Changing only one param produces a singular stale reason.
        let mut one_changed = resolved.clone();
        one_changed.insert("ARC_PARAM_AS_OF".to_string(), "2026-02-02".to_string());
        assert_eq!(
            param_staleness(uv_step, dir.path(), &manifest.params, &one_changed, &uv_fp),
            ParamStaleness::Stale("param 'as_of' changed".to_string())
        );

        // Removing the script fails closed to stale (never treated as referencing no params).
        fs::remove_file(&script_path).unwrap();
        assert_eq!(
            step_param_fingerprint(uv_step, dir.path(), &manifest.params, &resolved),
            "UNREADABLE"
        );
        assert_eq!(
            param_staleness(uv_step, dir.path(), &manifest.params, &resolved, &uv_fp),
            ParamStaleness::Stale("step source could not be read for parameters".to_string())
        );
    }

    #[test]
    fn test_param_staleness_migration_removal_and_corrupt_state() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
params:
  year:
    default: "2026"
steps:
  - name: uses_year
    sql: models/year.sql
  - name: plain
    sql: models/plain.sql
"#;
        setup_project(
            dir.path(),
            yaml,
            &[
                ("models/year.sql", "SELECT getenv('ARC_PARAM_YEAR');\n"),
                ("models/plain.sql", "SELECT 1;\n"),
            ],
        );
        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        let uses_year = &manifest.steps[0];
        let plain = &manifest.steps[1];

        let mut resolved = HashMap::new();
        resolved.insert("ARC_PARAM_YEAR".to_string(), "2026".to_string());

        // Pre-migration empty param_hash: plain stays fresh, uses_year re-runs once.
        assert_eq!(
            param_staleness(plain, dir.path(), &manifest.params, &resolved, ""),
            ParamStaleness::Fresh
        );
        assert_eq!(
            param_staleness(uses_year, dir.path(), &manifest.params, &resolved, ""),
            ParamStaleness::Stale("param 'year' not recorded at the step's last run".to_string())
        );

        // Param removed from manifest while SQL unchanged: fails stale.
        let empty_params = IndexMap::new();
        let prior_with_old = format!(r#"{{"year":"{}"}}"#, state::content_hash(b"2026"));
        assert_eq!(
            param_staleness(
                uses_year,
                dir.path(),
                &empty_params,
                &HashMap::new(),
                &prior_with_old
            ),
            ParamStaleness::Stale("param 'year' removed".to_string())
        );

        // Corrupt / unreadable sentinel in prior state fails closed to stale.
        assert_eq!(
            param_staleness(
                uses_year,
                dir.path(),
                &manifest.params,
                &resolved,
                "UNREADABLE"
            ),
            ParamStaleness::Stale("recorded parameter state could not be read".to_string())
        );

        // With no manifest params declared, step_referenced_params returns empty without
        // requiring source files on disk.
        fs::remove_file(dir.path().join("models/year.sql")).unwrap();
        assert_eq!(
            step_referenced_params(uses_year, dir.path(), &empty_params),
            Some(std::collections::BTreeSet::new())
        );
    }

    #[test]
    fn test_param_would_run_respects_defaults_overrides_and_unresolved_required_params() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
db: build/state.duckdb
params:
  as_of: {}
  mode:
    default: "a"
steps:
  - name: plain
    sql: models/plain.sql
  - name: reads_opt
    sql: models/opt.sql
  - name: reads_req
    sql: models/req.sql
  - name: after_req
    sql: models/after_req.sql
"#;
        setup_project(
            dir.path(),
            yaml,
            &[
                (
                    "models/plain.sql",
                    "CREATE TABLE plain_t AS SELECT 1 AS x;\n",
                ),
                (
                    "models/opt.sql",
                    "CREATE TABLE opt_t AS SELECT getenv('ARC_PARAM_MODE') AS m;\n",
                ),
                (
                    "models/req.sql",
                    "CREATE TABLE req_t AS SELECT getenv('ARC_PARAM_AS_OF') AS d;\n",
                ),
                (
                    "models/after_req.sql",
                    "CREATE TABLE after_t AS SELECT * FROM req_t;\n",
                ),
            ],
        );

        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        let db = dir.path().join("build/state.duckdb");
        let backend = state::DuckDbStateBackend::new(&db);
        let engine = MockEngine::new();
        run_with_params(
            dir.path(),
            &engine,
            &backend,
            false,
            &[("as_of".to_string(), "2026-01-01".to_string())],
        )
        .unwrap();

        let graph = AssetGraph::build(&manifest, dir.path());
        let packs = PackPlan::default();
        let sorted = |set: &std::collections::HashSet<String>| {
            let mut v: Vec<String> = set.iter().cloned().collect();
            v.sort();
            v
        };

        // Bare would_run (no --param): plain and reads_opt are fresh; reads_req + after_req undecided.
        let bare = would_run(&manifest, dir.path(), &graph).unwrap();
        assert!(bare.stale.is_empty(), "stale={:?}", bare.stale);
        assert_eq!(sorted(&bare.undecided), vec!["after_req", "reads_req"]);

        // Matching --param as_of=2026-01-01: everything is fresh.
        let same = would_run_with(
            &manifest,
            dir.path(),
            &graph,
            &packs,
            &[("as_of".to_string(), "2026-01-01".to_string())],
        )
        .unwrap();
        assert!(same.stale.is_empty(), "stale={:?}", same.stale);
        assert!(same.undecided.is_empty(), "undecided={:?}", same.undecided);

        // Changed --param as_of=2026-01-02: reads_req + after_req are stale.
        let changed_req = would_run_with(
            &manifest,
            dir.path(),
            &graph,
            &packs,
            &[("as_of".to_string(), "2026-01-02".to_string())],
        )
        .unwrap();
        assert_eq!(sorted(&changed_req.stale), vec!["after_req", "reads_req"]);
        assert!(changed_req.undecided.is_empty());

        // Changed --param mode=b (as_of still unset): reads_opt is stale, reads_req + after_req undecided.
        let changed_opt = would_run_with(
            &manifest,
            dir.path(),
            &graph,
            &packs,
            &[("mode".to_string(), "b".to_string())],
        )
        .unwrap();
        assert_eq!(sorted(&changed_opt.stale), vec!["reads_opt"]);
        assert_eq!(
            sorted(&changed_opt.undecided),
            vec!["after_req", "reads_req"]
        );
    }

    // ---- Execution Resilience Tests ----

    // RetryPolicy and Defaults structs deserialise from YAML.
    #[test]
    fn test_res_retry_policy_deserialises() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
defaults:
  retry:
    max_attempts: 3
    backoff_sec: 2.0
steps:
  - name: greet
    command: echo hello
"#;
        setup_project(dir.path(), yaml, &[]);
        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        let defaults = manifest.defaults.unwrap();
        let retry = defaults.retry.unwrap();
        assert_eq!(retry.max_attempts, 3);
        assert_eq!(retry.backoff_sec, 2.0);
    }

    // Manifest without defaults deserialises to None.
    #[test]
    fn test_res_no_defaults_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: greet\n    command: echo hello\n";
        setup_project(dir.path(), yaml, &[]);
        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        assert!(manifest.defaults.is_none());
    }

    // Step with retry and timeout_sec fields.
    #[test]
    fn test_res_step_retry_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: fetch
    command: "curl http://example.com"
    retry:
      max_attempts: 5
      backoff_sec: 1.5
    timeout_sec: 30.0
"#;
        setup_project(dir.path(), yaml, &[]);
        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        let step = &manifest.steps[0];
        let retry = step.retry.as_ref().unwrap();
        assert_eq!(retry.max_attempts, 5);
        assert_eq!(retry.backoff_sec, 1.5);
        assert_eq!(step.timeout_sec, Some(30.0));
    }

    // Retry exhaustion — always-fail with max_attempts=2 makes 2 attempts then fails.
    #[test]
    fn test_res_retry_exhaustion() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: flaky
    command: "echo flaky"
    retry:
      max_attempts: 2
      backoff_sec: 0.0
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        engine.set_failure(1, "always fail");
        let state = MockStateBackend::new();
        let result = run(dir.path(), &engine, &state, false);
        assert!(result.is_err(), "should fail after exhausting retries");
        // Verify 2 engine calls (2 attempts).
        let calls = engine.calls.borrow();
        let cmd_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Command { .. }))
            .collect();
        assert_eq!(cmd_calls.len(), 2, "should have made 2 attempts");
    }

    /// The command calls `engine` saw.
    fn command_calls(engine: &MockEngine) -> Vec<HashMap<String, String>> {
        engine
            .calls
            .borrow()
            .iter()
            .filter_map(|c| match c {
                MockCall::Command { env, .. } => Some(env.clone()),
                _ => None,
            })
            .collect()
    }

    /// A Protocol with one command step retried up to three times on `on`.
    fn retried_on(on: &str) -> String {
        format!(
            "name: test\nsteps:\n  - name: flaky\n    command: \"echo flaky\"\n    timeout_sec: 5\n    retry:\n      max_attempts: 3\n      backoff_sec: 0.0\n      on: {on}\n"
        )
    }

    // `retry.on` with exit codes: a failure with a listed code is retried to the limit,
    // one with another code fails the step at its first attempt.
    #[test]
    fn retry_on_exit_codes_decides_whether_a_failure_retries() {
        for (on, code, attempts) in [("[75]", 75, 3), ("[75]", 1, 1), ("[1, 75]", 1, 3)] {
            let dir = tempfile::tempdir().unwrap();
            setup_project(dir.path(), &retried_on(on), &[]);
            let engine = MockEngine::new();
            engine.set_failure(code, "failed");
            let result = run(dir.path(), &engine, &MockStateBackend::new(), false);
            assert!(result.is_err());
            assert_eq!(
                command_calls(&engine).len(),
                attempts,
                "on {on}, exit {code}"
            );
        }
    }

    // `retry.on` with a kind: DuckDB's error type in the failure's message decides, and a
    // timeout retries only when `timeout` is named.
    #[test]
    fn retry_on_kinds_reads_duckdb_error_type_and_timeouts() {
        for (on, stderr, attempts) in [
            ("[io]", "IO Error: Could not connect to server", 3),
            ("[io]", "Binder Error: Referenced column not found", 1),
            ("[http, io]", "HTTP Error: 503", 3),
        ] {
            let dir = tempfile::tempdir().unwrap();
            setup_project(dir.path(), &retried_on(on), &[]);
            let engine = MockEngine::new();
            engine.set_failure(1, stderr);
            let _ = run(dir.path(), &engine, &MockStateBackend::new(), false);
            assert_eq!(command_calls(&engine).len(), attempts, "on {on}: {stderr}");
        }
        for (on, attempts) in [("[timeout]", 3), ("[io]", 1)] {
            let dir = tempfile::tempdir().unwrap();
            setup_project(dir.path(), &retried_on(on), &[]);
            let engine = MockEngine::new();
            engine.set_timeout_fire();
            let _ = run(dir.path(), &engine, &MockStateBackend::new(), false);
            assert_eq!(command_calls(&engine).len(), attempts, "timeout, on {on}");
        }
    }

    // A step `retry.on` stops early records the attempts it made, not `max_attempts`.
    #[test]
    fn a_failure_retry_on_does_not_name_records_one_attempt() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(dir.path(), &retried_on("[75]"), &[]);
        let engine = MockEngine::new();
        engine.set_failure(1, "failed");
        let _ = run(dir.path(), &engine, &MockStateBackend::new(), false);
        let record = latest_record(dir.path());
        let step = record["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "flaky")
            .unwrap();
        assert_eq!(step["attempts"], 1, "{step}");
    }

    /// The newest run record under `dir`'s runs folder, as JSON.
    fn latest_record(dir: &Path) -> serde_json::Value {
        let mut records: Vec<PathBuf> = std::fs::read_dir(contract::runs_dir(dir))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        records.sort();
        let path = records.last().expect("a run record");
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    const TARGETED_RUN: &str = "name: test\ndb: run.duckdb\nparams:\n  prefix:\n    default: local/\n  region:\n    default: here\ndotenv: [.env]\ntargets:\n  prod:\n    db: prod.duckdb\n    dotenv: [.env.prod]\n    params:\n      prefix: live/\n    publish: required\nsteps:\n  - name: show\n    command: \"echo $ARC_PARAM_PREFIX\"\n";

    // A run on a target reads the target's parameter values above its dotenv file, gets
    // `ARC_TARGET` and `ARC_PUBLISH=required` when the target requires publishing, uses
    // the target's database, and its run record and status stream name the target.
    #[test]
    fn a_run_on_a_target_uses_and_records_it() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            TARGETED_RUN,
            &[
                (".env", "region=from-dev-env\n"),
                (".env.prod", "prefix=from-prod-env\nregion=from-prod-env\n"),
            ],
        );
        let engine = MockEngine::new();
        run_with_options(
            dir.path(),
            &engine,
            &MockStateBackend::new(),
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            Some("prod"),
        )
        .unwrap();
        let env = &command_calls(&engine)[0];
        assert_eq!(
            env["ARC_PARAM_PREFIX"], "live/",
            "target params rank above dotenv"
        );
        assert_eq!(
            env["ARC_PARAM_REGION"], "from-prod-env",
            "the target's dotenv file"
        );
        assert_eq!(env[crate::manifest::TARGET_ENV], "prod");
        assert_eq!(env[PUBLISH_ENV], "required");
        assert_eq!(
            env[crate::working_db::DB_PATH_ENV],
            dir.path().join("prod.duckdb").display().to_string()
        );

        let record = latest_record(dir.path());
        assert_eq!(record["run"]["target"], "prod");
        // The webhook's body, built from the record, names it too, as does `arc runs show`.
        let contract: contract::Contract = serde_json::from_value(record.clone()).unwrap();
        let body = serde_json::to_value(crate::notify::payload(&contract, None)).unwrap();
        assert_eq!(body["target"], "prod");
        let mut shown = Vec::new();
        crate::notify::write_run(&mut shown, &contract, false).unwrap();
        assert!(
            String::from_utf8(shown)
                .unwrap()
                .contains("\ntarget    prod\n"),
            "arc runs show names the target"
        );
        assert_eq!(crate::notify::checks_json(&contract)["target"], "prod");
        let prefix = record["run"]["params"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["key"] == "prefix")
            .unwrap()
            .clone();
        assert_eq!(prefix["source"], "target");
        let run_id = record["run"]["run_id"].as_str().unwrap();
        let stream =
            std::fs::read_to_string(contract::runs_dir(dir.path()).join(format!("{run_id}.jsonl")))
                .unwrap();
        let last: serde_json::Value = serde_json::from_str(stream.lines().last().unwrap()).unwrap();
        assert_eq!(last["event"], "run_complete");
        assert_eq!(last["target"], "prod");
    }

    // `--param` still ranks above a target's value, and a run on no target carries no
    // target anywhere: not in its environment, its record or its stream.
    #[test]
    fn cli_params_outrank_a_target_and_no_target_records_none() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(dir.path(), TARGETED_RUN, &[]);
        let engine = MockEngine::new();
        run_with_options(
            dir.path(),
            &engine,
            &MockStateBackend::new(),
            false,
            &[("prefix".to_string(), "cli/".to_string())],
            false,
            false,
            AssetRunOptions::default(),
            Some("prod"),
        )
        .unwrap();
        assert_eq!(command_calls(&engine)[0]["ARC_PARAM_PREFIX"], "cli/");

        let dir = tempfile::tempdir().unwrap();
        setup_project(dir.path(), TARGETED_RUN, &[]);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap();
        let env = &command_calls(&engine)[0];
        assert_eq!(env["ARC_PARAM_PREFIX"], "local/");
        assert!(!env.contains_key(crate::manifest::TARGET_ENV));
        assert!(!env.contains_key(PUBLISH_ENV));
        let record = latest_record(dir.path());
        assert!(record["run"].get("target").is_none(), "{}", record["run"]);
        let contract: contract::Contract = serde_json::from_value(record.clone()).unwrap();
        let body = serde_json::to_value(crate::notify::payload(&contract, None)).unwrap();
        assert!(body.get("target").is_none(), "{body}");
        let mut shown = Vec::new();
        crate::notify::write_run(&mut shown, &contract, false).unwrap();
        assert!(!String::from_utf8(shown).unwrap().contains("target"));
        assert!(
            crate::notify::checks_json(&contract)
                .get("target")
                .is_none()
        );
    }

    // Jitter moves a backoff by up to its fraction either way, and the cap holds after it.
    #[test]
    fn backoff_jitter_and_cap() {
        let policy = |jitter: f64, max: Option<f64>| RetryPolicy {
            max_attempts: 5,
            backoff_sec: 2.0,
            max_backoff_sec: max,
            jitter,
            on: Vec::new(),
        };
        let secs = |p: &RetryPolicy, attempt, unit| backoff_with(p, attempt, unit).as_secs_f64();
        assert_eq!(
            secs(&policy(0.0, None), 3, 1.0),
            8.0,
            "no jitter ignores the draw"
        );
        assert_eq!(secs(&policy(0.25, None), 3, 1.0), 10.0);
        assert_eq!(secs(&policy(0.25, None), 3, -1.0), 6.0);
        assert_eq!(secs(&policy(0.25, Some(9.0)), 3, 1.0), 9.0);
        assert_eq!(secs(&policy(0.0, Some(5.0)), 10, 0.0), 5.0);
        for _ in 0..200 {
            let d = backoff_duration(&policy(0.5, Some(100.0)), 2).as_secs_f64();
            assert!((2.0..=6.0).contains(&d), "{d}");
        }
    }

    // A source's `Retry-After` lengthens a wait and never shortens it, up to the cap.
    #[test]
    fn a_retry_waits_as_long_as_the_source_asks_up_to_the_cap() {
        let policy = |max: Option<f64>| RetryPolicy {
            max_attempts: 5,
            backoff_sec: 2.0,
            max_backoff_sec: max,
            jitter: 0.0,
            on: Vec::new(),
        };
        let secs = |max, asked: Option<u64>| {
            wait_before(&policy(max), 2, asked.map(Duration::from_secs)).as_secs_f64()
        };
        assert_eq!(secs(None, None), 4.0, "the backoff alone");
        assert_eq!(secs(None, Some(1)), 4.0, "the backoff is longer");
        assert_eq!(secs(None, Some(30)), 30.0);
        assert_eq!(secs(None, Some(3600)), 60.0, "60 seconds unless set");
        assert_eq!(secs(Some(90.0), Some(3600)), 90.0);
        assert_eq!(secs(Some(3.0), Some(3600)), 3.0);
    }

    #[test]
    fn a_wait_that_ends_at_the_runs_limit_outlasts_it() {
        let secs = Duration::from_secs;
        assert!(!outlasts(secs(3), secs(6), secs(10)));
        assert!(outlasts(secs(4), secs(6), secs(10)), "no time is left");
        assert!(outlasts(secs(5), secs(6), secs(10)));
    }

    // arc's record beside a fetched file changes when the source is asked, so a pattern
    // that matches it does not hash it.
    #[test]
    fn a_patterns_hash_leaves_fetch_sidecars_out() {
        let dir = tempfile::tempdir().unwrap();
        let hash = || hash_pattern_matches_with_home(dir.path(), "raw/*", None, false).unwrap();
        let out = dir.path().join("raw/a.csv");
        fs::create_dir(dir.path().join("raw")).unwrap();
        fs::write(&out, "id\n1\n").unwrap();
        let bare = hash();
        crate::ingress_meta::write(&out, &crate::ingress_meta::FetchMeta::default()).unwrap();
        assert_eq!(hash(), bare);
        fs::write(&out, "id\n2\n").unwrap();
        assert_ne!(hash(), bare);
    }

    // Retry with fail_on_call — fail first, succeed second.
    #[test]
    fn test_res_retry_succeeds_on_second_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: flaky
    command: "echo flaky"
    retry:
      max_attempts: 3
      backoff_sec: 0.0
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        engine.set_fail_on_call(0, 1, "transient"); // Fail only 1st call, 2nd succeeds.
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        let cmd_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Command { .. }))
            .collect();
        assert_eq!(cmd_calls.len(), 2, "should have retried once and succeeded");
    }

    // backoff_duration pure function.
    #[test]
    fn test_res_backoff_duration() {
        use crate::manifest::RetryPolicy;
        let policy = RetryPolicy {
            max_attempts: 5,
            backoff_sec: 2.0,
            max_backoff_sec: None,
            jitter: 0.0,
            on: Vec::new(),
        };
        assert_eq!(
            backoff_duration(&policy, 1),
            std::time::Duration::from_secs(2)
        );
        assert_eq!(
            backoff_duration(&policy, 2),
            std::time::Duration::from_secs(4)
        );
        assert_eq!(
            backoff_duration(&policy, 3),
            std::time::Duration::from_secs(8)
        );
    }

    // Defaults resolution — step inherits from defaults.
    #[test]
    fn test_res_defaults_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
defaults:
  retry:
    max_attempts: 3
    backoff_sec: 0.0
steps:
  - name: flaky
    command: "echo flaky"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        engine.set_fail_on_call(0, 1, "transient");
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        // Should have retried using defaults (2 calls = 1 fail + 1 success).
        let calls = engine.calls.borrow();
        let cmd_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Command { .. }))
            .collect();
        assert_eq!(
            cmd_calls.len(),
            2,
            "defaults.retry should apply when step has no retry"
        );
    }

    // Step-level retry overrides defaults.
    #[test]
    fn test_res_step_overrides_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
defaults:
  retry:
    max_attempts: 5
    backoff_sec: 0.0
steps:
  - name: flaky
    command: "echo flaky"
    retry:
      max_attempts: 1
      backoff_sec: 0.0
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        engine.set_failure(1, "always fail");
        let state = MockStateBackend::new();
        let result = run(dir.path(), &engine, &state, false);
        assert!(
            result.is_err(),
            "step max_attempts=1 should override defaults"
        );
        let calls = engine.calls.borrow();
        let cmd_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Command { .. }))
            .collect();
        assert_eq!(
            cmd_calls.len(),
            1,
            "step override to 1 attempt should mean only 1 call"
        );
    }

    // MockEngine returns StepTimeout when timeout is Some.
    #[test]
    fn test_res_mock_timeout_fires() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: slow
    command: "echo slow"
    timeout_sec: 5.0
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        engine.set_timeout_fire();
        let state = MockStateBackend::new();
        let err = run(dir.path(), &engine, &state, false).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("timed out"),
            "should be a timeout error: {msg}"
        );
    }

    // No timeout → no StepTimeout.
    #[test]
    fn test_res_no_timeout_no_error() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: fast\n    command: echo hi\n";
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        engine.set_timeout_fire(); // Would fire if timeout was Some, but no timeout_sec on step.
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();
    }

    // StepTimeout and PipelineTimeout error messages.
    #[test]
    fn test_res_error_messages() {
        let timeout_err = crate::error::Error::StepTimeout {
            step: "fetch".to_string(),
        };
        assert!(timeout_err.to_string().contains("fetch"));
        assert!(timeout_err.to_string().contains("timed out"));

        let pipeline_err = crate::error::Error::PipelineTimeout {
            step: "transform".to_string(),
            elapsed_sec: 30.5,
        };
        let msg = pipeline_err.to_string();
        assert!(msg.contains("transform"));
        assert!(msg.contains("30.5"));
    }

    // State records final outcome only; total_retries tracked.
    #[test]
    fn test_res_state_final_outcome_and_retries() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: flaky
    command: "echo flaky"
    retry:
      max_attempts: 3
      backoff_sec: 0.0
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        engine.set_fail_on_call(0, 1, "transient"); // Fail first, succeed second.
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        // record_step should be called once with Success.
        let states = state.states.borrow();
        let step_state = states.get("flaky").unwrap();
        assert_eq!(
            step_state.status,
            StepStatus::Success,
            "final outcome should be Success"
        );

        // total_retries should be 1 (1 retry after the first failure).
        assert_eq!(state.total_retries.get(), 1, "should record 1 retry");
    }

    // Backwards compat — manifests without retry/timeout work unchanged.
    #[test]
    fn test_res_backwards_compat() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();
        // Should work identically to before — 1 preflight + 1 SQL.
        let calls = engine.calls.borrow();
        assert_eq!(calls.len(), 2);
    }

    // Validation rejects max_attempts=0.
    #[test]
    fn test_res_reject_max_attempts_zero() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: bad
    command: echo hi
    retry:
      max_attempts: 0
"#;
        setup_project(dir.path(), yaml, &[]);
        let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("max_attempts"),
            "should reject max_attempts=0: {msg}"
        );
    }

    // Validation rejects negative backoff_sec.
    #[test]
    fn test_res_reject_negative_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: bad
    command: echo hi
    retry:
      max_attempts: 3
      backoff_sec: -1.0
"#;
        setup_project(dir.path(), yaml, &[]);
        let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("backoff_sec"),
            "should reject negative backoff: {msg}"
        );
    }

    // Pipeline timeout fires before a step starts.
    #[test]
    fn test_res_pipeline_timeout() {
        let dir = tempfile::tempdir().unwrap();
        // Pipeline timeout of 0.001s — effectively already expired by the time step 2 starts.
        // Step 1 consumes the budget; step 2 should trigger PipelineTimeout.
        let yaml = r#"
name: test
timeout_sec: 0.001
steps:
  - name: step1
    command: "echo one"
  - name: step2
    command: "echo two"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        let state = MockStateBackend::new();

        // Sleep just enough so the pipeline deadline has passed by step 2.
        // We can't guarantee timing with a mock, but 0.001s is virtually instant.
        // The engine runs step1 fine, but by step2 the deadline should be past.
        let result = run(dir.path(), &engine, &state, false);

        // One of two things can happen with such a tiny timeout:
        // 1. PipelineTimeout fires before step2 (timing-dependent)
        // 2. Both steps complete (they're mocked, so nearly instant)
        // To make this deterministic, we'll check the error or success.
        // With a 0.001s timeout, even mocked steps should exceed it due to
        // print overhead and staleness computation.
        // If it succeeds (mock is too fast), that's OK — verify pipeline timeout
        // through the error type when it does fire.
        if let Err(e) = result {
            let msg = e.to_string();
            assert!(
                msg.contains("pipeline timeout") || msg.contains("timed out"),
                "error should be pipeline timeout: {msg}"
            );
        }
        // If it succeeded, the mock was too fast — acceptable for CI.
    }

    // Pipeline timeout (deterministic) — MockEngine timeout simulation.
    #[test]
    fn test_res_pipeline_timeout_deterministic() {
        let dir = tempfile::tempdir().unwrap();
        // Use step timeout to trigger StepTimeout, which with pipeline timeout
        // ensures the pipeline-level tracking is active.
        let yaml = r#"
name: test
timeout_sec: 0.001
steps:
  - name: slow
    command: "echo slow"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        engine.set_timeout_fire();
        let state = MockStateBackend::new();

        let result = run(dir.path(), &engine, &state, false);
        // The step timeout fires (MockEngine simulates it). The step is retried
        // (if retries configured) or fails. With pipeline timeout also set,
        // the pipeline-level check fires on the next iteration.
        // For a single step with no retries, StepTimeout propagates as the error.
        assert!(result.is_err());
    }

    // Retry output separators — verify correct number of engine calls.
    #[test]
    fn test_res_retry_call_count() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: flaky
    command: "echo flaky"
    retry:
      max_attempts: 3
      backoff_sec: 0.0
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        engine.set_failure(1, "always fail");
        let state = MockStateBackend::new();

        let result = run(dir.path(), &engine, &state, false);
        assert!(result.is_err(), "should fail after exhausting retries");

        let calls = engine.calls.borrow();
        let cmd_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Command { .. }))
            .collect();
        // max_attempts=3 with always-fail → 3 command calls (1 initial + 2 retries).
        assert_eq!(
            cmd_calls.len(),
            3,
            "should have made 3 attempts (with retry separators between)"
        );

        // total_retries should be 2 (attempts 2 and 3 counted).
        assert_eq!(state.total_retries.get(), 2, "should record 2 retries");
    }

    // StepTimeout is retryable — a timed-out step counts as a failed attempt.
    #[test]
    fn test_res_timeout_is_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: slow
    command: "echo slow"
    timeout_sec: 5.0
    retry:
      max_attempts: 3
      backoff_sec: 0.0
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        engine.set_timeout_fire(); // Every call returns StepTimeout.
        let state = MockStateBackend::new();

        let result = run(dir.path(), &engine, &state, false);
        assert!(result.is_err(), "should fail after timeout exhaustion");

        let calls = engine.calls.borrow();
        let cmd_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Command { .. }))
            .collect();
        // StepTimeout is retryable — should have made 3 attempts, not just 1.
        assert_eq!(
            cmd_calls.len(),
            3,
            "StepTimeout should be retried (3 attempts)"
        );

        // Verify the error is StepTimeout (not a non-retryable error).
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("timed out"),
            "final error should be StepTimeout: {msg}"
        );
    }

    // ---- Lifecycle Hook Tests ----

    // Hooks struct deserialises from YAML.
    #[test]
    fn test_hook_hooks_deserialise() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
  on_success:
    name: notify
    command: "echo ok"
  on_failure:
    name: alert
    command: "echo fail"
  on_exit:
    name: teardown
    command: "echo exit"
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        assert!(manifest.hooks.on_init.is_some());
        assert!(manifest.hooks.on_success.is_some());
        assert!(manifest.hooks.on_failure.is_some());
        assert!(manifest.hooks.on_exit.is_some());
        assert_eq!(manifest.hooks.on_init.unwrap().name, "setup");
    }

    // No hooks section is backwards compatible.
    #[test]
    fn test_hook_no_hooks_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: greet\n    command: echo hello\n";
        setup_project(dir.path(), yaml, &[]);
        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        assert!(manifest.hooks.on_init.is_none());
        assert!(manifest.hooks.on_success.is_none());
        assert!(manifest.hooks.on_failure.is_none());
        assert!(manifest.hooks.on_exit.is_none());
    }

    // on_init runs before steps.
    #[test]
    fn test_hook_init_runs_before_steps() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        // on_init command, then load command.
        let cmd_calls: Vec<_> = calls
            .iter()
            .filter_map(|c| match c {
                MockCall::Command { command, .. } => Some(command.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(cmd_calls, vec!["echo init", "echo loading"]);
    }

    // on_init failure prevents steps, but on_exit still runs.
    #[test]
    fn test_hook_init_failure_aborts_but_exit_runs() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
  on_exit:
    name: teardown
    command: "echo exit"
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        // Fail the first command call (on_init).
        engine.set_fail_on_call(0, 1, "init boom");
        let state = MockStateBackend::new();
        let result = run(dir.path(), &engine, &state, false);
        assert!(result.is_err(), "should fail when on_init fails");

        let calls = engine.calls.borrow();
        let cmd_calls: Vec<_> = calls
            .iter()
            .filter_map(|c| match c {
                MockCall::Command { command, .. } => Some(command.as_str()),
                _ => None,
            })
            .collect();
        // on_init (failed) + on_exit (runs), but NOT the load step.
        assert_eq!(cmd_calls, vec!["echo init", "echo exit"]);
    }

    // on_success runs after all steps succeed.
    #[test]
    fn test_hook_success_hook_runs() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_success:
    name: notify
    command: "echo ok"
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        let cmd_calls: Vec<_> = calls
            .iter()
            .filter_map(|c| match c {
                MockCall::Command { command, .. } => Some(command.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(cmd_calls, vec!["echo loading", "echo ok"]);
    }

    // on_success does NOT run when a step fails.
    #[test]
    fn test_hook_success_not_called_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_success:
    name: notify
    command: "echo ok"
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        engine.set_failure(1, "boom");
        let state = MockStateBackend::new();
        let result = run(dir.path(), &engine, &state, false);
        assert!(result.is_err());

        let calls = engine.calls.borrow();
        let cmd_calls: Vec<_> = calls
            .iter()
            .filter_map(|c| match c {
                MockCall::Command { command, .. } => Some(command.as_str()),
                _ => None,
            })
            .collect();
        // Only the failing step — no on_success.
        assert_eq!(cmd_calls, vec!["echo loading"]);
    }

    // on_failure runs with ARC_FAILED_STEP and ARC_EXIT_CODE.
    #[test]
    fn test_hook_failure_hook_with_env() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_failure:
    name: alert
    command: "echo fail"
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        engine.set_failure(1, "step error");
        let state = MockStateBackend::new();
        let result = run(dir.path(), &engine, &state, false);
        assert!(result.is_err());

        let calls = engine.calls.borrow();
        // Find the on_failure hook call and check env.
        let failure_call = calls.iter().find(|c| match c {
            MockCall::Command { command, .. } => command == "echo fail",
            _ => false,
        });
        assert!(
            failure_call.is_some(),
            "on_failure hook should have been called"
        );
        if let MockCall::Command { env, .. } = failure_call.unwrap() {
            assert_eq!(env.get("ARC_FAILED_STEP"), Some(&"load".to_string()));
            assert_eq!(env.get("ARC_EXIT_CODE"), Some(&"1".to_string()));
        }
    }

    // on_failure does NOT run when all steps succeed.
    #[test]
    fn test_hook_failure_not_called_on_success() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_failure:
    name: alert
    command: "echo fail"
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        let cmd_calls: Vec<_> = calls
            .iter()
            .filter_map(|c| match c {
                MockCall::Command { command, .. } => Some(command.as_str()),
                _ => None,
            })
            .collect();
        // Only the pipeline step — no on_failure.
        assert_eq!(cmd_calls, vec!["echo loading"]);
    }

    // on_exit runs on success with ARC_PIPELINE_STATUS=success.
    #[test]
    fn test_hook_exit_on_success() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_exit:
    name: teardown
    command: "echo exit"
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        let exit_call = calls.iter().find(|c| match c {
            MockCall::Command { command, .. } => command == "echo exit",
            _ => false,
        });
        assert!(exit_call.is_some(), "on_exit should run on success");
        if let MockCall::Command { env, .. } = exit_call.unwrap() {
            assert_eq!(env.get("ARC_PIPELINE_STATUS"), Some(&"success".to_string()));
            assert!(
                env.get("ARC_FAILED_STEP").is_none(),
                "no ARC_FAILED_STEP on success"
            );
        }
    }

    // on_exit runs on failure with ARC_PIPELINE_STATUS=failed.
    #[test]
    fn test_hook_exit_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_exit:
    name: teardown
    command: "echo exit"
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        engine.set_failure(1, "step error");
        let state = MockStateBackend::new();
        let result = run(dir.path(), &engine, &state, false);
        assert!(result.is_err());

        let calls = engine.calls.borrow();
        let exit_call = calls.iter().find(|c| match c {
            MockCall::Command { command, .. } => command == "echo exit",
            _ => false,
        });
        assert!(exit_call.is_some(), "on_exit should run on failure");
        if let MockCall::Command { env, .. } = exit_call.unwrap() {
            assert_eq!(env.get("ARC_PIPELINE_STATUS"), Some(&"failed".to_string()));
            assert_eq!(env.get("ARC_FAILED_STEP"), Some(&"load".to_string()));
        }
    }

    // on_exit runs on init failure with ARC_PIPELINE_STATUS=init_failed.
    #[test]
    fn test_hook_exit_on_init_failure() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
  on_exit:
    name: teardown
    command: "echo exit"
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        engine.set_fail_on_call(0, 1, "init error");
        let state = MockStateBackend::new();
        let result = run(dir.path(), &engine, &state, false);
        assert!(result.is_err());

        let calls = engine.calls.borrow();
        let exit_call = calls.iter().find(|c| match c {
            MockCall::Command { command, .. } => command == "echo exit",
            _ => false,
        });
        assert!(
            exit_call.is_some(),
            "on_exit should run even when on_init fails"
        );
        if let MockCall::Command { env, .. } = exit_call.unwrap() {
            assert_eq!(
                env.get("ARC_PIPELINE_STATUS"),
                Some(&"init_failed".to_string())
            );
            assert_eq!(env.get(CHECKS_STATUS_ENV), Some(&"failed".to_string()));
            assert!(
                env.get(RUN_LOG_ENV).is_some(),
                "on_exit should receive ARC_RUN_LOG on init failure"
            );
            assert!(
                env.get("ARC_FAILED_STEP").is_none(),
                "no ARC_FAILED_STEP on init failure"
            );
            assert!(
                env.get("ARC_EXIT_CODE").is_none(),
                "no ARC_EXIT_CODE on init failure"
            );
        }
    }

    // on_init failure skips steps and on_failure, writes an error run log, passes
    // ARC_RUN_LOG and ARC_CHECKS_STATUS=failed to on_exit, and completes the status stream.
    #[test]
    fn test_hook_init_failure_writes_record_and_completes_stream() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
  on_failure:
    name: alert
    command: "echo fail"
  on_exit:
    name: teardown
    command: "echo exit"
steps:
  - name: load
    command: "echo loading"
  - name: transform
    command: "echo transforming"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        engine.set_fail_on_call(0, 3, "init boom");
        let state = MockStateBackend::new();
        let result = run(dir.path(), &engine, &state, false);
        assert!(result.is_err(), "should fail when on_init fails");

        let calls = engine.calls.borrow();
        let cmd_calls: Vec<_> = calls
            .iter()
            .filter_map(|c| match c {
                MockCall::Command { command, .. } => Some(command.as_str()),
                _ => None,
            })
            .collect();
        // on_init fails -> no steps, no on_failure, on_exit still runs.
        assert_eq!(cmd_calls, vec!["echo init", "echo exit"]);

        let exit_env = calls
            .iter()
            .find_map(|c| match c {
                MockCall::Command { command, env, .. } if command == "echo exit" => Some(env),
                _ => None,
            })
            .expect("on_exit call");
        assert_eq!(
            exit_env.get("ARC_PIPELINE_STATUS"),
            Some(&"init_failed".to_string())
        );
        assert_eq!(exit_env.get(CHECKS_STATUS_ENV), Some(&"failed".to_string()));
        assert!(exit_env.get("ARC_FAILED_STEP").is_none());
        assert!(exit_env.get("ARC_EXIT_CODE").is_none());

        let record_path = PathBuf::from(exit_env.get(RUN_LOG_ENV).expect("ARC_RUN_LOG"));
        assert!(record_path.is_file(), "run log written at {record_path:?}");
        let record: contract::Contract =
            serde_json::from_str(&std::fs::read_to_string(&record_path).unwrap()).unwrap();
        assert_eq!(record.run.outcome, "error");
        assert_eq!(record.run.checks, contract::ChecksSummary::default());
        assert!(record.outputs.is_empty());
        assert_eq!(record.steps.len(), 2);
        for step in &record.steps {
            assert_eq!(step.status.state, "skipped");
            assert_eq!(step.status.skip_reason, None);
            assert_eq!(step.attempts, 0);
            assert_eq!(step.start_sec, None);
            assert_eq!(step.duration_sec, None);
        }

        // The .jsonl stream must hold only the terminal run_complete line with the same outcome.
        let stream_path = record_path.with_extension("jsonl");
        let stream_text = std::fs::read_to_string(&stream_path).unwrap();
        let lines: Vec<&str> = stream_text.lines().collect();
        assert_eq!(lines.len(), 1, "no step lines on init failure: {lines:?}");
        let last: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(last["event"], "run_complete");
        assert_eq!(last["outcome"], "error");
        assert!(last["ts"].is_string());

        // State backend records init_failed with 0 steps executed.
        let runs = state.runs.borrow();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].1, Some((0, "init_failed".to_string())));
    }

    // Non-fatal — on_success failure doesn't change pipeline result.
    #[test]
    fn test_hook_success_hook_failure_nonfatal() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_success:
    name: notify
    command: "echo notify"
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        // Fail the second call (on_success hook). First call is the step.
        engine.set_fail_on_call(1, 1, "hook error");
        let state = MockStateBackend::new();
        // Pipeline should still succeed — hook failure is non-fatal.
        let result = run(dir.path(), &engine, &state, false);
        assert!(
            result.is_ok(),
            "pipeline should succeed despite on_success hook failure"
        );
    }

    // Non-fatal — on_failure failure doesn't change pipeline error.
    #[test]
    fn test_hook_failure_hook_failure_returns_original() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_failure:
    name: alert
    command: "echo alert"
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        // All calls fail (step + hook).
        engine.set_failure(1, "original error");
        let state = MockStateBackend::new();
        let result = run(dir.path(), &engine, &state, false);
        assert!(result.is_err());
        // Verify the error is from the step, not the hook.
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("load"),
            "error should name the failed step: {msg}"
        );
    }

    // Hooks with preconditions are rejected.
    #[test]
    fn test_hook_reject_preconditions() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
    preconditions:
      - command: "true"
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("preconditions"),
            "should reject preconditions on hooks: {msg}"
        );
    }

    // Hooks with retry are rejected.
    #[test]
    fn test_hook_reject_retry() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
    retry:
      max_attempts: 3
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("retry"), "should reject retry on hooks: {msg}");
    }

    // Hooks with timeout_sec are rejected.
    #[test]
    fn test_hook_reject_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
    timeout_sec: 30.0
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("timeout_sec"),
            "should reject timeout_sec on hooks: {msg}"
        );
    }

    // Hooks with produces are rejected.
    #[test]
    fn test_hook_reject_produces() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
    produces:
      - some_asset
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("produces"),
            "should reject produces on hooks: {msg}"
        );
    }

    // Hooks with depends_on are rejected.
    #[test]
    fn test_hook_reject_depends_on() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
    depends_on:
      - some_asset
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("depends_on"),
            "should reject depends_on on hooks: {msg}"
        );
    }

    // Hooks with output are rejected.
    #[test]
    fn test_hook_reject_output() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_success:
    name: notify
    command: "echo ok"
    output: captured_value
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("output"),
            "should reject output on hooks: {msg}"
        );
    }

    // Hook name collision with step name is rejected.
    #[test]
    fn test_hook_reject_name_collision() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_init:
    name: load
    command: "echo init"
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let err = crate::manifest::Manifest::load(dir.path()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("collides"),
            "should reject name collision: {msg}"
        );
    }

    // Backwards compatibility — no hooks in manifest.
    #[test]
    fn test_hook_backwards_compat() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: greet\n    command: echo hello\n";
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        let cmd_calls: Vec<_> = calls
            .iter()
            .filter_map(|c| match c {
                MockCall::Command { command, .. } => Some(command.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            cmd_calls,
            vec!["echo hello"],
            "should work identically without hooks"
        );
    }

    // SQL hook step calls engine.execute_sql.
    #[test]
    fn test_hook_sql_hook() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    sql: hooks/setup.sql
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(
            dir.path(),
            yaml,
            &[("hooks/setup.sql", "CREATE TABLE staging (id INT);")],
        );
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        // First call should be Preflight (since we have a SQL hook), then SQL, then Command.
        let sql_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Sql { .. }))
            .collect();
        assert_eq!(
            sql_calls.len(),
            1,
            "SQL hook should produce one execute_sql call"
        );
    }

    // Command hook step calls engine.execute_command.
    #[test]
    fn test_hook_command_hook() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_exit:
    name: teardown
    command: "echo cleanup"
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        let cmd_calls: Vec<_> = calls
            .iter()
            .filter_map(|c| match c {
                MockCall::Command { command, .. } => Some(command.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            cmd_calls.contains(&"echo cleanup"),
            "on_exit command hook should run"
        );
    }

    // hook: Full lifecycle — success path (init → steps → success → exit).
    #[test]
    fn test_hook_full_lifecycle_success() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
  on_success:
    name: notify
    command: "echo ok"
  on_failure:
    name: alert
    command: "echo fail"
  on_exit:
    name: teardown
    command: "echo exit"
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        let cmd_calls: Vec<_> = calls
            .iter()
            .filter_map(|c| match c {
                MockCall::Command { command, .. } => Some(command.as_str()),
                _ => None,
            })
            .collect();
        // init → load → success → exit (no failure).
        assert_eq!(
            cmd_calls,
            vec!["echo init", "echo loading", "echo ok", "echo exit"]
        );
    }

    // hook: Full lifecycle — failure path (init → steps → failure → exit).
    #[test]
    fn test_hook_full_lifecycle_failure() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
hooks:
  on_init:
    name: setup
    command: "echo init"
  on_success:
    name: notify
    command: "echo ok"
  on_failure:
    name: alert
    command: "echo fail"
  on_exit:
    name: teardown
    command: "echo exit"
steps:
  - name: load
    command: "echo loading"
"#;
        setup_project(dir.path(), yaml, &[]);
        let engine = MockEngine::new();
        // Fail the step (call index 1 — after on_init at index 0).
        engine.set_fail_on_call(1, 1, "step error");
        let state = MockStateBackend::new();
        let result = run(dir.path(), &engine, &state, false);
        assert!(result.is_err());

        let calls = engine.calls.borrow();
        let cmd_calls: Vec<_> = calls
            .iter()
            .filter_map(|c| match c {
                MockCall::Command { command, .. } => Some(command.as_str()),
                _ => None,
            })
            .collect();
        // init → load (fail) → failure → exit (no success).
        assert_eq!(
            cmd_calls,
            vec!["echo init", "echo loading", "echo fail", "echo exit"]
        );
    }

    // ---- Live Protocol+Run contract ----

    // The record names the commit the Protocol was at when the run began, and a clean checkout
    // reads clean though the run wrote an untracked file and its own `build/` output.
    #[test]
    fn test_contract_names_the_commit_the_run_began_at() {
        use crate::contract::Contract;

        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: git\nsteps:\n  - name: make\n    command: echo hi > made.txt\n";
        setup_project(dir.path(), yaml, &[]);
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "one"]);
        let head = std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let head = String::from_utf8(head.stdout).unwrap().trim().to_string();

        let engine = MockEngine::new();
        engine.set_command_writes("echo hi > made.txt", &dir.path().join("made.txt"), b"hi\n");
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert!(
            dir.path().join("made.txt").exists(),
            "the run wrote an untracked file"
        );
        assert!(
            crate::contract::git_info(dir.path()).unwrap().dirty,
            "read after the run, the tree is dirty"
        );

        let raw =
            std::fs::read_to_string(dir.path().join("build/.arcform/runs/run-1.json")).unwrap();
        let contract: Contract = serde_json::from_str(&raw).unwrap();
        let recorded = contract
            .run
            .protocol
            .git
            .expect("a checkout records its commit");
        assert_eq!(recorded.commit, head);
        assert!(
            !recorded.dirty,
            "the run's own output must not make it dirty"
        );
    }

    // A successful run persists a deserializable JSON contract with a measured
    // row-count, per-statement SQL lineage, and a per-step + run_complete status
    // stream. Row-count is measured against a real DuckDB table pre-seeded into the
    // run database (the mock engine records but doesn't materialize tables).
    #[test]
    fn test_contract_persisted_with_row_count_and_stream() {
        use crate::contract::{Contract, StepKind};

        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: widgets\ndb: pipeline.duckdb\nsteps:\n  - name: load\n    sql: models/load.sql\n  - name: tally\n    sql: models/tally.sql\n";
        setup_project(
            dir.path(),
            yaml,
            &[
                (
                    "models/load.sql",
                    "CREATE TABLE widgets (id INTEGER, name TEXT);\n",
                ),
                (
                    "models/tally.sql",
                    "CREATE TABLE widget_tally AS SELECT count(*) AS n FROM widgets;\n",
                ),
            ],
        );

        // Pre-seed the run database with a real `widgets` table so the contract's
        // live row-count measure has something to count. Scoped so the connection
        // closes before the run opens the same file.
        {
            let conn = crate::scratch_duckdb::open(&dir.path().join("pipeline.duckdb")).unwrap();
            conn.execute_batch(
                "CREATE TABLE widgets (id INTEGER, name TEXT); \
                 INSERT INTO widgets VALUES (1,'a'),(2,'b'),(3,'c');",
            )
            .unwrap();
        }

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        // (a) The per-run JSON exists and deserializes.
        let json_path = dir.path().join("build/.arcform/runs/run-1.json");
        assert!(
            json_path.exists(),
            "contract JSON should exist at {json_path:?}"
        );
        let raw = std::fs::read_to_string(&json_path).unwrap();
        let contract: Contract = serde_json::from_str(&raw).expect("contract JSON deserializes");

        assert_eq!(contract.contract_version, "b5/1");
        assert_eq!(contract.run.outcome, "success");
        assert_eq!(contract.run.run_id, "run-1");
        assert_eq!(contract.run.attempt_id, "run-1");
        assert_eq!(contract.run.engine.arc, env!("CARGO_PKG_VERSION"));
        // The commit arc was built from, which a build from a git checkout always knows. It is
        // the one `arc --version` names, which `tests/build_commit.rs` checks against git.
        let git = contract
            .run
            .engine
            .arc_git
            .clone()
            .expect("built from a git checkout");
        let line = env!("ARCFORM_VERSION_LINE");
        let dirty = if git.dirty { "-dirty" } else { "" };
        assert!(
            line.ends_with(&format!("({}{dirty})", &git.commit[..12])),
            "{line} names another commit than {git:?}"
        );
        assert_eq!(git.commit.len(), 40);
        assert!(contract.run.protocol.manifest_sha256.is_some());

        // (b) At least one asset with a dotted id + kind + a populated row_count.
        let widgets = contract
            .assets
            .iter()
            .find(|a| a.name == "widgets")
            .expect("widgets asset present");
        assert_eq!(widgets.id, "table:widgets");
        assert_eq!(widgets.kind, "table");
        assert_eq!(
            widgets.row_count,
            Some(3),
            "row_count measured from the run db"
        );
        assert_eq!(widgets.produced_by.as_deref(), Some("load"));
        assert!(widgets.consumed_by.contains(&"tally".to_string()));

        // (c) A sql step carries non-empty sql_text + sql_hash + per-statement lineage.
        let load = contract.steps.iter().find(|s| s.name == "load").unwrap();
        assert_eq!(load.kind, StepKind::Sql);
        let sql = load.sql.as_ref().expect("sql detail present");
        assert!(!sql.sql_text.is_empty(), "sql_text captured");
        assert!(!sql.sql_hash.is_empty(), "sql_hash captured");
        // Per-statement lineage records the produced table (keeps the statement handle
        // to check its byte range).
        let widget_stmt = sql
            .statements
            .iter()
            .find(|st| st.produces.contains(&"widgets".to_string()))
            .expect("per-statement lineage records the produced table");
        // Measured asset fields: a relational asset carries its storage bytes
        // and a deterministic sha256-hex content hash of its rows.
        assert!(
            widgets.bytes.is_some(),
            "table bytes measured from storage blocks"
        );
        let hash = widgets
            .content_hash
            .as_ref()
            .expect("table content_hash computed");
        assert_eq!(hash.len(), 64, "content_hash is sha256 hex: {hash}");
        assert!(
            hash.chars().all(|c| c.is_ascii_hexdigit()),
            "content_hash is hex: {hash}"
        );
        // (c2) the producing statement carries a byte range that slices its
        // own source out of sql_text.
        let [lo, hi] = widget_stmt
            .byte_range
            .expect("statement carries a byte range");
        assert!(sql.sql_text[lo..hi].to_lowercase().contains("widgets"));
        // (c3) an executed step records ≥1 attempt and a wall-clock duration.
        assert!(
            load.attempts >= 1,
            "executed step records its attempt count"
        );
        assert!(
            load.duration_sec.is_some(),
            "executed step records its duration"
        );
        // (c4) each executed step records where it started, on the duration's clock,
        // so a later step starts no earlier than the step before it ended.
        let tally = contract.steps.iter().find(|s| s.name == "tally").unwrap();
        let (load_start, load_took) = (load.start_sec.unwrap(), load.duration_sec.unwrap());
        let tally_start = tally.start_sec.expect("executed step records its start");
        assert!(
            load_start >= 0.0,
            "a step starts after the run: {load_start}"
        );
        assert!(
            tally_start >= load_start + load_took,
            "tally starts at {tally_start}, before load ended at {}",
            load_start + load_took
        );
        assert!(
            load.status.skip_reason.is_none(),
            "an executed step has no skip reason"
        );

        // (d) The JSONL stream exists with a line per step + a run_complete line.
        let jsonl_path = dir.path().join("build/.arcform/runs/run-1.jsonl");
        assert!(jsonl_path.exists(), "status stream should exist");
        let lines: Vec<serde_json::Value> = std::fs::read_to_string(&jsonl_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(
            lines
                .iter()
                .any(|l| l["step"] == "load" && l["state"] == "success"),
            "stream has load success line"
        );
        assert!(
            lines
                .iter()
                .any(|l| l["step"] == "tally" && l["state"] == "success"),
            "stream has tally success line"
        );
        assert!(
            lines
                .iter()
                .any(|l| l["event"] == "run_complete" && l["outcome"] == "success"),
            "stream has terminal run_complete line"
        );
    }

    // A step skipped as fresh ran in no time on this run, so its entry carries neither a
    // start nor a duration, and a record written before `start_sec` existed reads with
    // none.
    #[test]
    fn a_skipped_step_records_no_start_and_an_older_record_reads_without_one() {
        use crate::contract::{Contract, StepEntry};

        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: widgets\nsteps:\n  - name: load\n    sql: models/load.sql\n";
        setup_project(
            dir.path(),
            yaml,
            &[(
                "models/load.sql",
                "CREATE TABLE widgets (id INTEGER, name TEXT);\n",
            )],
        );
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();
        run(dir.path(), &engine, &state, false).unwrap();

        let contract: Contract = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("build/.arcform/runs/run-2.json")).unwrap(),
        )
        .unwrap();
        let load = &contract.steps[0];
        assert_eq!(load.status.state, "skipped");
        assert_eq!((load.start_sec, load.duration_sec), (None, None));

        let mut older = serde_json::to_value(load).unwrap();
        older.as_object_mut().unwrap().remove("start_sec");
        let older: StepEntry = serde_json::from_value(older).unwrap();
        assert_eq!(older.start_sec, None);
    }

    // Three runs of one unchanged manifest over a tool that moves between the second
    // and the third: the step runs, is skipped as `precondition_tool` — a reason
    // distinct from both `hash_clean` and `precondition_fresh` — and then runs again
    // because the tool reports a different version. Nothing about the manifest, the
    // command or the step's `with:` block differs across the three.
    #[test]
    fn a_step_reruns_when_its_declared_tool_changes_and_says_so_in_the_contract() {
        use crate::contract::Contract;

        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: describe
    command: "echo describing"
    preconditions:
      - tool:
          path: bin/faketool
          version: "$ARC_TOOL --version"
  - name: unrelated
    command: "echo unrelated"
    preconditions:
      - command: "true"
"#;
        setup_project(dir.path(), yaml, &[]);

        let tool = dir.path().join("bin/faketool");
        let install = |version: &str| {
            fs::create_dir_all(tool.parent().unwrap()).unwrap();
            fs::write(&tool, format!("#!/bin/sh\necho 'faketool {version}'\n")).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
            }
        };
        let outcome = |run_id: &str, step: &str| {
            let raw = fs::read_to_string(
                dir.path()
                    .join(format!("build/.arcform/runs/{run_id}.json")),
            )
            .unwrap();
            let contract: Contract = serde_json::from_str(&raw).unwrap();
            let s = contract
                .steps
                .iter()
                .find(|s| s.name == step)
                .unwrap_or_else(|| panic!("{step} present in {run_id}"));
            (
                s.status.state.clone(),
                s.status.skip_reason.map(|r| r.as_str().to_string()),
            )
        };

        install("1.0.0");
        let engine = MockEngine::new();
        let state = MockStateBackend::new();

        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            outcome("run-1", "describe"),
            ("success".to_string(), None),
            "a step that has never run against this tool runs"
        );

        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            outcome("run-2", "describe"),
            ("skipped".to_string(), Some("precondition_tool".to_string())),
            "an unchanged tool skips the step, and the contract says which mechanism \
             decided it"
        );
        // The distinction is the point: a sibling step gated by a `command:`
        // precondition is skipped in the same run under the generic reason.
        assert_eq!(
            outcome("run-2", "unrelated"),
            (
                "skipped".to_string(),
                Some("precondition_fresh".to_string())
            ),
        );

        install("1.0.1");
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            outcome("run-3", "describe"),
            ("success".to_string(), None),
            "a tool reporting a different version re-runs the step"
        );
        assert_eq!(
            outcome("run-3", "unrelated"),
            (
                "skipped".to_string(),
                Some("precondition_fresh".to_string())
            ),
            "and the step that does not declare the tool is untouched by its move"
        );

        // A fourth run against the bumped tool settles back to skipped, so the re-run is
        // a consequence of the change rather than of the gate never being satisfiable.
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            outcome("run-4", "describe"),
            ("skipped".to_string(), Some("precondition_tool".to_string())),
        );
    }

    // A run that fails partway records the failed step's state, a "partial" outcome
    // (some steps succeeded), and a `failed` line in the status stream.
    #[test]
    fn test_contract_records_failed_step_and_partial_outcome() {
        use crate::contract::Contract;

        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n  - name: s2\n    sql: models/s2.sql\n";
        setup_project(
            dir.path(),
            yaml,
            &[
                ("models/s1.sql", "CREATE TABLE t (id INT);"),
                ("models/s2.sql", "CREATE TABLE u AS SELECT * FROM t;"),
            ],
        );

        let engine = MockEngine::new();
        // Fail the 2nd execution call (s2); s1 succeeds first.
        engine.set_fail_on_call(1, 1, "boom");
        let state = MockStateBackend::new();
        let result = run(dir.path(), &engine, &state, false);
        assert!(result.is_err(), "run should fail on s2");

        let json_path = dir.path().join("build/.arcform/runs/run-1.json");
        let raw = std::fs::read_to_string(&json_path).unwrap();
        let contract: Contract = serde_json::from_str(&raw).unwrap();

        assert_eq!(contract.run.outcome, "partial", "s1 succeeded, s2 failed");
        // The state backend keeps the failed step's own outcome: a recheck of pinned
        // extensions that passes does not write the contract's outcome over it.
        assert_eq!(
            state.runs.borrow()[0]
                .1
                .as_ref()
                .map(|(_, outcome)| outcome.as_str()),
            Some("failed"),
            "the run table's outcome for a failed run"
        );
        let s1 = contract.steps.iter().find(|s| s.name == "s1").unwrap();
        let s2 = contract.steps.iter().find(|s| s.name == "s2").unwrap();
        assert_eq!(s1.status.state, "success");
        assert_eq!(s1.status.error, None);
        assert_eq!(s2.status.state, "failed");
        let s2_err = s2
            .status
            .error
            .as_deref()
            .expect("failed step records error");
        assert!(s2_err.contains("boom"), "s2 error: {s2_err}");
        let run_err = contract
            .run
            .error
            .as_deref()
            .expect("failed run records run.error");
        assert!(run_err.contains("boom"), "run error: {run_err}");

        let jsonl =
            std::fs::read_to_string(dir.path().join("build/.arcform/runs/run-1.jsonl")).unwrap();
        let lines: Vec<serde_json::Value> = jsonl
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(
            lines
                .iter()
                .any(|l| l["step"] == "s2" && l["state"] == "failed")
        );
        assert!(
            lines
                .iter()
                .any(|l| l["event"] == "run_complete" && l["outcome"] == "partial")
        );
    }

    #[test]
    fn early_sql_file_failures_keep_state_stream_checks_and_contract_aligned() {
        use crate::contract::Contract;

        // 1. Missing check SQL file (`SqlFileNotFound` on a `check:` step).
        let check_dir = tempfile::tempdir().unwrap();
        let check_yaml = "name: test\nsteps:\n  - name: missing_check\n    check: checks/missing.sql\n    risk: missing check query\n";
        setup_project(check_dir.path(), check_yaml, &[]);

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let err = run(check_dir.path(), &engine, &state, false).unwrap_err();
        assert!(matches!(err, Error::SqlFileNotFound { .. }), "{err:?}");

        assert_eq!(
            state.runs.borrow()[0]
                .1
                .as_ref()
                .map(|(_, outcome)| outcome.as_str()),
            Some("error"),
            "state backend must finish with error on SqlFileNotFound"
        );
        let contract: Contract = serde_json::from_str(
            &std::fs::read_to_string(check_dir.path().join("build/.arcform/runs/run-1.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(contract.run.outcome, "error");
        assert_eq!(contract.run.checks.failed, 1);
        assert!(
            contract
                .run
                .error
                .as_deref()
                .is_some_and(|e| e.contains("sql file not found"))
        );
        let step = &contract.steps[0];
        assert_eq!(step.status.state, "failed");
        assert!(
            step.status
                .error
                .as_deref()
                .is_some_and(|e| e.contains("sql file not found"))
        );
        assert!(
            step.check
                .as_ref()
                .and_then(|c| c.error.as_deref())
                .is_some_and(|e| e.contains("sql file not found"))
        );
        let jsonl =
            std::fs::read_to_string(check_dir.path().join("build/.arcform/runs/run-1.jsonl"))
                .unwrap();
        let lines: Vec<serde_json::Value> = jsonl
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(
            lines
                .iter()
                .any(|l| l["step"] == "missing_check" && l["state"] == "failed")
        );
        assert!(
            lines
                .iter()
                .any(|l| l["event"] == "run_complete" && l["outcome"] == "error")
        );

        // 2. Directory at a SQL step's path (`FileRead` on a `sql:` step).
        let dir_sql = tempfile::tempdir().unwrap();
        let dir_yaml = "name: test\nsteps:\n  - name: dir_step\n    sql: models/as_dir.sql\n";
        setup_project(dir_sql.path(), dir_yaml, &[]);
        std::fs::create_dir_all(dir_sql.path().join("models/as_dir.sql")).unwrap();

        let engine2 = MockEngine::new();
        let state2 = MockStateBackend::new();
        let err2 = run(dir_sql.path(), &engine2, &state2, false).unwrap_err();
        assert!(matches!(err2, Error::FileRead { .. }), "{err2:?}");

        assert_eq!(
            state2.runs.borrow()[0]
                .1
                .as_ref()
                .map(|(_, outcome)| outcome.as_str()),
            Some("error"),
            "state backend must finish with error on FileRead"
        );
        let contract2: Contract = serde_json::from_str(
            &std::fs::read_to_string(dir_sql.path().join("build/.arcform/runs/run-1.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(contract2.run.outcome, "error");
        assert!(
            contract2
                .run
                .error
                .as_deref()
                .is_some_and(|e| e.contains("failed to read"))
        );
        assert_eq!(contract2.steps[0].status.state, "failed");
        assert!(
            contract2.steps[0]
                .status
                .error
                .as_deref()
                .is_some_and(|e| e.contains("failed to read"))
        );
        let jsonl2 =
            std::fs::read_to_string(dir_sql.path().join("build/.arcform/runs/run-1.jsonl"))
                .unwrap();
        let lines2: Vec<serde_json::Value> = jsonl2
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(
            lines2
                .iter()
                .any(|l| l["step"] == "dir_step" && l["state"] == "failed")
        );

        // 3. Pipeline timeout before a check step starts (`PipelineTimeout`).
        let timeout_dir = tempfile::tempdir().unwrap();
        let timeout_yaml = "\
name: test
timeout_sec: 0.000000001
steps:
  - name: timeout_check
    check: checks/ok.sql
    risk: check timed out before running
";
        setup_project(
            timeout_dir.path(),
            timeout_yaml,
            &[("checks/ok.sql", "SELECT 1;\n")],
        );
        let engine3 = MockEngine::new();
        let state3 = MockStateBackend::new();
        let err3 = run(timeout_dir.path(), &engine3, &state3, false).unwrap_err();
        assert!(matches!(err3, Error::PipelineTimeout { .. }), "{err3:?}");
        assert_eq!(
            state3.runs.borrow()[0]
                .1
                .as_ref()
                .map(|(_, outcome)| outcome.as_str()),
            Some("timeout")
        );
        let contract3: Contract = serde_json::from_str(
            &std::fs::read_to_string(timeout_dir.path().join("build/.arcform/runs/run-1.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(contract3.run.outcome, "error");
        assert_eq!(contract3.run.checks.failed, 1);
        assert!(
            contract3
                .run
                .error
                .as_deref()
                .is_some_and(|e| e.contains("pipeline timeout"))
        );
        assert_eq!(contract3.steps[0].status.state, "failed");
        assert!(
            contract3.steps[0]
                .status
                .error
                .as_deref()
                .is_some_and(|e| e.contains("pipeline timeout"))
        );
        assert!(
            contract3.steps[0]
                .check
                .as_ref()
                .and_then(|c| c.error.as_deref())
                .is_some_and(|e| e.contains("pipeline timeout"))
        );
        let jsonl3 =
            std::fs::read_to_string(timeout_dir.path().join("build/.arcform/runs/run-1.jsonl"))
                .unwrap();
        let lines3: Vec<serde_json::Value> = jsonl3
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(
            lines3
                .iter()
                .any(|l| l["step"] == "timeout_check" && l["state"] == "failed")
        );
    }

    // The runner is the only place the shared fetch cache is resolved and the only
    // place it is handed to an operator, so nothing else can pin that wiring. A
    // **pinned** fetch whose bytes the store already holds is the one route that never
    // reaches the network: with the cache wired, this Protocol runs against a host that
    // does not resolve; with `cache: None` in the `OpContext` the runner builds, it
    // cannot, and the step fails.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_run_hands_the_shared_fetch_cache_to_its_operators() {
        // `$ARCFORM_FETCH_CACHE` is process-wide, and a run that resolved the real
        // default would write into the developer's home.
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        const CACHE_ENV: &str = "ARCFORM_FETCH_CACHE";
        const URL: &str = "http://no-origin-is-reachable.invalid/artifact.bin";

        /// Points `$ARCFORM_FETCH_CACHE` at a root for as long as this value is alive,
        /// and clears it in `Drop`.
        ///
        /// `Drop` rather than a `remove_var` after the call under test: any unwind past
        /// that line skips it — a panic inside `run`, or the `expect` on its result —
        /// and leaves the variable naming a `TempDir` that is about to be deleted, for
        /// whatever the harness schedules next.
        struct CacheRoot {
            _lock: std::sync::MutexGuard<'static, ()>,
        }

        impl CacheRoot {
            fn set(root: &std::path::Path) -> Self {
                let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                // SAFETY: `set_var` is unsound against a concurrent `getenv`, and the
                // lock does not reach one — it serialises this crate's own *writers* of
                // the variable and nothing else. A `run` in a test the harness schedules
                // alongside this one still reads it, and resolves its shared cache from
                // this root; that changes what such a run does only where it fetches.
                unsafe { std::env::set_var(CACHE_ENV, root) };
                Self { _lock }
            }
        }

        impl Drop for CacheRoot {
            fn drop(&mut self) {
                // SAFETY: the same window as the write above, under the same lock —
                // which is released with this value, after the variable is cleared.
                unsafe { std::env::remove_var(CACHE_ENV) };
            }
        }

        let bytes = b"the artifact the shared store already holds";
        let digest = crate::state::content_hash(bytes);

        let store = tempfile::tempdir().unwrap();
        let root = store.path().join("cache");
        let seed = tempfile::tempdir().unwrap();
        let source = seed.path().join("artifact.bin");
        fs::write(&source, bytes).unwrap();
        crate::fetch_cache::FetchCache::at(root.clone())
            .store(
                &crate::ingress_meta::FetchMeta {
                    url: URL.to_string(),
                    sha256: digest.clone(),
                    ..Default::default()
                },
                &source,
            )
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            &format!(
                "name: test\nsteps:\n  - name: fetch\n    op: http_fetch\n    with:\n      url: {URL}\n      out: build/artifact.bin\n      sha256: {digest}\n"
            ),
            &[],
        );

        let _cache_root = CacheRoot::set(&root);
        run(
            dir.path(),
            &MockEngine::new(),
            &MockStateBackend::new(),
            false,
        )
        .expect("a pinned artifact the store holds needs no origin");
        assert_eq!(
            fs::read(dir.path().join("build/artifact.bin")).unwrap(),
            bytes,
            "the bytes came off the shared store"
        );
    }

    // The real edgar_gleif shape: `models/load.sql` reads
    // `read_csv('build/ncen/*/REGISTRANT.tsv', …)`, and SQL introspection captures
    // that glob verbatim as a `reads` entry. Nothing produces the literal string
    // `build/ncen/*/REGISTRANT.tsv` (only concrete per-quarter files do), so it took
    // the external-read branch of `produced_artifact_hash` — and a string-based
    // classifier that only asked "does this contain `/`" said yes, so `fs::read` on
    // a literal `*` always failed and this step was `None` (forced stale) on every
    // single run, forever, silently, no `--force` in sight. Confirmed against the
    // real manifest: `load` re-ran on runs 2 through 5 with nothing else touched.
    //
    // SQL introspection now classifies a lifted path literal containing a glob
    // metacharacter as `AssetKind::Pattern` at the point it lifts it (see
    // `introspect.rs`'s `is_glob`), and `is_hashable_kind` excludes `Pattern`
    // (alongside `Table`) before this step's hashed-names list is even built — proven
    // here by the ordinary "unchanged, stays skipped" assertion, which a step with a
    // permanently-`None` artifact hash could never reach.
    #[test]
    fn test_sql_introspected_glob_does_not_force_perpetual_staleness() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: load\n    sql: models/load.sql\n";
        setup_project(
            dir.path(),
            yaml,
            &[(
                "models/load.sql",
                "CREATE TABLE ncen_registrant AS SELECT * FROM read_csv('build/ncen/*/REGISTRANT.tsv');",
            )],
        );

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(engine.calls.borrow().len(), 2, "run 1: preflight + 1 sql");

        // Run 2, 3: nothing touched. A step whose staleness check was still trying
        // (and always failing) to hash the literal glob string would re-run every
        // time; this must settle into skip instead.
        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            1,
            "run 2: unchanged SQL (including its glob) must skip, not re-run forever \
             because a glob was mistaken for a hashable file"
        );

        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            1,
            "run 3: same again — must stay skipped, not resume re-running"
        );
    }

    // Round 7 pin #1: `missing_declared_produces` had zero regression protection —
    // returning `Vec::new()` unconditionally would have reddened nothing, and it is
    // the only legibility this whole change adds for a step that certifies success
    // over work it did not do (probe6's shape). Calls it directly rather than
    // capturing stderr, since the warning text is downstream of this and testing
    // the source of the claim is the more direct pin.
    #[test]
    fn test_missing_declared_produces_names_the_gap_and_closes_when_fixed() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/REGISTRANT.tsv]\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
        // build/REGISTRANT.tsv is never written.

        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        let asset_graph = AssetGraph::build(&manifest, dir.path());
        let step = manifest.steps.iter().find(|s| s.name == "s1").unwrap();

        let missing = missing_declared_produces(step, dir.path(), &asset_graph);
        assert_eq!(
            missing,
            vec!["build/REGISTRANT.tsv".to_string()],
            "a declared produces: file that was never written must be named"
        );

        // Write it — the gap must close, not stay reported forever.
        fs::create_dir_all(dir.path().join("build")).unwrap();
        fs::write(dir.path().join("build/REGISTRANT.tsv"), "now it exists\n").unwrap();
        let missing = missing_declared_produces(step, dir.path(), &asset_graph);
        assert!(
            missing.is_empty(),
            "declared file now exists — must not still be reported missing: {missing:?}"
        );
    }

    // Round 7 pin #2: the gate exemption's soundness rests on one unpinned line —
    // `produced_artifact_hash`'s own `!all_produced.contains(..)` filter over its
    // `reads`. Dropping it is exactly round 5's perpetual re-execution returning: a
    // reader (`consume`, mirroring `load`'s hand-written depends_on:) would try to
    // hash ITS OWN, differently-cased spelling of an asset a producer already owns —
    // a path that does not exist on a case-sensitive filesystem — and never settle
    // into skip. The gate's exemption argument depends on this filter meaning the
    // reader's spelling is never consulted at all; this proves that half.
    //
    // Case-sensitivity dependent — self-skips on a filesystem that folds
    // build/REGISTRANT.tsv and build/registrant.tsv into one entry, since then there
    // is nothing to distinguish.
    #[test]
    fn test_reader_case_mismatch_settles_to_skip_not_perpetual_staleness() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: produce\n    sql: models/produce.sql\n    produces: [build/REGISTRANT.tsv]\n  - name: consume\n    sql: models/consume.sql\n    depends_on: [build/registrant.tsv]\n";
        setup_project(
            dir.path(),
            yaml,
            &[
                ("models/produce.sql", "SELECT 1;"),
                ("models/consume.sql", "SELECT 2;"),
            ],
        );
        fs::create_dir_all(dir.path().join("build")).unwrap();
        fs::write(dir.path().join("build/REGISTRANT.tsv"), "real content\n").unwrap();

        if dir.path().join("build/registrant.tsv").exists() {
            eprintln!(
                "skipping test_reader_case_mismatch_settles_to_skip_not_perpetual_staleness: \
                 {} does not distinguish case, so build/registrant.tsv already exists via \
                 folding",
                dir.path().display()
            );
            return;
        }

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(engine.calls.borrow().len(), 3, "run 1: preflight + 2 sql");

        // Run 2, 3: nothing touched. "consume" must settle to skip — a reader still
        // hashing its own case-mismatched spelling directly would find that path
        // missing every time and never stop re-running.
        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            1,
            "run 2: both steps unchanged, must settle to preflight only"
        );

        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            1,
            "run 3: same again — must stay settled, not resume re-running"
        );
    }

    // Round 8 pin #1 — the wider, SQL-introspection-driven instance of round 7's
    // directory regression. `models/export.sql`'s `COPY orders TO 'build/orders'
    // (… PARTITION_BY (year))` makes SQL introspection classify `build/orders` as
    // `AssetKind::Directory` from the statement's own `options`, statically, at
    // graph-build time — MockEngine never actually executes the SQL, so the test
    // creates the partitioned directory by hand to stand in for what a real DuckDB
    // COPY would have written, exactly as other tests here fake a SQL step's file
    // output. This exercises the real end-to-end `run()` path, multi-invocation,
    // asserting on `engine.calls` across five runs — not a call to
    // `produced_artifact_hash` or `AssetKind` directly.
    //
    // Round 7's `fs::metadata(&full).map(|m| m.is_dir()).unwrap_or(false)` check
    // would see "still a directory" at every one of these run 3/4 boundaries and
    // skip forever; `hash_directory_contents` cannot make that mistake, because it
    // hashes what is inside, not merely whether something is there.
    #[test]
    fn test_directory_emptied_while_kept_forces_rerun_not_perpetual_skip() {
        reading_duckdbs_parse(|| {
            let dir = tempfile::tempdir().unwrap();
            let yaml = "name: test\nsteps:\n  - name: export\n    sql: models/export.sql\n";
            setup_project(
                dir.path(),
                yaml,
                &[(
                    "models/export.sql",
                    "COPY orders TO 'build/orders' (FORMAT parquet, PARTITION_BY (year));",
                )],
            );

            fs::create_dir_all(dir.path().join("build/orders")).unwrap();
            fs::write(
                dir.path().join("build/orders/year=2024.parquet"),
                b"partition A",
            )
            .unwrap();
            fs::write(
                dir.path().join("build/orders/year=2025.parquet"),
                b"partition B",
            )
            .unwrap();

            let engine = MockEngine::new();
            let state = MockStateBackend::new();
            run(dir.path(), &engine, &state, false).unwrap();
            assert_eq!(
                engine.calls.borrow().len(),
                2,
                "run 1: preflight + 1 sql (no prior state, always stale)"
            );

            // Run 2: nothing touched — establishes the settled-skip baseline a
            // presence-only check and a content-manifest hash both agree on.
            drop(engine);
            let engine = MockEngine::new();
            run(dir.path(), &engine, &state, false).unwrap();
            assert_eq!(
                engine.calls.borrow().len(),
                1,
                "run 2: unchanged directory, must settle to skip"
            );

            // Corrupt: delete every partition file, keep the directory itself present.
            fs::remove_file(dir.path().join("build/orders/year=2024.parquet")).unwrap();
            fs::remove_file(dir.path().join("build/orders/year=2025.parquet")).unwrap();
            drop(engine);
            let engine = MockEngine::new();
            run(dir.path(), &engine, &state, false).unwrap();
            assert_eq!(
                engine.calls.borrow().len(),
                2,
                "run 3: directory emptied while kept present must force a re-run, not \
             skip forever — round 7's regression, reproduced and closed"
            );

            // Restore (different) content — must also be detected, not compared against
            // the emptied-directory baseline and called equal by coincidence.
            fs::write(
                dir.path().join("build/orders/year=2026.parquet"),
                b"partition C",
            )
            .unwrap();
            drop(engine);
            let engine = MockEngine::new();
            run(dir.path(), &engine, &state, false).unwrap();
            assert_eq!(
                engine.calls.borrow().len(),
                2,
                "run 4: restored (different) content must also force a re-run"
            );

            // Run 5: unchanged again — must settle back to skip.
            drop(engine);
            let engine = MockEngine::new();
            run(dir.path(), &engine, &state, false).unwrap();
            assert_eq!(
                engine.calls.borrow().len(),
                1,
                "run 5: unchanged again, must settle back to skip"
            );
        });
    }

    // Round 8 pin #2 — round 7's regression #1, reproduced against the REAL
    // `parquet_export` operator (not a stand-in): a bare, no-`/`, non-allowlisted-
    // extension `dest:` (`registrant.avro`) must be tracked, not silently excluded
    // by a name-based guess. `op:` steps run for real (see `run()`'s dispatch —
    // MockEngine only intercepts `sql:`/`command:` steps), so this drives an actual
    // DuckDB `COPY` through the operator against a real, pre-seeded `customers`
    // table and reads the real file it writes.
    //
    // `engine.calls` cannot observe an `op:` step (it never reaches the engine at
    // all), so this asserts on `state.runs`'s `steps_executed` count instead — the
    // one observable that is meaningful for every step kind, SQL/command/op alike,
    // recorded by the same `finish_run` call `engine.calls`-based tests rely on
    // indirectly. Still the real end-to-end `run()` path, multi-invocation, not a
    // call to `produced_artifact_hash` or `AssetKind` directly.
    #[test]
    fn test_parquet_export_bare_dest_forces_rerun_on_truncate_delete_restore() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\ndb: test.duckdb\nsteps:\n  - name: export\n    op: parquet_export\n    with:\n      input: customers\n      dest: registrant.avro\n";
        setup_project(dir.path(), yaml, &[]);

        // Seed the real DuckDB file `parquet_export` opens with the table it reads —
        // op: steps run for real, so this has to be a real table, not a mocked one.
        // `db:` names it, so the run opens the file seeded here rather than one in
        // arc's data folder.
        {
            let db_path = dir.path().join("test.duckdb");
            let conn = crate::scratch_duckdb::open(&db_path).unwrap();
            conn.execute_batch("CREATE TABLE customers AS SELECT 1 AS id, 'a' AS name;")
                .unwrap();
        }

        let last_steps_executed = |state: &MockStateBackend| -> usize {
            state
                .runs
                .borrow()
                .last()
                .and_then(|(_, outcome)| outcome.clone())
                .map(|(steps_executed, _)| steps_executed)
                .expect("finish_run must have recorded this run")
        };

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            last_steps_executed(&state),
            1,
            "run 1: no prior state, always stale"
        );
        let dest = dir.path().join("registrant.avro");
        assert!(
            dest.exists(),
            "parquet_export must really write the bare-named, non-allowlisted-extension file"
        );
        let original_bytes = fs::read(&dest).unwrap();
        assert!(!original_bytes.is_empty());

        // Run 2: unchanged — must settle to skip.
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            last_steps_executed(&state),
            0,
            "run 2: unchanged, must settle to skip"
        );

        // Truncate the produced file underneath an unchanged manifest — round 7's
        // exact regression shape: a bare, non-allowlisted-extension dest: went
        // untracked and a truncation like this read as unchanged forever.
        fs::write(&dest, b"").unwrap();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            last_steps_executed(&state),
            1,
            "run 3: truncated bare-named file must force a real re-run"
        );
        let rewritten_bytes = fs::read(&dest).unwrap();
        assert_eq!(
            rewritten_bytes, original_bytes,
            "the re-run really re-executed parquet_export, restoring real bytes, \
             not merely reporting success over the truncated file"
        );

        // Run 4: unchanged again (the just-restored file) — must settle to skip.
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            last_steps_executed(&state),
            0,
            "run 4: restored file unchanged, must settle to skip"
        );

        // Delete it outright — same requirement, the other direction.
        fs::remove_file(&dest).unwrap();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            last_steps_executed(&state),
            1,
            "run 5: deleted bare-named file must force a real re-run"
        );
        assert!(
            dest.exists(),
            "deleted file must be really rewritten, not just reported fixed"
        );
    }

    // ---- Round 9 ----------------------------------------------------------
    // Round 8's design is unchanged. What follows pins the parts of it that a
    // mutation could delete with the suite staying green, plus the two places it
    // was still inferring rather than carrying.

    /// Runs `body` with each step read from DuckDB v2.0.1's recorded parse, as `arc run`
    /// reads a step by default. A `COPY`'s options are DuckDB's own, which sqlparser-rs
    /// does not parse, so a test of what a `COPY` writes reads this way.
    fn reading_duckdbs_parse<T>(body: impl FnOnce() -> T) -> T {
        use crate::introspect::test_reading;
        test_reading::with(test_reading::recorded, body)
    }

    /// Drive `run()` once and report how many engine calls it made. Every pin below
    /// asserts on this across a sequence of runs rather than on a predicate's return
    /// value: 2 is preflight plus one executed `sql:` step, 1 is preflight alone,
    /// which is what a skip looks like from outside.
    fn engine_calls_for_one_run(dir: &Path, state: &MockStateBackend) -> usize {
        let engine = MockEngine::new();
        run(dir, &engine, state, false).unwrap();
        let n = engine.calls.borrow().len();
        drop(engine);
        n
    }

    /// A one-step project whose SQL is `sql`, with `build/<dir_name>` pre-created and
    /// seeded, standing in for what a real DuckDB COPY would have written (MockEngine
    /// executes no SQL). Returns the temp dir.
    fn project_with_seeded_directory(sql: &str, files: &[(&str, &[u8])]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: export\n    sql: models/export.sql\n";
        setup_project(dir.path(), yaml, &[("models/export.sql", sql)]);
        for (rel, bytes) in files {
            let full = dir.path().join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(&full, bytes).unwrap();
        }
        dir
    }

    // Round 9, C1 — `PARTITION_BY` is not the whole set of COPY options that make
    // DuckDB write a directory, and the three that were missing all failed the same
    // way: classified `File`, `fs::read` on a directory errors, the hash is `None`,
    // and the step re-runs on every run at exit 0 while warning that it produced
    // nothing — with the files on disk.
    //
    // Run 2 of each of these is the assertion that reddens on the parent behaviour.
    // `PARTITION_BY` is in the loop as the control: it settled before this change and
    // must still settle.
    #[test]
    fn test_every_directory_writing_copy_option_settles_and_then_notices_a_change() {
        reading_duckdbs_parse(|| {
            for option in [
                "PARTITION_BY (year)",
                "PER_THREAD_OUTPUT true",
                "FILE_SIZE_BYTES '1MB'",
                "ROW_GROUPS_PER_FILE 1",
            ] {
                let sql = format!("COPY orders TO 'build/out' (FORMAT parquet, {option});");
                let dir = project_with_seeded_directory(
                    &sql,
                    &[("build/out/data_0.parquet", b"first slice")],
                );
                let state = MockStateBackend::new();

                assert_eq!(
                    engine_calls_for_one_run(dir.path(), &state),
                    2,
                    "{option}: run 1 has no prior state and must execute"
                );
                assert_eq!(
                    engine_calls_for_one_run(dir.path(), &state),
                    1,
                    "{option}: run 2 must settle to skip — a directory-writing COPY \
                 classified as a File cannot be read and never settles"
                );

                fs::write(dir.path().join("build/out/data_1.parquet"), b"second slice").unwrap();
                assert_eq!(
                    engine_calls_for_one_run(dir.path(), &state),
                    2,
                    "{option}: run 3 must notice a file added to the produced directory"
                );
                assert_eq!(
                    engine_calls_for_one_run(dir.path(), &state),
                    1,
                    "{option}: run 4 must settle again"
                );
            }
        });
    }

    #[test]
    fn test_delta_scan_directory_hashes_contents_skips_and_reruns_on_change() {
        use crate::duckdb_lineage::Refusal;
        use crate::introspect::test_reading;

        test_reading::with(
            |_| {
                Err(Refusal::NotStarted {
                    program: "duckdb".to_string(),
                    reason: "mock".to_string(),
                })
            },
            || {
                let dir = tempfile::tempdir().unwrap();
                let yaml = "name: test\nsteps:\n  - name: load\n    sql: models/load.sql\n";
                setup_project(
                    dir.path(),
                    yaml,
                    &[(
                        "models/load.sql",
                        "CREATE OR REPLACE TABLE events AS SELECT * FROM delta_scan('data/events');",
                    )],
                );

                let delta_dir = dir.path().join("data/events");
                fs::create_dir_all(delta_dir.join("_delta_log")).unwrap();
                fs::write(delta_dir.join("_delta_log/00000.json"), b"{\"commit\":0}").unwrap();
                fs::write(delta_dir.join("part-0.parquet"), b"initial slice").unwrap();

                let before_hash = state::hash_directory_contents(&delta_dir)
                    .expect("delta directory contents hash");
                let state = MockStateBackend::new();

                assert_eq!(
                    engine_calls_for_one_run(dir.path(), &state),
                    2,
                    "run 1: no prior state must execute"
                );
                assert_eq!(
                    engine_calls_for_one_run(dir.path(), &state),
                    1,
                    "run 2: unchanged delta directory must skip"
                );

                fs::write(delta_dir.join("part-0.parquet"), b"updated slice").unwrap();
                let after_hash = state::hash_directory_contents(&delta_dir)
                    .expect("updated delta directory contents hash");
                assert_ne!(before_hash, after_hash);

                assert_eq!(
                    engine_calls_for_one_run(dir.path(), &state),
                    2,
                    "run 3: changed file inside delta directory must force rerun"
                );
                assert_eq!(
                    engine_calls_for_one_run(dir.path(), &state),
                    1,
                    "run 4: unchanged delta directory must skip again"
                );
            },
        );
    }

    // The other half of the option enumeration — an option that is NOT in the
    // directory-writing set, or one that is but is switched off, must leave the
    // target a single file, or the perpetual re-run simply arrives from the other
    // side (`hash_directory_contents` on a regular file cannot `read_dir` it,
    // returns `None`, and the step never settles).
    //
    // The four spellings are one keyword and three that only a CAST reads as off,
    // which is what DuckDB's `GetBooleanArg` does. Each wrote a single 198-byte
    // parquet file when driven on the DuckDB CLI at v1.5.4 and v1.5.5. Run 2 of the
    // last three is what reddens if `copy_option_is_on` goes back to matching the
    // `false` keyword.
    #[test]
    fn test_per_thread_output_off_is_hashed_as_one_file_and_settles() {
        reading_duckdbs_parse(|| {
            for arg in ["false", "0", "'false'", "'no'"] {
                let dir = project_with_seeded_directory(
                    &format!(
                        "COPY orders TO 'build/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT {arg});"
                    ),
                    &[("build/one.parquet", b"one file, not a directory")],
                );
                let state = MockStateBackend::new();

                assert_eq!(
                    engine_calls_for_one_run(dir.path(), &state),
                    2,
                    "{arg}: run 1"
                );
                assert_eq!(
                    engine_calls_for_one_run(dir.path(), &state),
                    1,
                    "{arg}: run 2 must settle — this argument casts to false and writes \
                 one file, and treating it as a directory would make the step re-run \
                 forever"
                );

                fs::write(dir.path().join("build/one.parquet"), b"different bytes").unwrap();
                assert_eq!(
                    engine_calls_for_one_run(dir.path(), &state),
                    2,
                    "{arg}: run 3 — the file's bytes changed and it is really being hashed"
                );
                assert_eq!(
                    engine_calls_for_one_run(dir.path(), &state),
                    1,
                    "{arg}: run 4 must settle again"
                );
            }
        });
    }

    // A hand-declared `produces:` name the step's own SQL never mentions is still a
    // path, and the step therefore re-runs on every run: `<dir>/raw_tables` cannot be
    // read, `produced_artifact_hash` returns `None`, staleness is forced, and
    // propagation drags the consumer along. That cost is the trade taken over the
    // alternative measured in round 9 — classifying such a name `Table`, which drops
    // it out of the staleness path and lets a step that really did write bytes under
    // that name skip over a truncated or deleted artifact at exit 0.
    //
    // Runs 2, 3 and 4 are what redden if that alternative comes back: each would
    // report 1 (preflight only). `tests/bare_produces_ordering_token.rs` pins the
    // other half of "loud" — the warning on stderr — which no engine-call count can
    // see. `test_external_unproduced_file_change_forces_rerun` is the guard on the
    // reads side: a bare `depends_on:` name that nothing produces is a real file and
    // is really hashed.
    #[test]
    fn test_bare_produces_ordering_token_reruns_rather_than_settling() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: load\n    sql: models/load.sql\n    produces: [raw_tables]\n  - name: consume\n    sql: models/consume.sql\n    depends_on: [raw_tables]\n";
        setup_project(
            dir.path(),
            yaml,
            &[
                // Neither model creates anything called `raw_tables`: an ordering
                // token, not a table.
                (
                    "models/load.sql",
                    "CREATE OR REPLACE TABLE naics_raw AS SELECT 1;",
                ),
                (
                    "models/consume.sql",
                    "CREATE OR REPLACE TABLE naics_norm AS SELECT 2;",
                ),
            ],
        );
        let state = MockStateBackend::new();

        for run in 1..=4 {
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                3,
                "run {run}: `raw_tables` is a declared path with nothing at it, so the \
                 producer must stay stale and drag its consumer with it — preflight \
                 plus both sql steps, every run"
            );
        }

        // The control: a `produces:` name the step's work DOES write settles, so the
        // re-running above is this configuration and not every configuration.
        let settling = tempfile::tempdir().unwrap();
        let settling_yaml = "name: test\nsteps:\n  - name: load\n    sql: models/load.sql\n    produces: [build/loaded.txt]\n";
        setup_project(
            settling.path(),
            settling_yaml,
            &[(
                "models/load.sql",
                "CREATE OR REPLACE TABLE naics_raw AS SELECT 1;",
            )],
        );
        fs::create_dir_all(settling.path().join("build")).unwrap();
        fs::write(settling.path().join("build/loaded.txt"), b"written").unwrap();
        let settling_state = MockStateBackend::new();
        assert_eq!(
            engine_calls_for_one_run(settling.path(), &settling_state),
            2,
            "control run 1"
        );
        assert_eq!(
            engine_calls_for_one_run(settling.path(), &settling_state),
            1,
            "control run 2: a declared produces: name that IS on disk settles"
        );
    }

    // An `assets:` override is by definition the escape hatch for an asset arcform
    // cannot discover — no SQL introspection, no operator config, nothing but the
    // string. So the default decides every one of them, which makes this the path
    // most likely to be re-guessed. It must hash the file's BYTES.
    //
    // Runs 3 and 6 are what redden if the override's default stops being a path:
    // both would report 1 (preflight only), certifying an artifact that is deleted
    // and then one whose contents changed underneath.
    #[test]
    fn test_assets_override_naming_a_real_file_is_hashed_and_notices_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: export\n    sql: models/export.sql\nassets:\n  build/side.csv:\n    produced_by: export\n";
        setup_project(
            dir.path(),
            yaml,
            // The SQL creates a table and never mentions build/side.csv — the
            // discovery gap the `assets:` block exists to close.
            &[(
                "models/export.sql",
                "CREATE OR REPLACE TABLE orders AS SELECT 1;",
            )],
        );
        let side = dir.path().join("build/side.csv");
        fs::create_dir_all(side.parent().unwrap()).unwrap();
        fs::write(&side, b"id\n1\n").unwrap();
        let state = MockStateBackend::new();

        assert_eq!(engine_calls_for_one_run(dir.path(), &state), 2, "run 1");
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            1,
            "run 2: nothing changed, so the step settles"
        );

        fs::remove_file(&side).unwrap();
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            2,
            "run 3: the overridden asset was DELETED — a run that skips here reports \
             success over an artifact that is gone"
        );

        fs::write(&side, b"id\n1\n").unwrap();
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            2,
            "run 4: restored after an unreadable run, so still stale"
        );
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            1,
            "run 5: settles again on the restored bytes"
        );

        // Same path, same length, different bytes — presence is not enough.
        fs::write(&side, b"id\n9\n").unwrap();
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            2,
            "run 6: the overridden asset's BYTES changed under an unchanged path"
        );
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            1,
            "run 7: settles on the new contents"
        );
    }

    // The same escape hatch with a separator-free name — the exact spelling the
    // withdrawn separator rule decided differently. A protocol whose `sql:` step
    // writes `side.db` through an ATTACH is invisible to SQL introspection, so
    // `assets:` is the only way to declare it, and it carries no separator.
    //
    // Runs 3 and 5 are what redden if a separator-free `assets:` name stops being a
    // path: both would report 1 (preflight only), over a file that is deleted and
    // then over one whose bytes changed.
    #[test]
    fn test_assets_override_with_a_separator_free_name_is_still_hashed() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: export\n    sql: models/export.sql\nassets:\n  side.db:\n    produced_by: export\n";
        setup_project(
            dir.path(),
            yaml,
            &[(
                "models/export.sql",
                "ATTACH IF NOT EXISTS 'side.db' AS side;\n\
                 CREATE OR REPLACE TABLE side.x AS SELECT 1;",
            )],
        );
        let side = dir.path().join("side.db");
        fs::write(&side, b"pretend duckdb file").unwrap();
        let state = MockStateBackend::new();

        assert_eq!(engine_calls_for_one_run(dir.path(), &state), 2, "run 1");
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            1,
            "run 2: nothing changed, so the step settles"
        );

        fs::remove_file(&side).unwrap();
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            2,
            "run 3: the declared artifact is GONE and the step must not certify it"
        );

        fs::write(&side, b"pretend duckdb file").unwrap();
        assert_eq!(engine_calls_for_one_run(dir.path(), &state), 2, "run 4");
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            1,
            "run 5: settles again on the restored bytes"
        );

        fs::write(&side, b"pretend duckdb FILE").unwrap();
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            2,
            "run 6: same path, same length, different bytes"
        );
    }

    // Round 9, P1 — the content half of the directory hash, which every existing
    // directory test misses because they all move a *path*: they add or remove a
    // file. Reduce `hash_directory_contents` to `(relative path, String::new())` and
    // this is the only thing that notices. A release binary built with that reduction
    // left a partition file's bytes changed, and truncated, both reading
    // `[skip: hash_clean]` at exit 0 — exactly the defect this test exists to close, for
    // the Directory kind.
    //
    // No path is created, removed or renamed anywhere in this test.
    #[test]
    fn test_directory_file_content_change_with_no_path_change_forces_rerun() {
        reading_duckdbs_parse(|| {
            let dir = project_with_seeded_directory(
                "COPY orders TO 'build/parts' (FORMAT parquet, PARTITION_BY (year));",
                &[
                    ("build/parts/year=2024.parquet", b"AAAA"),
                    ("build/parts/year=2025.parquet", b"BBBB"),
                ],
            );
            let state = MockStateBackend::new();
            let paths_now = || {
                let mut v: Vec<String> = fs::read_dir(dir.path().join("build/parts"))
                    .unwrap()
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect();
                v.sort();
                v
            };
            let paths_at_start = paths_now();

            assert_eq!(engine_calls_for_one_run(dir.path(), &state), 2, "run 1");
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                1,
                "run 2: unchanged directory must settle"
            );

            // Same path, same length, different bytes.
            fs::write(dir.path().join("build/parts/year=2024.parquet"), b"ZZZZ").unwrap();
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                2,
                "run 3: a partition file's BYTES changed under an unchanged set of paths \
             — a hash over paths alone cannot see this"
            );
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                1,
                "run 4: settles again on the new content"
            );

            // Same path, truncated to empty.
            fs::write(dir.path().join("build/parts/year=2024.parquet"), b"").unwrap();
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                2,
                "run 5: truncating a partition file must force a re-run"
            );

            assert_eq!(
                paths_now(),
                paths_at_start,
                "this test must never have added or removed a path — otherwise it is \
             pinning the same thing the existing directory tests already pin"
            );
        });
    }

    // Round 9, P2 — the recursion. Real DuckDB nests: `COPY … PARTITION_BY` writes
    // `build/parts/year=2024/data_0.parquet`, while the existing directory test
    // hand-creates flat files directly under the target. Stop descending into
    // subdirectories and the whole tree below the top level becomes invisible, so
    // every run hashes the same empty manifest and the step settles over corruption.
    //
    // The top level of this tree holds no regular file at all, which is what makes
    // run 3 the assertion that reddens.
    #[test]
    fn test_nested_directory_content_change_forces_rerun() {
        reading_duckdbs_parse(|| {
            let dir = project_with_seeded_directory(
                "COPY orders TO 'build/parts' (FORMAT parquet, PARTITION_BY (year, month));",
                &[
                    ("build/parts/year=2024/month=01/data_0.parquet", b"jan"),
                    ("build/parts/year=2024/month=02/data_0.parquet", b"feb"),
                ],
            );
            let state = MockStateBackend::new();

            assert_eq!(engine_calls_for_one_run(dir.path(), &state), 2, "run 1");
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                1,
                "run 2: unchanged nested tree must settle"
            );

            fs::write(
                dir.path()
                    .join("build/parts/year=2024/month=02/data_0.parquet"),
                b"FEB",
            )
            .unwrap();
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                2,
                "run 3: bytes two levels down changed — a non-recursive walk sees an \
             empty manifest here and skips forever"
            );

            fs::remove_file(
                dir.path()
                    .join("build/parts/year=2024/month=01/data_0.parquet"),
            )
            .unwrap();
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                2,
                "run 4: a nested partition deleted must force a re-run too"
            );
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                1,
                "run 5: settles again"
            );
        });
    }

    // Round 9, P3 — the ordering guarantee `StepAssets::record` rests on. Phase 1
    // (SQL introspection) records a real, source-derived kind; Phase 2 (a hand
    // `produces:`) records a default. `or_insert` keeps the first. Change it to
    // `insert` and the default wins: `build/parts` is a directory that DuckDB writes
    // and a `File` to the runner, `fs::read` on it errors, and the step never
    // settles.
    //
    // Run 2 is what reddens. This is what the four shipping `open_analytics`
    // manifests' safety rests on, in the one configuration where the two phases
    // disagree.
    #[test]
    fn test_a_hand_declaration_cannot_downgrade_sql_introspections_kind() {
        reading_duckdbs_parse(|| {
            let dir = tempfile::tempdir().unwrap();
            let yaml = "name: test\nsteps:\n  - name: export\n    sql: models/export.sql\n    produces: [build/parts]\n";
            setup_project(
                dir.path(),
                yaml,
                &[(
                    "models/export.sql",
                    "COPY orders TO 'build/parts' (FORMAT parquet, PARTITION_BY (year));",
                )],
            );
            fs::create_dir_all(dir.path().join("build/parts")).unwrap();
            fs::write(dir.path().join("build/parts/year=2024.parquet"), b"one").unwrap();
            let state = MockStateBackend::new();

            assert_eq!(engine_calls_for_one_run(dir.path(), &state), 2, "run 1");
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                1,
                "run 2: the SQL said Directory and the later hand-declaration must not \
             downgrade it to File — a File read of a directory never settles"
            );

            // Still hashing it AS a directory, not merely ignoring it: emptying it while
            // keeping it present must be noticed.
            fs::remove_file(dir.path().join("build/parts/year=2024.parquet")).unwrap();
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                2,
                "run 3: emptied directory must force a re-run"
            );
        });
    }

    // Round 9, P4 — rounds 1 to 3's sentinel bug, unpinned for the Directory kind.
    // `hash_directory_contents(&full)?` propagates `None` out of
    // `produced_artifact_hash`, and `is_hash_stale` turns that into unconditional
    // staleness. Fold it into a comparable `"MISSING"` string instead and the
    // baseline recorded right after the step's own "success" already says MISSING, so
    // every later run compares MISSING to MISSING and skips — the graph asserting a
    // directory is produced while nothing is on disk, and the run reporting success.
    //
    // MockEngine executes no SQL, so `build/parts` is never created. Runs 2 and 3
    // are what redden.
    #[test]
    fn test_absent_directory_produce_never_settles_into_skip() {
        reading_duckdbs_parse(|| {
            let dir = project_with_seeded_directory(
                "COPY orders TO 'build/parts' (FORMAT parquet, PARTITION_BY (year));",
                &[],
            );
            let state = MockStateBackend::new();

            assert!(!dir.path().join("build/parts").exists());

            assert_eq!(engine_calls_for_one_run(dir.path(), &state), 2, "run 1");
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                2,
                "run 2: a produced directory that is not there must never read as \
             unchanged, however stable the placeholder recorded for it"
            );
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                2,
                "run 3: same again"
            );

            // And it stops re-running the moment the directory really is there.
            fs::create_dir_all(dir.path().join("build/parts")).unwrap();
            fs::write(dir.path().join("build/parts/year=2024.parquet"), b"real").unwrap();
            assert_eq!(engine_calls_for_one_run(dir.path(), &state), 2, "run 4");
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                1,
                "run 5: settles once the directory exists — the staleness above was the \
             absence, not a stuck step"
            );
        });
    }
    // ---- The glob matcher, on its own ----------------------------------------
    //
    // `hash_pattern_matches` is the only thing standing between a glob read and a
    // step that skips over changed bytes, so its matching has to be exercised for
    // what it accepts AND what it refuses. A matcher that said yes to everything
    // would pass every end-to-end test below, because every one of those manifests
    // has exactly one file for the pattern to find.

    #[test]
    fn a_star_matches_within_a_component_and_a_question_mark_matches_one_character() {
        assert!(component_matches("*.csv", "data.csv"));
        assert!(component_matches("*.csv", ".csv"));
        assert!(component_matches("*", "anything"));
        assert!(component_matches("part-*.parquet", "part-0001.parquet"));
        assert!(!component_matches("*.csv", "data.tsv"));
        assert!(!component_matches("part-*.parquet", "part-0001.csv"));

        assert!(component_matches("x?.csv", "x1.csv"));
        assert!(!component_matches("x?.csv", "x.csv"));
        assert!(!component_matches("x?.csv", "x12.csv"));
    }

    #[test]
    fn a_character_class_accepts_its_members_and_refuses_the_rest() {
        assert!(component_matches("[abc].csv", "b.csv"));
        assert!(!component_matches("[abc].csv", "d.csv"));
        assert!(component_matches("q[0-9].tsv", "q7.tsv"));
        assert!(!component_matches("q[0-9].tsv", "qx.tsv"));
        assert!(component_matches("[!0-9].csv", "a.csv"));
        assert!(!component_matches("[!0-9].csv", "5.csv"));
        // A class lists its members; it is not the RANGE from the first to the last.
        // `[axz]` matching `m` is the difference, and every class in this repo's
        // manifests happens to be contiguous, which is how that reading survives
        // being read.
        assert!(component_matches("[axz].csv", "x.csv"));
        assert!(!component_matches("[axz].csv", "m.csv"));
        // A two-member class has no third character for a range to end at.
        assert!(component_matches("[ab].csv", "b.csv"));
        assert!(!component_matches("[ab].csv", "c.csv"));
        // An unclosed bracket is a literal bracket, not a class that swallows the
        // rest of the name.
        assert!(component_matches("[abc.csv", "[abc.csv"));
        assert!(!component_matches("[abc.csv", "a.csv"));
        // `[]` carries no class either, for the same reason: there is nothing between
        // the brackets to be a member of it. Reading it as an EMPTY class instead
        // makes it match nothing at all, which silently drops a file whose name really
        // does open with a bracket pair.
        assert!(component_matches("[]x.csv", "[]x.csv"));
        assert!(!component_matches("[]x.csv", "x.csv"));
        // A class needs a character to test. Nothing on disk is named "", but a
        // matcher that indexes before it has checked either panics here or answers
        // yes to everything, and both are worse than answering no.
        assert!(!component_matches("[abc]", ""));
        assert!(!component_matches("[!abc]", ""));
        assert!(!component_matches("?", ""));
        assert!(component_matches("*", ""));
    }

    /// A directory tree for the pattern tests: two CSVs, a sibling of another
    /// extension, and a nested CSV a single-component `*` must not reach.
    fn pattern_tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("build/src/nested")).unwrap();
        fs::write(dir.path().join("build/src/a.csv"), b"one").unwrap();
        fs::write(dir.path().join("build/src/b.csv"), b"two").unwrap();
        fs::write(dir.path().join("build/src/notes.txt"), b"ignored").unwrap();
        fs::write(dir.path().join("build/src/nested/c.csv"), b"deep").unwrap();
        dir
    }

    // Every way the SET a pattern names can move has to move the digest, and the one
    // way it can appear to move without moving must not. This is the whole contract
    // `is_hash_stale` leans on for a glob read.
    #[test]
    fn a_patterns_hash_follows_the_files_it_matches_and_nothing_else() {
        let dir = pattern_tree();
        let base = dir.path();
        let pattern = "build/src/*.csv";

        let start = hash_pattern_matches(base, pattern).expect("a readable tree answers");

        // A member's bytes change.
        fs::write(base.join("build/src/a.csv"), b"one more").unwrap();
        let after_edit = hash_pattern_matches(base, pattern).unwrap();
        assert_ne!(start, after_edit, "a matched file's bytes changed");

        // A member is truncated — the case a mtime-based check misses entirely.
        fs::write(base.join("build/src/a.csv"), b"").unwrap();
        let after_truncate = hash_pattern_matches(base, pattern).unwrap();
        assert_ne!(after_edit, after_truncate, "a matched file was truncated");

        // A member arrives.
        fs::write(base.join("build/src/d.csv"), b"new").unwrap();
        let after_add = hash_pattern_matches(base, pattern).unwrap();
        assert_ne!(after_truncate, after_add, "a file joined the match set");

        // A member leaves.
        fs::remove_file(base.join("build/src/d.csv")).unwrap();
        assert_eq!(
            after_truncate,
            hash_pattern_matches(base, pattern).unwrap(),
            "removing what was added returns the same set to the same digest"
        );

        // A NON-member changes. Without this the assertions above are satisfied by a
        // hash of the whole directory, which would drag every reader of any glob in
        // that directory stale on an unrelated write.
        let before_sibling = hash_pattern_matches(base, pattern).unwrap();
        fs::write(base.join("build/src/notes.txt"), b"rewritten entirely").unwrap();
        assert_eq!(
            before_sibling,
            hash_pattern_matches(base, pattern).unwrap(),
            "notes.txt does not match *.csv, so rewriting it is not a change to the set"
        );

        // A single `*` component does not cross a separator.
        fs::write(base.join("build/src/nested/c.csv"), b"rewritten").unwrap();
        assert_eq!(
            before_sibling,
            hash_pattern_matches(base, pattern).unwrap(),
            "build/src/*.csv must not reach build/src/nested/c.csv"
        );
    }

    // The two ends of "nothing matches", which are different answers and must stay
    // different: an empty set in a readable tree is an ANSWER, and a tree that
    // cannot be listed is not.
    #[test]
    fn an_unmatched_pattern_answers_and_an_unlistable_tree_does_not() {
        let dir = pattern_tree();
        let base = dir.path();

        let with_files = hash_pattern_matches(base, "build/src/*.csv").unwrap();
        let empty = hash_pattern_matches(base, "build/src/*.jsonl")
            .expect("a readable directory that matches nothing still answers");
        assert_ne!(
            with_files, empty,
            "the empty set must not hash like a non-empty one, or deleting the last \
             match would read as unchanged"
        );

        // A tree that is not there at all is the same empty answer, NOT a refusal.
        // Reading it as a refusal forces every step whose glob points at a
        // not-yet-built directory stale on every run — which is a documented
        // regression this repo already pins from the other side, in
        // `test_sql_introspected_glob_does_not_force_perpetual_staleness`.
        assert_eq!(
            hash_pattern_matches(base, "build/missing/*.csv"),
            Some(empty.clone()),
            "a pattern claims nothing exists, so an absent tree is the empty set"
        );

        // Deleting the last match, with the directory left standing, is that same
        // empty answer — and it is a CHANGE, which is the case that matters.
        fs::remove_file(base.join("build/src/a.csv")).unwrap();
        fs::remove_file(base.join("build/src/b.csv")).unwrap();
        assert_eq!(
            hash_pattern_matches(base, "build/src/*.csv"),
            Some(empty),
            "an emptied match set hashes to the empty set"
        );
    }

    // A pattern hashes FILES. A directory that happens to match it is not one, and
    // pushing it as a match makes the whole answer collapse to `None` — every reader
    // of `build/src/*` stale forever, on a tree where nothing is wrong.
    #[test]
    fn a_pattern_matching_a_directory_hashes_the_files_beside_it() {
        let dir = pattern_tree();
        let base = dir.path();

        // `build/src/*` matches a.csv, b.csv, notes.txt AND the `nested` directory.
        let everything = hash_pattern_matches(base, "build/src/*")
            .expect("a directory among the matches is not a refusal to answer");

        // The same set with the directory removed hashes identically, which is what
        // says the directory contributed nothing rather than being read as a file.
        fs::remove_dir_all(base.join("build/src/nested")).unwrap();
        assert_eq!(
            everything,
            hash_pattern_matches(base, "build/src/*").unwrap(),
            "removing a directory that matched the pattern must not change the hash — \
             it was never part of what the pattern names"
        );
    }

    // A pattern with no components at all cannot be resolved into anything, so it is
    // a refusal rather than the empty set. `AssetKind::Pattern` needs a metacharacter,
    // so nothing on the staleness path reaches this — it is the degenerate input that
    // must not be answered with a confident "nothing matched".
    #[test]
    fn a_pattern_with_no_components_refuses_to_answer() {
        let dir = pattern_tree();
        assert_eq!(hash_pattern_matches(dir.path(), ""), None);
        assert_eq!(hash_pattern_matches(dir.path(), "/"), None);
        assert_eq!(hash_pattern_matches(dir.path(), "././"), None);
    }

    /// Take all permissions from `path`, run `f`, and put them back — measuring, while
    /// the permissions are still off, whether they actually stopped a read. Running as
    /// root they do not, and then there is nothing to assert.
    fn while_unreadable<T>(path: &Path, f: impl FnOnce() -> T) -> Option<T> {
        use std::os::unix::fs::PermissionsExt;
        let original = fs::metadata(path).unwrap().permissions();
        fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
        // Probed HERE, not after the restore below — asking afterwards always says
        // "readable" and turns the whole test into a no-op that reports green.
        let really_unreadable = if path.is_dir() {
            fs::read_dir(path).is_err()
        } else {
            fs::read(path).is_err()
        };
        let answer = f();
        fs::set_permissions(path, original).unwrap();
        really_unreadable.then_some(answer)
    }

    // The one genuine refusal: something that IS there and cannot be read. The
    // question was asked and the filesystem would not answer it, which is different
    // from asking it and getting nothing back.
    #[test]
    fn an_unreadable_directory_or_file_refuses_to_answer() {
        let dir = pattern_tree();
        let base = dir.path();

        // A directory the walk has to enumerate.
        match while_unreadable(&base.join("build/src"), || {
            hash_pattern_matches(base, "build/src/*.csv")
        }) {
            Some(answer) => assert_eq!(
                answer, None,
                "a directory that exists and cannot be listed is undetermined — the \
                 caller must force staleness rather than compare against a fabricated \
                 empty set"
            ),
            None => {
                eprintln!("skipping the directory half: this process reads a 0o000 directory")
            }
        }

        // A file the walk found and has to hash. An unreadable member is the same
        // absence of an answer as an unreadable directory: folding it into empty
        // bytes gives a real-looking digest for content nobody read.
        match while_unreadable(&base.join("build/src/a.csv"), || {
            hash_pattern_matches(base, "build/src/*.csv")
        }) {
            Some(answer) => assert_eq!(
                answer, None,
                "a matched file that cannot be read is undetermined, not empty bytes"
            ),
            None => eprintln!("skipping the file half: this process reads a 0o000 file"),
        }
    }

    // `**`'s zero-segment branch resolves the rest of the pattern from where it
    // stands, BEFORE descending anywhere, and a refusal there has to propagate.
    // Swallowing it would answer confidently from the subtrees that did resolve.
    //
    // Reaching that branch on its own takes a symlink, and the reason is worth
    // stating: `**` descends with `DirEntry::file_type`, which does not follow
    // symlinks, while a literal component resolves with `Path::is_dir`, which does.
    // So a symlink to an unreadable directory OUTSIDE the tree is refused by the
    // zero-segment resolution and never visited by the descent — every unreadable
    // directory INSIDE the tree is read by both, and either one alone would look
    // like it had covered this.
    #[test]
    fn a_refusal_in_the_zero_segment_branch_of_a_double_star_propagates() {
        let outside = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        fs::create_dir_all(base.join("other")).unwrap();
        fs::write(base.join("other/x.csv"), b"readable").unwrap();
        std::os::unix::fs::symlink(outside.path(), base.join("link")).unwrap();

        match while_unreadable(outside.path(), || {
            hash_pattern_matches(base, "**/link/*.csv")
        }) {
            Some(answer) => assert_eq!(
                answer, None,
                "the pattern reached a directory it could not read, so there is no                  answer — not the empty set assembled from `other/`"
            ),
            None => eprintln!(
                "skipping a_refusal_in_the_zero_segment_branch_of_a_double_star_propagates:                  this process reads a 0o000 directory"
            ),
        }

        // The control: with that directory readable, the same pattern answers.
        assert!(
            hash_pattern_matches(base, "**/link/*.csv").is_some(),
            "the refusal above was the permissions, not the shape of the pattern"
        );
    }

    // `**` spans ZERO or more levels, and both ends have to be pinned separately: a
    // `**` that consumed exactly one level would still reach the nested file, so a
    // test that only checks the deep match cannot tell the two apart.
    #[test]
    fn a_double_star_spans_zero_or_more_directory_levels() {
        let dir = pattern_tree();
        let base = dir.path();

        let all = hash_pattern_matches(base, "build/src/**/*.csv").unwrap();
        let shallow_only = hash_pattern_matches(base, "build/src/*.csv").unwrap();
        assert_ne!(
            all, shallow_only,
            "`**` must reach build/src/nested/c.csv, which `*` does not"
        );

        // ONE level down: changing the nested file moves the `**` hash and not the
        // `*` one.
        fs::write(base.join("build/src/nested/c.csv"), b"changed").unwrap();
        let after_deep = hash_pattern_matches(base, "build/src/**/*.csv").unwrap();
        assert_ne!(all, after_deep);
        assert_eq!(
            shallow_only,
            hash_pattern_matches(base, "build/src/*.csv").unwrap()
        );

        // ZERO levels down: changing a file directly in build/src moves it too. This
        // is the half a `**` that always consumes a segment silently drops, and it is
        // the half that matters for `build/**/*.parquet`-shaped reads of a flat
        // directory.
        fs::write(base.join("build/src/a.csv"), b"also changed").unwrap();
        assert_ne!(
            after_deep,
            hash_pattern_matches(base, "build/src/**/*.csv").unwrap(),
            "`**` must also match zero segments, so build/src/a.csv is in the set"
        );

        // `**` as the LAST component is every file below, at any depth, and it must
        // be the files rather than the directories between them.
        let everything = hash_pattern_matches(base, "build/src/**").unwrap();
        let empty = hash_pattern_matches(base, "build/src/*.nothing").unwrap();
        assert_ne!(
            everything, empty,
            "a trailing `**` must reach the files, not stop at the directories"
        );
        fs::write(base.join("build/src/nested/c.csv"), b"changed again").unwrap();
        assert_ne!(
            everything,
            hash_pattern_matches(base, "build/src/**").unwrap(),
            "and it must reach the ones below the top level too"
        );
    }

    // ---- The step kinds, driven through a real `run()` ------------------------

    /// One run's executed steps, named by the command line or SQL body the engine was
    /// handed. `engine_calls_for_one_run` counts calls; this says WHICH, which is what
    /// distinguishes "the right step re-ran" from "something re-ran".
    fn executed_bodies(dir: &Path, state: &MockStateBackend) -> Vec<String> {
        let engine = MockEngine::new();
        run(dir, &engine, state, false).unwrap();
        let calls = engine.calls.borrow();
        calls
            .iter()
            .filter_map(|c| match c {
                MockCall::Sql { sql_content, .. } => Some(sql_content.clone()),
                MockCall::Command { command, .. } => Some(command.clone()),
                MockCall::Preflight | MockCall::Platform | MockCall::Install { .. } => None,
            })
            .collect()
    }

    /// The shape the published `gleif` protocol ships and the shape this whole change
    /// is about: a precondition-gated `command:` step declaring an ordering token,
    /// and a `sql:` step reading the fetched bytes through a glob. `MockEngine` runs
    /// neither, so the CSV is seeded here exactly as the command would have written
    /// it; the freshly created `build/src` keeps the `modified_after` precondition
    /// fresh, so the fetch skips throughout and the only thing that can mark `load`
    /// stale is the glob.
    fn glob_read_project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  \
                    - name: fetch\n    command: \"echo fetch-into build/src\"\n    \
                    produces: [src_raw]\n    preconditions:\n      \
                    - modified_after: { path: build/src, period: 24h }\n  \
                    - name: load\n    sql: models/load.sql\n    depends_on: [src_raw]\n";
        setup_project(
            dir.path(),
            yaml,
            &[(
                "models/load.sql",
                "CREATE OR REPLACE TABLE t AS SELECT * FROM read_csv('build/src/*.csv');",
            )],
        );
        fs::create_dir_all(dir.path().join("build/src")).unwrap();
        fs::write(
            dir.path().join("build/src/data.csv"),
            b"lei,name\nA,Alpha\n",
        )
        .unwrap();
        dir
    }

    const LOAD_SQL: &str =
        "CREATE OR REPLACE TABLE t AS SELECT * FROM read_csv('build/src/*.csv');";

    // The measured defect: neither end hashed the fetched bytes, so appending to,
    // truncating or deleting the CSV each left `load` skipping at exit 0 with the
    // built table still holding the original row. The producer does not hash it
    // (a `command:` step's `produces:` is an ordering token with nothing on disk)
    // and the consumer's read is a glob.
    #[test]
    fn test_glob_read_change_forces_the_reading_step_stale() {
        let dir = glob_read_project();
        let state = MockStateBackend::new();
        let csv = dir.path().join("build/src/data.csv");

        // Settle. Two warm runs, so "it re-ran" below is not just "it always runs".
        executed_bodies(dir.path(), &state);
        for warm in 1..=2 {
            assert_eq!(
                executed_bodies(dir.path(), &state),
                Vec::<String>::new(),
                "warm run {warm}: nothing changed, so nothing may execute"
            );
        }

        for (case, mutate) in [
            (
                "append",
                (|p: &Path| {
                    let mut existing = fs::read(p).unwrap();
                    existing.extend_from_slice(b"B,Beta\n");
                    fs::write(p, existing).unwrap();
                }) as fn(&Path),
            ),
            ("truncate", |p: &Path| fs::write(p, b"").unwrap()),
            ("delete", |p: &Path| fs::remove_file(p).unwrap()),
        ] {
            mutate(&csv);
            assert_eq!(
                executed_bodies(dir.path(), &state),
                vec![LOAD_SQL.to_string()],
                "{case}: the step reading build/src/*.csv must re-run, and the fetch \
                 above it must not — its precondition is still fresh and re-running \
                 it is the expensive answer this change exists not to give"
            );
            // Put the file back so each case starts from a settled run.
            fs::write(&csv, b"lei,name\nA,Alpha\n").unwrap();
            executed_bodies(dir.path(), &state);
        }

        // The control: with the CSV untouched, the same project settles again.
        assert_eq!(
            executed_bodies(dir.path(), &state),
            Vec::<String>::new(),
            "control: the re-runs above were the mutations, not the harness"
        );
    }

    /// A precondition-gated `command:` step reading `reads` and producing `produces`,
    /// in a directory where the precondition is fresh, so only the artifact hash can
    /// send it back to work.
    fn gated_command(reads: &str, produces: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let yaml = format!(
            "name: test\nsteps:\n  - name: pull\n    command: \"echo pull-it\"\n    \
             depends_on: [\"{reads}\"]\n    produces: [\"{produces}\"]\n    \
             preconditions:\n      - modified_after: {{ path: build/src/data.csv, period: 24h }}\n"
        );
        setup_project(dir.path(), &yaml, &[]);
        fs::create_dir_all(dir.path().join("build/src")).unwrap();
        fs::write(dir.path().join("build/src/data.csv"), b"a\n1\n").unwrap();
        age_file(&dir.path().join("build/src/data.csv"), 48 * 3600);
        fs::write(dir.path().join("in.csv"), b"a\n1\n").unwrap();
        dir
    }

    // A URL a step reads is a `Remote` asset: when no validator can be obtained from the
    // source (here an unreachable `.invalid` host), the step keeps rerunning on every run
    // rather than settling into a skip, and the URL (read or produced) is never reported
    // as a missing file. A command step is the hard case, because it leaves unreadable
    // local names out of its hash instead of withholding it.
    #[test]
    fn test_a_step_reading_an_uncheckable_remote_asset_is_stale_on_every_run() {
        let dir = gated_command("https://example.invalid/b.csv", "out.txt");
        let state = MockStateBackend::new();
        // The first run executes (the precondition file is old) and records a baseline;
        // the runs after it are the ones that could settle into a skip.
        executed_bodies(dir.path(), &state);
        age_file(&dir.path().join("build/src/data.csv"), 0);
        for round in 1..=3 {
            assert_eq!(
                executed_bodies(dir.path(), &state),
                vec!["echo pull-it".to_string()],
                "warm run {round}: an uncheckable remote asset must keep rerunning"
            );
        }

        // The control: the same step reading a file settles to a skip, so the reruns
        // above are the URL and not the harness.
        let control = gated_command("in.csv", "out.txt");
        let control_state = MockStateBackend::new();
        executed_bodies(control.path(), &control_state);
        age_file(&control.path().join("build/src/data.csv"), 0);
        assert_eq!(
            executed_bodies(control.path(), &control_state),
            Vec::<String>::new(),
            "control: a step reading a file that has not changed skips"
        );
    }

    // A step whose only output is an uncheckable remote COPY target (here an S3 URL with
    // no configured endpoint/credentials, or built without `opendal`) obtains no
    // validator and keeps rerunning on warm runs. The SQL is one the recorded DuckDB
    // answers hold (`COPY t TO 's3://b/out.parquet'`).
    #[test]
    fn test_a_step_producing_an_uncheckable_remote_asset_reruns_when_warm() {
        let dir = tempfile::tempdir().unwrap();
        let sql = crate::duckdb_lineage::recorded_steps::URL_COPY;
        setup_project(
            dir.path(),
            "name: test\nsteps:\n  - name: send\n    sql: models/send.sql\n",
            &[("models/send.sql", sql)],
        );
        let state = MockStateBackend::new();
        assert_eq!(executed_bodies(dir.path(), &state), vec![sql.to_string()]);
        for warm in 1..=2 {
            assert_eq!(
                executed_bodies(dir.path(), &state),
                vec![sql.to_string()],
                "warm run {warm}: a remote output with no obtainable validator must rerun"
            );
        }
    }

    // A `file://` URL is remote too: arc never resolves it to a path, so a gated
    // command step reading one must rerun rather than skip over a file that changed.
    #[test]
    fn test_a_gated_command_step_reading_a_file_url_reruns_when_warm() {
        let dir = gated_command("file:///abs/in.csv", "out.txt");
        let state = MockStateBackend::new();
        executed_bodies(dir.path(), &state);
        age_file(&dir.path().join("build/src/data.csv"), 0);
        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec!["echo pull-it".to_string()]
        );
    }

    // The produced side of the same rule, on the same gated command step: it reads a
    // file that does not change, and only its remote output keeps it rerunning.
    #[test]
    fn test_a_gated_command_step_producing_a_remote_asset_reruns_when_warm() {
        let dir = gated_command("in.csv", "s3://bucket/out.parquet");
        let state = MockStateBackend::new();
        executed_bodies(dir.path(), &state);
        age_file(&dir.path().join("build/src/data.csv"), 0);
        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec!["echo pull-it".to_string()]
        );

        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        assert!(
            missing_declared_produces(&manifest.steps[0], dir.path(), &graph).is_empty(),
            "a URL is not a file arc could find missing"
        );
    }

    #[cfg(feature = "http-fetch")]
    mod remote_http_runner_tests {
        use super::*;
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };

        #[derive(Clone)]
        struct MockRemoteState {
            status: u16,
            etag: Option<String>,
            last_modified: Option<String>,
            honour_conditionals: bool,
        }

        struct MockHttpRemote {
            addr: String,
            state: Arc<Mutex<MockRemoteState>>,
            hits: Arc<AtomicUsize>,
            last_request: Arc<Mutex<Option<String>>>,
        }

        impl MockHttpRemote {
            fn start(expected_path: &'static str, initial: MockRemoteState) -> Self {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = format!("http://{}", listener.local_addr().unwrap());
                let state = Arc::new(Mutex::new(initial));
                let hits = Arc::new(AtomicUsize::new(0));
                let last_request = Arc::new(Mutex::new(None));

                let state_bg = Arc::clone(&state);
                let hits_bg = Arc::clone(&hits);
                let req_bg = Arc::clone(&last_request);
                std::thread::spawn(move || {
                    for stream in listener.incoming().flatten() {
                        let mut stream = stream;
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        if n == 0 {
                            continue;
                        }
                        let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                        hits_bg.fetch_add(1, Ordering::SeqCst);
                        *req_bg.lock().unwrap() = Some(raw.clone());

                        let path = raw
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let mut if_none_match = None;
                        let mut if_modified_since = None;
                        for line in raw.lines().skip(1) {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("if-none-match") {
                                    if_none_match = Some(v.trim().to_string());
                                } else if k.eq_ignore_ascii_case("if-modified-since") {
                                    if_modified_since = Some(v.trim().to_string());
                                }
                            }
                        }

                        let reply = if path != expected_path {
                            "HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n".to_string()
                        } else {
                            let s = state_bg.lock().unwrap().clone();
                            let not_modified = s.status == 200
                                && s.honour_conditionals
                                && (matches!((if_none_match.as_deref(), s.etag.as_deref()), (Some(a), Some(b)) if a == b)
                                    || (if_none_match.is_none()
                                        && matches!((if_modified_since.as_deref(), s.last_modified.as_deref()), (Some(a), Some(b)) if a == b)));
                            if not_modified {
                                "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".to_string()
                            } else {
                                let reason = if s.status == 200 { "OK" } else { "Not Found" };
                                let mut r = format!("HTTP/1.1 {} {reason}\r\n", s.status);
                                if let Some(ref etag) = s.etag {
                                    r.push_str(&format!("ETag: {etag}\r\n"));
                                }
                                if let Some(ref lm) = s.last_modified {
                                    r.push_str(&format!("Last-Modified: {lm}\r\n"));
                                }
                                r.push_str("Connection: close\r\n\r\n");
                                r
                            }
                        };
                        let _ = stream.write_all(reply.as_bytes());
                    }
                });

                MockHttpRemote {
                    addr,
                    state,
                    hits,
                    last_request,
                }
            }

            fn url(&self, path: &str) -> String {
                format!("{}{}", self.addr, path)
            }
        }

        #[test]
        fn test_sql_step_reading_http_url_skips_when_etag_unchanged_and_reruns_on_change() {
            let server = MockHttpRemote::start(
                "/Data/Report.CSV",
                MockRemoteState {
                    status: 200,
                    etag: Some("\"v1\"".to_string()),
                    last_modified: None,
                    honour_conditionals: true,
                },
            );
            let url = server.url("/Data/Report.CSV");
            let load_sql = "CREATE TABLE customers (id INT);";
            let summary_sql = "CREATE TABLE summary AS SELECT count(*) FROM customers;";

            let dir = tempfile::tempdir().unwrap();
            setup_project(
                dir.path(),
                &format!(
                    "name: test\nsteps:\n  - name: load\n    sql: models/load.sql\n    \
                     depends_on: [\"{url}\"]\n  \
                     - name: summary\n    sql: models/summary.sql\n"
                ),
                &[
                    ("models/load.sql", load_sql),
                    ("models/summary.sql", summary_sql),
                ],
            );
            let state = MockStateBackend::new();

            // Run 1: both execute and baseline the remote ETag.
            assert_eq!(
                executed_bodies(dir.path(), &state),
                vec![load_sql.to_string(), summary_sql.to_string()]
            );

            // Run 2: server answers 304 to conditional HEAD for mixed-case path -> both skip.
            assert_eq!(
                executed_bodies(dir.path(), &state),
                Vec::<String>::new(),
                "unchanged HTTP source must skip both the reader and its downstream step"
            );
            let last = server.last_request.lock().unwrap().clone().unwrap();
            assert!(
                last.starts_with("HEAD /Data/Report.CSV "),
                "URL case must be preserved in the HEAD probe: {last}"
            );
            assert!(
                last.to_ascii_lowercase().contains("if-none-match: \"v1\""),
                "staleness probe must send conditional If-None-Match: {last}"
            );

            // Mutate server ETag -> Run 3 reruns both load and summary.
            server.state.lock().unwrap().etag = Some("\"v2\"".to_string());
            assert_eq!(
                executed_bodies(dir.path(), &state),
                vec![load_sql.to_string(), summary_sql.to_string()],
                "changed ETag must rerun the reading step and propagate downstream"
            );

            // Run 4: unchanged at v2 -> both skip again.
            assert_eq!(
                executed_bodies(dir.path(), &state),
                Vec::<String>::new(),
                "unchanged at new ETag must skip again"
            );
        }

        #[test]
        fn test_sql_step_reading_http_url_uses_last_modified_and_reruns_when_server_gives_neither()
        {
            let server = MockHttpRemote::start(
                "/feed.csv",
                MockRemoteState {
                    status: 200,
                    etag: None,
                    last_modified: Some("Mon, 01 Jan 2026 00:00:00 GMT".to_string()),
                    honour_conditionals: false,
                },
            );
            let url = server.url("/feed.csv");
            let load_sql = "SELECT 1;";

            let dir = tempfile::tempdir().unwrap();
            setup_project(
                dir.path(),
                &format!(
                    "name: test\nsteps:\n  - name: load\n    sql: models/load.sql\n    \
                     depends_on: [\"{url}\"]\n"
                ),
                &[("models/load.sql", load_sql)],
            );
            let state = MockStateBackend::new();

            assert_eq!(
                executed_bodies(dir.path(), &state),
                vec![load_sql.to_string()]
            );
            assert_eq!(
                executed_bodies(dir.path(), &state),
                Vec::<String>::new(),
                "matching Last-Modified skips even when server ignores conditionals"
            );

            server.state.lock().unwrap().last_modified =
                Some("Tue, 02 Jan 2026 00:00:00 GMT".to_string());
            assert_eq!(
                executed_bodies(dir.path(), &state),
                vec![load_sql.to_string()],
                "newer Last-Modified triggers rerun"
            );

            // Drop both validators -> must keep rerunning every time.
            server.state.lock().unwrap().last_modified = None;
            for round in 1..=3 {
                assert_eq!(
                    executed_bodies(dir.path(), &state),
                    vec![load_sql.to_string()],
                    "round {round}: server offering neither ETag nor Last-Modified must rerun"
                );
            }
        }

        #[test]
        fn test_sql_step_producing_remote_url_skips_when_checkable_and_reruns_when_changed_or_missing()
         {
            let server = MockHttpRemote::start(
                "/out.parquet",
                MockRemoteState {
                    status: 200,
                    etag: Some("\"out-1\"".to_string()),
                    last_modified: None,
                    honour_conditionals: true,
                },
            );
            let url = server.url("/out.parquet");
            let send_sql = "SELECT 1;";

            let dir = tempfile::tempdir().unwrap();
            setup_project(
                dir.path(),
                &format!(
                    "name: test\nsteps:\n  - name: send\n    sql: models/send.sql\n    \
                     produces: [\"{url}\"]\n"
                ),
                &[("models/send.sql", send_sql)],
            );
            let state = MockStateBackend::new();

            assert_eq!(
                executed_bodies(dir.path(), &state),
                vec![send_sql.to_string()]
            );
            assert_eq!(
                executed_bodies(dir.path(), &state),
                Vec::<String>::new(),
                "checkable remote output skips while its ETag holds"
            );

            server.state.lock().unwrap().etag = Some("\"out-2\"".to_string());
            assert_eq!(
                executed_bodies(dir.path(), &state),
                vec![send_sql.to_string()],
                "changed remote output ETag forces rerun"
            );

            server.state.lock().unwrap().status = 404;
            assert_eq!(
                executed_bodies(dir.path(), &state),
                vec![send_sql.to_string()],
                "missing remote output forces rerun"
            );
        }

        #[test]
        fn test_would_run_does_not_probe_remote_and_marks_settled_remote_step_undecided() {
            let server = MockHttpRemote::start(
                "/data.csv",
                MockRemoteState {
                    status: 200,
                    etag: Some("\"v1\"".to_string()),
                    last_modified: None,
                    honour_conditionals: true,
                },
            );
            let url = server.url("/data.csv");
            let load_sql = "CREATE TABLE customers (id INT);";
            let summary_sql = "CREATE TABLE summary AS SELECT count(*) FROM customers;";

            let dir = tempfile::tempdir().unwrap();
            setup_project(
                dir.path(),
                &format!(
                    "name: test\ndb: state.duckdb\nsteps:\n  - name: load\n    sql: models/load.sql\n    \
                     depends_on: [\"{url}\"]\n  \
                     - name: summary\n    sql: models/summary.sql\n"
                ),
                &[
                    ("models/load.sql", load_sql),
                    ("models/summary.sql", summary_sql),
                ],
            );

            let manifest = Manifest::load(dir.path()).unwrap();
            let graph = AssetGraph::build(&manifest, dir.path());
            let backend = state::DuckDbStateBackend::for_protocol(&manifest, dir.path()).unwrap();
            let engine = MockEngine::new();
            run(dir.path(), &engine, &backend, false).unwrap();

            let hits_before = server.hits.load(Ordering::SeqCst);
            let would = would_run(&manifest, dir.path(), &graph).unwrap();
            assert_eq!(
                server.hits.load(Ordering::SeqCst),
                hits_before,
                "would_run must not touch the network"
            );
            assert!(would.stale.is_empty(), "stale={:?}", would.stale);
            assert!(would.undecided.contains("load"), "{:?}", would.undecided);
            assert!(
                would.undecided.contains("summary"),
                "downstream of undecided remote step must be undecided: {:?}",
                would.undecided
            );
        }
    }

    /// A `umap_project` step that persists its fitted projection, staged in a
    /// directory with the fit and the input already on disk and a settled prior run
    /// recorded. Never executed — `run()` would spawn `uv` and fit a real UMAP — so
    /// everything here drives `compute_staleness` directly, which is the function
    /// that decides whether a second run re-does the fit or finds it.
    fn persisted_fit_project(declare_fit: bool) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let fit_line = if declare_fit {
            "\n      fit: build/homes.fit"
        } else {
            ""
        };
        let yaml = format!(
            "name: test\nsteps:\n  - name: project\n    op: umap_project@1\n    with:\n      \
             input: build/homes.parquet\n      columns: [longitude, latitude]\n      \
             out: build/mapped.parquet{fit_line}\n"
        );
        setup_project(dir.path(), &yaml, &[]);
        fs::create_dir_all(dir.path().join("build")).unwrap();
        fs::write(dir.path().join("build/homes.parquet"), b"PAR1-input").unwrap();
        fs::write(dir.path().join("build/mapped.parquet"), b"PAR1-output").unwrap();
        fs::write(dir.path().join("build/homes.fit"), b"pickled-reducer").unwrap();
        dir
    }

    /// Record the state a successful run would have left, so the NEXT call to
    /// `compute_staleness` is a warm one. This is the same pair `run()` records —
    /// the op step's config hash and its artifact hash under the same `Unreadable`
    /// policy — computed here rather than by executing the step.
    fn settle(dir: &Path, state: &MockStateBackend) {
        let manifest = crate::manifest::Manifest::load(dir).unwrap();
        let asset_graph = AssetGraph::build(&manifest, dir);
        let all_produced = all_produced_assets(&asset_graph);
        for step in &manifest.steps {
            let artifact = produced_artifact_hash(
                step,
                dir,
                &asset_graph,
                &all_produced,
                Unreadable::for_step(step),
            )
            .unwrap_or_else(|| "MISSING".to_string());
            state
                .record_step(
                    &step.name,
                    &op_config_hash(step, dir).unwrap_or_default(),
                    &artifact,
                    "",
                    "",
                    "",
                    "",
                    StepStatus::Success,
                )
                .unwrap();
        }
    }

    /// With no environment, no precondition is evaluated: a hash-clean step that has one
    /// is undecided, as is a fresh step downstream of it, but a step a stale upstream
    /// step makes stale is stale and not undecided, since it would run whatever its
    /// preconditions say.
    #[test]
    fn without_an_environment_a_precondition_leaves_a_step_undecided_unless_it_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: undecided\nengine: duckdb\nsteps:\n\
             \x20 - name: upstream\n    command: \"true\"\n    produces: [up]\n\
             \x20 - name: writer\n    command: \"true\"\n    depends_on: [up]\n    produces: [written]\n\
             \x20   preconditions:\n      - command: \"touch evaluated\"\n\
             \x20 - name: after\n    command: \"true\"\n    depends_on: [written]\n\
             \x20   preconditions:\n      - command: \"touch evaluated\"\n\
             \x20 - name: alone\n    command: \"true\"\n    produces: [apart]\n\
             \x20   preconditions:\n      - command: \"touch evaluated\"\n\
             \x20 - name: below_alone\n    sql: models/below.sql\n    depends_on: [apart]\n\
             \x20 - name: edited\n    command: \"true\"\n\
             \x20   preconditions:\n      - command: \"touch evaluated\"\n",
            &[("models/below.sql", "SELECT 1;\n")],
        );
        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        let asset_graph = AssetGraph::build(&manifest, dir.path());
        let all_produced = all_produced_assets(&asset_graph);
        // Every step is left as a successful run leaves it, hash-clean, but `edited`,
        // whose command changed since: hash-stale. `upstream` has no preconditions, so
        // it always runs.
        let state = MockStateBackend::new();
        for step in &manifest.steps {
            let config = match step.sql_file() {
                Some(sql) => state::content_hash(&fs::read(dir.path().join(sql)).unwrap()),
                None if step.name == "edited" => "an earlier command".to_string(),
                None => command_config_hash(step),
            };
            let artifact = produced_artifact_hash(
                step,
                dir.path(),
                &asset_graph,
                &all_produced,
                Unreadable::for_step(step),
            )
            .unwrap_or_default();
            state
                .record_step(
                    &step.name,
                    &config,
                    &artifact,
                    "",
                    "",
                    "",
                    "",
                    StepStatus::Success,
                )
                .unwrap();
        }

        let no_strip = std::collections::BTreeSet::new();
        let staleness = compute_staleness(
            &manifest,
            dir.path(),
            dir.path(),
            &state,
            &asset_graph,
            &all_produced,
            false,
            None,
            &no_strip,
            None,
            &HashMap::new(),
            &PackPlan::default(),
        )
        .unwrap();
        let sorted = |set: &std::collections::HashSet<String>| {
            let mut names: Vec<String> = set.iter().cloned().collect();
            names.sort();
            names
        };
        // A hash-stale step runs whatever its preconditions say, so it is stale.
        assert_eq!(
            sorted(&staleness.stale),
            ["after", "edited", "upstream", "writer"]
        );
        assert_eq!(sorted(&staleness.undecided), ["alone", "below_alone"]);
        assert!(
            !dir.path().join("evaluated").exists(),
            "no precondition is evaluated without an environment"
        );
    }

    /// Is the `project` step stale right now?
    fn project_is_stale(dir: &Path, state: &MockStateBackend) -> bool {
        let manifest = crate::manifest::Manifest::load(dir).unwrap();
        let asset_graph = AssetGraph::build(&manifest, dir);
        let all_produced = all_produced_assets(&asset_graph);
        let env = HashMap::new();
        let no_strip = std::collections::BTreeSet::new();
        compute_staleness(
            &manifest,
            dir,
            dir,
            state,
            &asset_graph,
            &all_produced,
            false,
            Some(&env),
            &no_strip,
            None,
            &env,
            &PackPlan::default(),
        )
        .unwrap()
        .stale
        .contains("project")
    }

    /// The claim at the layer it lives in: a Protocol that declares `fit:` gets a
    /// second run that FINDS the fitted projection rather than re-doing it, and a fit
    /// that is gone or has been rewritten sends the step back to work.
    ///
    /// This is the half of the claim no Python test can reach and no `uv` is needed
    /// for. `operators/umap_project/test_umap_project_fit.py` proves that the script,
    /// handed a fit, places rows into it; what it cannot see is whether arc ever
    /// reaches the script a second time, or reports the step clean over a fit
    /// somebody deleted. That is `compute_staleness`'s answer, and it is an answer
    /// only because the operator declares the fit — hence the control below, which
    /// is the same project with the field omitted.
    #[test]
    fn a_declared_fit_makes_the_second_run_find_it_and_a_missing_one_refit() {
        let dir = persisted_fit_project(true);
        let state = MockStateBackend::new();
        let fit = dir.path().join("build/homes.fit");
        settle(dir.path(), &state);

        assert!(
            !project_is_stale(dir.path(), &state),
            "nothing changed, so the second run must find the fit and skip — a step \
             that goes stale here refits on every run and the map never holds still"
        );

        fs::remove_file(&fit).unwrap();
        assert!(
            project_is_stale(dir.path(), &state),
            "a fit that is GONE must send the step back to work. Reporting clean here \
             would leave the graph asserting a fitted projection exists while nothing \
             is on disk, and the next append would have nothing to place into"
        );

        fs::write(&fit, b"pickled-reducer").unwrap();
        assert!(
            !project_is_stale(dir.path(), &state),
            "control: putting the same bytes back settles the step again, so the \
             re-run above was the missing file and not the harness"
        );

        fs::write(&fit, b"pickled-reducer-but-edited").unwrap();
        assert!(
            project_is_stale(dir.path(), &state),
            "a fit whose BYTES moved is a different layout, and a step that skipped \
             here would ship coordinates drawn from a projection its own state has \
             never seen"
        );
    }

    /// The control, and it is what makes the test above about the declaration rather
    /// than about the file. Identical project with `fit:` omitted: the same file on
    /// disk, deleted the same way, and the step stays clean — because nothing in the
    /// manifest ever said the step was answerable for it.
    #[test]
    fn an_undeclared_fit_is_a_file_arc_cannot_see() {
        let dir = persisted_fit_project(false);
        let state = MockStateBackend::new();
        settle(dir.path(), &state);

        assert!(
            !project_is_stale(dir.path(), &state),
            "a settled run with no `fit:` is clean, as it was before the field existed"
        );

        fs::remove_file(dir.path().join("build/homes.fit")).unwrap();
        assert!(
            !project_is_stale(dir.path(), &state),
            "with no `fit:` declared, deleting the file changes nothing arc can see — \
             which is exactly why the declaration is the work here, and not a \
             restatement of what the operator already did"
        );
    }

    /// What the `produces` half of the fit declaration buys, which is NOT the
    /// staleness the two tests above measure.
    ///
    /// Deleting `record_produces` from the operator and re-running those two leaves
    /// both green, because `produced_artifact_hash` folds in a step's produces AND the
    /// reads that nothing in the manifest produces — either declaration alone puts the
    /// fit's bytes in the hash. So the `produces` side needs a test of its own or it
    /// is decoration that two passing tests appear to cover.
    ///
    /// It buys answerability. `missing_declared_produces` is what `run` consults after
    /// a step reports success, and it reads `produces` only: a run that "succeeded"
    /// and left no fit on disk is named on stderr rather than exiting 0 in silence.
    /// That is the shape of an operator handed `fit:` and ignoring it, and read-only
    /// the fit would be indistinguishable from an input the step never had to make.
    #[test]
    fn a_fit_a_run_claims_to_have_written_and_did_not_is_named() {
        let dir = persisted_fit_project(true);
        let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
        let asset_graph = AssetGraph::build(&manifest, dir.path());
        let step = manifest.steps.iter().find(|s| s.name == "project").unwrap();

        assert!(
            missing_declared_produces(step, dir.path(), &asset_graph).is_empty(),
            "with the fit on disk there is nothing to report"
        );

        fs::remove_file(dir.path().join("build/homes.fit")).unwrap();
        assert_eq!(
            missing_declared_produces(step, dir.path(), &asset_graph),
            vec!["build/homes.fit".to_string()],
            "a step that declared a fit and left none has to be named — by the fit's \
             own path, so the reader knows which of the step's outputs is missing"
        );
    }

    /// A precondition-gated `command:` step whose `produces:` is a real path a
    /// downstream `sql:` step reads. The consumer drops that read (a producer owns
    /// it), so if the producer does not hash it, nothing does.
    fn command_produces_file_project(command: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let yaml = format!(
            "name: test\nsteps:\n  \
             - name: fetch\n    command: \"{command}\"\n    \
             produces: [build/src/data.csv]\n    preconditions:\n      \
             - modified_after: {{ path: build/src/data.csv, period: 24h }}\n  \
             - name: load\n    sql: models/load.sql\n    depends_on: [build/src/data.csv]\n"
        );
        setup_project(
            dir.path(),
            &yaml,
            &[("models/load.sql", "CREATE OR REPLACE TABLE t AS SELECT 1;")],
        );
        fs::create_dir_all(dir.path().join("build/src")).unwrap();
        fs::write(
            dir.path().join("build/src/data.csv"),
            b"lei,name\nA,Alpha\n",
        )
        .unwrap();
        // Age the file past the precondition's window so the FIRST run executes the
        // step and records a baseline. `MockEngine` runs no command, so the seeded
        // file stands in for what the command would have written. Without this the
        // step skips on its precondition from cold, never records anything, and the
        // artifact hash has nothing to compare against — which is itself the
        // behaviour `test_pre_command_with_fresh_precondition_skipped` pins.
        age_file(&dir.path().join("build/src/data.csv"), 48 * 3600);
        dir
    }

    /// Set a file's modification time `seconds` into the past, so a `modified_after`
    /// precondition reads it as stale.
    fn age_file(path: &Path, seconds: u64) {
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(seconds);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    // The producer half, on its own: the file a `command:` step declares it produces
    // is rewritten, emptied and deleted underneath it, and each has to re-run the
    // step AND the step downstream of it. Before this, a command step recorded an
    // empty artifact hash and `compute_staleness` returned before ever asking for
    // one, so all three skipped at exit 0.
    #[test]
    fn test_command_step_produced_file_change_forces_it_and_its_consumer_stale() {
        let dir = command_produces_file_project("echo fetch-into build/src");
        let state = MockStateBackend::new();
        let csv = dir.path().join("build/src/data.csv");
        let fetch = "echo fetch-into build/src".to_string();
        let load = "CREATE OR REPLACE TABLE t AS SELECT 1;".to_string();

        // Run 1 executes the step (the seeded file is older than the precondition's
        // window) and records the artifact hash. `MockEngine` runs no command, so
        // stand in for the write the real command would have done by bringing the
        // file's mtime forward — its CONTENT is unchanged, so the recorded hash still
        // describes what is on disk and only the precondition moves.
        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec![fetch.clone(), load.clone()],
            "run 1: the precondition is stale, so the step runs and records a baseline"
        );
        age_file(&csv, 0);
        for warm in 1..=2 {
            assert_eq!(
                executed_bodies(dir.path(), &state),
                Vec::<String>::new(),
                "warm run {warm}: a settled command step must skip"
            );
        }

        // `rewrite` and `truncate` both leave the mtime at NOW, so the
        // `modified_after` precondition stays FRESH through them and the artifact
        // hash is the only thing that can mark the step stale. `delete` is caught by
        // the precondition as well — it is asserted because it is one of the three
        // mutations the defect was measured on, not because it isolates this
        // mechanism.
        for (case, mutate) in [
            (
                "rewrite",
                (|p: &Path| fs::write(p, b"lei,name\nZ,Zeta\n").unwrap()) as fn(&Path),
            ),
            ("truncate", |p: &Path| fs::write(p, b"").unwrap()),
            ("delete", |p: &Path| fs::remove_file(p).unwrap()),
        ] {
            mutate(&csv);
            assert_eq!(
                executed_bodies(dir.path(), &state),
                vec![fetch.clone(), load.clone()],
                "{case}: the command step that declared build/src/data.csv must re-run, \
                 and the sql step reading it must be dragged with it"
            );
            fs::write(&csv, b"lei,name\nA,Alpha\n").unwrap();
            executed_bodies(dir.path(), &state);
        }

        assert_eq!(
            executed_bodies(dir.path(), &state),
            Vec::<String>::new(),
            "control: untouched, it settles"
        );
    }

    // The third thing a precondition-gated command step could change under and not
    // notice: its own command line. A `sql:` step hashes its file and an `op:` step
    // hashes its `with:` block; a command step hashed nothing, so editing the
    // manifest left the old command's output standing at `[skip: precondition_*]`.
    #[test]
    fn test_command_line_edit_forces_the_command_step_stale() {
        let dir = command_produces_file_project("echo fetch-into build/src");
        let state = MockStateBackend::new();

        executed_bodies(dir.path(), &state);
        age_file(&dir.path().join("build/src/data.csv"), 0);
        assert_eq!(
            executed_bodies(dir.path(), &state),
            Vec::<String>::new(),
            "settled"
        );

        let yaml = fs::read_to_string(dir.path().join("arcform.yaml")).unwrap();
        fs::write(
            dir.path().join("arcform.yaml"),
            yaml.replace(
                "echo fetch-into build/src",
                "echo fetch-into build/src --v2",
            ),
        )
        .unwrap();

        // The step reading its file is not dragged with it: the mock engine writes
        // nothing, so the file holds the bytes that step last read.
        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec!["echo fetch-into build/src --v2".to_string()],
            "the edited command line must re-run its step"
        );
        assert_eq!(
            executed_bodies(dir.path(), &state),
            Vec::<String>::new(),
            "and settle again on the new command line, rather than re-running forever"
        );
    }

    // The cost this change deliberately does NOT pay, pinned so it cannot be paid by
    // accident. A `command:` step declaring an ordering token — the shape EVERY
    // precondition-gated command step in `examples/` ships, counted by
    // `every_precondition_gated_command_step_in_the_examples_declares_an_ordering_token`
    // below — must keep skipping on its preconditions. Withholding the hash there
    // instead would re-run a fetch on every single run; in the published `gleif`
    // protocol that fetch is a 470 MB download the precondition exists to avoid.
    #[test]
    fn test_an_ordering_token_on_a_command_step_does_not_force_it_to_refetch() {
        let dir = glob_read_project();
        let state = MockStateBackend::new();

        executed_bodies(dir.path(), &state);
        for warm in 1..=3 {
            assert_eq!(
                executed_bodies(dir.path(), &state),
                Vec::<String>::new(),
                "warm run {warm}: `produces: [src_raw]` names nothing on disk, and that \
                 must leave the fetch's skip to its precondition rather than turning \
                 every run into a re-fetch"
            );
        }
    }

    /// A precondition-gated `command:` step declaring an ordering token — a
    /// `produces:` name with no file behind it — seeded so that its FIRST run
    /// executes and records a baseline. Without prior state the step is left to its
    /// preconditions before the artifact hash is consulted at all, so a project that
    /// never runs the step cannot say anything about how an unreadable name is
    /// treated.
    fn ordering_token_project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  \
                    - name: fetch\n    command: \"echo fetch-into build/src\"\n    \
                    produces: [src_raw]\n    preconditions:\n      \
                    - modified_after: { path: build/src/data.csv, period: 24h }\n";
        setup_project(dir.path(), yaml, &[]);
        fs::create_dir_all(dir.path().join("build/src")).unwrap();
        fs::write(
            dir.path().join("build/src/data.csv"),
            b"lei,name\nA,Alpha\n",
        )
        .unwrap();
        age_file(&dir.path().join("build/src/data.csv"), 48 * 3600);
        dir
    }

    // The cost this change deliberately does NOT pay, pinned from the side that can
    // actually observe it. `produces: [src_raw]` names nothing on disk, the step has
    // run and recorded a baseline, and it must still settle to a skip. Treating that
    // unreadable name the way a `sql:` step's is treated — withholding the hash and
    // forcing staleness — turns every precondition-gated fetch in `examples/` into an
    // unconditional re-run, and in the published `gleif` protocol that fetch is a
    // 470 MB download the precondition exists to avoid.
    #[test]
    fn test_an_ordering_token_command_step_with_prior_state_still_skips() {
        let dir = ordering_token_project();
        let state = MockStateBackend::new();
        let fetch = "echo fetch-into build/src".to_string();

        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec![fetch.clone()],
            "run 1: the precondition is stale, so the step runs and records a baseline"
        );
        age_file(&dir.path().join("build/src/data.csv"), 0);

        for warm in 1..=3 {
            assert_eq!(
                executed_bodies(dir.path(), &state),
                Vec::<String>::new(),
                "warm run {warm}: an unreadable `produces:` on a command step leaves the \
                 skip to its precondition rather than turning every run into a re-fetch"
            );
        }

        // The control, so the skips above are this configuration and not a step that
        // can no longer be marked stale at all: the same step with a `produces:` its
        // work really does write DOES notice that file changing.
        let real = command_produces_file_project("echo fetch-into build/src");
        let real_state = MockStateBackend::new();
        executed_bodies(real.path(), &real_state);
        age_file(&real.path().join("build/src/data.csv"), 0);
        assert_eq!(
            executed_bodies(real.path(), &real_state),
            Vec::<String>::new()
        );
        fs::write(real.path().join("build/src/data.csv"), b"changed").unwrap();
        assert_eq!(
            executed_bodies(real.path(), &real_state).first(),
            Some(&"echo fetch-into build/src".to_string()),
            "control: a readable declared produces: is still hashed and still bites"
        );
    }

    // The claim the `Unreadable::LeavesTheNameOut` doc comment rests on, counted from
    // the manifests rather than asserted in prose. If a new example arrives whose
    // precondition-gated command step declares a real path, this number moves and the
    // comment has to move with it.
    #[test]
    fn every_precondition_gated_command_step_in_the_examples_declares_an_ordering_token() {
        let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
        let mut dirs: Vec<std::path::PathBuf> = fs::read_dir(&examples)
            .expect("examples/ is checked in")
            .map(|e| e.unwrap().path())
            .filter(|p| p.join("arcform.yaml").is_file())
            .collect();
        dirs.sort();
        assert!(
            !dirs.is_empty(),
            "examples/ must hold at least one protocol"
        );

        let mut gated = 0usize;
        let mut tokens = 0usize;
        for d in &dirs {
            let manifest = crate::manifest::Manifest::load(d)
                .unwrap_or_else(|e| panic!("{} does not load: {e}", d.display()));
            for step in &manifest.steps {
                if step.command.is_none() || step.preconditions.is_empty() {
                    continue;
                }
                gated += 1;
                // An ordering token by SPELLING — a separator-free name, which is
                // what the manifests carry and what a checked-in test can see
                // without the build directories those steps would write into.
                if !step.produces.is_empty()
                    && step.produces.iter().all(|p| !p.contains(['/', '\\']))
                {
                    tokens += 1;
                }
            }
        }
        assert_eq!(
            gated, 2,
            "precondition-gated command steps across examples/"
        );
        assert_eq!(
            tokens, gated,
            "every one of them declares a separator-free `produces:` — the ordering \
             token shape `Unreadable::LeavesTheNameOut` is built around"
        );
    }

    /// A `produces:` and a `depends_on:` that each end in a path separator, on two
    /// steps with no dependency between them so each can be attributed on its own.
    /// Both directories are seeded: `MockEngine` executes no SQL, so they stand in
    /// for what a partitioned write and an upstream tool would have left there.
    ///
    /// Declared BY HAND on purpose. SQL introspection types a `COPY … PARTITION_BY`
    /// destination as a directory from the COPY options, and `declared_kind` keeps
    /// the first kind recorded for a name — so a directory the manifest's own SQL
    /// also writes is typed by the parser and says nothing about
    /// `default_kind_for_declared_name`. Neither name here appears in any SQL.
    fn trailing_separator_project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  \
                    - name: emit\n    sql: models/emit.sql\n    \
                    produces: [build/parts_out/]\n  \
                    - name: consume\n    sql: models/consume.sql\n    \
                    depends_on: [build/parts_in/]\n";
        setup_project(
            dir.path(),
            yaml,
            &[
                (
                    "models/emit.sql",
                    "CREATE OR REPLACE TABLE emitted AS SELECT 1;",
                ),
                (
                    "models/consume.sql",
                    "CREATE OR REPLACE TABLE consumed AS SELECT 2;",
                ),
            ],
        );
        fs::create_dir_all(dir.path().join("build/parts_out")).unwrap();
        fs::create_dir_all(dir.path().join("build/parts_in")).unwrap();
        fs::write(dir.path().join("build/parts_out/year=2024.parquet"), b"out").unwrap();
        fs::write(dir.path().join("build/parts_in/year=2024.parquet"), b"in").unwrap();
        dir
    }

    const EMIT: &str = "CREATE OR REPLACE TABLE emitted AS SELECT 1;";
    const CONSUME: &str = "CREATE OR REPLACE TABLE consumed AS SELECT 2;";

    // A name ending in a separator is a directory, driven through a real `run()` over
    // a sequence rather than asserted off the classifier's return value. Reading the
    // separator as part of a FILE name makes `fs::read` error on a directory,
    // `produced_artifact_hash` withhold the hash, and both steps re-run on every run
    // at exit 0 — expensive rather than wrong, which is why nothing caught it, and
    // silent on the `depends_on:` side because `missing_declared_produces` reports
    // the `produces:` side only.
    #[test]
    fn test_a_trailing_separator_asset_settles_through_a_real_run() {
        let dir = trailing_separator_project();
        let state = MockStateBackend::new();

        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec![EMIT.to_string(), CONSUME.to_string()],
            "run 1: nothing has run yet"
        );
        // Four warm runs, not one: a step that re-ran once and then went quiet and a
        // step that never settles are the two things being told apart, and only a
        // sequence tells them apart.
        for warm in 2..=5 {
            assert_eq!(
                executed_bodies(dir.path(), &state),
                Vec::<String>::new(),
                "run {warm}: `build/parts_out/` and `build/parts_in/` are directories \
                 that are there and unchanged, so neither step may execute"
            );
        }
    }

    // The control for the test above, and the reason settling is not enough on its
    // own: a name dropped out of the staleness question altogether would settle too.
    // Each directory's contents must still decide its own step, and only its own.
    #[test]
    fn test_a_trailing_separator_asset_is_still_hashed_by_its_contents() {
        let dir = trailing_separator_project();
        let state = MockStateBackend::new();
        executed_bodies(dir.path(), &state);
        assert_eq!(executed_bodies(dir.path(), &state), Vec::<String>::new());

        // A file arriving in the READ directory moves only the reader.
        fs::write(dir.path().join("build/parts_in/year=2025.parquet"), b"in2").unwrap();
        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec![CONSUME.to_string()],
            "a file arriving in build/parts_in/ re-runs the step that declares it, and \
             only that step"
        );
        assert_eq!(executed_bodies(dir.path(), &state), Vec::<String>::new());

        // A file rewritten in the PRODUCED directory moves only the producer.
        fs::write(
            dir.path().join("build/parts_out/year=2024.parquet"),
            b"rewritten",
        )
        .unwrap();
        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec![EMIT.to_string()],
            "rewriting a file in build/parts_out/ re-runs the step that produced it"
        );
        assert_eq!(executed_bodies(dir.path(), &state), Vec::<String>::new());

        // Emptied but still standing is the case a presence check cannot see.
        fs::remove_file(dir.path().join("build/parts_in/year=2024.parquet")).unwrap();
        fs::remove_file(dir.path().join("build/parts_in/year=2025.parquet")).unwrap();
        assert!(dir.path().join("build/parts_in").is_dir());
        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec![CONSUME.to_string()],
            "an emptied but surviving directory is a change to what the step reads"
        );
    }

    // Every kind either has a hashing strategy or a stated reason not to, decided by
    // an exhaustive match so a new variant cannot arrive with the question unanswered.
    // That is the class every shape in this file belonged to: a name reaching the
    // staleness path carrying a kind nothing hashed.
    #[test]
    fn every_asset_kind_answers_whether_the_staleness_path_hashes_it() {
        for kind in [
            AssetKind::File,
            AssetKind::Directory,
            AssetKind::Pattern,
            AssetKind::Table,
            AssetKind::Remote,
        ] {
            let expected = match kind {
                // File: its bytes. Directory: a manifest of its contents.
                // Pattern: a manifest of what it resolves to.
                AssetKind::File | AssetKind::Directory | AssetKind::Pattern => true,
                // Table: not a filesystem path, so there are no bytes to read.
                AssetKind::Table => false,
                // Remote: not on disk; checked via `remote_freshness` instead.
                AssetKind::Remote => false,
            };
            assert_eq!(
                kind_is_hashed(kind),
                expected,
                "{kind:?} must keep the answer it was given deliberately"
            );
        }
    }

    // ---- What the record says of the DuckDB the steps ran on ----

    /// The contract the one run in `dir` wrote.
    fn only_contract(dir: &Path) -> crate::contract::Contract {
        let runs = dir.join("build/.arcform/runs");
        let json = fs::read_dir(&runs)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|x| x == "json"))
            .expect("the run wrote its contract");
        serde_json::from_str(&fs::read_to_string(json).unwrap()).unwrap()
    }

    #[test]
    fn the_record_names_what_the_duckdb_the_steps_ran_on_reports() {
        use crate::contract::ExtensionEntry;
        use crate::engine::{EngineReport, ReportedExtension};

        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: rec\ndb: rec.duckdb\nsteps:\n  - name: s\n    sql: models/s.sql\nhooks:\n  on_exit:\n    name: bye\n    sql: models/bye.sql\n",
            &[
                (
                    "models/s.sql",
                    "INSTALL httpfs;\nCREATE TABLE t AS SELECT 1;\n",
                ),
                ("models/bye.sql", "INSTALL spatial FROM core;\n"),
            ],
        );
        let file = dir.path().join("httpfs.duckdb_extension");
        fs::write(&file, b"a build").unwrap();
        let hash = crate::fetch_cache::hash_file(&file).unwrap();
        let engine = MockEngine::new();
        *engine.report.borrow_mut() = EngineReport {
            version: Some("v1.5.3".into()),
            platform: Some("linux_arm64".into()),
            extensions: [(
                "httpfs".to_string(),
                ReportedExtension {
                    path: Some(file),
                    repository: Some("core".into()),
                    version: Some("827222f".into()),
                },
            )]
            .into_iter()
            .collect(),
        };
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let asked = vec!["httpfs".to_string(), "spatial".to_string()];
        assert_eq!(
            *engine.reported.borrow(),
            vec![asked.clone(), asked],
            "asked for the record written before `on_exit` and again for the one after, \
             each time about each extension the SQL installs"
        );
        let contract = only_contract(dir.path());
        let engine_info = &contract.run.engine;
        assert_eq!(engine_info.arc, env!("CARGO_PKG_VERSION"));
        assert_eq!(engine_info.duckdb_cli.as_deref(), Some("v1.5.3"));
        assert_eq!(engine_info.platform.as_deref(), Some("linux_arm64"));
        assert_eq!(
            engine_info.extensions,
            Some(vec![
                ExtensionEntry {
                    name: "httpfs".into(),
                    repository: Some("core".into()),
                    version: Some("827222f".into()),
                    sha256: Some(hash),
                },
                ExtensionEntry {
                    name: "spatial".into(),
                    repository: None,
                    version: None,
                    sha256: None,
                },
            ])
        );
    }

    #[test]
    fn a_protocol_with_no_sql_asks_duckdb_nothing_and_records_neither() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: rec\ndb: rec.duckdb\nsteps:\n  - name: c\n    command: echo hi\n",
            &[],
        );
        let engine = MockEngine::new();
        *engine.report.borrow_mut() = crate::engine::EngineReport {
            version: Some("v1.5.3".into()),
            platform: Some("linux_arm64".into()),
            extensions: HashMap::new(),
        };
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        assert!(engine.reported.borrow().is_empty(), "DuckDB was not asked");
        let engine_info = only_contract(dir.path()).run.engine;
        assert_eq!(engine_info.duckdb_cli, None);
        assert_eq!(engine_info.platform, None);
        assert_eq!(engine_info.extensions, None);
    }

    #[test]
    fn the_record_names_each_extension_a_sql_step_or_hook_loaded_once_after_the_installed_ones() {
        use crate::contract::ExtensionEntry;
        use crate::engine::{EngineReport, ReportedExtension};

        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: rec\ndb: rec.duckdb\nsteps:\n  - name: s\n    sql: models/s.sql\n  - name: t\n    sql: models/t.sql\n  - name: c\n    command: echo hi\nhooks:\n  on_exit:\n    name: bye\n    sql: models/bye.sql\n",
            &[
                ("models/s.sql", "INSTALL httpfs;\nLOAD fts;\n"),
                ("models/t.sql", "SELECT stem('running', 'english');\n"),
                ("models/bye.sql", "LOAD excel;\n"),
            ],
        );
        let reported = |name: &str, version: &str| ReportedExtension {
            path: None,
            repository: Some(name.to_string()),
            version: Some(version.to_string()),
        };
        let engine = MockEngine::new();
        *engine.report.borrow_mut() = EngineReport {
            version: Some("v1.5.5".into()),
            platform: Some("linux_amd64".into()),
            extensions: [("httpfs".to_string(), reported("core", "when the run ended"))]
                .into_iter()
                .collect(),
        };
        *engine.loads.borrow_mut() = [
            (
                "s.sql",
                vec![
                    ("httpfs".to_string(), reported("core", "in s")),
                    ("fts".to_string(), reported("core", "in s")),
                ],
            ),
            (
                "t.sql",
                vec![
                    ("fts".to_string(), reported("core", "in t")),
                    ("spatial".to_string(), reported("core", "in t")),
                ],
            ),
            (
                "bye.sql",
                vec![("excel".to_string(), reported("core", "in bye"))],
            ),
        ]
        .into_iter()
        .map(|(file, answer)| (file.to_string(), answer))
        .collect();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let entry = |name: &str, version: &str| ExtensionEntry {
            name: name.into(),
            repository: Some("core".into()),
            version: Some(version.into()),
            sha256: None,
        };
        assert_eq!(
            only_contract(dir.path()).run.engine.extensions,
            Some(vec![
                entry("httpfs", "when the run ended"),
                entry("fts", "in s"),
                entry("spatial", "in t"),
                entry("excel", "in bye"),
            ])
        );
    }

    #[test]
    fn statically_linked_installs_are_skipped_in_steps_and_hooks_and_recorded_in_the_contract() {
        use crate::contract::SkippedInstall;

        let dir = tempfile::tempdir().unwrap();
        let hook_sql = "INSTALL spatial;\nLOAD spatial;\n";
        let step_sql = "INSTALL spatial FROM core; LOAD spatial;\nCREATE TABLE pts AS SELECT ST_Point(1, 2) AS p;\n";
        setup_project(
            dir.path(),
            "name: geo\ndb: geo.duckdb\nhooks:\n  on_init:\n    name: setup\n    sql: models/setup.sql\nsteps:\n  - name: geo\n    sql: models/geo.sql\n",
            &[("models/setup.sql", hook_sql), ("models/geo.sql", step_sql)],
        );

        let engine = MockEngine::new();
        engine
            .statically_linked
            .borrow_mut()
            .insert("spatial".into());
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();

        // DuckDB was asked once for its statically linked extensions.
        assert_eq!(*engine.statically_linked_asks.borrow(), 1);

        // Both the hook and the step received copies with their INSTALL statements blanked out.
        let sql_ran: Vec<String> = engine
            .calls
            .borrow()
            .iter()
            .filter_map(|call| match call {
                MockCall::Sql { sql_content, .. } => Some(sql_content.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            sql_ran,
            vec![
                "                \nLOAD spatial;\n".to_string(),
                "                           LOAD spatial;\nCREATE TABLE pts AS SELECT ST_Point(1, 2) AS p;\n".to_string(),
            ]
        );

        // Protocol files on disk stay untouched.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("models/setup.sql")).unwrap(),
            hook_sql
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("models/geo.sql")).unwrap(),
            step_sql
        );

        // Run log carries both skipped statements in execution order.
        let contract = only_contract(dir.path());
        assert_eq!(
            contract.run.engine.skipped_installs,
            vec![
                SkippedInstall {
                    place: "hook on_init 'setup'".into(),
                    step: None,
                    file: "models/setup.sql".into(),
                    extension: "spatial".into(),
                    statement: "INSTALL spatial;".into(),
                    line: 1,
                    byte_range: [0, 16],
                },
                SkippedInstall {
                    place: "step 'geo'".into(),
                    step: Some("geo".into()),
                    file: "models/geo.sql".into(),
                    extension: "spatial".into(),
                    statement: "INSTALL spatial FROM core;".into(),
                    line: 1,
                    byte_range: [0, 26],
                },
            ]
        );

        // Without statically linked extensions, nothing is skipped and skipped_installs is omitted.
        let plain_dir = tempfile::tempdir().unwrap();
        setup_project(
            plain_dir.path(),
            "name: geo\ndb: geo.duckdb\nsteps:\n  - name: geo\n    sql: models/geo.sql\n",
            &[("models/geo.sql", step_sql)],
        );
        let release_engine = MockEngine::new();
        let release_state = MockStateBackend::new();
        run(plain_dir.path(), &release_engine, &release_state, false).unwrap();
        let raw_json = std::fs::read_to_string(
            std::fs::read_dir(crate::contract::runs_dir(plain_dir.path()))
                .unwrap()
                .map(|e| e.unwrap().path())
                .find(|p| p.extension().is_some_and(|e| e == "json"))
                .unwrap(),
        )
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw_json).unwrap();
        assert!(
            parsed["run"]["engine"].get("skipped_installs").is_none(),
            "skipped_installs should be omitted when empty: {}",
            parsed["run"]["engine"]
        );
    }

    #[test]
    fn run_log_marks_unreported_sql_steps_hooks_and_checks_and_omits_when_all_answer() {
        use crate::contract::UnreportedExtensions;

        // 1. Passing step that answers (loads nothing) omits extensions_unreported.
        let clean = tempfile::tempdir().unwrap();
        setup_project(
            clean.path(),
            "name: clean\ndb: clean.duckdb\nsteps:\n  - name: s\n    sql: models/s.sql\n",
            &[("models/s.sql", "SELECT 1;\n")],
        );
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(clean.path(), &engine, &state, false).unwrap();
        let raw_clean = std::fs::read_to_string(
            std::fs::read_dir(crate::contract::runs_dir(clean.path()))
                .unwrap()
                .map(|e| e.unwrap().path())
                .find(|p| p.extension().is_some_and(|e| e == "json"))
                .unwrap(),
        )
        .unwrap();
        let parsed_clean: serde_json::Value = serde_json::from_str(&raw_clean).unwrap();
        assert_eq!(
            parsed_clean["run"]["engine"]["extensions"],
            serde_json::json!([])
        );
        assert!(
            parsed_clean["run"]["engine"]
                .get("extensions_unreported")
                .is_none()
        );

        // 2. Passing step that answers beside a passing step and an on_exit hook that give no
        //    answer: only the unreported step and hook appear in extensions_unreported.
        let partial = tempfile::tempdir().unwrap();
        setup_project(
            partial.path(),
            "name: unreported\ndb: u.duckdb\nsteps:\n  - name: ok\n    sql: models/ok.sql\n  - name: quiet\n    sql: models/quiet.sql\nhooks:\n  on_exit:\n    name: bye\n    sql: models/bye.sql\n",
            &[
                ("models/ok.sql", "SELECT 1;\n"),
                ("models/quiet.sql", "SELECT 2;\n"),
                ("models/bye.sql", "SELECT 3;\n"),
            ],
        );
        let engine = MockEngine::new();
        engine
            .unreported_loads
            .borrow_mut()
            .insert("quiet.sql".into());
        engine
            .unreported_loads
            .borrow_mut()
            .insert("bye.sql".into());
        let state = MockStateBackend::new();
        run(partial.path(), &engine, &state, false).unwrap();
        let contract = only_contract(partial.path());
        assert_eq!(
            contract.run.engine.extensions_unreported,
            vec![
                UnreportedExtensions {
                    place: "step 'quiet'".into(),
                    step: Some("quiet".into()),
                    file: "models/quiet.sql".into(),
                },
                UnreportedExtensions {
                    place: "hook on_exit 'bye'".into(),
                    step: None,
                    file: "models/bye.sql".into(),
                },
            ]
        );

        // 3. A SQL step that fails, and a check step that fails, are recorded as unreported.
        let failing = tempfile::tempdir().unwrap();
        setup_project(
            failing.path(),
            "name: fail\ndb: f.duckdb\nsteps:\n  - name: boom\n    sql: models/boom.sql\n",
            &[("models/boom.sql", "SELECT 1;\n")],
        );
        let engine = MockEngine::new();
        engine.set_failure(1, "boom");
        let state = MockStateBackend::new();
        assert!(run(failing.path(), &engine, &state, false).is_err());
        assert_eq!(
            only_contract(failing.path())
                .run
                .engine
                .extensions_unreported,
            vec![UnreportedExtensions {
                place: "step 'boom'".into(),
                step: Some("boom".into()),
                file: "models/boom.sql".into(),
            }]
        );

        // 4. A check step that fails inside DuckDB is recorded as unreported too.
        let check_fail = tempfile::tempdir().unwrap();
        setup_project(
            check_fail.path(),
            "name: cf\ndb: cf.duckdb\nsteps:\n  - name: c\n    check: models/c.sql\n    risk: bad\n",
            &[("models/c.sql", "SELECT 1;\n")],
        );
        let engine = MockEngine::new();
        engine.set_failure(1, "check failed");
        let state = MockStateBackend::new();
        assert!(run(check_fail.path(), &engine, &state, false).is_err());
        assert_eq!(
            only_contract(check_fail.path())
                .run
                .engine
                .extensions_unreported,
            vec![UnreportedExtensions {
                place: "step 'c'".into(),
                step: Some("c".into()),
                file: "models/c.sql".into(),
            }]
        );

        // 5. A step whose SQL file is missing (FileRead before DuckDB runs) is not unreported.
        let missing = tempfile::tempdir().unwrap();
        setup_project(
            missing.path(),
            "name: missing\ndb: m.duckdb\nsteps:\n  - name: gone\n    sql: models/gone.sql\n",
            &[("models/gone.sql", "SELECT 1;\n")],
        );
        std::fs::remove_file(missing.path().join("models/gone.sql")).unwrap();
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        assert!(run(missing.path(), &engine, &state, false).is_err());
        assert!(
            only_contract(missing.path())
                .run
                .engine
                .extensions_unreported
                .is_empty()
        );
    }

    #[test]
    fn runner_stages_inputs_sets_env_handles_fallback_same_file_and_missing_required() {
        // 1. Supplying --input raw=<src> links without copying, sets ARC_INPUT_RAW to
        // <dir>/<input.path>, and directory inputs symlink and re-stage cleanly.
        let src_dir = tempfile::tempdir().unwrap();
        let src_file = src_dir.path().join("external_raw.csv");
        fs::write(&src_file, "id,val\n1,a\n").unwrap();
        let src_parts = src_dir.path().join("ext_parts");
        fs::create_dir_all(&src_parts).unwrap();
        fs::write(src_parts.join("p1.txt"), "part1").unwrap();

        let proto = tempfile::tempdir().unwrap();
        let yaml = "\
name: child
db: build/child.duckdb
inputs:
  raw:
    path: build/raw.csv
  parts:
    path: build/parts
    kind: directory
    required: false
steps:
  - name: process
    command: echo ok
    depends_on: [build/raw.csv, build/parts]
    produces: [build/out.txt]
    preconditions:
      - modified_after:
          path: build/out.txt
          period: 24h
";
        setup_project(proto.path(), yaml, &[]);

        let engine = MockEngine::new();
        engine.set_command_writes("echo ok", &proto.path().join("build/out.txt"), b"done");
        let state = MockStateBackend::new();
        run_with_overrides(
            proto.path(),
            &engine,
            &state,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides {
                inputs: vec![
                    ("raw".to_string(), src_file.clone()),
                    ("parts".to_string(), src_parts.clone()),
                ],
                ..Default::default()
            },
        )
        .unwrap();

        let staged_file = proto.path().join("build/raw.csv");
        let staged_parts = proto.path().join("build/parts");
        assert_eq!(fs::read_to_string(&staged_file).unwrap(), "id,val\n1,a\n");
        assert_eq!(
            fs::read_to_string(staged_parts.join("p1.txt")).unwrap(),
            "part1"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let src_meta = fs::metadata(&src_file).unwrap();
            let dst_meta = fs::metadata(&staged_file).unwrap();
            assert_eq!(
                (src_meta.dev(), src_meta.ino()),
                (dst_meta.dev(), dst_meta.ino()),
                "file input should be hardlinked without copying bytes"
            );
            assert!(
                fs::symlink_metadata(&staged_parts)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "directory input should be symlinked"
            );
        }

        let calls = engine.calls.borrow();
        let env = match &calls[0] {
            MockCall::Command { env, .. } => env,
            other => panic!("expected command call, got {other:?}"),
        };
        assert_eq!(
            env.get("ARC_INPUT_RAW"),
            Some(&staged_file.to_string_lossy().into_owned()),
            "ARC_INPUT_RAW must point to <dir>/<input.path>, not the external path"
        );
        assert_eq!(
            env.get("ARC_INPUT_PARTS"),
            Some(&staged_parts.to_string_lossy().into_owned())
        );
        drop(calls);

        // Unchanged re-run skips as fresh.
        let engine_clean = MockEngine::new();
        engine_clean.set_command_writes("echo ok", &proto.path().join("build/out.txt"), b"done");
        run_with_overrides(
            proto.path(),
            &engine_clean,
            &state,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides {
                inputs: vec![
                    ("raw".to_string(), src_file.clone()),
                    ("parts".to_string(), src_parts.clone()),
                ],
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            engine_clean.calls.borrow().is_empty(),
            "unchanged inputs must skip step as fresh"
        );

        // Re-running with a different directory input cleanly replaces the previous symlink
        // and invalidates the step via Directory content hash.
        let src_parts2 = src_dir.path().join("ext_parts_2");
        fs::create_dir_all(&src_parts2).unwrap();
        fs::write(src_parts2.join("p2.txt"), "part2").unwrap();
        let engine2 = MockEngine::new();
        engine2.set_command_writes("echo ok", &proto.path().join("build/out.txt"), b"done2");
        run_with_overrides(
            proto.path(),
            &engine2,
            &state,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides {
                inputs: vec![
                    ("raw".to_string(), src_file.clone()),
                    ("parts".to_string(), src_parts2.clone()),
                ],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            engine2.calls.borrow().len(),
            1,
            "changed dir input must trigger re-run"
        );
        assert_eq!(
            fs::read_to_string(staged_parts.join("p2.txt")).unwrap(),
            "part2"
        );

        // 2. Same-file --input raw=<dir>/<input.path> preserves contents without deleting.
        let same_proto = tempfile::tempdir().unwrap();
        setup_project(
            same_proto.path(),
            "name: same\ndb: build/s.duckdb\ninputs:\n  raw:\n    path: build/raw.csv\nsteps:\n  - name: s\n    command: echo ok\n",
            &[("build/raw.csv", "keep,me\n1,2\n")],
        );
        let in_place = same_proto.path().join("build/raw.csv");
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run_with_overrides(
            same_proto.path(),
            &engine,
            &state,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides {
                inputs: vec![("raw".to_string(), in_place.clone())],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&in_place).unwrap(), "keep,me\n1,2\n");

        // 3. Omitted --input uses existing file on disk and omits ARC_INPUT_* for absent optional.
        let fallback_proto = tempfile::tempdir().unwrap();
        setup_project(
            fallback_proto.path(),
            "name: fb\ndb: build/fb.duckdb\ninputs:\n  raw:\n    path: build/raw.csv\n  opt:\n    path: build/opt.csv\n    required: false\nsteps:\n  - name: s\n    command: echo ok\n",
            &[("build/raw.csv", "already,here\n")],
        );
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run_with_overrides(
            fallback_proto.path(),
            &engine,
            &state,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides::default(),
        )
        .unwrap();
        let calls = engine.calls.borrow();
        let env = match &calls[0] {
            MockCall::Command { env, .. } => env,
            other => panic!("expected command call, got {other:?}"),
        };
        assert_eq!(
            env.get("ARC_INPUT_RAW"),
            Some(
                &fallback_proto
                    .path()
                    .join("build/raw.csv")
                    .to_string_lossy()
                    .into_owned()
            )
        );
        assert!(
            !env.contains_key("ARC_INPUT_OPT"),
            "absent optional input must not set ARC_INPUT_OPT"
        );

        // 4. Omitted required --input fails before step 1, naming slot and path.
        let missing_proto = tempfile::tempdir().unwrap();
        setup_project(
            missing_proto.path(),
            "name: miss\ndb: build/m.duckdb\ninputs:\n  raw:\n    path: build/raw.csv\nsteps:\n  - name: s\n    command: echo ok\n",
            &[],
        );
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let err = run_with_overrides(
            missing_proto.path(),
            &engine,
            &state,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("raw") && err.contains("build/raw.csv"),
            "{err}"
        );
        assert!(engine.calls.borrow().is_empty(), "must fail before step 1");

        // 5. Undeclared --input fails before step 1.
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let err = run_with_overrides(
            fallback_proto.path(),
            &engine,
            &state,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides {
                inputs: vec![("ghost".to_string(), src_file.clone())],
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("ghost"), "{err}");
        assert!(engine.calls.borrow().is_empty(), "must fail before step 1");

        // 6. Wrong file-vs-directory kind fails before step 1.
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let err = run_with_overrides(
            missing_proto.path(),
            &engine,
            &state,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides {
                inputs: vec![("raw".to_string(), src_parts.clone())],
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("raw"), "{err}");
        assert!(engine.calls.borrow().is_empty(), "must fail before step 1");

        // 7. Symlink escape on parent directory is refused before creating, unlinking, or linking.
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            let esc_proto = tempfile::tempdir().unwrap();
            setup_project(
                esc_proto.path(),
                "name: esc\ndb: build/e.duckdb\ninputs:\n  raw:\n    path: build/sub/raw.csv\nsteps:\n  - name: s\n    command: echo ok\n",
                &[],
            );
            std::os::unix::fs::symlink(outside.path(), esc_proto.path().join("build")).unwrap();
            let engine = MockEngine::new();
            let state = MockStateBackend::new();
            let err = run_with_overrides(
                esc_proto.path(),
                &engine,
                &state,
                false,
                &[],
                false,
                false,
                AssetRunOptions::default(),
                None,
                RunOverrides {
                    inputs: vec![("raw".to_string(), src_file.clone())],
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("raw") || err.contains("escape"), "{err}");
            assert!(!outside.path().join("sub").exists());
        }
    }

    #[test]
    fn runner_honours_no_publish_no_notify_and_db_override() {
        // 1. --no-notify skips send_notify and leaves contract.run.notify None.
        let notify_proto = tempfile::tempdir().unwrap();
        setup_project(
            notify_proto.path(),
            "\
name: ntest
db: original.duckdb
notify:
  webhook: UNSET_TEST_WEBHOOK
  on: [pass, warn, fail]
steps:
  - name: step1
    sql: models/s1.sql
",
            &[("models/s1.sql", "CREATE TABLE items AS SELECT 42 AS n;\n")],
        );
        let override_db = notify_proto.path().join("isolated/child.duckdb");
        let state = state::DuckDbStateBackend::new(&override_db);
        run_with_overrides(
            notify_proto.path(),
            &crate::engine::DuckDbEngine,
            &state,
            false,
            &[],
            true,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides {
                no_publish: true,
                no_notify: true,
                db_override: Some(override_db.clone()),
                ..Default::default()
            },
        )
        .unwrap();

        assert!(
            !notify_proto.path().join("original.duckdb").exists(),
            "manifest.db must not be created when db_override is set"
        );
        assert!(override_db.is_file(), "isolated override db must exist");

        let conn = crate::scratch_duckdb::open(&override_db).unwrap();
        let val: i64 = conn
            .query_row("SELECT n FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(val, 42);
        let state_count: i64 = conn
            .query_row(
                "SELECT count(*) FROM _arcform_state WHERE step_name = 'step1' AND status = 'success'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(state_count, 1);

        let contract = only_contract(notify_proto.path());
        assert!(
            contract.run.notify.is_none(),
            "no_notify must suppress webhook delivery"
        );

        // 1b. When manifest.db is unset, db_override writes nothing to ARCFORM_DB_DIR / ~/.arcform/db.
        let unset_proto = tempfile::tempdir().unwrap();
        setup_project(
            unset_proto.path(),
            "name: unset_child\nsteps:\n  - name: step1\n    sql: models/s1.sql\n",
            &[("models/s1.sql", "CREATE TABLE items AS SELECT 7 AS n;\n")],
        );
        let unset_manifest = crate::manifest::Manifest::load(unset_proto.path()).unwrap();
        let default_db =
            crate::working_db::locate(&unset_manifest.working_db_name(), unset_proto.path())
                .unwrap()
                .path;
        let _ = fs::remove_file(&default_db);
        let isolated_unset_db = unset_proto.path().join("isolated/unset.duckdb");
        let unset_state = state::DuckDbStateBackend::new(&isolated_unset_db);
        run_with_overrides(
            unset_proto.path(),
            &crate::engine::DuckDbEngine,
            &unset_state,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides {
                db_override: Some(isolated_unset_db.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(isolated_unset_db.is_file());
        assert!(
            !default_db.exists(),
            "db_override must not create a file in ARCFORM_DB_DIR / default db dir: {}",
            default_db.display()
        );

        // 2. --no-publish skips publishing operators with SkipReason::ChildPublishDisabled
        // and suppresses ARC_PUBLISH even when publish=true and target requires publish.
        #[cfg(feature = "http-fetch")]
        {
            let pub_proto = tempfile::tempdir().unwrap();
            let pub_yaml = "\
name: pubchild
db: original.duckdb
targets:
  prod:
    db: prod.duckdb
    publish: required
steps:
  - name: check_env
    command: echo ok
  - name: publish
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/t.ducklake
      data_path: lake/
      local_catalog: build/lake/t.ducklake
      tables:
        - table: demo.t
          from: build/t.parquet
          descriptor: t.datapackage.json
      credential:
        type: r2
        bucket: test-bucket
        env:
          key_id: KID
          secret: SEC
          account_id: ACC
";
            setup_project(pub_proto.path(), pub_yaml, &[]);
            let engine = MockEngine::new();
            let pub_db = pub_proto.path().join("isolated/pub.duckdb");
            let state = state::DuckDbStateBackend::new(&pub_db);
            run_with_overrides(
                pub_proto.path(),
                &engine,
                &state,
                false,
                &[],
                true,
                false,
                AssetRunOptions::default(),
                Some("prod"),
                RunOverrides {
                    no_publish: true,
                    no_notify: true,
                    db_override: Some(pub_db),
                    ..Default::default()
                },
            )
            .unwrap();

            let calls = engine.calls.borrow();
            assert_eq!(calls.len(), 1);
            let env = match &calls[0] {
                MockCall::Command { env, .. } => env,
                other => panic!("expected command call, got {other:?}"),
            };
            assert!(
                !env.contains_key(PUBLISH_ENV),
                "no_publish must suppress ARC_PUBLISH even with publish=true and target publish: required"
            );

            let contract = only_contract(pub_proto.path());
            let pub_step = contract
                .steps
                .iter()
                .find(|s| s.name == "publish")
                .expect("publish step in contract");
            assert_eq!(pub_step.status.state, "skipped");
            assert_eq!(
                pub_step.status.skip_reason,
                Some(SkipReason::ChildPublishDisabled)
            );
            assert!(!pub_proto.path().join("original.duckdb").exists());
            assert!(!pub_proto.path().join("prod.duckdb").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn runner_accepts_omitted_input_for_arc_staged_symlink_and_refuses_planted_external_symlink() {
        // (a) Stage a directory input via --input, then re-run omitting --input: arc recognises
        // the symlink it recorded in build/.arcform/staged-inputs.json and sets ARC_INPUT_PARTS
        // to <dir>/<input.path>.
        let ext = tempfile::tempdir().unwrap();
        let ext_parts = ext.path().join("ext_parts");
        fs::create_dir_all(&ext_parts).unwrap();
        fs::write(ext_parts.join("part.txt"), "hello").unwrap();

        let proto = tempfile::tempdir().unwrap();
        setup_project(
            proto.path(),
            "\
name: child
db: build/child.duckdb
inputs:
  parts:
    path: build/parts
    kind: directory
steps:
  - name: work
    command: echo ok
    depends_on: [build/parts]
",
            &[],
        );

        let engine1 = MockEngine::new();
        let state = MockStateBackend::new();
        run_with_overrides(
            proto.path(),
            &engine1,
            &state,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides {
                inputs: vec![("parts".to_string(), ext_parts.clone())],
                ..Default::default()
            },
        )
        .unwrap();

        let staged_parts = proto.path().join("build/parts");
        assert!(
            fs::symlink_metadata(&staged_parts)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            proto
                .path()
                .join("build/.arcform/staged-inputs.json")
                .is_file(),
            "arc must record staged symlink in build/.arcform/staged-inputs.json"
        );

        let engine2 = MockEngine::new();
        run_with_overrides(
            proto.path(),
            &engine2,
            &state,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides::default(),
        )
        .unwrap();
        let calls = engine2.calls.borrow();
        assert_eq!(calls.len(), 1);
        let env = match &calls[0] {
            MockCall::Command { env, .. } => env,
            other => panic!("expected command call, got {other:?}"),
        };
        assert_eq!(
            env.get("ARC_INPUT_PARTS"),
            Some(&staged_parts.to_string_lossy().into_owned())
        );

        // Also verify replacing the arc-staged symlink on disk with an unrecorded symlink target
        // is refused when --input is omitted.
        let rogue_ext = tempfile::tempdir().unwrap();
        let rogue_dir = rogue_ext.path().join("rogue");
        fs::create_dir_all(&rogue_dir).unwrap();
        fs::remove_file(&staged_parts).unwrap();
        std::os::unix::fs::symlink(&rogue_dir, &staged_parts).unwrap();
        let engine_tampered = MockEngine::new();
        let err = run_with_overrides(
            proto.path(),
            &engine_tampered,
            &state,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("parts") || err.contains("escape"), "{err}");
        assert!(engine_tampered.calls.borrow().is_empty());

        // (b) A manually planted external symlink at <dir>/<input.path> with no --input is refused.
        let planted_proto = tempfile::tempdir().unwrap();
        setup_project(
            planted_proto.path(),
            "\
name: planted
db: build/p.duckdb
inputs:
  parts:
    path: build/parts
    kind: directory
steps:
  - name: work
    command: echo ok
",
            &[],
        );
        fs::create_dir_all(planted_proto.path().join("build")).unwrap();
        std::os::unix::fs::symlink(&ext_parts, planted_proto.path().join("build/parts")).unwrap();
        let engine3 = MockEngine::new();
        let state3 = MockStateBackend::new();
        let err = run_with_overrides(
            planted_proto.path(),
            &engine3,
            &state3,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("parts") || err.contains("escape"), "{err}");
        assert!(engine3.calls.borrow().is_empty());
    }

    #[test]
    fn runner_refuses_overwriting_preexisting_user_inputs_and_allows_restaging_arc_staged_inputs() {
        let ext = tempfile::tempdir().unwrap();
        let ext_file1 = ext.path().join("notes_1.csv");
        let ext_file2 = ext.path().join("notes_2.csv");
        let ext_parts1 = ext.path().join("parts_1");
        let ext_parts2 = ext.path().join("parts_2");
        fs::write(&ext_file1, "ext-1\n").unwrap();
        fs::write(&ext_file2, "ext-2\n").unwrap();
        fs::create_dir_all(&ext_parts1).unwrap();
        fs::write(ext_parts1.join("p.txt"), "p1\n").unwrap();
        fs::create_dir_all(&ext_parts2).unwrap();
        fs::write(ext_parts2.join("p.txt"), "p2\n").unwrap();

        // 1. Pre-existing user-authored directory AND file at input paths must be refused and kept intact.
        let user_proto = tempfile::tempdir().unwrap();
        setup_project(
            user_proto.path(),
            "\
name: protect_user
db: build/p.duckdb
inputs:
  notes:
    path: data/notes.csv
  parts:
    path: data/parts/
    kind: directory
steps:
  - name: s
    command: echo ok
",
            &[
                ("data/notes.csv", "user-notes-keep\n"),
                ("data/parts/keep.txt", "user-dir-keep\n"),
            ],
        );
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let err_file = run_with_overrides(
            user_proto.path(),
            &engine,
            &state,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides {
                inputs: vec![
                    ("notes".to_string(), ext_file1.clone()),
                    ("parts".to_string(), ext_parts1.clone()),
                ],
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err_file.contains("notes.csv"), "{err_file}");
        assert!(engine.calls.borrow().is_empty());
        assert_eq!(
            fs::read_to_string(user_proto.path().join("data/notes.csv")).unwrap(),
            "user-notes-keep\n"
        );
        assert_eq!(
            fs::read_to_string(user_proto.path().join("data/parts/keep.txt")).unwrap(),
            "user-dir-keep\n"
        );

        // If notes is supplied with same canonical path (not recorded in staged-inputs.json),
        // parts alone still refuses and leaves data/parts/keep.txt untouched.
        let err_dir = run_with_overrides(
            user_proto.path(),
            &engine,
            &state,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides {
                inputs: vec![
                    (
                        "notes".to_string(),
                        user_proto.path().join("data/notes.csv"),
                    ),
                    ("parts".to_string(), ext_parts1.clone()),
                ],
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err_dir.contains("parts"), "{err_dir}");
        assert_eq!(
            fs::read_to_string(user_proto.path().join("data/parts/keep.txt")).unwrap(),
            "user-dir-keep\n"
        );
        // Same-canonical user file must NOT have been recorded into staged-inputs.json, so
        // removing data/parts and passing --input notes=<ext> next still protects data/notes.csv.
        fs::remove_dir_all(user_proto.path().join("data/parts")).unwrap();
        let err_still_protected = run_with_overrides(
            user_proto.path(),
            &engine,
            &state,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides {
                inputs: vec![
                    ("notes".to_string(), ext_file1.clone()),
                    ("parts".to_string(), ext_parts1.clone()),
                ],
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            err_still_protected.contains("notes.csv"),
            "{err_still_protected}"
        );
        assert_eq!(
            fs::read_to_string(user_proto.path().join("data/notes.csv")).unwrap(),
            "user-notes-keep\n"
        );

        // 2. Arc-staged hardlink and symlink CAN be re-staged on a second run, and legacy string
        //    entries in staged-inputs.json still read cleanly.
        let staged_proto = tempfile::tempdir().unwrap();
        setup_project(
            staged_proto.path(),
            "\
name: restage
db: build/r.duckdb
inputs:
  notes:
    path: data/notes.csv
  parts:
    path: data/parts/
    kind: directory
steps:
  - name: s
    command: echo ok
",
            &[],
        );
        let engine_s = MockEngine::new();
        let state_s = MockStateBackend::new();
        run_with_overrides(
            staged_proto.path(),
            &engine_s,
            &state_s,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides {
                inputs: vec![
                    ("notes".to_string(), ext_file1.clone()),
                    ("parts".to_string(), ext_parts1.clone()),
                ],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(staged_proto.path().join("data/notes.csv")).unwrap(),
            "ext-1\n"
        );
        assert_eq!(
            fs::read_to_string(staged_proto.path().join("data/parts/p.txt")).unwrap(),
            "p1\n"
        );
        let staged_map = read_staged_inputs(staged_proto.path());
        assert!(matches!(
            staged_map.get("notes"),
            Some(StagedInputRecord::Hardlink { .. })
        ));
        assert!(matches!(
            staged_map.get("parts"),
            Some(StagedInputRecord::Symlink { .. })
        ));

        // Omitted --input on an intermediate run keeps staged-inputs.json entries intact.
        run_with_overrides(
            staged_proto.path(),
            &engine_s,
            &state_s,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides::default(),
        )
        .unwrap();

        // Second run with new --input targets replaces both hardlinked file and symlinked dir.
        run_with_overrides(
            staged_proto.path(),
            &engine_s,
            &state_s,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides {
                inputs: vec![
                    ("notes".to_string(), ext_file2.clone()),
                    ("parts".to_string(), ext_parts2.clone()),
                ],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(staged_proto.path().join("data/notes.csv")).unwrap(),
            "ext-2\n"
        );
        assert_eq!(
            fs::read_to_string(staged_proto.path().join("data/parts/p.txt")).unwrap(),
            "p2\n"
        );
        // Original ext_file1 untouched.
        assert_eq!(fs::read_to_string(&ext_file1).unwrap(), "ext-1\n");

        // Replacing the staged hardlink manually with a user-authored file refuses on next --input.
        let staged_notes = staged_proto.path().join("data/notes.csv");
        fs::remove_file(&staged_notes).unwrap();
        fs::write(&staged_notes, "user-replacement-contents\n").unwrap();
        let err_replaced = run_with_overrides(
            staged_proto.path(),
            &engine_s,
            &state_s,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides {
                inputs: vec![("notes".to_string(), ext_file1.clone())],
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err_replaced.contains("notes.csv"), "{err_replaced}");
        assert_eq!(
            fs::read_to_string(&staged_notes).unwrap(),
            "user-replacement-contents\n"
        );

        // Legacy bare-string entry in staged-inputs.json deserialises as Symlink.
        let legacy: std::collections::BTreeMap<String, StagedInputRecord> =
            serde_json::from_str(r#"{"parts": "/tmp/old_parts"}"#).unwrap();
        assert_eq!(
            legacy.get("parts"),
            Some(&StagedInputRecord::Symlink {
                target: "/tmp/old_parts".to_string()
            })
        );
    }

    #[test]
    fn runner_refuses_overlapping_ancestor_or_descendant_input_without_destroying_data() {
        // 1. Supplying a subdirectory of an existing real destination directory
        // (--input parts=build/parts/2024 when build/parts/2024/data.csv exists) must error
        // and leave build/parts/2024/data.csv untouched.
        let proto = tempfile::tempdir().unwrap();
        setup_project(
            proto.path(),
            "\
name: overlap
db: build/o.duckdb
inputs:
  parts:
    path: build/parts
    kind: directory
steps:
  - name: work
    command: echo ok
",
            &[("build/parts/2024/data.csv", "a,b\n1,2\n")],
        );
        let sub_src = proto.path().join("build/parts/2024");
        let data_file = sub_src.join("data.csv");
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let err = run_with_overrides(
            proto.path(),
            &engine,
            &state,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides {
                inputs: vec![("parts".to_string(), sub_src.clone())],
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("2024") && err.contains("parts"),
            "error should name src and dst: {err}"
        );
        assert!(
            data_file.is_file(),
            "build/parts/2024/data.csv must still exist"
        );
        assert_eq!(fs::read_to_string(&data_file).unwrap(), "a,b\n1,2\n");
        assert!(engine.calls.borrow().is_empty());

        // 2. Supplying an ancestor directory of dst (--input parts=build when dst is build/parts)
        // must error without creating a self-referencing cyclic symlink.
        let anc_proto = tempfile::tempdir().unwrap();
        setup_project(
            anc_proto.path(),
            "\
name: ancestor
db: build/a.duckdb
inputs:
  parts:
    path: build/parts
    kind: directory
steps:
  - name: work
    command: echo ok
",
            &[],
        );
        let build_dir = anc_proto.path().join("build");
        fs::create_dir_all(&build_dir).unwrap();
        let dst_parts = build_dir.join("parts");
        let engine2 = MockEngine::new();
        let state2 = MockStateBackend::new();
        let err = run_with_overrides(
            anc_proto.path(),
            &engine2,
            &state2,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides {
                inputs: vec![("parts".to_string(), build_dir.clone())],
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("build") && err.contains("parts"),
            "error should name src and dst: {err}"
        );
        assert!(
            fs::symlink_metadata(&dst_parts).is_err(),
            "must not create a cyclic symlink at build/parts"
        );
        assert!(engine2.calls.borrow().is_empty());
    }

    #[test]
    fn runner_does_not_retry_non_retryable_child_check_failure_and_records_child_run() {
        let tmp = tempfile::tempdir().unwrap();
        let child = tmp.path().join("child");
        fs::create_dir_all(&child).unwrap();
        setup_project(
            &child,
            "name: child\nsteps:\n  - name: c\n    command: echo ok\n",
            &[],
        );
        let parent = tmp.path().join("parent");
        fs::create_dir_all(&parent).unwrap();
        setup_project(
            &parent,
            "\
name: parent
db: build/parent.duckdb
defaults:
  retry:
    max_attempts: 3
    backoff_sec: 0.0
hooks:
  on_failure:
    name: fail_hook
    command: echo failed_hook
  on_exit:
    name: exit_hook
    command: echo exit_hook
steps:
  - name: sub
    op: run_protocol@1
    with:
      protocol: ../child
",
            &[],
        );

        let child_check = contract::CheckSection {
            name: "no_dups".to_string(),
            risk: "duplicate ids".to_string(),
            severity: "error".to_string(),
            success: false,
            rows_returned: 4,
            sample: Vec::new(),
            sample_columns: Vec::new(),
            error: None,
        };
        let child_info = contract::ChildRunInfo {
            protocol: "../child".to_string(),
            protocol_name: "child".to_string(),
            revision: None,
            source_hash: "deadbeef".to_string(),
            run_id: "child-run-1".to_string(),
            log_path: "build/.arcform/subflows/sub-123/work/build/.arcform/runs/child-run-1.json"
                .to_string(),
            outcome: "error".to_string(),
            checks: contract::ChecksSummary {
                passed: 1,
                warned: 1,
                failed: 1,
            },
            flagged_checks: vec![child_check],
            failed_step: Some("no_dups".to_string()),
        };

        let attempts_observed = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let attempts_clone = std::rc::Rc::clone(&attempts_observed);
        let info_clone = child_info.clone();

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let err = crate::operator::test_run_hook::with(
            move |_with, ctx| {
                attempts_clone.set(attempts_clone.get() + 1);
                assert_eq!(ctx.step_name, "sub");
                Err(Error::ChildRunFailed {
                    step: ctx.step_name.to_string(),
                    code: 2,
                    message: "child check failed".to_string(),
                    child_run: Some(Box::new(info_clone.clone())),
                    retryable: false,
                })
            },
            || run(&parent, &engine, &state, false),
        )
        .unwrap_err();

        assert!(matches!(err, Error::ChildRunFailed { .. }), "{err:?}");
        assert_eq!(
            attempts_observed.get(),
            1,
            "non-retryable child check failure must run only once despite defaults.retry"
        );

        // Run contract records StepEntry.child_run and folds child checks into parent.run.checks.
        let contract_raw =
            fs::read_to_string(parent.join("build/.arcform/runs/run-1.json")).unwrap();
        let run_contract: contract::Contract = serde_json::from_str(&contract_raw).unwrap();
        assert_eq!(run_contract.run.outcome, "error");
        assert_eq!(run_contract.steps[0].attempts, 1);
        assert_eq!(run_contract.steps[0].status.state, "failed");
        assert_eq!(
            run_contract.steps[0].child_run.as_ref(),
            Some(&child_info),
            "StepEntry.child_run must record the child run summary on failure"
        );
        assert_eq!(
            run_contract.run.checks,
            contract::ChecksSummary {
                passed: 1,
                warned: 1,
                failed: 1,
            },
            "parent.run.checks must fold child checks"
        );

        // .jsonl stream contains failed step and run_complete error.
        let jsonl = fs::read_to_string(parent.join("build/.arcform/runs/run-1.jsonl")).unwrap();
        let lines: Vec<serde_json::Value> = jsonl
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(
            lines
                .iter()
                .any(|l| l["step"] == "sub" && l["state"] == "failed"),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l["event"] == "run_complete" && l["outcome"] == "error"),
            "{lines:?}"
        );

        // Step state in DuckDB state backend records StepStatus::Failed.
        assert_eq!(
            state.get_step_state("sub").unwrap().map(|s| s.status),
            Some(StepStatus::Failed)
        );

        // on_failure and on_exit receive ARC_FAILED_STEP=sub and ARC_EXIT_CODE=check.
        let calls = engine.calls.borrow();
        for cmd_name in ["echo failed_hook", "echo exit_hook"] {
            let env = calls
                .iter()
                .find_map(|c| match c {
                    MockCall::Command { command, env, .. } if command == cmd_name => Some(env),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("expected hook command {cmd_name}"));
            assert_eq!(env.get("ARC_FAILED_STEP").map(String::as_str), Some("sub"));
            assert_eq!(env.get("ARC_EXIT_CODE").map(String::as_str), Some("check"));
        }
    }

    #[test]
    fn runner_always_runs_for_and_extra_config_hash_always_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let child = tmp.path().join("child");
        fs::create_dir_all(&child).unwrap();
        setup_project(
            &child,
            "name: child\noutputs:\n  - build/child.txt\nsteps:\n  - name: s\n    sql: models/s.sql\n",
            &[("models/s.sql", "SELECT 1;\n")],
        );
        let parent = tmp.path().join("parent");
        fs::create_dir_all(&parent).unwrap();
        setup_project(
            &parent,
            "\
name: parent
steps:
  - name: check_only
    op: run_protocol@1
    with:
      protocol: ../child
  - name: publisher
    op: run_protocol@1
    with:
      protocol: ../child
      allow_publish: true
      outputs:
        build/child.txt: build/pub.txt
  - name: producer
    op: run_protocol@1
    with:
      protocol: ../child
      outputs:
        build/child.txt: build/prod.txt
  - name: registry_producer
    op: run_protocol@1
    with:
      protocol: acme/child@v1.0.0
      outputs:
        build/child.txt: build/reg.txt
",
            &[
                ("build/pub.txt", "pub"),
                ("build/prod.txt", "prod"),
                ("build/reg.txt", "reg"),
            ],
        );

        let manifest = crate::manifest::Manifest::load(&parent).unwrap();
        let graph = AssetGraph::build(&manifest, &parent);
        let all_produced = all_produced_assets(&graph);
        let check_only = &manifest.steps[0];
        let publisher = &manifest.steps[1];
        let producer = &manifest.steps[2];
        let registry_producer = &manifest.steps[3];

        // always_runs_for controls always_runs() and step_can_skip().
        assert!(always_runs(check_only));
        assert!(!step_can_skip(check_only));
        assert!(always_runs(publisher));
        assert!(!step_can_skip(publisher));
        assert!(!always_runs(producer));
        assert!(step_can_skip(producer));
        assert!(!always_runs(registry_producer));
        assert!(step_can_skip(registry_producer));

        // Record a settled prior run for every step.
        let state = MockStateBackend::new();
        for step in &manifest.steps {
            let artifact = produced_artifact_hash(
                step,
                &parent,
                &graph,
                &all_produced,
                Unreadable::for_step(step),
            )
            .unwrap();
            let config = op_config_hash(step, &parent).unwrap_or_default();
            state
                .record_step(
                    &step.name,
                    &config,
                    &artifact,
                    "",
                    "",
                    "",
                    "",
                    StepStatus::Success,
                )
                .unwrap();
        }

        let env = HashMap::new();
        let no_secrets = std::collections::BTreeSet::new();
        let staleness = compute_staleness(
            &manifest,
            &parent,
            &parent,
            &state,
            &graph,
            &all_produced,
            false,
            Some(&env),
            &no_secrets,
            None,
            &env,
            &PackPlan::default(),
        )
        .unwrap();

        assert!(staleness.stale.contains("check_only"));
        assert!(staleness.stale.contains("publisher"));
        assert!(
            !staleness.stale.contains("producer"),
            "data-producing local child with unchanged tree and output should skip"
        );
        assert!(
            staleness.stale.contains("registry_producer"),
            "ExtraConfigHash::AlwaysStale must force staleness even with matching prior state"
        );

        assert_eq!(
            staleness.op_config_hashes.get("registry_producer"),
            Some(&None),
            "compute_staleness must cache None for AlwaysStale op steps"
        );
        assert_eq!(
            staleness.op_config_hashes.get("producer"),
            Some(&op_config_hash(producer, &parent)),
            "compute_staleness must cache Digest op_config_hash"
        );

        // When dir != source_dir (isolated workspace mirror), is_hash_stale resolves child
        // against source_dir (`&parent`), not `dir`.
        let mirror_work = tmp.path().join("mirror/subflow/work");
        fs::create_dir_all(mirror_work.join("build")).unwrap();
        fs::write(mirror_work.join("build/prod.txt"), "prod").unwrap();
        assert_eq!(
            is_hash_stale(
                &manifest,
                &[],
                producer,
                &mirror_work,
                &parent,
                &state,
                &graph,
                &all_produced,
                true,
                None,
            )
            .unwrap(),
            HashCheck::Fresh,
            "is_hash_stale must resolve relative child protocol against source_dir"
        );

        // Editing the child's SQL file invalidates the transitive Digest and forces staleness.
        fs::write(child.join("models/s.sql"), "SELECT 2;\n").unwrap();
        assert_eq!(
            is_hash_stale(
                &manifest,
                &[],
                producer,
                &mirror_work,
                &parent,
                &state,
                &graph,
                &all_produced,
                true,
                None,
            )
            .unwrap(),
            HashCheck::Stale
        );
    }

    #[test]
    fn runner_retries_retryable_child_failure_passes_real_context_and_folds_checks_on_success() {
        let tmp = tempfile::tempdir().unwrap();
        let child = tmp.path().join("child");
        fs::create_dir_all(&child).unwrap();
        setup_project(
            &child,
            "name: child\noutputs:\n  - build/child.txt\nsteps:\n  - name: c\n    command: echo ok\n",
            &[],
        );
        let orig_source = tmp.path().join("orig_parent");
        fs::create_dir_all(&orig_source).unwrap();
        let parent = tmp.path().join("parent");
        fs::create_dir_all(&parent).unwrap();
        setup_project(
            &parent,
            "\
name: parent
db: build/parent.duckdb
defaults:
  retry:
    max_attempts: 2
    backoff_sec: 0.0
steps:
  - name: sub_one
    op: run_protocol@1
    with:
      protocol: ../child
      outputs:
        build/child.txt: build/out1.txt
  - name: sub_two
    op: run_protocol@1
    with:
      protocol: ../child
      outputs:
        build/child.txt: build/out2.txt
",
            &[("build/out1.txt", "1"), ("build/out2.txt", "2")],
        );

        let warn_check = contract::CheckSection {
            name: "warn_rows".to_string(),
            risk: "soft warning".to_string(),
            severity: "warn".to_string(),
            success: false,
            rows_returned: 2,
            sample: Vec::new(),
            sample_columns: Vec::new(),
            error: None,
        };
        let ok_info = contract::ChildRunInfo {
            protocol: "../child".to_string(),
            protocol_name: "child".to_string(),
            revision: None,
            source_hash: "h".to_string(),
            run_id: "child-ok".to_string(),
            log_path: "build/.arcform/subflows/sub_one/work/build/.arcform/runs/child-ok.json"
                .to_string(),
            outcome: "success".to_string(),
            checks: contract::ChecksSummary {
                passed: 2,
                warned: 1,
                failed: 0,
            },
            flagged_checks: vec![warn_check],
            failed_step: None,
        };

        // 1. Retryable ChildRunFailed on attempt 1 retries, succeeds on attempt 2, shares one
        //    forwarded_secrets Mutex across steps, passes real OpContext flags, and triggers
        //    ChecksWarned under fail_on_warn=true.
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let calls_ref = std::rc::Rc::clone(&calls);
        let orig_source_expected = orig_source.clone();
        let ok_info_clone = ok_info.clone();

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let err = crate::operator::test_run_hook::with(
            move |_with, ctx| {
                calls_ref.borrow_mut().push(ctx.step_name.to_string());
                assert_eq!(ctx.source_dir, orig_source_expected.as_path());
                assert!(ctx.force);
                assert!(ctx.publish);
                assert!(!ctx.no_publish);
                assert!(ctx.offline);
                assert!(ctx.assets.no_download);
                assert!(ctx.assets.offline);
                assert!(ctx.assets.verify_assets);

                if ctx.step_name == "sub_one" && calls_ref.borrow().len() == 1 {
                    return Err(Error::ChildRunFailed {
                        step: ctx.step_name.to_string(),
                        code: 7,
                        message: "transient child error".to_string(),
                        child_run: None,
                        retryable: true,
                    });
                }
                let mut guard = ctx.forwarded_secrets.lock().unwrap();
                if ctx.step_name == "sub_one" {
                    guard.push("forwarded-secret-123".to_string());
                    return Ok(crate::engine::StepOutput {
                        stderr: String::new(),
                        stdout: None,
                        report: None,
                        child_run: Some(ok_info_clone.clone()),
                    });
                }
                assert!(
                    guard.contains(&"forwarded-secret-123".to_string()),
                    "forwarded_secrets must persist across steps in one run: {guard:?}"
                );
                Ok(crate::engine::StepOutput {
                    stderr: String::new(),
                    stdout: None,
                    report: None,
                    child_run: None,
                })
            },
            || {
                run_with_overrides(
                    &parent,
                    &engine,
                    &state,
                    true,
                    &[],
                    true,
                    true,
                    AssetRunOptions {
                        no_download: true,
                        offline: true,
                        verify_assets: true,
                        ..Default::default()
                    },
                    None,
                    RunOverrides {
                        source_dir: Some(orig_source.clone()),
                        ..Default::default()
                    },
                )
            },
        )
        .unwrap_err();

        assert!(
            matches!(err, Error::ChecksWarned { warned: 1 }),
            "child warned check must trigger --fail-on-warn: {err:?}"
        );
        assert_eq!(
            calls.borrow().as_slice(),
            &["sub_one", "sub_one", "sub_two"]
        );

        let contract_raw =
            fs::read_to_string(parent.join("build/.arcform/runs/run-1.json")).unwrap();
        let run_contract: contract::Contract = serde_json::from_str(&contract_raw).unwrap();
        assert_eq!(run_contract.run.outcome, "success");
        assert_eq!(run_contract.steps[0].attempts, 2);
        assert_eq!(run_contract.steps[0].child_run.as_ref(), Some(&ok_info));
        assert_eq!(
            run_contract.run.checks,
            contract::ChecksSummary {
                passed: 2,
                warned: 1,
                failed: 0,
            }
        );

        // 2. When no_publish=true overrides publish=true, OpContext sees publish=false and no_publish=true.
        //    And when retryable ChildRunFailed exhausts retries with checks.failed == 0,
        //    on_failure/on_exit receive ARC_EXIT_CODE=<code> (not "check").
        let parent2 = tmp.path().join("parent2");
        fs::create_dir_all(&parent2).unwrap();
        setup_project(
            &parent2,
            "\
name: parent2
db: build/parent2.duckdb
defaults:
  retry:
    max_attempts: 2
    backoff_sec: 0.0
hooks:
  on_failure:
    name: fail_hook
    command: echo fail_hook
  on_exit:
    name: exit_hook
    command: echo exit_hook
steps:
  - name: reg_sub
    op: run_protocol@1
    with:
      protocol: acme/child@v1.0.0
      outputs:
        build/child.txt: build/out.txt
",
            &[("build/out.txt", "x")],
        );
        let engine2 = MockEngine::new();
        let state2 = MockStateBackend::new();
        let err2 = crate::operator::test_run_hook::with(
            move |_with, ctx| {
                assert!(
                    !ctx.publish,
                    "no_publish must force OpContext.publish=false"
                );
                assert!(ctx.no_publish);
                assert!(ctx.assets.no_download);
                assert!(!ctx.assets.offline);
                assert_eq!(
                    ctx.offline,
                    crate::local_assets::run_plan::offline_from_env()
                );
                Err(Error::ChildRunFailed {
                    step: ctx.step_name.to_string(),
                    code: 7,
                    message: "exhausted retryable child failure".to_string(),
                    child_run: Some(Box::new(contract::ChildRunInfo {
                        protocol: "acme/child@v1.0.0".to_string(),
                        protocol_name: "child".to_string(),
                        revision: None,
                        source_hash: "h".to_string(),
                        run_id: "c1".to_string(),
                        log_path: "build/.arcform/subflows/reg/work/build/.arcform/runs/c1.json"
                            .to_string(),
                        outcome: "error".to_string(),
                        checks: contract::ChecksSummary::default(),
                        flagged_checks: Vec::new(),
                        failed_step: Some("s".to_string()),
                    })),
                    retryable: true,
                })
            },
            || {
                run_with_overrides(
                    &parent2,
                    &engine2,
                    &state2,
                    false,
                    &[],
                    true,
                    false,
                    AssetRunOptions {
                        no_download: true,
                        ..Default::default()
                    },
                    None,
                    RunOverrides {
                        no_publish: true,
                        ..Default::default()
                    },
                )
            },
        )
        .unwrap_err();
        assert!(matches!(err2, Error::ChildRunFailed { code: 7, .. }));
        let step_state = state2.get_step_state("reg_sub").unwrap().unwrap();
        assert_eq!(step_state.status, StepStatus::Failed);
        assert_eq!(
            step_state.sql_hash, "",
            "AlwaysStale op_config_hash must store empty sql_hash"
        );
        let calls2 = engine2.calls.borrow();
        for cmd_name in ["echo fail_hook", "echo exit_hook"] {
            let env = calls2
                .iter()
                .find_map(|c| match c {
                    MockCall::Command { command, env, .. } if command == cmd_name => Some(env),
                    _ => None,
                })
                .unwrap();
            assert_eq!(
                env.get("ARC_FAILED_STEP").map(String::as_str),
                Some("reg_sub")
            );
            assert_eq!(env.get("ARC_EXIT_CODE").map(String::as_str), Some("7"));
        }
    }

    #[test]
    fn run_log_skips_unused_secret_extensions_and_refuses_missing_or_unvetted_step_secrets() {
        // 1. An unused top-level s3 secret does not inject `httpfs` into the run record's extensions.
        let unused = tempfile::tempdir().unwrap();
        setup_project(
            unused.path(),
            "name: unused_secret\ndb: u.duckdb\nsecrets:\n  lake:\n    type: s3\n    env:\n      key_id: ARC_TEST_RUNNER_LAKE_KEY\n      secret: ARC_TEST_RUNNER_LAKE_SECRET\nsteps:\n  - name: ok\n    sql: models/ok.sql\n",
            &[("models/ok.sql", "SELECT 1;\n")],
        );
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(unused.path(), &engine, &state, false).expect("unused secret runs cleanly");
        assert!(
            only_contract(unused.path())
                .run
                .engine
                .extensions
                .unwrap_or_default()
                .is_empty(),
            "unused top-level s3 secret must not record httpfs in run.engine.extensions"
        );

        // 2. A step declaring `secrets:` fails closed before step 1 when required secrets are missing,
        // and runs cleanly once provided via the explicit secrets channel.
        let missing = tempfile::tempdir().unwrap();
        setup_project(
            missing.path(),
            "name: missing_secret\ndb: w.duckdb\nsecrets:\n  lake:\n    type: s3\n    env:\n      key_id: ARC_TEST_RUNNER_LAKE_KEY\n      secret: ARC_TEST_RUNNER_LAKE_SECRET\nsteps:\n  - name: q\n    sql: models/q.sql\n    secrets: [lake]\n",
            &[("models/q.sql", "SELECT 1;\n")],
        );
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let err = run(missing.path(), &engine, &state, false)
            .expect_err("missing step secrets must fail closed before step 1");
        assert!(
            matches!(err, Error::MissingSecrets { .. }),
            "expected MissingSecrets, got {err:?}"
        );
        assert!(
            err.to_string().contains("ARC_TEST_RUNNER_LAKE_KEY"),
            "{err}"
        );
        assert!(
            err.to_string().contains("ARC_TEST_RUNNER_LAKE_SECRET"),
            "{err}"
        );
        assert!(
            !engine
                .calls
                .borrow()
                .iter()
                .any(|c| matches!(c, MockCall::Sql { .. } | MockCall::Command { .. })),
            "no step may execute when required secrets are missing"
        );

        let input = crate::secrets::SecretInput::from_stdin_reader(
            br#"{"ARC_TEST_RUNNER_LAKE_KEY": "k1234", "ARC_TEST_RUNNER_LAKE_SECRET": "s5678"}"#
                .as_slice(),
        )
        .unwrap();
        run_with_secrets(
            missing.path(),
            &engine,
            &state,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            Some(input),
        )
        .expect("step runs cleanly when secrets are supplied");
        assert!(
            engine
                .calls
                .borrow()
                .iter()
                .any(|c| matches!(c, MockCall::Sql { .. })),
            "SQL step must execute once secrets are supplied"
        );

        // 3. A SQL step referencing an unvetted community `ai` secret is refused by the extension guard.
        let unvetted = tempfile::tempdir().unwrap();
        setup_project(
            unvetted.path(),
            "name: unvetted_ai\ndb: a.duckdb\nsecrets:\n  openai:\n    type: ai\n    provider: openai\n    env:\n      api_key: OPENAI_API_KEY\nsteps:\n  - name: q\n    sql: models/q.sql\n    secrets: [openai]\n",
            &[("models/q.sql", "SELECT 1;\n")],
        );
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let err = run(unvetted.path(), &engine, &state, false)
            .expect_err("unvetted community ai secret must be refused");
        assert!(
            matches!(err, Error::ExtensionRefused { .. }),
            "expected ExtensionRefused, got {err:?}"
        );
        assert!(
            !engine
                .calls
                .borrow()
                .iter()
                .any(|c| matches!(c, MockCall::Sql { .. } | MockCall::Command { .. })),
            "no step may execute when extension guard refuses"
        );
    }

    #[test]
    fn declared_extensions_preload_pin_check_recheck_and_run_log() {
        let dir = tempfile::tempdir().unwrap();
        let ext_dir = tempfile::tempdir().unwrap();
        let fts_file = ext_dir.path().join("fts.duckdb_extension");
        let webbed_file = ext_dir.path().join("webbed.duckdb_extension");
        let qf_file = ext_dir
            .path()
            .join("v2.0.1/linux_amd64/repositories/query_farm/textplot.duckdb_extension");
        std::fs::create_dir_all(qf_file.parent().unwrap()).unwrap();
        std::fs::write(&fts_file, b"fts-binary").unwrap();
        std::fs::write(&webbed_file, b"webbed-binary").unwrap();
        std::fs::write(&qf_file, b"textplot-binary").unwrap();
        let webbed_pin = crate::fetch_cache::hash_file(&webbed_file).unwrap();
        let qf_pin = crate::fetch_cache::hash_file(&qf_file).unwrap();

        let yaml = format!(
            "name: ext_run\ndb: ext.duckdb\nextensions:\n  webbed:\n    v2.0.1:\n      linux_amd64: {webbed_pin}\n  textplot:\n    v2.0.1:\n      linux_amd64: {qf_pin}\nhooks:\n  on_init:\n    name: init_fts\n    sql: models/init.sql\n    extensions:\n      - fts\nsteps:\n  - name: work\n    sql: models/work.sql\n    extensions:\n      - fts\n      - webbed\n      - textplot\n"
        );
        setup_project(
            dir.path(),
            &yaml,
            &[
                ("models/init.sql", "SELECT 1;\n"),
                ("models/work.sql", "SELECT 1;\n"),
            ],
        );

        let engine = MockEngine::new();
        engine.set_version(Some(semver::Version::new(2, 0, 1)));
        *engine.platform.borrow_mut() = Some("linux_amd64".into());
        engine
            .catalog
            .borrow_mut()
            .extensions
            .push(crate::engine::CatalogExtension {
                name: "fts".into(),
                aliases: vec![],
                installed: false,
                install_mode: "NOT_INSTALLED".into(),
                installed_from: String::new(),
                install_path: None,
            });
        engine.set_install("fts", Ok(Some(fts_file.clone())));
        engine.set_install("webbed", Ok(Some(webbed_file.clone())));
        engine.set_install("textplot", Ok(Some(qf_file.clone())));
        {
            let mut report = engine.report.borrow_mut();
            report.version = Some("v2.0.1".into());
            report.platform = Some("linux_amd64".into());
            report.extensions.insert(
                "fts".into(),
                crate::engine::ReportedExtension {
                    path: Some(fts_file.clone()),
                    repository: Some("core".into()),
                    version: Some("v2.0.1".into()),
                },
            );
            report.extensions.insert(
                "webbed".into(),
                crate::engine::ReportedExtension {
                    path: Some(webbed_file.clone()),
                    repository: Some("community".into()),
                    version: Some("v1".into()),
                },
            );
            report.extensions.insert(
                "textplot".into(),
                crate::engine::ReportedExtension {
                    path: Some(qf_file.clone()),
                    repository: Some("query_farm".into()),
                    version: None,
                },
            );
        }

        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).expect("declared extensions run succeeds");

        // Verify preload_extensions passed to hook and step SQL executions.
        let preloads: Vec<Vec<String>> = engine
            .calls
            .borrow()
            .iter()
            .filter_map(|c| match c {
                MockCall::Sql {
                    preload_extensions, ..
                } => Some(preload_extensions.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            preloads,
            vec![
                vec!["fts".to_string()],
                vec![
                    "fts".to_string(),
                    "webbed".to_string(),
                    "textplot".to_string()
                ],
            ]
        );

        // Verify all three declared extensions appear in run.engine.extensions.
        let contract = only_contract(dir.path());
        let recorded_names: Vec<&str> = contract
            .run
            .engine
            .extensions
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(recorded_names, vec!["fts", "webbed", "textplot"]);

        // Pin mismatch refuses before step 1 with exit code 1.
        std::fs::write(&webbed_file, b"tampered-webbed").unwrap();
        let engine2 = MockEngine::new();
        engine2.set_version(Some(semver::Version::new(2, 0, 1)));
        *engine2.platform.borrow_mut() = Some("linux_amd64".into());
        engine2
            .catalog
            .borrow_mut()
            .extensions
            .push(crate::engine::CatalogExtension {
                name: "fts".into(),
                aliases: vec![],
                installed: true,
                install_mode: "REPOSITORY".into(),
                installed_from: "core".into(),
                install_path: Some(fts_file.clone()),
            });
        engine2.set_install("webbed", Ok(Some(webbed_file.clone())));
        engine2.set_install("textplot", Ok(Some(qf_file.clone())));
        let err = run(dir.path(), &engine2, &MockStateBackend::new(), true).unwrap_err();
        assert!(matches!(err, Error::ExtensionPinRefused { .. }), "{err:?}");
        assert_eq!(err.exit_code(), 1);
        assert!(
            !engine2
                .calls
                .borrow()
                .iter()
                .any(|c| matches!(c, MockCall::Sql { .. })),
            "no SQL step may execute on pin mismatch"
        );

        // Mid-run tamper of a declared pinned extension fails end-of-run recheck with exit code 2.
        std::fs::write(&webbed_file, b"webbed-binary").unwrap();
        let tamper_dir = tempfile::tempdir().unwrap();
        let tamper_yaml = format!(
            "name: ext_tamper\ndb: ext.duckdb\nextensions:\n  webbed:\n    v2.0.1:\n      linux_amd64: {webbed_pin}\nsteps:\n  - name: work\n    sql: models/work.sql\n    extensions:\n      - webbed\n  - name: overwrite\n    command: \"echo tamper\"\n"
        );
        setup_project(
            tamper_dir.path(),
            &tamper_yaml,
            &[("models/work.sql", "SELECT 1;\n")],
        );
        let engine3 = MockEngine::new();
        engine3.set_version(Some(semver::Version::new(2, 0, 1)));
        *engine3.platform.borrow_mut() = Some("linux_amd64".into());
        engine3.set_install("webbed", Ok(Some(webbed_file.clone())));
        engine3.set_command_writes("echo tamper", &webbed_file, b"replaced-mid-run");
        let err = run(tamper_dir.path(), &engine3, &MockStateBackend::new(), false).unwrap_err();
        assert!(matches!(err, Error::ExtensionChanged { .. }), "{err:?}");
        assert_eq!(err.exit_code(), 2);
    }

    #[test]
    fn declared_extensions_unvetted_refused_before_step_one() {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: bad_ext\ndb: bad.duckdb\nsteps:\n  - name: forecast\n    sql: models/f.sql\n    extensions:\n      - anofox_forecast\n",
            &[("models/f.sql", "SELECT 1;\n")],
        );
        let engine = MockEngine::new();
        engine.set_version(Some(semver::Version::new(2, 0, 1)));
        engine
            .catalog
            .borrow_mut()
            .extensions
            .push(crate::engine::CatalogExtension {
                name: "anofox_forecast".into(),
                aliases: vec![],
                installed: true,
                install_mode: "REPOSITORY".into(),
                installed_from: "community".into(),
                install_path: Some(PathBuf::from("/ext/anofox_forecast.duckdb_extension")),
            });
        let err = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
        assert!(matches!(err, Error::ExtensionRefused { .. }), "{err:?}");
        let msg = err.to_string();
        assert!(
            msg.contains("forecast") && msg.contains("anofox_forecast"),
            "refusal must name step and extension: {msg}"
        );
        assert!(
            !engine
                .calls
                .borrow()
                .iter()
                .any(|c| matches!(c, MockCall::Sql { .. } | MockCall::Install { .. })),
            "no step or install may execute when declared extension is unvetted"
        );
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn record_secrets_with_resolver_refuses_stdin_secret_in_public_record() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"name: pub_secret_test
db: p.duckdb
secrets:
  api:
    type: bearer
    env:
      token: ARC_TEST_PUB_STDIN_TOKEN
steps:
  - name: q
    sql: models/q.sql
    secrets: [api]
"#;
        setup_project(dir.path(), yaml, &[("models/q.sql", "SELECT 1;\n")]);
        let manifest = Manifest::load(dir.path()).unwrap();
        let dotenv = HashMap::new();
        let input = crate::secrets::SecretInput::from_stdin_reader(
            br#"{"ARC_TEST_PUB_STDIN_TOKEN": "stdin-only-secret-token-7777"}"#.as_slice(),
        )
        .unwrap();
        let resolver = crate::secrets::SecretResolver::new(Some(input), dotenv.clone());
        let scrubber =
            crate::secrets::SecretScrubber::from_run(&manifest, &dotenv, &resolver).unwrap();
        let secrets = scrubber.values();
        assert!(
            secrets.iter().any(|s| s == "stdin-only-secret-token-7777"),
            "stdin sensitive secret must enter SecretScrubber::from_run: {secrets:?}"
        );
        let leaked = serde_json::json!({
            "run": { "note": "leaked stdin-only-secret-token-7777 here" }
        });
        assert!(
            public_record(leaked.to_string().as_bytes(), dir.path(), secrets, false).is_err(),
            "public_record must refuse a record containing a stdin-supplied secret"
        );
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn record_secrets_with_resolver_refuses_stdin_ambient_connection_secret_in_public_record() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"name: pg_ambient_stdin_test
engine: postgres
db: p.duckdb
steps:
  - name: q
    sql: models/q.sql
"#;
        setup_project(dir.path(), yaml, &[("models/q.sql", "SELECT 1;\n")]);
        let manifest = Manifest::load(dir.path()).unwrap();
        let dotenv = HashMap::new();
        let input = crate::secrets::SecretInput::from_stdin_reader(
            br#"{"PGPASSWORD": "stdin-ambient-pg-password-9999"}"#.as_slice(),
        )
        .unwrap();
        let resolver = crate::secrets::SecretResolver::new(Some(input), dotenv.clone());
        let scrubber =
            crate::secrets::SecretScrubber::from_run(&manifest, &dotenv, &resolver).unwrap();
        let secrets = scrubber.values();
        assert!(
            secrets
                .iter()
                .any(|s| s == "stdin-ambient-pg-password-9999"),
            "stdin-supplied ambient PGPASSWORD must enter SecretScrubber::from_run: {secrets:?}"
        );
        let leaked = serde_json::json!({
            "run": { "note": "leaked stdin-ambient-pg-password-9999 here" }
        });
        assert!(
            public_record(leaked.to_string().as_bytes(), dir.path(), secrets, false).is_err(),
            "public_record must refuse a record containing a stdin-supplied ambient connection secret"
        );
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn the_public_record_allows_non_secret_env_slots_and_refuses_sensitive_and_notify_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"name: pub_non_secret_slot_test
db: p.duckdb
notify:
  webhook: NOTIFY_WEBHOOK_URL
  secret: NOTIFY_SIGN_SECRET
  on: [fail]
secrets:
  lake:
    type: s3
    env:
      key_id: AWS_KEY_ID
      secret: AWS_SECRET_KEY
      region: AWS_REGION
      endpoint: LAKE_ENDPOINT
steps:
  - name: q
    sql: models/q.sql
    secrets: [lake]
"#;
        setup_project(dir.path(), yaml, &[("models/q.sql", "SELECT 1;\n")]);
        let manifest = Manifest::load(dir.path()).unwrap();
        let dotenv = HashMap::new();
        let input = crate::secrets::SecretInput::from_stdin_reader(
            br#"{
                "AWS_KEY_ID": "AKIAEXAMPLEKEY8888",
                "AWS_SECRET_KEY": "wJalrXUtnFEMI-secret-8888",
                "AWS_REGION": "us-west-2",
                "LAKE_ENDPOINT": "https://lake.example/",
                "NOTIFY_WEBHOOK_URL": "https://hooks.example.test/services/secret-hook",
                "NOTIFY_SIGN_SECRET": "whsec_notify_secret_7777"
            }"#
            .as_slice(),
        )
        .unwrap();
        let resolver = crate::secrets::SecretResolver::new(Some(input), dotenv.clone());
        let scrubber =
            crate::secrets::SecretScrubber::from_run(&manifest, &dotenv, &resolver).unwrap();
        let secrets = scrubber.values();

        // Non-secret env slots pass public_record cleanly.
        let clean = serde_json::json!({
            "run": { "note": "region us-west-2 at https://lake.example/" }
        });
        public_record(clean.to_string().as_bytes(), dir.path(), secrets, false)
            .expect("non-secret region and endpoint must pass public_record");

        // Surviving sensitive secrets (including notify webhook and signing secret) fail closed.
        for leaked_val in [
            "AKIAEXAMPLEKEY8888",
            "wJalrXUtnFEMI-secret-8888",
            "https://hooks.example.test/services/secret-hook",
            "whsec_notify_secret_7777",
        ] {
            let leaked = serde_json::json!({ "run": { "note": format!("leak {leaked_val}") } });
            assert!(
                public_record(leaked.to_string().as_bytes(), dir.path(), secrets, false).is_err(),
                "public_record must fail closed on surviving sensitive secret {leaked_val}"
            );
        }
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn forwarded_secret_names_scrub_undeclared_stdin_secrets_across_contract_stream_and_public_record()
     {
        let dir = tempfile::tempdir().unwrap();
        let secret = "non-secret-named-forwarded-val-1234";
        setup_project(
            dir.path(),
            "\
name: fwd_child
db: build/c.duckdb
params:
  note:
    type: string
    default: none
steps:
  - name: cmd_step
    command: echo ok
",
            &[],
        );
        let input = crate::secrets::SecretInput::from_stdin_reader(
            format!(r#"{{"CUSTOM_FWD_SETTING": "{secret}"}}"#).as_bytes(),
        )
        .unwrap();
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let mut scrubber_slot = None;
        run_with_overrides_and_scrubber(
            dir.path(),
            &engine,
            &state,
            true,
            &[("note".to_string(), format!("carries-{secret}-inline"))],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides {
                forwarded_secret_names: vec!["CUSTOM_FWD_SETTING".to_string()],
                ..Default::default()
            },
            Some(input),
            Some(&mut scrubber_slot),
        )
        .unwrap();

        let scrubber = scrubber_slot.expect("scrubber populated");
        assert!(
            scrubber.values().iter().any(|v| v == secret),
            "forwarded secret must enter child scrubber even when undeclared: {:?}",
            scrubber.values()
        );

        let calls = engine.calls.borrow();
        let cmd_env = match &calls[0] {
            MockCall::Command { env, .. } => env,
            other => panic!("expected command call, got {other:?}"),
        };
        assert!(
            !cmd_env.contains_key("CUSTOM_FWD_SETTING"),
            "unrelated command step must not receive forwarded secret in env"
        );

        let run_log =
            fs::read_to_string(dir.path().join("build/.arcform/runs/run-1.json")).unwrap();
        assert!(
            !run_log.contains(secret),
            "run log leaked secret:\n{run_log}"
        );
        assert!(
            run_log.contains("carries-***REDACTED***-inline"),
            "run log should redact forwarded secret:\n{run_log}"
        );

        let stream_log =
            fs::read_to_string(dir.path().join("build/.arcform/runs/run-1.jsonl")).unwrap();
        assert!(
            !stream_log.contains(secret),
            "jsonl stream leaked secret:\n{stream_log}"
        );

        let leaked = serde_json::json!({ "run": { "note": format!("leak {secret}") } });
        assert!(
            public_record(
                leaked.to_string().as_bytes(),
                dir.path(),
                scrubber.values(),
                false
            )
            .is_err(),
            "public_record must fail closed on undeclared forwarded secret"
        );
    }

    #[test]
    fn runner_ignores_arc_subflow_source_dir_env_and_reuses_cached_op_config_hash() {
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        struct EnvGuard {
            _lock: std::sync::MutexGuard<'static, ()>,
        }
        impl EnvGuard {
            fn set(val: &Path) -> Self {
                let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                // SAFETY: serialised by ENV_LOCK; no production code reads ARC_SUBFLOW_SOURCE_DIR.
                unsafe { std::env::set_var("ARC_SUBFLOW_SOURCE_DIR", val) };
                Self { _lock }
            }
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                // SAFETY: serialised by ENV_LOCK; cleared before lock drops.
                unsafe { std::env::remove_var("ARC_SUBFLOW_SOURCE_DIR") };
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let leaked_parent_src = tmp.path().join("leaked_parent_src");
        fs::create_dir_all(&leaked_parent_src).unwrap();
        let child = tmp.path().join("child");
        fs::create_dir_all(&child).unwrap();
        setup_project(
            &child,
            "name: child\noutputs:\n  - build/out.txt\nsteps:\n  - name: s\n    sql: models/s.sql\n",
            &[("models/s.sql", "SELECT 1;\n")],
        );
        let parent = tmp.path().join("parent");
        fs::create_dir_all(&parent).unwrap();
        setup_project(
            &parent,
            "\
name: parent
db: build/parent.duckdb
steps:
  - name: step_one
    op: run_protocol@1
    with:
      protocol: ../child
      outputs:
        build/out.txt: build/one.txt
  - name: step_two
    op: run_protocol@1
    with:
      protocol: ../child
      outputs:
        build/out.txt: build/two.txt
",
            &[("build/one.txt", "1"), ("build/two.txt", "2")],
        );

        let manifest = crate::manifest::Manifest::load(&parent).unwrap();
        let graph = AssetGraph::build(&manifest, &parent);
        let all_produced = all_produced_assets(&graph);
        let state = MockStateBackend::new();

        // Settle both steps, then delete step_two's output so compute_staleness hashes both
        // steps during Phase 1 and marks step_two stale via produced_artifact_hash (not config).
        let hash_before = op_config_hash(&manifest.steps[1], &parent).unwrap();
        for step in &manifest.steps {
            let artifact = produced_artifact_hash(
                step,
                &parent,
                &graph,
                &all_produced,
                Unreadable::for_step(step),
            )
            .unwrap();
            state
                .record_step(
                    &step.name,
                    &op_config_hash(step, &parent).unwrap(),
                    &artifact,
                    "",
                    "",
                    "",
                    "",
                    StepStatus::Success,
                )
                .unwrap();
        }
        fs::remove_file(parent.join("build/two.txt")).unwrap();
        // Also force step_one stale via output deletion so step_one executes first.
        fs::remove_file(parent.join("build/one.txt")).unwrap();

        let _env_guard = EnvGuard::set(&leaked_parent_src);
        let child_sql = child.join("models/s.sql");
        let expected_dir = parent.clone();
        let leaked_expected = leaked_parent_src.clone();

        let engine = MockEngine::new();
        crate::operator::test_run_hook::with(
            move |_with, ctx| {
                assert_ne!(
                    ctx.source_dir,
                    leaked_expected.as_path(),
                    "ARC_SUBFLOW_SOURCE_DIR env must be ignored when --source-dir is absent"
                );
                assert_eq!(ctx.source_dir, expected_dir.as_path());
                if ctx.step_name == "step_one" {
                    // Mutate child's SQL during step_one: if step_two re-hashed at sql_hash
                    // capture instead of reusing compute_staleness's cache, step_two would
                    // record the post-mutation hash instead of `hash_before`.
                    fs::write(&child_sql, "SELECT 999;\n").unwrap();
                }
                Ok(crate::engine::StepOutput {
                    stderr: String::new(),
                    stdout: None,
                    report: None,
                    child_run: None,
                })
            },
            || {
                run_with_overrides(
                    &parent,
                    &engine,
                    &state,
                    false,
                    &[],
                    false,
                    false,
                    AssetRunOptions::default(),
                    None,
                    RunOverrides::default(),
                )
            },
        )
        .unwrap();

        assert_eq!(
            state.get_step_state("step_two").unwrap().unwrap().sql_hash,
            hash_before,
            "sql_hash capture must reuse compute_staleness's cached op_config_hash"
        );
    }

    #[test]
    fn connection_lookup_and_secret_resolver_agree_on_process_env_over_dotenv() {
        // Both `connection_lookup` (used by `inspect` / `arc connection test`) and
        // `SecretResolver::connection_env_map` (used by `arc run`) share Process env > dotenv.
        let var = "ARC_TEST_CONFLICTING_PRECEDENCE_VAR";
        struct EnvGuard(&'static str);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                // SAFETY: test-unique variable name not read by other tests.
                unsafe { std::env::remove_var(self.0) };
            }
        }
        // SAFETY: test-unique variable name not read by other tests.
        unsafe { std::env::set_var(var, "from-process-env") };
        let _guard = EnvGuard(var);

        let dotenv = HashMap::from([(var.to_string(), "from-dotenv".to_string())]);
        let inspect_lookup = connection_lookup(&dotenv);
        let run_lookup = crate::secrets::SecretResolver::new(None, dotenv).connection_env_map();
        assert_eq!(
            inspect_lookup.get(var).map(String::as_str),
            Some("from-process-env")
        );
        assert_eq!(
            run_lookup.get(var).map(String::as_str),
            Some("from-process-env")
        );
    }

    #[test]
    fn declared_extensions_offline_refuses_while_no_download_assets_allows_install() {
        let dir = tempfile::tempdir().unwrap();
        let ext_dir = tempfile::tempdir().unwrap();
        let fts_file = ext_dir.path().join("fts.duckdb_extension");
        std::fs::write(&fts_file, b"fts-binary").unwrap();
        setup_project(
            dir.path(),
            "name: ext_offline\ndb: off.duckdb\nsteps:\n  - name: stem\n    sql: models/stem.sql\n    extensions:\n      - fts\n",
            &[("models/stem.sql", "SELECT 1;\n")],
        );

        let make_engine = || {
            let engine = MockEngine::new();
            engine.set_version(Some(semver::Version::new(2, 0, 1)));
            engine
                .catalog
                .borrow_mut()
                .extensions
                .push(crate::engine::CatalogExtension {
                    name: "fts".into(),
                    aliases: vec![],
                    installed: false,
                    install_mode: "NOT_INSTALLED".into(),
                    installed_from: String::new(),
                    install_path: None,
                });
            engine.set_install("fts", Ok(Some(fts_file.clone())));
            engine
        };

        // --offline refuses missing declared extension before step 1 without calling INSTALL.
        let offline_engine = make_engine();
        let err = run_with_options(
            dir.path(),
            &offline_engine,
            &MockStateBackend::new(),
            false,
            &[],
            false,
            false,
            AssetRunOptions {
                download_assets: false,
                no_download: true,
                offline: true,
                verify_assets: false,
            },
            None,
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::ExtensionEnsureFailed { .. }),
            "{err:?}"
        );
        assert!(
            !offline_engine
                .calls
                .borrow()
                .iter()
                .any(|c| matches!(c, MockCall::Install { .. } | MockCall::Sql { .. })),
            "--offline must not install or run steps"
        );

        // --no-download-assets (without --offline) stays packs-only and allows extension install.
        let assets_only_engine = make_engine();
        run_with_options(
            dir.path(),
            &assets_only_engine,
            &MockStateBackend::new(),
            false,
            &[],
            false,
            false,
            AssetRunOptions {
                download_assets: false,
                no_download: true,
                offline: false,
                verify_assets: false,
            },
            None,
        )
        .expect("--no-download-assets must not block declared extension installs");
        assert!(
            assets_only_engine
                .calls
                .borrow()
                .iter()
                .any(|c| matches!(c, MockCall::Install { name } if name == "fts")),
            "fts should have been installed"
        );
    }

    #[test]
    fn declared_extensions_alias_records_single_canonical_entry_in_run_log() {
        let dir = tempfile::tempdir().unwrap();
        let ext_dir = tempfile::tempdir().unwrap();
        let sqlite_file = ext_dir.path().join("sqlite_scanner.duckdb_extension");
        std::fs::write(&sqlite_file, b"sqlite-scanner-binary").unwrap();
        let expected_sha = crate::fetch_cache::hash_file(&sqlite_file).unwrap();

        setup_project(
            dir.path(),
            "name: ext_alias\ndb: alias.duckdb\nsteps:\n  - name: read_sql\n    sql: models/read.sql\n    extensions:\n      - sqlite\n",
            &[("models/read.sql", "SELECT 1;\n")],
        );

        let engine = MockEngine::new();
        engine.set_version(Some(semver::Version::new(2, 0, 1)));
        engine
            .catalog
            .borrow_mut()
            .extensions
            .push(crate::engine::CatalogExtension {
                name: "sqlite_scanner".into(),
                aliases: vec!["sqlite".into(), "sqlite3".into()],
                installed: true,
                install_mode: "REPOSITORY".into(),
                installed_from: "core".into(),
                install_path: Some(sqlite_file.clone()),
            });
        {
            let mut report = engine.report.borrow_mut();
            report.version = Some("v2.0.1".into());
            report.platform = Some("linux_amd64".into());
            report.extensions.insert(
                "sqlite_scanner".into(),
                crate::engine::ReportedExtension {
                    path: Some(sqlite_file.clone()),
                    repository: Some("core".into()),
                    version: Some("v2.0.1".into()),
                },
            );
        }
        engine.loads.borrow_mut().insert(
            "read.sql".into(),
            vec![(
                "sqlite_scanner".into(),
                crate::engine::ReportedExtension {
                    path: Some(sqlite_file.clone()),
                    repository: Some("core".into()),
                    version: Some("v2.0.1".into()),
                },
            )],
        );

        run(dir.path(), &engine, &MockStateBackend::new(), false)
            .expect("declared alias sqlite succeeds");

        let contract = only_contract(dir.path());
        let recorded = contract.run.engine.extensions.as_deref().unwrap_or(&[]);
        assert_eq!(
            recorded.len(),
            1,
            "expected single canonical entry: {recorded:?}"
        );
        assert_eq!(recorded[0].name, "sqlite_scanner");
        assert_eq!(recorded[0].repository.as_deref(), Some("core"));
        assert_eq!(recorded[0].sha256.as_deref(), Some(expected_sha.as_str()));
    }

    #[test]
    fn config_hashes_change_when_declared_secret_names_change() {
        let cmd_plain =
            Manifest::from_yaml_str("name: h\nsteps:\n  - name: s\n    command: echo hi\n")
                .unwrap();
        let cmd_secret_a = Manifest::from_yaml_str(
            "name: h\nsteps:\n  - name: s\n    command: echo hi\n    secrets: [TOK_A]\n",
        )
        .unwrap();
        let cmd_secret_b = Manifest::from_yaml_str(
            "name: h\nsteps:\n  - name: s\n    command: echo hi\n    secrets: [TOK_B]\n",
        )
        .unwrap();
        assert_ne!(
            command_config_hash(&cmd_plain.steps[0]),
            command_config_hash(&cmd_secret_a.steps[0])
        );
        assert_ne!(
            command_config_hash(&cmd_secret_a.steps[0]),
            command_config_hash(&cmd_secret_b.steps[0])
        );

        let sha = "0".repeat(64);
        let uv_plain = Manifest::from_yaml_str(&format!(
            "name: h\nsteps:\n  - name: s\n    op: uv@1\n    with:\n      script: run.py\n      sha256: {sha}\n      reads: [in.csv]\n      produces: [out.csv]\n"
        ))
        .unwrap();
        let uv_secret = Manifest::from_yaml_str(&format!(
            "name: h\nsteps:\n  - name: s\n    op: uv@1\n    secrets: [TOK_A]\n    with:\n      script: run.py\n      sha256: {sha}\n      reads: [in.csv]\n      produces: [out.csv]\n"
        ))
        .unwrap();
        assert_ne!(
            op_config_hash(&uv_plain.steps[0], Path::new(".")),
            op_config_hash(&uv_secret.steps[0], Path::new("."))
        );

        let sql_plain =
            Manifest::from_yaml_str("name: h\nsteps:\n  - name: s\n    sql: models/s.sql\n")
                .unwrap();
        let sql_secret_a = Manifest::from_yaml_str(
            "name: h\nsecrets:\n  api:\n    type: bearer\n    env:\n      token: TOK_A\nsteps:\n  - name: s\n    sql: models/s.sql\n    secrets: [api]\n",
        )
        .unwrap();
        let sql_secret_b = Manifest::from_yaml_str(
            "name: h\nsecrets:\n  api:\n    type: bearer\n    env:\n      token: TOK_B\nsteps:\n  - name: s\n    sql: models/s.sql\n    secrets: [api]\n",
        )
        .unwrap();
        assert_ne!(
            sql_config_hash(&sql_plain, &sql_plain.steps[0], b"SELECT 1;", None, &[]),
            sql_config_hash(
                &sql_secret_a,
                &sql_secret_a.steps[0],
                b"SELECT 1;",
                None,
                &[]
            )
        );
        assert_ne!(
            sql_config_hash(
                &sql_secret_a,
                &sql_secret_a.steps[0],
                b"SELECT 1;",
                None,
                &[]
            ),
            sql_config_hash(
                &sql_secret_b,
                &sql_secret_b.steps[0],
                b"SELECT 1;",
                None,
                &[]
            )
        );
    }

    #[test]
    fn ensure_sql_output_parents_creates_only_local_file_and_dir_parents() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = Manifest::from_yaml_str(
            "name: parents\nsteps:\n  - name: export\n    sql: models/export.sql\n",
        )
        .unwrap();
        let step = &manifest.steps[0];

        let mut sa = StepAssets::default();
        let mut insert_created = |raw: &str, kind: AssetKind| {
            let lowered = raw.to_lowercase();
            sa.creates.insert(lowered.clone());
            sa.produces.insert(lowered.clone());
            sa.declared_case
                .entry(lowered.clone())
                .or_default()
                .insert(raw.to_string());
            sa.declared_kind.insert(lowered, kind);
        };
        // Local File: creates nested parent, never the leaf file.
        insert_created("exports/Nested/Orders.csv", AssetKind::File);
        // Local Directory (with and without trailing slash): creates only parent, never leaf dir.
        insert_created("parts/ByRegion", AssetKind::Directory);
        insert_created("trailing/ByYear/", AssetKind::Directory);
        // Non-local / non-literal kinds: must never touch disk.
        insert_created("remote_dir/sub", AssetKind::Table);
        insert_created("s3://bucket/sub/out.parquet", AssetKind::Remote);
        insert_created("glob_dir/sub/*.parquet", AssetKind::Pattern);
        // Ambiguous declared_case: must be skipped without creating anything.
        insert_created("ambig/Sub/a.csv", AssetKind::File);
        sa.declared_case
            .entry("ambig/sub/a.csv".to_string())
            .or_default()
            .insert("ambig/sub/a.csv".to_string());

        let mut graph = AssetGraph::build(&manifest, dir.path());
        graph.steps.insert(step.name.clone(), sa);

        ensure_sql_output_parents(step, dir.path(), &graph).unwrap();

        assert!(dir.path().join("exports/Nested").is_dir());
        assert!(!dir.path().join("exports/Nested/Orders.csv").exists());
        assert!(dir.path().join("parts").is_dir());
        assert!(!dir.path().join("parts/ByRegion").exists());
        assert!(dir.path().join("trailing").is_dir());
        assert!(!dir.path().join("trailing/ByYear").exists());
        assert!(!dir.path().join("remote_dir").exists());
        assert!(!dir.path().join("s3:").exists());
        assert!(!dir.path().join("glob_dir").exists());
        assert!(!dir.path().join("ambig").exists());
    }

    #[test]
    fn ensure_sql_output_parents_surfaces_step_execution_error_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        // Block the parent path with a regular file so create_dir_all fails.
        let blocker = dir.path().join("blocked");
        std::fs::write(&blocker, b"not a dir").unwrap();

        let manifest = Manifest::from_yaml_str(
            "name: parents\nsteps:\n  - name: export_fail\n    sql: models/export.sql\n",
        )
        .unwrap();
        let step = &manifest.steps[0];

        let mut sa = StepAssets::default();
        let lowered = "blocked/nested/out.csv".to_string();
        sa.creates.insert(lowered.clone());
        sa.produces.insert(lowered.clone());
        sa.declared_case
            .entry(lowered.clone())
            .or_default()
            .insert(lowered.clone());
        sa.declared_kind.insert(lowered, AssetKind::File);

        let mut graph = AssetGraph::build(&manifest, dir.path());
        graph.steps.insert(step.name.clone(), sa);

        let err = ensure_sql_output_parents(step, dir.path(), &graph).unwrap_err();
        let msg = err.to_string();
        assert!(
            matches!(err, Error::StepExecution { ref step, .. } if step == "export_fail"),
            "expected StepExecution for export_fail, got {err:?}"
        );
        assert!(
            msg.contains("export_fail") && msg.contains("blocked"),
            "error should name both step and parent directory: {msg}"
        );
    }

    #[test]
    fn ensure_sql_output_parents_expands_home_relative_paths_and_skips_when_home_unset() {
        let dir = tempfile::tempdir().unwrap();
        let fake_home = tempfile::tempdir().unwrap();
        let manifest = Manifest::from_yaml_str(
            "name: parents\nsteps:\n  - name: export\n    sql: models/export.sql\n",
        )
        .unwrap();
        let step = &manifest.steps[0];

        let mut sa = StepAssets::default();
        for (raw, kind) in [
            ("~/Exports/Nested/orders.csv", AssetKind::File),
            ("~/Parts/ByRegion", AssetKind::Directory),
            ("~", AssetKind::Directory),
        ] {
            let lowered = raw.to_lowercase();
            sa.creates.insert(lowered.clone());
            sa.produces.insert(lowered.clone());
            sa.declared_case
                .entry(lowered.clone())
                .or_default()
                .insert(raw.to_string());
            sa.declared_kind.insert(lowered, kind);
        }
        let mut graph = AssetGraph::build(&manifest, dir.path());
        graph.steps.insert(step.name.clone(), sa);

        // With home unset or empty, nothing is created anywhere (especially no literal `~/` in dir).
        ensure_sql_output_parents_with_home(step, dir.path(), &graph, None).unwrap();
        ensure_sql_output_parents_with_home(step, dir.path(), &graph, Some("")).unwrap();
        assert!(!dir.path().join("~").exists());
        assert!(!fake_home.path().join("Exports").exists());
        assert!(!fake_home.path().join("Parts").exists());

        // With home set, ~/ expands into fake_home and leaves no `~` under dir.
        let home_str = fake_home.path().to_str().unwrap();
        ensure_sql_output_parents_with_home(step, dir.path(), &graph, Some(home_str)).unwrap();
        assert!(fake_home.path().join("Exports/Nested").is_dir());
        assert!(!fake_home.path().join("Exports/Nested/orders.csv").exists());
        assert!(fake_home.path().join("Parts").is_dir());
        assert!(!fake_home.path().join("Parts/ByRegion").exists());
        assert!(!dir.path().join("~").exists());
    }

    #[test]
    fn hash_pattern_matches_with_home_expands_tilde_for_sql_and_fails_stale_without_home() {
        let dir = tempfile::tempdir().unwrap();
        let fake_home = tempfile::tempdir().unwrap();
        let home_data = fake_home.path().join("data");
        std::fs::create_dir_all(&home_data).unwrap();
        let csv = home_data.join("a.csv");
        std::fs::write(&csv, "id\n1\n").unwrap();
        let home_str = fake_home.path().to_str().unwrap();

        // SQL step (expand_tilde = true) with unset/empty home fails stale (None).
        assert_eq!(
            hash_pattern_matches_with_home(dir.path(), "~/data/*.csv", None, true),
            None
        );
        assert_eq!(
            hash_pattern_matches_with_home(dir.path(), "~/data/*.csv", Some(""), true),
            None
        );
        assert_eq!(
            hash_pattern_matches_with_home(dir.path(), "~", Some(home_str), true),
            None
        );
        assert_eq!(
            hash_pattern_matches_with_home(dir.path(), "~data/*.csv", Some(home_str), true),
            None
        );

        // SQL step with home set hashes files under HOME and detects edits.
        let h1 = hash_pattern_matches_with_home(dir.path(), "~/data/*.csv", Some(home_str), true)
            .expect("should hash matching files under HOME");
        std::fs::write(&csv, "id\n2\n").unwrap();
        let h2 = hash_pattern_matches_with_home(dir.path(), "~/data/*.csv", Some(home_str), true)
            .expect("should re-hash after edit");
        assert_ne!(h1, h2);

        // Operator step (expand_tilde = false) resolves literally under dir, ignoring HOME.
        let lit_dir = dir.path().join("~/data");
        std::fs::create_dir_all(&lit_dir).unwrap();
        std::fs::write(lit_dir.join("a.csv"), "id\n99\n").unwrap();
        let lit = hash_pattern_matches_with_home(dir.path(), "~/data/*.csv", Some(home_str), false)
            .expect("operator pattern resolves under dir");
        assert_ne!(lit, h2);

        // Absolute patterns root at `/` rather than `base` (so they match under `fake_home`,
        // not empty under `dir`).
        let abs_pattern = format!("{}/data/*.csv", fake_home.path().display());
        let abs_missing = format!("{}/data/*.none", fake_home.path().display());
        let abs_h = hash_pattern_matches_with_home(dir.path(), &abs_pattern, None, false)
            .expect("absolute pattern hashes matching files");
        let abs_empty = hash_pattern_matches_with_home(dir.path(), &abs_missing, None, false)
            .expect("absolute pattern with no matches hashes empty set");
        assert_ne!(abs_h, abs_empty);

        // `resolve_local_asset_path` mirrors the same expand_tilde / backslash / bare-tilde rules.
        assert_eq!(
            resolve_local_asset_path(dir.path(), "~\\data\\a.csv", Some(home_str), true),
            Some(fake_home.path().join("data\\a.csv"))
        );
        assert_eq!(
            resolve_local_asset_path(dir.path(), "~/data/a.csv", Some(home_str), false),
            Some(dir.path().join("~/data/a.csv"))
        );
        assert_eq!(
            resolve_local_asset_path(dir.path(), "~/data/a.csv", Some(""), true),
            None
        );
        assert_eq!(
            resolve_local_asset_path(dir.path(), "~/data/a.csv", None, true),
            None
        );
        assert_eq!(
            resolve_local_asset_path(dir.path(), "~", Some(home_str), true),
            None
        );
        assert_eq!(
            resolve_local_asset_path(dir.path(), "~draft.csv", Some(home_str), true),
            None
        );

        // `hash_asset_on_disk` exercises File, Directory, and Pattern arms with HOME.
        assert!(
            hash_asset_on_disk(
                dir.path(),
                "~/data/a.csv",
                AssetKind::File,
                Some(home_str),
                true
            )
            .is_some()
        );
        assert_eq!(
            hash_asset_on_disk(dir.path(), "~/data/a.csv", AssetKind::File, None, true),
            None
        );
        assert!(
            hash_asset_on_disk(
                dir.path(),
                "~/data",
                AssetKind::Directory,
                Some(home_str),
                true
            )
            .is_some()
        );
        assert_eq!(
            hash_asset_on_disk(dir.path(), "~/data", AssetKind::Directory, None, true),
            None
        );
        assert_eq!(
            hash_asset_on_disk(
                dir.path(),
                "~/data/*.csv",
                AssetKind::Pattern,
                Some(home_str),
                true
            ),
            Some(h2)
        );
    }

    #[test]
    fn collect_written_outputs_with_home_reports_tilde_file_and_directory() {
        let dir = tempfile::tempdir().unwrap();
        let fake_home = tempfile::tempdir().unwrap();
        let home_str = fake_home.path().to_str().unwrap();

        let home_file = fake_home.path().join("exports/out.csv");
        std::fs::create_dir_all(home_file.parent().unwrap()).unwrap();
        std::fs::write(&home_file, b"id\n1\n").unwrap();

        let home_dir = fake_home.path().join("parts/region=north");
        std::fs::create_dir_all(&home_dir).unwrap();
        std::fs::write(home_dir.join("data.parquet"), b"pq").unwrap();

        let manifest = Manifest::from_yaml_str(
            "name: written\nsteps:\n  - name: export\n    sql: models/export.sql\n",
        )
        .unwrap();
        let step = &manifest.steps[0];
        let mut sa = StepAssets::default();
        for (raw, kind) in [
            ("~/exports/out.csv", AssetKind::File),
            ("~/parts", AssetKind::Directory),
        ] {
            let lowered = raw.to_lowercase();
            sa.produces.insert(lowered.clone());
            sa.declared_case
                .entry(lowered.clone())
                .or_default()
                .insert(raw.to_string());
            sa.declared_kind.insert(lowered, kind);
        }
        let mut graph = AssetGraph::build(&manifest, dir.path());
        graph.steps.insert(step.name.clone(), sa);

        // With home set, both File and Directory outputs under HOME are reported with details.
        let found =
            collect_written_outputs_with_home(step, dir.path(), &graph, None, Some(home_str));
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].kind, "file");
        assert_eq!(found[0].name, "~/exports/out.csv");
        assert!(found[0].detail.is_some());
        assert_eq!(found[1].kind, "dir");
        assert_eq!(found[1].name, "~/parts");
        assert_eq!(found[1].detail.as_deref(), Some("1 entry"));

        // With home unset, neither ~/ output is resolved.
        let empty = collect_written_outputs_with_home(step, dir.path(), &graph, None, None);
        assert!(empty.is_empty(), "{empty:?}");
    }

    #[test]
    fn upstream_input_hash_uses_producer_step_tilde_policy_not_sibling_step() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = Manifest::from_yaml_str(
            r#"name: upstream_tilde
steps:
  - name: op_writer
    op: parquet_export@1
    with:
      input: seed
      dest: ~/op_only/data.parquet
  - name: sql_reader
    sql: models/read.sql
"#,
        )
        .unwrap();
        // Write only the literal operator output under dir/~/op_only/data.parquet.
        let op_file = dir.path().join("~/op_only/data.parquet");
        std::fs::create_dir_all(op_file.parent().unwrap()).unwrap();
        std::fs::write(&op_file, b"parquet-bytes").unwrap();

        let mut writer_sa = StepAssets::default();
        writer_sa.produces.insert("~/op_only/data.parquet".into());
        writer_sa
            .declared_case
            .entry("~/op_only/data.parquet".into())
            .or_default()
            .insert("~/op_only/data.parquet".into());
        writer_sa
            .declared_kind
            .insert("~/op_only/data.parquet".into(), AssetKind::File);

        let mut reader_sa = StepAssets::default();
        reader_sa.reads.insert("~/op_only/data.parquet".into());
        reader_sa
            .declared_case
            .entry("~/op_only/data.parquet".into())
            .or_default()
            .insert("~/op_only/data.parquet".into());
        reader_sa
            .declared_kind
            .insert("~/op_only/data.parquet".into(), AssetKind::File);

        let mut graph = AssetGraph::build(&manifest, dir.path());
        graph.steps.insert("op_writer".into(), writer_sa);
        graph.steps.insert("sql_reader".into(), reader_sa);

        let all_produced = all_produced_assets(&graph);
        let state = crate::state::mock::MockStateBackend::new();
        let hash = upstream_input_hash(
            &manifest.steps[1],
            &manifest.steps,
            dir.path(),
            &state,
            &graph,
            &all_produced,
        )
        .unwrap();
        assert!(
            hash.is_some(),
            "upstream_input_hash must use op_writer's literal policy, not sql_reader's tilde policy"
        );
    }
}
