//! `run_protocol@1` — invoke another Protocol in an isolated workspace and take back its
//! declared outputs and check outcomes.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_yaml::Value;

use super::{ExtraConfigHash, OpAssets, OpContext, Operator};
use crate::asset_kind::AssetKind;
use crate::contract::{self, ChildRunInfo, Contract, OutputEntry};
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::manifest::{
    InputKind, Manifest, check_protocol_name, normalize_declared_path,
    validate_relative_output_paths,
};
use crate::subflow::{
    MAX_SUBFLOW_DEPTH, ProtocolRef, SUBFLOW_DEPTH_ENV, SUBFLOW_STACK_ENV, canonicalize_inside,
    check_cycle_and_depth, hand_back_output_zero_copy, is_recorded_staged_entry,
    parse_protocol_ref, read_staged_inputs, remove_staged_path, resolve_protocol,
    resolve_staged_input, step_workspace_key_for, sync_authored_files_excluding,
    write_staged_inputs,
};

const NAME: &str = "run_protocol";
const STDERR_TAIL_BYTES: usize = 4_000;
const STDERR_GRACE: Duration = Duration::from_secs(2);

/// Parent process environment variables forwarded into a child `arc run` (never dotenv,
/// `ARC_PUBLISH`, `ARC_INPUT_*`, `ARC_TEST_ERROR_FILE`, or `ARC_MEASURE_HISTORY`).
const ALLOWED_ENV_VARS: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
    "ARC_DUCKDB_BIN",
    "FINETYPE_BIN",
    "FINETYPE_DUCKDB_EXT",
    "SNOWFLAKE_ADBC_DRIVER_PATH",
    "ARCFORM_ASSETS_DIR",
    "ARCFORM_ASSETS_CATALOGUE",
    "ARCFORM_FETCH_CACHE",
    "ARCFORM_DB_DIR",
    "ARCFORM_OFFLINE",
    "NO_COLOR",
];

/// Reserved runtime environment variable names that `with.secrets` cannot declare.
const RESERVED_SECRET_VARS: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
    "DUCKDB_AGENT_MODE",
];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RunProtocolConfig {
    pub(crate) protocol: String,
    #[serde(default)]
    pub(crate) params: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) inputs: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) outputs: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) secrets: Vec<String>,
    #[serde(default)]
    pub(crate) allow_publish: bool,
}

impl RunProtocolConfig {
    fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone())
            .map_err(|e| Error::ManifestValidation(format!("{NAME}: invalid `with:` config: {e}")))
    }

    pub(crate) fn parse_and_validate(with: &Value) -> Result<Self> {
        let cfg = Self::parse(with)?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        parse_protocol_ref(&self.protocol)?;

        for key in self.params.keys() {
            if key.trim().is_empty() || key.trim() != key || key.contains('=') || key.contains('\0')
            {
                return Err(Error::ManifestValidation(format!(
                    "{NAME}: invalid parameter name '{key}'"
                )));
            }
        }

        for (slot, parent_rel) in &self.inputs {
            check_protocol_name(slot).map_err(|e| match e {
                Error::ManifestValidation(msg) => {
                    Error::ManifestValidation(format!("{NAME}: inputs.{slot}: {msg}"))
                }
                other => other,
            })?;
            validate_relative_output_paths(std::slice::from_ref(parent_rel), "with.inputs")?;
        }

        if !self.outputs.is_empty() {
            let child_keys: Vec<String> = self.outputs.keys().cloned().collect();
            validate_relative_output_paths(&child_keys, "with.outputs")?;
            let parent_dests: Vec<String> = self.outputs.values().cloned().collect();
            validate_relative_output_paths(&parent_dests, "with.outputs")?;
        }

        for secret in &self.secrets {
            validate_secret_name(secret)?;
        }

        Ok(())
    }
}

fn validate_secret_name(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let valid_ident = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid_ident {
        return Err(Error::ManifestValidation(format!(
            "{NAME}: secret '{name}' must match [A-Za-z_][A-Za-z0-9_]*"
        )));
    }
    if name.starts_with("ARC_") {
        return Err(Error::ManifestValidation(format!(
            "{NAME}: secret '{name}' cannot start with 'ARC_'"
        )));
    }
    if RESERVED_SECRET_VARS.contains(&name) {
        return Err(Error::ManifestValidation(format!(
            "{NAME}: secret '{name}' names a reserved runtime environment variable"
        )));
    }
    Ok(())
}

fn path_asset_kind(path: &str) -> AssetKind {
    if path.ends_with('/') {
        AssetKind::Directory
    } else {
        AssetKind::File
    }
}

pub(crate) struct RunProtocol;

impl Operator for RunProtocol {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = RunProtocolConfig::parse_and_validate(with)?;
        let mut assets = OpAssets::default();
        for parent_rel in cfg.inputs.values() {
            assets.record_reads(parent_rel.clone(), path_asset_kind(parent_rel));
        }
        for parent_dest in cfg.outputs.values() {
            assets.record_produces(parent_dest.clone(), path_asset_kind(parent_dest));
        }
        Ok(assets)
    }

    fn always_runs_for(&self, with: &Value) -> bool {
        match RunProtocolConfig::parse(with) {
            Ok(cfg) => cfg.outputs.is_empty() || cfg.allow_publish,
            Err(_) => true,
        }
    }

    fn extra_config_hash(&self, with: &Value, source_dir: &Path) -> ExtraConfigHash {
        let Ok(cfg) = RunProtocolConfig::parse(with) else {
            return ExtraConfigHash::AlwaysStale;
        };
        let Ok(proto_ref) = parse_protocol_ref(&cfg.protocol) else {
            return ExtraConfigHash::AlwaysStale;
        };
        match proto_ref {
            ProtocolRef::Registry { .. } => ExtraConfigHash::AlwaysStale,
            ProtocolRef::Local(_) => match resolve_protocol(&proto_ref, source_dir) {
                Ok(resolved) => {
                    let Ok(child_manifest) = Manifest::load(&resolved.source_dir) else {
                        return ExtraConfigHash::AlwaysStale;
                    };
                    let mut active = BTreeSet::new();
                    match child_has_external_freshness(
                        &resolved.source_dir,
                        &child_manifest,
                        cfg.allow_publish,
                        &mut active,
                        0,
                    ) {
                        Ok(false) => ExtraConfigHash::Digest(resolved.source_hash),
                        Ok(true) | Err(_) => ExtraConfigHash::AlwaysStale,
                    }
                }
                Err(_) => ExtraConfigHash::AlwaysStale,
            },
        }
    }

    fn required_secrets(&self, with: &Value) -> Result<Vec<crate::secrets::SecretRequirement>> {
        let cfg = RunProtocolConfig::parse_and_validate(with)?;
        Ok(cfg
            .secrets
            .into_iter()
            .map(|env_var| crate::secrets::SecretRequirement {
                slot: env_var.clone(),
                env_var,
                group_kind: Some("single".to_string()),
                required: true,
                sensitive: true,
            })
            .collect())
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        #[cfg(test)]
        if test_run_hook::is_set() {
            return test_run_hook::run(with, ctx);
        }
        let cfg = RunProtocolConfig::parse_and_validate(with)?;
        let protected = crate::protocol_files::ProtectedTargets::scan(ctx.dir);
        for parent_dest in cfg.outputs.values() {
            let dst = ctx.dir.join(parent_dest.trim_end_matches('/'));
            if let Some(own) = protected.check(&dst) {
                return Err(Error::ManifestValidation(format!(
                    "{NAME}: `outputs: {parent_dest}` is a Protocol's {own}, and the step does \
                     not write over a spec or a version log"
                )));
            }
            if std::fs::symlink_metadata(&dst).is_ok_and(|m| m.file_type().is_dir())
                && let Some(own) = protected.check_dir(&dst)
            {
                return Err(Error::ManifestValidation(format!(
                    "{NAME}: `outputs: {parent_dest}` holds a Protocol's {own}, and the step does \
                     not write over a spec or a version log"
                )));
            }
        }
        let proto_ref = parse_protocol_ref(&cfg.protocol)?;
        let resolved = resolve_protocol(&proto_ref, ctx.source_dir)?;

        let caller_canon = std::fs::canonicalize(ctx.source_dir).map_err(|e| Error::FileRead {
            path: ctx.source_dir.to_path_buf(),
            source: e,
        })?;
        let caller_canonical_id = caller_canon.to_string_lossy().into_owned();
        let stack_env = ctx
            .env
            .get(SUBFLOW_STACK_ENV)
            .cloned()
            .or_else(|| std::env::var(SUBFLOW_STACK_ENV).ok());
        let depth_env = ctx
            .env
            .get(SUBFLOW_DEPTH_ENV)
            .cloned()
            .or_else(|| std::env::var(SUBFLOW_DEPTH_ENV).ok());
        let (next_stack, next_depth) = check_cycle_and_depth(
            stack_env.as_deref(),
            depth_env.as_deref(),
            &caller_canonical_id,
            &resolved.canonical_id,
        )?;

        let child_manifest = Manifest::load(&resolved.source_dir)?;
        validate_child_boundary(&cfg, &child_manifest, &resolved.source_dir, ctx.step_name)?;

        let resolved_secrets = resolve_secrets(&cfg.secrets, ctx)?;
        let forwarded_values: Vec<String> = if resolved_secrets.is_empty() {
            Vec::new()
        } else {
            let mut forwarded = ctx
                .forwarded_secrets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut vals = Vec::with_capacity(resolved_secrets.len());
            for (_, value) in &resolved_secrets {
                forwarded.push(value.clone());
                vals.push(value.clone());
            }
            vals
        };
        let mut child_scrubber = ctx.scrubber.merged_with(&forwarded_values);

        let resolved_inputs = resolve_parent_inputs(&cfg, &child_manifest, ctx)?;

        let step_key =
            step_workspace_key_for(ctx.step_name, ctx.workspace_key.unwrap_or(ctx.step_name));
        let subflows_root = ctx.dir.join("build").join(".arcform").join("subflows");
        let _ = canonicalize_inside(ctx.dir, &subflows_root)?;
        let step_root = subflows_root.join(&step_key);
        let work_dir_raw = step_root.join("work");
        let db_dir_raw = step_root.join("db");
        let canon_work_dir = canonicalize_inside(ctx.dir, &work_dir_raw)?;
        let canon_db_dir = canonicalize_inside(ctx.dir, &db_dir_raw)?;
        std::fs::create_dir_all(&canon_db_dir)?;
        let mut staged_map = read_staged_inputs(&canon_work_dir);
        let mut staged_dirty = false;
        for (slot, spec) in &child_manifest.inputs {
            if cfg.inputs.contains_key(slot) || !staged_map.contains_key(slot) {
                continue;
            }
            let norm_rel = normalize_declared_path(&spec.path);
            if !norm_rel.is_empty() && norm_rel != "." {
                let work_slot = canon_work_dir.join(&norm_rel);
                let parent = work_slot.parent().unwrap_or(&canon_work_dir);
                if crate::protocol_files::resolves_inside(&canon_work_dir, parent)?
                    && is_recorded_staged_entry(&staged_map, slot, &work_slot)
                {
                    remove_staged_path(&work_slot)?;
                }
            }
            staged_map.remove(slot);
            staged_dirty = true;
        }
        if staged_dirty {
            write_staged_inputs(&canon_work_dir, &staged_map)?;
        }
        let supplied_child_input_paths: BTreeSet<String> = cfg
            .inputs
            .keys()
            .filter_map(|slot| {
                child_manifest
                    .inputs
                    .get(slot)
                    .map(|spec| normalize_declared_path(&spec.path))
            })
            .filter(|p| !p.is_empty() && p != ".")
            .collect();
        sync_authored_files_excluding(
            &resolved.source_dir,
            &canon_work_dir,
            &child_manifest,
            &supplied_child_input_paths,
        )?;
        let canon_work_dir = canonicalize_inside(ctx.dir, &work_dir_raw)?;
        let canon_db_dir = canonicalize_inside(ctx.dir, &db_dir_raw)?;
        let child_db_path = canon_db_dir.join(format!("{}.duckdb", child_manifest.name));

        let child_runs_dir = contract::runs_dir(&canon_work_dir);
        let existing_logs = snapshot_run_log_names(&child_runs_dir);

        let forwarded_secret_names: Vec<String> = {
            let mut seen = BTreeSet::new();
            resolved_secrets
                .iter()
                .filter(|(name, _)| seen.insert(name.as_str()))
                .map(|(name, _)| name.clone())
                .collect()
        };
        let stdin_payload = build_secrets_stdin_payload(&resolved_secrets)?;

        // Only pass a private mode-0700 `--secret-updates` file when this step explicitly
        // forwards secrets to the child, and filter returned keys strictly to
        // `forwarded_secret_names` so a child can never overwrite unforwarded parent secrets.
        let child_updates_dir = if !forwarded_secret_names.is_empty() {
            Some(crate::inspect::ScratchDir::new()?)
        } else {
            None
        };
        let child_updates_path = child_updates_dir
            .as_ref()
            .map(|dir| dir.path().join("updates.json"));

        let mut cmd = build_child_command(ChildCommandSpec {
            executable: &crate::shell::arc_executable(),
            work_dir: &canon_work_dir,
            db_path: &child_db_path,
            source_dir: &resolved.source_dir,
            cfg: &cfg,
            resolved_inputs: &resolved_inputs,
            forwarded_secret_names: &forwarded_secret_names,
            secret_updates: child_updates_path.as_deref(),
            next_stack: &next_stack,
            next_depth,
            force: ctx.force,
            publish: ctx.publish,
            no_publish: ctx.no_publish,
            offline: ctx.offline,
            assets: ctx.assets,
        });

        let exec_res = execute_child_command(&mut cmd, stdin_payload, ctx.timeout, ctx.step_name);

        // Harvest any rotated secrets the child persisted BEFORE returning any error or
        // formatting stderr, filtered strictly to `forwarded_secret_names`, so rotated
        // forwarded tokens reach the parent's cache, scrubber and `--secret-updates` file
        // even when the child fails or times out, while unforwarded keys are ignored.
        if let Some(ref updates_path) = child_updates_path
            && let Ok(raw_updates) =
                crate::connection::snowflake_signin::read_secret_updates(updates_path)
        {
            let allowed: BTreeSet<&str> =
                forwarded_secret_names.iter().map(String::as_str).collect();
            let updates: BTreeMap<String, String> = raw_updates
                .into_iter()
                .filter(|(var, _)| allowed.contains(var.as_str()))
                .collect();
            if !updates.is_empty() {
                let new_vals: Vec<String> = updates.values().cloned().collect();
                {
                    let mut forwarded = ctx
                        .forwarded_secrets
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    forwarded.extend(new_vals.iter().cloned());
                }
                child_scrubber = child_scrubber.merged_with(&new_vals);
                if let Some(sink) = ctx.rotated_secrets {
                    let mut guard = sink
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    for (var, val) in updates {
                        guard.insert(var, val);
                    }
                }
            }
        }
        drop(child_updates_dir);

        let (status, stderr_tail) = exec_res?;

        finalize_child_run_with_scrubber(
            ctx,
            &child_scrubber,
            &cfg,
            FinishedChild {
                protocol_name: &child_manifest.name,
                revision: resolved.revision.as_deref(),
                source_hash: &resolved.source_hash,
                step_key: &step_key,
                work_dir: &canon_work_dir,
                existing_logs: &existing_logs,
            },
            status,
            &stderr_tail,
        )
    }
}

/// Check whether a local child Protocol (or any transitive local subflow it invokes) has
/// steps whose freshness depends on state outside authored files and supplied `inputs:`
/// (such as `command:` steps, `preconditions:`, ingress/remote reads, or non-publishing
/// `always_runs` operators).
fn child_has_external_freshness(
    source_dir: &Path,
    manifest: &Manifest,
    allow_publish: bool,
    active_path: &mut BTreeSet<PathBuf>,
    depth: usize,
) -> Result<bool> {
    let canon_source = std::fs::canonicalize(source_dir)?;
    if !active_path.insert(canon_source.clone()) {
        return Err(Error::ManifestValidation(format!(
            "subflow cycle detected at '{}'",
            canon_source.display()
        )));
    }
    let result = child_has_external_freshness_inner(
        &canon_source,
        manifest,
        allow_publish,
        active_path,
        depth,
    );
    active_path.remove(&canon_source);
    result
}

fn child_has_external_freshness_inner(
    canon_source: &Path,
    manifest: &Manifest,
    allow_publish: bool,
    active_path: &mut BTreeSet<PathBuf>,
    depth: usize,
) -> Result<bool> {
    let remote_connection_names: BTreeSet<&str> = manifest
        .connections
        .iter()
        .filter(|(_, conn)| {
            !conn.r#type.is_local_file(conn.path.as_deref())
                || (conn.r#type == crate::connection::ConnectionType::Ducklake
                    && conn
                        .options
                        .get("data_path")
                        .is_some_and(|dp| !conn.r#type.is_local_file(Some(dp))))
        })
        .map(|(name, _)| name.as_str())
        .collect();

    // A block's list and condition are read when the run reaches them, and a wait asks
    // on each run, so nothing recorded can say the child would do nothing.
    if manifest.blocks().next().is_some() || manifest.leaves().iter().any(|s| s.wait.is_some()) {
        return Ok(true);
    }

    let mut skipped_publish_steps = BTreeSet::new();
    for step in manifest.leaves() {
        if step.command.is_some()
            || !step.preconditions.is_empty()
            || step
                .connection
                .as_deref()
                .is_some_and(|name| remote_connection_names.contains(name))
        {
            return Ok(true);
        }
        if let Some(op_ref) = step.op.as_deref() {
            let op = crate::operator::resolve(op_ref)?;
            let with = step.with.as_ref().unwrap_or(&Value::Null);
            if op.name() == NAME {
                let nested_cfg = RunProtocolConfig::parse(with)?;
                let nested_ref = parse_protocol_ref(&nested_cfg.protocol)?;
                match nested_ref {
                    ProtocolRef::Registry { .. } => return Ok(true),
                    ProtocolRef::Local(rel) => {
                        if nested_cfg.outputs.is_empty()
                            || (nested_cfg.allow_publish && allow_publish)
                        {
                            return Ok(true);
                        }
                        if depth >= MAX_SUBFLOW_DEPTH {
                            return Err(Error::ManifestValidation(format!(
                                "maximum subflow nesting depth ({MAX_SUBFLOW_DEPTH}) exceeded at step '{}'",
                                step.name
                            )));
                        }
                        let candidate = canon_source.join(&rel);
                        let child_canon =
                            std::fs::canonicalize(&candidate).map_err(|e| Error::FileRead {
                                path: candidate,
                                source: e,
                            })?;
                        if !child_canon.is_dir() {
                            return Err(Error::ManifestValidation(format!(
                                "subflow path '{}' is not a directory",
                                child_canon.display()
                            )));
                        }
                        if active_path.contains(&child_canon) {
                            return Err(Error::ManifestValidation(format!(
                                "subflow cycle detected: step '{}' in '{}' resolves to '{}', which is already active",
                                step.name,
                                canon_source.display(),
                                child_canon.display()
                            )));
                        }
                        let child_manifest = Manifest::load(&child_canon)?;
                        let child_allow_publish = allow_publish && nested_cfg.allow_publish;
                        if child_has_external_freshness(
                            &child_canon,
                            &child_manifest,
                            child_allow_publish,
                            active_path,
                            depth + 1,
                        )? {
                            return Ok(true);
                        }
                    }
                }
            } else {
                if op.publishes() && !allow_publish {
                    skipped_publish_steps.insert(step.name.as_str());
                    continue;
                }
                if op.ingress() || op.always_runs_for(with) {
                    return Ok(true);
                }
            }
        }
    }

    let built = crate::asset::AssetGraph::build_with_sql(manifest, canon_source, None);
    if !built.graph.unreadable.is_empty()
        || !built.graph.passthrough_refusals.is_empty()
        || manifest
            .leaves()
            .into_iter()
            .any(|s| s.sql_file().is_some() && !built.sql_steps.contains_key(&s.name))
    {
        return Ok(true);
    }

    let remote_ducklake_catalogs: BTreeSet<String> = manifest
        .connections
        .values()
        .filter(|conn| {
            conn.r#type == crate::connection::ConnectionType::Ducklake
                && conn
                    .options
                    .get("data_path")
                    .is_some_and(|dp| !conn.r#type.is_local_file(Some(dp)))
        })
        .filter_map(|conn| {
            conn.path
                .as_deref()
                .filter(|p| conn.r#type.is_local_file(Some(p)))
                .map(|p| crate::connection::ducklake_catalogue(p).to_lowercase())
        })
        .collect();

    for step in manifest.leaves() {
        if skipped_publish_steps.contains(step.name.as_str()) {
            continue;
        }
        let Some(step_assets) = built.graph.steps.get(&step.name) else {
            continue;
        };
        if step_assets
            .reads
            .iter()
            .chain(&step_assets.produces)
            .any(|asset| {
                step_assets.declared_kind.get(asset) == Some(&AssetKind::Remote)
                    || remote_ducklake_catalogs.contains(asset)
            })
        {
            return Ok(true);
        }
    }

    let connections = crate::connection::connection_catalog(manifest);
    for hook in [
        &manifest.hooks.on_init,
        &manifest.hooks.on_success,
        &manifest.hooks.on_failure,
        &manifest.hooks.on_exit,
    ]
    .into_iter()
    .flatten()
    {
        if hook.command.is_some()
            || hook
                .connection
                .as_deref()
                .is_some_and(|name| remote_connection_names.contains(name))
        {
            return Ok(true);
        }
        if let Some(op_ref) = hook.op.as_deref() {
            let op = crate::operator::resolve(op_ref)?;
            let with = hook.with.as_ref().unwrap_or(&Value::Null);
            if op.name() == NAME || op.ingress() || op.always_runs_for(with) {
                return Ok(true);
            }
        }
        if let Some(sql_path) = hook.sql.as_deref() {
            let Ok(sql_content) = std::fs::read_to_string(canon_source.join(sql_path)) else {
                return Ok(true);
            };
            let Ok(step_sql) =
                crate::asset::read_step_sql(manifest, hook, &sql_content, None, &connections)
            else {
                return Ok(true);
            };
            let assets = step_sql.merged();
            if assets.inputs.iter().chain(&assets.outputs).any(|asset| {
                assets.kinds.get(asset) == Some(&AssetKind::Remote)
                    || remote_ducklake_catalogs.contains(&asset.to_lowercase())
            }) {
                return Ok(true);
            }
        }
    }

    Ok(false)
}

fn validate_child_boundary(
    cfg: &RunProtocolConfig,
    child: &Manifest,
    child_source_dir: &Path,
    step_name: &str,
) -> Result<()> {
    for slot in cfg.inputs.keys() {
        if !child.inputs.contains_key(slot) {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: step '{step_name}' supplies input slot '{slot}', which child protocol '{}' does not declare in inputs:",
                child.name
            )));
        }
    }
    for (slot, spec) in &child.inputs {
        if spec.required && !cfg.inputs.contains_key(slot) {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: step '{step_name}' is missing required input slot '{slot}' declared by child protocol '{}'",
                child.name
            )));
        }
    }

    let declared_outputs: BTreeSet<String> = child
        .outputs
        .iter()
        .map(|o| normalize_declared_path(o))
        .collect();
    for child_out in cfg.outputs.keys() {
        let norm = normalize_declared_path(child_out);
        if !declared_outputs.contains(&norm) {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: step '{step_name}' requests output '{child_out}', which child protocol '{}' does not declare in outputs:",
                child.name
            )));
        }
    }

    for param in cfg.params.keys() {
        if !child.params.contains_key(param) {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: step '{step_name}' passes parameter '{param}', which child protocol '{}' does not declare in params:",
                child.name
            )));
        }
    }

    validate_child_containment(child, child_source_dir, step_name)?;

    Ok(())
}

fn validate_child_containment(
    child: &Manifest,
    child_source_dir: &Path,
    step_name: &str,
) -> Result<()> {
    for (conn_name, conn) in &child.connections {
        if conn.r#type.is_local_file(conn.path.as_deref())
            && let Some(path) = conn.path.as_deref()
        {
            let local_path = if conn.r#type == crate::connection::ConnectionType::Ducklake {
                crate::connection::ducklake_catalogue(path)
            } else {
                path.trim()
            };
            if crate::record::leaves_the_folder(local_path) {
                return Err(Error::ManifestValidation(format!(
                    "{NAME}: step '{step_name}': child protocol '{}' connection '{conn_name}' uses path '{path}', \
                     which leaves the child protocol's folder; external files must cross via `inputs:`",
                    child.name
                )));
            }
        }
        if conn.r#type == crate::connection::ConnectionType::Ducklake
            && let Some(dp) = conn.options.get("data_path")
            && conn.r#type.is_local_file(Some(dp))
            && crate::record::leaves_the_folder(dp.trim())
        {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: step '{step_name}': child protocol '{}' connection '{conn_name}' uses data_path '{dp}', \
                 which leaves the child protocol's folder; external files must cross via `inputs:`",
                child.name
            )));
        }
    }

    for step in child.leaves() {
        if let Some(sql_path) = step.sql_file()
            && crate::record::leaves_the_folder(sql_path)
        {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: step '{step_name}': child protocol '{}' step '{}' uses path '{sql_path}', \
                 which leaves the child protocol's folder",
                child.name, step.name
            )));
        }
    }

    let connections = crate::connection::connection_catalog(child);
    for (slot, hook_opt) in [
        ("on_init", &child.hooks.on_init),
        ("on_success", &child.hooks.on_success),
        ("on_failure", &child.hooks.on_failure),
        ("on_exit", &child.hooks.on_exit),
    ] {
        let Some(hook) = hook_opt else {
            continue;
        };
        let Some(sql_path) = hook.sql.as_deref() else {
            continue;
        };
        if crate::record::leaves_the_folder(sql_path) {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: step '{step_name}': child protocol '{}' hook '{slot}' ('{}') uses SQL path '{sql_path}', \
                 which leaves the child protocol's folder",
                child.name, hook.name
            )));
        }
        if let Ok(sql_content) = std::fs::read_to_string(child_source_dir.join(sql_path))
            && let Ok(step_sql) =
                crate::asset::read_step_sql(child, hook, &sql_content, None, &connections)
        {
            let assets = step_sql.merged();
            for path in assets.inputs.iter().chain(&assets.outputs) {
                let kind = assets.kinds.get(path).copied();
                if !matches!(kind, Some(AssetKind::Table | AssetKind::Remote))
                    && crate::record::leaves_the_folder(path)
                {
                    return Err(Error::ManifestValidation(format!(
                        "{NAME}: step '{step_name}': child protocol '{}' hook '{slot}' ('{}') accesses path '{path}', \
                         which leaves the child protocol's folder; external files must cross via `inputs:`",
                        child.name, hook.name
                    )));
                }
            }
        }
    }

    let child_graph = crate::asset::AssetGraph::build(child, child_source_dir);
    child_graph
        .validate_no_input_writes(child, child_source_dir, None)
        .map_err(|e| match e {
            Error::ManifestValidation(msg) => Error::ManifestValidation(format!(
                "{NAME}: step '{step_name}': child protocol '{}': {msg}",
                child.name
            )),
            other => other,
        })?;
    // A block is walked too: its node holds what its list and its condition read.
    for step in child.in_run_order() {
        let Some(step_assets) = child_graph.steps.get(&step.name) else {
            continue;
        };
        for asset in step_assets.reads.iter().chain(&step_assets.produces) {
            let kind = step_assets.declared_kind.get(asset).copied();
            if matches!(kind, Some(AssetKind::Table | AssetKind::Remote)) {
                continue;
            }
            if let Some(raws) = step_assets.declared_case.get(asset) {
                for raw in raws {
                    if crate::record::leaves_the_folder(raw) {
                        return Err(Error::ManifestValidation(format!(
                            "{NAME}: step '{step_name}': child protocol '{}' step '{}' accesses path '{raw}', \
                             which leaves the child protocol's folder; external files must cross via `inputs:`",
                            child.name, step.name
                        )));
                    }
                }
            } else if crate::record::leaves_the_folder(asset) {
                return Err(Error::ManifestValidation(format!(
                    "{NAME}: step '{step_name}': child protocol '{}' step '{}' accesses path '{asset}', \
                     which leaves the child protocol's folder; external files must cross via `inputs:`",
                    child.name, step.name
                )));
            }
        }
    }

    Ok(())
}

fn resolve_secrets(names: &[String], ctx: &OpContext) -> Result<Vec<(String, String)>> {
    let mut resolved = Vec::with_capacity(names.len());
    let mut missing = Vec::new();
    for name in names {
        let value = ctx
            .optional_secret(name)
            .map(str::to_string)
            .filter(|v| !v.is_empty())
            .or_else(|| ctx.dotenv.get(name).cloned().filter(|v| !v.is_empty()))
            .or_else(|| std::env::var(name).ok().filter(|v| !v.is_empty()));
        match value {
            Some(v) => resolved.push((name.clone(), v)),
            None => missing.push(name.clone()),
        }
    }
    if !missing.is_empty() {
        return Err(Error::ManifestValidation(format!(
            "{NAME}: step '{}' requires secret variable(s) {}, which are unset or empty in dotenv and environment",
            ctx.step_name,
            missing.join(", ")
        )));
    }
    Ok(resolved)
}

fn resolve_parent_inputs(
    cfg: &RunProtocolConfig,
    child: &Manifest,
    ctx: &OpContext,
) -> Result<Vec<(String, PathBuf)>> {
    let mut resolved = Vec::with_capacity(cfg.inputs.len());
    for (slot, parent_rel) in &cfg.inputs {
        let norm_rel = normalize_declared_path(parent_rel);
        let joined = ctx.dir.join(&norm_rel);
        let canon = match canonicalize_inside(ctx.dir, &joined) {
            Ok(canon) => canon,
            Err(orig_err) => {
                resolve_staged_input(ctx.dir, ctx.parent_inputs, &norm_rel)?.ok_or(orig_err)?
            }
        };
        let meta = std::fs::metadata(&canon).map_err(|e| {
            Error::ManifestValidation(format!(
                "{NAME}: step '{}' input '{slot}' at '{parent_rel}' cannot be read: {e}",
                ctx.step_name
            ))
        })?;
        let spec = &child.inputs[slot];
        match spec.kind {
            InputKind::Directory if !meta.is_dir() => {
                return Err(Error::ManifestValidation(format!(
                    "{NAME}: step '{}' input '{slot}' expects a directory, but '{parent_rel}' is not a directory",
                    ctx.step_name
                )));
            }
            InputKind::File if !meta.is_file() => {
                return Err(Error::ManifestValidation(format!(
                    "{NAME}: step '{}' input '{slot}' expects a file, but '{parent_rel}' is not a regular file",
                    ctx.step_name
                )));
            }
            _ => {}
        }
        if spec.kind == InputKind::Directory && !parent_rel.trim().ends_with('/') {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: step '{}' input '{slot}' targets a directory input in child protocol '{}' so parent path '{parent_rel}' must end with '/' (write '{}/')",
                ctx.step_name,
                child.name,
                parent_rel.trim_end_matches('/')
            )));
        }
        if parent_rel.ends_with('/') && !meta.is_dir() {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: step '{}' input '{slot}' path '{parent_rel}' has trailing '/' but is not a directory",
                ctx.step_name
            )));
        }
        resolved.push((slot.clone(), canon));
    }
    Ok(resolved)
}

struct ChildCommandSpec<'a> {
    executable: &'a Path,
    work_dir: &'a Path,
    db_path: &'a Path,
    source_dir: &'a Path,
    cfg: &'a RunProtocolConfig,
    resolved_inputs: &'a [(String, PathBuf)],
    forwarded_secret_names: &'a [String],
    secret_updates: Option<&'a Path>,
    next_stack: &'a str,
    next_depth: usize,
    force: bool,
    publish: bool,
    no_publish: bool,
    offline: bool,
    assets: crate::local_assets::run_plan::AssetRunOptions,
}

fn build_secrets_stdin_payload(resolved_secrets: &[(String, String)]) -> Result<Option<Vec<u8>>> {
    if resolved_secrets.is_empty() {
        return Ok(None);
    }
    let map: BTreeMap<&str, &str> = resolved_secrets
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let bytes = serde_json::to_vec(&map).map_err(|_| {
        Error::InvalidSecretsInput("failed to serialise forwarded secrets payload".to_string())
    })?;
    if bytes.len() > crate::secrets::MAX_SECRETS_INPUT_BYTES {
        return Err(Error::InvalidSecretsInput(
            "forwarded secrets payload exceeds the 1 MiB limit".to_string(),
        ));
    }
    Ok(Some(bytes))
}

fn build_child_command(spec: ChildCommandSpec<'_>) -> Command {
    build_child_command_with_env(spec, |var| std::env::var_os(var))
}

fn build_child_command_with_env(
    spec: ChildCommandSpec<'_>,
    mut env_lookup: impl FnMut(&str) -> Option<std::ffi::OsString>,
) -> Command {
    let mut cmd = Command::new(spec.executable);
    let offline = spec.offline || spec.assets.offline;
    cmd.current_dir(spec.work_dir);
    cmd.arg("run")
        .arg("--dir")
        .arg(spec.work_dir)
        .arg("--db")
        .arg(spec.db_path)
        .arg("--source-dir")
        .arg(spec.source_dir)
        .arg("--no-notify");

    if !spec.cfg.allow_publish || spec.no_publish {
        cmd.arg("--no-publish");
    } else if spec.publish {
        cmd.arg("--publish");
    }

    if spec.force {
        cmd.arg("--force");
    }

    if offline {
        cmd.arg("--offline");
    } else if spec.assets.no_download {
        cmd.arg("--no-download-assets");
    }
    if spec.assets.download_assets && !offline && !spec.assets.no_download {
        cmd.arg("--download-assets");
    }
    if spec.assets.verify_assets {
        cmd.arg("--verify-assets");
    }

    for (k, v) in &spec.cfg.params {
        cmd.arg(format!("--param={k}={v}"));
    }
    for (slot, path) in spec.resolved_inputs {
        cmd.arg(format!("--input={slot}={}", path.display()));
    }
    if !spec.forwarded_secret_names.is_empty() {
        cmd.arg("--secrets-stdin");
        for name in spec.forwarded_secret_names {
            cmd.arg(format!("--forwarded-secret={name}"));
        }
    }
    if let Some(updates_path) = spec.secret_updates {
        cmd.arg("--secret-updates").arg(updates_path);
    }

    cmd.env_clear();
    for var in ALLOWED_ENV_VARS {
        if let Some(val) = env_lookup(var) {
            cmd.env(var, val);
        }
    }
    if offline {
        cmd.env("ARCFORM_OFFLINE", "1");
    } else {
        cmd.env_remove("ARCFORM_OFFLINE");
    }
    cmd.env(SUBFLOW_STACK_ENV, spec.next_stack);
    cmd.env(SUBFLOW_DEPTH_ENV, spec.next_depth.to_string());

    cmd
}

fn execute_child_command(
    cmd: &mut Command,
    stdin_payload: Option<Vec<u8>>,
    timeout: Option<Duration>,
    step_name: &str,
) -> Result<(ExitStatus, String)> {
    if stdin_payload.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::null()).stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| Error::StepExecution {
        step: step_name.to_string(),
        source: e,
    })?;

    let stdin_writer = if let (Some(payload), Some(mut pipe)) = (stdin_payload, child.stdin.take())
    {
        Some(std::thread::spawn(move || {
            use std::io::Write;
            let _ = pipe.write_all(&payload);
            drop(pipe);
        }))
    } else {
        None
    };

    let tail = Arc::new(Mutex::new(std::collections::VecDeque::<u8>::with_capacity(
        STDERR_TAIL_BYTES,
    )));
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    if let Some(mut pipe) = child.stderr.take() {
        let tail = Arc::clone(&tail);
        std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut guard = tail
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        guard.extend(&chunk[..n]);
                        let excess = guard.len().saturating_sub(STDERR_TAIL_BYTES);
                        guard.drain(..excess);
                    }
                }
            }
            let _ = done_tx.send(());
        });
    } else {
        let _ = done_tx.send(());
    }

    let status = crate::engine::wait_with_timeout(&mut child, timeout, step_name)?;
    if let Some(writer) = stdin_writer {
        let _ = writer.join();
    }

    let deadline = Instant::now() + STDERR_GRACE;
    let remaining = deadline.saturating_duration_since(Instant::now());
    let _ = done_rx.recv_timeout(remaining);

    let bytes: Vec<u8> = tail
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .copied()
        .collect();
    let stderr_tail = decode_utf8_tail(&bytes);
    Ok((status, stderr_tail))
}

fn decode_utf8_tail(bytes: &[u8]) -> String {
    // Drop up to 3 leading UTF-8 continuation bytes if a multi-byte character was split
    // at the start of the ring buffer.
    let start = bytes
        .iter()
        .take(3)
        .position(|b| (b & 0b1100_0000) != 0b1000_0000)
        .unwrap_or_else(|| bytes.len().min(3));
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

fn snapshot_run_log_names(runs_dir: &Path) -> BTreeSet<std::ffi::OsString> {
    let Ok(entries) = std::fs::read_dir(runs_dir) else {
        return BTreeSet::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") && path.is_file() {
                Some(entry.file_name())
            } else {
                None
            }
        })
        .collect()
}

fn find_new_run_log(
    runs_dir: &Path,
    existing_logs: &BTreeSet<std::ffi::OsString>,
) -> Option<PathBuf> {
    contract::contracts_by_age(runs_dir)
        .into_iter()
        .find(|path| {
            path.file_name()
                .is_some_and(|name| !existing_logs.contains(name))
        })
}

fn read_child_contract(log_path: &Path) -> std::result::Result<Contract, String> {
    let text = std::fs::read_to_string(log_path)
        .map_err(|e| format!("reading child run log {}: {e}", log_path.display()))?;
    serde_json::from_str(&text)
        .map_err(|e| format!("parsing child run log {}: {e}", log_path.display()))
}

fn build_child_run_info(
    protocol: &str,
    protocol_name: &str,
    revision: Option<&str>,
    source_hash: &str,
    step_key: &str,
    log_file_name: &str,
    child_contract: &Contract,
) -> ChildRunInfo {
    let flagged_checks = contract::extract_flagged_checks(child_contract);
    let failed_step = child_contract.failed_step().map(|s| s.name.clone());
    ChildRunInfo {
        protocol: protocol.to_string(),
        protocol_name: protocol_name.to_string(),
        revision: revision.map(str::to_string),
        source_hash: source_hash.to_string(),
        run_id: child_contract.run.run_id.clone(),
        log_path: format!(
            "build/.arcform/subflows/{step_key}/work/build/.arcform/runs/{log_file_name}"
        ),
        outcome: child_contract.run.outcome.clone(),
        checks: child_contract.run.checks,
        flagged_checks,
        failed_step,
    }
}

fn format_child_failure_message(
    protocol_name: &str,
    code: i32,
    child_run: Option<&ChildRunInfo>,
    stderr_tail: &str,
) -> String {
    let stderr_trimmed = stderr_tail.trim();
    let Some(cr) = child_run else {
        return if stderr_trimmed.is_empty() {
            format!(
                "child protocol '{protocol_name}' failed before writing a run log (exit code {code})"
            )
        } else {
            format!(
                "child protocol '{protocol_name}' failed before writing a run log (exit code {code}):\n{stderr_trimmed}"
            )
        };
    };

    let failed_check = cr
        .flagged_checks
        .iter()
        .find(|c| !c.success && (c.error.is_some() || c.severity != "warn"));

    if let Some(check) = failed_check {
        let step_label = match &cr.failed_step {
            Some(s) if s != &check.name => format!("step '{s}' / check '{}'", check.name),
            _ => format!("check '{}'", check.name),
        };
        if let Some(err) = &check.error {
            return format!(
                "child protocol '{protocol_name}' failed at {step_label}: {err} (risk: {}; log: {})",
                check.risk, cr.log_path
            );
        }
        let noun = if check.rows_returned == 1 {
            "row"
        } else {
            "rows"
        };
        return format!(
            "child protocol '{protocol_name}' failed at {step_label}: {} ({} {noun} returned; log: {})",
            check.risk, check.rows_returned, cr.log_path
        );
    }

    if let Some(step) = &cr.failed_step {
        return if stderr_trimmed.is_empty() {
            format!(
                "child protocol '{protocol_name}' failed at step '{step}' (exit code {code}; log: {})",
                cr.log_path
            )
        } else {
            format!(
                "child protocol '{protocol_name}' failed at step '{step}' (exit code {code}; log: {}):\n{stderr_trimmed}",
                cr.log_path
            )
        };
    }

    if stderr_trimmed.is_empty() {
        format!(
            "child protocol '{protocol_name}' failed with outcome '{}' (exit code {code}; log: {})",
            cr.outcome, cr.log_path
        )
    } else {
        format!(
            "child protocol '{protocol_name}' failed with outcome '{}' (exit code {code}; log: {}):\n{stderr_trimmed}",
            cr.outcome, cr.log_path
        )
    }
}

/// The child Protocol a `run_protocol@1` step ran, and where it ran.
#[derive(Clone, Copy)]
struct FinishedChild<'a> {
    protocol_name: &'a str,
    revision: Option<&'a str>,
    source_hash: &'a str,
    step_key: &'a str,
    /// The canonical folder the child ran in.
    work_dir: &'a Path,
    /// The run logs that folder held before the child started, so its own is told apart.
    existing_logs: &'a BTreeSet<std::ffi::OsString>,
}

#[cfg(test)]
fn finalize_child_run(
    ctx: &OpContext,
    cfg: &RunProtocolConfig,
    child: FinishedChild<'_>,
    status: ExitStatus,
    stderr_tail: &str,
) -> Result<StepOutput> {
    finalize_child_run_with_scrubber(ctx, ctx.scrubber, cfg, child, status, stderr_tail)
}

fn finalize_child_run_with_scrubber(
    ctx: &OpContext,
    scrubber: &crate::secrets::SecretScrubber,
    cfg: &RunProtocolConfig,
    child: FinishedChild<'_>,
    status: ExitStatus,
    stderr_tail: &str,
) -> Result<StepOutput> {
    let FinishedChild {
        protocol_name: child_protocol_name,
        revision,
        source_hash,
        step_key,
        work_dir: canon_work_dir,
        existing_logs,
    } = child;
    let scrubbed_stderr_tail = scrubber.scrub(stderr_tail);
    let stderr_tail = scrubbed_stderr_tail.as_str();
    let child_runs_dir = contract::runs_dir(canon_work_dir);
    let new_log = find_new_run_log(&child_runs_dir, existing_logs);

    let parsed_log = new_log.as_ref().map(|path| {
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        let contract = read_child_contract(path);
        (file_name, contract)
    });

    if !status.success() {
        let code = status.code().unwrap_or(1);
        let (mut child_run, log_read_error) = match parsed_log {
            Some((file_name, Ok(child_contract))) => (
                Some(build_child_run_info(
                    &cfg.protocol,
                    child_protocol_name,
                    revision,
                    source_hash,
                    step_key,
                    &file_name,
                    &child_contract,
                )),
                None,
            ),
            Some((file_name, Err(detail))) => (None, Some((file_name, detail))),
            None => (None, None),
        };
        if let Some(ref mut cr) = child_run {
            for check in &mut cr.flagged_checks {
                scrubber.scrub_check_section(check);
            }
        }
        let retryable = child_run.as_ref().is_none_or(|c| c.checks.failed == 0);
        let raw_message = if let Some((file_name, detail)) = log_read_error {
            let rel_log =
                format!("build/.arcform/subflows/{step_key}/work/build/.arcform/runs/{file_name}");
            let stderr_trimmed = stderr_tail.trim();
            if stderr_trimmed.is_empty() {
                format!(
                    "child protocol '{child_protocol_name}' failed (exit code {code}) and its run log at {rel_log} could not be read: {detail}"
                )
            } else {
                format!(
                    "child protocol '{child_protocol_name}' failed (exit code {code}) and its run log at {rel_log} could not be read: {detail}:\n{stderr_trimmed}"
                )
            }
        } else {
            format_child_failure_message(child_protocol_name, code, child_run.as_ref(), stderr_tail)
        };
        return Err(Error::ChildRunFailed {
            step: ctx.step_name.to_string(),
            code,
            message: scrubber.scrub(&raw_message),
            child_run: child_run.map(Box::new),
            retryable,
        });
    }

    let (file_name, child_contract) = match parsed_log {
        Some((file_name, Ok(contract))) => (file_name, contract),
        Some((_, Err(detail))) => {
            return Err(Error::ChildRunFailed {
                step: ctx.step_name.to_string(),
                code: 2,
                message: scrubber.scrub(&format!(
                    "child protocol '{child_protocol_name}' exited 0 but its run log could not be read: {detail}"
                )),
                child_run: None,
                retryable: false,
            });
        }
        None => {
            return Err(Error::ChildRunFailed {
                step: ctx.step_name.to_string(),
                code: 2,
                message: format!(
                    "child protocol '{child_protocol_name}' exited 0 without writing a run log"
                ),
                child_run: None,
                retryable: false,
            });
        }
    };

    let mut info = build_child_run_info(
        &cfg.protocol,
        child_protocol_name,
        revision,
        source_hash,
        step_key,
        &file_name,
        &child_contract,
    );
    for check in &mut info.flagged_checks {
        scrubber.scrub_check_section(check);
    }

    if let Err(err) = hand_back_requested_outputs(
        ctx,
        cfg,
        child_protocol_name,
        canon_work_dir,
        &child_contract,
        &info,
    ) {
        return Err(match err {
            Error::ChildRunFailed {
                step,
                code,
                message,
                child_run,
                retryable,
            } => Error::ChildRunFailed {
                step,
                code,
                message: scrubber.scrub(&message),
                child_run: child_run.or_else(|| Some(Box::new(info.clone()))),
                retryable,
            },
            other => {
                let raw = match other {
                    Error::ManifestValidation(msg) => msg,
                    e => e.to_string(),
                };
                Error::ChildRunFailed {
                    step: ctx.step_name.to_string(),
                    code: 1,
                    message: scrubber.scrub(&raw),
                    child_run: Some(Box::new(info.clone())),
                    retryable: false,
                }
            }
        });
    }

    Ok(StepOutput {
        stderr: if stderr_tail.trim().is_empty() {
            String::new()
        } else {
            scrubbed_stderr_tail
        },
        stdout: None,
        report: None,
        child_run: Some(info),
    })
}

fn hand_back_requested_outputs(
    ctx: &OpContext,
    cfg: &RunProtocolConfig,
    child_protocol_name: &str,
    canon_work_dir: &Path,
    child_contract: &Contract,
    info: &ChildRunInfo,
) -> Result<()> {
    if cfg.outputs.is_empty() {
        return Ok(());
    }

    let contract_outputs: BTreeMap<String, &OutputEntry> = child_contract
        .outputs
        .iter()
        .map(|entry| (normalize_declared_path(&entry.path), entry))
        .collect();

    let protected = crate::protocol_files::ProtectedTargets::scan(ctx.dir);
    let mut planned = Vec::with_capacity(cfg.outputs.len());
    for (child_out, parent_dest) in &cfg.outputs {
        let norm = normalize_declared_path(child_out);
        let Some(entry) = contract_outputs.get(&norm) else {
            return Err(Error::ChildRunFailed {
                step: ctx.step_name.to_string(),
                code: 2,
                message: format!(
                    "child protocol '{child_protocol_name}' did not produce requested output '{child_out}' in its run contract (log: {})",
                    info.log_path
                ),
                child_run: Some(Box::new(info.clone())),
                retryable: false,
            });
        };
        if entry.not_made {
            let block = skipped_output_block(child_contract, &norm);
            let why = match block {
                Some(name) => format!("block '{name}' was skipped by its condition"),
                None => "its block was skipped by its condition".to_string(),
            };
            return Err(Error::ChildRunFailed {
                step: ctx.step_name.to_string(),
                code: 2,
                message: format!(
                    "child protocol '{child_protocol_name}' did not make requested output '{child_out}': {why} (log: {})",
                    info.log_path
                ),
                child_run: Some(Box::new(info.clone())),
                retryable: false,
            });
        }
        let is_dir = entry.kind == "directory";
        let parent_is_dir = parent_dest.ends_with('/');
        if is_dir != parent_is_dir {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: step '{}' output '{child_out}' is a {} in child protocol '{child_protocol_name}', \
                 but parent destination '{parent_dest}' {}",
                ctx.step_name,
                entry.kind,
                if parent_is_dir {
                    "has a trailing '/'"
                } else {
                    "lacks a trailing '/'"
                }
            )));
        }

        let src = canon_work_dir.join(&entry.path);
        let dst = ctx.dir.join(parent_dest.trim_end_matches('/'));
        canonicalize_inside(canon_work_dir, &src)?;
        canonicalize_inside(ctx.dir, &dst)?;
        if let Some(own) = protected.check(&dst) {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: `outputs: {parent_dest}` is a Protocol's {own}, and the step does not \
                 write over a spec or a version log"
            )));
        }
        if std::fs::symlink_metadata(&dst).is_ok_and(|m| m.file_type().is_dir())
            && let Some(own) = protected.check_dir(&dst)
        {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: `outputs: {parent_dest}` holds a Protocol's {own}, and the step does not \
                 write over a spec or a version log"
            )));
        }
        if is_dir {
            if let Some(own) = crate::protocol_files::dir_holds_protected(&src) {
                return Err(Error::ManifestValidation(format!(
                    "{NAME}: `outputs: {parent_dest}` holds a Protocol's {own}, and the step does \
                     not write over a spec or a version log"
                )));
            }
            let prefix = format!("{}/", normalize_declared_path(&entry.path));
            for file in &entry.files {
                let norm_file = normalize_declared_path(&file.path);
                if let Some(sub_rel) = norm_file.strip_prefix(&prefix)
                    && let Some(own) = protected.check(&dst.join(sub_rel))
                {
                    return Err(Error::ManifestValidation(format!(
                        "{NAME}: `outputs: {parent_dest}` would write `{sub_rel}` over a \
                         Protocol's {own}, and the step does not write over a spec or a version log"
                    )));
                }
            }
        }
        planned.push((src, dst, is_dir, entry.path.clone(), entry.files.clone()));
    }

    for (src, dst, is_dir, entry_rel, entry_files) in planned {
        if is_dir && dir_has_unlisted_files(canon_work_dir, &src, &entry_files)? {
            let staged = stage_listed_output_dir(canon_work_dir, &entry_rel, &entry_files)?;
            let res = hand_back_output_zero_copy(canon_work_dir, &staged, ctx.dir, &dst, true);
            if res.is_err() {
                let _ = std::fs::remove_dir_all(&staged);
            }
            res?;
        } else {
            hand_back_output_zero_copy(canon_work_dir, &src, ctx.dir, &dst, is_dir)?;
        }
    }

    Ok(())
}

/// Whether `src` (a directory output inside `canon_work_dir`) contains any file on disk that
/// is not listed in `entry_files` (for example a leftover from a failed run of a skipped
/// conditional block).
fn dir_has_unlisted_files(
    canon_work_dir: &Path,
    src: &Path,
    entry_files: &[crate::contract::OutputFile],
) -> Result<bool> {
    let listed: std::collections::BTreeSet<String> = entry_files
        .iter()
        .map(|f| normalize_declared_path(&f.path))
        .collect();
    fn walk(root: &Path, dir: &Path, listed: &std::collections::BTreeSet<String>) -> Result<bool> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let ft = entry.file_type()?;
            if ft.is_dir() {
                if walk(root, &path, listed)? {
                    return Ok(true);
                }
            } else if ft.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/");
                if !listed.contains(&normalize_declared_path(&rel)) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
    walk(canon_work_dir, src, &listed)
}

/// Stage a temporary directory inside `canon_work_dir` holding independent copies of only the
/// files listed in `entry_files`, so handing it over via [`hand_back_output_zero_copy`]
/// leaves out any unlisted leftover files and keeps the parent's files independent of the
/// child's persistent workspace.
fn stage_listed_output_dir(
    canon_work_dir: &Path,
    entry_rel: &str,
    entry_files: &[crate::contract::OutputFile],
) -> Result<PathBuf> {
    let prefix = format!("{}/", normalize_declared_path(entry_rel));
    let staged = {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let pid = std::process::id();
        loop {
            let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let candidate = canon_work_dir.join(format!(".arc-handback-{pid}-{n}"));
            match std::fs::create_dir(&candidate) {
                Ok(()) => break candidate,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(Error::Io(e)),
            }
        }
    };
    let stage_result: Result<()> = (|| {
        for file in entry_files {
            let norm = normalize_declared_path(&file.path);
            let Some(sub_rel) = norm.strip_prefix(&prefix) else {
                return Err(Error::ManifestValidation(format!(
                    "{NAME}: child output file '{}' is not inside '{}'",
                    file.path, entry_rel
                )));
            };
            let file_src = canon_work_dir.join(&norm);
            let meta = std::fs::symlink_metadata(&file_src)?;
            if !meta.is_file() {
                return Err(Error::ManifestValidation(format!(
                    "{NAME}: child output file '{}' is not a regular file",
                    file.path
                )));
            }
            canonicalize_inside(canon_work_dir, &file_src)?;
            let file_dst = staged.join(sub_rel);
            if let Some(parent) = file_dst.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(&file_src, &file_dst)?;
        }
        Ok(())
    })();
    if let Err(e) = stage_result {
        let _ = std::fs::remove_dir_all(&staged);
        return Err(e);
    }
    Ok(staged)
}

/// Find the conditional block whose condition caused declared output `norm_output` (already
/// normalised via `normalize_declared_path`) not to be made in `child_contract`.
fn skipped_output_block(child_contract: &Contract, norm_output: &str) -> Option<String> {
    let key = norm_output.to_lowercase();
    let prefix = format!("{key}/");
    let steps_by_name: BTreeMap<&str, &crate::contract::StepEntry> = child_contract
        .steps
        .iter()
        .map(|s| (s.name.as_str(), s))
        .collect();

    let mut frontier: Vec<String> = Vec::new();
    let mut visited: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let key_parts: Vec<&str> = key.split('/').collect();
    for asset in &child_contract.assets {
        let asset_key =
            normalize_declared_path(asset.path.as_deref().unwrap_or(&asset.name)).to_lowercase();
        let is_pattern = asset_key.contains(['*', '?', '[']);
        if !matches!(asset.kind.as_str(), "file" | "directory") && !is_pattern {
            continue;
        }
        let matches = if is_pattern {
            let pat_parts: Vec<&str> = asset_key.split('/').collect();
            crate::runner::pattern_matches(&pat_parts, &key_parts)
                || crate::contract::pattern_can_match_under(&asset_key, &key)
        } else {
            asset_key == key
                || asset_key.starts_with(&prefix)
                || (asset.kind == "directory" && key.starts_with(&format!("{asset_key}/")))
        };
        if matches
            && let Some(producer) = &asset.produced_by
            && visited.insert(producer.clone())
        {
            frontier.push(producer.clone());
        }
    }

    while let Some(step_name) = frontier.pop() {
        let Some(step) = steps_by_name.get(step_name.as_str()) else {
            continue;
        };
        if step.status.skip_reason == Some(crate::state::SkipReason::ConditionNo) {
            if let Some(block) = &step.block {
                return Some(block.clone());
            }
            if step.kind == crate::contract::StepKind::Block {
                return Some(step.name.clone());
            }
        }
        if step.status.skip_reason == Some(crate::state::SkipReason::UpstreamSkipped) {
            for asset in &child_contract.assets {
                if asset.consumed_by.iter().any(|c| c == &step_name)
                    && let Some(producer) = &asset.produced_by
                    && visited.insert(producer.clone())
                {
                    frontier.push(producer.clone());
                }
            }
        }
    }

    let skipped_blocks: Vec<&str> = child_contract
        .steps
        .iter()
        .filter(|s| {
            s.kind == crate::contract::StepKind::Block
                && s.block_info
                    .as_ref()
                    .and_then(|bi| bi.condition.as_ref())
                    .is_some_and(|c| c.answer == Some(false))
        })
        .map(|s| s.name.as_str())
        .collect();
    if skipped_blocks.len() == 1 {
        Some(skipped_blocks[0].to_string())
    } else {
        None
    }
}

#[cfg(test)]
pub(crate) fn plan(with: &Value, dir: &Path) -> Result<serde_json::Value> {
    let cfg = RunProtocolConfig::parse_and_validate(with)?;
    let params: Vec<String> = cfg
        .params
        .iter()
        .map(|(k, v)| format!("--param={k}={v}"))
        .collect();
    let inputs: Vec<String> = cfg
        .inputs
        .iter()
        .map(|(slot, rel)| format!("--input={slot}={}", dir.join(rel).display()))
        .collect();
    let outputs: Vec<serde_json::Value> = cfg
        .outputs
        .iter()
        .map(|(child, parent)| {
            serde_json::json!({
                "child": child,
                "parent": dir.join(parent).display().to_string(),
            })
        })
        .collect();
    Ok(serde_json::json!({
        "protocol": cfg.protocol,
        "allow_publish": cfg.allow_publish,
        "params": params,
        "inputs": inputs,
        "outputs": outputs,
        "secrets": cfg.secrets,
    }))
}

#[cfg(test)]
pub(crate) mod test_run_hook {
    use std::cell::RefCell;

    use serde_yaml::Value;

    use super::OpContext;
    use crate::engine::StepOutput;
    use crate::error::Result;

    type Hook = Box<dyn FnMut(&Value, &OpContext) -> Result<StepOutput>>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(crate) fn is_set() -> bool {
        HOOK.with(|slot| slot.borrow().is_some())
    }

    pub(super) fn run(with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let mut hook = HOOK
            .with(|slot| slot.borrow_mut().take())
            .expect("test_run_hook must be set");
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(with, ctx)));
        HOOK.with(|slot| {
            let mut guard = slot.borrow_mut();
            if guard.is_none() {
                *guard = Some(hook);
            }
        });
        match res {
            Ok(out) => out,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    /// Run `body` on this thread with `run_protocol` executions routed to `hook`.
    pub(crate) fn with<T>(
        hook: impl FnMut(&Value, &OpContext) -> Result<StepOutput> + 'static,
        body: impl FnOnce() -> T,
    ) -> T {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
        HOOK.with(|slot| *slot.borrow_mut() = None);
        result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{
        CheckSection, ChecksSummary, EngineInfo, IoInfo, Narrative, OutputFile, ProtocolInfo,
        RunInfo, StatusInfo, StepEntry, StepKind,
    };
    use std::collections::HashMap;
    use std::fs;
    use tempfile::tempdir;

    fn yaml(src: &str) -> Value {
        serde_yaml::from_str(src).unwrap()
    }

    fn test_ctx<'a>(
        dir: &'a Path,
        source_dir: &'a Path,
        env: &'a HashMap<String, String>,
        dotenv: &'a HashMap<String, String>,
        forwarded_secrets: &'a Mutex<Vec<String>>,
    ) -> OpContext<'a> {
        OpContext {
            dir,
            db_path: dir,
            env,
            dotenv,
            timeout: None,
            cache: None,
            packs: HashMap::new(),
            step_name: "run_child",
            workspace_key: None,
            source_dir,
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets,
            rotated_secrets: None,
            secrets: crate::operator::ResolvedStepSecrets::empty(),
            strip_env: crate::operator::no_strip_env(),
            scrubber: crate::operator::no_scrubber(),
            parent_inputs: crate::operator::no_parent_inputs(),
            connection: None,
        }
    }

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn sample_contract(
        run_id: &str,
        outcome: &str,
        steps: Vec<StepEntry>,
        outputs: Vec<OutputEntry>,
        checks: ChecksSummary,
    ) -> Contract {
        Contract {
            contract_version: contract::CONTRACT_VERSION.to_string(),
            run: RunInfo {
                run_id: run_id.to_string(),
                attempt_id: run_id.to_string(),
                protocol: ProtocolInfo {
                    name: "child".to_string(),
                    manifest_sha256: None,
                    dir: ".".to_string(),
                    possible_copies: Vec::new(),
                    git: None,
                    reference: None,
                },
                engine: EngineInfo {
                    arc: "0.3.0".to_string(),
                    arc_git: None,
                    duckdb: None,
                    duckdb_cli: None,
                    platform: None,
                    extensions: None,
                    skipped_installs: Vec::new(),
                    extensions_unreported: Vec::new(),
                    connections: Vec::new(),
                },
                params: Vec::new(),
                target: None,
                started_at: None,
                finished_at: None,
                outcome: outcome.to_string(),
                error: None,
                checks,
                notify: None,
            },
            assets: Vec::new(),
            steps,
            outputs,
        }
    }

    #[cfg(unix)]
    fn exit_status_with(code: i32) -> ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        ExitStatus::from_raw(code << 8)
    }

    #[cfg(windows)]
    fn exit_status_with(code: i32) -> ExitStatus {
        use std::os::windows::process::ExitStatusExt;
        ExitStatus::from_raw(code as u32)
    }

    #[test]
    fn assets_records_inputs_as_reads_and_outputs_as_produces_with_directory_kinds() {
        let with = yaml(
            r#"
protocol: ../child
inputs:
  file_slot: data/in.parquet
  dir_slot: data/parts/
outputs:
  build/out.parquet: build/parent_out.parquet
  build/parts/: build/parent_parts/
"#,
        );
        let assets = RunProtocol.assets(&with).unwrap();
        assert_eq!(
            assets.reads,
            vec!["data/parts/".to_string(), "data/in.parquet".to_string()]
        );
        assert_eq!(assets.kinds.get("data/in.parquet"), Some(&AssetKind::File));
        assert_eq!(assets.kinds.get("data/parts/"), Some(&AssetKind::Directory));
        assert_eq!(
            assets.produces,
            vec![
                "build/parent_out.parquet".to_string(),
                "build/parent_parts/".to_string()
            ]
        );
        assert_eq!(
            assets.kinds.get("build/parent_out.parquet"),
            Some(&AssetKind::File)
        );
        assert_eq!(
            assets.kinds.get("build/parent_parts/"),
            Some(&AssetKind::Directory)
        );
    }

    #[test]
    fn assets_refuses_bad_protocol_bad_paths_duplicate_outputs_and_forbidden_secrets() {
        let cases = [
            ("protocol: hts_outline", "hts_outline"),
            ("protocol: /abs/path", "/abs/path"),
            ("protocol: ''", "empty"),
            (
                "protocol: ./child\ninputs:\n  slot: ../escape.parquet",
                "..",
            ),
            (
                "protocol: ./child\ninputs:\n  slot: /abs/file.parquet",
                "an input",
            ),
            (
                "protocol: ./child\ninputs:\n  slot: build/.arcform/state.duckdb",
                "build/.arcform",
            ),
            (
                "protocol: ./child\ninputs:\n  BadSlot: data/a.parquet",
                "BadSlot",
            ),
            (
                "protocol: ./child\noutputs:\n  build/a.parquet: build",
                "build/.arcform",
            ),
            (
                "protocol: ./child\noutputs:\n  build/a.parquet: build/.arcform/x",
                "build/.arcform",
            ),
            (
                "protocol: ./child\noutputs:\n  build/a.parquet: ../outside.parquet",
                "..",
            ),
            (
                "protocol: ./child\noutputs:\n  build/a.parquet: build/dup.parquet\n  build/b.parquet: build/dup.parquet",
                "twice",
            ),
            (
                "protocol: ./child\noutputs:\n  build/dir/: build/dir/\n  build/sub.parquet: build/dir/sub.parquet",
                "build/dir/sub.parquet",
            ),
            ("protocol: ./child\nsecrets: [ARC_FOO]", "ARC_"),
            ("protocol: ./child\nsecrets: [PATH]", "PATH"),
            ("protocol: ./child\nsecrets: [HOME]", "HOME"),
            ("protocol: ./child\nsecrets: [TMPDIR]", "TMPDIR"),
            (
                "protocol: ./child\nsecrets: [LD_LIBRARY_PATH]",
                "LD_LIBRARY_PATH",
            ),
            (
                "protocol: ./child\nsecrets: [DYLD_LIBRARY_PATH]",
                "DYLD_LIBRARY_PATH",
            ),
            (
                "protocol: ./child\nsecrets: [DYLD_FALLBACK_LIBRARY_PATH]",
                "DYLD_FALLBACK_LIBRARY_PATH",
            ),
            (
                "protocol: ./child\nsecrets: [DUCKDB_AGENT_MODE]",
                "DUCKDB_AGENT_MODE",
            ),
            ("protocol: ./child\nsecrets: [1BAD]", "1BAD"),
        ];
        for (bad, expected_needle) in cases {
            let err = RunProtocol
                .assets(&yaml(bad))
                .expect_err(&format!("expected refusal for:\n{bad}"))
                .to_string();
            assert!(
                err.contains(expected_needle),
                "expected '{expected_needle}' in error '{err}' for:\n{bad}"
            );
        }
    }

    #[test]
    fn always_runs_for_is_true_when_outputs_empty_or_allow_publish_true() {
        let check_only = yaml("protocol: ../contracts\n");
        assert!(RunProtocol.always_runs_for(&check_only));

        let empty_outputs = yaml("protocol: ../contracts\noutputs: {}\n");
        assert!(RunProtocol.always_runs_for(&empty_outputs));

        let publish_true = yaml(
            "protocol: ../child\nallow_publish: true\noutputs:\n  build/out.parquet: build/out.parquet\n",
        );
        assert!(RunProtocol.always_runs_for(&publish_true));

        let data_producing =
            yaml("protocol: ../child\noutputs:\n  build/out.parquet: build/out.parquet\n");
        assert!(!RunProtocol.always_runs_for(&data_producing));
    }

    #[test]
    fn extra_config_hash_returns_always_stale_on_resolution_error_and_digest_for_valid_local_child()
    {
        let tmp = tempdir().unwrap();
        let parent = tmp.path().join("parent");
        let child = tmp.path().join("child");
        fs::create_dir_all(&parent).unwrap();
        write_file(
            &child.join("arcform.yaml"),
            "name: child\nsteps:\n  - name: s\n    sql: models/s.sql\n",
        );
        write_file(&child.join("models/s.sql"), "SELECT 1 AS n;\n");

        let missing_cfg = yaml("protocol: ../missing\n");
        assert_eq!(
            RunProtocol.extra_config_hash(&missing_cfg, &parent),
            ExtraConfigHash::AlwaysStale
        );

        let registry_cfg = yaml("protocol: usitc/hts_outline@v1.0.0\n");
        assert_eq!(
            RunProtocol.extra_config_hash(&registry_cfg, &parent),
            ExtraConfigHash::AlwaysStale
        );

        let local_cfg = yaml("protocol: ../child\n");
        let h1 = match RunProtocol.extra_config_hash(&local_cfg, &parent) {
            ExtraConfigHash::Digest(d) => d,
            other => panic!("expected Digest, got {other:?}"),
        };
        assert_eq!(h1.len(), 64);

        write_file(&child.join("models/s.sql"), "SELECT 2 AS n;\n");
        let h2 = match RunProtocol.extra_config_hash(&local_cfg, &parent) {
            ExtraConfigHash::Digest(d) => d,
            other => panic!("expected Digest, got {other:?}"),
        };
        assert_ne!(h1, h2);
    }

    #[test]
    fn extra_config_hash_returns_always_stale_for_external_freshness_and_digest_for_pure_children()
    {
        let tmp = tempdir().unwrap();
        let parent = tmp.path().join("parent");
        fs::create_dir_all(&parent).unwrap();

        // 1. Pure local SQL + local-operator child (plus a publishing step when allow_publish=false)
        //    still returns Digest.
        let pure_child = tmp.path().join("pure_child");
        write_file(
            &pure_child.join("arcform.yaml"),
            r#"
name: pure_child
outputs:
  - build/out.parquet
steps:
  - name: build
    sql: models/build.sql
  - name: export
    op: parquet_export@1
    with:
      input: items
      dest: build/out.parquet
  - name: publish
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/test.ducklake
      data_path: lake/
      local_catalog: build/lake/test.ducklake
      tables:
        - table: demo.items
          from: build/out.parquet
          descriptor: items.datapackage.json
      credential:
        type: r2
        bucket: test-bucket
        env:
          key_id: ARC_TEST_K
          secret: ARC_TEST_S
          account_id: ARC_TEST_A
"#,
        );
        write_file(
            &pure_child.join("models/build.sql"),
            "CREATE TABLE items AS SELECT 1 AS id;\n",
        );
        let pure_cfg =
            yaml("protocol: ../pure_child\noutputs:\n  build/out.parquet: build/out.parquet\n");
        assert!(matches!(
            RunProtocol.extra_config_hash(&pure_cfg, &parent),
            ExtraConfigHash::Digest(_)
        ));
        // When allow_publish: true, the child's publishing step is not excluded -> AlwaysStale.
        let pub_cfg = yaml(
            "protocol: ../pure_child\nallow_publish: true\noutputs:\n  build/out.parquet: build/out.parquet\n",
        );
        assert_eq!(
            RunProtocol.extra_config_hash(&pub_cfg, &parent),
            ExtraConfigHash::AlwaysStale
        );

        // 2. Child with a command: step (with or without preconditions) -> AlwaysStale.
        let cmd_child = tmp.path().join("cmd_child");
        write_file(
            &cmd_child.join("arcform.yaml"),
            "name: cmd_child\noutputs:\n  - build/out.txt\nsteps:\n  - name: c\n    command: echo hi > build/out.txt\n    produces: [build/out.txt]\n",
        );
        assert_eq!(
            RunProtocol.extra_config_hash(
                &yaml("protocol: ../cmd_child\noutputs:\n  build/out.txt: build/out.txt\n"),
                &parent
            ),
            ExtraConfigHash::AlwaysStale
        );

        let cmd_prec_child = tmp.path().join("cmd_prec_child");
        write_file(
            &cmd_prec_child.join("arcform.yaml"),
            "name: cmd_prec_child\noutputs:\n  - build/out.txt\nsteps:\n  - name: c\n    command: echo hi > build/out.txt\n    produces: [build/out.txt]\n    preconditions:\n      - command: test -f build/out.txt\n",
        );
        assert_eq!(
            RunProtocol.extra_config_hash(
                &yaml("protocol: ../cmd_prec_child\noutputs:\n  build/out.txt: build/out.txt\n"),
                &parent
            ),
            ExtraConfigHash::AlwaysStale
        );

        // 3. Child with non-empty preconditions on a SQL step -> AlwaysStale.
        let sql_prec_child = tmp.path().join("sql_prec_child");
        write_file(
            &sql_prec_child.join("arcform.yaml"),
            "name: sql_prec_child\noutputs:\n  - build/out.parquet\nsteps:\n  - name: s\n    sql: models/s.sql\n    preconditions:\n      - command: test -f build/flag\n",
        );
        write_file(
            &sql_prec_child.join("models/s.sql"),
            "COPY (SELECT 1 AS n) TO 'build/out.parquet' (FORMAT parquet);\n",
        );
        assert_eq!(
            RunProtocol.extra_config_hash(
                &yaml(
                    "protocol: ../sql_prec_child\noutputs:\n  build/out.parquet: build/out.parquet\n"
                ),
                &parent
            ),
            ExtraConfigHash::AlwaysStale
        );

        // 4. Child with an ingress operator (http_fetch) -> AlwaysStale.
        let ingress_child = tmp.path().join("ingress_child");
        write_file(
            &ingress_child.join("arcform.yaml"),
            "name: ingress_child\noutputs:\n  - build/raw.csv\nsteps:\n  - name: f\n    op: http_fetch@1\n    with:\n      url: https://example.com/a.csv\n      out: build/raw.csv\n",
        );
        assert_eq!(
            RunProtocol.extra_config_hash(
                &yaml("protocol: ../ingress_child\noutputs:\n  build/raw.csv: build/raw.csv\n"),
                &parent
            ),
            ExtraConfigHash::AlwaysStale
        );

        // 5. Child with a non-publishing always_runs operator (lake_descriptor) -> AlwaysStale.
        let always_child = tmp.path().join("always_child");
        write_file(
            &always_child.join("arcform.yaml"),
            "name: always_child\noutputs:\n  - build/desc.json\nsteps:\n  - name: d\n    op: lake_descriptor@1\n    with:\n      catalog: https://lake.example/catalog/open.ducklake\n      table: demo.items\n      out: build/desc.json\n",
        );
        assert_eq!(
            RunProtocol.extra_config_hash(
                &yaml("protocol: ../always_child\noutputs:\n  build/desc.json: build/desc.json\n"),
                &parent
            ),
            ExtraConfigHash::AlwaysStale
        );

        // 6. Child with SQL reading a remote URL (AssetKind::Remote) -> AlwaysStale.
        let remote_sql_child = tmp.path().join("remote_sql_child");
        write_file(
            &remote_sql_child.join("arcform.yaml"),
            "name: remote_sql_child\noutputs:\n  - build/out.parquet\nsteps:\n  - name: s\n    sql: models/s.sql\n",
        );
        write_file(
            &remote_sql_child.join("models/s.sql"),
            "COPY (SELECT * FROM read_csv('https://example.com/data.csv')) TO 'build/out.parquet' (FORMAT parquet);\n",
        );
        assert_eq!(
            RunProtocol.extra_config_hash(
                &yaml(
                    "protocol: ../remote_sql_child\noutputs:\n  build/out.parquet: build/out.parquet\n"
                ),
                &parent
            ),
            ExtraConfigHash::AlwaysStale
        );

        // 7. Nested grandchild propagation:
        //    (a) middle -> pure_child (with nested allow_publish: true while parent allow_publish: false) -> Digest.
        let mid_pure = tmp.path().join("mid_pure");
        write_file(
            &mid_pure.join("arcform.yaml"),
            "name: mid_pure\noutputs:\n  - build/mid.parquet\nsteps:\n  - name: call_leaf\n    op: run_protocol@1\n    with:\n      protocol: ../pure_child\n      allow_publish: true\n      outputs:\n        build/out.parquet: build/mid.parquet\n",
        );
        assert!(matches!(
            RunProtocol.extra_config_hash(
                &yaml("protocol: ../mid_pure\noutputs:\n  build/mid.parquet: build/mid.parquet\n"),
                &parent
            ),
            ExtraConfigHash::Digest(_)
        ));

        //    (b) middle -> cmd_child -> AlwaysStale.
        let mid_cmd = tmp.path().join("mid_cmd");
        write_file(
            &mid_cmd.join("arcform.yaml"),
            "name: mid_cmd\noutputs:\n  - build/mid.txt\nsteps:\n  - name: call_leaf\n    op: run_protocol@1\n    with:\n      protocol: ../cmd_child\n      outputs:\n        build/out.txt: build/mid.txt\n",
        );
        assert_eq!(
            RunProtocol.extra_config_hash(
                &yaml("protocol: ../mid_cmd\noutputs:\n  build/mid.txt: build/mid.txt\n"),
                &parent
            ),
            ExtraConfigHash::AlwaysStale
        );

        //    (c) middle -> check-only grandchild (empty outputs:) -> AlwaysStale.
        let mid_check = tmp.path().join("mid_check");
        write_file(
            &mid_check.join("arcform.yaml"),
            "name: mid_check\noutputs:\n  - build/mid.parquet\nsteps:\n  - name: call_leaf\n    op: run_protocol@1\n    with:\n      protocol: ../pure_child\n",
        );
        assert_eq!(
            RunProtocol.extra_config_hash(
                &yaml("protocol: ../mid_check\noutputs:\n  build/mid.parquet: build/mid.parquet\n"),
                &parent
            ),
            ExtraConfigHash::AlwaysStale
        );

        //    (d) middle -> registry grandchild -> AlwaysStale.
        let mid_reg = tmp.path().join("mid_reg");
        write_file(
            &mid_reg.join("arcform.yaml"),
            "name: mid_reg\noutputs:\n  - build/mid.parquet\nsteps:\n  - name: call_leaf\n    op: run_protocol@1\n    with:\n      protocol: acme/leaf@v1.0.0\n      outputs:\n        build/out.parquet: build/mid.parquet\n",
        );
        assert_eq!(
            RunProtocol.extra_config_hash(
                &yaml("protocol: ../mid_reg\noutputs:\n  build/mid.parquet: build/mid.parquet\n"),
                &parent
            ),
            ExtraConfigHash::AlwaysStale
        );

        // 8. Child lifecycle hooks:
        //    (a) on_init command: hook -> AlwaysStale.
        let hook_cmd = tmp.path().join("hook_cmd");
        write_file(
            &hook_cmd.join("arcform.yaml"),
            "name: hook_cmd\noutputs:\n  - build/out.parquet\nhooks:\n  on_init:\n    name: refresh\n    command: echo hi > build/raw.txt\nsteps:\n  - name: s\n    sql: models/s.sql\n",
        );
        write_file(
            &hook_cmd.join("models/s.sql"),
            "COPY (SELECT 1 AS n) TO 'build/out.parquet' (FORMAT parquet);\n",
        );
        assert_eq!(
            RunProtocol.extra_config_hash(
                &yaml("protocol: ../hook_cmd\noutputs:\n  build/out.parquet: build/out.parquet\n"),
                &parent
            ),
            ExtraConfigHash::AlwaysStale
        );

        //    (b) on_init sql: hook reading a remote URL -> AlwaysStale.
        let hook_remote_sql = tmp.path().join("hook_remote_sql");
        write_file(
            &hook_remote_sql.join("arcform.yaml"),
            "name: hook_remote_sql\noutputs:\n  - build/out.parquet\nhooks:\n  on_init:\n    name: fetch_hook\n    sql: hooks/init.sql\nsteps:\n  - name: s\n    sql: models/s.sql\n",
        );
        write_file(
            &hook_remote_sql.join("hooks/init.sql"),
            "CREATE TABLE staged AS SELECT * FROM read_csv('https://example.com/feed.csv');\n",
        );
        write_file(
            &hook_remote_sql.join("models/s.sql"),
            "COPY (SELECT 1 AS n) TO 'build/out.parquet' (FORMAT parquet);\n",
        );
        assert_eq!(
            RunProtocol.extra_config_hash(
                &yaml(
                    "protocol: ../hook_remote_sql\noutputs:\n  build/out.parquet: build/out.parquet\n"
                ),
                &parent
            ),
            ExtraConfigHash::AlwaysStale
        );

        //    (c) on_init local-only sql: hook -> still Digest.
        let hook_local_sql = tmp.path().join("hook_local_sql");
        write_file(
            &hook_local_sql.join("arcform.yaml"),
            "name: hook_local_sql\noutputs:\n  - build/out.parquet\nhooks:\n  on_init:\n    name: setup_hook\n    sql: hooks/init.sql\nsteps:\n  - name: s\n    sql: models/s.sql\n",
        );
        write_file(
            &hook_local_sql.join("hooks/init.sql"),
            "CREATE TABLE IF NOT EXISTS audit (n INTEGER);\n",
        );
        write_file(
            &hook_local_sql.join("models/s.sql"),
            "COPY (SELECT 1 AS n) TO 'build/out.parquet' (FORMAT parquet);\n",
        );
        assert!(matches!(
            RunProtocol.extra_config_hash(
                &yaml(
                    "protocol: ../hook_local_sql\noutputs:\n  build/out.parquet: build/out.parquet\n"
                ),
                &parent
            ),
            ExtraConfigHash::Digest(_)
        ));

        // 9. Child connections:
        //    (a) step with connection: naming type: postgres -> AlwaysStale.
        let conn_pg = tmp.path().join("conn_pg");
        write_file(
            &conn_pg.join("arcform.yaml"),
            "name: conn_pg\nconnections:\n  pg:\n    type: postgres\n    host: db.example\n    database: app\n    credentials:\n      user: PG_USER\n      password: PG_PASS\noutputs:\n  - build/out.parquet\nsteps:\n  - name: pull\n    sql: models/pull.sql\n    connection: pg\n  - name: export\n    sql: models/export.sql\n",
        );
        write_file(
            &conn_pg.join("models/pull.sql"),
            "CREATE TABLE raw AS SELECT 1 AS id;\n",
        );
        write_file(
            &conn_pg.join("models/export.sql"),
            "COPY (SELECT * FROM raw) TO 'build/out.parquet' (FORMAT parquet);\n",
        );
        Manifest::load(&conn_pg).unwrap();
        assert_eq!(
            RunProtocol.extra_config_hash(
                &yaml("protocol: ../conn_pg\noutputs:\n  build/out.parquet: build/out.parquet\n"),
                &parent
            ),
            ExtraConfigHash::AlwaysStale
        );

        //    (b) on_init hook SQL reading a DuckLake connection whose path is local but
        //        options.data_path is s3://bucket/lake/ -> AlwaysStale.
        let conn_hook_lake = tmp.path().join("conn_hook_lake");
        write_file(
            &conn_hook_lake.join("arcform.yaml"),
            "name: conn_hook_lake\nconnections:\n  lake:\n    type: ducklake\n    path: lake/meta.ducklake\n    options:\n      data_path: s3://bucket/lake/\noutputs:\n  - build/out.parquet\nhooks:\n  on_init:\n    name: warm_lake\n    sql: hooks/init.sql\nsteps:\n  - name: s\n    sql: models/s.sql\n",
        );
        write_file(
            &conn_hook_lake.join("hooks/init.sql"),
            "CREATE TABLE raw AS SELECT * FROM lake.items;\n",
        );
        write_file(
            &conn_hook_lake.join("models/s.sql"),
            "COPY (SELECT * FROM raw) TO 'build/out.parquet' (FORMAT parquet);\n",
        );
        Manifest::load(&conn_hook_lake).unwrap();
        assert_eq!(
            RunProtocol.extra_config_hash(
                &yaml(
                    "protocol: ../conn_hook_lake\noutputs:\n  build/out.parquet: build/out.parquet\n"
                ),
                &parent
            ),
            ExtraConfigHash::AlwaysStale
        );

        //    (c) step on a local type: duckdb file connection (data/ref.duckdb) -> Digest.
        let conn_local_duckdb = tmp.path().join("conn_local_duckdb");
        write_file(
            &conn_local_duckdb.join("arcform.yaml"),
            "name: conn_local_duckdb\nconnections:\n  ref_db:\n    type: duckdb\n    path: data/ref.duckdb\noutputs:\n  - build/out.parquet\nsteps:\n  - name: pull\n    sql: models/pull.sql\n    connection: ref_db\n  - name: export\n    sql: models/export.sql\n",
        );
        write_file(&conn_local_duckdb.join("data/ref.duckdb"), "placeholder");
        write_file(
            &conn_local_duckdb.join("models/pull.sql"),
            "CREATE TABLE raw AS SELECT 1 AS id;\n",
        );
        write_file(
            &conn_local_duckdb.join("models/export.sql"),
            "COPY (SELECT * FROM raw) TO 'build/out.parquet' (FORMAT parquet);\n",
        );
        Manifest::load(&conn_local_duckdb).unwrap();
        assert!(matches!(
            RunProtocol.extra_config_hash(
                &yaml(
                    "protocol: ../conn_local_duckdb\noutputs:\n  build/out.parquet: build/out.parquet\n"
                ),
                &parent
            ),
            ExtraConfigHash::Digest(_)
        ));
    }

    #[test]
    fn run_refuses_boundary_mismatches_missing_secrets_and_cycles_before_spawning() {
        let tmp = tempdir().unwrap();
        let parent = tmp.path().join("parent");
        let child = tmp.path().join("child");
        fs::create_dir_all(&parent).unwrap();
        write_file(
            &child.join("arcform.yaml"),
            r#"
name: child
params:
  year:
    default: "2025"
inputs:
  req_slot:
    path: build/req.parquet
    required: true
  opt_slot:
    path: build/opt_dir/
    required: false
    kind: directory
outputs:
  - build/out.parquet
steps:
  - name: s
    command: echo ok
"#,
        );
        write_file(&parent.join("build/in.parquet"), "data");
        let env = HashMap::new();
        let dotenv = HashMap::new();
        let forwarded = Mutex::new(Vec::new());
        let ctx = test_ctx(&parent, &parent, &env, &dotenv, &forwarded);

        // Missing required input slot.
        let err = RunProtocol
            .run(&yaml("protocol: ../child\n"), &ctx)
            .unwrap_err()
            .to_string();
        assert!(err.contains("req_slot"), "{err}");

        // Undeclared input slot.
        let err = RunProtocol
            .run(
                &yaml("protocol: ../child\ninputs:\n  req_slot: build/in.parquet\n  extra: build/in.parquet\n"),
                &ctx,
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("extra"), "{err}");

        // Undeclared output.
        let err = RunProtocol
            .run(
                &yaml("protocol: ../child\ninputs:\n  req_slot: build/in.parquet\noutputs:\n  build/internal.parquet: build/out.parquet\n"),
                &ctx,
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("build/internal.parquet"), "{err}");

        // Undeclared param.
        let err = RunProtocol
            .run(
                &yaml("protocol: ../child\ninputs:\n  req_slot: build/in.parquet\nparams:\n  unknown_p: '1'\n"),
                &ctx,
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown_p"), "{err}");

        // Input slot kind mismatch (expects directory, given regular file).
        let err = RunProtocol
            .run(
                &yaml("protocol: ../child\ninputs:\n  req_slot: build/in.parquet\n  opt_slot: build/in.parquet\n"),
                &ctx,
            )
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("opt_slot") && err.contains("directory"),
            "{err}"
        );

        // Directory input without trailing '/' is refused cleanly before spawning.
        write_file(&parent.join("data/parts/p1.csv"), "id\n1\n");
        let err = RunProtocol
            .run(
                &yaml("protocol: ../child\ninputs:\n  req_slot: build/in.parquet\n  opt_slot: data/parts\n"),
                &ctx,
            )
            .unwrap_err();
        assert!(
            matches!(err, Error::ManifestValidation(_)),
            "expected ManifestValidation, got {err:?}"
        );
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("opt_slot")
                && err_msg.contains("data/parts")
                && err_msg.contains("data/parts/")
                && err_msg.contains("end with '/'"),
            "{err_msg}"
        );

        // Missing/empty secret names only the missing variable name, never other secret values.
        let mut dotenv_with_secret = HashMap::new();
        dotenv_with_secret.insert(
            "RUN_PROTOCOL_TEST_PRESENT_SECRET".to_string(),
            "secret-value-must-never-leak".to_string(),
        );
        dotenv_with_secret.insert("RUN_PROTOCOL_TEST_EMPTY_SECRET".to_string(), String::new());
        let ctx_secrets = test_ctx(&parent, &parent, &env, &dotenv_with_secret, &forwarded);
        let err = RunProtocol
            .run(
                &yaml(
                    "protocol: ../child\ninputs:\n  req_slot: build/in.parquet\nsecrets:\n  - RUN_PROTOCOL_TEST_PRESENT_SECRET\n  - RUN_PROTOCOL_TEST_EMPTY_SECRET\n  - RUN_PROTOCOL_TEST_MISSING_SECRET\n",
                ),
                &ctx_secrets,
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("RUN_PROTOCOL_TEST_EMPTY_SECRET"), "{err}");
        assert!(err.contains("RUN_PROTOCOL_TEST_MISSING_SECRET"), "{err}");
        assert!(!err.contains("secret-value-must-never-leak"), "{err}");
        assert!(forwarded.lock().unwrap().is_empty());

        // Cycle guard via ARC_SUBFLOW_STACK in ctx.env.
        let canon_child = fs::canonicalize(&child).unwrap();
        let mut cycle_env = HashMap::new();
        cycle_env.insert(
            SUBFLOW_STACK_ENV.to_string(),
            canon_child.to_string_lossy().into_owned(),
        );
        cycle_env.insert(SUBFLOW_DEPTH_ENV.to_string(), "1".to_string());
        let ctx_cycle = test_ctx(&parent, &parent, &cycle_env, &dotenv, &forwarded);
        let err = RunProtocol
            .run(
                &yaml("protocol: ../child\ninputs:\n  req_slot: build/in.parquet\n"),
                &ctx_cycle,
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("cycle"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_parent_inputs_accepts_recorded_staged_symlinks_and_refuses_planted_ones() {
        let tmp = tempdir().unwrap();
        let parent = tmp.path().join("parent");
        let ext = tmp.path().join("ext");
        let rogue = tmp.path().join("rogue");
        write_file(&ext.join("parts/a.csv"), "id\n1\n");
        write_file(&ext.join("parts/2024.csv"), "id\n2024\n");
        write_file(&ext.join("parts/2024/sub.csv"), "id\n202401\n");
        write_file(&ext.join("cross.csv"), "id\n2\n");
        write_file(&rogue.join("bad.csv"), "id\n9\n");
        std::os::unix::fs::symlink(rogue.join("bad.csv"), ext.join("parts/escape.csv")).unwrap();
        std::os::unix::fs::symlink(&rogue, ext.join("parts/escape_dir")).unwrap();

        let parent_manifest = Manifest::from_yaml_str(
            "\
name: parent
inputs:
  parts:
    path: data/parts/
    kind: directory
  cross_file:
    path: data/cross.csv
steps:
  - name: s
    command: echo ok
",
        )
        .unwrap();
        let child_manifest = Manifest::from_yaml_str(
            "\
name: child
inputs:
  parts:
    path: in/parts/
    kind: directory
  cross_file:
    path: in/cross.csv
steps:
  - name: s
    command: echo ok
",
        )
        .unwrap();

        fs::create_dir_all(parent.join("data")).unwrap();
        std::os::unix::fs::symlink(ext.join("parts"), parent.join("data/parts")).unwrap();
        std::os::unix::fs::symlink(ext.join("cross.csv"), parent.join("data/cross.csv")).unwrap();
        let mut staged = BTreeMap::new();
        staged.insert(
            "parts".to_string(),
            crate::subflow::record_staged_entry(&parent.join("data/parts")).unwrap(),
        );
        staged.insert(
            "cross_file".to_string(),
            crate::subflow::record_staged_entry(&parent.join("data/cross.csv")).unwrap(),
        );
        crate::subflow::write_staged_inputs(&parent, &staged).unwrap();

        let env = HashMap::new();
        let dotenv = HashMap::new();
        let forwarded = Mutex::new(Vec::new());
        let mut ctx = test_ctx(&parent, &parent, &env, &dotenv, &forwarded);
        ctx.parent_inputs = &parent_manifest.inputs;

        // Recorded directory symlink (with trailing '/') and cross-device file symlink both resolve.
        let cfg = RunProtocolConfig::parse_and_validate(&yaml(
            "protocol: ../child\ninputs:\n  parts: data/parts/\n  cross_file: data/cross.csv\n",
        ))
        .unwrap();
        let resolved = resolve_parent_inputs(&cfg, &child_manifest, &ctx).unwrap();
        assert_eq!(
            resolved,
            vec![
                (
                    "cross_file".to_string(),
                    fs::canonicalize(ext.join("cross.csv")).unwrap()
                ),
                (
                    "parts".to_string(),
                    fs::canonicalize(ext.join("parts")).unwrap()
                ),
            ]
        );

        // Forwarding a file and a subdirectory inside a recorded staged directory input succeeds.
        let sub_child_manifest = Manifest::from_yaml_str(
            "\
name: sub_child
inputs:
  sub:
    path: in/sub/
    kind: directory
  year:
    path: in/year.csv
steps:
  - name: s
    command: echo ok
",
        )
        .unwrap();
        let nested_cfg = RunProtocolConfig::parse_and_validate(&yaml(
            "protocol: ../sub_child\ninputs:\n  sub: data/parts/2024/\n  year: data/parts/2024.csv\n",
        ))
        .unwrap();
        let nested_resolved =
            resolve_parent_inputs(&nested_cfg, &sub_child_manifest, &ctx).unwrap();
        assert_eq!(
            nested_resolved,
            vec![
                (
                    "sub".to_string(),
                    fs::canonicalize(ext.join("parts/2024")).unwrap()
                ),
                (
                    "year".to_string(),
                    fs::canonicalize(ext.join("parts/2024.csv")).unwrap()
                ),
            ]
        );

        // Missing file inside a recorded staged directory input is refused.
        let missing_nested_cfg = RunProtocolConfig::parse_and_validate(&yaml(
            "protocol: ../sub_child\ninputs:\n  sub: data/parts/2024/\n  year: data/parts/missing.csv\n",
        ))
        .unwrap();
        let said = resolve_parent_inputs(&missing_nested_cfg, &sub_child_manifest, &ctx)
            .unwrap_err()
            .to_string();
        assert!(said.contains("cannot be read"), "{said}");

        // Internal symlink inside the staged directory pointing outside slot_target is refused
        // for both file and directory forwarding.
        let escape_file_cfg = RunProtocolConfig::parse_and_validate(&yaml(
            "protocol: ../sub_child\ninputs:\n  sub: data/parts/2024/\n  year: data/parts/escape.csv\n",
        ))
        .unwrap();
        assert!(resolve_parent_inputs(&escape_file_cfg, &sub_child_manifest, &ctx).is_err());

        let escape_dir_cfg = RunProtocolConfig::parse_and_validate(&yaml(
            "protocol: ../sub_child\ninputs:\n  sub: data/parts/escape_dir/\n  year: data/parts/2024.csv\n",
        ))
        .unwrap();
        assert!(resolve_parent_inputs(&escape_dir_cfg, &sub_child_manifest, &ctx).is_err());

        // User-planted external symlink on an undeclared path is still refused.
        std::os::unix::fs::symlink(&rogue, parent.join("data/planted")).unwrap();
        let planted_cfg = RunProtocolConfig::parse_and_validate(&yaml(
            "protocol: ../child\ninputs:\n  parts: data/planted/\n  cross_file: data/cross.csv\n",
        ))
        .unwrap();
        assert!(resolve_parent_inputs(&planted_cfg, &child_manifest, &ctx).is_err());

        // Tampering a recorded staged symlink target without updating staged-inputs.json is refused
        // both directly and when forwarding a nested path under it.
        fs::remove_file(parent.join("data/parts")).unwrap();
        std::os::unix::fs::symlink(&rogue, parent.join("data/parts")).unwrap();
        assert!(resolve_parent_inputs(&cfg, &child_manifest, &ctx).is_err());
        let tampered_nested_cfg = RunProtocolConfig::parse_and_validate(&yaml(
            "protocol: ../sub_child\ninputs:\n  sub: data/parts/\n  year: data/parts/bad.csv\n",
        ))
        .unwrap();
        assert!(resolve_parent_inputs(&tampered_nested_cfg, &sub_child_manifest, &ctx).is_err());
    }

    #[test]
    fn build_child_command_uses_clean_allowlist_and_expected_flags() {
        let tmp = tempdir().unwrap();
        let work_dir = tmp.path().join("work");
        let db_path = tmp.path().join("db/child.duckdb");
        let source_dir = tmp.path().join("src");
        let input_path = tmp.path().join("parent/build/in.parquet");
        let cfg = RunProtocolConfig::parse_and_validate(&yaml(
            r#"
protocol: ../child
params:
  year: "2026"
inputs:
  hts_json: build/hts.json
secrets:
  - MY_API_KEY
allow_publish: false
"#,
        ))
        .unwrap();

        let forwarded_names = vec!["MY_API_KEY".to_string()];
        let cmd = build_child_command(ChildCommandSpec {
            executable: Path::new("/bin/arc"),
            work_dir: &work_dir,
            db_path: &db_path,
            source_dir: &source_dir,
            cfg: &cfg,
            resolved_inputs: &[("hts_json".to_string(), input_path.clone())],
            forwarded_secret_names: &forwarded_names,
            secret_updates: None,
            next_stack: "/a\x1f/b",
            next_depth: 1,
            force: true,
            publish: true,
            no_publish: false,
            offline: true,
            assets: crate::local_assets::run_plan::AssetRunOptions {
                no_download: true,
                offline: true,
                verify_assets: true,
                ..Default::default()
            },
        });

        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"--no-notify".to_string()), "{args:?}");
        assert!(
            args.windows(2)
                .any(|w| w == ["--source-dir", &source_dir.to_string_lossy()]),
            "{args:?}"
        );
        assert!(args.contains(&"--no-publish".to_string()), "{args:?}");
        assert!(!args.contains(&"--publish".to_string()), "{args:?}");
        assert!(args.contains(&"--force".to_string()), "{args:?}");
        assert!(args.contains(&"--offline".to_string()), "{args:?}");
        assert!(
            !args.contains(&"--no-download-assets".to_string()),
            "{args:?}"
        );
        assert!(!args.contains(&"--download-assets".to_string()), "{args:?}");
        assert!(args.contains(&"--verify-assets".to_string()), "{args:?}");
        assert!(args.contains(&"--param=year=2026".to_string()), "{args:?}");
        assert!(
            args.contains(&format!("--input=hts_json={}", input_path.display())),
            "{args:?}"
        );
        assert!(args.contains(&"--secrets-stdin".to_string()), "{args:?}");
        assert!(
            args.contains(&"--forwarded-secret=MY_API_KEY".to_string()),
            "{args:?}"
        );

        let payload =
            build_secrets_stdin_payload(&[("MY_API_KEY".to_string(), "secret_xyz".to_string())])
                .unwrap()
                .expect("non-empty secrets payload");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&payload).unwrap(),
            serde_json::json!({"MY_API_KEY": "secret_xyz"})
        );
        assert!(
            build_secrets_stdin_payload(&[]).unwrap().is_none(),
            "empty secrets must produce no stdin payload"
        );

        let envs: BTreeMap<String, Option<String>> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|s| s.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(
            !envs.contains_key("MY_API_KEY"),
            "forwarded secret must never enter child cmd env: {envs:?}"
        );

        let sf_cmd = build_child_command_with_env(
            ChildCommandSpec {
                executable: Path::new("/bin/arc"),
                work_dir: &work_dir,
                db_path: &db_path,
                source_dir: &source_dir,
                cfg: &cfg,
                resolved_inputs: &[],
                forwarded_secret_names: &forwarded_names,
                secret_updates: None,
                next_stack: "/a\x1f/b",
                next_depth: 1,
                force: false,
                publish: false,
                no_publish: false,
                offline: true,
                assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            },
            |var| match var {
                "SNOWFLAKE_ADBC_DRIVER_PATH" => Some(std::ffi::OsString::from(
                    "/opt/adbc/libadbc_driver_snowflake.dylib",
                )),
                "MY_API_KEY" => Some(std::ffi::OsString::from("secret_xyz")),
                "UNLISTED_PARENT_VAR" => Some(std::ffi::OsString::from("should_not_pass")),
                _ => None,
            },
        );
        let sf_envs: BTreeMap<String, Option<String>> = sf_cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|s| s.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(
            sf_envs
                .get("SNOWFLAKE_ADBC_DRIVER_PATH")
                .and_then(|v| v.as_deref()),
            Some("/opt/adbc/libadbc_driver_snowflake.dylib")
        );
        assert!(!sf_envs.contains_key("MY_API_KEY"));
        assert!(!sf_envs.contains_key("UNLISTED_PARENT_VAR"));
        assert!(
            !args.iter().any(|a| a.contains("secret_xyz")),
            "forwarded secret value must never appear in cmd args: {args:?}"
        );
        assert_eq!(envs.get("ARCFORM_OFFLINE"), Some(&Some("1".to_string())));
        assert_eq!(
            envs.get(SUBFLOW_STACK_ENV),
            Some(&Some("/a\x1f/b".to_string()))
        );
        assert_eq!(envs.get(SUBFLOW_DEPTH_ENV), Some(&Some("1".to_string())));
        assert!(
            !envs.contains_key("ARC_SUBFLOW_SOURCE_DIR"),
            "child source dir must travel only via --source-dir, not env: {envs:?}"
        );
        assert!(!envs.contains_key("ARC_PUBLISH"), "{envs:?}");
        assert!(!envs.contains_key("ARC_TEST_ERROR_FILE"), "{envs:?}");
        assert!(!envs.contains_key("ARC_MEASURE_HISTORY"), "{envs:?}");

        // allow_publish: true + publish: true + no_publish: false + download_assets + verify_assets.
        let mut pub_cfg = cfg.clone();
        pub_cfg.allow_publish = true;
        let pub_cmd = build_child_command(ChildCommandSpec {
            executable: Path::new("/bin/arc"),
            work_dir: &work_dir,
            db_path: &db_path,
            source_dir: &source_dir,
            cfg: &pub_cfg,
            resolved_inputs: &[],
            forwarded_secret_names: &[],
            secret_updates: None,
            next_stack: "/a\x1f/b",
            next_depth: 1,
            force: false,
            publish: true,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions {
                download_assets: true,
                verify_assets: true,
                ..Default::default()
            },
        });
        let pub_args: Vec<String> = pub_cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(pub_args.contains(&"--publish".to_string()), "{pub_args:?}");
        assert!(
            !pub_args.contains(&"--no-publish".to_string()),
            "{pub_args:?}"
        );
        assert!(
            pub_args.contains(&"--download-assets".to_string()),
            "{pub_args:?}"
        );
        assert!(
            pub_args.contains(&"--verify-assets".to_string()),
            "{pub_args:?}"
        );
        assert!(!pub_args.contains(&"--offline".to_string()), "{pub_args:?}");
        assert!(
            !pub_args.contains(&"--no-download-assets".to_string()),
            "{pub_args:?}"
        );
        assert!(
            !pub_cmd
                .get_envs()
                .any(|(k, v)| k == "ARCFORM_OFFLINE" && v.is_some()),
            "ARCFORM_OFFLINE must not be set when parent is online"
        );

        // --no-download-assets without --offline passes --no-download-assets only (not --offline).
        let no_dl_cmd = build_child_command(ChildCommandSpec {
            executable: Path::new("/bin/arc"),
            work_dir: &work_dir,
            db_path: &db_path,
            source_dir: &source_dir,
            cfg: &cfg,
            resolved_inputs: &[],
            forwarded_secret_names: &[],
            secret_updates: None,
            next_stack: "/a",
            next_depth: 1,
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions {
                no_download: true,
                offline: false,
                ..Default::default()
            },
        });
        let no_dl_args: Vec<String> = no_dl_cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            no_dl_args.contains(&"--no-download-assets".to_string()),
            "{no_dl_args:?}"
        );
        assert!(
            !no_dl_args.contains(&"--offline".to_string()),
            "{no_dl_args:?}"
        );
        assert!(
            !no_dl_args.contains(&"--download-assets".to_string()),
            "{no_dl_args:?}"
        );
        assert!(
            !no_dl_args.contains(&"--verify-assets".to_string()),
            "{no_dl_args:?}"
        );
        assert!(
            !no_dl_cmd
                .get_envs()
                .any(|(k, v)| k == "ARCFORM_OFFLINE" && v.is_some()),
            "ARCFORM_OFFLINE must not be set for --no-download-assets"
        );

        // Default asset options omit all asset download flags and ARCFORM_OFFLINE.
        let default_cmd = build_child_command(ChildCommandSpec {
            executable: Path::new("/bin/arc"),
            work_dir: &work_dir,
            db_path: &db_path,
            source_dir: &source_dir,
            cfg: &cfg,
            resolved_inputs: &[],
            forwarded_secret_names: &[],
            secret_updates: None,
            next_stack: "/a",
            next_depth: 1,
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
        });
        let default_args: Vec<String> = default_cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        for flag in [
            "--offline",
            "--no-download-assets",
            "--download-assets",
            "--verify-assets",
        ] {
            assert!(
                !default_args.contains(&flag.to_string()),
                "{default_args:?}"
            );
        }
        assert!(
            !default_args.contains(&"--secrets-stdin".to_string()),
            "{default_args:?}"
        );
        assert!(
            !default_cmd
                .get_envs()
                .any(|(k, v)| k == "ARCFORM_OFFLINE" && v.is_some()),
            "ARCFORM_OFFLINE must not be set by default"
        );
    }

    #[test]
    fn finalize_child_run_ignores_stale_logs_sets_retryable_and_hands_back_outputs() {
        let tmp = tempdir().unwrap();
        let parent_dir = tmp.path().join("parent");
        let work_dir = parent_dir.join("build/.arcform/subflows/run_child-123/work");
        let runs_dir = contract::runs_dir(&work_dir);
        fs::create_dir_all(&parent_dir).unwrap();
        fs::create_dir_all(&runs_dir).unwrap();

        let stale_contract = sample_contract(
            "20260101-000000-stale",
            "success",
            Vec::new(),
            Vec::new(),
            ChecksSummary::default(),
        );
        contract::write_contract_scrubbed(
            &runs_dir,
            "20260101-000000-stale",
            &stale_contract,
            &crate::secrets::SecretScrubber::default(),
        )
        .unwrap();
        let existing_logs = snapshot_run_log_names(&runs_dir);
        let env = HashMap::new();
        let dotenv = HashMap::new();
        let forwarded = Mutex::new(Vec::new());
        let ctx = test_ctx(&parent_dir, &parent_dir, &env, &dotenv, &forwarded);
        let cfg = RunProtocolConfig::parse_and_validate(&yaml(
            "protocol: ../child\noutputs:\n  build/out.parquet: build/parent_out.parquet\n",
        ))
        .unwrap();

        // 1. Non-zero exit without a new run log does NOT read the stale prior log and sets retryable=true.
        let err = finalize_child_run(
            &ctx,
            &cfg,
            FinishedChild {
                protocol_name: "child",
                revision: None,
                source_hash: "hash",
                step_key: "run_child-123",
                work_dir: &work_dir,
                existing_logs: &existing_logs,
            },
            exit_status_with(1),
            "boom on preflight",
        )
        .unwrap_err();
        match err {
            Error::ChildRunFailed {
                code,
                message,
                child_run,
                retryable,
                ..
            } => {
                assert_eq!(code, 1);
                assert!(retryable);
                assert!(child_run.is_none());
                assert!(message.contains("boom on preflight"), "{message}");
            }
            other => panic!("expected ChildRunFailed, got {other:?}"),
        }

        // 2. Non-zero exit with a new check-failure run log sets retryable=false and bubbles risk + log_path.
        let check_step = StepEntry {
            name: "check_unique".to_string(),
            kind: StepKind::Check,
            op_ref: None,
            resolved_with: None,
            sql: None,
            status: StatusInfo {
                state: "failed".to_string(),
                skip_reason: None,
                error: None,
            },
            attempts: 1,
            start_sec: Some(0.0),
            duration_sec: Some(0.1),
            retry: None,
            timeout_sec: None,
            io: IoInfo::default(),
            ingress_meta: None,
            report: None,
            narrative: Narrative::default(),
            check: Some(CheckSection {
                name: "check_unique".to_string(),
                risk: "duplicate codes published".to_string(),
                severity: "error".to_string(),
                success: false,
                rows_returned: 3,
                sample: Vec::new(),
                sample_columns: Vec::new(),
                error: None,
                item: None,
            }),
            measure: None,
            packs: Vec::new(),
            connection: None,
            child_run: None,
            block: None,
            block_info: None,
            notes: Vec::new(),
        };
        let fail_contract = sample_contract(
            "20260101-000001-fail",
            "error",
            vec![check_step],
            Vec::new(),
            ChecksSummary {
                passed: 2,
                warned: 0,
                failed: 1,
                not_run: 0,
            },
        );
        contract::write_contract_scrubbed(
            &runs_dir,
            "20260101-000001-fail",
            &fail_contract,
            &crate::secrets::SecretScrubber::default(),
        )
        .unwrap();
        let err = finalize_child_run(
            &ctx,
            &cfg,
            FinishedChild {
                protocol_name: "child",
                revision: None,
                source_hash: "hash",
                step_key: "run_child-123",
                work_dir: &work_dir,
                existing_logs: &existing_logs,
            },
            exit_status_with(2),
            "",
        )
        .unwrap_err();
        match err {
            Error::ChildRunFailed {
                message,
                child_run,
                retryable,
                ..
            } => {
                assert!(!retryable);
                let cr = child_run.expect("child_run populated");
                assert_eq!(cr.failed_step.as_deref(), Some("check_unique"));
                assert_eq!(cr.checks.failed, 1);
                assert!(message.contains("child"), "{message}");
                assert!(message.contains("check_unique"), "{message}");
                assert!(message.contains("duplicate codes published"), "{message}");
                assert!(message.contains("20260101-000001-fail.json"), "{message}");
            }
            other => panic!("expected ChildRunFailed, got {other:?}"),
        }

        // 3. Exit 0 hands back declared output zero-copy and populates StepOutput.child_run.
        let existing_after_fail = snapshot_run_log_names(&runs_dir);
        write_file(&work_dir.join("build/out.parquet"), "parquet-bytes");
        let ok_contract = sample_contract(
            "20260101-000002-ok",
            "success",
            Vec::new(),
            vec![OutputEntry {
                path: "build/out.parquet".to_string(),
                kind: "file".to_string(),
                files: vec![OutputFile {
                    path: "build/out.parquet".to_string(),
                    bytes: 13,
                    sha256: "0".repeat(64),
                }],
                not_made: false,
            }],
            ChecksSummary {
                passed: 2,
                warned: 0,
                failed: 0,
                not_run: 0,
            },
        );
        contract::write_contract_scrubbed(
            &runs_dir,
            "20260101-000002-ok",
            &ok_contract,
            &crate::secrets::SecretScrubber::default(),
        )
        .unwrap();
        let out = finalize_child_run(
            &ctx,
            &cfg,
            FinishedChild {
                protocol_name: "child",
                revision: None,
                source_hash: "hash",
                step_key: "run_child-123",
                work_dir: &work_dir,
                existing_logs: &existing_after_fail,
            },
            exit_status_with(0),
            "",
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(parent_dir.join("build/parent_out.parquet")).unwrap(),
            "parquet-bytes"
        );
        assert!(!work_dir.join("build/out.parquet").exists());
        let cr = out.child_run.expect("child_run");
        assert_eq!(cr.run_id, "20260101-000002-ok");
        assert_eq!(
            cr.log_path,
            "build/.arcform/subflows/run_child-123/work/build/.arcform/runs/20260101-000002-ok.json"
        );
    }

    #[test]
    fn finalize_child_run_blames_failed_step_not_prior_warn_check_and_reports_corrupt_logs() {
        let tmp = tempdir().unwrap();
        let parent_dir = tmp.path().join("parent");
        let work_dir = parent_dir.join("build/.arcform/subflows/sub-123/work");
        let runs_dir = contract::runs_dir(&work_dir);
        fs::create_dir_all(&parent_dir).unwrap();
        fs::create_dir_all(&runs_dir).unwrap();

        let existing_logs = snapshot_run_log_names(&runs_dir);
        let env = HashMap::new();
        let dotenv = HashMap::new();
        let forwarded = Mutex::new(Vec::new());
        let ctx = test_ctx(&parent_dir, &parent_dir, &env, &dotenv, &forwarded);
        let cfg = RunProtocolConfig::parse_and_validate(&yaml("protocol: ../child\n")).unwrap();

        // Child has a prior warn-severity check followed by a downstream SQL/op step failure.
        let warn_step = StepEntry {
            name: "warn_check".to_string(),
            kind: StepKind::Check,
            op_ref: None,
            resolved_with: None,
            sql: None,
            status: StatusInfo {
                state: "success".to_string(),
                skip_reason: None,
                error: None,
            },
            attempts: 1,
            start_sec: Some(0.0),
            duration_sec: Some(0.1),
            retry: None,
            timeout_sec: None,
            io: IoInfo::default(),
            ingress_meta: None,
            report: None,
            narrative: Narrative::default(),
            check: Some(CheckSection {
                name: "warn_check".to_string(),
                risk: "advisory warning".to_string(),
                severity: "warn".to_string(),
                success: false,
                rows_returned: 4,
                sample: Vec::new(),
                sample_columns: Vec::new(),
                error: None,
                item: None,
            }),
            measure: None,
            packs: Vec::new(),
            connection: None,
            child_run: None,
            block: None,
            block_info: None,
            notes: Vec::new(),
        };
        let export_step = StepEntry {
            name: "export".to_string(),
            kind: StepKind::Op,
            op_ref: None,
            resolved_with: None,
            sql: None,
            status: StatusInfo {
                state: "failed".to_string(),
                skip_reason: None,
                error: None,
            },
            attempts: 1,
            start_sec: Some(0.1),
            duration_sec: Some(0.2),
            retry: None,
            timeout_sec: None,
            io: IoInfo::default(),
            ingress_meta: None,
            report: None,
            narrative: Narrative::default(),
            check: None,
            measure: None,
            packs: Vec::new(),
            connection: None,
            child_run: None,
            block: None,
            block_info: None,
            notes: Vec::new(),
        };
        let fail_contract = sample_contract(
            "20260101-000010-export-fail",
            "partial",
            vec![warn_step, export_step],
            Vec::new(),
            ChecksSummary {
                passed: 0,
                warned: 1,
                failed: 0,
                not_run: 0,
            },
        );
        contract::write_contract_scrubbed(
            &runs_dir,
            "20260101-000010-export-fail",
            &fail_contract,
            &crate::secrets::SecretScrubber::default(),
        )
        .unwrap();

        let err = finalize_child_run(
            &ctx,
            &cfg,
            FinishedChild {
                protocol_name: "child",
                revision: None,
                source_hash: "hash",
                step_key: "sub-123",
                work_dir: &work_dir,
                existing_logs: &existing_logs,
            },
            exit_status_with(2),
            "sql syntax error near FROM",
        )
        .unwrap_err();
        match err {
            Error::ChildRunFailed {
                message, retryable, ..
            } => {
                assert!(retryable);
                assert!(message.contains("export"), "{message}");
                assert!(message.contains("sql syntax error near FROM"), "{message}");
                assert!(!message.contains("advisory warning"), "{message}");
                assert!(!message.contains("warn_check"), "{message}");
            }
            other => panic!("expected ChildRunFailed, got {other:?}"),
        }

        // Unreadable/corrupt new run log on non-zero exit must report the corrupt log + detail.
        let existing_after_warn = snapshot_run_log_names(&runs_dir);
        fs::write(runs_dir.join("20260101-000011-corrupt.json"), "{not json").unwrap();
        let corrupt_err = finalize_child_run(
            &ctx,
            &cfg,
            FinishedChild {
                protocol_name: "child",
                revision: None,
                source_hash: "hash",
                step_key: "sub-123",
                work_dir: &work_dir,
                existing_logs: &existing_after_warn,
            },
            exit_status_with(2),
            "process aborted cleanly",
        )
        .unwrap_err();
        match corrupt_err {
            Error::ChildRunFailed {
                message, retryable, ..
            } => {
                assert!(retryable);
                assert!(
                    message.contains("20260101-000011-corrupt.json"),
                    "{message}"
                );
                assert!(message.contains("could not be read"), "{message}");
                assert!(!message.contains("before writing a run log"), "{message}");
                assert!(message.contains("process aborted cleanly"), "{message}");
            }
            other => panic!("expected ChildRunFailed, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn execute_child_command_enforces_timeout_and_truncates_stderr_tail() {
        let mut sleep_cmd = Command::new("sh");
        sleep_cmd.arg("-c").arg("sleep 5");
        let err = execute_child_command(
            &mut sleep_cmd,
            None,
            Some(Duration::from_millis(100)),
            "slow_subflow",
        )
        .unwrap_err();
        assert!(matches!(err, Error::StepTimeout { .. }), "{err:?}");

        let mut noisy_cmd = Command::new("sh");
        noisy_cmd
            .arg("-c")
            .arg("head -c 8192 /dev/zero | tr '\\0' 'x' >&2; printf 'TAIL_MARKER\\n' >&2; exit 3");
        let (status, tail) = execute_child_command(&mut noisy_cmd, None, None, "noisy").unwrap();
        assert_eq!(status.code(), Some(3));
        assert!(tail.len() <= STDERR_TAIL_BYTES, "len={}", tail.len());
        assert!(tail.ends_with("TAIL_MARKER\n"), "{tail}");

        let mut stdin_cmd = Command::new("sh");
        stdin_cmd.arg("-c").arg("cat >&2");
        let (status, echoed) = execute_child_command(
            &mut stdin_cmd,
            Some(br#"{"TOKEN":"abc12345"}"#.to_vec()),
            None,
            "stdin_pipe",
        )
        .unwrap();
        assert!(status.success());
        assert_eq!(echoed, r#"{"TOKEN":"abc12345"}"#);
    }

    #[test]
    fn finalize_child_run_attaches_child_run_on_hand_back_errors_and_surfaces_scrubbed_stderr() {
        let tmp = tempdir().unwrap();
        let parent_dir = tmp.path().join("parent");
        let work_dir = parent_dir.join("build/.arcform/subflows/sub-err/work");
        let runs_dir = contract::runs_dir(&work_dir);
        fs::create_dir_all(&parent_dir).unwrap();
        fs::create_dir_all(&runs_dir).unwrap();

        let env = HashMap::new();
        let dotenv = HashMap::new();
        let forwarded = Mutex::new(Vec::new());
        let ctx = test_ctx(&parent_dir, &parent_dir, &env, &dotenv, &forwarded);
        let scrubber = crate::secrets::SecretScrubber::new(vec!["top-secret-xyz".to_string()]);

        // 1. Kind mismatch in hand_back_requested_outputs wraps into ChildRunFailed with child_run.
        let existing_logs = snapshot_run_log_names(&runs_dir);
        write_file(&work_dir.join("build/parts/p1.txt"), "part-1");
        let dir_contract = sample_contract(
            "20260101-000020-dir",
            "success",
            Vec::new(),
            vec![OutputEntry {
                path: "build/parts".to_string(),
                kind: "directory".to_string(),
                files: vec![OutputFile {
                    path: "build/parts/p1.txt".to_string(),
                    bytes: 6,
                    sha256: "0".repeat(64),
                }],
                not_made: false,
            }],
            ChecksSummary {
                passed: 1,
                warned: 0,
                failed: 0,
                not_run: 0,
            },
        );
        contract::write_contract_scrubbed(
            &runs_dir,
            "20260101-000020-dir",
            &dir_contract,
            &crate::secrets::SecretScrubber::default(),
        )
        .unwrap();
        let mismatch_cfg = RunProtocolConfig::parse_and_validate(&yaml(
            "protocol: ../child\noutputs:\n  build/parts: build/parts\n",
        ))
        .unwrap();
        let err = finalize_child_run_with_scrubber(
            &ctx,
            &scrubber,
            &mismatch_cfg,
            FinishedChild {
                protocol_name: "child",
                revision: None,
                source_hash: "hash",
                step_key: "sub-err",
                work_dir: &work_dir,
                existing_logs: &existing_logs,
            },
            exit_status_with(0),
            "",
        )
        .unwrap_err();
        match err {
            Error::ChildRunFailed {
                code,
                message,
                child_run,
                retryable,
                ..
            } => {
                assert_eq!(code, 1);
                assert!(!retryable);
                let cr = child_run.expect("child_run must stay attached on kind mismatch");
                assert_eq!(cr.run_id, "20260101-000020-dir");
                assert_eq!(cr.checks.passed, 1);
                assert!(message.contains("lacks a trailing '/'"), "{message}");
            }
            other => panic!("expected ChildRunFailed, got {other:?}"),
        }

        // 2. Exit 0 with non-empty stderr returns scrubbed stderr; whitespace-only returns "".
        let existing_logs_2 = snapshot_run_log_names(&runs_dir);
        let ok_contract = sample_contract(
            "20260101-000021-warn",
            "success",
            Vec::new(),
            Vec::new(),
            ChecksSummary::default(),
        );
        contract::write_contract_scrubbed(
            &runs_dir,
            "20260101-000021-warn",
            &ok_contract,
            &crate::secrets::SecretScrubber::default(),
        )
        .unwrap();
        let warn_cfg =
            RunProtocolConfig::parse_and_validate(&yaml("protocol: ../child\n")).unwrap();
        let out = finalize_child_run_with_scrubber(
            &ctx,
            &scrubber,
            &warn_cfg,
            FinishedChild {
                protocol_name: "child",
                revision: None,
                source_hash: "hash",
                step_key: "sub-err",
                work_dir: &work_dir,
                existing_logs: &existing_logs_2,
            },
            exit_status_with(0),
            "warning: child note top-secret-xyz\n",
        )
        .unwrap();
        assert_eq!(out.stderr, "warning: child note ***REDACTED***\n");

        let existing_logs_3 = snapshot_run_log_names(&runs_dir);
        let quiet_contract = sample_contract(
            "20260101-000022-quiet",
            "success",
            Vec::new(),
            Vec::new(),
            ChecksSummary::default(),
        );
        contract::write_contract_scrubbed(
            &runs_dir,
            "20260101-000022-quiet",
            &quiet_contract,
            &crate::secrets::SecretScrubber::default(),
        )
        .unwrap();
        let quiet_out = finalize_child_run_with_scrubber(
            &ctx,
            &scrubber,
            &warn_cfg,
            FinishedChild {
                protocol_name: "child",
                revision: None,
                source_hash: "hash",
                step_key: "sub-err",
                work_dir: &work_dir,
                existing_logs: &existing_logs_3,
            },
            exit_status_with(0),
            "   \n\t ",
        )
        .unwrap();
        assert_eq!(quiet_out.stderr, "");
    }

    #[test]
    fn validate_child_containment_refuses_escaping_paths_and_allows_nested_subflow_and_remote() {
        let tmp = tempdir().unwrap();

        // 1. Escaping step sql / check / measure path.
        for (field, bad_path) in [
            ("sql", "../outside.sql"),
            ("check", "../outside_chk.sql\n    risk: bad"),
            ("measure", "/abs/measure.sql"),
        ] {
            let dir = tmp.path().join(format!("step_{field}"));
            let manifest_yaml = format!(
                "name: child_{field}\nsteps:\n  - name: bad_step\n    {field}: {bad_path}\n"
            );
            write_file(&dir.join("arcform.yaml"), &manifest_yaml);
            let m = Manifest::from_yaml_str(&manifest_yaml).unwrap();
            let err = validate_child_containment(&m, &dir, "call_child")
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(&format!("child_{field}")) && err.contains("bad_step"),
                "{err}"
            );
        }

        // 2. Escaping hook sql path and escaping read inside hook SQL.
        let hook_dir = tmp.path().join("hook_escape");
        let hook_yaml = "name: child_hook\nhooks:\n  on_init:\n    name: h\n    sql: ../shared/init.sql\nsteps:\n  - name: s\n    command: echo ok\n";
        write_file(&hook_dir.join("arcform.yaml"), hook_yaml);
        let hook_m = Manifest::from_yaml_str(hook_yaml).unwrap();
        let err = validate_child_containment(&hook_m, &hook_dir, "call_child")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("child_hook") && err.contains("../shared/init.sql"),
            "{err}"
        );

        let hook_sql_dir = tmp.path().join("hook_sql_read");
        let hook_sql_yaml = "name: child_hook_sql\nhooks:\n  on_init:\n    name: h\n    sql: hooks/init.sql\nsteps:\n  - name: s\n    command: echo ok\n";
        write_file(&hook_sql_dir.join("arcform.yaml"), hook_sql_yaml);
        write_file(
            &hook_sql_dir.join("hooks/init.sql"),
            "CREATE TABLE t AS SELECT * FROM read_csv('../shared/lookup.csv');\n",
        );
        let hook_sql_m = Manifest::from_yaml_str(hook_sql_yaml).unwrap();
        let err = validate_child_containment(&hook_sql_m, &hook_sql_dir, "call_child")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("child_hook_sql") && err.contains("../shared/lookup.csv"),
            "{err}"
        );

        // 3. Step SQL reading escaping path and command depends_on escaping path.
        let sql_dir = tmp.path().join("sql_escape");
        let sql_yaml = "name: child_sql\nsteps:\n  - name: load\n    sql: models/load.sql\n";
        write_file(&sql_dir.join("arcform.yaml"), sql_yaml);
        write_file(
            &sql_dir.join("models/load.sql"),
            "CREATE TABLE t AS SELECT * FROM read_csv('../shared/x.csv');\n",
        );
        let sql_m = Manifest::from_yaml_str(sql_yaml).unwrap();
        let err = validate_child_containment(&sql_m, &sql_dir, "call_child")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("child_sql") && err.contains("load") && err.contains("../shared/x.csv"),
            "{err}"
        );

        let dep_dir = tmp.path().join("dep_escape");
        let dep_yaml = "name: child_dep\nsteps:\n  - name: cmd\n    command: echo ok\n    depends_on: [../shared/raw.csv]\n";
        write_file(&dep_dir.join("arcform.yaml"), dep_yaml);
        let dep_m = Manifest::from_yaml_str(dep_yaml).unwrap();
        let err = validate_child_containment(&dep_m, &dep_dir, "call_child")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("child_dep") && err.contains("cmd") && err.contains("../shared/raw.csv"),
            "{err}"
        );

        // 4. Remote URL, SQL table, internal models/../x, and nested run_protocol ../grandchild are allowed.
        let ok_dir = tmp.path().join("ok_child");
        let ok_yaml = "\
name: ok_child
outputs:
  - build/out.parquet
steps:
  - name: call_gc
    op: run_protocol@1
    with:
      protocol: ../grandchild
      outputs:
        build/gc.parquet: build/gc.parquet
  - name: combine
    sql: models/combine.sql
";
        write_file(&ok_dir.join("arcform.yaml"), ok_yaml);
        write_file(
            &ok_dir.join("models/combine.sql"),
            "CREATE TABLE staged AS SELECT * FROM read_parquet('models/../build/gc.parquet');\n\
             COPY (SELECT * FROM staged JOIN read_csv('https://example.com/ref.csv') USING (id)) TO 'build/out.parquet' (FORMAT parquet);\n",
        );
        let ok_m = Manifest::from_yaml_str(ok_yaml).unwrap();
        validate_child_containment(&ok_m, &ok_dir, "call_child").unwrap();

        // 5. Child SQL step writing into child's own declared inputs: is refused before spawning.
        let sql_in_dir = tmp.path().join("sql_input_write");
        let sql_in_yaml = "\
name: child_input_write
inputs:
  parts:
    path: build/parts
    kind: directory
steps:
  - name: overwrite
    sql: models/overwrite.sql
";
        write_file(&sql_in_dir.join("arcform.yaml"), sql_in_yaml);
        write_file(
            &sql_in_dir.join("models/overwrite.sql"),
            "COPY (SELECT 1 AS x) TO 'build/parts/summary.csv';\n",
        );
        let sql_in_m = Manifest::from_yaml_str(sql_in_yaml).unwrap();
        let err = validate_child_containment(&sql_in_m, &sql_in_dir, "call_child")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("child_input_write")
                && err.contains("overwrite")
                && err.contains("build/parts/summary.csv")
                && err.contains("inputs.parts"),
            "{err}"
        );

        // 6. Child SQL hook writing into child's own declared inputs: is refused before spawning.
        let hook_in_dir = tmp.path().join("hook_input_write");
        let hook_in_yaml = "\
name: child_hook_input_write
inputs:
  parts:
    path: build/parts
    kind: directory
hooks:
  on_success:
    name: hook_overwrite
    sql: hooks/overwrite.sql
steps:
  - name: ok
    command: echo ok
";
        write_file(&hook_in_dir.join("arcform.yaml"), hook_in_yaml);
        write_file(
            &hook_in_dir.join("hooks/overwrite.sql"),
            "COPY (SELECT 1 AS x) TO 'build/parts/summary.csv';\n",
        );
        let hook_in_m = Manifest::from_yaml_str(hook_in_yaml).unwrap();
        let err = validate_child_containment(&hook_in_m, &hook_in_dir, "call_child")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("child_hook_input_write")
                && err.contains("on_success")
                && err.contains("hook_overwrite")
                && err.contains("build/parts/summary.csv")
                && err.contains("inputs.parts"),
            "{err}"
        );

        // 7. Out-of-folder local connections are refused; in-folder local and remote connections are allowed.
        let conn_escape_dir = tmp.path().join("conn_escape");
        let conn_escape_yaml = "\
name: child_conn_escape
connections:
  ref_db:
    type: duckdb
    path: ../shared/ref.duckdb
steps:
  - name: ok
    command: echo ok
";
        write_file(&conn_escape_dir.join("arcform.yaml"), conn_escape_yaml);
        let conn_escape_m = Manifest::from_yaml_str(conn_escape_yaml).unwrap();
        let err = validate_child_containment(&conn_escape_m, &conn_escape_dir, "call_child")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("child_conn_escape")
                && err.contains("ref_db")
                && err.contains("../shared/ref.duckdb")
                && err.contains("inputs:"),
            "{err}"
        );

        let conn_lake_escape_dir = tmp.path().join("conn_lake_escape");
        let conn_lake_escape_yaml = "\
name: child_lake_escape
connections:
  lake:
    type: ducklake
    path: lake/meta.ducklake
    options:
      data_path: ../shared/lake/
steps:
  - name: ok
    command: echo ok
";
        write_file(
            &conn_lake_escape_dir.join("arcform.yaml"),
            conn_lake_escape_yaml,
        );
        let conn_lake_escape_m = Manifest::from_yaml_str(conn_lake_escape_yaml).unwrap();
        let err =
            validate_child_containment(&conn_lake_escape_m, &conn_lake_escape_dir, "call_child")
                .unwrap_err()
                .to_string();
        assert!(
            err.contains("child_lake_escape")
                && err.contains("lake")
                && err.contains("../shared/lake/")
                && err.contains("inputs:"),
            "{err}"
        );

        let conn_ok_dir = tmp.path().join("conn_ok");
        let conn_ok_yaml = "\
name: child_conn_ok
connections:
  local_db:
    type: duckdb
    path: data/ref.duckdb
  pg:
    type: postgres
    host: db.example
    database: app
steps:
  - name: ok
    command: echo ok
";
        write_file(&conn_ok_dir.join("arcform.yaml"), conn_ok_yaml);
        let conn_ok_m = Manifest::from_yaml_str(conn_ok_yaml).unwrap();
        validate_child_containment(&conn_ok_m, &conn_ok_dir, "call_child").unwrap();
    }

    #[test]
    fn stage_listed_output_dir_copies_listed_files_and_detects_unlisted() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        write_file(&root.join("build/site/index.html"), "<h1>ok</h1>");
        write_file(&root.join("build/site/sub/extra.txt"), "extra");
        let listed = vec![crate::contract::OutputFile {
            path: "build/site/index.html".to_string(),
            bytes: 11,
            sha256: "abc".to_string(),
        }];
        assert!(dir_has_unlisted_files(&root, &root.join("build/site"), &listed).unwrap());
        let all_listed = vec![
            listed[0].clone(),
            crate::contract::OutputFile {
                path: "build/site/sub/extra.txt".to_string(),
                bytes: 5,
                sha256: "def".to_string(),
            },
        ];
        assert!(!dir_has_unlisted_files(&root, &root.join("build/site"), &all_listed).unwrap());

        let staged = stage_listed_output_dir(&root, "build/site", &listed).unwrap();
        assert_eq!(
            std::fs::read_to_string(staged.join("index.html")).unwrap(),
            "<h1>ok</h1>"
        );
        assert!(!staged.join("sub/extra.txt").exists());
        std::fs::remove_dir_all(&staged).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn stage_listed_output_dir_returns_err_and_cleans_up_when_copy_fails() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("build/site/index.html");
        write_file(&src, "<h1>ok</h1>");
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o000)).unwrap();

        let listed = vec![crate::contract::OutputFile {
            path: "build/site/index.html".to_string(),
            bytes: 11,
            sha256: "abc".to_string(),
        }];
        let res = stage_listed_output_dir(&root, "build/site", &listed);
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o644)).unwrap();

        assert!(
            res.is_err(),
            "unreadable source file must fail stage_listed_output_dir"
        );
        let leftover_temp = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".arc-handback-")
            });
        assert!(
            !leftover_temp,
            "failed stage_listed_output_dir must remove its temporary directory"
        );
    }
}
