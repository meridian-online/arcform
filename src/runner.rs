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

mod block_run;
mod run_log;
mod staleness;
mod step_run;
mod wait_run;

#[cfg(feature = "http-fetch")]
use run_log::{correct_published_run_logs, published_contract, upload_run_logs};
use run_log::{public_notify_payload, step_error_text};
use staleness::{
    ExternalStalenessCache, ProtocolAssets, StalenessInputs, Unreadable, all_produced_assets,
    always_runs, captured_hash, command_config_hash, compute_staleness, connection_descriptors,
    downstream_for_step, missing_declared_produces, op_config_hash, produced_artifact_hash,
    sql_config_hash_with_needs, step_can_skip, step_param_fingerprint, step_remote_assets,
    upstream_inputs, upstream_unchanged, with_captures, would_run_with, would_run_with_plan,
};
pub(crate) use staleness::{
    WouldRun, component_matches, drop_hidden_matches, expand_pattern, pattern_matches, would_run,
};
use step_run::{Progress, StepRun, run_status};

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
/// a `command:` step, command hook, or `uv@1`, `bun@1` or `uvr@1` step, overlaying any
/// rotated values held by the run's session for those declared names.
fn env_with_step_secrets(
    base: &HashMap<String, String>,
    step_secrets: &[String],
    resolver: &crate::secrets::SecretResolver,
    replaced: Option<&std::collections::BTreeMap<String, String>>,
) -> HashMap<String, String> {
    let mut env = base.clone();
    for var in step_secrets {
        if let Some(val) = replaced
            .and_then(|map| map.get(var))
            .cloned()
            .or_else(|| resolver.resolve_value(var))
        {
            env.insert(var.clone(), val);
        }
    }
    env
}

/// What a run gives each step and hook it executes: the Protocol, the engine, and how
/// secrets are resolved, stripped and scrubbed.
#[derive(Clone, Copy)]
struct StepContext<'a> {
    manifest: &'a Manifest,
    engine: &'a dyn Engine,
    resolver: &'a crate::secrets::SecretResolver,
    strip_env: &'a std::collections::BTreeSet<String>,
    scrubber: &'a crate::secrets::SecretScrubber,
}

/// Combined connection prelude + per-step DuckDB `CREATE TEMP SECRET` prelude for one SQL
/// step, check, measure, or SQL hook.
struct StepSqlSession<'a> {
    prelude_sql: Option<String>,
    env_vars: std::collections::BTreeMap<String, String>,
    temp_files: Vec<crate::connection::PreludeTempFile>,
    secrets_to_scrub: Vec<String>,
    needs: Option<crate::connection::Needs>,
    strip_env_vars: &'a std::collections::BTreeSet<String>,
    scrubber: &'a crate::secrets::SecretScrubber,
    preload_extensions: &'a [String],
}

impl<'a> StepSqlSession<'a> {
    fn for_step(
        step: &'a crate::manifest::Step,
        sql_path: &Path,
        context: &StepContext<'a>,
        session: &mut ConnectionSession,
        extensions: &mut ExtensionRecheck,
    ) -> Result<Self> {
        let conn =
            session.for_step_sql(context.manifest, step, sql_path, context.engine, extensions)?;
        Self::with_connection(step, conn, context, extensions)
    }

    fn for_hook(
        hook: &'a crate::manifest::Step,
        sql_path: &Path,
        context: &StepContext<'a>,
        session: &mut ConnectionSession,
        extensions: &mut ExtensionRecheck,
    ) -> Result<Self> {
        let conn = session.for_hook_sql(context.manifest, sql_path, context.engine, extensions)?;
        Self::with_connection(hook, conn, context, extensions)
    }

    fn with_connection(
        step: &'a crate::manifest::Step,
        conn: StepConnectionPrelude,
        context: &StepContext<'a>,
        extensions: &mut ExtensionRecheck,
    ) -> Result<Self> {
        let &StepContext {
            manifest,
            engine,
            resolver,
            strip_env: strip_env_vars,
            scrubber,
        } = context;
        if step.secrets.is_empty() {
            return Ok(Self {
                prelude_sql: conn.prelude_sql,
                env_vars: conn.env_vars,
                temp_files: conn.temp_files,
                secrets_to_scrub: conn.secrets,
                needs: conn.needs,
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
        if let Some(conn_sql) = conn.prelude_sql {
            parts.push(conn_sql);
        }
        parts.extend(secret_prelude.install_statements);
        parts.extend(secret_prelude.secret_statements);

        let mut secrets_to_scrub = conn.secrets;
        for val in secret_prelude.secret_values {
            if !secrets_to_scrub.contains(&val) {
                secrets_to_scrub.push(val);
            }
        }

        Ok(Self {
            prelude_sql: (!parts.is_empty()).then(|| parts.join("\n")),
            env_vars: conn.env_vars,
            temp_files: conn.temp_files,
            secrets_to_scrub,
            needs: conn.needs,
            strip_env_vars,
            scrubber,
            preload_extensions: &step.extensions,
        })
    }

    fn extra(&self) -> SqlExecutionExtra<'_> {
        SqlExecutionExtra {
            prelude_sql: self.prelude_sql.as_deref(),
            env_vars: &self.env_vars,
            temp_files: &self.temp_files,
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
    offline: bool,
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
    session: &mut ConnectionSession,
    extensions: &mut ExtensionRecheck,
) -> Result<()> {
    let &HookRun {
        context,
        db_path,
        dir,
        env,
        offline,
    } = run;
    let StepContext {
        engine,
        resolver,
        strip_env,
        scrubber,
        ..
    } = context;
    if let Some(sql_path) = hook.sql.as_deref() {
        crate::protocol_files::checked_sql_path(dir, sql_path)?;
    }
    if let Some(source) = ProtocolSql::hook(slot, hook, dir) {
        let prepared = check_and_prepare(extensions, engine, &source)?;
        let step_session =
            StepSqlSession::for_hook(hook, &source.path, &context, session, extensions)?;
        let mut hook_notes = Vec::new();
        let prepared = step_run::rewrite_bigquery_views_for_step(
            &step_run::BqViewRewriteContext {
                manifest: context.manifest,
                dir,
                secret_resolver: resolver,
                scrubber,
                step_name: &hook.name,
                timeout: None,
                offline,
            },
            step_session.needs.as_ref(),
            &source.path,
            prepared,
            &mut hook_notes,
        )?;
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
        if let Ok(sql_text) = std::fs::read_to_string(&source.path) {
            session.record_sql(&sql_text);
        }
    } else if let Some(ref command) = hook.command {
        let hook_env = env_with_step_secrets(
            env,
            &hook.secrets,
            resolver,
            Some(session.replaced_secrets()),
        );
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
    secret_resolver: &'a crate::secrets::SecretResolver,
    scrubber: &'a crate::secrets::SecretScrubber,
    needs: Option<&'a crate::connection::Needs>,
    offline: bool,
}

/// Run a check or measure step's one query inside arc's wrapper. Callers run
/// [`check_again`] before building the step's session so a file rewritten mid-run is
/// refused before any unused connection is attached or checked.
fn run_step_query<T>(
    sql: &SqlRun,
    of: &StepQuery,
    step_notes: &mut Vec<String>,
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
        secret_resolver,
        scrubber,
        needs,
        offline,
    } = of;
    let mut query = check::check_query(dir, manifest, step, local_catalog)?;
    let timeout = if step.connection.is_none() {
        let probe_start = Instant::now();
        if let Some(rewritten) = step_run::rewrite_bigquery_views_in_sql(
            &step_run::BqViewRewriteContext {
                manifest,
                dir,
                secret_resolver,
                scrubber,
                step_name: &step.name,
                timeout,
                offline,
            },
            needs,
            &query.query.sql,
            step_notes,
        )? {
            query.query.sql = rewritten;
        }
        step_run::remaining_after_probe(timeout, probe_start.elapsed(), &step.name)?
    } else {
        timeout
    };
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

/// One SQL step's or hook's filtered connection prelude, env vars, temp files, and secrets
/// to scrub. Empty when the step uses no connections.
#[derive(Default)]
struct StepConnectionPrelude {
    prelude_sql: Option<String>,
    env_vars: std::collections::BTreeMap<String, String>,
    temp_files: Vec<crate::connection::PreludeTempFile>,
    secrets: Vec<String>,
    needs: Option<crate::connection::Needs>,
}

/// Per-step connection needs computed before execution, together with per-hook needs so
/// preflight validates each step and hook separately (allowing separate steps to bind
/// distinct process variables such as `MOTHERDUCK_TOKEN`) while secret checking takes the
/// union of all connections needed by due steps and SQL hooks.
struct PlannedConnectionNeeds {
    steps: HashMap<String, crate::connection::Needs>,
    hooks: Vec<crate::connection::Needs>,
}

impl PlannedConnectionNeeds {
    /// Union of every connection needed by a step in `will_run` or by any SQL hook.
    fn for_runnable(
        &self,
        will_run: &std::collections::HashSet<String>,
    ) -> crate::connection::Needs {
        let mut out = crate::connection::Needs::none();
        for needs in &self.hooks {
            out.merge(needs.clone());
        }
        for name in will_run {
            if let Some(needs) = self.steps.get(name) {
                out.merge(needs.clone());
            }
        }
        out
    }
}

/// Read a SQL file during connection planning: `Ok(None)` when the file has not yet been
/// generated (`NotFound`), failing closed with [`Error::FileRead`] on any other I/O error.
fn read_optional_sql_file(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(Error::FileRead {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn read_sql_file(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).map_err(|source| Error::FileRead {
        path: path.to_path_buf(),
        source,
    })
}

/// Per-step connection planner and prelude builder for a run.
///
/// Tracks every connection name declared by the Protocol, the view/macro definitions stored
/// in the Protocol's database (and added by earlier steps' SQL), and which connections have
/// already passed extension vetting/pin checks. Each SQL step, check, measure, and hook
/// attaches only the connections it actually uses.
#[derive(Default)]
struct ConnectionSession {
    names: std::collections::BTreeSet<String>,
    lookup: HashMap<String, String>,
    dir: PathBuf,
    engine_version: Option<semver::Version>,
    definitions: crate::connection::Definitions,
    checked: std::collections::BTreeSet<String>,
    snowflake_tokens: crate::connection::snowflake_signin::TokenCache,
    secret_updates: Option<PathBuf>,
    warned_replaced: std::collections::BTreeSet<String>,
    /// Append-only list of every Snowflake OAuth access token and rotated refresh token
    /// resolved during this run, so both step-local scrubbers and the run-level
    /// `SecretScrubber` / `RunStream` / `scrubber_out` always stay in sync.
    resolved_secrets: Vec<String>,
    /// How many entries of `resolved_secrets` have already been merged into the run-level
    /// `SecretScrubber`.
    synced_scrubber_len: usize,
    /// Path to the verified Snowflake ADBC driver library from the local asset pack,
    /// injected as `SNOWFLAKE_ADBC_DRIVER_PATH` only into processes that attach Snowflake.
    snowflake_driver_path: Option<PathBuf>,
    /// Asset download policy for the run, honoured if a Snowflake need is first discovered
    /// mid-run (e.g. from generated SQL).
    asset_options: crate::local_assets::run_plan::AssetRunOptions,
    /// Test-only override for the local asset store root during mid-run driver lookup.
    #[cfg(test)]
    assets_dir: Option<PathBuf>,
}

/// Warning printed to stderr when Snowflake rotates a refresh token during a run without
/// `--secret-updates <FILE>`. Names only the environment variable, never its value.
pub(crate) fn snowflake_replaced_warning(env_var: &str) -> String {
    format!(
        "Snowflake replaced the refresh token in {env_var}, and the replacement was not saved; \
         sign in again to obtain a new token for {env_var}, and pass --secret-updates <FILE> \
         to save future replacements"
    )
}

impl ConnectionSession {
    /// Initialise the session for `manifest` before `state.init()` opens `db_path`
    /// read-write, loading existing view/macro definitions from `db_path` if present.
    fn new(
        manifest: &Manifest,
        dir: &Path,
        db_path: &Path,
        resolver: &crate::secrets::SecretResolver,
        engine_version: Option<&semver::Version>,
    ) -> Self {
        Self::new_with_updates(manifest, dir, db_path, resolver, engine_version, None)
    }

    fn new_with_updates(
        manifest: &Manifest,
        dir: &Path,
        db_path: &Path,
        resolver: &crate::secrets::SecretResolver,
        engine_version: Option<&semver::Version>,
        secret_updates: Option<PathBuf>,
    ) -> Self {
        let names = if manifest.has_sql_to_run() || manifest.has_connection_operators() {
            crate::connection::all_connection_names(manifest)
        } else {
            std::collections::BTreeSet::new()
        };
        if names.is_empty() {
            return ConnectionSession {
                secret_updates,
                ..Self::default()
            };
        }
        let definitions = crate::connection::Definitions::from_database(db_path, &names);
        ConnectionSession {
            names,
            lookup: resolver.connection_env_map(),
            dir: dir.to_path_buf(),
            engine_version: engine_version.cloned(),
            definitions,
            checked: std::collections::BTreeSet::new(),
            snowflake_tokens: crate::connection::snowflake_signin::TokenCache::default(),
            secret_updates,
            warned_replaced: std::collections::BTreeSet::new(),
            resolved_secrets: Vec::new(),
            synced_scrubber_len: 0,
            snowflake_driver_path: None,
            asset_options: crate::local_assets::run_plan::AssetRunOptions::default(),
            #[cfg(test)]
            assets_dir: None,
        }
    }

    fn set_asset_options(&mut self, options: crate::local_assets::run_plan::AssetRunOptions) {
        self.asset_options = options;
    }

    #[cfg(test)]
    fn set_assets_dir(&mut self, dir: Option<PathBuf>) {
        self.assets_dir = dir;
    }

    fn set_snowflake_driver_path(&mut self, path: Option<PathBuf>) {
        self.snowflake_driver_path = path;
    }

    pub(super) fn replaced_secrets(&self) -> &std::collections::BTreeMap<String, String> {
        self.snowflake_tokens.replaced_secrets()
    }

    /// Merge rotated Snowflake refresh tokens reported back by a `run_protocol` child run
    /// into this session's token cache, lookup, scrubber list, and `--secret-updates` file
    /// (or emit the variable-name-only warning when `--secret-updates` was not passed).
    pub(super) fn merge_rotated_secrets(
        &mut self,
        updates: std::collections::BTreeMap<String, String>,
    ) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut newly_warned = Vec::new();
        for (var, new_rt) in updates {
            self.resolved_secrets.push(new_rt.clone());
            self.lookup.insert(var.clone(), new_rt.clone());
            self.snowflake_tokens
                .record_external_replacement(var.clone(), new_rt);
            if self.secret_updates.is_none() && self.warned_replaced.insert(var.clone()) {
                newly_warned.push(var);
            }
        }
        if let Some(ref path) = self.secret_updates {
            crate::connection::snowflake_signin::write_secret_updates(
                path,
                self.snowflake_tokens.replaced_secrets(),
            )
            .map_err(|e| Error::ConnectionUnavailable {
                connection: "snowflake".to_string(),
                reason: format!(
                    "could not write rotated Snowflake credential to {}: {e}",
                    path.display()
                ),
            })?;
        } else {
            for var in newly_warned {
                terminal::eprintln_warning(snowflake_replaced_warning(&var));
            }
        }
        Ok(())
    }

    fn ensure_snowflake_driver_resolved(
        &mut self,
        prelude: &crate::connection::ConnectionPrelude,
    ) -> Result<()> {
        let attaches_snowflake = prelude
            .descriptors
            .iter()
            .any(|d| d.r#type == crate::connection::ConnectionType::Snowflake);
        if !attaches_snowflake || self.snowflake_driver_path.is_some() {
            return Ok(());
        }
        // A Snowflake need discovered mid-run (for example from a SQL file generated
        // by an earlier step) resolves the pinned driver pack here while honouring
        // the run's offline and `--no-download-assets` policy, before any OAuth
        // refresh token is exchanged.
        let no_download = self.asset_options.offline
            || self.asset_options.no_download
            || crate::local_assets::run_plan::offline_from_env();
        let resolved = if let Some(existing) =
            crate::local_assets::run_plan::process_snowflake_driver_path()
        {
            existing
        } else {
            #[cfg(test)]
            let store_opt = self
                .assets_dir
                .as_ref()
                .map(|dir| crate::local_assets::store::AssetStore::at(dir.clone()));
            #[cfg(not(test))]
            let store_opt: Option<crate::local_assets::store::AssetStore> = None;

            if let Some(ref store) = store_opt {
                if let Some(installed) =
                    crate::local_assets::run_plan::installed_snowflake_driver_path_in(store)
                {
                    installed
                } else {
                    crate::local_assets::run_plan::ensure_snowflake_driver_path_in(
                        store,
                        no_download,
                    )?
                }
            } else if let Some(installed) =
                crate::local_assets::run_plan::installed_snowflake_driver_path()
            {
                installed
            } else {
                crate::local_assets::run_plan::ensure_snowflake_driver_path(no_download)?
            }
        };
        self.snowflake_driver_path = Some(resolved);
        Ok(())
    }

    fn inject_snowflake_driver_env(
        &mut self,
        prelude: &mut crate::connection::ConnectionPrelude,
    ) -> Result<()> {
        let attaches_snowflake = prelude
            .descriptors
            .iter()
            .any(|d| d.r#type == crate::connection::ConnectionType::Snowflake);
        if !attaches_snowflake {
            return Ok(());
        }
        self.ensure_snowflake_driver_resolved(prelude)?;
        if let Some(ref driver) = self.snowflake_driver_path {
            prelude.env_vars.insert(
                crate::local_assets::catalogue::SNOWFLAKE_DRIVER_ENV.to_string(),
                driver.display().to_string(),
            );
        }
        Ok(())
    }

    #[cfg(test)]
    fn set_snowflake_oauth_base(&mut self, base_url: Option<String>) {
        if let Some(base) = base_url {
            self.snowflake_tokens =
                crate::connection::snowflake_signin::TokenCache::with_base_url(base);
        }
    }

    /// Resolve any Snowflake `credentials.refresh_token` in `needs` to a short-lived OAuth
    /// access token (reusing a cached token until two minutes before expiry).
    ///
    /// Persists rotated refresh tokens to `--secret-updates <FILE>` (mode 0600) or warns
    /// on stderr naming only the variable name. Returns a cloned manifest + lookup where
    /// resolved connections carry `credentials.token` pointing at their access token, or
    /// `None` when no connection in `needs` used a Snowflake refresh token.
    fn resolve_snowflake_oauth(
        &mut self,
        manifest: &Manifest,
        needs: &crate::connection::Needs,
    ) -> Result<Option<(Manifest, HashMap<String, String>)>> {
        self.resolve_snowflake_oauth_with(manifest, needs, false)
    }

    fn resolve_snowflake_oauth_with(
        &mut self,
        manifest: &Manifest,
        needs: &crate::connection::Needs,
        allow_intel_mac: bool,
    ) -> Result<Option<(Manifest, HashMap<String, String>)>> {
        use crate::connection::ConnectionType;

        // On Intel Macs, DuckDB's Snowflake extension has no build, so let `prelude_for`
        // return the Apple silicon refusal without contacting Snowflake's token endpoint.
        // Python-backed `database_write@1` sets `allow_intel_mac = true`.
        if !allow_intel_mac
            && crate::connection::apple_silicon_refusal(ConnectionType::Snowflake).is_some()
        {
            return Ok(None);
        }

        let mut rewritten_manifest: Option<Manifest> = None;
        let mut rewritten_lookup: Option<HashMap<String, String>> = None;
        let mut idx = 0usize;

        for (name, conn) in &manifest.connections {
            if !needs.includes(name) || conn.r#type != ConnectionType::Snowflake {
                continue;
            }
            let Some(env_var) = conn.credentials.get("refresh_token") else {
                continue;
            };
            // If another auth slot is also declared, let `prelude_for` report the conflict.
            if ["password", "private_key", "token"]
                .iter()
                .any(|slot| conn.credentials.contains_key(*slot))
            {
                continue;
            }
            let Some(account) = conn.host.as_deref() else {
                continue;
            };
            let Some(rt) = self
                .lookup
                .get(env_var)
                .filter(|v| !v.trim().is_empty())
                .cloned()
            else {
                // Let `prelude_for` / `check_missing_secrets` report the unset variable.
                continue;
            };

            // Validate `--secret-updates` before calling Snowflake so an unusable target
            // refuses the run without exchanging and losing a rotated refresh token.
            if let Some(ref path) = self.secret_updates {
                crate::connection::snowflake_signin::validate_secret_updates_path(path).map_err(
                    |e| Error::ConnectionUnavailable {
                        connection: name.clone(),
                        reason: format!(
                            "cannot write rotated Snowflake credential to {}: {e}",
                            path.display()
                        ),
                    },
                )?;
            }

            let resolved = self
                .snowflake_tokens
                .resolve(name, account, env_var, &rt)
                .map_err(|e| e.into_run_error(name))?;

            self.resolved_secrets.extend(resolved.secrets_to_scrub);

            if let Some((var, new_rt)) = resolved.replaced {
                self.lookup.insert(var.clone(), new_rt);
                if let Some(ref path) = self.secret_updates {
                    crate::connection::snowflake_signin::write_secret_updates(
                        path,
                        self.snowflake_tokens.replaced_secrets(),
                    )
                    .map_err(|e| Error::ConnectionUnavailable {
                        connection: name.clone(),
                        reason: format!(
                            "could not write rotated Snowflake credential to {}: {e}",
                            path.display()
                        ),
                    })?;
                } else if self.warned_replaced.insert(var.clone()) {
                    terminal::eprintln_warning(snowflake_replaced_warning(&var));
                }
            }

            let m = rewritten_manifest.get_or_insert_with(|| manifest.clone());
            let l = rewritten_lookup.get_or_insert_with(|| self.lookup.clone());
            let synthetic_var = format!("__ARC_SNOWFLAKE_ACCESS_TOKEN_{idx}");
            idx += 1;
            if let Some(entry) = m.connections.get_mut(name) {
                entry.credentials.remove("refresh_token");
                entry
                    .credentials
                    .insert("token".to_string(), synthetic_var.clone());
            }
            l.insert(synthetic_var, resolved.access_token);
        }

        Ok(
            rewritten_manifest
                .map(|m| (m, rewritten_lookup.unwrap_or_else(|| self.lookup.clone()))),
        )
    }

    /// Merge any newly resolved Snowflake OAuth tokens (access tokens and rotated refresh
    /// tokens) into the run-level `scrubber`, optional `stream`, and optional `scrubber_out`.
    pub(super) fn sync_scrubber(
        &mut self,
        scrubber: &mut crate::secrets::SecretScrubber,
        stream: Option<&mut contract::RunStream>,
        scrubber_out: &mut Option<&mut Option<crate::secrets::SecretScrubber>>,
    ) {
        if self.resolved_secrets.len() > self.synced_scrubber_len {
            *scrubber = scrubber.merged_with(&self.resolved_secrets[self.synced_scrubber_len..]);
            self.synced_scrubber_len = self.resolved_secrets.len();
            if let Some(stream) = stream {
                stream.set_scrubber(scrubber.clone());
            }
            if let Some(slot) = scrubber_out.as_mut() {
                **slot = Some(scrubber.clone());
            }
        }
    }

    fn has_connections(&self) -> bool {
        !self.names.is_empty()
    }

    /// Record views and macros created or dropped by `sql` so subsequent steps that name
    /// them attach the connections their bodies reach.
    fn record_sql(&mut self, sql: &str) {
        if self.has_connections() {
            self.definitions.record_sql(sql, &self.names);
        }
    }

    /// Which declared connections `step` reaches indirectly through stored Protocol views or
    /// macros (or `Needs::All` when definitions are unknown, `step`'s SQL cannot be read, or
    /// any referenced view or macro is dynamic).
    fn indirect_needs_for_step(
        &self,
        manifest: &Manifest,
        step: &crate::manifest::Step,
    ) -> crate::connection::Needs {
        if !self.has_connections() {
            return crate::connection::Needs::none();
        }
        if let Some(sql_file) = step.sql_file() {
            let Ok(sql_text) = std::fs::read_to_string(self.dir.join(sql_file)) else {
                return crate::connection::Needs::All;
            };
            return crate::connection::step_reaches_via_definitions(
                manifest,
                step,
                &sql_text,
                None,
                &self.names,
                &self.definitions,
            );
        }
        crate::connection::Needs::none()
    }

    /// Compute each SQL step's and hook's [`crate::connection::Needs`] in execution order,
    /// propagating view/macro definitions on a working copy of `self.definitions`.
    ///
    /// When `runnable` is `Some`, only steps in `runnable` record their DDL changes onto the
    /// working definition map (skipped steps already live in `self.definitions` from the
    /// database and must not overwrite `on_init`'s replacements). Missing SQL files that have
    /// not yet been generated still retain any resolved explicit or implicit connection; all
    /// other file read errors fail closed.
    fn plan_needs_inner(
        &self,
        manifest: &Manifest,
        dir: &Path,
        step_sqls: &std::collections::BTreeMap<String, crate::introspect::StepSql>,
        runnable: Option<&std::collections::HashSet<String>>,
    ) -> Result<PlannedConnectionNeeds> {
        if !self.has_connections() {
            return Ok(PlannedConnectionNeeds {
                steps: HashMap::new(),
                hooks: Vec::new(),
            });
        }
        crate::asset::validate_hook_sql_paths(manifest, dir)?;
        let catalog = crate::connection::connection_catalog(manifest);
        let mut defs = self.definitions.clone();
        let mut hooks = Vec::new();

        if let Some(ref init_hook) = manifest.hooks.on_init
            && let Some(sql_file) = init_hook.sql_file()
            && let Some(sql_text) = read_optional_sql_file(&dir.join(sql_file))?
        {
            let parsed =
                crate::introspect::read_sql_with_connections(&sql_text, "duckdb", None, &catalog);
            let hook_needs =
                crate::connection::needed(&sql_text, Some(&parsed), &self.names, &defs);
            if let Some(mongo) = crate::connection::mongodb_connections_named(manifest, &hook_needs)
                .into_iter()
                .next()
            {
                return Err(Error::SqlReader(format!(
                    "hook '{}': {}",
                    init_hook.name,
                    crate::connection::mongodb_sql_refusal(&mongo)
                )));
            }
            hooks.push(hook_needs);
            defs.record_sql(&sql_text, &self.names);
        }

        let mut steps = HashMap::new();
        // A block is walked too: its condition is SQL the engine runs, as a wait's query
        // is, and each connects to the databases it names.
        for step in manifest.in_run_order() {
            // An operator that reaches a connection needs that one attached, and its
            // credentials checked before the first step.
            if let Some(uses) = crate::operator::step_connection(step) {
                let needs = operator_needs(manifest, &uses, &self.names, &defs);
                steps.insert(step.name.clone(), needs);
                continue;
            }
            let list = step
                .for_each
                .as_ref()
                .and_then(|list| list.table.as_deref())
                .and_then(crate::block::list_table_query);
            let wait = step.wait.as_ref().and_then(|wait| wait.r#for.query.clone());
            let asks: Vec<String> = [list, step.only_if.clone(), wait]
                .into_iter()
                .flatten()
                .collect();
            if !asks.is_empty() {
                let mut needs = crate::connection::Needs::none();
                for query in &asks {
                    let parsed = crate::introspect::read_sql_with_connections(
                        query, "duckdb", None, &catalog,
                    );
                    needs.merge(crate::connection::needed(
                        query,
                        Some(&parsed),
                        &self.names,
                        &defs,
                    ));
                }
                steps.insert(step.name.clone(), needs);
                continue;
            }
            let Some(sql_file) = step.sql_file() else {
                continue;
            };
            let is_runnable = runnable.is_none_or(|set| set.contains(&step.name));
            match read_optional_sql_file(&dir.join(sql_file))? {
                Some(sql_text) => {
                    let needs = crate::connection::step_needs(
                        manifest,
                        step,
                        &sql_text,
                        step_sqls.get(&step.name),
                        &self.names,
                        &defs,
                    );
                    steps.insert(step.name.clone(), needs);
                    if is_runnable {
                        defs.record_sql(&sql_text, &self.names);
                    }
                }
                None => {
                    // File not generated yet: still retain the step's explicit or implicit
                    // connection so preflight and `arc secrets check --runnable` check it
                    // before any generator step runs.
                    if let Some((alias, _)) =
                        crate::connection::resolved_step_connection(manifest, step)
                    {
                        let mut needs = crate::connection::Needs::none();
                        needs.insert(alias);
                        steps.insert(step.name.clone(), needs);
                    }
                }
            }
        }

        for hook in [
            manifest.hooks.on_success.as_ref(),
            manifest.hooks.on_failure.as_ref(),
            manifest.hooks.on_exit.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(sql_file) = hook.sql_file()
                && let Some(sql_text) = read_optional_sql_file(&dir.join(sql_file))?
            {
                let parsed = crate::introspect::read_sql_with_connections(
                    &sql_text, "duckdb", None, &catalog,
                );
                let hook_needs =
                    crate::connection::needed(&sql_text, Some(&parsed), &self.names, &defs);
                if let Some(mongo) =
                    crate::connection::mongodb_connections_named(manifest, &hook_needs)
                        .into_iter()
                        .next()
                {
                    return Err(Error::SqlReader(format!(
                        "hook '{}': {}",
                        hook.name,
                        crate::connection::mongodb_sql_refusal(&mongo)
                    )));
                }
                hooks.push(hook_needs);
            }
        }

        Ok(PlannedConnectionNeeds { steps, hooks })
    }

    fn plan_needs(
        &self,
        manifest: &Manifest,
        dir: &Path,
        step_sqls: &std::collections::BTreeMap<String, crate::introspect::StepSql>,
    ) -> Result<PlannedConnectionNeeds> {
        self.plan_needs_inner(manifest, dir, step_sqls, None)
    }

    fn plan_needs_for_runnable(
        &self,
        manifest: &Manifest,
        dir: &Path,
        step_sqls: &std::collections::BTreeMap<String, crate::introspect::StepSql>,
        runnable: &std::collections::HashSet<String>,
    ) -> Result<PlannedConnectionNeeds> {
        self.plan_needs_inner(manifest, dir, step_sqls, Some(runnable))
    }

    /// Substitute a synthetic non-empty token for any Snowflake `credentials.refresh_token`
    /// connection in `needs` that has a non-empty refresh token set and no conflicting auth
    /// slot, so local preflight validates the full prelude and extension requirements
    /// without contacting Snowflake's OAuth token endpoint.
    fn local_snowflake_oauth_placeholder(
        &self,
        manifest: &Manifest,
        needs: &crate::connection::Needs,
    ) -> Result<Option<(Manifest, HashMap<String, String>)>> {
        use crate::connection::ConnectionType;

        if crate::connection::apple_silicon_refusal(ConnectionType::Snowflake).is_some() {
            return Ok(None);
        }

        let mut rewritten_manifest: Option<Manifest> = None;
        let mut rewritten_lookup: Option<HashMap<String, String>> = None;
        let mut idx = 0usize;

        for (name, conn) in &manifest.connections {
            if !needs.includes(name) || conn.r#type != ConnectionType::Snowflake {
                continue;
            }
            let Some(env_var) = conn.credentials.get("refresh_token") else {
                continue;
            };
            if ["password", "private_key", "token"]
                .iter()
                .any(|slot| conn.credentials.contains_key(*slot))
            {
                continue;
            }
            if conn.host.is_none() {
                continue;
            }
            if self
                .lookup
                .get(env_var)
                .filter(|v| !v.trim().is_empty())
                .is_none()
            {
                // Leave unset/empty refresh tokens to fail locally via `prelude_for`.
                continue;
            }
            if let Some(ref path) = self.secret_updates {
                crate::connection::snowflake_signin::validate_secret_updates_path(path).map_err(
                    |e| Error::ConnectionUnavailable {
                        connection: name.clone(),
                        reason: format!(
                            "cannot write rotated Snowflake credential to {}: {e}",
                            path.display()
                        ),
                    },
                )?;
            }

            let m = rewritten_manifest.get_or_insert_with(|| manifest.clone());
            let l = rewritten_lookup.get_or_insert_with(|| self.lookup.clone());
            let synthetic_var = format!("__ARC_SNOWFLAKE_PREFLIGHT_TOKEN_{idx}");
            idx += 1;
            if let Some(entry) = m.connections.get_mut(name) {
                entry.credentials.remove("refresh_token");
                entry
                    .credentials
                    .insert("token".to_string(), synthetic_var.clone());
            }
            l.insert(synthetic_var, "__arc_preflight_placeholder__".to_string());
        }

        Ok(
            rewritten_manifest
                .map(|m| (m, rewritten_lookup.unwrap_or_else(|| self.lookup.clone()))),
        )
    }

    /// Validate credentials and host for a Snowflake `database_write@1` destination
    /// without running DuckDB's `snowflake` extension vetting, pin installation, or
    /// Apple-silicon refusal (because `database_write@1` writes via Python under `uv`).
    /// Returns `true` when `credentials.refresh_token` needs OAuth exchange.
    fn validate_snowflake_write_connection(
        &self,
        name: &str,
        conn: &crate::connection::Connection,
    ) -> Result<bool> {
        let unavailable = |reason: String| Error::ConnectionUnavailable {
            connection: name.to_string(),
            reason,
        };
        if conn
            .host
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .is_none()
        {
            return Err(unavailable(
                "a snowflake connection needs host: the account identifier".to_string(),
            ));
        }
        for (slot, var) in &conn.credentials {
            let present = self.lookup.get(var).is_some_and(|v| !v.trim().is_empty());
            if !present {
                return Err(unavailable(format!(
                    "credentials.{slot} names {var}, which is set in neither dotenv: nor the \
                     environment; set it before running this step"
                )));
            }
        }
        let auth_slots: Vec<&str> = ["password", "private_key", "token", "refresh_token"]
            .into_iter()
            .filter(|slot| conn.credentials.contains_key(*slot))
            .collect();
        if auth_slots.is_empty() {
            return Err(unavailable(
                "a snowflake connection needs one of credentials.refresh_token, \
                 credentials.token, credentials.private_key or credentials.password"
                    .to_string(),
            ));
        }
        if auth_slots.len() > 1 {
            return Err(unavailable(format!(
                "a snowflake connection takes only one of password, private_key, token or \
                 refresh_token; found {}",
                auth_slots.join(", ")
            )));
        }
        if (conn.credentials.contains_key("password")
            || conn.credentials.contains_key("private_key"))
            && !conn.credentials.contains_key("user")
        {
            return Err(unavailable(
                "a snowflake password or key-pair connection needs credentials.user".to_string(),
            ));
        }
        let needs_oauth = conn.credentials.contains_key("refresh_token");
        if needs_oauth && let Some(ref path) = self.secret_updates {
            crate::connection::snowflake_signin::validate_secret_updates_path(path).map_err(
                |e| {
                    unavailable(format!(
                        "cannot write rotated Snowflake credential to {}: {e}",
                        path.display()
                    ))
                },
            )?;
        }
        Ok(needs_oauth)
    }

    /// Check local credentials, prelude validity, and extensions for each due step's and
    /// SQL hook's connection set before step 1 without contacting Snowflake's OAuth token
    /// endpoint. A `database_write@1` step's own Snowflake destination is validated without
    /// DuckDB `snowflake` extension vetting or Apple-silicon checks.
    fn preflight_local(
        &mut self,
        manifest: &Manifest,
        will_run: &std::collections::HashSet<String>,
        planned: &PlannedConnectionNeeds,
        engine: &dyn Engine,
        extensions: &mut ExtensionRecheck,
    ) -> Result<()> {
        use crate::connection::{ConnectionType, PreludeMode, PreludeOptions, prelude_for};
        if !self.has_connections() {
            return Ok(());
        }
        let statically_linked = extensions.statically_linked(engine).clone();
        let options = PreludeOptions {
            mode: PreludeMode::Strict,
            force_read_only: false,
            include_install: true,
            statically_linked,
            installed_extensions: None,
        };
        let mut checked_duckdb_sets: Vec<crate::connection::Needs> = Vec::new();
        let mut check_duckdb = |this: &mut Self, needs: &crate::connection::Needs| -> Result<()> {
            if needs.is_empty() || checked_duckdb_sets.contains(needs) {
                return Ok(());
            }
            checked_duckdb_sets.push(needs.clone());
            let placeholder = this.local_snowflake_oauth_placeholder(manifest, needs)?;
            let prelude = {
                let (eff_manifest, eff_lookup) = match &placeholder {
                    Some((m, l)) => (m, l),
                    None => (manifest, &this.lookup),
                };
                prelude_for(eff_manifest, needs, &this.dir, eff_lookup, &options)?
            };
            let eff_manifest = placeholder.as_ref().map_or(manifest, |(m, _)| m);
            this.check_extensions(eff_manifest, &prelude, engine, extensions)
        };

        for step in manifest.in_run_order() {
            if !will_run.contains(&step.name) {
                continue;
            }
            let Some(needs) = planned.steps.get(&step.name) else {
                continue;
            };
            let sf_write_dest = crate::operator::step_connection(step)
                .filter(|u| u.writes)
                .and_then(|u| {
                    let conn = manifest.connections.get(u.name)?;
                    (conn.r#type == ConnectionType::Snowflake).then_some((u.name, conn))
                });
            if let Some((dest_name, dest_conn)) = sf_write_dest {
                self.validate_snowflake_write_connection(dest_name, dest_conn)?;
                let mut others = crate::connection::Needs::none();
                for name in manifest.connections.keys() {
                    if needs.includes(name) && !name.eq_ignore_ascii_case(dest_name) {
                        others.insert(name);
                    }
                }
                check_duckdb(self, &others)?;
            } else {
                check_duckdb(self, needs)?;
            }
        }
        for needs in &planned.hooks {
            check_duckdb(self, needs)?;
        }
        Ok(())
    }

    /// Refuse before step 1 (and before any Snowflake OAuth exchange) if any due step or
    /// SQL hook attaches a Snowflake connection via DuckDB (declared or implicit
    /// `engine: snowflake`) on a host with no published Snowflake driver pack and no
    /// caller-supplied `SNOWFLAKE_ADBC_DRIVER_PATH`. A `database_write@1` step's own
    /// Snowflake destination writes through `snowflake-connector-python` and needs no
    /// DuckDB ADBC driver.
    fn preflight_snowflake_driver_available(
        &self,
        manifest: &Manifest,
        will_run: &std::collections::HashSet<String>,
        planned: &PlannedConnectionNeeds,
    ) -> Result<()> {
        use crate::connection::{ConnectionType, IMPLICIT_ENGINE_ALIAS};
        if self.snowflake_driver_path.is_some() {
            return Ok(());
        }
        let implicit_sf =
            ConnectionType::from_engine_name(&manifest.engine) == Some(ConnectionType::Snowflake);
        let reason = format!(
            "no pinned Snowflake ADBC driver pack is published for this platform; \
             set {} to a local Snowflake ADBC driver library",
            crate::local_assets::catalogue::SNOWFLAKE_DRIVER_ENV
        );
        let check_needs =
            |needs: &crate::connection::Needs, skip_write_dest: Option<&str>| -> Result<()> {
                if let Some((name, _)) = manifest.connections.iter().find(|(name, conn)| {
                    conn.r#type == ConnectionType::Snowflake
                        && needs.includes(name)
                        && !skip_write_dest.is_some_and(|dest| dest.eq_ignore_ascii_case(name))
                }) {
                    return Err(Error::ConnectionUnavailable {
                        connection: name.clone(),
                        reason: reason.clone(),
                    });
                }
                if implicit_sf && needs.includes(IMPLICIT_ENGINE_ALIAS) {
                    return Err(Error::ConnectionUnavailable {
                        connection: IMPLICIT_ENGINE_ALIAS.to_string(),
                        reason: reason.clone(),
                    });
                }
                Ok(())
            };
        for step in manifest.in_run_order() {
            if !will_run.contains(&step.name) {
                continue;
            }
            let Some(needs) = planned.steps.get(&step.name) else {
                continue;
            };
            let skip_dest = crate::operator::step_connection(step)
                .filter(|u| u.writes)
                .map(|u| u.name);
            check_needs(needs, skip_dest)?;
        }
        for needs in &planned.hooks {
            check_needs(needs, None)?;
        }
        Ok(())
    }

    /// Verify that `SNOWFLAKE_ADBC_DRIVER_PATH` in arc's own process environment already
    /// matches `self.snowflake_driver_path`, because `database_write@1` attaches source
    /// connections in-process and cannot pass per-process environment variables to DuckDB.
    fn check_write_operator_snowflake_source_driver(&self, sf_source_name: &str) -> Result<()> {
        let env_name = crate::local_assets::catalogue::SNOWFLAKE_DRIVER_ENV;
        let expected = self.snowflake_driver_path.as_deref();
        let current = std::env::var_os(env_name);
        let matches = expected.is_some_and(|exp| current.as_deref() == Some(exp.as_os_str()));
        if !matches {
            let hint = expected
                .map(|p| format!(" (for example `{env_name}={}`)", p.display()))
                .unwrap_or_default();
            return Err(Error::ConnectionUnavailable {
                connection: sf_source_name.to_string(),
                reason: format!(
                    "database_write reads Snowflake source '{sf_source_name}' in-process, \
                     which requires {env_name} to be set in the environment{hint}"
                ),
            });
        }
        Ok(())
    }

    /// Check before step 1 (and before any Snowflake OAuth exchange) that any due
    /// `database_write@1` step whose planned needs include a Snowflake source connection
    /// has a matching `SNOWFLAKE_ADBC_DRIVER_PATH` in arc's own process environment.
    fn preflight_write_operator_snowflake_sources(
        &self,
        manifest: &Manifest,
        will_run: &std::collections::HashSet<String>,
        step_needs: &HashMap<String, crate::connection::Needs>,
    ) -> Result<()> {
        use crate::connection::ConnectionType;
        for step in manifest.in_run_order() {
            if !will_run.contains(&step.name) {
                continue;
            }
            let Some(uses) = crate::operator::step_connection(step).filter(|u| u.writes) else {
                continue;
            };
            let Some(needs) = step_needs.get(&step.name) else {
                continue;
            };
            for (conn_name, conn) in &manifest.connections {
                if conn.r#type == ConnectionType::Snowflake
                    && needs.includes(conn_name)
                    && !conn_name.eq_ignore_ascii_case(uses.name)
                {
                    self.check_write_operator_snowflake_source_driver(conn_name)?;
                }
            }
        }
        Ok(())
    }

    /// Exchange Snowflake `credentials.refresh_token` credentials for due connection sets
    /// once all local pre-step-1 checks (connection preludes, extensions, required secrets,
    /// and local asset packs) have passed, so an expired or revoked sign-in still refuses
    /// cleanly before step 1 without rotating a token on a local or offline refusal.
    ///
    /// A `database_write@1` step targeting a read-only Snowflake connection (including via
    /// `--read-only`) is refused before connecting, so its own destination is omitted from
    /// OAuth exchange unless another runnable step or hook needs it.
    fn preflight_snowflake_oauth(
        &mut self,
        manifest: &Manifest,
        will_run: &std::collections::HashSet<String>,
        planned: &PlannedConnectionNeeds,
    ) -> Result<()> {
        if !self.has_connections() {
            return Ok(());
        }
        let mut duckdb_needs = crate::connection::Needs::none();
        let mut sf_write_needs = crate::connection::Needs::none();
        for step in manifest.in_run_order() {
            if !will_run.contains(&step.name) {
                continue;
            }
            let Some(needs) = planned.steps.get(&step.name) else {
                continue;
            };
            let sf_write = crate::operator::step_connection(step)
                .filter(|u| u.writes)
                .and_then(|u| {
                    let conn = manifest.connections.get(u.name)?;
                    (conn.r#type == crate::connection::ConnectionType::Snowflake)
                        .then_some((u.name, conn.read_only == Some(false)))
                });
            for name in manifest.connections.keys() {
                if !needs.includes(name) {
                    continue;
                }
                if let Some((dest, writable)) = sf_write
                    && dest.eq_ignore_ascii_case(name)
                {
                    if writable {
                        sf_write_needs.insert(name);
                    }
                } else {
                    duckdb_needs.insert(name);
                }
            }
        }
        for needs in &planned.hooks {
            duckdb_needs.merge(needs.clone());
        }
        if !duckdb_needs.is_empty() {
            let _ = self.resolve_snowflake_oauth_with(manifest, &duckdb_needs, false)?;
        }
        if !sf_write_needs.is_empty() {
            let _ = self.resolve_snowflake_oauth_with(manifest, &sf_write_needs, true)?;
        }
        Ok(())
    }

    /// Compute the live connection needs for `step` from its current SQL file and the
    /// session's current view/macro definitions (after `on_init` and executed steps).
    fn needs_for_step(
        &self,
        manifest: &Manifest,
        step: &crate::manifest::Step,
        sql_path: &Path,
    ) -> Result<crate::connection::Needs> {
        let sql_text = read_sql_file(sql_path)?;
        let catalog = crate::connection::connection_catalog(manifest);
        let parsed = crate::asset::read_step_sql(manifest, step, &sql_text, None, &catalog).ok();
        Ok(crate::connection::step_needs(
            manifest,
            step,
            &sql_text,
            parsed.as_ref(),
            &self.names,
            &self.definitions,
        ))
    }

    /// Build the filtered connection prelude for one SQL step, check, or measure.
    fn for_step_sql(
        &mut self,
        manifest: &Manifest,
        step: &crate::manifest::Step,
        sql_path: &Path,
        engine: &dyn Engine,
        extensions: &mut ExtensionRecheck,
    ) -> Result<StepConnectionPrelude> {
        self.for_sql(
            manifest,
            sql_path,
            engine,
            extensions,
            |sql_text, catalog, names, defs| {
                let parsed =
                    crate::asset::read_step_sql(manifest, step, sql_text, None, catalog).ok();
                crate::connection::step_needs(
                    manifest,
                    step,
                    sql_text,
                    parsed.as_ref(),
                    names,
                    defs,
                )
            },
        )
    }

    /// Build the filtered connection prelude for one SQL lifecycle hook.
    fn for_hook_sql(
        &mut self,
        manifest: &Manifest,
        sql_path: &Path,
        engine: &dyn Engine,
        extensions: &mut ExtensionRecheck,
    ) -> Result<StepConnectionPrelude> {
        self.for_sql(
            manifest,
            sql_path,
            engine,
            extensions,
            |sql_text, catalog, names, defs| {
                let parsed =
                    crate::introspect::read_sql_with_connections(sql_text, "duckdb", None, catalog);
                crate::connection::needed(sql_text, Some(&parsed), names, defs)
            },
        )
    }

    /// Validate local prelude, extensions, and (when `need_sf_driver` is true) Snowflake
    /// ADBC driver readiness for `needs` without contacting Snowflake's OAuth token endpoint.
    /// Returns the locally built prelude and whether `resolve_snowflake_oauth` is needed to
    /// replace placeholder Snowflake OAuth tokens with live access tokens.
    #[allow(clippy::too_many_arguments)]
    fn prepare_local_prelude(
        &mut self,
        manifest: &Manifest,
        needs: &crate::connection::Needs,
        force_read_only: bool,
        need_sf_driver: bool,
        statically_linked: &std::collections::BTreeSet<String>,
        engine: &dyn Engine,
        extensions: &mut ExtensionRecheck,
    ) -> Result<(crate::connection::ConnectionPrelude, bool)> {
        use crate::connection::{PreludeMode, PreludeOptions, prelude_for};
        let placeholder = self.local_snowflake_oauth_placeholder(manifest, needs)?;
        let prelude = {
            let (eff_manifest, eff_lookup) = match &placeholder {
                Some((m, l)) => (m, l),
                None => (manifest, &self.lookup),
            };
            prelude_for(
                eff_manifest,
                needs,
                &self.dir,
                eff_lookup,
                &PreludeOptions {
                    mode: PreludeMode::Strict,
                    force_read_only,
                    include_install: true,
                    statically_linked: statically_linked.clone(),
                    installed_extensions: None,
                },
            )?
        };
        let eff_manifest = placeholder.as_ref().map_or(manifest, |(m, _)| m);
        self.check_extensions(eff_manifest, &prelude, engine, extensions)?;
        if need_sf_driver {
            self.ensure_snowflake_driver_resolved(&prelude)?;
        }
        Ok((prelude, placeholder.is_some()))
    }

    /// What attaches the one connection an operator step named, and what to scrub from
    /// what DuckDB says of it: the step's own prelude, vetted as a SQL step's is.
    fn for_operator(
        &mut self,
        manifest: &Manifest,
        uses: &crate::operator::ConnectionUse<'_>,
        db_path: &Path,
        engine: &dyn Engine,
        extensions: &mut ExtensionRecheck,
    ) -> Result<OperatorPreludes> {
        use crate::connection::{ConnectionType, PreludeMode, PreludeOptions, prelude_for};
        // When an earlier step ran a SQL-executing dot command (such as `.read`), text
        // tracking marks definitions unknown; reload the persistent views and macros that
        // earlier steps have now created in `db_path` so their source connections attach.
        let reloaded;
        let defs = if self.definitions.is_unknown() {
            reloaded = crate::connection::Definitions::from_database(db_path, &self.names);
            &reloaded
        } else {
            &self.definitions
        };
        let needs = operator_needs(manifest, uses, &self.names, defs);
        let mut own = crate::connection::Needs::none();
        own.insert(uses.name);
        // The other connections the step's table is made from: read, never written.
        let mut others = crate::connection::Needs::none();
        for name in manifest.connections.keys() {
            if needs.includes(name) && !name.eq_ignore_ascii_case(uses.name) {
                others.insert(name);
            }
        }
        let own_conn = manifest.connections.get(uses.name);
        let sf_write_dest =
            uses.writes && own_conn.is_some_and(|c| c.r#type == ConnectionType::Snowflake);
        let sf_write_read_only =
            sf_write_dest && own_conn.is_some_and(|c| c.read_only != Some(false));
        let statically_linked = extensions.statically_linked(engine).clone();
        // Finish all local prelude, extension, and driver checks for both `own` and
        // `others` before exchanging any Snowflake OAuth refresh token. A Snowflake
        // `database_write@1` destination writes via Python under `uv`, so it skips
        // DuckDB `snowflake` extension vetting, pin installation, Apple-silicon checks,
        // and the ADBC driver pack while still validating credentials and options.
        let (mut prelude, own_needs_oauth) = if sf_write_dest {
            let own_conn = own_conn.expect("sf_write_dest requires own_conn");
            let needs_oauth = self.validate_snowflake_write_connection(uses.name, own_conn)?;
            (
                crate::connection::ConnectionPrelude {
                    install_statements: Vec::new(),
                    attach_statements: Vec::new(),
                    secret_values: Vec::new(),
                    descriptors: Vec::new(),
                    required_extensions: Vec::new(),
                    env_vars: std::collections::BTreeMap::new(),
                    temp_files: Vec::new(),
                    skipped: Vec::new(),
                },
                needs_oauth,
            )
        } else {
            self.prepare_local_prelude(
                manifest,
                &own,
                false,
                true,
                &statically_linked,
                engine,
                extensions,
            )?
        };
        let (mut sources, others_needs_oauth) = self.prepare_local_prelude(
            manifest,
            &others,
            true,
            true,
            &statically_linked,
            engine,
            extensions,
        )?;
        // `database_write@1` opens DuckDB in-process and cannot pass per-process env vars
        // to it. If a source view reads Snowflake, verify before exchanging any Snowflake
        // OAuth refresh token that `SNOWFLAKE_ADBC_DRIVER_PATH` in the current process
        // environment already matches the resolved driver path; otherwise refuse cleanly
        // naming the driver variable rather than calling it a credential or rotating a
        // refresh token.
        let write_source_sf_driver_ready = if uses.writes
            && let Some(sf_source) = sources
                .descriptors
                .iter()
                .find(|d| d.r#type == ConnectionType::Snowflake)
        {
            self.check_write_operator_snowflake_source_driver(&sf_source.name)?;
            true
        } else {
            false
        };

        let resolved_own = if own_needs_oauth && !sf_write_read_only {
            let resolved = self.resolve_snowflake_oauth_with(manifest, &own, sf_write_dest)?;
            if !sf_write_dest {
                let (eff_manifest, eff_lookup) = match &resolved {
                    Some((m, l)) => (m, l),
                    None => (manifest, &self.lookup),
                };
                prelude = prelude_for(
                    eff_manifest,
                    &own,
                    &self.dir,
                    eff_lookup,
                    &PreludeOptions {
                        mode: PreludeMode::Strict,
                        force_read_only: false,
                        include_install: true,
                        statically_linked: statically_linked.clone(),
                        installed_extensions: None,
                    },
                )?;
            }
            resolved
        } else {
            None
        };
        let resolved_others = if others_needs_oauth {
            let resolved = self.resolve_snowflake_oauth(manifest, &others)?;
            let (eff_manifest, eff_lookup) = match &resolved {
                Some((m, l)) => (m, l),
                None => (manifest, &self.lookup),
            };
            sources = prelude_for(
                eff_manifest,
                &others,
                &self.dir,
                eff_lookup,
                &PreludeOptions {
                    mode: PreludeMode::Strict,
                    force_read_only: true,
                    include_install: true,
                    statically_linked,
                    installed_extensions: None,
                },
            )?;
            resolved
        } else {
            None
        };

        if !sf_write_dest {
            self.inject_snowflake_driver_env(&mut prelude)?;
        }
        if !write_source_sf_driver_ready {
            self.inject_snowflake_driver_env(&mut sources)?;
        }
        let mut scrub = connection_scrub_list(
            resolved_own.as_ref().map_or(manifest, |(m, _)| m),
            resolved_own.as_ref().map_or(&self.lookup, |(_, l)| l),
            &prelude,
        );
        if sf_write_dest {
            let eff_m = resolved_own.as_ref().map_or(manifest, |(m, _)| m);
            let eff_l = resolved_own.as_ref().map_or(&self.lookup, |(_, l)| l);
            if let Some(conn) = eff_m.connections.get(uses.name) {
                for slot in [
                    "password",
                    "private_key",
                    "private_key_password",
                    "token",
                    "refresh_token",
                ] {
                    if let Some(var) = conn.credentials.get(slot)
                        && let Some(val) = eff_l.get(var)
                        && !val.trim().is_empty()
                    {
                        scrub.push(val.clone());
                    }
                }
            }
        }
        scrub.extend(connection_scrub_list(
            resolved_others.as_ref().map_or(manifest, |(m, _)| m),
            resolved_others.as_ref().map_or(&self.lookup, |(_, l)| l),
            &sources,
        ));
        scrub.extend(self.resolved_secrets.iter().cloned());
        let (resolved_connection, resolved_env) = match resolved_own {
            Some((m, l)) => (m.connections.get(uses.name).cloned(), Some(l)),
            None => (None, None),
        };
        Ok(OperatorPreludes {
            prelude,
            sources,
            scrub,
            resolved_connection,
            resolved_env,
        })
    }

    /// Build the filtered connection prelude for one inline SQL query (a block's `only_if`
    /// or a wait's `query`).
    fn for_inline_sql(
        &mut self,
        manifest: &Manifest,
        sql_text: &str,
        engine: &dyn Engine,
        extensions: &mut ExtensionRecheck,
    ) -> Result<StepConnectionPrelude> {
        self.for_sql_text(
            manifest,
            sql_text,
            engine,
            extensions,
            |sql_text, catalog, names, defs| {
                let parsed =
                    crate::introspect::read_sql_with_connections(sql_text, "duckdb", None, catalog);
                crate::connection::needed(sql_text, Some(&parsed), names, defs)
            },
        )
    }

    fn for_sql(
        &mut self,
        manifest: &Manifest,
        sql_path: &Path,
        engine: &dyn Engine,
        extensions: &mut ExtensionRecheck,
        compute_needs: impl FnOnce(
            &str,
            &crate::connection::ConnectionCatalog,
            &std::collections::BTreeSet<String>,
            &crate::connection::Definitions,
        ) -> crate::connection::Needs,
    ) -> Result<StepConnectionPrelude> {
        if !self.has_connections() {
            return Ok(StepConnectionPrelude::default());
        }
        let sql_text = read_sql_file(sql_path)?;
        self.for_sql_text(manifest, &sql_text, engine, extensions, compute_needs)
    }

    fn for_sql_text(
        &mut self,
        manifest: &Manifest,
        sql_text: &str,
        engine: &dyn Engine,
        extensions: &mut ExtensionRecheck,
        compute_needs: impl FnOnce(
            &str,
            &crate::connection::ConnectionCatalog,
            &std::collections::BTreeSet<String>,
            &crate::connection::Definitions,
        ) -> crate::connection::Needs,
    ) -> Result<StepConnectionPrelude> {
        use crate::connection::{PreludeMode, PreludeOptions, prelude_for};
        if !self.has_connections() {
            return Ok(StepConnectionPrelude::default());
        }
        let catalog = crate::connection::connection_catalog(manifest);
        let needs = compute_needs(sql_text, &catalog, &self.names, &self.definitions);
        if let Some(mongo) = crate::connection::mongodb_connections_named(manifest, &needs)
            .into_iter()
            .next()
        {
            return Err(Error::SqlReader(crate::connection::mongodb_sql_refusal(
                &mongo,
            )));
        }
        if let Some(reason) =
            crate::connection::databricks_write_refusal(&manifest.connections, sql_text)
        {
            return Err(Error::SqlReader(reason));
        }
        if let Some(reason) = crate::connection::snowflake_write_refusal(
            &manifest.connections,
            &manifest.engine,
            sql_text,
        ) {
            return Err(Error::SqlReader(reason));
        }
        if needs.is_empty() {
            return Ok(StepConnectionPrelude {
                needs: Some(needs),
                ..Default::default()
            });
        }
        let statically_linked = extensions.statically_linked(engine).clone();
        let (mut prelude, needs_oauth) = self.prepare_local_prelude(
            manifest,
            &needs,
            false,
            true,
            &statically_linked,
            engine,
            extensions,
        )?;
        let resolved = if needs_oauth {
            let resolved = self.resolve_snowflake_oauth(manifest, &needs)?;
            let (eff_manifest, eff_lookup) = match &resolved {
                Some((m, l)) => (m, l),
                None => (manifest, &self.lookup),
            };
            prelude = prelude_for(
                eff_manifest,
                &needs,
                &self.dir,
                eff_lookup,
                &PreludeOptions {
                    mode: PreludeMode::Strict,
                    force_read_only: false,
                    include_install: true,
                    statically_linked,
                    installed_extensions: None,
                },
            )?;
            resolved
        } else {
            None
        };
        self.inject_snowflake_driver_env(&mut prelude)?;
        let statements: Vec<&str> = prelude
            .install_statements
            .iter()
            .chain(&prelude.attach_statements)
            .map(String::as_str)
            .collect();
        let mut secrets = {
            let (eff_manifest, eff_lookup) = match &resolved {
                Some((m, l)) => (m, l),
                None => (manifest, &self.lookup),
            };
            connection_scrub_list(eff_manifest, eff_lookup, &prelude)
        };
        secrets.extend(self.resolved_secrets.iter().cloned());
        Ok(StepConnectionPrelude {
            prelude_sql: (!statements.is_empty()).then(|| statements.join("\n")),
            secrets,
            env_vars: prelude.env_vars,
            temp_files: prelude.temp_files,
            needs: Some(needs),
        })
    }

    fn check_extensions(
        &mut self,
        manifest: &Manifest,
        prelude: &crate::connection::ConnectionPrelude,
        engine: &dyn Engine,
        extensions: &mut ExtensionRecheck,
    ) -> Result<()> {
        let unchecked: Vec<_> = prelude
            .required_extensions
            .iter()
            .filter(|req| !self.checked.contains(&req.connection.to_ascii_lowercase()))
            .cloned()
            .collect();
        if !unchecked.is_empty() {
            let (pinned, warnings) = crate::engine::check_connection_extensions(
                &unchecked,
                self.engine_version.as_ref(),
                &manifest.extensions,
                engine,
            )?;
            for warning in &warnings {
                terminal::eprintln_warning(warning);
            }
            extensions.add_connection_extensions(pinned, &warnings);
        }
        for desc in &prelude.descriptors {
            self.checked.insert(desc.name.to_ascii_lowercase());
        }
        Ok(())
    }
}

fn filter_connection_secrets(
    manifest: &Manifest,
    lookup: &HashMap<String, String>,
    mut prelude_secrets: Vec<String>,
) -> Vec<String> {
    let declared: std::collections::HashSet<&String> = manifest
        .connections
        .values()
        .flat_map(|c| c.credentials.values())
        .filter_map(|var| lookup.get(var))
        .collect();
    let ambient = ambient_connection_secrets_with_lookup(manifest, |var| lookup.get(var).cloned());
    let undeclared_ambient: std::collections::HashSet<&str> = ambient
        .iter()
        .filter(|v| !declared.contains(v))
        .map(String::as_str)
        .collect();
    prelude_secrets.retain(|v| !undeclared_ambient.contains(v.as_str()));
    prelude_secrets.extend(
        ambient
            .into_iter()
            .filter(|v| v.len() >= crate::engine::MIN_HEURISTIC_SECRET_LEN),
    );
    prelude_secrets.sort();
    prelude_secrets.dedup();
    prelude_secrets
}

/// What a process holding `prelude` has scrubbed from what DuckDB prints: the prelude's
/// own secrets, and any a connection's extension reads from the environment by itself.
/// Undeclared ambient values (`PGPASSWORD`, `MOTHERDUCK_TOKEN`, Snowflake's and their kin)
/// were not declared in the manifest, so, as a dotenv value whose name looks secret, they
/// are scrubbed only from the longer floor at which a chance match is unlikely, unless a
/// connection also declares that value under `credentials:`. `lookup` is
/// [`SecretResolver::connection_env_map`] (or [`connection_lookup`]).
pub(crate) fn connection_scrub_list(
    manifest: &Manifest,
    lookup: &HashMap<String, String>,
    prelude: &crate::connection::ConnectionPrelude,
) -> Vec<String> {
    filter_connection_secrets(manifest, lookup, prelude.secret_values.clone())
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

/// Every shell line `manifest` runs, with its place in `arcform.yaml`: each step's and
/// hook's `command:`, and each precondition's `command:` and tool `version:`.
fn command_lines(manifest: &Manifest) -> Vec<crate::shell::CommandLine<'_>> {
    let mut lines = Vec::new();
    for step in manifest.leaves() {
        crate::shell::step_command_lines(step, &mut lines);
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
            lines.push(crate::shell::CommandLine {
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

/// Overrides for a pipeline run (`arc run --input`, `--read-only`, plus internal child-run flags).
#[derive(Debug, Clone, Default)]
pub struct RunOverrides {
    pub inputs: Vec<(String, PathBuf)>,
    pub no_publish: bool,
    pub no_notify: bool,
    pub source_dir: Option<PathBuf>,
    pub db_override: Option<PathBuf>,
    pub forwarded_secret_names: Vec<String>,
    /// Connection names forced read-only for this run (`arc run --read-only <NAME>`).
    pub read_only_connections: Vec<String>,
    /// The registry address and version being run, for the run log's
    /// `run.protocol.reference`.
    pub reference: Option<String>,
    /// Where `arc run --secret-updates <FILE>` writes rotated credentials as JSON (0600).
    pub secret_updates: Option<PathBuf>,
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
    /// Test-only override for Snowflake's OAuth origin (local HTTP server).
    #[cfg(test)]
    pub snowflake_oauth_base: Option<String>,
    /// Test-only override for the local asset store root.
    #[cfg(test)]
    pub assets_dir: Option<PathBuf>,
    /// Test-only override for a pre-installed Snowflake ADBC driver library path.
    #[cfg(test)]
    pub snowflake_driver_path: Option<PathBuf>,
    /// Test-only flag simulating a platform with no published Snowflake ADBC driver pack
    /// (for example `aarch64-unknown-linux-gnu`).
    #[cfg(test)]
    pub simulate_no_snowflake_driver_pack: bool,
}

fn apply_read_only_overrides(manifest: &mut Manifest, names: &[String]) -> Result<()> {
    for name in names {
        let Some(conn) = manifest.connections.get_mut(name) else {
            return Err(Error::ManifestValidation(format!(
                "--read-only '{name}': connection '{name}' is not declared under connections:"
            )));
        };
        conn.read_only = Some(true);
    }
    Ok(())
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
        #[cfg(test)]
        snowflake_oauth_base,
        #[cfg(test)]
        assets_dir,
        #[cfg(test)]
        snowflake_driver_path,
        #[cfg(test)]
        simulate_no_snowflake_driver_pack,
    } = request;
    let mut manifest = Manifest::load(dir)?;
    manifest.select_target(dir, target)?;
    apply_read_only_overrides(&mut manifest, &overrides.read_only_connections)?;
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

    // Validate SQL hook path containment before any SQL file is read, tokenised, or run.
    crate::asset::validate_hook_sql_paths(&manifest, dir)?;

    // If there are SQL steps, verify the engine is available and check its version. A
    // runnable step whose operator reaches a connection needs it too: the engine is asked
    // which extensions it holds. Publishing operators skipped under `--no-publish` do not
    // need it.
    if manifest.has_sql_to_run()
        || has_runnable_connection_operators(&manifest, overrides.no_publish)
    {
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
        // Refuse any SQL file naming an internal `__arc_conn_` connection secret outside
        // `snowflake_query(...)` before any step runs or state is initialised.
        extensions.refuse_connection_secret_refs(&sql, engine)?;
    }
    let stdout_style = terminal::Style::stdout();
    // top level: a Protocol with no entry has nothing to run.
    if manifest.top_level_steps().is_empty() {
        println!("{}", stdout_style.dimmed("No steps defined."));
        return Ok(());
    }

    // Build the asset graph, before anything is initialised, so a refused Protocol leaves no
    // run behind. A step DuckDB's answer could not be read for is refused, as the refusals
    // refuse a file whose tokens could not be read: the run does not read it with arc's own
    // parser instead. A DuckDB 2 that gives no tree at all refuses here too, from the graph's
    // own questions.
    let built_graph = AssetGraph::build_with_sql(&manifest, dir, None);
    let base_asset_graph = built_graph.graph;
    let step_sqls = built_graph.sql_steps;
    let condition_sqls = built_graph.condition_sqls;
    if !base_asset_graph.unreadable.is_empty() {
        let refusals: Vec<String> = base_asset_graph
            .unreadable
            .iter()
            .map(|u| u.refusal())
            .collect();
        return Err(Error::SqlReader(refusals.join("\n")));
    }
    // A step on a connection whose SQL is not one query arc can send there is refused by
    // name: the graph holds it as touching nothing, and running it would write remotely.
    if !base_asset_graph.passthrough_refusals.is_empty() {
        return Err(Error::SqlReader(
            base_asset_graph.passthrough_refusals.join("\n"),
        ));
    }
    crate::check::refuse_check_shapes_with_sql(
        &manifest,
        dir,
        &base_asset_graph,
        Some(&step_sqls),
        Some(&condition_sqls),
    )?;
    crate::check::refuse_publish_before_error_check(&manifest, &base_asset_graph)?;
    crate::check::refuse_conditional_check_reads_outer(&manifest, dir, &base_asset_graph)?;
    crate::block::refuse_conditional_outer_asset_writes(&manifest, &base_asset_graph)?;
    crate::block::refuse_publishing_sql(&manifest, &base_asset_graph)?;
    crate::block::refuse_list_table_clashes(&manifest, &base_asset_graph)?;
    base_asset_graph.validate_no_input_writes(&manifest, dir, None)?;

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
    // Each connection's non-secret settings, for the steps' config hashes and run log.
    let descriptors = connection_descriptors(&manifest, dir, Some(&secret_resolver));
    base_asset_graph.validate_passthrough_refs(&manifest)?;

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
    #[cfg(test)]
    {
        if let Some(ref assets_dir) = assets_dir {
            pack_plan.set_store(crate::local_assets::store::AssetStore::at(
                assets_dir.clone(),
            ));
        }
        if snowflake_driver_path.is_some() {
            pack_plan.set_snowflake_driver_override(true);
        }
        if simulate_no_snowflake_driver_pack {
            pack_plan.set_simulate_no_snowflake_driver_pack(true);
        }
    }

    // Print any warnings from asset discovery (e.g. unparseable SQL).
    for warning in &base_asset_graph.warnings {
        terminal::eprintln_warning(warning);
    }

    // A case collision (two produces:/depends_on: declarations differing only by
    // case) is a manifest defect independent of anything on disk — refused before
    // anything runs, not tolerated with a warning.
    base_asset_graph.validate_no_case_collisions()?;

    // Each step comes after the steps that make what it reads.
    let step_order: Vec<String> = manifest
        .in_run_order()
        .into_iter()
        .map(|s| s.name.clone())
        .collect();
    base_asset_graph.validate_order(&step_order)?;

    // Earlier successful runs' measures are what a check reads as `measure_history`, and
    // are wanted only when a check or measure step could read them. Under `arc test` a CSV
    // stands in for them; it is read here, before anything is initialised, so a CSV
    // that cannot be read leaves no run behind.
    let reads_history = manifest
        .leaves()
        .into_iter()
        .any(|s| s.is_check() || s.is_measure());
    let history_csv = match std::env::var_os(check::MEASURE_HISTORY_ENV) {
        Some(csv) if reads_history => Some(check::history_from_csv(Path::new(&csv))?),
        _ => None,
    };

    // Unbuilt block settings (SQL inside a list, block `retry`) are read and checked, and
    // not run yet. Refused here, after each check above has had its say and before
    // anything is initialised, so the refusal leaves no run behind.
    crate::block::refuse_unbuilt(&manifest)?;

    // Validate `--secret-updates` up front before any OAuth exchange (in this run or a
    // child `run_protocol` run) can rotate a refresh token.
    if let Some(ref path) = overrides.secret_updates {
        crate::connection::snowflake_signin::validate_secret_updates_path(path).map_err(|e| {
            Error::ConnectionUnavailable {
                connection: "snowflake".to_string(),
                reason: format!(
                    "cannot write rotated Snowflake credential to {}: {e}",
                    path.display()
                ),
            }
        })?;
    }

    // Load any existing views/macros from the Protocol's database BEFORE `state.init()`
    // opens it read-write, then plan which connections each step and hook needs.
    let mut session = ConnectionSession::new_with_updates(
        &manifest,
        dir,
        &db_path,
        &secret_resolver,
        engine_version.as_ref(),
        overrides.secret_updates.clone(),
    );
    session.set_asset_options(assets);
    #[cfg(test)]
    {
        session.set_snowflake_oauth_base(snowflake_oauth_base);
        session.set_assets_dir(assets_dir);
    }
    let mut planned_connections = session.plan_needs(&manifest, dir, &step_sqls)?;
    pack_plan.add_connection_packs(
        &manifest,
        &planned_connections.steps,
        &planned_connections.hooks,
    )?;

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
    // From here a refusal has a stored run to finish: every error before the first step
    // goes through this, so none leaves a run with no outcome.
    let refuse = |e: Error| {
        let e = scrubber.scrub_error(e);
        settle_finish_run(state, &run_id, 0, "error", 0, Err(e), &scrubber).unwrap_err()
    };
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

    // Reconcile connection planning, local-connection asset reads, and staleness so a
    // skipped fresh step never overwrites `on_init`'s view/macro replacements in staleness,
    // preflight, or the hashes persisted by `StepRun`.
    let mut asset_graph;
    let mut all_produced;
    let mut staleness;
    let mut will_run;
    let mut external_cache = ExternalStalenessCache::default();
    let max_passes = manifest.in_run_order().len() + 2;
    let mut pass = 0;
    loop {
        asset_graph =
            base_asset_graph.with_local_connection_reads(&manifest, &planned_connections.steps);
        all_produced = all_produced_assets(&asset_graph);
        staleness = compute_staleness(&mut StalenessInputs {
            protocol: ProtocolAssets {
                manifest: &manifest,
                dir,
                source_dir: &effective_source_dir,
                state,
                asset_graph: &asset_graph,
                all_produced: &all_produced,
            },
            force,
            no_publish: overrides.no_publish,
            env: Some(&env_map),
            strip_env: &all_declared_secret_vars,
            secret_resolver: Some(&secret_resolver),
            scrubber: Some(&scrubber),
            resolved_params: &resolved_params,
            packs: &pack_plan,
            step_needs: Some(&planned_connections.steps),
            external_cache: Some(&mut external_cache),
            only: None,
        })
        .map_err(refuse)?;
        will_run = if overrides.no_publish {
            manifest
                .in_run_order()
                .into_iter()
                .filter(|s| staleness.stale.contains(&s.name) && !step_publishes(s))
                .map(|s| s.name.clone())
                .collect()
        } else {
            staleness.stale.clone()
        };
        let reconciled = session
            .plan_needs_for_runnable(&manifest, dir, &step_sqls, &will_run)
            .map_err(refuse)?;
        pass += 1;
        if reconciled.steps == planned_connections.steps || pass >= max_passes {
            planned_connections = reconciled;
            break;
        }
        planned_connections = reconciled;
    }

    // Re-run graph validations on the reconciled asset graph so local-connection reads
    // discovered through stored views/macros enforce publish-before-check, case-collision,
    // and step-order invariants identically to direct SQL reads. Conditional-block check
    // and outer-write rules already ran on `base_asset_graph` before `state.start_run`,
    // where direct connection-table reads carry `through_reads`; running them again on
    // `asset_graph` would misclassify local connection files added by planning (such as
    // via a block's own view or a `Needs::All` fallback) as outside assets.
    crate::check::refuse_publish_before_error_check(&manifest, &asset_graph).map_err(refuse)?;
    asset_graph.validate_no_case_collisions().map_err(refuse)?;
    asset_graph.validate_order(&step_order).map_err(refuse)?;

    // Validate local connection preludes, credentials, and extensions for connections
    // actually needed by due steps or SQL hooks (each step/hook checked on its own
    // prelude), before step 1 and without contacting Snowflake OAuth yet.
    session
        .preflight_local(
            &manifest,
            &will_run,
            &planned_connections,
            engine,
            &mut extensions,
        )
        .map_err(refuse)?;
    let run_needs = planned_connections.for_runnable(&will_run);

    // Refuse before step 1 (and before downloading packs, contacting Snowflake OAuth, or
    // running hooks) if any required secret for runnable steps, lifecycle hooks, or needed
    // connections is missing or empty.
    crate::secrets::check_missing_secrets(
        &manifest,
        &will_run,
        Some(&run_needs),
        publish,
        &secret_resolver,
    )
    .map_err(refuse)?;

    // Every pack a step or hook that will run needs, present and checked before the first
    // step and before any Snowflake OAuth exchange: downloaded where the run may, refused
    // by name where it may not. A step that is skipped needs none of its packs.
    pack_plan
        .add_connection_packs(
            &manifest,
            &planned_connections.steps,
            &planned_connections.hooks,
        )
        .map_err(refuse)?;
    let mut ensure_steps = will_run.clone();
    if pack_plan.hooks_require_packs() {
        ensure_steps.insert(crate::local_assets::run_plan::HOOK_PACK_KEY.to_string());
    }
    pack_plan.ensure(&ensure_steps, assets).map_err(refuse)?;
    #[cfg(test)]
    let resolved_sf_driver = snowflake_driver_path
        .or_else(crate::local_assets::run_plan::process_snowflake_driver_path)
        .or_else(|| pack_plan.snowflake_driver_path());
    #[cfg(not(test))]
    let resolved_sf_driver = crate::local_assets::run_plan::process_snowflake_driver_path()
        .or_else(|| pack_plan.snowflake_driver_path());
    session.set_snowflake_driver_path(resolved_sf_driver);
    session
        .preflight_snowflake_driver_available(&manifest, &will_run, &planned_connections)
        .map_err(refuse)?;
    session
        .preflight_write_operator_snowflake_sources(
            &manifest,
            &will_run,
            &planned_connections.steps,
        )
        .map_err(refuse)?;

    // Exchange Snowflake `credentials.refresh_token` credentials only after every local
    // pre-step-1 check (connections, extensions, required secrets, and local asset packs)
    // has passed, so a local or offline refusal never rotates and loses a refresh token.
    let oauth_result =
        session.preflight_snowflake_oauth(&manifest, &will_run, &planned_connections);
    session.sync_scrubber(&mut scrubber, None, &mut scrubber_out);
    let refuse = |e: Error| {
        let e = scrubber.scrub_error(e);
        settle_finish_run(state, &run_id, 0, "error", 0, Err(e), &scrubber).unwrap_err()
    };
    oauth_result.map_err(refuse)?;

    // The shared fetch cache, resolved once for the run and handed to every operator
    // step. `None` when `$ARCFORM_FETCH_CACHE` says `off` or there is no home
    // directory to put it in — a run without one behaves as every run did before the
    // cache existed, which is the comparison the cache is held to.
    let fetch_cache = crate::fetch_cache::FetchCache::from_env();
    let forwarded_secrets = std::sync::Mutex::new(Vec::<String>::new());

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
    let contract_params = contract::param_entries(&manifest.params, &dotenv_vars, cli_params);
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
                resolver: &secret_resolver,
                strip_env: &all_declared_secret_vars,
                scrubber: &scrubber,
            },
            db_path: &db_path,
            dir,
            env: &env_map,
            offline: assets.offline || crate::local_assets::run_plan::offline_from_env(),
        };
        let init_hook_res = execute_hook(
            "on_init",
            init_hook,
            &hook_run,
            &mut session,
            &mut extensions,
        );
        session.sync_scrubber(&mut scrubber, Some(&mut stream), &mut scrubber_out);
        if let Err(e) = init_hook_res {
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
            init_error =
                settle_finish_run(state, &run_id, 0, "init_failed", 0, Err(e), &scrubber).err();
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
    let mut progress = Progress {
        env_map,
        captured_hashes: HashMap::new(),
        step_outcomes: HashMap::new(),
        run_measures: IndexMap::new(),
        run_history,
        run_written: Vec::new(),
        live_stale: std::collections::HashSet::new(),
        forced_stale: std::collections::HashSet::new(),
        rechecked: None,
        recheck: false,
        yes_blocks: Vec::new(),
        list_active_files: Vec::new(),
        list_active_unowned_dirs: Vec::new(),
        list_active_tables: Vec::new(),
        deferred_list_cleanups: Vec::new(),
        step_indirect_needs: HashMap::new(),
        sql_changed_from_graph: std::collections::HashSet::new(),
        executed: 0,
        succeeded: 0,
        skipped: 0,
        total_retries: 0,
    };
    let step_loop_result = match init_error {
        Some(e) => Err(e),
        None => {
            let mut step_run = StepRun {
                manifest: &manifest,
                dir,
                effective_source_dir: &effective_source_dir,
                db_path: &db_path,
                local_catalog: &local_catalog,
                engine,
                state,
                asset_graph: &asset_graph,
                all_produced: &all_produced,
                staleness: &staleness,
                descriptors: &descriptors,
                step_needs: &planned_connections.steps,
                session: &mut session,
                pack_plan: &mut pack_plan,
                fetch_cache: fetch_cache.as_ref(),
                resolved_params: &resolved_params,
                dotenv_vars: &dotenv_vars,
                secret_resolver: &secret_resolver,
                all_declared_secret_vars: &all_declared_secret_vars,
                forwarded_secrets: &forwarded_secrets,
                synced_forwarded_len: &mut synced_forwarded_len,
                scrubber: &mut scrubber,
                extensions: &mut extensions,
                stream: &mut stream,
                overrides: &overrides,
                assets,
                force,
                publish,
                pipeline_start,
                pipeline_timeout,
                stdout_style,
            };
            // top level: each block runs its own steps through `run_block`, and each other
            // entry runs through `StepRun::run`.
            let result = manifest.top_level_steps().iter().try_for_each(|step| {
                if step.is_block() {
                    block_run::run_block(&mut step_run, step, &mut progress)
                } else {
                    step_run.run(step, &mut progress)
                }
            });
            session.sync_scrubber(&mut scrubber, Some(&mut stream), &mut scrubber_out);
            let status = result.as_ref().err().map_or("success", run_status);
            settle_finish_run(
                state,
                &run_id,
                progress.executed,
                status,
                progress.total_retries,
                result,
                &scrubber,
            )
        }
    };
    let Progress {
        env_map,
        step_outcomes,
        run_written,
        executed,
        succeeded,
        skipped,
        total_retries,
        ..
    } = progress;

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
    // `on_failure` runs rather than `on_success`. Outputs whose makers were all skipped
    // by a condition are left out rather than checked or hashed. The files are hashed
    // after the hooks.
    let skipped_outputs =
        contract::skipped_outputs_for_run(dir, &manifest, &asset_graph, &step_outcomes);
    if step_loop_result.is_ok()
        && !manifest.outputs.is_empty()
        && let Err(e) =
            contract::list_outputs_with_skipped(dir, &manifest.outputs, &skipped_outputs)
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
                        resolver: &secret_resolver,
                        strip_env: &all_declared_secret_vars,
                        scrubber: &scrubber,
                    },
                    db_path: &db_path,
                    dir,
                    env: &env_map,
                    offline: assets.offline || crate::local_assets::run_plan::offline_from_env(),
                };
                let hook_res = execute_hook(
                    "on_success",
                    success_hook,
                    &hook_run,
                    &mut session,
                    &mut extensions,
                );
                session.sync_scrubber(&mut scrubber, Some(&mut stream), &mut scrubber_out);
                if let Err(e) = hook_res {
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
                        resolver: &secret_resolver,
                        strip_env: &all_declared_secret_vars,
                        scrubber: &scrubber,
                    },
                    db_path: &db_path,
                    dir,
                    env: &failure_env,
                    offline: assets.offline || crate::local_assets::run_plan::offline_from_env(),
                };
                let hook_res = execute_hook(
                    "on_failure",
                    failure_hook,
                    &hook_run,
                    &mut session,
                    &mut extensions,
                );
                session.sync_scrubber(&mut scrubber, Some(&mut stream), &mut scrubber_out);
                if let Err(hook_err) = hook_res {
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
    // top level: a Protocol with no entry ran no step.
    let should_run_exit = init_attempted || !manifest.top_level_steps().is_empty();
    let exit_hook = manifest.hooks.on_exit.as_ref().filter(|_| should_run_exit);

    // Declared outputs are hashed after the last hook and the pin recheck, so the record
    // holds each file as the run left it; one a hook removed fails the run. With an
    // `on_exit` hook they are hashed for the record it reads, and again after it.
    let record_outputs = |result: &mut Result<()>, failed: &mut bool| {
        if result.is_err() || manifest.outputs.is_empty() {
            return Vec::new();
        }
        match contract::record_outputs_with_skipped(dir, &manifest.outputs, &skipped_outputs) {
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
                        extensions: &ExtensionRecheck,
                        scrubber: &crate::secrets::SecretScrubber| {
        let finished_at = contract::now_iso();
        let outcome = match result {
            Ok(()) => "success",
            Err(_) if succeeded > 0 => "partial",
            Err(_) => "error",
        };
        let error = result.as_ref().err().map(|e| step_error_text(e, scrubber));
        let steps_engine = manifest.has_sql_to_run().then(|| {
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
    let write_record = |record: &contract::Contract,
                        again: bool,
                        scrubber: &crate::secrets::SecretScrubber| {
        if let Err(e) = contract::write_contract_scrubbed(&runs_dir, &run_id, record, scrubber) {
            let verb = if again { "rewrite" } else { "write" };
            terminal::eprintln_warning_scrubbed(
                format!("could not {verb} run contract: {e}"),
                scrubber,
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
    let mut run_contract = build_record(&step_loop_result, outputs, &extensions, &scrubber);
    write_record(&run_contract, false, &scrubber);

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
                resolver: &secret_resolver,
                strip_env: &all_declared_secret_vars,
                scrubber: &scrubber,
            },
            db_path: &db_path,
            dir,
            env: &exit_env,
            offline: assets.offline || crate::local_assets::run_plan::offline_from_env(),
        };
        let exit_res = execute_hook(
            "on_exit",
            exit_hook,
            &hook_run,
            &mut session,
            &mut extensions,
        );
        session.sync_scrubber(&mut scrubber, Some(&mut stream), &mut scrubber_out);
        if let Err(exit_err) = exit_res {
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
        run_contract = build_record(&step_loop_result, outputs, &extensions, &scrubber);
        write_record(&run_contract, true, &scrubber);
    }

    let outcome = run_contract.run.outcome.clone();
    // The step loop recorded `success` in the state backend before the recheck and the hooks,
    // so a run the recheck or a refused hook failed records the outcome its contract gives in
    // its place.
    if changed_after_success || refused_after_success || outputs_failed {
        step_loop_result = settle_finish_run(
            state,
            &run_id,
            executed,
            &outcome,
            total_retries,
            step_loop_result,
            &scrubber,
        );
    }
    print!("{}", contract::render_dag(&run_contract));

    // A live publish's run log, uploaded beside its snapshot now the record is
    // complete. The snapshot is already committed, so a failed upload fails the run
    // and names both, and a destination that took the record before then is given the
    // failed run's in its place.
    #[cfg(feature = "http-fetch")]
    let (step_loop_result, record_address) = {
        let uploads = crate::lake::take_run_log_uploads();
        let address = uploads.first().map(|upload| upload.url.clone());
        // What the uploads publish, and how this run's copies are known if one fails.
        // Built from the record in memory, not read back from disk, so a record that
        // could not be rewritten after `on_exit` is never published as it was before.
        let published = if uploads.is_empty() {
            Err("nothing was queued".to_string())
        } else {
            published_contract(&run_contract, dir, &scrubber, manifest.check_samples)
        };
        // The record as it now stands comes from memory, not the disk, so a record that
        // could not be rewritten there is still corrected where it was published.
        let correct = |record: &contract::Contract| {
            published.as_ref().ok().and_then(|before| {
                let now = published_contract(record, dir, &scrubber, manifest.check_samples);
                let (address, uncorrected) = correct_published_run_logs(&uploads, before, &now);
                for e in &uncorrected {
                    terminal::eprintln_error_scrubbed(e, &scrubber);
                }
                address
            })
        };
        match (
            step_loop_result,
            upload_run_logs(&published, uploads.clone()),
        ) {
            (result, Ok(())) => (result, address),
            (Ok(()), Err(e)) => {
                let e = scrubber.scrub_error(e);
                // The run recorded `success` before the upload; the exit code is an error.
                // The record on disk says the same, so history, the record and the exit
                // code agree.
                run_contract.run.outcome = "error".to_string();
                run_contract.run.error = Some(step_error_text(&e, &scrubber));
                let result = settle_finish_run(
                    state,
                    &run_id,
                    executed,
                    "error",
                    total_retries,
                    Err(e),
                    &scrubber,
                );
                write_record(&run_contract, true, &scrubber);
                (result, correct(&run_contract))
            }
            (Err(e), Err(upload)) => {
                let upload = scrubber.scrub_error(upload);
                terminal::eprintln_error_scrubbed(&upload, &scrubber);
                (Err(e), correct(&run_contract))
            }
        }
    };
    #[cfg(not(feature = "http-fetch"))]
    let record_address: Option<String> = None;

    // The stream's one `run_complete` line, held until the uploads have settled the outcome.
    stream.complete(&run_contract.run.outcome);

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
            dir,
            &scrubber,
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
        write_record(&run_contract, true, &scrubber);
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
        Error::SourceAnswered { step, .. } | Error::BlockFailed { step, .. } => {
            env.insert("ARC_FAILED_STEP".to_string(), step.clone());
            env.insert("ARC_EXIT_CODE".to_string(), "1".to_string());
        }
        Error::ItemsFailed { block, .. } => {
            env.insert("ARC_FAILED_STEP".to_string(), block.clone());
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
        | Error::ConnectionSecretRefusedBeforeItRan {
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

/// The run's result after recording its outcome in the state backend. When the run
/// succeeded so far, a failed state write fails the run; when the run already has an
/// error, that error stands and the state write failure is warned on stderr.
fn settle_finish_run(
    state: &dyn StateBackend,
    run_id: &str,
    executed: usize,
    outcome: &str,
    total_retries: usize,
    run_result: Result<()>,
    scrubber: &crate::secrets::SecretScrubber,
) -> Result<()> {
    match (
        run_result,
        state.finish_run(run_id, executed, outcome, total_retries),
    ) {
        (result, Ok(())) => result,
        (Ok(()), Err(err)) => Err(scrubber.scrub_error(err)),
        (Err(run_err), Err(state_err)) => {
            terminal::eprintln_warning_scrubbed(
                format!(
                    "could not record outcome '{outcome}' for run {run_id} in run state: {state_err}"
                ),
                scrubber,
            );
            Err(run_err)
        }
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
/// Nothing is sent, and the delivery says why, when the URL's variable holds nothing, a
/// secret is named and its variable holds nothing (an unsigned post where a signed one was
/// asked for would let a receiver accept anyone's), or the payload still holds a credential
/// value or a path under the home directory.
fn send_notify(
    notify: &crate::manifest::Notify,
    record: &contract::Contract,
    address: Option<&str>,
    dir: &Path,
    scrubber: &crate::secrets::SecretScrubber,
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
    let mut scrubbed = record.clone();
    scrubber.scrub_contract(&mut scrubbed);
    let payload = match serde_json::to_value(notify::payload(&scrubbed, address)) {
        Ok(payload) => payload,
        Err(e) => return undelivered(format!("the payload could not be written: {e}")),
    };
    let body = match public_notify_payload(payload, dir, scrubber.values()) {
        Ok(body) => body,
        Err(reason) => return undelivered(reason),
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
/// Undeclared ambient values shorter than [`crate::engine::MIN_HEURISTIC_SECRET_LEN`] are
/// excluded (matching [`connection_scrub_list`]) so a short ambient flag never collapses
/// captured-value hashes; explicitly declared credentials stay at any non-blank length.
pub(crate) fn connection_secrets_with_lookup(
    manifest: &Manifest,
    lookup: &HashMap<String, String>,
) -> Vec<String> {
    use crate::connection::{PreludeMode, PreludeOptions, connection_prelude};
    if manifest.connections.is_empty() && crate::introspect::engine_is_duckdb(&manifest.engine) {
        return Vec::new();
    }
    // The folder only places relative paths, which are not secrets.
    let prelude_secrets = connection_prelude(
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
    filter_connection_secrets(manifest, lookup, prelude_secrets)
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
    read_only_connections: &[String],
) -> Result<PreflightReport> {
    let mut manifest = Manifest::load(dir)?;
    manifest.select_target(dir, target)?;
    apply_read_only_overrides(&mut manifest, read_only_connections)?;
    let mut packs = PackPlan::build(&manifest)?;
    let built = AssetGraph::build_with_sql(&manifest, dir, None);
    let db_path = manifest.db_path(dir).unwrap_or_default();
    let dotenv_vars = load_dotenv_files(dir, &manifest.dotenv);
    let resolver = crate::secrets::SecretResolver::new(None, dotenv_vars);
    let session = ConnectionSession::new(&manifest, dir, &db_path, &resolver, None);
    let planned = session.plan_needs(&manifest, dir, &built.sql_steps)?;
    packs.add_connection_packs(&manifest, &planned.steps, &planned.hooks)?;
    let mut steps: std::collections::HashSet<String> = std::collections::HashSet::new();
    if force {
        steps.extend(manifest.in_run_order().into_iter().map(|s| s.name.clone()));
    } else if !packs.is_empty() {
        let would = would_run_with(&manifest, dir, &built.graph, &packs, cli_params)?;
        steps.extend(would.stale);
        steps.extend(would.undecided);
    }
    if packs.hooks_require_packs() {
        steps.insert(crate::local_assets::run_plan::HOOK_PACK_KEY.to_string());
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

    let (runnable_steps, active_connections) = if runnable {
        let built = AssetGraph::build_with_sql(&manifest, dir, None);
        let (steps, planned) = if force {
            let db_path = manifest.db_path(dir).unwrap_or_default();
            let session = ConnectionSession::new(&manifest, dir, &db_path, &resolver, None);
            let planned = session.plan_needs(&manifest, dir, &built.sql_steps)?;
            let all_steps: std::collections::HashSet<String> = manifest
                .in_run_order()
                .into_iter()
                .map(|s| s.name.clone())
                .collect();
            (all_steps, planned)
        } else {
            let packs = PackPlan::build(&manifest)?;
            let (would, planned) = would_run_with_plan(
                &manifest,
                dir,
                &built.graph,
                &built.sql_steps,
                &packs,
                cli_params,
            )?;
            let mut active = would.stale;
            active.extend(would.undecided);
            (active, planned)
        };
        let needs = planned.for_runnable(&steps);
        (Some(steps), Some(needs))
    } else {
        (None, None)
    };

    crate::secrets::build_secrets_check_report(
        &manifest,
        runnable_steps.as_ref(),
        active_connections.as_ref(),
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

/// What attaches an operator step's connections, and what to scrub from what DuckDB
/// says of them.
struct OperatorPreludes {
    /// Attaches the connection the step names, and no other.
    prelude: crate::connection::ConnectionPrelude,
    /// Attaches, read-only, the other connections the table the step reads is made from.
    sources: crate::connection::ConnectionPrelude,
    scrub: Vec<String>,
    /// Effective connection after Snowflake OAuth exchange (holding `credentials.token`
    /// instead of `refresh_token`), when resolved for this step.
    resolved_connection: Option<crate::connection::Connection>,
    /// Effective secret lookup containing any exchanged Snowflake OAuth access token.
    resolved_env: Option<HashMap<String, String>>,
}

/// The connections an operator step needs attached: the one it names, and any that the
/// table or view it reads is itself made from, as a SQL step reading that view needs.
fn operator_needs(
    manifest: &Manifest,
    uses: &crate::operator::ConnectionUse<'_>,
    names: &std::collections::BTreeSet<String>,
    defs: &crate::connection::Definitions,
) -> crate::connection::Needs {
    let mut needs = crate::connection::Needs::none();
    needs.insert(uses.name);
    if let Some(table) = uses.reads {
        let sql = crate::operator::preview_table(table);
        let catalog = crate::connection::connection_catalog(manifest);
        let parsed = crate::introspect::read_sql_with_connections(&sql, "duckdb", None, &catalog);
        // Where what the table is made from cannot be read, the step is given no
        // source, as a plain table needs none: an unrelated connection's missing
        // credential then neither stops the run before its first step nor the step.
        let sources = crate::connection::needed(&sql, Some(&parsed), names, defs);
        if sources != crate::connection::Needs::All {
            needs.merge(sources);
        }
    }
    needs
}

#[cfg(test)]
mod operator_needs_tests {
    use super::*;

    /// What is checked before the first step is what the step is then given: the
    /// connection it names, and no other where its table's sources cannot be read.
    #[test]
    fn an_unreadable_source_asks_for_the_destination_alone() {
        let manifest = Manifest::from_yaml_str(
            "name: shop\nconnections:\n  app_db:\n    type: duckdb\n    path: app.duckdb\n  \
             other:\n    type: duckdb\n    path: other.duckdb\n",
        )
        .unwrap();
        let names = ["app_db", "other"]
            .map(str::to_string)
            .into_iter()
            .collect();
        let uses = crate::operator::ConnectionUse {
            name: "app_db",
            writes: true,
            reads: Some("region_summary"),
        };
        let needs = operator_needs(
            &manifest,
            &uses,
            &names,
            &crate::connection::Definitions::unknown(),
        );
        assert!(needs.includes("app_db"));
        assert!(!needs.includes("other"));
        assert_ne!(needs, crate::connection::Needs::All);
    }
}

/// Whether `step` is a publishing operator (`Operator::publishes`).
fn step_publishes(step: &crate::manifest::Step) -> bool {
    step.op
        .as_deref()
        .is_some_and(|op| operator::resolve(op).is_ok_and(|o| o.publishes()))
}

/// Whether the manifest holds any operator step that reaches a connection and will not be
/// skipped by `--no-publish`.
fn has_runnable_connection_operators(manifest: &Manifest, no_publish: bool) -> bool {
    manifest.leaves().iter().any(|step| {
        crate::operator::step_connection(step).is_some() && !(no_publish && step_publishes(step))
    })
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
