//! Running a block of steps: its `only_if` condition, and skipping its steps when the
//! condition answers no or an upstream block was skipped.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use super::step_run::{Progress, StepRun};
use super::*;
use crate::asset_kind::AssetKind;
use crate::contract::{BlockInfo, ConditionInfo, StepOutcome};
use crate::state::{RanWith, SkipReason, StepStatus};

/// State-row marker recorded on a block when its condition answered yes and its last step
/// finished.
pub(super) const CONDITION_YES: &str = "condition:yes";

/// State-row marker recorded on a block when its condition answered no.
pub(super) const CONDITION_NO: &str = "condition:no";

/// State-row marker recorded on a block when it was skipped because an upstream
/// condition answered no, so a later run where it resumes runs all its inner steps.
pub(super) const CONDITION_UPSTREAM_SKIPPED: &str = "condition:upstream_skipped";

/// Whether `step` must be skipped with `upstream_skipped`:
/// - for some asset `step` reads, at least one earlier step makes it and every such
///   earlier step was skipped in this run with `condition_no` or `upstream_skipped`;
/// - for some asset `step` changes, destroys, or tracks (`tracks_creates`, such as
///   `CREATE INDEX`), at least one earlier step creates it and every such earlier creator
///   was skipped in this run with `condition_no` or `upstream_skipped`; or
/// - `step` names a captured `output:` value (`ARC_PARAM_<NAME>`) for which at least one
///   earlier step captures that name and every such earlier capturer was skipped in this
///   run with `condition_no` or `upstream_skipped`.
pub(super) fn is_upstream_skipped(
    step: &crate::manifest::Step,
    manifest: &Manifest,
    dir: &Path,
    asset_graph: &AssetGraph,
    step_outcomes: &HashMap<String, StepOutcome>,
) -> Result<bool> {
    let in_order = manifest.in_run_order();
    if let Some(named) = super::staleness::step_captures(step, &in_order, dir)
        && named.values().any(|capturers| {
            !capturers.is_empty()
                && capturers
                    .iter()
                    .all(|capturer| contract::is_condition_skipped(step_outcomes, &capturer.name))
        })
    {
        return Ok(true);
    }
    let Some(assets) = asset_graph.steps.get(&step.name) else {
        return Ok(false);
    };
    let Some(pos) = asset_graph
        .step_order
        .iter()
        .position(|name| name == &step.name)
    else {
        return Ok(false);
    };
    let earlier = &asset_graph.step_order[..pos];
    let placed_block_assets = check::placed_block_assets_from_env()?;
    let all_makers_skipped = |matches: &dyn Fn(&crate::asset::StepAssets) -> bool| -> bool {
        let makers: Vec<&String> = earlier
            .iter()
            .filter(|name| asset_graph.steps.get(*name).is_some_and(matches))
            .collect();
        let placed_blocks: Vec<&String> = if placed_block_assets.drive_skips {
            placed_block_assets
                .blocks
                .iter()
                .filter(|(block_name, placed_sa)| {
                    earlier.iter().any(|name| name == *block_name) && matches(placed_sa)
                })
                .map(|(block_name, _)| block_name)
                .collect()
        } else {
            Vec::new()
        };
        (!makers.is_empty() || !placed_blocks.is_empty())
            && makers
                .iter()
                .all(|p| contract::is_condition_skipped(step_outcomes, p))
            && placed_blocks
                .iter()
                .all(|b| contract::is_condition_skipped(step_outcomes, b))
    };
    for read in &assets.reads {
        if assets.produces.contains(read) {
            continue;
        }
        let read_kind = assets
            .declared_kind
            .get(read)
            .copied()
            .unwrap_or(AssetKind::Table);
        if matches!(read_kind, AssetKind::Pattern | AssetKind::Directory) {
            let mut has_skipped_whole = false;
            let mut covered_assets: Vec<(String, AssetKind)> = Vec::new();
            let mut has_unskipped_maker = false;
            for name in earlier {
                let Some(sa) = asset_graph.steps.get(name) else {
                    continue;
                };
                if sa.creates_or_contains(read, read_kind) {
                    if !contract::is_condition_skipped(step_outcomes, name) {
                        has_unskipped_maker = true;
                        break;
                    }
                    has_skipped_whole = true;
                    continue;
                }
                let partial = sa.creates_covered_by(read, read_kind);
                if !partial.is_empty() {
                    if !contract::is_condition_skipped(step_outcomes, name) {
                        has_unskipped_maker = true;
                        break;
                    }
                    covered_assets.extend(partial);
                }
            }
            if !has_unskipped_maker && placed_block_assets.drive_skips {
                for (block_name, placed_sa) in &placed_block_assets.blocks {
                    if !earlier.iter().any(|name| name == block_name) {
                        continue;
                    }
                    if placed_sa.creates_or_contains(read, read_kind) {
                        if !contract::is_condition_skipped(step_outcomes, block_name) {
                            has_unskipped_maker = true;
                            break;
                        }
                        has_skipped_whole = true;
                        continue;
                    }
                    let partial = placed_sa.creates_covered_by(read, read_kind);
                    if !partial.is_empty() {
                        if !contract::is_condition_skipped(step_outcomes, block_name) {
                            has_unskipped_maker = true;
                            break;
                        }
                        covered_assets.extend(partial);
                    }
                }
            }
            if !has_unskipped_maker
                && (has_skipped_whole
                    || (!covered_assets.is_empty()
                        && !has_other_matching_files_on_disk(
                            dir,
                            assets.as_written(read),
                            read_kind,
                            &covered_assets,
                        )))
            {
                return Ok(true);
            }
        } else if all_makers_skipped(&|sa| sa.creates_or_contains(read, read_kind)) {
            return Ok(true);
        }
    }
    for conn_tables in assets.through_reads.values() {
        for table in conn_tables {
            if assets.through_creates.contains(table) {
                continue;
            }
            if all_makers_skipped(&|sa| sa.through_creates.contains(table)) {
                return Ok(true);
            }
        }
    }
    for target in assets
        .changes
        .iter()
        .chain(&assets.destroys)
        .chain(&assets.tracks_creates)
    {
        let target_kind = assets
            .declared_kind
            .get(target)
            .copied()
            .unwrap_or(AssetKind::Table);
        if assets.creates_matching(target, target_kind) {
            continue;
        }
        if all_makers_skipped(&|sa| sa.creates_matching(target, target_kind)) {
            return Ok(true);
        }
    }
    for table in assets
        .through_changes
        .iter()
        .chain(&assets.through_destroys)
    {
        if assets.through_creates.contains(table) {
            continue;
        }
        if all_makers_skipped(&|sa| sa.through_creates.contains(table)) {
            return Ok(true);
        }
    }
    // A check, measure, or conditional block that reads `measures` or `measure_history`
    // and names a measure taken by earlier steps whose takers were all condition-skipped
    // must be skipped as `upstream_skipped` rather than silently reading an empty row.
    if assets.reads_measures {
        let sql_text = if let Some(cond) = step.only_if.as_deref() {
            Some(cond.to_lowercase())
        } else {
            step.sql_file()
                .and_then(|f| std::fs::read_to_string(dir.join(f)).ok())
                .map(|s| s.to_lowercase())
        };
        if let Some(sql_lower) = sql_text {
            let earlier_steps: Vec<&crate::manifest::Step> = in_order
                .iter()
                .copied()
                .take_while(|s| s.name != step.name)
                .collect();
            // 1. Named `measure:` steps (unique step names across the Protocol).
            for earlier_step in &earlier_steps {
                if earlier_step.is_measure()
                    && check::names_a_measure(earlier_step, asset_graph, &sql_lower)
                    && contract::is_condition_skipped(step_outcomes, &earlier_step.name)
                {
                    return Ok(true);
                }
            }
            // 2. Built-in table measures (`'table:<table>.'`): skip only when every
            // earlier producer of `<table>` was condition-skipped.
            let mut table_makers: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
            for earlier_step in &earlier_steps {
                if let Some(sa) = asset_graph.steps.get(&earlier_step.name) {
                    for table in &sa.produces {
                        if sql_lower.contains(&format!("'table:{table}.")) {
                            table_makers
                                .entry(table.as_str())
                                .or_default()
                                .push(earlier_step.name.as_str());
                        }
                    }
                }
            }
            if table_makers.values().any(|makers| {
                !makers.is_empty()
                    && makers
                        .iter()
                        .all(|m| contract::is_condition_skipped(step_outcomes, m))
            }) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Whether disk currently holds any regular file matching `(read_raw, read_kind)` under `dir`
/// that is NOT accounted for by `skipped_inner` (or their `.arcmeta` sidecars).
/// Returns `true` conservatively if a directory cannot be read.
fn has_other_matching_files_on_disk(
    dir: &Path,
    read_raw: &str,
    read_kind: AssetKind,
    skipped_inner: &[(String, AssetKind)],
) -> bool {
    match read_kind {
        AssetKind::Pattern => {
            let is_abs = read_raw.starts_with('/');
            let (root, pattern_rest) = if is_abs {
                (std::path::PathBuf::from("/"), read_raw)
            } else {
                (dir.to_path_buf(), read_raw)
            };
            let components: Vec<&str> = pattern_rest
                .split(['/', '\\'])
                .filter(|c| !c.is_empty() && *c != ".")
                .collect();
            if components.is_empty() {
                return true;
            }
            let mut matches = Vec::new();
            if super::expand_pattern(&root, &components, &mut matches).is_none() {
                return true;
            }
            matches.iter().any(|path| {
                let rel = if is_abs {
                    path.to_string_lossy()
                        .replace(std::path::MAIN_SEPARATOR, "/")
                } else {
                    path.strip_prefix(&root)
                        .unwrap_or(path)
                        .to_string_lossy()
                        .replace(std::path::MAIN_SEPARATOR, "/")
                };
                !contract::file_covered_by_skipped_inner(&rel, skipped_inner)
            })
        }
        AssetKind::Directory => {
            let rel_root = read_raw.trim_end_matches('/');
            let full = dir.join(rel_root);
            if !full.is_dir() {
                return false;
            }
            fn walk(
                dir_path: &Path,
                rel_prefix: &str,
                skipped_inner: &[(String, AssetKind)],
            ) -> std::result::Result<bool, ()> {
                let entries = std::fs::read_dir(dir_path).map_err(|_| ())?;
                for entry in entries {
                    let entry = entry.map_err(|_| ())?;
                    let name = entry.file_name();
                    let child_rel = format!("{rel_prefix}/{}", name.to_string_lossy());
                    let ft = entry.file_type().map_err(|_| ())?;
                    if ft.is_dir() {
                        if walk(&entry.path(), &child_rel, skipped_inner)? {
                            return Ok(true);
                        }
                    } else if ft.is_file()
                        && !contract::file_covered_by_skipped_inner(&child_rel, skipped_inner)
                    {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            walk(&full, rel_root, skipped_inner).unwrap_or(true)
        }
        _ => false,
    }
}

/// Skip one leaf step with `reason` (`ConditionNo` or `UpstreamSkipped`), leaving its state
/// row untouched and recording no check or measure section.
pub(super) fn skip_leaf(
    run: &mut StepRun,
    step: &crate::manifest::Step,
    reason: SkipReason,
    progress: &mut Progress,
) {
    let detail = run.stdout_style.dimmed(format!("({})", reason.as_str()));
    println!(
        "{}",
        terminal::format_verb_line(
            run.stdout_style,
            VerbTone::Skipped,
            "Skipped",
            &step.name,
            Some(&detail),
            None,
        )
    );
    progress.skipped += 1;
    run.stream.step(&step.name, "skipped");
    progress.step_outcomes.insert(
        step.name.clone(),
        StepOutcome {
            state: "skipped".to_string(),
            attempts: 0,
            skip_reason: Some(reason),
            error: None,
            start_sec: None,
            duration_sec: None,
            report: None,
            check: None,
            measure: None,
            packs: Vec::new(),
            child_run: None,
            block_info: None,
            notes: Vec::new(),
        },
    );
}

fn condition_block_info(sql_text: &str, answer: Option<bool>) -> Option<BlockInfo> {
    Some(BlockInfo {
        condition: Some(ConditionInfo {
            sql_text: sql_text.to_string(),
            answer,
        }),
        ..BlockInfo::default()
    })
}

/// Run a block: evaluate its `only_if` condition, and either skip its steps with
/// `condition_no` or run each inner step in order through [`StepRun::run`].
pub(super) fn run_block(
    run: &mut StepRun,
    block: &crate::manifest::Step,
    progress: &mut Progress,
) -> Result<()> {
    let sql_text = block
        .only_if
        .as_deref()
        .expect("refuse_unbuilt ensures only conditional blocks reach run_block");

    // If an asset the block's condition reads was skipped by an earlier condition, skip
    // the block and every step inside it without running the condition query.
    if is_upstream_skipped(
        block,
        run.manifest,
        run.dir,
        run.asset_graph,
        &progress.step_outcomes,
    )? {
        if let Err(err) = run.state.record_step(
            &block.name,
            RanWith {
                sql_hash: CONDITION_UPSTREAM_SKIPPED,
                ..RanWith::default()
            },
            StepStatus::Success,
        ) {
            let err = run.scrubber.scrub_error(err);
            println!(
                "{}",
                terminal::format_verb_line(
                    run.stdout_style,
                    VerbTone::Fail,
                    "Failed",
                    &block.name,
                    None,
                    None,
                )
            );
            run.stream.step(&block.name, "failed");
            progress.step_outcomes.insert(
                block.name.clone(),
                StepOutcome {
                    state: "failed".to_string(),
                    attempts: 0,
                    skip_reason: None,
                    error: Some(step_error_text(&err, run.scrubber)),
                    start_sec: None,
                    duration_sec: None,
                    report: None,
                    check: None,
                    measure: None,
                    packs: Vec::new(),
                    child_run: None,
                    block_info: condition_block_info(sql_text, None),
                    notes: Vec::new(),
                },
            );
            return Err(err);
        }
        let detail = run
            .stdout_style
            .dimmed(format!("({})", SkipReason::UpstreamSkipped.as_str()));
        println!(
            "{}",
            terminal::format_verb_line(
                run.stdout_style,
                VerbTone::Skipped,
                "Skipped",
                &block.name,
                Some(&detail),
                None,
            )
        );
        run.stream.step(&block.name, "skipped");
        progress.step_outcomes.insert(
            block.name.clone(),
            StepOutcome {
                state: "skipped".to_string(),
                attempts: 0,
                skip_reason: Some(SkipReason::UpstreamSkipped),
                error: None,
                start_sec: None,
                duration_sec: None,
                report: None,
                check: None,
                measure: None,
                packs: Vec::new(),
                child_run: None,
                block_info: condition_block_info(sql_text, None),
                notes: Vec::new(),
            },
        );
        for inner in block.steps.as_deref().unwrap_or_default() {
            skip_leaf(run, inner, SkipReason::UpstreamSkipped, progress);
        }
        return Ok(());
    }

    if let Some(pt) = run.pipeline_timeout {
        let elapsed = run.pipeline_start.elapsed();
        if elapsed >= pt {
            let detail = run.stdout_style.dimmed("(pipeline timeout)");
            println!(
                "{}",
                terminal::format_verb_line(
                    run.stdout_style,
                    VerbTone::Fail,
                    "Failed",
                    &block.name,
                    Some(&detail),
                    None,
                )
            );
            let err = Error::PipelineTimeout {
                step: block.name.clone(),
                elapsed_sec: elapsed.as_secs_f64(),
            };
            run.stream.step(&block.name, "failed");
            progress.step_outcomes.insert(
                block.name.clone(),
                StepOutcome {
                    state: "failed".to_string(),
                    attempts: 0,
                    skip_reason: None,
                    error: Some(step_error_text(&err, run.scrubber)),
                    start_sec: None,
                    duration_sec: None,
                    report: None,
                    check: None,
                    measure: None,
                    packs: Vec::new(),
                    child_run: None,
                    block_info: condition_block_info(sql_text, None),
                    notes: Vec::new(),
                },
            );
            return Err(err);
        }
    }

    let block_start = Instant::now();
    let start_sec = block_start.duration_since(run.pipeline_start).as_secs_f64();
    let step_timeout = run
        .pipeline_timeout
        .map(|pt| pt.saturating_sub(run.pipeline_start.elapsed()));
    let source = ProtocolSql::condition(block).expect("only_if present");

    let mut block_notes: Vec<String> = Vec::new();
    let answer = {
        let context = StepContext {
            manifest: run.manifest,
            engine: run.engine,
            resolver: run.secret_resolver,
            strip_env: run.all_declared_secret_vars,
            scrubber: run.scrubber,
        };
        check_again(run.extensions, run.engine, &source)
            .and_then(|()| {
                StepSqlSession::for_inline_sql(
                    block,
                    sql_text,
                    &context,
                    run.session,
                    run.extensions,
                )
            })
            .and_then(|step_session| {
                let mut query = check::condition_query(run.manifest, block)?;
                let probe_start = Instant::now();
                if let Some(rewritten) = super::step_run::rewrite_bigquery_views_in_sql(
                    &super::step_run::BqViewRewriteContext {
                        manifest: run.manifest,
                        dir: run.dir,
                        secret_resolver: run.secret_resolver,
                        scrubber: run.scrubber,
                        step_name: &block.name,
                        timeout: step_timeout,
                        offline: run.assets.offline
                            || crate::local_assets::run_plan::offline_from_env(),
                    },
                    step_session.needs.as_ref(),
                    &query.query.sql,
                    &mut block_notes,
                )? {
                    query.query.sql = rewritten;
                }
                let remaining_timeout = super::step_run::remaining_after_probe(
                    step_timeout,
                    probe_start.elapsed(),
                    &block.name,
                )?;
                let extra = step_session.extra();
                let mut ctx = check::QueryContext {
                    engine: run.engine,
                    db_path: run.db_path,
                    env: &progress.env_map,
                    timeout: remaining_timeout,
                    source: &source,
                    loaded: run.extensions.loaded_mut(),
                    measures: &progress.run_measures,
                    history: &progress.run_history,
                    extra,
                };
                let include_reserved = run
                    .manifest
                    .leaves()
                    .into_iter()
                    .any(|s| s.is_check() || s.is_measure());
                check::run_condition(block, &query, &mut ctx, include_reserved).map_err(|e| {
                    let e = crate::engine::scrub_error(e, extra.secrets_to_scrub);
                    run.scrubber.scrub_error(e)
                })
            })
    };

    let said_yes = match answer {
        Ok(yes) => yes,
        Err(err) => {
            let err = run.scrubber.scrub_error(err);
            let elapsed = block_start.elapsed();
            println!(
                "{}",
                terminal::format_verb_line(
                    run.stdout_style,
                    VerbTone::Fail,
                    "Failed",
                    &block.name,
                    None,
                    Some(elapsed),
                )
            );
            run.stream.step(&block.name, "failed");
            progress.step_outcomes.insert(
                block.name.clone(),
                StepOutcome {
                    state: "failed".to_string(),
                    attempts: 1,
                    skip_reason: None,
                    error: Some(step_error_text(&err, run.scrubber)),
                    start_sec: Some(start_sec),
                    duration_sec: Some(elapsed.as_secs_f64()),
                    report: None,
                    check: None,
                    measure: None,
                    packs: Vec::new(),
                    child_run: None,
                    block_info: condition_block_info(sql_text, None),
                    notes: block_notes,
                },
            );
            return Err(err);
        }
    };

    if !said_yes {
        if let Err(err) = run.state.record_step(
            &block.name,
            RanWith {
                sql_hash: CONDITION_NO,
                ..RanWith::default()
            },
            StepStatus::Success,
        ) {
            let err = run.scrubber.scrub_error(err);
            let elapsed = block_start.elapsed();
            println!(
                "{}",
                terminal::format_verb_line(
                    run.stdout_style,
                    VerbTone::Fail,
                    "Failed",
                    &block.name,
                    None,
                    Some(elapsed),
                )
            );
            run.stream.step(&block.name, "failed");
            progress.step_outcomes.insert(
                block.name.clone(),
                StepOutcome {
                    state: "failed".to_string(),
                    attempts: 1,
                    skip_reason: None,
                    error: Some(step_error_text(&err, run.scrubber)),
                    start_sec: Some(start_sec),
                    duration_sec: Some(elapsed.as_secs_f64()),
                    report: None,
                    check: None,
                    measure: None,
                    packs: Vec::new(),
                    child_run: None,
                    block_info: condition_block_info(sql_text, Some(false)),
                    notes: block_notes,
                },
            );
            return Err(err);
        }
        let elapsed = block_start.elapsed();
        let detail = run
            .stdout_style
            .dimmed(format!("({})", SkipReason::ConditionNo.as_str()));
        println!(
            "{}",
            terminal::format_verb_line(
                run.stdout_style,
                VerbTone::Skipped,
                "Skipped",
                &block.name,
                Some(&detail),
                Some(elapsed),
            )
        );
        run.stream.step(&block.name, "skipped");
        progress.step_outcomes.insert(
            block.name.clone(),
            StepOutcome {
                state: "skipped".to_string(),
                attempts: 1,
                skip_reason: Some(SkipReason::ConditionNo),
                error: None,
                start_sec: Some(start_sec),
                duration_sec: Some(elapsed.as_secs_f64()),
                report: None,
                check: None,
                measure: None,
                packs: Vec::new(),
                child_run: None,
                block_info: condition_block_info(sql_text, Some(false)),
                notes: block_notes,
            },
        );
        for inner in block.steps.as_deref().unwrap_or_default() {
            skip_leaf(run, inner, SkipReason::ConditionNo, progress);
        }
        return Ok(());
    }

    // Two blocks with conditions may make the same table or file, and if both say yes in
    // one run, the second fails before its steps start, naming both blocks and what they
    // share. Only created assets (`creates`, which includes tables created, `COPY ... TO`
    // files, and declared/operator outputs) count as makers; in-place mutations (`changes`)
    // are not makers.
    let mut block_assets: Vec<(String, AssetKind, String)> = Vec::new();
    let mut block_through: BTreeSet<String> = BTreeSet::new();
    let record_step_assets = |sa: &crate::asset::StepAssets,
                              assets: &mut Vec<(String, AssetKind, String)>,
                              through: &mut BTreeSet<String>| {
        for created in &sa.creates {
            let kind = sa
                .declared_kind
                .get(created)
                .copied()
                .unwrap_or(AssetKind::Table);
            assets.push((created.clone(), kind, sa.as_written(created).to_string()));
        }
        for table in &sa.through_creates {
            through.insert(table.clone());
        }
    };
    for inner in block.steps.as_deref().unwrap_or_default() {
        if let Some(sa) = run.asset_graph.steps.get(&inner.name) {
            record_step_assets(sa, &mut block_assets, &mut block_through);
        }
    }
    let placed = check::placed_block_assets_from_env()?;
    if placed.drive_skips
        && let Some(placed_sa) = placed.blocks.get(&block.name)
    {
        record_step_assets(placed_sa, &mut block_assets, &mut block_through);
    }
    for earlier in &progress.yes_blocks {
        let shared = block_assets
            .iter()
            .find_map(|(created, kind, written)| {
                earlier
                    .assets
                    .iter()
                    .any(|(other, other_kind)| {
                        crate::asset::assets_match(created, *kind, other, *other_kind)
                    })
                    .then_some(written.as_str())
            })
            .or_else(|| {
                block_through
                    .iter()
                    .find(|table| earlier.through_creates.contains(*table))
                    .map(String::as_str)
            });
        if let Some(shared) = shared {
            let err = Error::BlockFailed {
                step: block.name.clone(),
                reason: format!(
                    "blocks '{}' and '{}' both said yes, and both make '{shared}': \
                     make their conditions opposites",
                    earlier.name, block.name
                ),
            };
            let elapsed = block_start.elapsed();
            println!(
                "{}",
                terminal::format_verb_line(
                    run.stdout_style,
                    VerbTone::Fail,
                    "Failed",
                    &block.name,
                    None,
                    Some(elapsed),
                )
            );
            run.stream.step(&block.name, "failed");
            progress.step_outcomes.insert(
                block.name.clone(),
                StepOutcome {
                    state: "failed".to_string(),
                    attempts: 1,
                    skip_reason: None,
                    error: Some(step_error_text(&err, run.scrubber)),
                    start_sec: Some(start_sec),
                    duration_sec: Some(elapsed.as_secs_f64()),
                    report: None,
                    check: None,
                    measure: None,
                    packs: Vec::new(),
                    child_run: None,
                    block_info: condition_block_info(sql_text, Some(true)),
                    notes: block_notes,
                },
            );
            return Err(err);
        }
    }
    let recorded_assets: Vec<(String, AssetKind)> = block_assets
        .into_iter()
        .map(|(created, kind, _)| (created, kind))
        .collect();
    progress.yes_blocks.push(super::step_run::YesBlock {
        name: block.name.clone(),
        assets: recorded_assets,
        through_creates: block_through,
    });

    for inner in block.steps.as_deref().unwrap_or_default() {
        if let Err(err) = run.run(inner, progress) {
            let elapsed = block_start.elapsed();
            run.stream.step(&block.name, "failed");
            progress.step_outcomes.insert(
                block.name.clone(),
                StepOutcome {
                    state: "failed".to_string(),
                    attempts: 1,
                    skip_reason: None,
                    error: Some(step_error_text(&err, run.scrubber)),
                    start_sec: Some(start_sec),
                    duration_sec: Some(elapsed.as_secs_f64()),
                    report: None,
                    check: None,
                    measure: None,
                    packs: Vec::new(),
                    child_run: None,
                    block_info: condition_block_info(sql_text, Some(true)),
                    notes: block_notes,
                },
            );
            return Err(err);
        }
    }

    if let Err(err) = run.state.record_step(
        &block.name,
        RanWith {
            sql_hash: CONDITION_YES,
            ..RanWith::default()
        },
        StepStatus::Success,
    ) {
        let err = run.scrubber.scrub_error(err);
        let elapsed = block_start.elapsed();
        run.stream.step(&block.name, "failed");
        progress.step_outcomes.insert(
            block.name.clone(),
            StepOutcome {
                state: "failed".to_string(),
                attempts: 1,
                skip_reason: None,
                error: Some(step_error_text(&err, run.scrubber)),
                start_sec: Some(start_sec),
                duration_sec: Some(elapsed.as_secs_f64()),
                report: None,
                check: None,
                measure: None,
                packs: Vec::new(),
                child_run: None,
                block_info: condition_block_info(sql_text, Some(true)),
                notes: block_notes,
            },
        );
        return Err(err);
    }

    let elapsed = block_start.elapsed();
    run.stream.step(&block.name, "success");
    progress.step_outcomes.insert(
        block.name.clone(),
        StepOutcome {
            state: "success".to_string(),
            attempts: 1,
            skip_reason: None,
            error: None,
            start_sec: Some(start_sec),
            duration_sec: Some(elapsed.as_secs_f64()),
            report: None,
            check: None,
            measure: None,
            packs: Vec::new(),
            child_run: None,
            block_info: condition_block_info(sql_text, Some(true)),
            notes: block_notes,
        },
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skipped_outcome() -> StepOutcome {
        StepOutcome {
            state: "skipped".to_string(),
            attempts: 0,
            skip_reason: Some(SkipReason::ConditionNo),
            error: None,
            start_sec: None,
            duration_sec: None,
            report: None,
            check: None,
            measure: None,
            packs: Vec::new(),
            child_run: None,
            block_info: None,
            notes: Vec::new(),
        }
    }

    #[test]
    fn is_upstream_skipped_matches_changed_targets_across_path_spellings() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::create_dir_all(p.join("models")).unwrap();
        std::fs::write(
            p.join("models/insert_side.sql"),
            "INSERT INTO side.t VALUES (1);\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/insert_sales.sql"),
            "INSERT INTO sales VALUES ('west');\n",
        )
        .unwrap();

        // Block creates `build/side.db`, connection is `./build/side.db`: later INSERT skips.
        let manifest = Manifest::from_yaml_str(
            "name: side_skip\nengine: duckdb\nconnections:\n  side:\n    type: duckdb\n    path: ./build/side.db\nsteps:\n  - name: b\n    only_if: \"SELECT false\"\n    steps:\n      - name: make_side\n        command: true\n        produces: [build/side.db]\n  - name: insert_side\n    sql: models/insert_side.sql\n",
        )
        .unwrap();
        let graph = AssetGraph::build(&manifest, p);
        let mut outcomes = HashMap::new();
        outcomes.insert("make_side".to_string(), skipped_outcome());
        let insert_step = manifest
            .leaves()
            .into_iter()
            .find(|s| s.name == "insert_side")
            .unwrap();
        assert!(is_upstream_skipped(insert_step, &manifest, p, &graph, &outcomes).unwrap());

        // When the later step creates `build/side.db` itself while changing `./build/side.db`
        // (in an opposite conditional block), it is not skipped.
        let self_make = Manifest::from_yaml_str(
            "name: self_make\nengine: duckdb\nconnections:\n  side:\n    type: duckdb\n    path: ./build/side.db\nsteps:\n  - name: b\n    only_if: \"SELECT false\"\n    steps:\n      - name: make_side\n        command: true\n        produces: [build/side.db]\n  - name: b2\n    only_if: \"SELECT true\"\n    steps:\n      - name: insert_side\n        sql: models/insert_side.sql\n        produces: [build/side.db]\n",
        )
        .unwrap();
        let self_graph = AssetGraph::build(&self_make, p);
        let self_step = self_make
            .leaves()
            .into_iter()
            .find(|s| s.name == "insert_side")
            .unwrap();
        assert!(!is_upstream_skipped(self_step, &self_make, p, &self_graph, &outcomes).unwrap());

        // Skipped directory `./sales` does not skip a step changing table `sales`.
        let dir_vs_table = Manifest::from_yaml_str(
            "name: dir_vs_table\nengine: duckdb\nsteps:\n  - name: b\n    only_if: \"SELECT false\"\n    steps:\n      - name: export_sales\n        op: archive_extract\n        with:\n          archive: build/in.zip\n          pattern: '\\.csv$'\n          dest: ./sales\n  - name: insert_sales\n    sql: models/insert_sales.sql\n",
        )
        .unwrap();
        let dvt_graph = AssetGraph::build(&dir_vs_table, p);
        assert_eq!(
            dvt_graph.steps["export_sales"].declared_kind.get("./sales"),
            Some(&AssetKind::Directory)
        );
        let mut dvt_outcomes = HashMap::new();
        dvt_outcomes.insert("export_sales".to_string(), skipped_outcome());
        let insert_sales = dir_vs_table
            .leaves()
            .into_iter()
            .find(|s| s.name == "insert_sales")
            .unwrap();
        assert!(
            !is_upstream_skipped(insert_sales, &dir_vs_table, p, &dvt_graph, &dvt_outcomes)
                .unwrap()
        );
    }
}
