use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use indexmap::IndexMap;

use crate::asset::AssetGraph;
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
use crate::remote_freshness;
use crate::state::{RanWith, SkipReason, StateBackend, StepStatus};
use crate::terminal::{self, VerbTone};

mod run_log;
mod staleness;

use run_log::step_error_text;
#[cfg(feature = "http-fetch")]
use run_log::upload_run_logs;
use staleness::{
    ProtocolAssets, StalenessInputs, Unreadable, all_produced_assets, always_runs, captured_hash,
    command_config_hash, compute_staleness, connection_descriptors, missing_declared_produces,
    op_config_hash, produced_artifact_hash, sql_config_hash, step_can_skip, step_param_fingerprint,
    step_remote_assets, upstream_input_hash, upstream_unchanged, with_captures, would_run_with,
};
pub(crate) use staleness::{
    WouldRun, component_matches, drop_hidden_matches, expand_pattern, would_run,
};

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

/// What a run gives each step and hook it executes: the Protocol, the engine, the session its
/// connections share, and how secrets are resolved, stripped and scrubbed.
#[derive(Clone, Copy)]
struct StepContext<'a> {
    manifest: &'a Manifest,
    engine: &'a dyn Engine,
    session: &'a ConnectionSession,
    resolver: &'a crate::secrets::SecretResolver,
    strip_env: &'a std::collections::BTreeSet<String>,
    scrubber: &'a crate::secrets::SecretScrubber,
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
    fn for_step(
        step: &'a crate::manifest::Step,
        context: &StepContext<'a>,
        extensions: &mut ExtensionRecheck,
    ) -> Result<Self> {
        let &StepContext {
            manifest,
            engine,
            session,
            resolver,
            strip_env: strip_env_vars,
            scrubber,
        } = context;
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

/// What a lifecycle hook runs with: `env` is the run's environment, with whatever the hook's
/// slot adds to it.
struct HookRun<'a> {
    context: StepContext<'a>,
    db_path: &'a Path,
    dir: &'a Path,
    env: &'a HashMap<String, String>,
}

/// Execute the lifecycle hook in `slot`.
///
/// Hooks use the Engine's execute paths (SQL or command) with the given env vars. A SQL
/// hook's file is checked again just before it runs, as a SQL step's is.
/// Returns Ok on success, Err on failure.
fn execute_hook(
    slot: &str,
    hook: &crate::manifest::Step,
    run: &HookRun,
    extensions: &mut ExtensionRecheck,
) -> Result<()> {
    let &HookRun {
        context,
        db_path,
        dir,
        env,
    } = run;
    let StepContext {
        engine,
        resolver,
        strip_env,
        scrubber,
        ..
    } = context;
    if let Some(source) = ProtocolSql::hook(slot, hook, dir) {
        let prepared = check_and_prepare(extensions, engine, &source)?;
        let step_session = StepSqlSession::for_step(hook, &context, extensions)?;
        execute_prepared_sql(
            &SqlRun {
                engine,
                db_path,
                source: &source,
                env,
                timeout: None,
                extra: step_session.extra(),
            },
            &prepared,
            extensions,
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

/// One SQL file as a step or hook runs it: where, with which environment and time limit, and
/// with what of its session.
struct SqlRun<'a> {
    engine: &'a dyn Engine,
    db_path: &'a Path,
    source: &'a ProtocolSql,
    env: &'a HashMap<String, String>,
    timeout: Option<Duration>,
    extra: SqlExecutionExtra<'a>,
}

/// The check or measure step a query belongs to, and what the query can read besides the
/// database: this run's measures so far and earlier runs'.
struct StepQuery<'a> {
    step: &'a crate::manifest::Step,
    dir: &'a Path,
    manifest: &'a Manifest,
    local_catalog: &'a str,
    measures: &'a IndexMap<String, Option<f64>>,
    history: &'a [check::HistoryRow],
}

/// Run a check or measure step's one query: its file checked again as a SQL step's is, then
/// `run` given the query and what it runs with, inside arc's wrapper.
fn run_step_query<T>(
    sql: &SqlRun,
    of: &StepQuery,
    extensions: &mut ExtensionRecheck,
    run: impl FnOnce(&check::CheckQuery, &mut check::QueryContext) -> Result<T>,
) -> Result<T> {
    let &SqlRun {
        engine,
        db_path,
        source,
        env,
        timeout,
        extra,
    } = sql;
    let &StepQuery {
        step,
        dir,
        manifest,
        local_catalog,
        measures,
        history,
    } = of;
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
fn execute_prepared_sql(
    run: &SqlRun,
    prepared: &PreparedSql,
    extensions: &mut ExtensionRecheck,
) -> Result<StepOutput> {
    let &SqlRun {
        engine,
        db_path,
        source,
        env,
        timeout,
        extra,
    } = run;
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
    for step in manifest.top_level_steps() {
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
    for step in manifest.leaves() {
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
    run_with_request(
        dir,
        engine,
        state,
        RunRequest {
            force,
            cli_params,
            publish,
            ..Default::default()
        },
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

/// What one run is asked to do: `arc run`'s flags, and what a caller inside arc adds. The
/// default is `arc run` with no flags.
#[derive(Default)]
pub(crate) struct RunRequest<'a> {
    /// `--force`: every step runs.
    pub force: bool,
    /// `--param`, each a name and its value.
    pub cli_params: &'a [(String, String)],
    /// `--publish`.
    pub publish: bool,
    /// `--fail-on-warn`, under which a run whose checks warned fails with
    /// [`Error::ChecksWarned`] once everything else is done, its record still saying
    /// `success`.
    pub fail_on_warn: bool,
    /// Whether the run may download the local asset packs its steps need.
    pub assets: AssetRunOptions,
    /// `--target`: the run reads that target's dotenv files, parameter values and database,
    /// and publishes as `--publish` does when the target requires it.
    pub target: Option<&'a str>,
    /// Declared inputs, `--no-publish`, `--no-notify`, `--source-dir` and `--db`.
    pub overrides: RunOverrides,
    /// The explicit secrets channel (`--secrets-stdin` or `--secrets-file`).
    pub secrets_input: Option<crate::secrets::SecretInput>,
    /// Where the run leaves its scrubber, for a caller that prints the run's error.
    pub scrubber_out: Option<&'a mut Option<crate::secrets::SecretScrubber>>,
}

/// Run a pipeline as `arc run` does.
pub(crate) fn run_with_request(
    dir: &Path,
    engine: &dyn Engine,
    state: &dyn StateBackend,
    request: RunRequest,
) -> Result<()> {
    let RunRequest {
        force,
        cli_params,
        publish,
        fail_on_warn,
        assets,
        target,
        overrides,
        secrets_input,
        mut scrubber_out,
    } = request;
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
    if manifest.top_level_steps().is_empty() {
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
    crate::block::refuse_publishing_sql(&manifest, &asset_graph)?;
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

    // A block or a wait is read and checked, and not run yet. Refused here, after each
    // check above has had its say and before anything is initialised, so the refusal
    // leaves no run behind.
    crate::block::refuse_unbuilt(&manifest)?;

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
        let step_order: Vec<String> = manifest
            .top_level_steps()
            .iter()
            .map(|s| s.name.clone())
            .collect();
        asset_graph.validate_order(&step_order)?;
    }

    // Determine which steps are stale, and — for the fresh ones — the typed reason
    // they can be skipped (recorded per step in the contract).
    let staleness = compute_staleness(&StalenessInputs {
        protocol: ProtocolAssets {
            manifest: &manifest,
            dir,
            source_dir: &effective_source_dir,
            state,
            asset_graph: &asset_graph,
            all_produced: &all_produced,
        },
        force,
        env: Some(&env_map),
        strip_env: &all_declared_secret_vars,
        secret_resolver: Some(&secret_resolver),
        resolved_params: &resolved_params,
        packs: &pack_plan,
    })
    .map_err(|e| scrubber.scrub_error(e))?;

    // The steps this run will start: a stale step that publishes is left out of a run
    // that may not publish, so it needs neither its secrets nor its packs.
    let will_run: std::collections::HashSet<String> = if overrides.no_publish {
        manifest
            .top_level_steps()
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
        .top_level_steps()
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
        let hook_run = HookRun {
            context: StepContext {
                manifest: &manifest,
                engine,
                session: &session,
                resolver: &secret_resolver,
                strip_env: &all_declared_secret_vars,
                scrubber: &scrubber,
            },
            db_path: &db_path,
            dir,
            env: &env_map,
        };
        if let Err(e) = execute_hook("on_init", init_hook, &hook_run, &mut extensions) {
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
    // The hash of the value each step has captured in this run, by step name.
    let mut captured_hashes: HashMap<String, String> = HashMap::new();
    let step_loop_result: std::result::Result<(), Error> = (|| {
        if let Some(e) = init_error {
            return Err(e);
        }
        for step in manifest.top_level_steps() {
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
                        manifest.top_level_steps(),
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

                let context = StepContext {
                    manifest: &manifest,
                    engine,
                    session: &session,
                    resolver: &secret_resolver,
                    strip_env: &all_declared_secret_vars,
                    scrubber: &scrubber,
                };
                let result = if step.is_check()
                    && let Some(source) = ProtocolSql::step(step, dir)
                {
                    // The wrapper counts and samples the check's rows.
                    StepSqlSession::for_step(step, &context, &mut extensions)
                        .and_then(|step_session| {
                            run_step_query(
                                &SqlRun {
                                    engine,
                                    db_path: &db_path,
                                    source: &source,
                                    env: &env_map,
                                    timeout: step_timeout,
                                    extra: step_session.extra(),
                                },
                                &StepQuery {
                                    step,
                                    dir,
                                    manifest: &manifest,
                                    local_catalog: &local_catalog,
                                    measures: &run_measures,
                                    history: &run_history,
                                },
                                &mut extensions,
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
                    StepSqlSession::for_step(step, &context, &mut extensions)
                        .and_then(|step_session| {
                            run_step_query(
                                &SqlRun {
                                    engine,
                                    db_path: &db_path,
                                    source: &source,
                                    env: &env_map,
                                    timeout: step_timeout,
                                    extra: step_session.extra(),
                                },
                                &StepQuery {
                                    step,
                                    dir,
                                    manifest: &manifest,
                                    local_catalog: &local_catalog,
                                    measures: &run_measures,
                                    history: &run_history,
                                },
                                &mut extensions,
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
                        let step_session = StepSqlSession::for_step(step, &context, &mut extensions)?;
                        let sql_run = SqlRun {
                            engine,
                            db_path: &db_path,
                            source: &source,
                            env: &env_map,
                            timeout: step_timeout,
                            extra: step_session.extra(),
                        };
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
                            return execute_prepared_sql(&sql_run, &prepared, &mut extensions);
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
                        let result = execute_prepared_sql(&sql_run, &prepared, &mut extensions);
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
                        if step.output.is_some() {
                            let value = output.stdout.as_deref().unwrap_or_default();
                            captured_hashes
                                .insert(step.name.clone(), captured_hash(value, &scrubber));
                        }
                        let param_hash = with_captures(
                            step_param_fingerprint(step, dir, &manifest.params, &resolved_params),
                            step,
                            manifest.top_level_steps(),
                            dir,
                            &captured_hashes,
                        );
                        // What it read from upstream, for a later run's upstream re-run to
                        // compare against. A step with no skip path never needs it.
                        let input_hash = if step_can_skip(step) {
                            upstream_input_hash(
                                step,
                                manifest.top_level_steps(),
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
                            RanWith {
                                sql_hash: recorded_sql_hash,
                                artifact_hash: &artifact_hash,
                                pack_hash: &pack_hash,
                                param_hash: &param_hash,
                                remote_state: &remote_state,
                                input_hash: &input_hash,
                            },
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
                            RanWith {
                                sql_hash: &sql_hash,
                                ..RanWith::default()
                            },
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
                    RanWith {
                        sql_hash: &sql_hash,
                        ..RanWith::default()
                    },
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
                let hook_run = HookRun {
                    context: StepContext {
                        manifest: &manifest,
                        engine,
                        session: &session,
                        resolver: &secret_resolver,
                        strip_env: &all_declared_secret_vars,
                        scrubber: &scrubber,
                    },
                    db_path: &db_path,
                    dir,
                    env: &env_map,
                };
                if let Err(e) = execute_hook("on_success", success_hook, &hook_run, &mut extensions)
                {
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
                let hook_run = HookRun {
                    context: StepContext {
                        manifest: &manifest,
                        engine,
                        session: &session,
                        resolver: &secret_resolver,
                        strip_env: &all_declared_secret_vars,
                        scrubber: &scrubber,
                    },
                    db_path: &db_path,
                    dir,
                    env: &failure_env,
                };
                if let Err(hook_err) =
                    execute_hook("on_failure", failure_hook, &hook_run, &mut extensions)
                {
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
    let should_run_exit = init_attempted || !manifest.top_level_steps().is_empty();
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
        let hook_run = HookRun {
            context: StepContext {
                manifest: &manifest,
                engine,
                session: &session,
                resolver: &secret_resolver,
                strip_env: &all_declared_secret_vars,
                scrubber: &scrubber,
            },
            db_path: &db_path,
            dir,
            env: &exit_env,
        };
        if let Err(exit_err) = execute_hook("on_exit", exit_hook, &hook_run, &mut extensions) {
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
        steps.extend(manifest.top_level_steps().iter().map(|s| s.name.clone()));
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
            Some(
                manifest
                    .top_level_steps()
                    .iter()
                    .map(|s| s.name.clone())
                    .collect(),
            )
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

#[cfg(all(test, feature = "http-fetch"))]
mod run_log_upload_tests;

#[cfg(test)]
mod tests;
