//! `arc run` and `arc registry run`: the working folder, overrides and secrets a run starts
//! with, and the asset report `arc run --preflight-assets` prints.

use super::*;

/// Write `arc run --preflight-assets`'s report: JSON, or a line per pack.
pub(super) fn print_preflight(
    report: &crate::local_assets::run_plan::PreflightReport,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    use crate::local_assets::format_bytes;
    if json {
        serde_json::to_writer_pretty(&mut *out, report)
            .map_err(|e| Error::Io(std::io::Error::other(e)))?;
        writeln!(out)?;
        return Ok(());
    }
    let groups = [
        ("installed", &report.satisfied),
        ("downloads without asking", &report.auto_download),
        ("needs confirmation to download", &report.confirm_required),
        ("corrupt", &report.corrupt),
    ];
    let mut any = false;
    for (label, packs) in groups {
        for pack in packs {
            any = true;
            let repair = if label == "corrupt" {
                format!(" (run `arc assets pull --force {}`)", pack.pull)
            } else {
                String::new()
            };
            writeln!(
                out,
                "{} (rev {}, {}): {label}{repair}",
                pack.pack_id,
                pack.rev,
                format_bytes(pack.download_bytes)
            )?;
        }
    }
    for pin in &report.unknown_pins {
        any = true;
        writeln!(
            out,
            "{} (rev {}): pinned at a revision this arc does not know; upgrade arc",
            pin.pack_id, pin.rev
        )?;
    }
    if !any {
        writeln!(out, "The steps that would run need no local asset pack.")?;
    }
    writeln!(
        out,
        "asset store: {} ({} free; auto-download up to {})",
        report.assets_root.display(),
        format_bytes(report.free_bytes),
        format_bytes(report.threshold_bytes)
    )?;
    Ok(())
}

/// Resolve `--input`, `--source-dir`, `--db`, `--no-publish`, `--no-notify`, and
/// `--forwarded-secret` relative to `base_dir` (startup cwd) before `enter_protocol_dir`
/// changes the working directory.
pub(super) fn resolve_run_overrides_at(
    base_dir: &Path,
    raw_inputs: &[String],
    no_publish: bool,
    no_notify: bool,
    source_dir: Option<PathBuf>,
    db: Option<PathBuf>,
    forwarded_secret_names: Vec<String>,
) -> Result<crate::runner::RunOverrides> {
    let absolutise = |p: PathBuf| {
        if p.is_relative() { base_dir.join(p) } else { p }
    };
    let inputs = crate::runner::parse_inputs(raw_inputs)?
        .into_iter()
        .map(|(name, path)| (name, absolutise(path)))
        .collect();
    Ok(crate::runner::RunOverrides {
        inputs,
        no_publish,
        no_notify,
        source_dir: source_dir.map(absolutise),
        db_override: db.map(absolutise),
        forwarded_secret_names,
        // Not paths to resolve: the caller keeps the ones it was given.
        read_only_connections: Vec::new(),
        reference: None,
        secret_updates: None,
    })
}

/// Construct the state backend for `arc run`: an explicit `--db` override uses that single
/// database directly without touching `manifest.db` or `ARCFORM_DB_DIR`.
pub(super) fn state_backend_for_run(
    manifest: &Manifest,
    dir: &Path,
    db_override: Option<&Path>,
) -> Result<DuckDbStateBackend> {
    match db_override {
        Some(db_path) => Ok(DuckDbStateBackend::new(db_path)),
        None => DuckDbStateBackend::for_protocol(manifest, dir),
    }
}

/// Build the early-failure scrubber for `arc run` from an explicit `--secrets-stdin`
/// or `--secrets-file` payload plus any non-secret-named `--forwarded-secret` keys.
pub(super) fn early_scrubber_for_run(
    input: &crate::secrets::SecretInput,
    forwarded_secrets: &[String],
) -> crate::secrets::SecretScrubber {
    let early = crate::secrets::SecretScrubber::from_secret_input(input);
    let extra = input.values_for(forwarded_secrets);
    early.merged_with(&extra)
}

/// What `arc run` was asked for, as its flags gave it: paths and `name=value` pairs are still
/// to be resolved.
pub(super) struct PipelineRun<'a> {
    pub(super) force: bool,
    pub(super) publish: bool,
    pub(super) fail_on_warn: bool,
    /// Each `--param`, as `name=value`.
    pub(super) raw_params: &'a [String],
    pub(super) assets: crate::runner::AssetRunOptions,
    pub(super) target: Option<&'a str>,
    /// Each `--input`, as `name=path`.
    pub(super) raw_inputs: &'a [String],
    pub(super) overrides: crate::runner::RunOverrides,
    pub(super) secrets_input: Option<crate::secrets::SecretInput>,
}

/// Execute the `arc run` command.
pub(super) fn run_pipeline_with_scrubber(
    dir: &Path,
    run: PipelineRun<'_>,
    scrubber_out: Option<&mut Option<crate::secrets::SecretScrubber>>,
) -> Result<()> {
    let PipelineRun {
        force,
        publish,
        fail_on_warn,
        raw_params,
        assets,
        target,
        raw_inputs,
        mut overrides,
        secrets_input,
    } = run;
    let cli_params = crate::runner::parse_params(raw_params)?;
    let startup_cwd = std::env::current_dir()?;
    let cli_overrides = resolve_run_overrides_at(
        &startup_cwd,
        raw_inputs,
        overrides.no_publish,
        overrides.no_notify,
        overrides.source_dir.take(),
        overrides.db_override.take(),
        std::mem::take(&mut overrides.forwarded_secret_names),
    )?;
    let mut resolved_inputs =
        Vec::with_capacity(overrides.inputs.len() + cli_overrides.inputs.len());
    for (name, path) in overrides.inputs {
        let abs = if path.is_relative() {
            startup_cwd.join(path)
        } else {
            path
        };
        resolved_inputs.push((name, abs));
    }
    resolved_inputs.extend(cli_overrides.inputs);
    overrides.inputs = resolved_inputs;
    overrides.source_dir = cli_overrides.source_dir;
    overrides.db_override = cli_overrides.db_override;
    overrides.forwarded_secret_names = cli_overrides.forwarded_secret_names;
    overrides.secret_updates = overrides.secret_updates.map(|p| {
        if p.is_relative() {
            startup_cwd.join(p)
        } else {
            p
        }
    });

    enter_protocol_dir(dir)?;
    let dir = std::env::current_dir()?;
    let dir = dir.as_path();
    let mut manifest = Manifest::load(dir)?;
    manifest.select_target(dir, target)?;
    let engine = DuckDbEngine;
    let state = state_backend_for_run(&manifest, dir, overrides.db_override.as_deref())?;
    crate::runner::run_with_request(
        dir,
        &engine,
        &state,
        crate::runner::RunRequest {
            force,
            cli_params: &cli_params,
            publish,
            fail_on_warn,
            assets,
            target,
            overrides,
            secrets_input,
            scrubber_out,
            #[cfg(test)]
            snowflake_oauth_base: None,
            #[cfg(test)]
            assets_dir: None,
            #[cfg(test)]
            snowflake_driver_path: None,
            #[cfg(test)]
            simulate_no_snowflake_driver_pack: false,
        },
    )
}

/// Make `dir` the working directory, as `arc run` always ran in the Protocol folder: SQL
/// steps, `command:` steps, hooks and checks read and write paths relative to it, and a step's
/// environment and the paths a run records name the folder in full (callers read it back with
/// `current_dir`). A path-valued environment variable arc reads that is relative is made absolute
/// first, so it keeps meaning the folder `arc` was started in.
pub(super) fn enter_protocol_dir(dir: &Path) -> Result<()> {
    let abs = std::path::absolute(dir)?;
    for var in [
        "ARCFORM_DB_DIR",
        "ARCFORM_HISTORY_DIR",
        "ARCFORM_ASSETS_DIR",
        "ARCFORM_ASSETS_CATALOGUE",
        "ARCFORM_FETCH_CACHE",
        "ARCFORM_REGISTRY_CACHE",
        "FINETYPE_DUCKDB_EXT",
        "ARC_DUCKDB_BIN",
        "SNOWFLAKE_ADBC_DRIVER_PATH",
    ] {
        if let Some(value) = std::env::var_os(var)
            && let Some(absolute) = absolute_env_path(var, &value)?
        {
            // SAFETY: this runs before `arc run` or `arc registry run` starts its Protocol, and
            // no thread is running yet.
            unsafe { std::env::set_var(var, absolute) };
        }
    }
    std::env::set_current_dir(&abs).map_err(|e| {
        std::io::Error::new(e.kind(), format!("cannot enter {}: {e}", abs.display()))
    })?;
    Ok(())
}

/// What the path-valued variable `var` should be set to so it keeps meaning the folder `arc`
/// was started in, or `None` when it is to stay as it is: already absolute, empty or blank, or
/// the fetch cache's `off` switch, none of which is a relative path.
pub(super) fn absolute_env_path(var: &str, value: &std::ffi::OsStr) -> Result<Option<PathBuf>> {
    let text = value.to_string_lossy();
    let not_a_path = text.trim().is_empty()
        || (var == "ARCFORM_FETCH_CACHE" && text.eq_ignore_ascii_case("off"));
    let path = Path::new(value);
    if not_a_path || !path.is_relative() {
        return Ok(None);
    }
    Ok(Some(std::path::absolute(path)?))
}

/// Run a cached registry entry from its own folder, as `arc run` runs a Protocol, then name
/// that folder: the files its steps wrote by a relative path are there, not where the command
/// was started. A failed run names it too, since earlier steps may have written files.
pub(super) fn run_registry_entry(
    prepared: &crate::registry::PreparedRun,
    force: bool,
    out: &mut impl Write,
) -> Result<()> {
    enter_protocol_dir(&prepared.dir)?;
    let dir = std::env::current_dir()?;
    let manifest = Manifest::load(&dir)?;
    let state = DuckDbStateBackend::for_protocol(&manifest, &dir)?;
    let overrides = crate::runner::RunOverrides {
        reference: Some(prepared.reference.clone()),
        ..Default::default()
    };
    let outcome = crate::runner::run_with_request(
        &dir,
        &DuckDbEngine,
        &state,
        crate::runner::RunRequest {
            force,
            cli_params: &prepared.params,
            overrides,
            ..Default::default()
        },
    );
    let named = writeln!(
        out,
        "{} {}",
        terminal::Style::stdout().dimmed("output folder:"),
        dir.display()
    );
    // The run's own failure is the one to report.
    outcome?;
    Ok(named?)
}
