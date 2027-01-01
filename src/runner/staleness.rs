//! Which steps a run must execute, and the hashes of configuration, parameters and files
//! that decide it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;

use super::{
    connection_lookup, env_with_step_secrets, load_dotenv_files, process_home_dir,
    resolve_available_params, resolve_local_asset_path, step_expands_tilde, step_uses_env_secrets,
};
use crate::asset::{AssetGraph, StepAssets};
use crate::asset_kind::AssetKind;
use crate::error::{Error, Result};
use crate::local_assets::run_plan::PackPlan;
use crate::manifest::{Manifest, Param};
use crate::operator;
use crate::precondition;
use crate::precondition::Precondition;
use crate::remote_freshness;
use crate::state::{self, SkipReason, StateBackend, StepStatus};

/// The staleness verdict for a run: which steps must execute, and — for each step that
/// ends up fresh — the typed reason it can be skipped. A fresh step forced to run by
/// downstream propagation has no entry in `skip_reasons` (it executed).
pub(super) struct Staleness {
    pub(super) stale: std::collections::HashSet<String>,
    pub(super) skip_reasons: HashMap<String, SkipReason>,
    /// For a step made stale by a local asset pack or a referenced parameter alone, why:
    /// `pack '<id>' updated` or `param '<name>' changed`.
    pub(super) stale_reasons: HashMap<String, String>,
    /// Steps whose verdict only their preconditions or an unresolved required parameter
    /// could give, when not evaluated, and the fresh steps downstream of one. Always empty
    /// for a run.
    pub(super) undecided: std::collections::HashSet<String>,
    /// Steps in `stale` only because a step upstream of them is, or because an earlier run
    /// rebuilt what they read and stopped before them, each with the reason it would have
    /// been skipped otherwise. At its turn in the run such a step is skipped
    /// with that reason after all when nothing it reads changed (see
    /// [`upstream_unchanged`]): the steps upstream that ran rewrote their files with the
    /// same bytes.
    pub(super) propagated: HashMap<String, SkipReason>,
    /// Cached `op_config_hash(step, source_dir)` computed during staleness evaluation so
    /// the execution loop records `sql_hash` without re-walking child protocol trees.
    pub(super) op_config_hashes: std::collections::BTreeMap<String, Option<String>>,
}

/// Pick the typed skip reason for a step whose preconditions all evaluated fresh: a
/// `tool` identity check and a `modified_after` clock check are each called out
/// distinctly from generic ones so the contract records *which* freshness mechanism
/// decided the skip.
///
/// A step carrying both is reported as `tool`: it is the more specific claim — this
/// named binary is the one it last ran against — and it is the claim a reader is
/// checking when a tool moves.
pub(super) fn precondition_skip_reason(preconditions: &[Precondition]) -> SkipReason {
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

/// A Protocol, the assets its steps declare, and the state its last runs recorded: what a
/// step's configuration and artifacts are compared against.
#[derive(Clone, Copy)]
pub(super) struct ProtocolAssets<'a> {
    pub(super) manifest: &'a Manifest,
    pub(super) dir: &'a Path,
    /// The folder the Protocol came from, which a child Protocol's relative path resolves
    /// against. `dir`, unless the run is in a workspace copy.
    pub(super) source_dir: &'a Path,
    pub(super) state: &'a dyn StateBackend,
    pub(super) asset_graph: &'a AssetGraph,
    pub(super) all_produced: &'a std::collections::HashSet<String>,
}

/// External side-effect results cached across multi-pass connection reconciliation in
/// [`compute_staleness`] so command preconditions and remote freshness probes run at most
/// once per step per run even when `on_init` view/macro reconciliation takes multiple passes.
#[derive(Default)]
pub(super) struct ExternalStalenessCache {
    preconditions: HashMap<String, bool>,
    remote_freshness: HashMap<String, remote_freshness::RemoteFreshness>,
}

/// What [`compute_staleness`] decides from.
pub(super) struct StalenessInputs<'a> {
    pub(super) protocol: ProtocolAssets<'a>,
    /// Every step runs, whatever its hashes say.
    pub(super) force: bool,
    /// Publishing steps are skipped in this run (`--no-publish`).
    pub(super) no_publish: bool,
    pub(super) env: Option<&'a HashMap<String, String>>,
    pub(super) strip_env: &'a std::collections::BTreeSet<String>,
    pub(super) secret_resolver: Option<&'a crate::secrets::SecretResolver>,
    pub(super) scrubber: Option<&'a crate::secrets::SecretScrubber>,
    pub(super) resolved_params: &'a HashMap<String, String>,
    pub(super) packs: &'a PackPlan,
    /// Per-step needed connections (from SQL words, views, macros, or `All` when unread),
    /// folded into SQL config hashes and remote-connection staleness when present.
    pub(super) step_needs: Option<&'a HashMap<String, crate::connection::Needs>>,
    /// Optional cross-pass cache for command preconditions and remote freshness probes.
    pub(super) external_cache: Option<&'a mut ExternalStalenessCache>,
    /// The only steps to judge, when the run is under way and the others are settled.
    pub(super) only: Option<&'a std::collections::HashSet<String>>,
}

/// Determine which steps are stale and need to execute.
///
/// A step is stale if:
/// - `force` is true (all steps run)
/// - It's a command step with no `preconditions:` (always re-runs)
/// - It has no prior state (first run), unless it is a `command:` step whose
///   `preconditions:` all hold, which can skip on its first run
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
/// - It captures a value that a step which may run names (skippable or always-running,
///   excluding a publishing step skipped by `no_publish`): the value is not kept between
///   runs, so that step would otherwise find it unset
/// - An upstream step (via the asset graph, or by capturing a value this step names) is
///   stale (downstream propagation). Such a step
///   that is otherwise fresh is also kept in `propagated`, and the run skips it after
///   all if what it reads proves unchanged once its upstream has run (see
///   [`upstream_unchanged`])
/// - What it reads from upstream is not what it last read (see [`upstream_inputs`]),
///   though the steps upstream are fresh: a run rebuilt it and stopped before this step.
///   Such a step is kept in `propagated` too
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
pub(super) fn compute_staleness(inputs: &mut StalenessInputs<'_>) -> Result<Staleness> {
    let StalenessInputs {
        protocol,
        force,
        no_publish,
        env,
        strip_env,
        secret_resolver,
        scrubber,
        resolved_params,
        packs,
        step_needs,
        external_cache,
        only,
    } = inputs;
    let only = *only;
    let settled = |name: &str| only.is_some_and(|only| !only.contains(name));
    let protocol = *protocol;
    let force = *force;
    let no_publish = *no_publish;
    let env = *env;
    let strip_env = *strip_env;
    let secret_resolver = *secret_resolver;
    let scrubber = *scrubber;
    let resolved_params = *resolved_params;
    let packs = *packs;
    let step_needs = *step_needs;
    let ProtocolAssets {
        manifest,
        dir,
        state,
        asset_graph,
        all_produced,
        ..
    } = protocol;
    let mut stale: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut undecided: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut stale_reasons: HashMap<String, String> = HashMap::new();

    if force {
        // Force mode: everything is stale — nothing is skipped, so no reasons.
        for step in manifest.in_run_order() {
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
    let descriptors = connection_descriptors(manifest, dir, secret_resolver);

    // Phase 1: Check each step's own staleness, and note why a fresh step is skippable.
    // Reasons are provisional until downstream propagation settles (Phase 3).
    let mut reasons: HashMap<String, SkipReason> = HashMap::new();
    let mut op_config_hashes: std::collections::BTreeMap<String, Option<String>> =
        std::collections::BTreeMap::new();
    let in_order = manifest.in_run_order();
    let leaves = manifest.leaves();
    for step in in_order.iter().copied() {
        if settled(&step.name) {
            continue;
        }
        // A block's list and its condition are read when the run reaches the block.
        // Without an environment (`would_run`), a block and its steps stay undecided;
        // a wait asks on each run.
        if step.is_block() || step.wait.is_some() {
            if env.is_some() || step.wait.is_some() {
                stale.insert(step.name.clone());
            } else {
                undecided.insert(step.name.clone());
            }
            continue;
        }
        if let Some(block) = manifest.block_of(&step.name) {
            if env.is_none() {
                undecided.insert(step.name.clone());
                continue;
            }
            if block.for_each.is_some() || block.retry.is_some() {
                stale.insert(step.name.clone());
                continue;
            }
            // A conditional block whose last answer wasn't yes runs all its steps when it
            // next says yes, and a step inside one runs when another step that makes the
            // same asset has run since it last did.
            let last_was_yes = state.get_step_state(&block.name)?.is_some_and(|prior| {
                prior.status == StepStatus::Success
                    && prior.sql_hash == super::block_run::CONDITION_YES
            });
            if !last_was_yes {
                stale.insert(step.name.clone());
                continue;
            }
            let my_last_run = state
                .get_step_state(&step.name)?
                .map(|prior| prior.last_run_at);
            let mut overwritten_since = false;
            if let Some(sa) = asset_graph.steps.get(&step.name) {
                'check_overwritten: for (asset, is_through) in sa
                    .creates
                    .iter()
                    .map(|a| (a, false))
                    .chain(sa.through_creates.iter().map(|t| (t, true)))
                {
                    for other in &leaves {
                        if other.name == step.name {
                            continue;
                        }
                        // Only an alternative maker in a different conditional block can
                        // overwrite this asset out of band; steps in the same block and
                        // ordinary steps outside are already covered by upstream_inputs
                        // and downstream propagation.
                        let in_other_cond_block =
                            manifest.block_of(&other.name).is_some_and(|other_block| {
                                other_block.only_if.is_some() && other_block.name != block.name
                            });
                        if !in_other_cond_block {
                            continue;
                        }
                        let other_creates =
                            asset_graph.steps.get(&other.name).is_some_and(|other_sa| {
                                if is_through {
                                    other_sa.through_creates.contains(asset)
                                } else {
                                    let kind = sa
                                        .declared_kind
                                        .get(asset)
                                        .copied()
                                        .unwrap_or(AssetKind::Table);
                                    other_sa.creates_matching(asset, kind)
                                }
                            });
                        if other_creates
                            && let Some(other_state) = state.get_step_state(&other.name)?
                            && my_last_run
                                .as_deref()
                                .is_none_or(|mine| other_state.last_run_at.as_str() > mine)
                        {
                            overwritten_since = true;
                            break 'check_overwritten;
                        }
                    }
                }
            }
            if overwritten_since {
                stale.insert(step.name.clone());
                continue;
            }
        }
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
            &protocol,
            &descriptors,
            step,
            step_needs.and_then(|map| map.get(&step.name)),
            env.is_some(),
            Some(&mut op_config_hashes),
            external_cache.as_deref_mut(),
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
            && let Some(reason) = capture_staleness(step, &leaves, dir, state)?
        {
            hash_check = HashCheck::Stale;
            stale_reasons.insert(step.name.clone(), reason);
        }

        // When only local artifacts differed (not config, remote validators, packs,
        // parameters, captures, or preconditions) and `is_hash_stale` confirmed an
        // upstream-fed read is hashed by `produced_artifact_hash`, keep the provisional
        // skip reason so `upstream_unchanged` rechecks `produced_artifact_hash` after the
        // upstream producer has run: a deleted or rewritten file restored with the same
        // bytes leaves the step skipped.
        let artifact_only_with_upstream_read =
            hash_check == HashCheck::ArtifactStale && !param_undecided;

        if step.preconditions.is_empty() {
            // No preconditions — hash + remote validators + parameters.
            match hash_check {
                HashCheck::Stale => {
                    stale.insert(step.name.clone());
                }
                HashCheck::ArtifactStale => {
                    stale.insert(step.name.clone());
                    if artifact_only_with_upstream_read {
                        reasons.insert(step.name.clone(), SkipReason::HashClean);
                    }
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
            let preconditions_fresh = match external_cache
                .as_ref()
                .and_then(|cache| cache.preconditions.get(&step.name).copied())
            {
                Some(fresh) => fresh,
                None => {
                    let fresh = precondition::evaluate_all(
                        &step.preconditions,
                        dir,
                        &step.name,
                        prec_env,
                        strip_env,
                        scrubber,
                    )?;
                    if let Some(cache) = external_cache.as_deref_mut() {
                        cache.preconditions.insert(step.name.clone(), fresh);
                    }
                    fresh
                }
            };
            if hash_check != HashCheck::Fresh || !preconditions_fresh {
                stale.insert(step.name.clone());
                if preconditions_fresh && artifact_only_with_upstream_read {
                    reasons.insert(
                        step.name.clone(),
                        precondition_skip_reason(&step.preconditions),
                    );
                }
            } else if param_undecided {
                undecided.insert(step.name.clone());
            } else {
                // Both clean — the precondition kind is the more specific signal.
                reasons.insert(
                    step.name.clone(),
                    precondition_skip_reason(&step.preconditions),
                );
            }
        } else if matches!(hash_check, HashCheck::Stale | HashCheck::ArtifactStale) {
            stale.insert(step.name.clone());
        } else {
            // Evaluating a precondition or probing a remote source can run a command,
            // ask the network or discard a fetch's sidecar, so with no environment
            // neither runs, and only they could say whether this step would run.
            undecided.insert(step.name.clone());
        }
    }

    // Phase 1b: A fresh step whose recorded `input_hash` is not what its upstream holds
    // now never read what is there: a run rebuilt an asset it reads and stopped before
    // reaching it. The producer is then fresh, so nothing in Phase 2 would reach the
    // step. It keeps its reason, so like a step Phase 2 reaches it is `propagated` and
    // decided at its turn: a deleted file its producer writes again with the same bytes
    // leaves it skipped. A row that is empty or in an earlier format is not compared: running
    // an unchanged `INSERT` for it would append its rows twice. Nor is an input that cannot
    // be read now: a file its producer made that is gone makes the producer stale, and
    // Phase 2 reaches this step from there.
    for step in leaves.iter().copied() {
        if settled(&step.name) || stale.contains(&step.name) {
            continue;
        }
        let Some(prior) = state.get_step_state(&step.name)? else {
            continue;
        };
        let Some(read) = UpstreamInputs::recorded(&prior.input_hash) else {
            continue;
        };
        let now = upstream_inputs(step, &leaves, dir, state, asset_graph, all_produced)?;
        if let Some(now) = now
            && missed_upstream(&read, &prior.last_run_at, &now)
        {
            stale.insert(step.name.clone());
        }
    }

    // Which earlier steps capture a value each step or block that can run in this run
    // names. A publishing step skipped by `no_publish` will not run, so it does not pull
    // its capturers in. A source that cannot be read has already made a skippable step stale.
    let captures: HashMap<&str, std::collections::BTreeMap<String, Vec<&crate::manifest::Step>>> =
        in_order
            .iter()
            .copied()
            .filter(|s| !(no_publish && super::step_publishes(s)))
            .filter_map(|s| {
                let named = step_captures(s, &in_order, dir)?;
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
        for (step_pos, step) in in_order.iter().copied().enumerate() {
            if !stale.contains(&step.name) || reasons.contains_key(&step.name) {
                continue;
            }
            let Some(sql_rel) = step.sql.as_deref() else {
                continue;
            };
            let has_prior_success = state
                .get_step_state(&step.name)?
                .is_some_and(|prev| !prev.last_success_sql_hash.is_empty());
            if !has_prior_success {
                continue;
            }
            let Ok(sql_text) = std::fs::read_to_string(dir.join(sql_rel)) else {
                continue;
            };
            let Some(target) = crate::record::manage_ddl_rename_source_from_sql(&sql_text) else {
                continue;
            };
            let target_lower = target.to_lowercase();
            let already_rebuilding = in_order[..step_pos].iter().any(|earlier| {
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
            if let Some(creator) = in_order[..step_pos].iter().rev().find(|earlier| {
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
                for ds in downstream_of(&[creator_name]) {
                    stale.insert(ds);
                }
                pulled_any = true;
            }
        }
    }

    // Phase 2c: A captured value lives only as long as the run, so any step that may run
    // (skippable or always-running, such as a check, measure, ungated command or publishing
    // operator when publishing is enabled) needs the steps whose values it names to run too.
    // That includes a step stale only because of its upstream: whether it runs is settled at
    // its turn, after the commands before it have been skipped or run. Each step brought in
    // can make more steps stale, which may name other values, so this repeats until nothing
    // is added.
    loop {
        let mut pulled: Vec<String> = Vec::new();
        for reader in in_order.iter().copied() {
            if !stale.contains(&reader.name) {
                continue;
            }
            for capturer in captures
                .get(reader.name.as_str())
                .into_iter()
                .flat_map(|named| named.values().flatten())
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
/// and reads as every step stale, but for a `command:` step with `preconditions:` that is
/// downstream of no stale step, which is undecided. A run's checks before staleness (the engine, the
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
pub(super) fn would_run_with(
    manifest: &Manifest,
    dir: &Path,
    asset_graph: &AssetGraph,
    packs: &PackPlan,
    cli_params: &[(String, String)],
) -> Result<WouldRun> {
    let built = AssetGraph::build_with_sql(manifest, dir, None);
    let (would, _) = would_run_with_plan(
        manifest,
        dir,
        asset_graph,
        &built.sql_steps,
        packs,
        cli_params,
    )?;
    Ok(would)
}

/// [`would_run_with`] returning both [`WouldRun`] and the reconciled per-step/hook
/// connection plan so callers such as `check_secrets` reuse the exact same fixed-point plan.
pub(super) fn would_run_with_plan(
    manifest: &Manifest,
    dir: &Path,
    asset_graph: &AssetGraph,
    step_sqls: &std::collections::BTreeMap<String, crate::introspect::StepSql>,
    packs: &PackPlan,
    cli_params: &[(String, String)],
) -> Result<(WouldRun, super::PlannedConnectionNeeds)> {
    let snapshot = state::DuckDbStateBackend::for_protocol(manifest, dir)?.snapshot()?;
    let dotenv_vars = load_dotenv_files(dir, &manifest.dotenv);
    let available_params = resolve_available_params(&manifest.params, &dotenv_vars, cli_params);
    let resolver = crate::secrets::SecretResolver::new(None, dotenv_vars);
    let db_path = manifest.db_path(dir).unwrap_or_default();
    let session = super::ConnectionSession::new(manifest, dir, &db_path, &resolver, None);
    let mut planned = session.plan_needs(manifest, dir, step_sqls)?;
    let no_strip = std::collections::BTreeSet::new();
    let max_passes = manifest.in_run_order().len() + 2;
    let mut pass = 0;
    let staleness = loop {
        let enriched = asset_graph.with_local_connection_reads(manifest, &planned.steps);
        let all_produced = all_produced_assets(&enriched);
        let st = compute_staleness(&mut StalenessInputs {
            protocol: ProtocolAssets {
                manifest,
                dir,
                source_dir: dir,
                state: &snapshot,
                asset_graph: &enriched,
                all_produced: &all_produced,
            },
            force: false,
            no_publish: false,
            env: None,
            strip_env: &no_strip,
            secret_resolver: None,
            scrubber: None,
            resolved_params: &available_params,
            packs,
            step_needs: Some(&planned.steps),
            external_cache: None,
            only: None,
        })?;
        let mut active = st.stale.clone();
        active.extend(st.undecided.iter().cloned());
        let reconciled = session.plan_needs_for_runnable(manifest, dir, step_sqls, &active)?;
        pass += 1;
        if reconciled.steps == planned.steps || pass >= max_passes {
            planned = reconciled;
            break st;
        }
        planned = reconciled;
    };
    Ok((
        WouldRun {
            stale: staleness.stale,
            undecided: staleness.undecided,
        },
        planned,
    ))
}

/// The text of a SQL file outside its comments, as DuckDB's command line reads the file, so a
/// comment naming `ARC_PARAM_*` does not make a step depend on that parameter.
///
/// Each batch of SQL is read alone, so a quote left open on a line DuckDB does not read as
/// SQL hides nothing in the SQL after it. A dot command, such as `.shell`, can use a
/// parameter too, so each is kept as it is.
pub(super) fn sql_file_outside_comments(file: &[u8]) -> String {
    let (batches, commands) = crate::engine::cli_batches_and_commands(file);
    let mut out = Vec::new();
    for batch in &batches {
        out.extend(strip_sql_comments(&batch.text));
        out.push(b'\n');
    }
    for command in &commands {
        out.extend_from_slice(command);
        out.push(b'\n');
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// One batch of SQL with each comment replaced by a space, and strings and names kept whole,
/// so a comment marker inside a string hides nothing after it.
pub(super) fn strip_sql_comments(batch: &[u8]) -> Vec<u8> {
    let sql = crate::engine::strip_unicode_spaces(batch);
    let mut out = Vec::new();
    let mut i = 0;
    while i < sql.len() {
        let (end, comment) = crate::introspect::next_piece(&sql, i);
        out.extend_from_slice(if comment { b" " } else { &sql[i..end] });
        i = end;
    }
    out
}

/// Whether `haystack` contains `needle` bounded on both sides by non-identifier ASCII
/// characters, so `ARC_PARAM_YEAR` does not match `ARC_PARAM_YEAR_END`.
pub(super) fn contains_ident(haystack: &str, needle: &str) -> bool {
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
pub(super) fn step_referenced_params(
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
        texts.push(sql_file_outside_comments(&bytes));
    } else if let Some(query) = crate::check::question(step) {
        texts.push(sql_file_outside_comments(query.as_bytes()));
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
pub(super) fn captured_hash(value: &str, scrubber: &crate::secrets::SecretScrubber) -> String {
    state::content_hash(scrubber.scrub(value).as_bytes())
}

/// The captured values `step` names through `ARC_PARAM_<NAME>`, found as
/// [`step_referenced_params`] finds a parameter: each upper-cased name, with every earlier
/// step in `steps` that captures it, in run order. Pass `manifest.in_run_order()` when
/// `step` may be a block so capturers inside or after the block are not included. `None`
/// when the step's source cannot be read.
pub(super) fn step_captures<'a>(
    step: &crate::manifest::Step,
    steps: &[&'a crate::manifest::Step],
    dir: &Path,
) -> Option<std::collections::BTreeMap<String, Vec<&'a crate::manifest::Step>>> {
    let mut captures: std::collections::BTreeMap<String, Vec<&crate::manifest::Step>> =
        std::collections::BTreeMap::new();
    for s in steps.iter().copied().take_while(|s| s.name != step.name) {
        if let Some(output) = s.output.as_ref() {
            captures.entry(output.to_uppercase()).or_default().push(s);
        }
    }
    if !captures.is_empty() {
        let texts = step_env_texts(step, dir)?;
        captures.retain(|name, _| names_env_param(&texts, name));
    }
    Some(captures)
}

/// `param_hash` with the captured values added: the one `step` captured itself, and each
/// one it read. `captured` holds this run's, by the step that captured it. A value whose
/// step was skipped was not there to read, so it is left out rather than claimed.
pub(super) fn with_captures(
    param_hash: String,
    step: &crate::manifest::Step,
    steps: &[&crate::manifest::Step],
    dir: &Path,
    captured: &HashMap<String, String>,
) -> String {
    let Some(named) = step_captures(step, steps, dir) else {
        return param_hash;
    };
    let mut added: Vec<(String, &String)> = named
        .iter()
        .filter_map(|(name, capturers)| {
            let value = capturers
                .iter()
                .rev()
                .find_map(|by| captured.get(&by.name))?;
            Some((format!("{CAPTURE_READ_KEY}{name}"), value))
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
pub(super) fn capture_staleness(
    step: &crate::manifest::Step,
    steps: &[&crate::manifest::Step],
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
    for (name, capturers) in &named {
        // Pick the capturer that ran most recently (breaking ties by later position in
        // run order), so opposite conditional blocks that capture the same name compare
        // against the branch that actually ran rather than an older or skipped one.
        let mut latest: Option<(&crate::manifest::Step, String, String)> = None;
        for by in capturers {
            let Some(row) = state.get_step_state(&by.name)? else {
                continue;
            };
            let mut recorded: std::collections::BTreeMap<String, String> =
                serde_json::from_str(&row.param_hash).unwrap_or_default();
            let Some(val) = recorded.remove(CAPTURED_KEY) else {
                continue;
            };
            let newer = latest
                .as_ref()
                .is_none_or(|(_, best_at, _)| row.last_run_at.as_str() >= best_at.as_str());
            if newer {
                latest = Some((*by, row.last_run_at, val));
            }
        }
        let Some((by, _, now)) = latest else {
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

/// Every step downstream of `root` (via the asset graph or captured `output:` references),
/// excluding `root` itself. Used by runtime staleness propagation when a step not in the
/// initial `stale` set runs because its live connection needs changed.
pub(super) fn downstream_for_step(
    root: &str,
    steps: &[&crate::manifest::Step],
    dir: &Path,
    asset_graph: &AssetGraph,
) -> std::collections::HashSet<String> {
    let captures: HashMap<&str, std::collections::BTreeMap<String, Vec<&crate::manifest::Step>>> =
        steps
            .iter()
            .copied()
            .filter(|s| step_can_skip(s))
            .filter_map(|s| {
                step_captures(s, steps, dir)
                    .filter(|named| !named.is_empty())
                    .map(|named| (s.name.as_str(), named))
            })
            .collect();
    let mut found = downstream_steps(&[root.to_string()], asset_graph, &captures);
    found.remove(root);
    found
}

/// `roots` and every step downstream of one: through an asset, or by naming a value it
/// captures.
fn downstream_steps(
    roots: &[String],
    asset_graph: &AssetGraph,
    captures: &HashMap<&str, std::collections::BTreeMap<String, Vec<&crate::manifest::Step>>>,
) -> std::collections::HashSet<String> {
    let mut found: std::collections::HashSet<String> = roots.iter().cloned().collect();
    loop {
        let from: Vec<String> = found.iter().cloned().collect();
        found.extend(asset_graph.downstream_steps(&from));
        let readers: Vec<String> = captures
            .iter()
            .filter(|(name, named)| {
                !found.contains(**name)
                    && named
                        .values()
                        .any(|capturers| capturers.iter().any(|by| found.contains(&by.name)))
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
pub(super) fn param_fingerprint(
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
pub(super) fn step_param_fingerprint(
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
pub(super) enum ParamStaleness {
    Fresh,
    Stale(String),
    Undecided,
}

pub(super) fn format_param_reason(verb: &str, names: &[&str]) -> String {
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
pub(super) fn param_staleness(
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
pub(super) fn command_config_hash(step: &crate::manifest::Step) -> String {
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
/// for the connection a top-level `engine:` implies, from `secret_resolver` (process
/// environment, explicit `--secrets-stdin`/`--secrets-file` channel, then `dotenv:`
/// files), falling back to process environment over `dotenv:` when called without one.
/// Builds the prelude only to read its descriptors: nothing is refused, attached or
/// started.
pub(super) fn connection_descriptors(
    manifest: &Manifest,
    dir: &Path,
    secret_resolver: Option<&crate::secrets::SecretResolver>,
) -> Vec<crate::connection::ConnectionDescriptor> {
    use crate::connection::{PreludeMode, PreludeOptions, connection_prelude};
    if manifest.connections.is_empty() && crate::introspect::engine_is_duckdb(&manifest.engine) {
        return Vec::new();
    }
    let lookup = match secret_resolver {
        Some(resolver) => resolver.connection_env_map(),
        None => {
            let dotenv = load_dotenv_files(dir, &manifest.dotenv);
            connection_lookup(&dotenv)
        }
    };
    connection_prelude(
        manifest,
        dir,
        &lookup,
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

/// The connections `step` reaches: the one its query runs on, each whose tables or
/// database file its SQL names, and any connection named by `needs` (for example through a
/// view, macro, `USE`, or dynamic SQL), in `descriptors` order.
pub(super) fn step_connections<'a>(
    manifest: &Manifest,
    step: &crate::manifest::Step,
    assets: Option<&StepAssets>,
    descriptors: &'a [crate::connection::ConnectionDescriptor],
    needs: Option<&crate::connection::Needs>,
) -> Vec<&'a crate::connection::ConnectionDescriptor> {
    use crate::connection::ConnectionAssetTarget;
    if matches!(needs, Some(crate::connection::Needs::All)) {
        return descriptors.iter().collect();
    }
    let mut names = std::collections::BTreeSet::new();
    if let Some((alias, _)) = crate::connection::resolved_step_connection(manifest, step) {
        names.insert(alias.to_ascii_lowercase());
    }
    if let Some(crate::connection::Needs::Only(extra)) = needs {
        names.extend(extra.iter().cloned());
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
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn sql_config_hash(
    manifest: &Manifest,
    step: &crate::manifest::Step,
    content: &[u8],
    assets: Option<&StepAssets>,
    descriptors: &[crate::connection::ConnectionDescriptor],
) -> String {
    sql_config_hash_with_needs(manifest, step, content, assets, descriptors, None)
}

pub(super) fn sql_config_hash_with_needs(
    manifest: &Manifest,
    step: &crate::manifest::Step,
    content: &[u8],
    assets: Option<&StepAssets>,
    descriptors: &[crate::connection::ConnectionDescriptor],
    needs: Option<&crate::connection::Needs>,
) -> String {
    let used = step_connections(manifest, step, assets, descriptors, needs);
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
pub(super) fn reaches_remote_connection(step_assets: Option<&StepAssets>) -> bool {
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
pub(super) fn op_config_hash(step: &crate::manifest::Step, source_dir: &Path) -> Option<String> {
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

/// Outcome of checking a step's config hash, local artifacts and remote validators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HashCheck {
    /// Config, local artifacts and remote validators all match the prior successful run.
    Fresh,
    /// Config, prior status and remote validators match, and only `produced_artifact_hash`
    /// differed or could not be computed.
    ArtifactStale,
    /// At least one config, prior status or remote validator changed or could not be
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
pub(super) fn is_hash_stale(
    protocol: &ProtocolAssets,
    descriptors: &[crate::connection::ConnectionDescriptor],
    step: &crate::manifest::Step,
    needs: Option<&crate::connection::Needs>,
    allow_network: bool,
    op_config_hashes: Option<&mut std::collections::BTreeMap<String, Option<String>>>,
    external_cache: Option<&mut ExternalStalenessCache>,
) -> Result<HashCheck> {
    let &ProtocolAssets {
        manifest,
        dir,
        source_dir,
        state,
        asset_graph,
        all_produced,
    } = protocol;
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
                    sql_config_hash_with_needs(
                        manifest,
                        step,
                        &content,
                        asset_graph.steps.get(&step.name),
                        descriptors,
                        needs,
                    ) != prior_state.sql_hash
                } else {
                    true // File missing — will error during execution.
                }
            } else {
                false // Neither sql:, op: nor command: — validation rejects this.
            };

            let needs_remote = needs.is_some_and(|n| {
                let catalog = crate::connection::connection_catalog(manifest);
                catalog.iter().any(|(alias, target)| {
                    *target == crate::connection::ConnectionAssetTarget::Remote && n.includes(alias)
                })
            });
            if config_stale
                || reaches_remote_connection(asset_graph.steps.get(&step.name))
                || needs_remote
            {
                return Ok(HashCheck::Stale);
            }

            // Config is unchanged — now ask whether the local assets this step is
            // answerable for still hold. This is the check that catches a produced
            // file being edited, truncated or deleted underneath an unchanged
            // manifest, which config hashing alone structurally cannot see.
            let artifact_stale = match produced_artifact_hash(
                step,
                dir,
                asset_graph,
                all_produced,
                Unreadable::for_step(step),
            ) {
                None => true,
                Some(current_artifact_hash) => current_artifact_hash != prior_state.artifact_hash,
            };
            if artifact_stale
                && (!allow_network
                    || !has_upstream_fed_artifact_read(step, asset_graph, all_produced))
            {
                return Ok(HashCheck::Stale);
            }

            // Config and local artifacts hold — now check any remote assets this step
            // reads or produces against their recorded validators.
            let freshness = match external_cache
                .as_ref()
                .and_then(|cache| cache.remote_freshness.get(&step.name).copied())
            {
                Some(cached) => cached,
                None => {
                    let remote = step_remote_assets(step, asset_graph, all_produced);
                    let probed = remote_freshness::check_step_remote_freshness(
                        &remote,
                        &prior_state.remote_state,
                        allow_network,
                    );
                    if let Some(cache) = external_cache {
                        cache.remote_freshness.insert(step.name.clone(), probed);
                    }
                    probed
                }
            };
            match freshness {
                remote_freshness::RemoteFreshness::Fresh => Ok(if artifact_stale {
                    HashCheck::ArtifactStale
                } else {
                    HashCheck::Fresh
                }),
                remote_freshness::RemoteFreshness::Stale => Ok(HashCheck::Stale),
                remote_freshness::RemoteFreshness::Undecided => Ok(HashCheck::Undecided),
            }
        }
    }
}

/// Whether `asset` is produced by a step that runs strictly before `step_name` in
/// `asset_graph.step_order` (falling back to `all_produced` when `step_order` does not
/// list `step_name`). A step that only mutates an existing file after `step_name` does
/// not own `asset` yet, so `step_name` still hashes it as an external input.
pub(super) fn is_produced_before_step(
    asset_graph: &AssetGraph,
    all_produced: &std::collections::HashSet<String>,
    step_name: &str,
    asset: &str,
) -> bool {
    match asset_graph.step_order.iter().position(|s| s == step_name) {
        Some(step_pos) => asset_graph.step_order[..step_pos].iter().any(|earlier| {
            asset_graph
                .steps
                .get(earlier)
                .is_some_and(|sa| sa.produces.contains(asset))
        }),
        None => all_produced.contains(asset),
    }
}

/// Pre-write snapshot of `input_hash` when an earlier step tracks one or more mutated
/// database files by content digest (`read\x1f<file>`) in `UpstreamInputs::before`.
pub(super) struct InputHashRebaseline {
    /// `read\x1f<file>` keys in `recorded_before` for files mutated by the writer.
    pub(super) tracked_keys: std::collections::BTreeSet<String>,
    /// The step's recorded `UpstreamInputs::before` map before the writer ran.
    pub(super) recorded_before: std::collections::BTreeMap<String, String>,
    /// The step's recorded `UpstreamInputs::all` hash before the writer ran.
    pub(super) recorded_all: String,
    /// Whether `now.all == recorded.all` held right before the writer ran.
    pub(super) all_matched_before_write: bool,
}

/// An earlier step whose recorded file hashes (`artifact_hash` and, when `input_hash` is
/// `Some`, its mutated-file entries in `input_hash`) may be advanced once a later disjoint
/// local-database writer commits.
pub(super) struct RebaselineCandidate<'a> {
    pub(super) step: &'a crate::manifest::Step,
    pub(super) mutated_files_norm: std::collections::BTreeSet<String>,
    pub(super) pre_artifact_entries: std::collections::BTreeMap<String, String>,
    pub(super) input_hash: Option<InputHashRebaseline>,
}

/// Snapshot earlier steps whose recorded `artifact_hash` currently matches disk, and when
/// `recorded.before` in `input_hash` holds `read\x1f<file>` content-digest entries for
/// mutated files the step reads, whose tracked entries also match disk (differences in
/// unrelated `before` entries do not block eligibility and are kept as recorded by
/// [`rebaselined_input_hash`]).
///
/// Only steps whose reads of each mutated local SQLite or DuckDB database file resolve
/// (after expanding stored views) to relations disjoint from the written tables, with no
/// trigger on any written table, no call to a user macro stored in the database, and no
/// indirect reach through stored Protocol views or macros (or that only mutated the file
/// without reading it) are included.
#[allow(clippy::too_many_arguments)]
pub(super) fn earlier_steps_to_rebaseline<'a>(
    writer: &crate::manifest::Step,
    leaves: &[&'a crate::manifest::Step],
    manifest: &Manifest,
    dir: &Path,
    state: &dyn StateBackend,
    asset_graph: &AssetGraph,
    all_produced: &std::collections::HashSet<String>,
    indirect_needs: impl Fn(&crate::manifest::Step) -> crate::connection::Needs,
) -> Result<Vec<RebaselineCandidate<'a>>> {
    if !asset_graph.steps.get(&writer.name).is_some_and(|wa| {
        wa.changes
            .iter()
            .any(|asset| asset_graph.mutates_existing_file(wa, asset))
    }) {
        return Ok(Vec::new());
    }
    let mut catalogue_cache: HashMap<String, Option<LocalDbCatalogue>> = HashMap::new();
    let mut eligible = Vec::new();

    for &earlier in leaves {
        if earlier.name == writer.name {
            break;
        }
        if !step_can_skip(earlier) {
            continue;
        }
        let indirect = indirect_needs(earlier);
        let Some(file_plans) = asset_graph.rebaseline_check(writer, earlier, manifest, &indirect)
        else {
            continue;
        };
        let Some(prior) = state.get_step_state(&earlier.name)? else {
            continue;
        };
        if prior.status != StepStatus::Success
            || prior.artifact_hash.is_empty()
            || prior.artifact_hash == "MISSING"
        {
            continue;
        }
        let Some(pre_artifact_entries) = produced_artifact_entries(
            earlier,
            dir,
            asset_graph,
            all_produced,
            Unreadable::for_step(earlier),
        ) else {
            continue;
        };
        if hash_artifact_entries(&pre_artifact_entries) != prior.artifact_hash {
            continue;
        }

        // Inspect and update `input_hash` only when a mutated file read by `earlier` has
        // an actual `read\x1f<spelling>` content-digest entry in `recorded.before` (using
        // `earlier`'s own spelling). Write-only mutators and steps without such an entry
        // advance `artifact_hash` alone and leave `input_hash` untouched.
        let input_hash = if let Some(recorded) = UpstreamInputs::recorded(&prior.input_hash) {
            let tracked_keys: std::collections::BTreeSet<String> = file_plans
                .values()
                .filter(|plan| !plan.read_tables.is_empty())
                .flat_map(|plan| plan.reader_spellings.iter())
                .filter(|spelling| {
                    is_produced_before_step(asset_graph, all_produced, &earlier.name, spelling)
                })
                .map(|spelling| format!("read\u{1f}{spelling}"))
                .filter(|key| recorded.before.contains_key(key))
                .collect();
            if tracked_keys.is_empty() {
                None
            } else {
                let Some(pre_inputs) =
                    upstream_inputs(earlier, leaves, dir, state, asset_graph, all_produced)?
                else {
                    continue;
                };
                if !tracked_keys
                    .iter()
                    .all(|key| pre_inputs.before.get(key) == recorded.before.get(key))
                {
                    continue;
                }
                Some(InputHashRebaseline {
                    tracked_keys,
                    recorded_before: recorded.before,
                    all_matched_before_write: pre_inputs.all == recorded.all,
                    recorded_all: recorded.all,
                })
            }
        } else {
            None
        };

        // Verify against each mutated database file's read-only catalogue that no written
        // table carries a trigger, neither `earlier` nor any read view calls a user macro
        // stored in the file, and `earlier`'s read relations (including every view passed
        // through and its underlying base tables) are disjoint from `writer_tables`. Fail
        // closed on any read error, cycle, unparseable SQL, or dynamic view.
        let mut all_disjoint = true;
        let mut earlier_funcs: Option<Option<std::collections::BTreeSet<String>>> = None;
        for (file_norm, plan) in &file_plans {
            let catalogue = catalogue_cache
                .entry(file_norm.clone())
                .or_insert_with(|| load_local_db_catalogue(manifest, dir, file_norm));
            let Some(cat) = catalogue.as_ref() else {
                all_disjoint = false;
                break;
            };
            if !cat.macro_names.is_empty() {
                let funcs = earlier_funcs.get_or_insert_with(|| {
                    let sql_file = earlier.sql_file()?;
                    let sql = std::fs::read_to_string(dir.join(sql_file)).ok()?;
                    crate::introspect::read_sql_function_names(&sql, cat.dialect)
                });
                let Some(called) = funcs.as_ref() else {
                    all_disjoint = false;
                    break;
                };
                if called.iter().any(|name| cat.macro_names.contains(name)) {
                    all_disjoint = false;
                    break;
                }
            }
            if !cat.verify_disjoint(&plan.read_tables, &plan.writer_tables) {
                all_disjoint = false;
                break;
            }
        }
        if !all_disjoint {
            continue;
        }

        eligible.push(RebaselineCandidate {
            step: earlier,
            mutated_files_norm: file_plans.keys().cloned().collect(),
            pre_artifact_entries,
            input_hash,
        });
    }
    Ok(eligible)
}

/// Recompute `cand`'s `artifact_hash` after the disjoint local-database writer succeeds,
/// failing closed (`None`) if any hashed entry other than the eligible mutated database
/// files in `cand.mutated_files_norm` changed, disappeared, or appeared on disk.
pub(super) fn rebaselined_artifact_hash(
    cand: &RebaselineCandidate<'_>,
    dir: &Path,
    record_graph: &AssetGraph,
    all_produced: &std::collections::HashSet<String>,
) -> Option<String> {
    let post_entries = produced_artifact_entries(
        cand.step,
        dir,
        record_graph,
        all_produced,
        Unreadable::for_step(cand.step),
    )?;
    if post_entries.len() != cand.pre_artifact_entries.len() {
        return None;
    }
    for (name, pre_digest) in &cand.pre_artifact_entries {
        let post_digest = post_entries.get(name)?;
        if !cand
            .mutated_files_norm
            .contains(&crate::asset::normalize_fs_key(name))
            && post_digest != pre_digest
        {
            return None;
        }
    }
    Some(hash_artifact_entries(&post_entries))
}

/// Build the updated `input_hash` row for `cand` after `writer` succeeds, refreshing only
/// the tracked `read\x1f<file>` entries in `recorded_before` (leaving any unrelated entries
/// as recorded) and preserving `recorded_all` whenever `all` already differed before the
/// write, any unrelated entry in `before` differed, or `writer` also wrote another asset
/// `cand_step` reads.
pub(super) fn rebaselined_input_hash(
    writer: &crate::manifest::Step,
    cand_step: &crate::manifest::Step,
    snap: &InputHashRebaseline,
    post_inputs: UpstreamInputs,
    record_graph: &AssetGraph,
) -> Option<String> {
    let mut updated_before = snap.recorded_before.clone();
    for key in &snap.tracked_keys {
        let post_val = post_inputs.before.get(key)?;
        updated_before.insert(key.clone(), post_val.clone());
    }
    let writer_touched_other_read = record_graph
        .steps
        .get(&writer.name)
        .zip(record_graph.steps.get(&cand_step.name))
        .is_none_or(|(wa, ea)| {
            wa.produces
                .iter()
                .any(|p| ea.reads.contains(p) && !record_graph.mutates_existing_file(wa, p))
        });
    let all = if snap.all_matched_before_write
        && !writer_touched_other_read
        && post_inputs.before == updated_before
    {
        post_inputs.all
    } else {
        snap.recorded_all.clone()
    };
    Some(
        UpstreamInputs {
            before: updated_before,
            all,
            runs: std::collections::BTreeMap::new(),
        }
        .to_row(),
    )
}

/// Resolve the raw declared path, [`ConnectionType`](crate::connection::ConnectionType),
/// and all connection aliases for a normalised local database file asset in
/// `manifest.connections`, failing closed on conflicting connection types.
fn local_connection_for_file<'a>(
    manifest: &'a Manifest,
    file_norm: &str,
) -> Option<(
    &'a str,
    crate::connection::ConnectionType,
    std::collections::BTreeSet<String>,
)> {
    let mut found: Option<(&'a str, crate::connection::ConnectionType)> = None;
    let mut aliases = std::collections::BTreeSet::new();
    for (alias, conn) in &manifest.connections {
        let Some(raw_path) = conn.path.as_deref() else {
            continue;
        };
        if !conn.r#type.is_local_file(Some(raw_path)) {
            continue;
        }
        if crate::manifest::normalize_declared_path(raw_path).to_lowercase() != file_norm {
            continue;
        }
        aliases.insert(alias.to_lowercase());
        match found {
            None => found = Some((raw_path, conn.r#type)),
            Some((_, prev_type)) if prev_type == conn.r#type => {}
            Some(_) => return None,
        }
    }
    found.map(|(path, kind)| (path, kind, aliases))
}

/// Read-only catalogue snapshot of a local DuckDB or SQLite database file used to expand
/// stored views to every relation they depend on and detect triggers on written tables or
/// user macros stored in the database.
struct LocalDbCatalogue {
    dialect: &'static str,
    base_tables: std::collections::BTreeSet<(String, String)>,
    views: std::collections::BTreeMap<(String, String), String>,
    triggered_tables: std::collections::BTreeSet<(String, String)>,
    macro_names: std::collections::BTreeSet<String>,
    allowed_catalogs: std::collections::BTreeSet<String>,
}

impl LocalDbCatalogue {
    /// Whether no table in `writer_tables` has a trigger and every relation in
    /// `read_tables` resolves (recursively through stored views, recording every view
    /// passed through as well as base tables) to relations disjoint from `writer_tables`
    /// without calling any user macro in `macro_names`. Fails closed on unknown relations,
    /// cycles, or unparseable/dynamic views.
    fn verify_disjoint(
        &self,
        read_tables: &std::collections::BTreeSet<(String, String)>,
        writer_tables: &std::collections::BTreeSet<(String, String)>,
    ) -> bool {
        if writer_tables
            .iter()
            .any(|t| self.triggered_tables.contains(t))
        {
            return false;
        }
        let mut resolved = std::collections::BTreeSet::new();
        let mut visiting = std::collections::BTreeSet::new();
        let mut visited = std::collections::BTreeSet::new();
        for rel in read_tables {
            if !self.expand_relation(rel, &mut visiting, &mut visited, &mut resolved) {
                return false;
            }
        }
        resolved.is_disjoint(writer_tables)
    }

    fn expand_relation(
        &self,
        rel: &(String, String),
        visiting: &mut std::collections::BTreeSet<(String, String)>,
        visited: &mut std::collections::BTreeSet<(String, String)>,
        resolved: &mut std::collections::BTreeSet<(String, String)>,
    ) -> bool {
        if self.base_tables.contains(rel) {
            resolved.insert(rel.clone());
            return true;
        }
        if visited.contains(rel) {
            return true;
        }
        let Some(view_sql) = self.views.get(rel) else {
            return false;
        };
        if !visiting.insert(rel.clone()) {
            return false;
        }
        resolved.insert(rel.clone());
        let Some(reading) = crate::introspect::read_view_relations(
            view_sql,
            self.dialect,
            &rel.0,
            &self.allowed_catalogs,
        ) else {
            return false;
        };
        if reading
            .function_names
            .iter()
            .any(|name| self.macro_names.contains(name))
        {
            return false;
        }
        for child in reading.relations {
            if !self.expand_relation(&child, visiting, visited, resolved) {
                return false;
            }
        }
        visiting.remove(rel);
        visited.insert(rel.clone());
        true
    }
}

/// Read base tables, stored view definitions, trigger target tables, and (for DuckDB) user
/// macro names from a local DuckDB or SQLite database file using an in-memory read-only
/// DuckDB attach, dropping the handle before returning. Fails closed (`None`) on
/// unsupported types or read errors.
fn load_local_db_catalogue(
    manifest: &Manifest,
    dir: &Path,
    file_norm: &str,
) -> Option<LocalDbCatalogue> {
    use crate::connection::ConnectionType;

    let (raw_path, kind, mut allowed_catalogs) = local_connection_for_file(manifest, file_norm)?;
    let full_path = dir.join(raw_path);
    if !full_path.is_file() {
        return None;
    }
    allowed_catalogs.insert("__arc_chk".to_string());
    if let Some(stem) = full_path.file_stem().and_then(|s| s.to_str()) {
        allowed_catalogs.insert(stem.to_lowercase());
    }
    let escaped = full_path.to_string_lossy().replace('\'', "''");
    let conn = crate::scratch_duckdb::open_in_memory().ok()?;
    let mut base_tables = std::collections::BTreeSet::new();
    let mut views = std::collections::BTreeMap::new();
    let mut triggered_tables = std::collections::BTreeSet::new();
    let mut macro_names = std::collections::BTreeSet::new();
    let dialect = match kind {
        ConnectionType::Duckdb => {
            conn.execute_batch(&format!("ATTACH '{escaped}' AS __arc_chk (READ_ONLY);"))
                .ok()?;
            let mut tbl_stmt = conn
                .prepare(
                    "SELECT lower(schema_name), lower(table_name) \
                     FROM duckdb_tables() \
                     WHERE database_name = '__arc_chk' AND NOT internal AND NOT temporary",
                )
                .ok()?;
            let tbl_rows = tbl_stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .ok()?;
            for row in tbl_rows {
                base_tables.insert(row.ok()?);
            }
            let mut view_stmt = conn
                .prepare(
                    "SELECT lower(schema_name), lower(view_name), sql \
                     FROM duckdb_views() \
                     WHERE database_name = '__arc_chk' AND NOT internal AND NOT temporary",
                )
                .ok()?;
            let view_rows = view_stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .ok()?;
            for row in view_rows {
                let (schema, name, sql) = row.ok()?;
                views.insert((schema, name), sql);
            }
            let mut trig_stmt = conn
                .prepare(
                    "SELECT lower(schema_name), lower(table_name) \
                     FROM duckdb_triggers() \
                     WHERE database_name = '__arc_chk'",
                )
                .ok()?;
            let trig_rows = trig_stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .ok()?;
            for row in trig_rows {
                triggered_tables.insert(row.ok()?);
            }
            let mut macro_stmt = conn
                .prepare(
                    "SELECT lower(function_name) \
                     FROM duckdb_functions() \
                     WHERE database_name = '__arc_chk' AND NOT internal \
                       AND macro_definition IS NOT NULL",
                )
                .ok()?;
            let macro_rows = macro_stmt
                .query_map([], |row| row.get::<_, String>(0))
                .ok()?;
            for row in macro_rows {
                macro_names.insert(row.ok()?);
            }
            "duckdb"
        }
        ConnectionType::Sqlite => {
            conn.execute_batch(&format!(
                "LOAD sqlite; ATTACH '{escaped}' AS __arc_chk (TYPE sqlite, READ_ONLY);"
            ))
            .ok()?;
            let mut tbl_stmt = conn
                .prepare(
                    "SELECT lower(name) FROM sqlite_query('__arc_chk', \
                     'SELECT name FROM sqlite_master \
                      WHERE type = ''table'' AND name NOT LIKE ''sqlite\\_%'' ESCAPE ''\\''')",
                )
                .ok()?;
            let tbl_rows = tbl_stmt.query_map([], |row| row.get::<_, String>(0)).ok()?;
            for row in tbl_rows {
                base_tables.insert(("main".to_string(), row.ok()?));
            }
            let mut view_stmt = conn
                .prepare(
                    "SELECT lower(name), sql FROM sqlite_query('__arc_chk', \
                     'SELECT name, sql FROM sqlite_master \
                      WHERE type = ''view'' AND name NOT LIKE ''sqlite\\_%'' ESCAPE ''\\''')",
                )
                .ok()?;
            let view_rows = view_stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .ok()?;
            for row in view_rows {
                let (name, sql) = row.ok()?;
                views.insert(("main".to_string(), name), sql);
            }
            let mut trig_stmt = conn
                .prepare(
                    "SELECT lower(tbl_name) FROM sqlite_query('__arc_chk', \
                     'SELECT tbl_name FROM sqlite_master WHERE type = ''trigger''')",
                )
                .ok()?;
            let trig_rows = trig_stmt
                .query_map([], |row| row.get::<_, String>(0))
                .ok()?;
            for row in trig_rows {
                triggered_tables.insert(("main".to_string(), row.ok()?));
            }
            "sqlite"
        }
        _ => return None,
    };
    Some(LocalDbCatalogue {
        dialect,
        base_tables,
        views,
        triggered_tables,
        macro_names,
        allowed_catalogs,
    })
}

/// Whether `step` has a read hashed by `produced_artifact_hash` (not produced by an
/// earlier step or by `step` itself, and not under an earlier produced directory) that an
/// earlier step feeds.
fn has_upstream_fed_artifact_read(
    step: &crate::manifest::Step,
    asset_graph: &AssetGraph,
    all_produced: &std::collections::HashSet<String>,
) -> bool {
    asset_graph.steps.get(&step.name).is_some_and(|sa| {
        let Some(pos) = asset_graph.step_order.iter().position(|n| n == &step.name) else {
            return false;
        };
        sa.reads.iter().any(|read| {
            let kind = declared_kind_of(sa, read);
            is_hashable_kind(sa, read)
                && !sa.produces.contains(read.as_str())
                && !is_produced_before_step(asset_graph, all_produced, &step.name, read.as_str())
                && !asset_graph.is_under_earlier_produced_directory(&step.name, read, kind)
                && asset_graph.step_order[..pos].iter().any(|earlier| {
                    asset_graph
                        .steps
                        .get(earlier)
                        .is_some_and(|esa| esa.feeds_read(read, kind))
                })
        })
    })
}

/// Whether `step` has a skip path at all (false for un-gated command steps, checks,
/// measures, and `always_runs` operators). Used to avoid probing remote assets for steps
/// that always execute regardless of validators.
pub(super) fn step_can_skip(step: &crate::manifest::Step) -> bool {
    !(step.is_check()
        || step.is_measure()
        || always_runs(step)
        || (step.command.is_some() && step.preconditions.is_empty()))
}

/// Every asset name produced by any step in the manifest — the global "who owns this"
/// set `produced_artifact_hash` consults to tell a file a step reads directly with no
/// producer (an external input) apart from one produced upstream (already covered by
/// that producer's own staleness plus downstream propagation).
pub(super) fn all_produced_assets(asset_graph: &AssetGraph) -> std::collections::HashSet<String> {
    asset_graph
        .steps
        .values()
        .flat_map(|sa| sa.produces.iter().cloned())
        .collect()
}

/// Whether `step` is an operator that runs on every run (`Operator::always_runs_for`).
pub(super) fn always_runs(step: &crate::manifest::Step) -> bool {
    let with = step.with.as_ref().unwrap_or(&serde_yaml::Value::Null);
    step.op
        .as_deref()
        .is_some_and(|op| operator::resolve(op).is_ok_and(|o| o.always_runs_for(with)))
}

/// The remote assets that decide whether `step` is up to date, without the outputs of
/// an operator whose addresses say nothing of what they hold
/// (`Operator::outputs_have_validators`).
pub(super) fn step_remote_assets(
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

/// Hash a single disk-backed asset (`File`, `Directory`, or `Pattern`) using the shared
/// local path / glob resolution rules. Returns `None` when the asset cannot be resolved
/// or read.
pub(super) fn hash_asset_on_disk(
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
pub(super) fn hash_asset_for_step(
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
pub(super) fn missing_declared_produces(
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
pub(super) fn is_hashable_kind(assets: &StepAssets, name: &str) -> bool {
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
pub(super) fn kind_is_hashed(kind: AssetKind) -> bool {
    match kind {
        AssetKind::File | AssetKind::Directory | AssetKind::Pattern => true,
        AssetKind::Table | AssetKind::Remote => false,
    }
}

/// `assets.declared_kind.get(name)`, defaulting to `File` — the one place both
/// `is_hashable_kind` and `produced_artifact_hash` resolve a name's kind, so the
/// defensive default can never drift between the two call sites.
pub(super) fn declared_kind_of(assets: &StepAssets, name: &str) -> AssetKind {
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
pub(super) enum Unreadable {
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
    pub(super) fn for_step(step: &crate::manifest::Step) -> Self {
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
pub(super) fn hash_pattern_matches(base: &Path, pattern: &str) -> Option<String> {
    hash_pattern_matches_with_home(base, pattern, None, false)
}

pub(super) fn hash_pattern_matches_with_home(
    base: &Path,
    pattern: &str,
    home: Option<&str>,
    expand_tilde: bool,
) -> Option<String> {
    hash_pattern_files(base, pattern, home, expand_tilde, false)
}

/// [`hash_pattern_matches_with_home`], over the files [`drop_hidden_matches`] keeps when
/// `skip_hidden` is set.
pub(super) fn hash_pattern_files(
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

/// Whether `pattern` matches `path`, one `/` component at a time (including `**` for any
/// number of components), using [`component_matches`] for each segment.
pub(crate) fn pattern_matches(pattern: &[&str], path: &[&str]) -> bool {
    match (pattern.split_first(), path.split_first()) {
        (None, None) => true,
        (Some((&"**", rest)), _) => {
            pattern_matches(rest, path)
                || path
                    .split_first()
                    .is_some_and(|(_, below)| pattern_matches(pattern, below))
        }
        (Some((head, rest)), Some((name, below))) => {
            component_matches(head, name) && pattern_matches(rest, below)
        }
        _ => false,
    }
}

pub(super) fn glob_match(p: &[char], n: &[char]) -> bool {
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

/// Compute the ordered `(asset_name, digest)` pairs hashed by [`produced_artifact_hash`].
fn produced_artifact_entries(
    step: &crate::manifest::Step,
    dir: &Path,
    asset_graph: &AssetGraph,
    all_produced: &std::collections::HashSet<String>,
    unreadable: Unreadable,
) -> Option<std::collections::BTreeMap<String, String>> {
    let step_assets = asset_graph.steps.get(&step.name);
    let mut names: Vec<&String> = Vec::new();
    if let Some(assets) = step_assets {
        names.extend(
            assets
                .produces
                .iter()
                .filter(|n| is_hashable_kind(assets, n)),
        );
        names.extend(assets.reads.iter().filter(|n| {
            is_hashable_kind(assets, n)
                && !is_produced_before_step(asset_graph, all_produced, &step.name, n.as_str())
                && !asset_graph.is_under_earlier_produced_directory(
                    &step.name,
                    n,
                    declared_kind_of(assets, n),
                )
        }));
    }
    names.sort();
    names.dedup();

    let declared_case = step_assets.map(|a| &a.declared_case);
    let home = process_home_dir();
    let expand_tilde = step_expands_tilde(step);

    let mut entries = std::collections::BTreeMap::new();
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
        entries.insert(name.clone(), digest);
    }
    Some(entries)
}

fn hash_artifact_entries(entries: &std::collections::BTreeMap<String, String>) -> String {
    let mut buf = String::new();
    for (name, digest) in entries {
        buf.push_str(name);
        buf.push('\u{1f}'); // unit separator — cheap guard against name/hash collision
        buf.push_str(digest);
        buf.push('\n');
    }
    state::content_hash(buf.as_bytes())
}

/// A combined content hash over every asset a step is answerable for that is
/// actually backed by bytes on disk — `File`, `Directory` and `Pattern` kinds, per
/// `declared_kind`: what it produces, plus what it reads directly that nothing in
/// the manifest produces (an external input — the shape of a file a `command:` step
/// writes before a typed step owns it). A `Pattern` is hashed as the files it matches.
/// `Table` and `Remote` never participate — a table is left to the existing config-hash
/// and downstream-propagation machinery, and a remote asset to its validators (see
/// [`remote_freshness`]). This only ever adds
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
/// A step with no file, directory or pattern among those assets hashes the
/// empty input deterministically — stable across runs, so it never falsely reads as
/// changed.
pub(super) fn produced_artifact_hash(
    step: &crate::manifest::Step,
    dir: &Path,
    asset_graph: &AssetGraph,
    all_produced: &std::collections::HashSet<String>,
    unreadable: Unreadable,
) -> Option<String> {
    produced_artifact_entries(step, dir, asset_graph, all_produced, unreadable)
        .map(|entries| hash_artifact_entries(&entries))
}

/// What an [`upstream_inputs`] starts with, naming the entries it is made of. Change
/// it whenever those entries change, so that a row an earlier arc wrote is not read as
/// upstream data having changed. arc 0.3.0 wrote the hash alone.
const INPUT_HASH_FORMAT: &str = "v2:";

/// What a step reads from upstream, as [`upstream_inputs`] finds it.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct UpstreamInputs {
    /// What each input holds, leaving out the steps that run after the reader.
    pub(super) before: std::collections::BTreeMap<String, String>,
    /// The hash of every input, those steps included.
    pub(super) all: String,
    /// When the step behind each input in `before` last ran. Not recorded.
    #[serde(skip)]
    pub(super) runs: std::collections::BTreeMap<String, String>,
}

impl UpstreamInputs {
    /// `None` for a row with none or in another format.
    pub(super) fn recorded(input_hash: &str) -> Option<Self> {
        input_hash
            .strip_prefix(INPUT_HASH_FORMAT)
            .and_then(|inputs| serde_json::from_str(inputs).ok())
    }

    /// The form [`StepState::input_hash`](crate::state::StepState::input_hash) keeps.
    pub(super) fn to_row(&self) -> String {
        format!("{INPUT_HASH_FORMAT}{}", serde_json::json!(self))
    }
}

/// What an input compared by its step's last run holds when that step never ran.
const NEVER_RAN: &str = "never";

/// Whether upstream holds something `now` that a step did not read when it last ran, at
/// `read_at`, and recorded `read`. An input in both is compared by what it holds. Editing
/// the manifest can add an input, take one away or change how it is compared, and that alone
/// is not data that differs. One in only `now` counts when the step behind it has run since.
/// One in only `read` never does: nothing says whether its step last ran while this one still
/// read it, and running an unchanged `INSERT` for it would append its rows twice.
pub(super) fn missed_upstream(read: &UpstreamInputs, read_at: &str, now: &UpstreamInputs) -> bool {
    now.before
        .iter()
        .any(|(input, holds)| match read.before.get(input) {
            Some(held) => holds != held,
            None => now
                .runs
                .get(input)
                .is_some_and(|ran| ran != NEVER_RAN && ran.as_str() > read_at),
        })
}

/// A fingerprint of what `step` reads from upstream, recorded when the step succeeds
/// and compared by [`upstream_unchanged`] once the steps upstream of it have run again.
///
/// For each asset it reads that another step produces:
///
/// - when one or more earlier steps produce a `Directory` strictly containing the read
///   (not matching the folder itself), those containing-directory producers (and any exact
///   producers) enter by `last_run_at`. If additional earlier steps only partly cover the
///   read (such as a step writing one file into a read glob), those partial producers
///   enter by the read's content hash (with their latest run in `runs`) so unchanged
///   rewrites stay skipped.
/// - otherwise, a FILE, DIRECTORY or PATTERN whose raw name is not produced by an earlier
///   step (falling back to `all_produced` when the step is absent from `step_order`) and
///   not under an earlier produced directory (for example a read fed only by partial
///   producers, or a single file/pattern producer of the same kind spelled differently
///   such as `./build/out.csv` vs `build/out.csv`), with at most one exact producer, read
///   but not also written by this step, is already hashed on disk by
///   [`produced_artifact_hash`], which [`upstream_unchanged`] compares first. It adds no
///   entry here, preserving 0.3.0 state compatibility on upgrade while still re-running
///   whenever matching bytes change.
/// - otherwise, a FILE, DIRECTORY or PATTERN with one exact producer (including a folder
///   spelled with or without a trailing slash, plus any number of partial producers), read
///   but not also written by this step, enters by its content, hashed as
///   [`produced_artifact_hash`] hashes a name. Its spelling and kind are the exact
///   producer's, and `runs` keeps the latest run across all linked producers.
/// - anything else (a table or remote object, which has no bytes arc reads; a name
///   more than one step produces exactly; a file this step also rewrites in place) enters
///   by the identity of each producer's last execution
///   ([`StepState::last_run_at`](crate::state::StepState::last_run_at)), so it matches
///   only while none of them has run since this step last read it. So does a name a
///   `command:` step declares with no file behind it: such a step may declare a table it
///   loads by its bare name, which arc takes for a file.
///
/// Every step upstream of this one, directly or through others, that captures its
/// standard output (`output:`) also enters by its last execution, since what it
/// captured reaches every later step outside any asset. The exception is a step whose
/// captured value this one names, which [`capture_staleness`] compares by the value.
///
/// It holds these twice, as [`UpstreamInputs`]. `before` leaves out the steps that run
/// after this one. Such a step may write a table this one reads, after it reads it, so this
/// step always looks out of date once it has run, though no run was interrupted: every run's
/// comparison in [`compute_staleness`] uses `before` ([`missed_upstream`]). `all` counts them,
/// since what they wrote to a table kept from run to run is new to this step in the next:
/// [`upstream_unchanged`], asked when a step upstream is stale, uses it. It is the hash arc
/// 0.3.0 wrote.
///
/// `None` when a hashed asset cannot be read or has an ambiguous spelling: an absence
/// is never evidence of sameness, so nothing unreadable can certify a skip.
pub(super) fn upstream_inputs(
    step: &crate::manifest::Step,
    steps: &[&crate::manifest::Step],
    dir: &Path,
    state: &dyn StateBackend,
    asset_graph: &AssetGraph,
    all_produced: &std::collections::HashSet<String>,
) -> Result<Option<UpstreamInputs>> {
    upstream_inputs_inner(step, steps, dir, state, asset_graph, all_produced, false)
}

/// Core of [`upstream_inputs`]. When `legacy` is true, only exact raw-name matches count as
/// `exact_producers` so a differently-spelled produced directory (such as `build/raw/` read as
/// `build/raw`, which arc 0.3.0 recorded under `ran\x1f<producer>`) still matches an unmarked
/// 0.3.0 `input_hash` row without dropping newer soundness edges (`partial_producers`,
/// `creates_matching`, `through_replaces`) that 0.3.0 never recorded.
fn upstream_inputs_inner(
    step: &crate::manifest::Step,
    steps: &[&crate::manifest::Step],
    dir: &Path,
    state: &dyn StateBackend,
    asset_graph: &AssetGraph,
    all_produced: &std::collections::HashSet<String>,
    legacy: bool,
) -> Result<Option<UpstreamInputs>> {
    let Some(assets) = asset_graph.steps.get(&step.name) else {
        return Ok(None);
    };
    let last_run = |producer: &str| -> Result<String> {
        Ok(state
            .get_step_state(producer)?
            .map_or_else(|| NEVER_RAN.to_string(), |s| s.last_run_at))
    };
    let home = process_home_dir();
    let mut entries: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    let mut runs: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    let step_pos = steps.iter().position(|s| s.name == step.name);
    for read in &assets.reads {
        let read_kind = declared_kind_of(assets, read);
        let producers: Vec<(&String, &StepAssets)> = asset_graph
            .steps
            .iter()
            .filter(|(name, sa)| {
                if *name == &step.name {
                    return false;
                }
                let earlier =
                    step_pos.is_some_and(|pos| steps[..pos].iter().any(|s| &s.name == *name));
                if sa.produces.contains(read) {
                    // A later step that only mutates an existing local database file does
                    // not feed an earlier reader (the earlier reader reads the pre-write
                    // file and hashes it as an external input in `produced_artifact_hash`).
                    return earlier || !asset_graph.mutates_existing_file(sa, read);
                }
                earlier && sa.feeds_read(read, read_kind)
            })
            .collect();
        let self_produces = assets.produces_matching(read, read_kind).is_some();
        let mut dir_producers: Vec<&String> = Vec::new();
        let mut exact_producers: Vec<(&String, &StepAssets, &String)> = Vec::new();
        let mut partial_producers: Vec<&String> = Vec::new();
        for (name, sa) in &producers {
            let exact = if legacy {
                sa.produces.get(read)
            } else {
                sa.produces_matching(read, read_kind)
            };
            if let Some(prod_asset) = exact {
                exact_producers.push((*name, *sa, prod_asset));
            } else if sa.produces_containing_directory(read, read_kind) {
                dir_producers.push(*name);
            } else {
                partial_producers.push(*name);
            }
        }
        let latest_run_of = |names: &[&String]| -> Result<String> {
            let mut latest = NEVER_RAN.to_string();
            for name in names {
                let ran = last_run(name)?;
                if ran != NEVER_RAN && (latest == NEVER_RAN || ran > latest) {
                    latest = ran;
                }
            }
            Ok(latest)
        };
        if !dir_producers.is_empty() {
            for name in &dir_producers {
                entries.insert(format!("ran\u{1f}{name}"), last_run(name)?);
            }
            for (name, _, _) in &exact_producers {
                entries.insert(format!("ran\u{1f}{name}"), last_run(name)?);
            }
            if !partial_producers.is_empty() && !self_produces && is_hashable_kind(assets, read) {
                let raw = match assets.declared_case.get(read) {
                    Some(raws) if raws.len() == 1 => raws.iter().next().unwrap(),
                    Some(raws) if raws.len() > 1 => return Ok(None),
                    _ => read,
                };
                let digest = hash_asset_for_step(
                    step,
                    read,
                    dir,
                    raw,
                    read_kind,
                    home.as_deref(),
                    step_expands_tilde(step),
                );
                match digest {
                    Some(digest) => {
                        let key = format!("read\u{1f}{read}");
                        runs.insert(key.clone(), latest_run_of(&partial_producers)?);
                        entries.insert(key, digest);
                    }
                    None if partial_producers.iter().all(|name| {
                        steps
                            .iter()
                            .any(|s| &s.name == *name && s.command.is_some())
                    }) =>
                    {
                        for name in &partial_producers {
                            entries.insert(format!("ran\u{1f}{name}"), last_run(name)?);
                        }
                    }
                    None => return Ok(None),
                }
            } else {
                for name in &partial_producers {
                    entries.insert(format!("ran\u{1f}{name}"), last_run(name)?);
                }
            }
        } else if !producers.is_empty()
            && !self_produces
            && exact_producers.len() <= 1
            && exact_producers
                .iter()
                .all(|(_, sa, p)| declared_kind_of(sa, p) == read_kind)
            && is_hashable_kind(assets, read)
            && !is_produced_before_step(asset_graph, all_produced, &step.name, read.as_str())
            && !asset_graph.is_under_earlier_produced_directory(&step.name, read, read_kind)
        {
            // Already hashed on disk by `produced_artifact_hash`, which `upstream_unchanged`
            // compares before `upstream_inputs`. Leaving it out keeps 0.3.0 state rows
            // matching on upgrade (both for partial-only reads and for single-producer
            // reads of the same kind under a different path spelling) while still
            // re-running whenever bytes change.
        } else if !self_produces
            && exact_producers.len() == 1
            && !(read_kind == AssetKind::Table
                && declared_kind_of(exact_producers[0].1, exact_producers[0].2)
                    == AssetKind::Pattern)
            && is_hashable_kind(exact_producers[0].1, exact_producers[0].2)
        {
            let (producer_name, producer, prod_asset) = exact_producers[0];
            let raw = match producer.declared_case.get(prod_asset) {
                Some(raws) if raws.len() == 1 => raws.iter().next().unwrap(),
                Some(raws) if raws.len() > 1 => return Ok(None),
                _ => prod_asset,
            };
            let producer_step = steps.iter().copied().find(|s| &s.name == producer_name);
            let producer_expands_tilde = producer_step.is_some_and(step_expands_tilde);
            let digest = hash_asset_for_step(
                step,
                read,
                dir,
                raw,
                declared_kind_of(producer, prod_asset),
                home.as_deref(),
                producer_expands_tilde,
            );
            match digest {
                Some(digest) => {
                    let key = format!("read\u{1f}{read}");
                    let all_names: Vec<&String> = producers.iter().map(|(n, _)| *n).collect();
                    runs.insert(key.clone(), latest_run_of(&all_names)?);
                    entries.insert(key, digest);
                }
                None if producer_step.is_some_and(|s| s.command.is_some()) => {
                    for (name, _) in &producers {
                        entries.insert(format!("ran\u{1f}{name}"), last_run(name)?);
                    }
                }
                None => return Ok(None),
            }
        } else {
            for (name, _) in &producers {
                entries.insert(format!("ran\u{1f}{name}"), last_run(name)?);
            }
        }
    }
    // Steps that change, destroy, or track rebuilds of an asset created/rebuilt by an
    // earlier step (such as ALTER TABLE, TRUNCATE, DROP, CREATE INDEX or a target-linked
    // drop_index) depend on that earlier creator's execution so rebuilding the table
    // re-runs them, while an earlier in-place mutator (such as UPDATE) does not force
    // later non-idempotent mutators or index steps to repeat. A step that exports the
    // whole local database (`EXPORT DATABASE 'dir'`) depends on every earlier step that
    // creates, changes, or destroys a local database table so it refreshes when any of
    // them runs and skips when all of them are fresh.
    if let Some(step_pos) = step_pos {
        for mutated in assets
            .changes
            .iter()
            .chain(&assets.destroys)
            .chain(&assets.tracks_creates)
        {
            let kind = declared_kind_of(assets, mutated);
            for earlier in &steps[..step_pos] {
                if asset_graph
                    .steps
                    .get(&earlier.name)
                    .is_some_and(|sa| sa.creates_matching(mutated, kind))
                {
                    entries.insert(
                        format!("ran\u{1f}{}", earlier.name),
                        last_run(&earlier.name)?,
                    );
                }
            }
        }
        for table in assets
            .through_changes
            .iter()
            .chain(&assets.through_destroys)
        {
            for earlier in &steps[..step_pos] {
                if asset_graph
                    .steps
                    .get(&earlier.name)
                    .is_some_and(|sa| sa.through_replaces.contains(table))
                {
                    entries.insert(
                        format!("ran\u{1f}{}", earlier.name),
                        last_run(&earlier.name)?,
                    );
                }
            }
        }
        if assets.reads_whole_database {
            for earlier in &steps[..step_pos] {
                if asset_graph
                    .steps
                    .get(&earlier.name)
                    .is_some_and(StepAssets::mutates_local_database)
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
    let order_index: HashMap<&str, usize> = asset_graph
        .step_order
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i))
        .collect();
    let mut upstream: std::collections::BTreeSet<&String> = std::collections::BTreeSet::new();
    let mut frontier: Vec<&String> = vec![&step.name];
    while let Some(current) = frontier.pop() {
        let Some(reads) = asset_graph.steps.get(current).map(|sa| &sa.reads) else {
            continue;
        };
        let current_pos = order_index.get(current.as_str());
        for (name, sa) in &asset_graph.steps {
            let earlier = current_pos
                .zip(order_index.get(name.as_str()))
                .is_none_or(|(&cur, &pos)| pos < cur);
            if name != &step.name
                && earlier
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
        if named
            .values()
            .any(|capturers| capturers.iter().any(|by| &by.name == name))
        {
            continue;
        }
        if steps.iter().any(|s| &s.name == name && s.output.is_some()) {
            entries.insert(format!("ran\u{1f}{name}"), last_run(name)?);
        }
    }
    let later: std::collections::BTreeSet<String> = steps
        .iter()
        .skip_while(|s| s.name != step.name)
        .skip(1)
        .map(|s| format!("ran\u{1f}{}", s.name))
        .collect();
    let all: String = entries
        .iter()
        .map(|(key, value)| format!("{key}\u{1f}{value}\n"))
        .collect();
    entries.retain(|key, _| !later.contains(key));
    for (key, value) in &entries {
        // What the rest hold is when their step last ran.
        runs.entry(key.clone()).or_insert_with(|| value.clone());
    }
    Ok(Some(UpstreamInputs {
        before: entries,
        all: state::content_hash(all.as_bytes()),
        runs,
    }))
}

/// Whether a step that is stale only because a step upstream of it is can stay skipped:
/// what it reads from upstream is as it was when the step last succeeded, and its own
/// outputs and external reads still hash as they did then.
///
/// The steps upstream that re-run are often ones that re-run on every run (a fetch of a
/// remote catalogue, a command with no preconditions) and rewrite their output with the
/// same bytes. A step is held to what it reads, not to whether its upstream ran:
///
/// - [`UpstreamInputs::all`] in its recorded
///   [`StepState::input_hash`](crate::state::StepState::input_hash) must equal the one
///   [`upstream_inputs`] gives now. An empty row (a step that last ran before this was
///   recorded) never matches. arc 0.3.0 wrote that hash alone, with no
///   [`INPUT_HASH_FORMAT`]. Comparing against what this step
///   read, rather than against the upstream step's previous output, keeps a run that
///   stopped between the two from leaving it skipped on data it never read.
/// - its [`produced_artifact_hash`] must still equal the one recorded, checked again
///   here because the steps that ran before it in this run could have written to its
///   outputs or to a file it reads that no step declares.
/// - each captured value it names must be the one it last read (see
///   [`capture_staleness`]).
pub(super) fn upstream_unchanged(
    step: &crate::manifest::Step,
    steps: &[&crate::manifest::Step],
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
    match UpstreamInputs::recorded(&prior.input_hash) {
        Some(recorded) => Ok(
            upstream_inputs(step, steps, dir, state, asset_graph, all_produced)?
                .is_some_and(|now| now.all == recorded.all),
        ),
        None => {
            Ok(
                upstream_inputs_inner(step, steps, dir, state, asset_graph, all_produced, true)?
                    .is_some_and(|legacy| legacy.all == prior.input_hash),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::mock::MockStateBackend;
    use crate::state::{RanWith, StepStatus};

    #[test]
    fn upstream_inputs_hashes_differently_spelled_file_and_tracks_mutated_creators() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::create_dir_all(p.join("models")).unwrap();
        std::fs::create_dir_all(p.join("build/raw")).unwrap();
        std::fs::create_dir_all(p.join("build/mixed")).unwrap();
        std::fs::create_dir_all(p.join("build/dir")).unwrap();
        std::fs::write(p.join("build/out.csv"), "id\n1\n").unwrap();
        std::fs::write(p.join("build/raw/a.csv"), "id\n1\n").unwrap();
        std::fs::write(p.join("build/raw/b.csv"), "id\n2\n").unwrap();
        std::fs::write(p.join("build/mixed/a.csv"), "id\n1\n").unwrap();
        std::fs::write(p.join("build/mixed/extra.csv"), "id\n2\n").unwrap();
        std::fs::write(p.join("build/dir/a.csv"), "id\n1\n").unwrap();
        std::fs::write(p.join("build/dir/extra.csv"), "id\n2\n").unwrap();
        std::fs::write(
            p.join("models/read_out.sql"),
            "INSERT INTO t SELECT * FROM read_csv('build/out.csv');\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/read_glob.sql"),
            "INSERT INTO g SELECT * FROM read_csv('build/raw/*.csv');\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/read_mixed.sql"),
            "INSERT INTO m SELECT * FROM read_csv('build/mixed/*.csv');\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/read_in_dir.sql"),
            "INSERT INTO d SELECT * FROM read_csv('build/dir/a.csv');\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/read_dir_glob.sql"),
            "INSERT INTO dg SELECT * FROM read_csv('build/dir/*.csv');\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/init_if_absent.sql"),
            "CREATE TABLE IF NOT EXISTS side.t (id INT);\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/make_t.sql"),
            "CREATE OR REPLACE TABLE side.t AS SELECT 1 AS id;\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/bump_t.sql"),
            "INSERT INTO side.t VALUES (2);\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/insert_t.sql"),
            "INSERT INTO side.t VALUES (3);\n",
        )
        .unwrap();

        let manifest = Manifest::from_yaml_str(
            "name: up_inputs\nengine: duckdb\nconnections:\n  side:\n    type: duckdb\n    path: ./build/side.db\nsteps:\n  - name: emit\n    command: true\n    produces: [./build/out.csv]\n  - name: read_out\n    sql: models/read_out.sql\n  - name: emit_part_a\n    command: true\n    produces: [build/raw/a.csv]\n  - name: emit_part_b\n    command: true\n    produces: [build/raw/b.csv]\n  - name: read_glob\n    sql: models/read_glob.sql\n  - name: emit_mixed_glob\n    command: true\n    produces: [build/mixed/*.csv]\n  - name: emit_mixed_extra\n    command: true\n    produces: [build/mixed/extra.csv]\n  - name: read_mixed\n    sql: models/read_mixed.sql\n  - name: emit_dir\n    command: true\n    produces: [build/dir/]\n  - name: emit_dir_extra\n    command: true\n    produces: [build/dir/extra.csv]\n  - name: read_in_dir\n    sql: models/read_in_dir.sql\n  - name: read_dir_bare\n    command: true\n    depends_on: [build/dir]\n  - name: read_dir_glob\n    sql: models/read_dir_glob.sql\n  - name: make_side\n    command: true\n    produces: [build/side.db]\n  - name: init_if_absent\n    sql: models/init_if_absent.sql\n  - name: make_t\n    sql: models/make_t.sql\n  - name: bump_t\n    sql: models/bump_t.sql\n  - name: insert_t\n    sql: models/insert_t.sql\n",
        )
        .unwrap();
        let graph = AssetGraph::build(&manifest, p);
        let leaves = manifest.leaves();
        let all_produced: std::collections::HashSet<String> = graph
            .steps
            .values()
            .flat_map(|sa| sa.produces.iter().cloned())
            .collect();
        let state = MockStateBackend::new();
        for name in [
            "emit",
            "emit_part_a",
            "emit_part_b",
            "emit_mixed_glob",
            "emit_mixed_extra",
            "emit_dir",
            "emit_dir_extra",
            "make_side",
            "init_if_absent",
            "make_t",
            "bump_t",
        ] {
            state
                .record_step(name, RanWith::default(), StepStatus::Success)
                .unwrap();
        }

        // Single producer `./build/out.csv` matched by reader `build/out.csv`: raw
        // `build/out.csv` is absent from `all_produced`, so `produced_artifact_hash`
        // already covers its bytes and `upstream_inputs` adds no entry (preserving 0.3.0
        // `input_hash` compatibility on upgrade).
        let read_step = leaves.iter().find(|s| s.name == "read_out").unwrap();
        let diff_spelling = upstream_inputs(read_step, &leaves, p, &state, &graph, &all_produced)
            .unwrap()
            .unwrap();
        assert!(
            diff_spelling.before.is_empty(),
            "{:?}",
            diff_spelling.before
        );
        assert_eq!(diff_spelling.all, state::content_hash(b""));

        // Glob reader fed only by partial file producers is covered by
        // `produced_artifact_hash` and adds no `upstream_inputs` entry (preserving 0.3.0
        // `input_hash` compatibility on upgrade).
        let glob_step = leaves.iter().find(|s| s.name == "read_glob").unwrap();
        let glob_inputs = upstream_inputs(glob_step, &leaves, p, &state, &graph, &all_produced)
            .unwrap()
            .unwrap();
        assert!(glob_inputs.before.is_empty(), "{:?}", glob_inputs.before);
        assert_eq!(glob_inputs.all, state::content_hash(b""));

        // Glob reader fed by one exact glob producer plus one partial file producer hashes
        // the glob by content under `read\x1fbuild/mixed/*.csv` and records the latest run.
        let mixed_step = leaves.iter().find(|s| s.name == "read_mixed").unwrap();
        let mixed_first = upstream_inputs(mixed_step, &leaves, p, &state, &graph, &all_produced)
            .unwrap()
            .unwrap();
        assert!(
            mixed_first
                .before
                .contains_key("read\u{1f}build/mixed/*.csv"),
            "{:?}",
            mixed_first.before
        );
        assert!(!mixed_first.before.contains_key("ran\u{1f}emit_mixed_glob"));
        assert!(!mixed_first.before.contains_key("ran\u{1f}emit_mixed_extra"));
        assert_ne!(
            mixed_first
                .runs
                .get("read\u{1f}build/mixed/*.csv")
                .map(String::as_str),
            Some(NEVER_RAN)
        );
        std::fs::write(p.join("build/mixed/extra.csv"), "id\n3\n").unwrap();
        let mixed_second = upstream_inputs(mixed_step, &leaves, p, &state, &graph, &all_produced)
            .unwrap()
            .unwrap();
        assert_ne!(mixed_first.all, mixed_second.all);

        // File read strictly inside a produced directory compares by producer `last_run_at`,
        // while a folder read matching the produced directory (`build/dir` vs `build/dir/`)
        // hashes the folder contents using the producer's kind (`Directory`).
        let dir_step = leaves.iter().find(|s| s.name == "read_in_dir").unwrap();
        let dir_inputs = upstream_inputs(dir_step, &leaves, p, &state, &graph, &all_produced)
            .unwrap()
            .unwrap();
        assert!(
            dir_inputs.before.contains_key("ran\u{1f}emit_dir"),
            "{:?}",
            dir_inputs.before
        );
        let bare_dir_step = leaves.iter().find(|s| s.name == "read_dir_bare").unwrap();
        let bare_dir_inputs =
            upstream_inputs(bare_dir_step, &leaves, p, &state, &graph, &all_produced)
                .unwrap()
                .unwrap();
        assert!(
            bare_dir_inputs.before.contains_key("read\u{1f}build/dir"),
            "{:?}",
            bare_dir_inputs.before
        );
        assert!(!bare_dir_inputs.before.contains_key("ran\u{1f}emit_dir"));

        // Glob read fed by a containing directory producer (`emit_dir`) plus a partial file
        // producer (`emit_dir_extra`) tracks `emit_dir` by `ran` and hashes the glob bytes
        // for `emit_dir_extra` (not `ran\x1femit_dir_extra`).
        let dir_glob_step = leaves.iter().find(|s| s.name == "read_dir_glob").unwrap();
        let dir_glob_first =
            upstream_inputs(dir_glob_step, &leaves, p, &state, &graph, &all_produced)
                .unwrap()
                .unwrap();
        assert!(
            dir_glob_first.before.contains_key("ran\u{1f}emit_dir"),
            "{:?}",
            dir_glob_first.before
        );
        assert!(
            dir_glob_first
                .before
                .contains_key("read\u{1f}build/dir/*.csv"),
            "{:?}",
            dir_glob_first.before
        );
        assert!(
            !dir_glob_first
                .before
                .contains_key("ran\u{1f}emit_dir_extra")
        );
        std::fs::write(p.join("build/dir/extra.csv"), "id\n3\n").unwrap();
        let dir_glob_second =
            upstream_inputs(dir_glob_step, &leaves, p, &state, &graph, &all_produced)
                .unwrap()
                .unwrap();
        assert_ne!(dir_glob_first.all, dir_glob_second.all);

        // `insert_t` tracks `make_side` (via `creates_matching` across `./build/side.db` vs
        // `build/side.db`) and `make_t` (via `through_replaces`), but neither
        // `init_if_absent` (`CREATE TABLE IF NOT EXISTS`) nor earlier mutator `bump_t`.
        let insert_step = leaves.iter().find(|s| s.name == "insert_t").unwrap();
        let mut_inputs = upstream_inputs(insert_step, &leaves, p, &state, &graph, &all_produced)
            .unwrap()
            .unwrap();
        assert!(
            mut_inputs.before.contains_key("ran\u{1f}make_side"),
            "{:?}",
            mut_inputs.before
        );
        assert!(
            mut_inputs.before.contains_key("ran\u{1f}make_t"),
            "{:?}",
            mut_inputs.before
        );
        assert!(
            !mut_inputs.before.contains_key("ran\u{1f}init_if_absent"),
            "{:?}",
            mut_inputs.before
        );
        assert!(
            !mut_inputs.before.contains_key("ran\u{1f}bump_t"),
            "{:?}",
            mut_inputs.before
        );

        // Legacy 0.3.0 hash keeps `ran\x1femit_dir` for differently-spelled folder reads
        // (`build/dir` vs `build/dir/`) while preserving newly-tracked soundness edges
        // (`dir_glob_step`'s partial file producer and `insert_step`'s `creates_matching`
        // and `through_replaces`).
        let emit_dir_ran = state
            .get_step_state("emit_dir")
            .unwrap()
            .unwrap()
            .last_run_at;
        let expected_dir_only =
            state::content_hash(format!("ran\u{1f}emit_dir\u{1f}{emit_dir_ran}\n").as_bytes());
        assert_eq!(
            upstream_inputs_inner(
                bare_dir_step,
                &leaves,
                p,
                &state,
                &graph,
                &all_produced,
                true
            )
            .unwrap()
            .unwrap()
            .all,
            expected_dir_only
        );
        assert_ne!(
            upstream_inputs_inner(
                dir_glob_step,
                &leaves,
                p,
                &state,
                &graph,
                &all_produced,
                true
            )
            .unwrap()
            .unwrap()
            .all,
            expected_dir_only
        );
        assert_eq!(
            upstream_inputs_inner(insert_step, &leaves, p, &state, &graph, &all_produced, true)
                .unwrap()
                .unwrap()
                .all,
            mut_inputs.all
        );

        // `upstream_unchanged` matches an unmarked 0.3.0 `input_hash` row on `bare_dir_step`
        // (using the legacy hash) and rejects a mismatched legacy hash.
        let bare_art = produced_artifact_hash(
            bare_dir_step,
            p,
            &graph,
            &all_produced,
            Unreadable::for_step(bare_dir_step),
        )
        .unwrap();
        state
            .record_step(
                "read_dir_bare",
                RanWith {
                    artifact_hash: &bare_art,
                    input_hash: &expected_dir_only,
                    ..RanWith::default()
                },
                StepStatus::Success,
            )
            .unwrap();
        assert!(
            upstream_unchanged(bare_dir_step, &leaves, p, &state, &graph, &all_produced).unwrap()
        );
        state
            .record_step(
                "read_dir_bare",
                RanWith {
                    artifact_hash: &bare_art,
                    input_hash: "not-matching",
                    ..RanWith::default()
                },
                StepStatus::Success,
            )
            .unwrap();
        assert!(
            !upstream_unchanged(bare_dir_step, &leaves, p, &state, &graph, &all_produced).unwrap()
        );
    }

    #[test]
    fn rebaselined_input_hash_refreshes_only_mutated_file_and_preserves_mismatched_all() {
        use std::collections::{BTreeMap, BTreeSet};

        let manifest = Manifest::from_yaml_str(
            "name: t\nsteps:\n  - name: after\n    command: true\n  - name: send2\n    command: true\n",
        )
        .unwrap();
        let leaves = manifest.leaves();
        let reader = leaves[0];
        let writer = leaves[1];
        let mut graph = AssetGraph {
            steps: BTreeMap::new(),
            step_order: vec!["after".to_string(), "send2".to_string()],
            in_place_db_files: BTreeSet::from(["data/app.duckdb".to_string()]),
            warnings: Vec::new(),
            unreadable: Vec::new(),
            passthrough_refusals: Vec::new(),
        };
        let mut ra = StepAssets::default();
        ra.reads.insert("data/app.duckdb".to_string());
        ra.reads.insert("t".to_string());
        ra.declared_kind
            .insert("data/app.duckdb".to_string(), AssetKind::File);
        ra.declared_kind.insert("t".to_string(), AssetKind::Table);
        let mut wa = StepAssets::default();
        wa.changes.insert("data/app.duckdb".to_string());
        wa.produces.insert("data/app.duckdb".to_string());
        wa.declared_kind
            .insert("data/app.duckdb".to_string(), AssetKind::File);
        graph.steps.insert("after".to_string(), ra);
        graph.steps.insert("send2".to_string(), wa);

        let snap = InputHashRebaseline {
            tracked_keys: BTreeSet::from(["read\u{1f}data/app.duckdb".to_string()]),
            recorded_before: BTreeMap::from([
                ("read\u{1f}data/app.duckdb".to_string(), "h1".to_string()),
                ("ran\u{1f}make_t".to_string(), "t1".to_string()),
            ]),
            recorded_all: "all_recorded".to_string(),
            all_matched_before_write: true,
        };
        let post = UpstreamInputs {
            before: BTreeMap::from([
                ("read\u{1f}data/app.duckdb".to_string(), "h2".to_string()),
                ("ran\u{1f}make_t".to_string(), "t1".to_string()),
            ]),
            all: "all_post".to_string(),
            runs: BTreeMap::new(),
        };

        // Clean case: `all` matched before the write and `writer` did not touch `t`.
        let row = rebaselined_input_hash(writer, reader, &snap, post, &graph).unwrap();
        let parsed = UpstreamInputs::recorded(&row).unwrap();
        assert_eq!(parsed.before["read\u{1f}data/app.duckdb"], "h2");
        assert_eq!(parsed.all, "all_post");

        // When `all` already differed before the write, keep `recorded_all` so
        // `upstream_unchanged` still detects the earlier later-step write.
        let snap_mismatch = InputHashRebaseline {
            all_matched_before_write: false,
            tracked_keys: snap.tracked_keys.clone(),
            recorded_before: snap.recorded_before.clone(),
            recorded_all: snap.recorded_all.clone(),
        };
        let post2 = UpstreamInputs {
            before: BTreeMap::from([
                ("read\u{1f}data/app.duckdb".to_string(), "h2".to_string()),
                ("ran\u{1f}make_t".to_string(), "t1".to_string()),
            ]),
            all: "all_post".to_string(),
            runs: BTreeMap::new(),
        };
        let row2 = rebaselined_input_hash(writer, reader, &snap_mismatch, post2, &graph).unwrap();
        let parsed2 = UpstreamInputs::recorded(&row2).unwrap();
        assert_eq!(parsed2.before["read\u{1f}data/app.duckdb"], "h2");
        assert_eq!(parsed2.all, "all_recorded");

        // When an unrelated entry in `before` changed (or a removed step dropped out of
        // `post.before`), refresh only the mutated-file key in `recorded_before` without
        // absorbing the unrelated change, and preserve `recorded_all`.
        let post_unrelated = UpstreamInputs {
            before: BTreeMap::from([
                ("read\u{1f}data/app.duckdb".to_string(), "h2".to_string()),
                ("ran\u{1f}make_t".to_string(), "t2".to_string()),
            ]),
            all: "all_post".to_string(),
            runs: BTreeMap::new(),
        };
        let row_unrelated =
            rebaselined_input_hash(writer, reader, &snap, post_unrelated, &graph).unwrap();
        let parsed_unrelated = UpstreamInputs::recorded(&row_unrelated).unwrap();
        assert_eq!(parsed_unrelated.before["read\u{1f}data/app.duckdb"], "h2");
        assert_eq!(parsed_unrelated.before["ran\u{1f}make_t"], "t1");
        assert_eq!(parsed_unrelated.all, "all_recorded");

        // When `writer` also writes another table `reader` reads (`t`), keep `recorded_all`.
        graph
            .steps
            .get_mut("send2")
            .unwrap()
            .produces
            .insert("t".to_string());
        graph
            .steps
            .get_mut("send2")
            .unwrap()
            .declared_kind
            .insert("t".to_string(), AssetKind::Table);
        let post3 = UpstreamInputs {
            before: BTreeMap::from([
                ("read\u{1f}data/app.duckdb".to_string(), "h2".to_string()),
                ("ran\u{1f}make_t".to_string(), "t1".to_string()),
            ]),
            all: "all_post".to_string(),
            runs: BTreeMap::new(),
        };
        let row3 = rebaselined_input_hash(writer, reader, &snap, post3, &graph).unwrap();
        let parsed3 = UpstreamInputs::recorded(&row3).unwrap();
        assert_eq!(parsed3.before["read\u{1f}data/app.duckdb"], "h2");
        assert_eq!(parsed3.all, "all_recorded");

        // When the tracked file key is absent from `post_inputs.before`, fail closed.
        let post_missing = UpstreamInputs {
            before: BTreeMap::from([("ran\u{1f}make_t".to_string(), "t1".to_string())]),
            all: "all_post".to_string(),
            runs: BTreeMap::new(),
        };
        assert!(rebaselined_input_hash(writer, reader, &snap, post_missing, &graph).is_none());
    }

    #[test]
    fn rebaselined_artifact_hash_rejects_changes_to_non_mutated_files() {
        use std::collections::{BTreeSet, HashSet};

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("data")).unwrap();
        std::fs::write(dir.path().join("data/app.duckdb"), b"db-v1").unwrap();
        std::fs::write(dir.path().join("data/extra.csv"), b"x\n1\n").unwrap();
        std::fs::write(
            dir.path().join("read.sql"),
            "CREATE TABLE seen AS SELECT 1;\n",
        )
        .unwrap();
        let manifest: Manifest = serde_yaml::from_str(
            "\
name: test
engine: duckdb
connections:
  app_db:
    type: duckdb
    path: data/app.duckdb
    read_only: false
steps:
  - name: reader
    sql: read.sql
    depends_on: [data/app.duckdb, data/extra.csv]
",
        )
        .unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        let all_produced: HashSet<String> = HashSet::new();
        let leaves = manifest.leaves();
        let reader = leaves[0];
        let pre_entries = produced_artifact_entries(
            reader,
            dir.path(),
            &graph,
            &all_produced,
            Unreadable::for_step(reader),
        )
        .unwrap();
        let cand = RebaselineCandidate {
            step: reader,
            mutated_files_norm: BTreeSet::from(["data/app.duckdb".to_string()]),
            pre_artifact_entries: pre_entries.clone(),
            input_hash: None,
        };

        // Changing only the eligible mutated DB file advances `artifact_hash`.
        std::fs::write(dir.path().join("data/app.duckdb"), b"db-v2").unwrap();
        let expected_after_db = produced_artifact_hash(
            reader,
            dir.path(),
            &graph,
            &all_produced,
            Unreadable::for_step(reader),
        )
        .unwrap();
        assert_eq!(
            rebaselined_artifact_hash(&cand, dir.path(), &graph, &all_produced),
            Some(expected_after_db)
        );

        // Changing an unrelated file in `reader`'s artifact hash fails closed (`None`).
        std::fs::write(dir.path().join("data/extra.csv"), b"x\n1\n2\n").unwrap();
        assert!(rebaselined_artifact_hash(&cand, dir.path(), &graph, &all_produced).is_none());

        // Removing a pre-write entry (different entry count) also fails closed.
        let mut extra_pre = pre_entries;
        extra_pre.insert("data/ghost.csv".to_string(), "h".to_string());
        let cand_extra = RebaselineCandidate {
            step: reader,
            mutated_files_norm: BTreeSet::from(["data/app.duckdb".to_string()]),
            pre_artifact_entries: extra_pre,
            input_hash: None,
        };
        std::fs::write(dir.path().join("data/extra.csv"), b"x\n1\n").unwrap();
        assert!(
            rebaselined_artifact_hash(&cand_extra, dir.path(), &graph, &all_produced).is_none()
        );
    }

    #[test]
    fn earlier_steps_to_rebaseline_skips_indirect_needs_when_writer_changes_no_db_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("models")).unwrap();
        std::fs::write(
            dir.path().join("models/read_one.sql"),
            "CREATE OR REPLACE TABLE t1 AS SELECT 1 AS id;\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("models/read_two.sql"),
            "CREATE OR REPLACE TABLE t2 AS SELECT id FROM t1;\n",
        )
        .unwrap();
        let yaml = "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
            steps:\n  - name: read_one\n    sql: models/read_one.sql\n  \
            - name: read_two\n    sql: models/read_two.sql\n";
        let manifest = Manifest::from_yaml_str(yaml).unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        let all_produced: std::collections::HashSet<String> = graph
            .steps
            .values()
            .flat_map(|s| s.produces.iter().cloned())
            .collect();
        let state = crate::state::mock::MockStateBackend::new();
        let leaves = manifest.leaves();
        let calls = std::cell::Cell::new(0usize);
        let candidates = earlier_steps_to_rebaseline(
            leaves[1],
            &leaves,
            &manifest,
            dir.path(),
            &state,
            &graph,
            &all_produced,
            |_| {
                calls.set(calls.get() + 1);
                crate::connection::Needs::none()
            },
        )
        .unwrap();
        assert!(candidates.is_empty());
        assert_eq!(
            calls.get(),
            0,
            "non-mutating writer must short-circuit before probing earlier steps' indirect needs"
        );
    }
}
