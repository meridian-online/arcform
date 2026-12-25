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
use crate::state::{self, RanWith, SkipReason, StateBackend, StepStatus};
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
        let published = if uploads.is_empty() {
            Err("nothing was queued".to_string())
        } else {
            published_run_log(
                dir,
                &runs_dir,
                &run_id,
                scrubber.values(),
                manifest.check_samples,
            )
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
                let _ = state.finish_run(&run_id, executed, "error", total_retries);
                // The record on disk says the same, so history, the record and the exit
                // code agree.
                run_contract.run.outcome = "error".to_string();
                run_contract.run.error = Some(step_error_text(&e, &scrubber));
                write_record(&run_contract, true);
                (Err(e), correct(&run_contract))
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

/// Upload `record`, the run log as [`published_run_log`] gives it, to each key in
/// `uploads`, only where no object is there yet, or where the object already holds
/// these bytes (two publish steps in one run queue the same key). Every upload is
/// tried; the first failure is returned, and any other printed.
#[cfg(feature = "http-fetch")]
fn upload_run_logs(
    record: &std::result::Result<Vec<u8>, String>,
    uploads: Vec<crate::lake::RunLogUpload>,
) -> Result<()> {
    use crate::lake::store::{PutCondition, StoreError};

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

/// `<runs_dir>/<run_id>.json` as it is published: read, then given by [`public_record`].
#[cfg(feature = "http-fetch")]
fn published_run_log(
    dir: &Path,
    runs_dir: &Path,
    run_id: &str,
    secrets: &[String],
    check_samples: bool,
) -> std::result::Result<Vec<u8>, String> {
    let path = runs_dir.join(format!("{run_id}.json"));
    std::fs::read(&path)
        .map_err(|e| format!("read {}: {e}", path.display()))
        .and_then(|bytes| public_record(&bytes, dir, secrets, check_samples))
}

/// How often a published run log is tried before it is left as it is.
#[cfg(feature = "http-fetch")]
const CORRECTION_ATTEMPTS: u32 = 3;

/// `record`, the run log in memory, as it is published: the bytes [`published_run_log`] would
/// give once it is on disk.
#[cfg(feature = "http-fetch")]
fn published_contract(
    record: &contract::Contract,
    dir: &Path,
    scrubber: &crate::secrets::SecretScrubber,
    check_samples: bool,
) -> std::result::Result<Vec<u8>, String> {
    contract::contract_json_scrubbed(record, scrubber)
        .map_err(|e| e.to_string())
        .and_then(|json| public_record(json.as_bytes(), dir, scrubber.values(), check_samples))
}

/// After an upload failed: put `now`, the run log as it now stands, wherever `before`, this
/// run's earlier copy, landed, so no destination records another outcome than the run's. A
/// destination holding nothing, or a record that is not this run's, is left alone. Every
/// destination is tried, the one whose upload failed too, since its copy may have landed
/// with only the reply lost. A run that had failed before its uploads has nothing to
/// correct, so its destinations are only read, once each. Returns the address of the first
/// destination holding `now`, and an error for each that could not be corrected.
#[cfg(feature = "http-fetch")]
fn correct_published_run_logs(
    uploads: &[crate::lake::RunLogUpload],
    before: &[u8],
    now: &std::result::Result<Vec<u8>, String>,
) -> (Option<String>, Vec<Error>) {
    if now.as_deref() == Ok(before) {
        let holds = |upload: &&crate::lake::RunLogUpload| {
            let there = upload.store.get(&upload.key).ok().flatten();
            there.is_some_and(|(bytes, _)| bytes == before)
        };
        let found = uploads.iter().find(holds);
        return (found.map(|upload| upload.url.clone()), Vec::new());
    }
    let mut address = None;
    let mut uncorrected = Vec::new();
    for upload in uploads {
        let corrected = match now {
            Ok(now) => correct_published_run_log(upload, before, now),
            Err(reason) => Err(reason.clone()),
        };
        match corrected {
            Ok(true) => {
                address.get_or_insert_with(|| upload.url.clone());
            }
            Ok(false) => {}
            Err(reason) => uncorrected.push(Error::RunLogUpload {
                key: upload.key.clone(),
                snapshot_id: upload.snapshot_id,
                reason: format!(
                    "a copy written before the run failed may still be there, and could not be \
                     replaced: {reason}"
                ),
            }),
        }
    }
    (address, uncorrected)
}

/// Replace `before` with `now` at `upload`'s key, and say whether the key holds `now`. Each
/// attempt reads the object again, so the write is conditional on the bytes it just saw.
#[cfg(feature = "http-fetch")]
fn correct_published_run_log(
    upload: &crate::lake::RunLogUpload,
    before: &[u8],
    now: &[u8],
) -> std::result::Result<bool, String> {
    use crate::lake::store::PutCondition;

    let mut attempt = 1;
    loop {
        let written = match upload.store.get(&upload.key) {
            Ok(Some((there, _))) if there == now => return Ok(true),
            Ok(Some((there, etag))) if there == before => upload
                .store
                .put(&upload.key, now, PutCondition::IfMatch(etag), None)
                .map(|_| ()),
            Ok(_) => return Ok(false),
            Err(e) => Err(e),
        };
        match written {
            Ok(()) => return Ok(true),
            Err(e) if attempt == CORRECTION_ATTEMPTS => return Err(e.to_string()),
            Err(_) => std::thread::sleep(Duration::from_millis(250 * u64::from(attempt))),
        }
        attempt += 1;
    }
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
/// - A value it names that an earlier step captured with `output:` is not the one it last
///   read (see [`capture_staleness`])
/// - It captures a value that a skippable step which may run names: the value is not kept
///   between runs, so that step would otherwise find it unset
/// - An upstream step (via the asset graph, or by capturing a value this step names) is
///   stale (downstream propagation). Such a step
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
        for step in manifest.top_level_steps() {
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
    for step in manifest.top_level_steps() {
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

        if hash_check != HashCheck::Stale
            && let Some(reason) = capture_staleness(step, manifest.top_level_steps(), dir, state)?
        {
            hash_check = HashCheck::Stale;
            stale_reasons.insert(step.name.clone(), reason);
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

    // Which earlier steps capture a value each skippable step names. A source that cannot
    // be read has already made its step stale.
    let captures: HashMap<&str, std::collections::BTreeMap<String, &crate::manifest::Step>> =
        manifest
            .top_level_steps()
            .iter()
            .filter(|s| step_can_skip(s))
            .filter_map(|s| {
                let named = step_captures(s, manifest.top_level_steps(), dir)?;
                (!named.is_empty()).then_some((s.name.as_str(), named))
            })
            .collect();
    let downstream_of = |roots: &[String]| downstream_steps(roots, asset_graph, &captures);

    // Phase 2: Downstream propagation.
    let directly_stale: Vec<String> = stale.iter().cloned().collect();
    let downstream = downstream_of(&directly_stale);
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
        for (step_pos, step) in manifest.top_level_steps().iter().enumerate() {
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
            let already_rebuilding = manifest.top_level_steps()[..step_pos]
                .iter()
                .any(|earlier| {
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
            if let Some(creator) =
                manifest.top_level_steps()[..step_pos]
                    .iter()
                    .rev()
                    .find(|earlier| {
                        asset_graph
                            .steps
                            .get(&earlier.name)
                            .is_some_and(|sa| sa.creates.contains(&target_lower))
                    })
            {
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
                for ds in downstream_of(&[creator_name]) {
                    stale.insert(ds);
                }
                pulled_any = true;
            }
        }
    }

    // Phase 2c: A captured value lives only as long as the run, so a skippable step that may
    // run needs the steps whose values it names to run too. That includes a step stale only
    // because of its upstream: whether it runs is settled at its turn, after the commands
    // before it have been skipped or run. Each step brought in can make more steps stale,
    // which may name other values, so this repeats until nothing is added.
    loop {
        let mut pulled: Vec<String> = Vec::new();
        for reader in manifest.top_level_steps() {
            if !stale.contains(&reader.name) {
                continue;
            }
            for capturer in captures
                .get(reader.name.as_str())
                .into_iter()
                .flat_map(|named| named.values())
            {
                let provisional = reasons.remove(&capturer.name).is_some();
                if stale.insert(capturer.name.clone()) || provisional {
                    stale_reasons
                        .entry(capturer.name.clone())
                        .or_insert_with(|| {
                            format!("step '{}' needs the value it captures", reader.name)
                        });
                    pulled.push(capturer.name.clone());
                }
            }
        }
        if pulled.is_empty() {
            break;
        }
        stale.extend(downstream_of(&pulled));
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
    undecided.extend(downstream_of(&undecided_roots));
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
    if manifest_params.is_empty() {
        return Some(std::collections::BTreeSet::new());
    }
    let texts = step_env_texts(step, dir)?;
    Some(
        manifest_params
            .keys()
            .filter(|name| names_env_param(&texts, name))
            .cloned()
            .collect(),
    )
}

/// Whether any of `texts` names `ARC_PARAM_<NAME_UPPERCASED>`.
fn names_env_param(texts: &[String], name: &str) -> bool {
    let env_key = format!("ARC_PARAM_{}", name.to_uppercase());
    texts.iter().any(|t| contains_ident(t, &env_key))
}

/// The texts [`step_referenced_params`] scans for `step`, or `None` when one cannot be read.
fn step_env_texts(step: &crate::manifest::Step, dir: &Path) -> Option<Vec<String>> {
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

    Some(texts)
}

/// What the keys for captured values start with in a step's `param_hash` map, beside the
/// manifest parameters'.
const CAPTURE_KEY: &str = "output:";
/// The key a step that captures a value keeps that value's hash under.
const CAPTURED_KEY: &str = "output:captured";
/// What the key for a captured value a step read starts with; the upper-cased name follows.
const CAPTURE_READ_KEY: &str = "output:read:";

/// The hash the state keeps of a captured value. Every declared secret in it is replaced
/// first, because the state never holds a hash of one.
fn captured_hash(value: &str, scrubber: &crate::secrets::SecretScrubber) -> String {
    state::content_hash(scrubber.scrub(value).as_bytes())
}

/// The captured values `step` names through `ARC_PARAM_<NAME>`, found as
/// [`step_referenced_params`] finds a parameter: each upper-cased name, with the step that
/// captures it. When several earlier steps capture one name the last is the one read.
/// `None` when the step's source cannot be read.
fn step_captures<'a>(
    step: &crate::manifest::Step,
    steps: &'a [crate::manifest::Step],
    dir: &Path,
) -> Option<std::collections::BTreeMap<String, &'a crate::manifest::Step>> {
    let mut captures: std::collections::BTreeMap<String, &crate::manifest::Step> = steps
        .iter()
        .take_while(|s| s.name != step.name)
        .filter_map(|s| Some((s.output.as_ref()?.to_uppercase(), s)))
        .collect();
    if !captures.is_empty() {
        let texts = step_env_texts(step, dir)?;
        captures.retain(|name, _| names_env_param(&texts, name));
    }
    Some(captures)
}

/// `param_hash` with the captured values added: the one `step` captured itself, and each
/// one it read. `captured` holds this run's, by the step that captured it. A value whose
/// step was skipped was not there to read, so it is left out rather than claimed.
fn with_captures(
    param_hash: String,
    step: &crate::manifest::Step,
    steps: &[crate::manifest::Step],
    dir: &Path,
    captured: &HashMap<String, String>,
) -> String {
    let Some(named) = step_captures(step, steps, dir) else {
        return param_hash;
    };
    let mut added: Vec<(String, &String)> = named
        .iter()
        .filter_map(|(name, by)| {
            Some((format!("{CAPTURE_READ_KEY}{name}"), captured.get(&by.name)?))
        })
        .collect();
    if step.output.is_some()
        && let Some(own) = captured.get(&step.name)
    {
        added.push((CAPTURED_KEY.to_string(), own));
    }
    if added.is_empty() {
        return param_hash;
    }
    let mut map: std::collections::BTreeMap<String, String> = if param_hash.is_empty() {
        std::collections::BTreeMap::new()
    } else {
        match serde_json::from_str(&param_hash) {
            Ok(map) => map,
            Err(_) => return param_hash,
        }
    };
    map.extend(added.into_iter().map(|(k, v)| (k, v.clone())));
    serde_json::to_string(&map).unwrap_or(param_hash)
}

/// The `param_hash` map the state holds for the step called `name`: empty when it holds none.
fn recorded_params(
    name: &str,
    state: &dyn StateBackend,
) -> Result<std::collections::BTreeMap<String, String>> {
    Ok(state
        .get_step_state(name)?
        .and_then(|row| serde_json::from_str(&row.param_hash).ok())
        .unwrap_or_default())
}

/// Why a captured value `step` names is not the one it read at its last success, or `None`
/// when each is. The value now is the last one its step captured, in this run or an
/// earlier one. A step that last ran before arc recorded what it captured is not compared.
/// A value the step read that no earlier step captures any more is a change too.
fn capture_staleness(
    step: &crate::manifest::Step,
    steps: &[crate::manifest::Step],
    dir: &Path,
    state: &dyn StateBackend,
) -> Result<Option<String>> {
    let Some(named) = step_captures(step, steps, dir) else {
        return Ok(Some(
            "step source could not be read for parameters".to_string(),
        ));
    };
    let read = recorded_params(&step.name, state)?;
    if let Some(gone) = read
        .keys()
        .filter_map(|key| key.strip_prefix(CAPTURE_READ_KEY))
        .find(|name| !named.contains_key(*name))
    {
        return Ok(Some(format!(
            "output '{}' is no longer captured",
            gone.to_lowercase()
        )));
    }
    for (name, by) in &named {
        let Some(now) = recorded_params(&by.name, state)?.remove(CAPTURED_KEY) else {
            continue;
        };
        let shown = by.output.as_deref().unwrap_or(name);
        match read.get(&format!("{CAPTURE_READ_KEY}{name}")) {
            Some(then) if *then == now => {}
            Some(_) => return Ok(Some(format!("output '{shown}' changed"))),
            None => {
                return Ok(Some(format!(
                    "output '{shown}' not recorded at the step's last run"
                )));
            }
        }
    }
    Ok(None)
}

/// `roots` and every step downstream of one: through an asset, or by naming a value it
/// captures.
fn downstream_steps(
    roots: &[String],
    asset_graph: &AssetGraph,
    captures: &HashMap<&str, std::collections::BTreeMap<String, &crate::manifest::Step>>,
) -> std::collections::HashSet<String> {
    let mut found: std::collections::HashSet<String> = roots.iter().cloned().collect();
    loop {
        let from: Vec<String> = found.iter().cloned().collect();
        found.extend(asset_graph.downstream_steps(&from));
        let readers: Vec<String> = captures
            .iter()
            .filter(|(name, named)| {
                !found.contains(**name) && named.values().any(|by| found.contains(&by.name))
            })
            .map(|(name, _)| name.to_string())
            .collect();
        if readers.is_empty() {
            return found;
        }
        found.extend(readers);
    }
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
        .filter(|k| !referenced.contains(*k) && !k.starts_with(CAPTURE_KEY))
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
    /// `tests::step_kinds::every_precondition_gated_command_step_in_the_examples_declares_an_ordering_token`.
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
    crate::ingress_meta::drop_sidecars(pattern, &mut matches);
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
/// captured reaches every later step outside any asset. The exception is a step whose
/// captured value this one names, which [`capture_staleness`] compares by the value.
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
    // One whose value this step names is compared by that value instead (see
    // [`capture_staleness`]).
    let named = step_captures(step, steps, dir).unwrap_or_default();
    for name in upstream {
        if named.values().any(|by| &by.name == name) {
            continue;
        }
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
/// - each captured value it names must be the one it last read (see
///   [`capture_staleness`]).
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
    if capture_staleness(step, steps, dir, state)?.is_some() {
        return Ok(false);
    }
    Ok(
        upstream_input_hash(step, steps, dir, state, asset_graph, all_produced)?
            .is_some_and(|now| now == prior.input_hash),
    )
}

#[cfg(all(test, feature = "http-fetch"))]
mod run_log_upload_tests;

#[cfg(test)]
mod tests;
