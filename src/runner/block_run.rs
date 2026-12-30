//! Running a block of steps: its `only_if` condition, and skipping its steps when the
//! condition answers no or an upstream block was skipped.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use super::step_run::{Progress, StepRun};
use super::*;
use crate::asset_kind::AssetKind;
use crate::block_tables::ItemState;
use crate::contract::{
    BlockInfo, ConditionInfo, ItemCounts, ItemEntry, ItemStep, ListInfo, StepOutcome,
};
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

fn condition_block_info(sql_text: Option<&str>, answer: Option<bool>) -> Option<BlockInfo> {
    sql_text.map(|sql_text| BlockInfo {
        condition: Some(ConditionInfo {
            sql_text: sql_text.to_string(),
            answer,
        }),
        ..BlockInfo::default()
    })
}

/// Run a block: evaluate any `only_if` condition, and either skip its steps with
/// `condition_no` or run its `for_each` list or inner steps in order.
pub(super) fn run_block(
    run: &mut StepRun,
    block: &crate::manifest::Step,
    progress: &mut Progress,
) -> Result<()> {
    let sql_text = block.only_if.as_deref();

    // If an asset the block's condition, list, or (for a list block) any inner step reads
    // was skipped by an earlier condition, skip the block and every step inside it without
    // running the condition, list, or items.
    let mut upstream_skipped = is_upstream_skipped(
        block,
        run.manifest,
        run.dir,
        run.asset_graph,
        &progress.step_outcomes,
    )?;
    if !upstream_skipped && block.for_each.is_some() {
        for inner in block.steps.as_deref().unwrap_or_default() {
            if is_upstream_skipped(
                inner,
                run.manifest,
                run.dir,
                run.asset_graph,
                &progress.step_outcomes,
            )? {
                upstream_skipped = true;
                break;
            }
        }
    }
    if upstream_skipped {
        if sql_text.is_some()
            && let Err(err) = run.state.record_step(
                &block.name,
                RanWith {
                    sql_hash: CONDITION_UPSTREAM_SKIPPED,
                    ..RanWith::default()
                },
                StepStatus::Success,
            )
        {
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

    let mut condition_info: Option<ConditionInfo> = None;
    let mut block_notes: Vec<String> = Vec::new();
    if let Some(sql_text) = sql_text {
        let step_timeout = run
            .pipeline_timeout
            .map(|pt| pt.saturating_sub(run.pipeline_start.elapsed()));
        let source = ProtocolSql::condition(block).expect("only_if present");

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
                        block_info: condition_block_info(Some(sql_text), None),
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
                        block_info: condition_block_info(Some(sql_text), Some(false)),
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
                    block_info: condition_block_info(Some(sql_text), Some(false)),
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
                                || (matches!(*kind, AssetKind::File | AssetKind::Directory)
                                    && matches!(
                                        *other_kind,
                                        AssetKind::File | AssetKind::Directory
                                    )
                                    && filesystem_writes_clash(
                                        run.dir,
                                        &crate::manifest::normalize_declared_path(written),
                                        *kind,
                                        &crate::manifest::normalize_declared_path(other),
                                        *other_kind,
                                    ))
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
                        block_info: condition_block_info(Some(sql_text), Some(true)),
                        notes: block_notes,
                    },
                );
                return Err(err);
            }
        }
        let recorded_assets: Vec<(String, AssetKind)> = block_assets
            .into_iter()
            .map(|(_, kind, written)| (written, kind))
            .collect();
        progress.yes_blocks.push(super::step_run::YesBlock {
            name: block.name.clone(),
            assets: recorded_assets,
            through_creates: block_through,
        });
        condition_info = Some(ConditionInfo {
            sql_text: sql_text.to_string(),
            answer: Some(true),
        });
    }

    if block.for_each.is_some() {
        return run_list_block(
            run,
            block,
            progress,
            condition_info,
            block_notes,
            block_start,
            start_sec,
        );
    }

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
                    block_info: condition_info.clone().map(|c| BlockInfo {
                        condition: Some(c),
                        ..BlockInfo::default()
                    }),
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
                block_info: condition_info.clone().map(|c| BlockInfo {
                    condition: Some(c),
                    ..BlockInfo::default()
                }),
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
            block_info: condition_info.map(|c| BlockInfo {
                condition: Some(c),
                ..BlockInfo::default()
            }),
            notes: block_notes,
        },
    );
    Ok(())
}

fn list_source_label(list: &crate::block::ForEach) -> String {
    if let Some(table) = &list.table {
        format!("table:{table}")
    } else if let Some(file) = &list.file {
        format!("file:{file}")
    } else {
        "values".to_string()
    }
}

fn concise_item_error(err: &Error, scrubber: &crate::secrets::SecretScrubber) -> String {
    let take_last = matches!(err, Error::StepFailed { .. });
    let raw = match err {
        Error::SourceAnswered { message, .. } if !message.trim().is_empty() => message.clone(),
        Error::StepFailed { stderr, code, .. } => {
            let trimmed = stderr.trim();
            if trimmed.is_empty() {
                format!("exit code {code}")
            } else {
                trimmed.to_string()
            }
        }
        Error::StepTimeout { .. } => "step timed out".to_string(),
        _ => step_error_text(err, scrubber),
    };
    let scrubbed = strip_ansi(&scrubber.scrub(&raw));
    let mut lines = scrubbed.lines().map(str::trim).filter(|l| !l.is_empty());
    let picked = if take_last {
        lines.next_back()
    } else {
        lines.next()
    };
    picked.unwrap_or(scrubbed.trim()).to_string()
}

/// Read a `for_each.table` list, attaching any planned connection prelude (for tables on a
/// declared connection or local views reading one) before exporting rows via DuckDB.
fn read_table_list_items(
    run: &mut StepRun,
    block: &crate::manifest::Step,
    table: &str,
    key: &str,
    progress: &Progress,
    block_notes: &mut Vec<String>,
) -> Result<Vec<crate::block::Item>> {
    let mut query = crate::block::list_table_query(table).ok_or_else(|| Error::BlockFailed {
        step: block.name.clone(),
        reason: format!("block '{}': invalid list table name '{table}'", block.name),
    })?;
    let context = StepContext {
        manifest: run.manifest,
        engine: run.engine,
        resolver: run.secret_resolver,
        strip_env: run.all_declared_secret_vars,
        scrubber: run.scrubber,
    };
    let step_session =
        StepSqlSession::for_inline_sql(block, &query, &context, run.session, run.extensions)?;
    let extra = step_session.extra();
    if extra.prelude_sql.is_none() {
        return crate::block::read_list(block, run.dir, run.db_path, &run.manifest.inputs);
    }

    let step_timeout = run
        .pipeline_timeout
        .map(|pt| pt.saturating_sub(run.pipeline_start.elapsed()));
    let probe_start = Instant::now();
    if let Some(rewritten) = super::step_run::rewrite_bigquery_views_in_sql(
        &super::step_run::BqViewRewriteContext {
            manifest: run.manifest,
            dir: run.dir,
            secret_resolver: run.secret_resolver,
            scrubber: run.scrubber,
            step_name: &block.name,
            timeout: step_timeout,
            offline: run.assets.offline || crate::local_assets::run_plan::offline_from_env(),
        },
        step_session.needs.as_ref(),
        &query,
        block_notes,
    )? {
        query = rewritten;
    }
    let remaining_timeout =
        super::step_run::remaining_after_probe(step_timeout, probe_start.elapsed(), &block.name)
            .map_err(|e| {
                if matches!(e, Error::StepTimeout { .. })
                    && run
                        .pipeline_timeout
                        .is_some_and(|pt| run.pipeline_start.elapsed() >= pt)
                {
                    Error::PipelineTimeout {
                        step: block.name.clone(),
                        elapsed_sec: run.pipeline_start.elapsed().as_secs_f64(),
                    }
                } else {
                    e
                }
            })?;
    let tmp = crate::engine::AnswerDir::new().ok_or_else(|| Error::BlockFailed {
        step: block.name.clone(),
        reason: format!(
            "block '{}': could not create temporary folder to read list table '{table}'",
            block.name
        ),
    })?;
    let parquet_path = tmp.path().join("list.parquet");
    let escaped = parquet_path.display().to_string().replace('\'', "''");
    let sql = format!("COPY ({query}) TO '{escaped}' (FORMAT PARQUET);\n");
    let sql_path = tmp
        .write_private_file("read_list.sql", sql.as_bytes())
        .map_err(|e| Error::BlockFailed {
            step: block.name.clone(),
            reason: format!(
                "block '{}': could not write list query for '{table}': {e}",
                block.name
            ),
        })?;
    let mut answer = None;
    run.engine
        .execute_sql(
            run.db_path,
            &sql_path,
            &progress.env_map,
            remaining_timeout,
            &mut answer,
            extra,
        )
        .map_err(|e| {
            let e = crate::engine::scrub_error(e, extra.secrets_to_scrub);
            let e = run.scrubber.scrub_error(e);
            if matches!(e, Error::StepTimeout { .. })
                && run
                    .pipeline_timeout
                    .is_some_and(|pt| run.pipeline_start.elapsed() >= pt)
            {
                return Error::PipelineTimeout {
                    step: block.name.clone(),
                    elapsed_sec: run.pipeline_start.elapsed().as_secs_f64(),
                };
            }
            Error::BlockFailed {
                step: block.name.clone(),
                reason: format!(
                    "block '{}': could not read list '{table}': {}",
                    block.name,
                    concise_item_error(&e, run.scrubber)
                ),
            }
        })?;
    let items =
        crate::block_tables::read_parquet_items_with_order(block, &parquet_path, table, key, true)?;
    if items.is_empty() {
        return Err(Error::BlockFailed {
            step: block.name.clone(),
            reason: format!("block '{}': list '{table}' is empty", block.name),
        });
    }
    Ok(items)
}

/// Run a `for_each` block: read the list, fill and validate every item's steps before the
/// first item starts, run items one at a time in order, write `<block>_items`, and record
/// the block's and inner steps' outcomes.
fn run_list_block(
    run: &mut StepRun,
    block: &crate::manifest::Step,
    progress: &mut Progress,
    condition_info: Option<ConditionInfo>,
    mut block_notes: Vec<String>,
    block_start: Instant,
    start_sec: f64,
) -> Result<()> {
    let list = block.for_each.as_ref().expect("for_each present");
    let source_label = list_source_label(list);

    let read_list_res = if let Some(table) = &list.table {
        read_table_list_items(run, block, table, &list.key, progress, &mut block_notes)
    } else {
        crate::block::read_list(block, run.dir, run.db_path, &run.manifest.inputs)
    };

    let fail_early = |run: &mut StepRun,
                      progress: &mut Progress,
                      err: Error,
                      list_info: Option<ListInfo>,
                      condition: Option<ConditionInfo>|
     -> Error {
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
                block_info: Some(BlockInfo {
                    condition,
                    list: list_info,
                    ..BlockInfo::default()
                }),
                notes: block_notes.clone(),
            },
        );
        err
    };

    let items = match read_list_res {
        Ok(items) => items,
        Err(err) => {
            return Err(fail_early(
                run,
                progress,
                err,
                Some(ListInfo {
                    source: source_label,
                    key: list.key.clone(),
                    items: 0,
                }),
                condition_info,
            ));
        }
    };
    let total = items.len();
    let list_info = ListInfo {
        source: source_label,
        key: list.key.clone(),
        items: total,
    };

    // Pre-fill and validate every item's steps before item 1 starts, so a bad row or a
    // file-path collision between two items stops the block before any fetch runs.
    let inner_steps = block.steps.as_deref().unwrap_or_default();
    let mut filled_all: Vec<Vec<crate::manifest::Step>> = Vec::with_capacity(total);
    let mut written_paths: HashMap<String, (String, String)> = HashMap::new();
    let mut written_tables: HashMap<String, (String, String)> = HashMap::new();
    let mut steps_writing_tables: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let strip_main_lower = |name: &str| {
        let lower = name.trim().to_lowercase();
        lower.strip_prefix("main.").unwrap_or(&lower).to_string()
    };
    let all_items_tables: Vec<(String, String)> = run
        .manifest
        .blocks()
        .filter(|b| b.for_each.is_some())
        .map(|b| (b.name.clone(), format!("{}_items", b.name).to_lowercase()))
        .collect();
    let list_source_file: Option<String> = list
        .file
        .as_deref()
        .map(crate::manifest::normalize_declared_path);
    let list_source_table: Option<String> = list.table.as_deref().map(strip_main_lower);
    let mut outside_file_producers: Vec<(String, String, AssetKind)> = Vec::new();
    let mut outside_table_producers: Vec<(String, String)> = Vec::new();
    for (step_name, sa) in &run.asset_graph.steps {
        let owner_block = run.manifest.block_of(step_name);
        if owner_block.map(|b| b.name.as_str()) == Some(block.name.as_str()) {
            continue;
        }
        // Only steps skipped by a condition (never freshness-skipped steps that still own
        // their outputs on disk/in DuckDB) are excluded from outside collision checks.
        if contract::is_condition_skipped(&progress.step_outcomes, step_name) {
            continue;
        }
        // When this list block is conditional (`only_if:`), leave out makers sitting in a
        // different conditional block that has not run yet; if both conditions later answer
        // yes in the same run, `progress.yes_blocks` catches the collision before the
        // second block's steps start.
        if block.only_if.is_some()
            && let Some(other_block) = owner_block
            && other_block.only_if.is_some()
            && !progress.step_outcomes.contains_key(step_name)
            && !progress
                .yes_blocks
                .iter()
                .any(|yb| yb.name == other_block.name)
        {
            continue;
        }
        for p in &sa.produces {
            let kind = sa
                .declared_kind
                .get(p)
                .copied()
                .unwrap_or_else(|| crate::asset_kind::default_kind_for_declared_name(p));
            if matches!(kind, AssetKind::File | AssetKind::Directory) {
                outside_file_producers.push((
                    step_name.clone(),
                    crate::manifest::normalize_declared_path(sa.as_written(p)),
                    kind,
                ));
            } else if kind == AssetKind::Table {
                outside_table_producers.push((step_name.clone(), strip_main_lower(p)));
            }
        }
    }
    let normalized_inputs: Vec<(&str, String)> = run
        .manifest
        .inputs
        .iter()
        .map(|(slot, spec)| {
            (
                slot.as_str(),
                crate::manifest::normalize_declared_path(&spec.path),
            )
        })
        .collect();

    let mut filled_writes: Vec<Vec<(String, AssetKind)>> = Vec::with_capacity(total);
    for item in &items {
        let mut item_steps = Vec::with_capacity(inner_steps.len());
        let mut item_declared_writes: Vec<(String, AssetKind)> = Vec::new();
        for inner in inner_steps {
            let filled = match crate::block::fill(inner, item) {
                Ok(filled) => filled,
                Err(err) => {
                    return Err(fail_early(
                        run,
                        progress,
                        err,
                        Some(list_info),
                        condition_info,
                    ));
                }
            };
            let mut step_writes: Vec<(String, AssetKind)> = Vec::new();
            let mut step_tables: Vec<String> = Vec::new();
            // (path, is_read, from_source_dir, is_pattern)
            let mut step_local_paths: Vec<(String, bool, bool, bool)> = Vec::new();
            if let Some(op_ref) = &filled.op {
                let assets = match crate::operator::assets_for(op_ref, filled.with.as_ref()) {
                    Ok(assets) => assets,
                    Err(e) => {
                        let err = Error::BlockFailed {
                            step: block.name.clone(),
                            reason: format!(
                                "block '{}': item '{}': step '{}': {e}",
                                block.name, item.key, filled.name
                            ),
                        };
                        return Err(fail_early(
                            run,
                            progress,
                            err,
                            Some(list_info),
                            condition_info,
                        ));
                    }
                };
                for path in &assets.reads {
                    let kind =
                        assets.kinds.get(path).copied().unwrap_or_else(|| {
                            crate::asset_kind::default_kind_for_declared_name(path)
                        });
                    if matches!(
                        kind,
                        AssetKind::File | AssetKind::Directory | AssetKind::Pattern
                    ) {
                        step_local_paths.push((
                            path.clone(),
                            true,
                            false,
                            kind == AssetKind::Pattern,
                        ));
                    }
                }
                for path in assets.produces {
                    let kind = assets.kinds.get(&path).copied().unwrap_or_else(|| {
                        crate::asset_kind::default_kind_for_declared_name(&path)
                    });
                    if matches!(
                        kind,
                        AssetKind::File | AssetKind::Directory | AssetKind::Pattern
                    ) {
                        step_local_paths.push((
                            path.clone(),
                            false,
                            false,
                            kind == AssetKind::Pattern,
                        ));
                    }
                    if matches!(kind, AssetKind::File | AssetKind::Directory) {
                        step_writes.push((path, kind));
                    } else if kind == AssetKind::Table {
                        step_tables.push(path);
                    }
                }
            }
            for path in &filled.depends_on {
                let kind = crate::asset_kind::default_kind_for_declared_name(path);
                if matches!(
                    kind,
                    AssetKind::File | AssetKind::Directory | AssetKind::Pattern
                ) {
                    step_local_paths.push((path.clone(), true, false, kind == AssetKind::Pattern));
                }
            }
            for path in &filled.produces {
                let kind = crate::asset_kind::default_kind_for_declared_name(path);
                if matches!(
                    kind,
                    AssetKind::File | AssetKind::Directory | AssetKind::Pattern
                ) {
                    step_local_paths.push((path.clone(), false, false, kind == AssetKind::Pattern));
                }
                if matches!(kind, AssetKind::File | AssetKind::Directory)
                    && !step_writes.iter().any(|(existing, _)| existing == path)
                {
                    step_writes.push((path.clone(), kind));
                } else if kind == AssetKind::Table
                    && !step_tables.iter().any(|existing| existing == path)
                {
                    step_tables.push(path.clone());
                }
            }
            for (path, from_source) in crate::block::filled_non_asset_local_paths(inner, &filled) {
                step_local_paths.push((path, true, from_source, false));
            }
            // Defense-in-depth: refuse any filled local read or write path that escapes
            // the Protocol (or source) folder, either lexically or via a symlinked
            // existing component, before item 1 starts. Preserve recorded staged inputs.
            for (path, is_read, from_source, is_pattern) in &step_local_paths {
                let root = if *from_source {
                    run.effective_source_dir
                } else {
                    run.dir
                };
                let is_staged_input = *is_read
                    && !*from_source
                    && matches!(
                        crate::subflow::resolve_staged_input(
                            run.dir,
                            &run.manifest.inputs,
                            &crate::manifest::normalize_declared_path(path),
                        ),
                        Ok(Some(_))
                    );
                let escapes_lexically = crate::block::leaves_the_folder(path);
                let escapes_symlink = if escapes_lexically || is_staged_input {
                    false
                } else {
                    match escapes_root_via_symlink(root, path, *is_pattern) {
                        Ok(b) => b,
                        Err(e) => {
                            let err = Error::BlockFailed {
                                step: block.name.clone(),
                                reason: format!(
                                    "block '{}': item '{}': step '{}' could not verify path '{path}': {e}",
                                    block.name, item.key, filled.name
                                ),
                            };
                            return Err(fail_early(
                                run,
                                progress,
                                err,
                                Some(list_info),
                                condition_info,
                            ));
                        }
                    }
                };
                if escapes_lexically || escapes_symlink {
                    let err = Error::BlockFailed {
                        step: block.name.clone(),
                        reason: format!(
                            "block '{}': item '{}': step '{}' uses path '{path}', which leaves \
                             the Protocol's folder",
                            block.name, item.key, filled.name
                        ),
                    };
                    return Err(fail_early(
                        run,
                        progress,
                        err,
                        Some(list_info),
                        condition_info,
                    ));
                }
            }
            for (path, write_kind) in &step_writes {
                let norm = crate::manifest::normalize_declared_path(path);
                let norm_lower = norm.to_lowercase();
                if let Some((prev_key, prev_step)) = written_paths.get(&norm_lower)
                    && prev_key != &item.key
                {
                    let err = Error::BlockFailed {
                        step: block.name.clone(),
                        reason: format!(
                            "block '{}': items '{prev_key}' and '{}' both write '{path}' \
                             (steps '{prev_step}' and '{}')",
                            block.name, item.key, filled.name
                        ),
                    };
                    return Err(fail_early(
                        run,
                        progress,
                        err,
                        Some(list_info),
                        condition_info,
                    ));
                }
                for (slot, input_norm) in &normalized_inputs {
                    if crate::manifest::normalized_paths_overlap(&norm, input_norm) {
                        let err = Error::BlockFailed {
                            step: block.name.clone(),
                            reason: format!(
                                "block '{}': item '{}': step '{}' writes '{path}', which \
                                 overlaps declared input inputs.{slot} ('{input_norm}')",
                                block.name, item.key, filled.name
                            ),
                        };
                        return Err(fail_early(
                            run,
                            progress,
                            err,
                            Some(list_info),
                            condition_info,
                        ));
                    }
                }
                if let Some(ref src_file) = list_source_file
                    && paths_refer_to_same_or_overlap(run.dir, &norm, src_file)
                {
                    let err = Error::BlockFailed {
                        step: block.name.clone(),
                        reason: format!(
                            "block '{}': item '{}': step '{}' writes '{path}', which overlaps \
                             the list's own source file '{src_file}'",
                            block.name, item.key, filled.name
                        ),
                    };
                    return Err(fail_early(
                        run,
                        progress,
                        err,
                        Some(list_info),
                        condition_info,
                    ));
                }
                if block.only_if.is_some() {
                    for earlier in &progress.yes_blocks {
                        if earlier.name == block.name {
                            continue;
                        }
                        let collides = earlier.assets.iter().any(|(other, other_kind)| {
                            matches!(other_kind, AssetKind::File | AssetKind::Directory)
                                && filesystem_writes_clash(
                                    run.dir,
                                    &norm,
                                    *write_kind,
                                    &crate::manifest::normalize_declared_path(other),
                                    *other_kind,
                                )
                        });
                        if collides {
                            let err = Error::BlockFailed {
                                step: block.name.clone(),
                                reason: format!(
                                    "blocks '{}' and '{}' both said yes, and both make '{path}': \
                                     make their conditions opposites",
                                    earlier.name, block.name
                                ),
                            };
                            return Err(fail_early(
                                run,
                                progress,
                                err,
                                Some(list_info),
                                condition_info,
                            ));
                        }
                    }
                }
                for (other_step, other_path, other_kind) in &outside_file_producers {
                    if filesystem_writes_clash(run.dir, &norm, *write_kind, other_path, *other_kind)
                    {
                        let err = Error::BlockFailed {
                            step: block.name.clone(),
                            reason: format!(
                                "block '{}': item '{}': step '{}' writes '{path}', which \
                                 collides with step '{other_step}' ('{other_path}')",
                                block.name, item.key, filled.name
                            ),
                        };
                        return Err(fail_early(
                            run,
                            progress,
                            err,
                            Some(list_info),
                            condition_info,
                        ));
                    }
                }
                for active_other in &progress.list_active_files {
                    if paths_refer_to_same_or_overlap(run.dir, &norm, active_other) {
                        let err = Error::BlockFailed {
                            step: block.name.clone(),
                            reason: format!(
                                "block '{}': item '{}': step '{}' writes '{path}', which \
                                 collides with an earlier list block's output ('{active_other}')",
                                block.name, item.key, filled.name
                            ),
                        };
                        return Err(fail_early(
                            run,
                            progress,
                            err,
                            Some(list_info),
                            condition_info,
                        ));
                    }
                }
                written_paths.insert(norm_lower, (item.key.clone(), filled.name.clone()));
                item_declared_writes.push((norm, *write_kind));
            }
            for table in &step_tables {
                steps_writing_tables.insert(filled.name.clone());
                let norm_lower = strip_main_lower(table);
                if let Some((owner_block, _)) =
                    all_items_tables.iter().find(|(_, t)| *t == norm_lower)
                {
                    let err = Error::BlockFailed {
                        step: block.name.clone(),
                        reason: format!(
                            "block '{}': item '{}': step '{}' writes table '{table}', which \
                             clashes with the list table '{owner_block}_items'",
                            block.name, item.key, filled.name
                        ),
                    };
                    return Err(fail_early(
                        run,
                        progress,
                        err,
                        Some(list_info),
                        condition_info,
                    ));
                }
                if list_source_table.as_deref() == Some(norm_lower.as_str()) {
                    let err = Error::BlockFailed {
                        step: block.name.clone(),
                        reason: format!(
                            "block '{}': item '{}': step '{}' writes table '{table}', which \
                             clashes with the list's own source table",
                            block.name, item.key, filled.name
                        ),
                    };
                    return Err(fail_early(
                        run,
                        progress,
                        err,
                        Some(list_info),
                        condition_info,
                    ));
                }
                if let Some((other_step, _)) = outside_table_producers
                    .iter()
                    .find(|(_, t)| *t == norm_lower)
                {
                    let err = Error::BlockFailed {
                        step: block.name.clone(),
                        reason: format!(
                            "block '{}': item '{}': step '{}' writes table '{table}', which \
                             collides with step '{other_step}'",
                            block.name, item.key, filled.name
                        ),
                    };
                    return Err(fail_early(
                        run,
                        progress,
                        err,
                        Some(list_info),
                        condition_info,
                    ));
                }
                if let Some((earlier_block, _)) = progress
                    .list_active_tables
                    .iter()
                    .find(|(_, t)| *t == norm_lower)
                {
                    let err = Error::BlockFailed {
                        step: block.name.clone(),
                        reason: format!(
                            "block '{}': item '{}': step '{}' writes table '{table}', which \
                             collides with block '{earlier_block}'",
                            block.name, item.key, filled.name
                        ),
                    };
                    return Err(fail_early(
                        run,
                        progress,
                        err,
                        Some(list_info),
                        condition_info,
                    ));
                }
                if let Some((prev_key, prev_step)) = written_tables.get(&norm_lower)
                    && prev_key != &item.key
                {
                    let err = Error::BlockFailed {
                        step: block.name.clone(),
                        reason: format!(
                            "block '{}': items '{prev_key}' and '{}' both write table '{table}' \
                             (steps '{prev_step}' and '{}')",
                            block.name, item.key, filled.name
                        ),
                    };
                    return Err(fail_early(
                        run,
                        progress,
                        err,
                        Some(list_info),
                        condition_info,
                    ));
                }
                written_tables.insert(norm_lower, (item.key.clone(), filled.name.clone()));
            }
            item_steps.push(filled);
        }
        filled_all.push(item_steps);
        filled_writes.push(item_declared_writes);
    }

    // Record concrete filled writes on `progress.yes_blocks` when this list block is
    // conditional so a later conditional block that also answers yes is checked against
    // the exact paths (preserving File vs Directory kind) and tables this block fills.
    if block.only_if.is_some()
        && let Some(yb) = progress
            .yes_blocks
            .iter_mut()
            .find(|yb| yb.name == block.name)
    {
        for writes in &filled_writes {
            for (rel, kind) in writes {
                if !yb.assets.iter().any(|(a, k)| a == rel && k == kind) {
                    yb.assets.push((rel.clone(), *kind));
                }
            }
        }
        for tbl in written_tables.keys() {
            if !yb
                .assets
                .iter()
                .any(|(a, k)| a == tbl && *k == AssetKind::Table)
            {
                yb.assets.push((tbl.clone(), AssetKind::Table));
            }
        }
    }

    // Run items one at a time, in order.
    #[derive(Default)]
    struct InnerAgg {
        ran: usize,
        skipped: usize,
        failed: usize,
        not_found: usize,
        attempts: u32,
        first_start: Option<f64>,
        total_duration: f64,
        first_error: Option<String>,
        first_not_found_error: Option<String>,
        packs: Vec<contract::PackUsage>,
        child_run: Option<contract::ChildRunInfo>,
        item_file_hashes: Vec<(String, Vec<(String, String)>)>,
        has_non_file_outputs: bool,
        skipped_state_keys: Vec<String>,
        missing_produces: Vec<(String, Vec<String>)>,
    }
    let mut inner_aggs: IndexMap<String, InnerAgg> = inner_steps
        .iter()
        .map(|s| {
            let mut agg = InnerAgg::default();
            if steps_writing_tables.contains(&s.name) {
                agg.has_non_file_outputs = true;
            }
            (s.name.clone(), agg)
        })
        .collect();

    let mut counts = ItemCounts::default();
    let mut item_entries: Vec<ItemEntry> = Vec::with_capacity(total);
    let mut item_states: Vec<ItemState> = Vec::with_capacity(total);
    let mut first_failure: Option<String> = None;
    let mut pipeline_timed_out: Option<Error> = None;

    // Load prior recorded outputs per item fail-closed so items that become `not_found`,
    // move their output path, or leave the list have their earlier files (and `.arcmeta`
    // sidecars) and per-item state rows removed cleanly, inside the Protocol folder only.
    let outputs_state_key = format!("list_outputs:{}", block.name);
    let mut prior_outputs = match load_recorded_outputs(run.state, &block.name) {
        Ok(parsed) => parsed,
        Err(err) => {
            return Err(fail_early(
                run,
                progress,
                err,
                Some(list_info),
                condition_info,
            ));
        }
    };
    let mut next_outputs: std::collections::BTreeMap<String, RecordedItemOutputs> =
        std::collections::BTreeMap::new();
    let mut active_run_files: Vec<String> = Vec::new();
    let mut pending_not_found_cleanups: Vec<(String, Vec<RecordedOutput>, Vec<String>)> =
        Vec::new();
    let mut pending_moved_files: Vec<(String, RecordedOutput)> = Vec::new();
    let mut pending_moved_hashes: Vec<(String, RecordedHashedOutput)> = Vec::new();
    let mut removed_any_output = false;
    // Snapshots taken before each item starts so an all-`not_found` fault can restore
    // earlier inner steps' overwritten files/folders and per-item state rows untouched.
    let mut all_nf_saved_files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut all_nf_saved_dirs: Vec<(String, std::path::PathBuf)> = Vec::new();
    let mut all_nf_backup_root: Option<crate::engine::AnswerDir> = None;
    let mut all_nf_absent_files: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    let mut all_nf_created_outputs: Vec<RecordedOutput> = Vec::new();
    let mut all_nf_saved_states: Vec<(String, Option<crate::state::StepState>)> = Vec::new();
    let mut all_nf_seen_files: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    let static_roots = static_output_roots(inner_steps);

    for (idx, ((item, filled_steps), declared_writes)) in items
        .iter()
        .zip(filled_all.iter())
        .zip(filled_writes.iter())
        .enumerate()
    {
        let rec_key = super::step_run::item_state_key(&block.name, &item.key, run.scrubber);
        let item_step_keys: Vec<String> = filled_steps
            .iter()
            .map(|f| super::step_run::item_state_key(&f.name, &item.key, run.scrubber))
            .collect();
        let mut scrubbed_values: IndexMap<String, serde_json::Value> = item
            .values
            .iter()
            .map(|(k, v)| {
                let mut cloned = v.clone();
                run.scrubber.scrub_json_values(&mut cloned);
                (k.clone(), cloned)
            })
            .collect();
        let to_entry_values =
            |vals: &IndexMap<String, serde_json::Value>| -> serde_json::Map<String, serde_json::Value> {
                vals.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
            };
        let scrubbed_key = run.scrubber.scrub(&item.key);

        if pipeline_timed_out.is_none()
            && let Some(pt) = run.pipeline_timeout
        {
            let elapsed = run.pipeline_start.elapsed();
            if elapsed >= pt {
                pipeline_timed_out = Some(Error::PipelineTimeout {
                    step: block.name.clone(),
                    elapsed_sec: elapsed.as_secs_f64(),
                });
            }
        }
        if pipeline_timed_out.is_some() {
            if let Some(prev) = prior_outputs.remove(&rec_key) {
                next_outputs.insert(rec_key, prev);
            }
            counts.not_run += 1;
            item_entries.push(ItemEntry {
                key: scrubbed_key.clone(),
                values: to_entry_values(&scrubbed_values),
                outcome: "not_run".to_string(),
                message: None,
                steps: Vec::new(),
            });
            item_states.push(ItemState {
                key: scrubbed_key,
                values: scrubbed_values,
                outcome: "not_run".to_string(),
                failed_step: None,
                message: None,
                attempts: 0,
                asked_at: None,
                files: Vec::new(),
            });
            continue;
        }

        // Snapshot pre-existing files/folders and per-item state rows before this item
        // starts while all items so far could still end in `all_not_found`.
        if counts.done == 0 && counts.failed == 0 {
            for sk in &item_step_keys {
                match run.state.get_step_state(sk) {
                    Ok(prev) => all_nf_saved_states.push((sk.clone(), prev)),
                    Err(err) => {
                        return Err(fail_early(
                            run,
                            progress,
                            err,
                            Some(list_info),
                            condition_info,
                        ));
                    }
                }
            }
            for (rel, _) in declared_writes {
                for cand in [rel.clone(), format!("{rel}.arcmeta")] {
                    if !all_nf_seen_files.insert(cand.clone()) {
                        continue;
                    }
                    let full = run.dir.join(&cand);
                    match std::fs::symlink_metadata(&full) {
                        Ok(m) if m.is_file() => match std::fs::read(&full) {
                            Ok(bytes) => all_nf_saved_files.push((cand, bytes)),
                            Err(e) => {
                                let err = Error::BlockFailed {
                                    step: block.name.clone(),
                                    reason: format!(
                                        "block '{}': could not back up '{}' before running: {e}",
                                        block.name, cand
                                    ),
                                };
                                return Err(fail_early(
                                    run,
                                    progress,
                                    err,
                                    Some(list_info),
                                    condition_info,
                                ));
                            }
                        },
                        Ok(m) if m.is_dir() => {
                            let backup_dir = match all_nf_backup_root.as_ref() {
                                Some(d) => d.path().to_path_buf(),
                                None => match crate::engine::AnswerDir::new() {
                                    Some(d) => {
                                        #[cfg(unix)]
                                        if let Err(e) = std::fs::set_permissions(
                                            d.path(),
                                            std::os::unix::fs::PermissionsExt::from_mode(0o700),
                                        ) {
                                            let err = Error::BlockFailed {
                                                step: block.name.clone(),
                                                reason: format!(
                                                    "block '{}': could not tighten backup folder permissions: {e}",
                                                    block.name
                                                ),
                                            };
                                            return Err(fail_early(
                                                run,
                                                progress,
                                                err,
                                                Some(list_info),
                                                condition_info,
                                            ));
                                        }
                                        let p = d.path().to_path_buf();
                                        all_nf_backup_root = Some(d);
                                        p
                                    }
                                    None => {
                                        let err = Error::BlockFailed {
                                            step: block.name.clone(),
                                            reason: format!(
                                                "block '{}': could not create private backup folder",
                                                block.name
                                            ),
                                        };
                                        return Err(fail_early(
                                            run,
                                            progress,
                                            err,
                                            Some(list_info),
                                            condition_info,
                                        ));
                                    }
                                },
                            };
                            let dst = backup_dir.join(format!("dir_{}", all_nf_saved_dirs.len()));
                            if let Err(e) = copy_dir_tree(&full, &dst) {
                                let err = Error::BlockFailed {
                                    step: block.name.clone(),
                                    reason: format!(
                                        "block '{}': could not back up folder '{}' before running: {e}",
                                        block.name, cand
                                    ),
                                };
                                return Err(fail_early(
                                    run,
                                    progress,
                                    err,
                                    Some(list_info),
                                    condition_info,
                                ));
                            }
                            all_nf_saved_dirs.push((cand, dst));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            all_nf_absent_files.insert(cand);
                        }
                        Ok(_) => {}
                        Err(e) => {
                            let err = Error::BlockFailed {
                                step: block.name.clone(),
                                reason: format!(
                                    "block '{}': could not inspect '{}' before running: {e}",
                                    block.name, cand
                                ),
                            };
                            return Err(fail_early(
                                run,
                                progress,
                                err,
                                Some(list_info),
                                condition_info,
                            ));
                        }
                    }
                }
            }
        }

        // Track any previously recorded directory output for this item that already
        // differs on disk before this run touches it (for example a user placed a file
        // inside it between runs), so re-running a step inside that folder never adopts
        // pre-existing user changes as arc-owned and eligible for deletion.
        let mut prior_dirty_dirs: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        if let Some(prev) = prior_outputs.get(&rec_key) {
            for rec in &prev.files {
                if matches!(rec.kind, RecordedKind::Dir) {
                    let full = run.dir.join(&rec.path);
                    if std::fs::symlink_metadata(&full).is_ok()
                        && hash_dir_for_cleanup(&full).as_deref() != Some(rec.hash.as_str())
                    {
                        prior_dirty_dirs.insert(rec.path.clone());
                    }
                }
            }
            if !prev.file_hashes.is_empty() {
                for (rel, _) in declared_writes {
                    let norm = crate::manifest::normalize_declared_path(rel);
                    let marker = crate::state::content_hash(norm.as_bytes());
                    if let Some(h) = prev.file_hashes.iter().find(|e| e.path_hash == marker)
                        && matches!(h.kind, RecordedKind::Dir)
                    {
                        let full = run.dir.join(&norm);
                        if std::fs::symlink_metadata(&full).is_ok()
                            && hash_dir_for_cleanup(&full).as_deref() != Some(h.hash.as_str())
                        {
                            prior_dirty_dirs.insert(norm);
                        }
                    }
                }
            }
        }

        let saved_env = progress.env_map.clone();
        let saved_captured = progress.captured_hashes.clone();
        for (k, v) in crate::block::item_env(item) {
            progress.env_map.insert(k, v);
        }

        let mut this_item_steps: Vec<ItemStep> = Vec::with_capacity(filled_steps.len());
        let mut item_files: Vec<super::step_run::ProducedFile> = Vec::new();
        let mut owned_item_files: Vec<super::step_run::ProducedFile> = Vec::new();
        let mut this_item_file_hashes: Vec<(String, Vec<(String, String)>)> = Vec::new();
        let mut this_item_skipped_keys: Vec<(String, String)> = Vec::new();
        let mut item_failed_step: Option<String> = None;
        let mut item_not_found = false;
        let mut item_message: Option<String> = None;
        let mut item_asked_at: Option<String> = None;
        let mut item_ran_a_step = false;

        for (step_idx, filled) in filled_steps.iter().enumerate() {
            let mut step_res = run.run_item_step(filled, item, &list.not_found, progress);
            if step_res.entry.attempts > 0 {
                item_ran_a_step = true;
            }
            if step_res.asked {
                item_asked_at = Some(contract::now_iso());
            }
            let non_sidecar_hashes: Vec<(String, String)> = step_res
                .files
                .as_slice()
                .iter()
                .filter(|f| !f.is_sidecar)
                .map(|f| (f.path.clone(), f.hash.clone()))
                .collect();
            if let Some(ref mut cr) = step_res.child_run {
                for check in &mut cr.flagged_checks {
                    check.item = Some(match &check.item {
                        Some(inner) => format!("{scrubbed_key}/{inner}"),
                        None => scrubbed_key.clone(),
                    });
                }
                step_res.entry.child_run = Some(cr.clone());
            }
            if let Some(agg) = inner_aggs.get_mut(&filled.name) {
                if step_res.entry.attempts > 0 {
                    agg.ran += 1;
                    agg.attempts = agg.attempts.saturating_add(step_res.entry.attempts);
                    if non_sidecar_hashes.is_empty() {
                        agg.has_non_file_outputs = true;
                    }
                    if step_res.entry.state == "success" {
                        let missing =
                            super::step_run::missing_item_declared_produces(filled, run.dir);
                        if !missing.is_empty() {
                            agg.missing_produces.push((scrubbed_key.clone(), missing));
                        }
                    }
                } else if step_res.entry.state == "skipped" {
                    agg.skipped += 1;
                    if non_sidecar_hashes.is_empty() {
                        agg.has_non_file_outputs = true;
                    }
                    this_item_skipped_keys.push((
                        filled.name.clone(),
                        super::step_run::item_state_key(&filled.name, &item.key, run.scrubber),
                    ));
                }
                if agg.first_start.is_none() {
                    agg.first_start = step_res.entry.start_sec;
                }
                if let Some(dur) = step_res.entry.duration_sec {
                    agg.total_duration += dur;
                }
                if !non_sidecar_hashes.is_empty() {
                    this_item_file_hashes.push((filled.name.clone(), non_sidecar_hashes));
                }
                for pack in step_res.packs {
                    if !agg.packs.iter().any(|p| p.pack_id == pack.pack_id) {
                        agg.packs.push(pack);
                    }
                }
                if let Some(cr) = step_res.child_run {
                    match agg.child_run.as_mut() {
                        Some(existing) => {
                            existing.checks.passed += cr.checks.passed;
                            existing.checks.warned += cr.checks.warned;
                            existing.checks.failed += cr.checks.failed;
                            existing.checks.not_run += cr.checks.not_run;
                            existing.flagged_checks.extend(cr.flagged_checks);
                            if cr.outcome != "success" && existing.outcome == "success" {
                                existing.run_id = cr.run_id;
                                existing.log_path = cr.log_path;
                                existing.protocol = cr.protocol;
                                existing.protocol_name = cr.protocol_name;
                                existing.revision = cr.revision;
                                existing.source_hash = cr.source_hash;
                                existing.outcome = cr.outcome;
                                existing.failed_step = cr.failed_step;
                            }
                        }
                        None => agg.child_run = Some(cr),
                    }
                }
                if let Some(ref err) = step_res.error {
                    if step_res.not_found {
                        agg.not_found += 1;
                        if agg.first_not_found_error.is_none() {
                            agg.first_not_found_error = Some(step_error_text(err, run.scrubber));
                        }
                    } else if matches!(err, Error::PipelineTimeout { .. })
                        && step_res.entry.attempts == 0
                    {
                        // Step never started before the pipeline deadline fired.
                    } else {
                        agg.failed += 1;
                        if agg.first_error.is_none() {
                            agg.first_error = Some(step_error_text(err, run.scrubber));
                        }
                    }
                }
            }
            let step_ran = step_res.entry.attempts > 0;
            let step_succeeded = step_res.error.is_none();
            owned_item_files.extend(step_res.files.owned_slice().iter().cloned());
            item_files.extend(step_res.files.into_vec());
            this_item_steps.push(step_res.entry);

            // Checkpoint in-flight directory outputs between inner steps when an
            // all-`not_found` rollback is already impossible, so a kill during a later
            // inner step (such as a stalled fetch) never leaves a rewritten folder
            // looking user-edited on the next run. Also re-hash clean prior recorded
            // folders that an earlier inner step just wrote inside (before a later step
            // declares that outer folder).
            if step_ran
                && step_succeeded
                && step_idx + 1 < filled_steps.len()
                && (counts.done > 0 || counts.failed > 0 || list.not_found.is_empty())
                && !owned_item_files.is_empty()
            {
                let overlapped_prior_dirs = prior_outputs
                    .get(&rec_key)
                    .map(|prev| {
                        rehashed_overlapped_prior_dirs(
                            run.dir,
                            prev,
                            &owned_item_files,
                            declared_writes,
                            &prior_dirty_dirs,
                        )
                    })
                    .unwrap_or_default();
                if owned_item_files.iter().any(|f| f.is_dir) || !overlapped_prior_dirs.is_empty() {
                    let same_path = |a: &str, b: &str| {
                        a == b
                            || (a.eq_ignore_ascii_case(b)
                                && same_file_on_disk(&run.dir.join(a), &run.dir.join(b)))
                    };
                    let mut in_flight_recs: Vec<RecordedOutput> = owned_item_files
                        .iter()
                        .map(|f| {
                            let hash = if f.is_dir {
                                hash_dir_for_cleanup(&run.dir.join(&f.path))
                                    .unwrap_or_else(|| f.hash.clone())
                            } else {
                                String::new()
                            };
                            RecordedOutput {
                                path: crate::manifest::normalize_declared_path(&f.path),
                                kind: if f.is_dir {
                                    RecordedKind::Dir
                                } else {
                                    RecordedKind::File
                                },
                                hash,
                            }
                        })
                        .collect();
                    for rec in overlapped_prior_dirs {
                        if !in_flight_recs.iter().any(|e| same_path(&e.path, &rec.path)) {
                            in_flight_recs.push(rec);
                        }
                    }
                    persist_list_outputs_checkpoint(
                        run.state,
                        &outputs_state_key,
                        &next_outputs,
                        &prior_outputs,
                        &pending_not_found_cleanups,
                        &pending_moved_files,
                        &pending_moved_hashes,
                        Some(InFlightCheckpoint {
                            item_key: &rec_key,
                            recs: &in_flight_recs,
                            step_keys: &item_step_keys,
                            prior_dirty_dirs: &prior_dirty_dirs,
                            dir: run.dir,
                        }),
                        run.scrubber,
                    );
                }
            }

            if let Some(err) = step_res.error {
                if step_res.not_found {
                    item_not_found = true;
                    item_message = Some(concise_item_error(&err, run.scrubber));
                } else if matches!(err, Error::PipelineTimeout { .. }) {
                    pipeline_timed_out = Some(err);
                } else {
                    let msg = concise_item_error(&err, run.scrubber);
                    item_failed_step = Some(filled.name.clone());
                    item_message = Some(msg.clone());
                    if first_failure.is_none() {
                        first_failure =
                            Some(format!("{} ({}: {})", scrubbed_key, filled.name, msg));
                    }
                }
                break;
            }
        }

        progress.env_map = saved_env;
        progress.captured_hashes = saved_captured;

        // Re-hash any owned directory outputs now that all inner steps of this item have
        // finished, so files written into that folder by a later step of the same item are
        // covered by the recorded folder hash (including `.arcmeta` sidecars and symlinks).
        for f in &mut owned_item_files {
            if f.is_dir
                && let Some(fresh) = hash_dir_for_cleanup(&run.dir.join(&f.path))
            {
                f.hash = fresh;
            }
        }

        // Re-scrub values in case child runs forwarded new secrets mid-item.
        for val in scrubbed_values.values_mut() {
            run.scrubber.scrub_json_values(val);
        }
        let scrubbed_key = run.scrubber.scrub(&item.key);
        let item_message = item_message.map(|m| run.scrubber.scrub(&m));

        let max_step_attempts = this_item_steps
            .iter()
            .map(|s| s.attempts)
            .max()
            .unwrap_or(0);
        let to_recorded = |f: &super::step_run::ProducedFile| RecordedOutput {
            path: crate::manifest::normalize_declared_path(&f.path),
            kind: if f.is_dir {
                RecordedKind::Dir
            } else {
                RecordedKind::File
            },
            hash: if f.is_dir {
                f.hash.clone()
            } else {
                String::new()
            },
        };
        let same_recorded_path = |a: &str, b: &str| {
            a == b
                || (a.eq_ignore_ascii_case(b)
                    && same_file_on_disk(&run.dir.join(a), &run.dir.join(b)))
        };
        let is_prior_dirty_dir = |path: &str| {
            prior_dirty_dirs.contains(path)
                || prior_dirty_dirs.iter().any(|d| same_recorded_path(d, path))
        };
        let merge_recorded = |target: &mut RecordedItemOutputs,
                              files: &[super::step_run::ProducedFile],
                              step_keys: &[String]| {
            for f in files {
                let rec = to_recorded(f);
                let is_dirty_dir =
                    matches!(rec.kind, RecordedKind::Dir) && is_prior_dirty_dir(&rec.path);
                // Never persist a path containing a declared secret (raw or
                // `path_safe`-encoded) into `_arcform_state`; record a hash marker
                // instead so `not_found`, moves, and removals can verify ownership.
                if run.scrubber.path_contains_secret(&rec.path) {
                    let marker = crate::state::content_hash(rec.path.as_bytes());
                    let entry = RecordedHashedOutput {
                        path_hash: marker,
                        kind: rec.kind,
                        hash: rec.hash,
                    };
                    if let Some(existing) = target
                        .file_hashes
                        .iter_mut()
                        .find(|e| e.path_hash == entry.path_hash)
                    {
                        if !is_dirty_dir {
                            *existing = entry;
                        }
                    } else if !is_dirty_dir {
                        target.file_hashes.push(entry);
                    }
                } else if let Some(existing) = target
                    .files
                    .iter_mut()
                    .find(|e| same_recorded_path(&e.path, &rec.path))
                {
                    if !is_dirty_dir {
                        *existing = rec;
                    }
                } else if !is_dirty_dir {
                    target.files.push(rec);
                }
            }
            for sk in step_keys {
                if !target.step_keys.contains(sk) {
                    target.step_keys.push(sk.clone());
                }
            }
        };
        let apply_refreshed_prior_dirs =
            |target: &mut RecordedItemOutputs, refreshed: &[RecordedOutput]| {
                for rec in refreshed {
                    if run.scrubber.path_contains_secret(&rec.path) {
                        let marker = crate::state::content_hash(rec.path.as_bytes());
                        if let Some(existing) = target
                            .file_hashes
                            .iter_mut()
                            .find(|e| e.path_hash == marker)
                        {
                            existing.hash = rec.hash.clone();
                        }
                    } else if let Some(existing) = target
                        .files
                        .iter_mut()
                        .find(|e| same_recorded_path(&e.path, &rec.path))
                    {
                        existing.hash = rec.hash.clone();
                    }
                }
            };
        let (outcome, attempts) = if pipeline_timed_out.is_some()
            && item_failed_step.is_none()
            && !item_not_found
        {
            let mut merged = prior_outputs.remove(&rec_key).unwrap_or_default();
            let refreshed_prior_dirs = rehashed_overlapped_prior_dirs(
                run.dir,
                &merged,
                &owned_item_files,
                declared_writes,
                &prior_dirty_dirs,
            );
            apply_refreshed_prior_dirs(&mut merged, &refreshed_prior_dirs);
            merge_recorded(&mut merged, &owned_item_files, &item_step_keys);
            for f in &item_files {
                active_run_files.push(crate::manifest::normalize_declared_path(&f.path));
            }
            if !merged.files.is_empty()
                || !merged.file_hashes.is_empty()
                || !merged.step_keys.is_empty()
            {
                next_outputs.insert(rec_key, merged);
            }
            for (step_name, files) in this_item_file_hashes {
                if let Some(agg) = inner_aggs.get_mut(&step_name) {
                    agg.item_file_hashes.push((scrubbed_key.clone(), files));
                }
            }
            for (step_name, sk) in this_item_skipped_keys {
                if let Some(agg) = inner_aggs.get_mut(&step_name) {
                    agg.skipped_state_keys.push(sk);
                }
            }
            counts.not_run += 1;
            ("not_run", max_step_attempts)
        } else if item_not_found {
            // Defer deletion until after the item loop so an all-`not_found` fault
            // restores earlier steps' outputs and preserves the last good outputs and state.
            let mut files_to_clean: Vec<RecordedOutput> = Vec::new();
            let mut keys_to_clear: Vec<String> = Vec::new();
            let mut refreshed_prior_dirs: Vec<RecordedOutput> = Vec::new();
            if let Some(prev) = prior_outputs.remove(&rec_key) {
                refreshed_prior_dirs = rehashed_overlapped_prior_dirs(
                    run.dir,
                    &prev,
                    &owned_item_files,
                    declared_writes,
                    &prior_dirty_dirs,
                );
                files_to_clean.extend(prev.files);
                keys_to_clear.extend(prev.step_keys);
                if !prev.file_hashes.is_empty() {
                    for (rel, _) in declared_writes {
                        for cand in [rel.clone(), format!("{rel}.arcmeta")] {
                            let norm = crate::manifest::normalize_declared_path(&cand);
                            let marker = crate::state::content_hash(norm.as_bytes());
                            if let Some(h) = prev.file_hashes.iter().find(|e| e.path_hash == marker)
                                && !files_to_clean.iter().any(|e| e.path == norm)
                            {
                                files_to_clean.push(RecordedOutput {
                                    path: norm,
                                    kind: h.kind,
                                    hash: h.hash.clone(),
                                });
                            }
                        }
                    }
                }
            }
            for rec in refreshed_prior_dirs {
                if let Some(existing) = files_to_clean
                    .iter_mut()
                    .find(|e| same_recorded_path(&e.path, &rec.path))
                {
                    existing.hash = rec.hash;
                }
            }
            for f in &owned_item_files {
                let rec = to_recorded(f);
                if all_nf_absent_files.contains(&rec.path)
                    && !all_nf_created_outputs.iter().any(|e| e.path == rec.path)
                {
                    all_nf_created_outputs.push(rec.clone());
                }
                let is_dirty_dir =
                    matches!(rec.kind, RecordedKind::Dir) && is_prior_dirty_dir(&rec.path);
                if let Some(existing) = files_to_clean
                    .iter_mut()
                    .find(|e| same_recorded_path(&e.path, &rec.path))
                {
                    if !is_dirty_dir {
                        *existing = rec;
                    }
                } else if !is_dirty_dir {
                    files_to_clean.push(rec);
                }
            }
            for sk in &item_step_keys {
                if !keys_to_clear.contains(sk) {
                    keys_to_clear.push(sk.clone());
                }
            }
            pending_not_found_cleanups.push((rec_key, files_to_clean, keys_to_clear));
            counts.not_found += 1;
            ("not_found", max_step_attempts)
        } else if item_failed_step.is_some() {
            let mut merged = prior_outputs.remove(&rec_key).unwrap_or_default();
            let refreshed_prior_dirs = rehashed_overlapped_prior_dirs(
                run.dir,
                &merged,
                &owned_item_files,
                declared_writes,
                &prior_dirty_dirs,
            );
            apply_refreshed_prior_dirs(&mut merged, &refreshed_prior_dirs);
            merge_recorded(&mut merged, &owned_item_files, &item_step_keys);
            for f in &item_files {
                active_run_files.push(crate::manifest::normalize_declared_path(&f.path));
            }
            if !merged.files.is_empty()
                || !merged.file_hashes.is_empty()
                || !merged.step_keys.is_empty()
            {
                next_outputs.insert(rec_key, merged);
            }
            for (step_name, files) in this_item_file_hashes {
                if let Some(agg) = inner_aggs.get_mut(&step_name) {
                    agg.item_file_hashes.push((scrubbed_key.clone(), files));
                }
            }
            for (step_name, sk) in this_item_skipped_keys {
                if let Some(agg) = inner_aggs.get_mut(&step_name) {
                    agg.skipped_state_keys.push(sk);
                }
            }
            counts.failed += 1;
            ("failed", max_step_attempts)
        } else {
            let current_exact: Vec<String> = item_files
                .iter()
                .map(|f| crate::manifest::normalize_declared_path(&f.path))
                .collect();
            for p in &current_exact {
                active_run_files.push(p.clone());
            }
            let mut rec = RecordedItemOutputs::default();
            let prev_opt = prior_outputs.remove(&rec_key);
            if let Some(ref prev) = prev_opt
                && !prior_dirty_dirs.is_empty()
            {
                // Carry forward the earlier recorded hash only for dirty directories that
                // this item still produces as a directory in `owned_item_files`, so
                // succeeding never adopts pre-existing user files while moved or kind-swapped
                // dirty folders still go through `pending_moved_*` and surface refusals.
                let matching_owned_dir = |old_path: &str| -> Option<String> {
                    owned_item_files.iter().find_map(|f| {
                        if !f.is_dir {
                            return None;
                        }
                        let cur = crate::manifest::normalize_declared_path(&f.path);
                        let same = cur == old_path
                            || (cur.eq_ignore_ascii_case(old_path)
                                && same_file_on_disk(&run.dir.join(&cur), &run.dir.join(old_path)));
                        same.then_some(cur)
                    })
                };
                for old in &prev.files {
                    if matches!(old.kind, RecordedKind::Dir)
                        && prior_dirty_dirs.contains(&old.path)
                        && let Some(cur_path) = matching_owned_dir(&old.path)
                    {
                        if run.scrubber.path_contains_secret(&cur_path) {
                            let marker = crate::state::content_hash(cur_path.as_bytes());
                            if !rec.file_hashes.iter().any(|e| e.path_hash == marker) {
                                rec.file_hashes.push(RecordedHashedOutput {
                                    path_hash: marker,
                                    kind: RecordedKind::Dir,
                                    hash: old.hash.clone(),
                                });
                            }
                        } else if !rec.files.iter().any(|e| e.path == cur_path) {
                            rec.files.push(RecordedOutput {
                                path: cur_path,
                                kind: RecordedKind::Dir,
                                hash: old.hash.clone(),
                            });
                        }
                    }
                }
                for dirty_path in &prior_dirty_dirs {
                    let marker = crate::state::content_hash(dirty_path.as_bytes());
                    if let Some(old_h) = prev
                        .file_hashes
                        .iter()
                        .find(|h| h.path_hash == marker && matches!(h.kind, RecordedKind::Dir))
                        && let Some(cur_path) = matching_owned_dir(dirty_path)
                    {
                        let cur_marker = crate::state::content_hash(cur_path.as_bytes());
                        if !rec.file_hashes.iter().any(|e| e.path_hash == cur_marker) {
                            rec.file_hashes.push(RecordedHashedOutput {
                                path_hash: cur_marker,
                                kind: RecordedKind::Dir,
                                hash: old_h.hash.clone(),
                            });
                        }
                    }
                }
            }
            merge_recorded(&mut rec, &owned_item_files, &item_step_keys);
            if let Some(prev) = prev_opt {
                for old in prev.files {
                    let still_current = current_exact
                        .iter()
                        .any(|cur| paths_refer_to_same_or_overlap(run.dir, &old.path, cur));
                    if !still_current {
                        pending_moved_files.push((rec_key.clone(), old));
                    }
                }
                for old_h in prev.file_hashes {
                    let still_current = rec
                        .file_hashes
                        .iter()
                        .any(|cur| cur.path_hash == old_h.path_hash);
                    if !still_current {
                        pending_moved_hashes.push((rec_key.clone(), old_h));
                    }
                }
            }
            next_outputs.insert(rec_key, rec);
            for (step_name, files) in this_item_file_hashes {
                if let Some(agg) = inner_aggs.get_mut(&step_name) {
                    agg.item_file_hashes.push((scrubbed_key.clone(), files));
                }
            }
            for (step_name, sk) in this_item_skipped_keys {
                if let Some(agg) = inner_aggs.get_mut(&step_name) {
                    agg.skipped_state_keys.push(sk);
                }
            }
            counts.done += 1;
            ("done", max_step_attempts)
        };

        let item_state_files: Vec<(String, String)> = item_files
            .into_iter()
            .filter(|f| !f.is_sidecar)
            .map(|f| (f.path, f.hash))
            .collect();
        item_entries.push(ItemEntry {
            key: scrubbed_key.clone(),
            values: to_entry_values(&scrubbed_values),
            outcome: outcome.to_string(),
            message: item_message.clone(),
            steps: this_item_steps,
        });
        item_states.push(ItemState {
            key: scrubbed_key.clone(),
            values: scrubbed_values,
            outcome: outcome.to_string(),
            failed_step: item_failed_step,
            message: item_message,
            attempts,
            asked_at: item_asked_at,
            files: item_state_files,
        });

        if outcome != "not_run" {
            run.stream
                .item(&block.name, &scrubbed_key, outcome, idx + 1, total);
        }

        // Persist a checkpoint of `list_outputs:<block>` after each item once an
        // all-`not_found` fault is no longer possible, so a crash or Ctrl-C part-way
        // through the list never leaves folders arc already rewrote looking like
        // user-edited folders on the next run. Untouched items and uncleaned moved or
        // `not_found` outputs stay in the checkpoint until end-of-block cleanup removes them.
        if (counts.done > 0 || counts.failed > 0 || list.not_found.is_empty())
            && item_ran_a_step
            && outcome != "not_run"
        {
            persist_list_outputs_checkpoint(
                run.state,
                &outputs_state_key,
                &next_outputs,
                &prior_outputs,
                &pending_not_found_cleanups,
                &pending_moved_files,
                &pending_moved_hashes,
                None,
                run.scrubber,
            );
        }

        if pipeline_timed_out.is_none()
            && idx + 1 < total
            && item_ran_a_step
            && let Some(pause) = list.pause_sec
            && pause > 0.0
            && let Ok(delay) = Duration::try_from_secs_f64(pause)
        {
            if run
                .pipeline_timeout
                .is_some_and(|limit| outlasts(run.pipeline_start.elapsed(), delay, limit))
            {
                pipeline_timed_out = Some(Error::PipelineTimeout {
                    step: block.name.clone(),
                    elapsed_sec: run.pipeline_start.elapsed().as_secs_f64(),
                });
            } else {
                std::thread::sleep(delay);
            }
        }
    }

    // Determine whether every item returned `not_found` before carrying out any deferred
    // file/state cleanup or recording inner step summaries: an all-`not_found` fault
    // restores any files overwritten by earlier inner steps and preserves the last good
    // outputs, state rows, and `list_outputs` record untouched.
    let all_not_found = pipeline_timed_out.is_none()
        && counts.failed == 0
        && counts.done == 0
        && counts.not_found == total;

    let mut inner_state_err: Option<Error> = None;
    let mut all_nf_restore_errors: Vec<String> = Vec::new();
    if all_not_found {
        // Attempt every restoration action independently (files, folders, newly created
        // output removals, and prior per-item state rows) so one failure never leaves
        // remaining outputs or state rows unrestored, and surface all accumulated errors
        // on the `all_not_found` block error.
        for (rel, bytes) in all_nf_saved_files {
            if let Some(parent_rel) = Path::new(&rel)
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
            {
                match escapes_root_via_symlink(run.dir, &parent_rel.to_string_lossy(), false) {
                    Ok(false) => {}
                    Ok(true) => {
                        all_nf_restore_errors.push(format!(
                            "refusing to restore '{rel}': parent escapes the Protocol's folder"
                        ));
                        continue;
                    }
                    Err(e) => {
                        all_nf_restore_errors
                            .push(format!("could not verify parent of '{rel}': {e}"));
                        continue;
                    }
                }
            }
            let full = run.dir.join(&rel);
            if std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_file())
                && std::fs::read(&full).is_ok_and(|cur| cur == bytes)
            {
                continue;
            }
            if let Some(parent) = full.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                all_nf_restore_errors.push(format!("could not restore parent of '{rel}': {e}"));
                continue;
            }
            if let Ok(meta) = std::fs::symlink_metadata(&full) {
                if meta.file_type().is_symlink() {
                    if let Err(e) = std::fs::remove_file(&full) {
                        all_nf_restore_errors
                            .push(format!("could not unlink symlink at '{rel}': {e}"));
                        continue;
                    }
                } else if meta.is_dir()
                    && let Err(e) = std::fs::remove_dir_all(&full)
                {
                    all_nf_restore_errors
                        .push(format!("could not replace directory at '{rel}': {e}"));
                    continue;
                }
            }
            if let Err(e) = std::fs::write(&full, bytes) {
                all_nf_restore_errors.push(format!("could not restore '{rel}': {e}"));
            }
        }
        for (rel, backup_src) in all_nf_saved_dirs {
            if let Some(parent_rel) = Path::new(&rel)
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
            {
                match escapes_root_via_symlink(run.dir, &parent_rel.to_string_lossy(), false) {
                    Ok(false) => {}
                    Ok(true) => {
                        all_nf_restore_errors.push(format!(
                            "refusing to restore folder '{rel}': parent escapes the Protocol's folder"
                        ));
                        continue;
                    }
                    Err(e) => {
                        all_nf_restore_errors
                            .push(format!("could not verify parent of folder '{rel}': {e}"));
                        continue;
                    }
                }
            }
            let full = run.dir.join(&rel);
            if dir_trees_equal(&backup_src, &full) {
                continue;
            }
            match std::fs::symlink_metadata(&full) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    if let Err(e) = std::fs::remove_file(&full) {
                        all_nf_restore_errors
                            .push(format!("could not unlink symlink at '{rel}': {e}"));
                        continue;
                    }
                }
                Ok(meta) if meta.is_dir() => {
                    if let Err(e) = std::fs::remove_dir_all(&full) {
                        all_nf_restore_errors
                            .push(format!("could not replace faulted folder '{rel}': {e}"));
                        continue;
                    }
                }
                Ok(_) => {
                    if let Err(e) = std::fs::remove_file(&full) {
                        all_nf_restore_errors
                            .push(format!("could not replace faulted entry '{rel}': {e}"));
                        continue;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    all_nf_restore_errors
                        .push(format!("could not inspect faulted folder '{rel}': {e}"));
                    continue;
                }
            }
            if let Err(e) = copy_dir_tree(&backup_src, &full) {
                all_nf_restore_errors.push(format!("could not restore folder '{rel}': {e}"));
            }
        }
        let mut created_sorted = all_nf_created_outputs;
        created_sorted.sort_by_key(|r| {
            let norm = crate::manifest::normalize_declared_path(&r.path);
            (
                matches!(r.kind, RecordedKind::File),
                norm.split('/').count(),
                norm.len(),
            )
        });
        for rec in created_sorted {
            if let Err(e) =
                remove_recorded_output(run.dir, &block.name, &rec.path, rec.kind, &rec.hash)
            {
                all_nf_restore_errors.push(step_error_text(&e, run.scrubber));
            }
        }
        for (sk, prev) in all_nf_saved_states {
            let res = match prev {
                Some(row) => run.state.record_step(
                    &sk,
                    RanWith {
                        sql_hash: &row.sql_hash,
                        artifact_hash: &row.artifact_hash,
                        pack_hash: &row.pack_hash,
                        param_hash: &row.param_hash,
                        remote_state: &row.remote_state,
                        input_hash: &row.input_hash,
                    },
                    row.status,
                ),
                None => run.state.clear_step_state(&sk).map(|_| ()),
            };
            if let Err(e) = res {
                all_nf_restore_errors.push(format!("could not restore state '{sk}': {e}"));
            }
        }
    } else {
        // Protect every path owned by a surviving item in this run, a declared `inputs:`
        // entry, or a step outside this block before deleting any recorded path.
        // Outside steps keep their declared case and `AssetKind` so files a list wrote
        // inside an outside step's declared `Directory` are still cleaned up when their
        // item leaves, while an outside step's exact file or directory (including uppercase
        // names on case-sensitive volumes) is preserved.
        let mut protected_overlap: Vec<String> =
            normalized_inputs.iter().map(|(_, p)| p.clone()).collect();
        let mut protected_outside: Vec<(String, AssetKind)> = Vec::new();
        for (step_name, sa) in &run.asset_graph.steps {
            if run.manifest.block_of(step_name).map(|b| b.name.as_str())
                == Some(block.name.as_str())
            {
                continue;
            }
            for p in &sa.produces {
                let kind = sa
                    .declared_kind
                    .get(p)
                    .copied()
                    .unwrap_or_else(|| crate::asset_kind::default_kind_for_declared_name(p));
                if matches!(kind, AssetKind::File | AssetKind::Directory) {
                    if let Some(spellings) = sa.declared_case.get(p)
                        && !spellings.is_empty()
                    {
                        for raw in spellings {
                            protected_outside
                                .push((crate::manifest::normalize_declared_path(raw), kind));
                        }
                    } else {
                        protected_outside.push((
                            crate::manifest::normalize_declared_path(sa.as_written(p)),
                            kind,
                        ));
                    }
                }
            }
        }
        protected_overlap.extend(progress.list_active_files.iter().cloned());
        protected_overlap.extend(active_run_files.iter().cloned());
        let mut protected_hashes: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        for rec in next_outputs.values() {
            for f in &rec.files {
                protected_overlap.push(crate::manifest::normalize_declared_path(&f.path));
            }
            for h in &rec.file_hashes {
                protected_hashes.insert(h.path_hash.clone());
            }
        }
        let active_step_keys: std::collections::BTreeSet<String> = next_outputs
            .values()
            .flat_map(|r| r.step_keys.iter().cloned())
            .collect();

        let cleanup_res = (|| -> Result<()> {
            // Protect concrete paths (and secret-path hash markers) recorded by other
            // list blocks so moving an item from one list block into another sharing a
            // folder does not delete the other list block's newly written output.
            for other_block in run.manifest.blocks() {
                if other_block.name == block.name {
                    continue;
                }
                for rec in load_recorded_outputs(run.state, &other_block.name)?.values() {
                    for f in &rec.files {
                        protected_overlap.push(crate::manifest::normalize_declared_path(&f.path));
                    }
                    for h in &rec.file_hashes {
                        protected_hashes.insert(h.path_hash.clone());
                    }
                }
            }
            let is_protected = |rel: &str, rec_kind: RecordedKind| {
                let norm = crate::manifest::normalize_declared_path(rel);
                if protected_overlap
                    .iter()
                    .any(|owned| paths_refer_to_same_or_overlap(run.dir, &norm, owned))
                    || protected_hashes.contains(&crate::state::content_hash(norm.as_bytes()))
                {
                    return true;
                }
                let is_strict_parent = |parent: &str, child: &str| {
                    child.len() > parent.len()
                        && child.starts_with(parent)
                        && child.as_bytes()[parent.len()] == b'/'
                };
                protected_outside
                    .iter()
                    .any(|(owned, owned_kind)| match rec_kind {
                        RecordedKind::File => filesystem_writes_clash(
                            run.dir,
                            &norm,
                            AssetKind::File,
                            owned,
                            *owned_kind,
                        ),
                        RecordedKind::Dir => {
                            let child_of_outside_dir = *owned_kind == AssetKind::Directory
                                && (is_strict_parent(owned, &norm)
                                    || (norm.len() > owned.len()
                                        && norm.as_bytes()[owned.len()] == b'/'
                                        && norm[..owned.len()].eq_ignore_ascii_case(owned)
                                        && same_file_on_disk(
                                            &run.dir.join(&norm[..owned.len()]),
                                            &run.dir.join(owned),
                                        )));
                            paths_refer_to_same_or_overlap(run.dir, &norm, owned)
                                && !child_of_outside_dir
                        }
                    })
            };
            let retain_output = |target: &mut RecordedItemOutputs, rec: RecordedOutput| {
                retain_recorded_output(target, rec, run.scrubber);
            };
            let retain_entry =
                |next: &mut std::collections::BTreeMap<String, RecordedItemOutputs>,
                 key: &str,
                 rec: &RecordedOutput,
                 hashed: Option<&RecordedHashedOutput>| {
                    let entry = next.entry(key.to_string()).or_default();
                    if let Some(old_h) = hashed {
                        if !entry
                            .file_hashes
                            .iter()
                            .any(|e| e.path_hash == old_h.path_hash)
                        {
                            entry.file_hashes.push(old_h.clone());
                        }
                    } else {
                        retain_output(entry, rec.clone());
                    }
                };
            // Gather every candidate output to delete across `not_found`, moved, and
            // dropped items so all directories are verified and removed before any child
            // files, and any child file inside a refused directory stays untouched.
            let mut candidates: Vec<(String, RecordedOutput, Option<RecordedHashedOutput>)> =
                Vec::new();
            let mut pending_key_clears: Vec<(String, String)> = Vec::new();
            let mut pending_hashed: Vec<(String, RecordedHashedOutput)> = Vec::new();
            for (nf_key, files, step_keys) in &pending_not_found_cleanups {
                for rec in files {
                    candidates.push((nf_key.clone(), rec.clone(), None));
                }
                for sk in step_keys {
                    pending_key_clears.push((nf_key.clone(), sk.clone()));
                }
            }
            for (moved_key, old) in &pending_moved_files {
                candidates.push((moved_key.clone(), old.clone(), None));
            }
            pending_hashed.extend(pending_moved_hashes.iter().cloned());
            if pipeline_timed_out.is_none() && counts.failed == 0 {
                for (old_key, old) in prior_outputs {
                    for rec in old.files {
                        candidates.push((old_key.clone(), rec, None));
                    }
                    for old_h in old.file_hashes {
                        pending_hashed.push((old_key.clone(), old_h));
                    }
                    for sk in old.step_keys {
                        pending_key_clears.push((old_key.clone(), sk));
                    }
                }
            } else {
                for (old_key, old) in prior_outputs {
                    next_outputs.entry(old_key).or_insert(old);
                }
            }
            if !pending_hashed.is_empty() {
                let all_markers: Vec<RecordedHashedOutput> =
                    pending_hashed.iter().map(|(_, h)| h.clone()).collect();
                let resolved = resolve_hashed_outputs(run.dir, &static_roots, &all_markers);
                for rec in resolved {
                    let marker = crate::state::content_hash(rec.path.as_bytes());
                    for (owner_key, old_h) in &pending_hashed {
                        if old_h.path_hash == marker {
                            candidates.push((owner_key.clone(), rec.clone(), Some(old_h.clone())));
                        }
                    }
                }
            }

            let is_inside_refused_dir = |rel: &str, refused_dirs: &[String]| {
                let norm = crate::manifest::normalize_declared_path(rel);
                refused_dirs.iter().any(|dir_rel| {
                    norm.len() > dir_rel.len()
                        && norm.as_bytes()[dir_rel.len()] == b'/'
                        && (norm.starts_with(dir_rel.as_str())
                            || (norm[..dir_rel.len()].eq_ignore_ascii_case(dir_rel)
                                && same_file_on_disk(
                                    &run.dir.join(&norm[..dir_rel.len()]),
                                    &run.dir.join(dir_rel),
                                )))
                })
            };

            // Remove folders before files, and outer folders before nested inner folders,
            // so removing an inner folder or child file never alters a recorded outer
            // folder's hash before the outer folder is verified and removed.
            candidates.sort_by_key(|(_, rec, _)| {
                let norm = crate::manifest::normalize_declared_path(&rec.path);
                (
                    matches!(rec.kind, RecordedKind::File),
                    norm.split('/').count(),
                    norm.len(),
                )
            });

            let mut first_cleanup_err: Option<Error> = None;
            let mut refused_dirs: Vec<String> = Vec::new();
            for (owner_key, rec, hashed) in &candidates {
                if is_protected(&rec.path, rec.kind) {
                    continue;
                }
                if is_inside_refused_dir(&rec.path, &refused_dirs) {
                    retain_entry(&mut next_outputs, owner_key, rec, hashed.as_ref());
                    continue;
                }
                match remove_recorded_output(run.dir, &block.name, &rec.path, rec.kind, &rec.hash) {
                    Ok(true) => removed_any_output = true,
                    Ok(false) => {}
                    Err(err) => {
                        if first_cleanup_err.is_none() {
                            first_cleanup_err = Some(err);
                        }
                        if matches!(rec.kind, RecordedKind::Dir) {
                            refused_dirs.push(crate::manifest::normalize_declared_path(&rec.path));
                        }
                        retain_entry(&mut next_outputs, owner_key, rec, hashed.as_ref());
                    }
                }
            }
            for (owner_key, sk) in pending_key_clears {
                if !active_step_keys.contains(sk.as_str()) {
                    match run.state.clear_step_state(&sk) {
                        Ok(true) => removed_any_output = true,
                        Ok(false) => {}
                        Err(err) => {
                            if first_cleanup_err.is_none() {
                                first_cleanup_err = Some(err);
                            }
                            let entry = next_outputs.entry(owner_key).or_default();
                            if !entry.step_keys.contains(&sk) {
                                entry.step_keys.push(sk);
                            }
                        }
                    }
                }
            }
            let json = serde_json::to_string(&next_outputs).map_err(|e| {
                Error::StateBackend(format!(
                    "block '{}': could not serialize recorded item outputs: {e}",
                    block.name
                ))
            })?;
            run.state.record_step(
                &outputs_state_key,
                RanWith {
                    sql_hash: "list:outputs",
                    artifact_hash: &json,
                    ..RanWith::default()
                },
                StepStatus::Success,
            )?;
            if let Some(err) = first_cleanup_err {
                return Err(err);
            }
            Ok(())
        })();
        if let Err(err) = cleanup_res {
            inner_state_err = Some(run.scrubber.scrub_error(err));
        }
        progress.list_active_files.extend(active_run_files);
        for tbl in written_tables.keys() {
            progress
                .list_active_tables
                .push((block.name.clone(), tbl.clone()));
        }
    }

    // Record summary outcomes and state rows for each inner step.
    let leaves = run.manifest.leaves();
    for inner in inner_steps {
        let agg = inner_aggs.get(&inner.name).expect("seeded for each inner");
        if !agg.missing_produces.is_empty() {
            let msg = if agg.missing_produces.len() == 1 {
                let (item_key, paths) = &agg.missing_produces[0];
                format!(
                    "step '{}' succeeded for item '{}' but does not appear to have produced: {}",
                    inner.name,
                    item_key,
                    paths.join(", ")
                )
            } else {
                let shown: Vec<&str> = agg
                    .missing_produces
                    .iter()
                    .take(3)
                    .map(|(k, _)| k.as_str())
                    .collect();
                let more = agg.missing_produces.len().saturating_sub(shown.len());
                let items_list = if more > 0 {
                    format!("{}, and {more} more", shown.join(", "))
                } else {
                    shown.join(", ")
                };
                let (first_key, first_paths) = &agg.missing_produces[0];
                format!(
                    "step '{}' succeeded for {} items ({items_list}) but does not appear to \
                     have produced declared outputs (e.g. item '{first_key}': {})",
                    inner.name,
                    agg.missing_produces.len(),
                    first_paths.join(", ")
                )
            };
            terminal::eprintln_warning_scrubbed(msg, run.scrubber);
        }
        let step_failed_all_not_found = all_not_found && agg.not_found > 0;
        let interrupted_by_timeout = pipeline_timed_out.is_some() && agg.ran > 0;
        // An inner step that neither ran nor genuinely skipped via preconditions (for
        // example never reached because an earlier inner step failed for every item or
        // the pipeline timed out before it) is not recorded as skipped.
        if agg.ran == 0 && agg.skipped == 0 && agg.failed == 0 && !step_failed_all_not_found {
            continue;
        }
        let mut state_str = if agg.failed > 0 || step_failed_all_not_found || interrupted_by_timeout
        {
            "failed"
        } else if agg.ran > 0 {
            "success"
        } else {
            "skipped"
        };
        let mut step_error = agg.first_error.clone().or_else(|| {
            step_failed_all_not_found
                .then(|| agg.first_not_found_error.clone())
                .flatten()
        });
        // Record a summary state row under the inner step's plain name whenever its
        // per-item outputs changed, so downstream steps compared by `last_run_at` notice
        // changes and skip when nothing changed. Also catch up when an inner step ends
        // "skipped" but a per-item Success row is newer than the plain summary row (or
        // the summary row is missing) after an earlier partial failure or timeout.
        let mut summary_caught_up = false;
        if !all_not_found && (state_str == "success" || state_str == "skipped") {
            let mut summary_buf = String::new();
            for (k, files) in &agg.item_file_hashes {
                summary_buf.push_str(k);
                summary_buf.push(':');
                for (p, h) in files {
                    summary_buf.push_str(p);
                    summary_buf.push('=');
                    summary_buf.push_str(h);
                    summary_buf.push(';');
                }
                summary_buf.push('\n');
            }
            let summary_hash = crate::state::content_hash(summary_buf.as_bytes());
            let persist_res = (|| -> Result<bool> {
                let prior_state = run.state.get_step_state(&inner.name)?;
                let prior_same = !agg.has_non_file_outputs
                    && !agg.item_file_hashes.is_empty()
                    && prior_state.as_ref().is_some_and(|prev| {
                        prev.status == StepStatus::Success && prev.artifact_hash == summary_hash
                    });
                if state_str == "skipped" {
                    if prior_same && !removed_any_output {
                        return Ok(false);
                    }
                    let summary_ts = prior_state
                        .filter(|s| s.status == StepStatus::Success)
                        .map(|s| s.last_run_at);
                    let mut behind = removed_any_output;
                    for key in &agg.skipped_state_keys {
                        if let Some(prev) = run.state.get_step_state(key)?
                            && prev.status == StepStatus::Success
                            && summary_ts
                                .as_deref()
                                .is_none_or(|sum_ts| prev.last_run_at.as_str() > sum_ts)
                        {
                            behind = true;
                            break;
                        }
                    }
                    if behind {
                        run.state.record_step(
                            &inner.name,
                            RanWith {
                                sql_hash: "list:inner",
                                artifact_hash: &summary_hash,
                                ..RanWith::default()
                            },
                            StepStatus::Success,
                        )?;
                    }
                    return Ok(behind);
                }
                if !prior_same || removed_any_output || run.force {
                    run.state.record_step(
                        &inner.name,
                        RanWith {
                            sql_hash: "list:inner",
                            artifact_hash: &summary_hash,
                            ..RanWith::default()
                        },
                        StepStatus::Success,
                    )?;
                }
                Ok(false)
            })();
            match persist_res {
                Ok(caught_up) => summary_caught_up = caught_up,
                Err(err) => {
                    let err = run.scrubber.scrub_error(err);
                    state_str = "failed";
                    step_error = Some(step_error_text(&err, run.scrubber));
                    if inner_state_err.is_none() {
                        inner_state_err = Some(err);
                    }
                }
            }
        }
        if agg.ran > 0 {
            progress.executed += 1;
            if state_str == "success" {
                progress.succeeded += 1;
                progress.live_stale.extend(downstream_for_step(
                    &inner.name,
                    &leaves,
                    run.dir,
                    run.asset_graph,
                ));
            }
        } else if state_str == "skipped" {
            progress.skipped += 1;
            if summary_caught_up {
                progress.live_stale.extend(downstream_for_step(
                    &inner.name,
                    &leaves,
                    run.dir,
                    run.asset_graph,
                ));
            }
        }
        run.stream.step(&inner.name, state_str);
        progress.step_outcomes.insert(
            inner.name.clone(),
            StepOutcome {
                state: state_str.to_string(),
                attempts: agg.attempts,
                skip_reason: None,
                error: step_error,
                start_sec: agg.first_start,
                duration_sec: (agg.ran > 0).then_some(agg.total_duration),
                report: None,
                check: None,
                measure: None,
                packs: agg.packs.clone(),
                child_run: agg.child_run.clone(),
                block_info: None,
                notes: Vec::new(),
            },
        );
    }

    // Write `<block>_items` whether the block succeeded or failed.
    if let Err(err) = crate::block_tables::write_items_table(run.db_path, block, &item_states) {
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
                block_info: Some(BlockInfo {
                    condition: condition_info,
                    list: Some(list_info),
                    counts: Some(counts),
                    items: item_entries,
                    tries: Vec::new(),
                }),
                notes: block_notes,
            },
        );
        return Err(err);
    }

    progress.live_stale.extend(downstream_for_step(
        &block.name,
        &leaves,
        run.dir,
        run.asset_graph,
    ));

    let block_info = Some(BlockInfo {
        condition: condition_info,
        list: Some(list_info),
        counts: Some(counts),
        items: item_entries,
        tries: Vec::new(),
    });

    if let Some(err) = pipeline_timed_out {
        let err = run.scrubber.scrub_error(err);
        let mut outcome_err = step_error_text(&err, run.scrubber);
        if let Some(cleanup_err) = inner_state_err {
            let cleanup_msg = step_error_text(&cleanup_err, run.scrubber);
            terminal::eprintln_warning_scrubbed(
                format!("block '{}': cleanup error: {cleanup_msg}", block.name),
                run.scrubber,
            );
            outcome_err.push_str(&format!("; cleanup error: {cleanup_msg}"));
        }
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
                error: Some(outcome_err),
                start_sec: Some(start_sec),
                duration_sec: Some(elapsed.as_secs_f64()),
                report: None,
                check: None,
                measure: None,
                packs: Vec::new(),
                child_run: None,
                block_info,
                notes: block_notes,
            },
        );
        return Err(err);
    }

    if counts.failed > 0 {
        let mut first = first_failure.unwrap_or_default();
        if let Some(cleanup_err) = inner_state_err {
            let cleanup_msg = step_error_text(&cleanup_err, run.scrubber);
            terminal::eprintln_warning_scrubbed(
                format!("block '{}': cleanup error: {cleanup_msg}", block.name),
                run.scrubber,
            );
            if first.is_empty() {
                first = format!("cleanup error: {cleanup_msg}");
            } else {
                first.push_str(&format!("; cleanup error: {cleanup_msg}"));
            }
        }
        let err = run.scrubber.scrub_error(Error::ItemsFailed {
            block: block.name.clone(),
            failed: counts.failed,
            total,
            first,
        });
        let elapsed = block_start.elapsed();
        let detail = run
            .stdout_style
            .dimmed(format!("({} of {total} failed)", counts.failed));
        println!(
            "{}",
            terminal::format_verb_line(
                run.stdout_style,
                VerbTone::Fail,
                "Failed",
                &block.name,
                Some(&detail),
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
                block_info,
                notes: block_notes,
            },
        );
        return Err(err);
    }

    if counts.done == 0 && counts.not_found == total {
        let mut reason = format!(
            "block '{}': none of the {total} items was found",
            block.name
        );
        if !all_nf_restore_errors.is_empty() {
            reason.push_str(&format!(
                " (rollback errors: {})",
                all_nf_restore_errors.join("; ")
            ));
        }
        let err = run.scrubber.scrub_error(Error::BlockFailed {
            step: block.name.clone(),
            reason,
        });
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
                block_info,
                notes: block_notes,
            },
        );
        return Err(err);
    }

    if let Some(err) = inner_state_err {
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
                block_info,
                notes: block_notes,
            },
        );
        return Err(err);
    }

    // Record the block's state row (for every list block, conditional or plain) using a
    // content hash over `<block>_items` including `attempts` (excluding only wall-clock
    // `asked_at`, which is handled separately for downstream readers that select it).
    let items_hash = {
        let snapshot: Vec<_> = item_states
            .iter()
            .map(|it| {
                serde_json::json!({
                    "key": &it.key,
                    "values": &it.values,
                    "outcome": &it.outcome,
                    "failed_step": &it.failed_step,
                    "message": &it.message,
                    "attempts": it.attempts,
                })
            })
            .collect();
        let bytes = serde_json::to_vec(&snapshot).unwrap_or_default();
        crate::state::content_hash(&bytes)
    };
    let block_sql_hash = if block.only_if.is_some() {
        CONDITION_YES
    } else {
        "list:done"
    };
    let block_prior_same = match run.state.get_step_state(&block.name) {
        Ok(prev) => prev.is_some_and(|prev| {
            prev.status == StepStatus::Success
                && prev.sql_hash == block_sql_hash
                && prev.artifact_hash == items_hash
        }),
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
                    block_info,
                    notes: block_notes,
                },
            );
            return Err(err);
        }
    };
    if (!block_prior_same || run.force)
        && let Err(err) = run.state.record_step(
            &block.name,
            RanWith {
                sql_hash: block_sql_hash,
                artifact_hash: &items_hash,
                ..RanWith::default()
            },
            StepStatus::Success,
        )
    {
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
                block_info,
                notes: block_notes,
            },
        );
        return Err(err);
    }
    // Even when stable columns and `attempts` did not change, any downstream reader of
    // `<block>_items` that selects `asked_at` or `*` (or is non-SQL) must rebuild when
    // `asked_at` was refreshed in this run.
    if block_prior_same && item_states.iter().any(|it| it.asked_at.is_some()) {
        let items_tbl = format!("{}_items", block.name).to_lowercase();
        let mut stale_readers: Vec<String> = Vec::new();
        for leaf in &leaves {
            if run.manifest.block_of(&leaf.name).map(|b| b.name.as_str())
                == Some(block.name.as_str())
            {
                continue;
            }
            let reads_items = run.asset_graph.steps.get(&leaf.name).is_some_and(|sa| {
                sa.reads.iter().any(|r| {
                    let lower = r.trim().to_lowercase();
                    let bare = lower.strip_prefix("main.").unwrap_or(&lower);
                    bare == items_tbl
                })
            });
            if !reads_items {
                continue;
            }
            let reads_asked_at = match leaf.sql_file() {
                Some(sql_path) => std::fs::read_to_string(run.effective_source_dir.join(sql_path))
                    .map(|text| sql_may_read_asked_at(&text))
                    .unwrap_or(true),
                None => true,
            };
            if reads_asked_at {
                stale_readers.push(leaf.name.clone());
            }
        }
        for reader in stale_readers {
            progress.forced_stale.insert(reader.clone());
            progress.forced_stale.extend(downstream_for_step(
                &reader,
                &leaves,
                run.dir,
                run.asset_graph,
            ));
        }
    }

    let elapsed = block_start.elapsed();
    let detail = run.stdout_style.dimmed(format!(
        "({total} {})",
        if total == 1 { "item" } else { "items" }
    ));
    println!(
        "{}",
        terminal::format_verb_line(
            run.stdout_style,
            VerbTone::Done,
            "Ran",
            &block.name,
            Some(&detail),
            Some(elapsed),
        )
    );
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
            block_info,
            notes: block_notes,
        },
    );
    Ok(())
}

/// Whether a recorded list output is a regular file or a directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum RecordedKind {
    File,
    Dir,
}

/// One plain (non-secret) output path recorded for an item of a `for_each` block.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RecordedOutput {
    path: String,
    kind: RecordedKind,
    /// For `Dir`: `hash_dir_for_cleanup` when arc wrote the directory. Empty for `File`.
    hash: String,
}

/// One secret-bearing output recorded only by the SHA-256 digest of its normalised path.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RecordedHashedOutput {
    path_hash: String,
    kind: RecordedKind,
    hash: String,
}

/// Files and per-item state keys arc recorded for one item of a `for_each` block, kept
/// in `_arcform_state` under `list_outputs:<block>` so a subsequent `not_found` answer or
/// item removal deletes only outputs arc itself wrote inside the Protocol folder.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
struct RecordedItemOutputs {
    files: Vec<RecordedOutput>,
    /// SHA-256 digests of normalised paths containing declared secrets (stored instead of
    /// raw paths so secrets never reach `_arcform_state`, while cleanup can still verify
    /// ownership before deleting).
    file_hashes: Vec<RecordedHashedOutput>,
    step_keys: Vec<String>,
}

/// Re-hash any previously recorded `Dir` output of this item (plain `files` or
/// `declared_writes`-matched `file_hashes`, excluding `prior_dirty_dirs`) that overlaps a
/// path written in `owned_item_files`, so stopping before a later step that declares the
/// outer folder never leaves a stale hash for a folder only arc modified.
fn rehashed_overlapped_prior_dirs(
    dir: &Path,
    prev: &RecordedItemOutputs,
    owned_item_files: &[super::step_run::ProducedFile],
    declared_writes: &[(String, AssetKind)],
    prior_dirty_dirs: &std::collections::BTreeSet<String>,
) -> Vec<RecordedOutput> {
    if owned_item_files.is_empty() {
        return Vec::new();
    }
    let same_path = |a: &str, b: &str| {
        a == b || (a.eq_ignore_ascii_case(b) && same_file_on_disk(&dir.join(a), &dir.join(b)))
    };
    let is_dirty_dir = |path: &str| {
        prior_dirty_dirs.contains(path) || prior_dirty_dirs.iter().any(|d| same_path(d, path))
    };
    let owned_norms: Vec<String> = owned_item_files
        .iter()
        .map(|f| crate::manifest::normalize_declared_path(&f.path))
        .collect();
    let mut refreshed: Vec<RecordedOutput> = Vec::new();
    let mut maybe_add = |dir_path: &str| {
        let norm = crate::manifest::normalize_declared_path(dir_path);
        if is_dirty_dir(&norm)
            || refreshed.iter().any(|e| same_path(&e.path, &norm))
            || !owned_norms
                .iter()
                .any(|o| paths_refer_to_same_or_overlap(dir, &norm, o))
        {
            return;
        }
        if let Some(fresh) = hash_dir_for_cleanup(&dir.join(&norm)) {
            refreshed.push(RecordedOutput {
                path: norm,
                kind: RecordedKind::Dir,
                hash: fresh,
            });
        }
    };
    for rec in &prev.files {
        if matches!(rec.kind, RecordedKind::Dir) {
            maybe_add(&rec.path);
        }
    }
    if !prev.file_hashes.is_empty() {
        for (rel, _) in declared_writes {
            let norm = crate::manifest::normalize_declared_path(rel);
            let marker = crate::state::content_hash(norm.as_bytes());
            if prev
                .file_hashes
                .iter()
                .any(|e| e.path_hash == marker && matches!(e.kind, RecordedKind::Dir))
            {
                maybe_add(&norm);
            }
        }
    }
    refreshed
}

/// In-flight item outputs merged into a mid-item `list_outputs:<block>` checkpoint.
struct InFlightCheckpoint<'a> {
    item_key: &'a str,
    recs: &'a [RecordedOutput],
    step_keys: &'a [String],
    prior_dirty_dirs: &'a std::collections::BTreeSet<String>,
    dir: &'a Path,
}

/// Persist a `list_outputs:<block>` checkpoint combining finished items, untouched prior
/// items, pending uncleaned outputs, and (optionally) the current in-flight item's
/// freshly hashed outputs while keeping pre-existing `prior_dirty_dirs` hashes intact.
#[allow(clippy::too_many_arguments)]
fn persist_list_outputs_checkpoint(
    state: &dyn crate::state::StateBackend,
    outputs_state_key: &str,
    next_outputs: &std::collections::BTreeMap<String, RecordedItemOutputs>,
    prior_outputs: &std::collections::BTreeMap<String, RecordedItemOutputs>,
    pending_not_found_cleanups: &[(String, Vec<RecordedOutput>, Vec<String>)],
    pending_moved_files: &[(String, RecordedOutput)],
    pending_moved_hashes: &[(String, RecordedHashedOutput)],
    in_flight: Option<InFlightCheckpoint<'_>>,
    scrubber: &crate::secrets::SecretScrubber,
) {
    let mut checkpoint = next_outputs.clone();
    for (old_key, old) in prior_outputs {
        checkpoint
            .entry(old_key.clone())
            .or_insert_with(|| old.clone());
    }
    if let Some(InFlightCheckpoint {
        item_key,
        recs,
        step_keys,
        prior_dirty_dirs,
        dir,
    }) = in_flight
    {
        let same_path = |a: &str, b: &str| {
            a == b || (a.eq_ignore_ascii_case(b) && same_file_on_disk(&dir.join(a), &dir.join(b)))
        };
        let is_dirty = |path: &str| {
            prior_dirty_dirs.contains(path) || prior_dirty_dirs.iter().any(|d| same_path(d, path))
        };
        let entry = checkpoint.entry(item_key.to_string()).or_default();
        for rec in recs {
            let dirty_dir = matches!(rec.kind, RecordedKind::Dir) && is_dirty(&rec.path);
            if scrubber.path_contains_secret(&rec.path) {
                let marker = crate::state::content_hash(rec.path.as_bytes());
                let h = RecordedHashedOutput {
                    path_hash: marker,
                    kind: rec.kind,
                    hash: rec.hash.clone(),
                };
                if let Some(existing) = entry
                    .file_hashes
                    .iter_mut()
                    .find(|e| e.path_hash == h.path_hash)
                {
                    if !dirty_dir {
                        *existing = h;
                    }
                } else if !dirty_dir {
                    entry.file_hashes.push(h);
                }
            } else if let Some(existing) = entry
                .files
                .iter_mut()
                .find(|e| same_path(&e.path, &rec.path))
            {
                if !dirty_dir {
                    *existing = rec.clone();
                }
            } else if !dirty_dir {
                entry.files.push(rec.clone());
            }
        }
        for sk in step_keys {
            if !entry.step_keys.contains(sk) {
                entry.step_keys.push(sk.clone());
            }
        }
    }
    for (nf_key, files, step_keys) in pending_not_found_cleanups {
        let entry = checkpoint.entry(nf_key.clone()).or_default();
        for rec in files {
            retain_recorded_output(entry, rec.clone(), scrubber);
        }
        for sk in step_keys {
            if !entry.step_keys.contains(sk) {
                entry.step_keys.push(sk.clone());
            }
        }
    }
    for (moved_key, old) in pending_moved_files {
        let entry = checkpoint.entry(moved_key.clone()).or_default();
        retain_recorded_output(entry, old.clone(), scrubber);
    }
    for (moved_key, old_h) in pending_moved_hashes {
        let entry = checkpoint.entry(moved_key.clone()).or_default();
        if !entry
            .file_hashes
            .iter()
            .any(|e| e.path_hash == old_h.path_hash)
        {
            entry.file_hashes.push(old_h.clone());
        }
    }
    if let Ok(json) = serde_json::to_string(&checkpoint) {
        let _ = state.record_step(
            outputs_state_key,
            RanWith {
                sql_hash: "list:outputs",
                artifact_hash: &json,
                ..RanWith::default()
            },
            StepStatus::Success,
        );
    }
}

/// Record `rec` into `target`, storing a path-hash marker instead of the plain path
/// whenever `rec.path` contains a declared secret.
fn retain_recorded_output(
    target: &mut RecordedItemOutputs,
    rec: RecordedOutput,
    scrubber: &crate::secrets::SecretScrubber,
) {
    if scrubber.path_contains_secret(&rec.path) {
        let marker = crate::state::content_hash(rec.path.as_bytes());
        if !target.file_hashes.iter().any(|e| e.path_hash == marker) {
            target.file_hashes.push(RecordedHashedOutput {
                path_hash: marker,
                kind: rec.kind,
                hash: rec.hash,
            });
        }
    } else if !target.files.iter().any(|e| e.path == rec.path) {
        target.files.push(rec);
    }
}

/// Recursively copy a directory tree (files, subdirectories, and symlinks recreated as
/// symlinks without following them) for lossless `all_not_found` backup and restoration.
fn copy_dir_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        let target = dst.join(entry.file_name());
        if meta.file_type().is_symlink() {
            let link_target = std::fs::read_link(&path)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(&link_target, &target)?;
            #[cfg(windows)]
            {
                if std::fs::metadata(&path).is_ok_and(|m| m.is_dir()) {
                    std::os::windows::fs::symlink_dir(&link_target, &target)?;
                } else {
                    std::os::windows::fs::symlink_file(&link_target, &target)?;
                }
            }
        } else if meta.is_dir() {
            copy_dir_tree(&path, &target)?;
        } else if meta.is_file() {
            std::fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

/// Whether two directory trees on disk have identical entries (names, kinds, file bytes,
/// and symlink targets) so unchanged folders are left untouched during `all_not_found`
/// rollback.
fn dir_trees_equal(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) else {
        return false;
    };
    if !ma.is_dir() || !mb.is_dir() {
        return false;
    }
    let read_map = |dir: &Path| -> Option<
        std::collections::BTreeMap<std::ffi::OsString, std::path::PathBuf>,
    > {
        let mut map = std::collections::BTreeMap::new();
        for entry in std::fs::read_dir(dir).ok()? {
            let entry = entry.ok()?;
            map.insert(entry.file_name(), entry.path());
        }
        Some(map)
    };
    let (Some(ea), Some(eb)) = (read_map(a), read_map(b)) else {
        return false;
    };
    if ea.len() != eb.len() {
        return false;
    }
    for (name, pa) in ea {
        let Some(pb) = eb.get(&name) else {
            return false;
        };
        let (Ok(m_a), Ok(m_b)) = (
            std::fs::symlink_metadata(&pa),
            std::fs::symlink_metadata(pb),
        ) else {
            return false;
        };
        if m_a.file_type().is_symlink() || m_b.file_type().is_symlink() {
            if !m_a.file_type().is_symlink() || !m_b.file_type().is_symlink() {
                return false;
            }
            if std::fs::read_link(&pa).ok() != std::fs::read_link(pb).ok() {
                return false;
            }
        } else if m_a.is_dir() && m_b.is_dir() {
            if !dir_trees_equal(&pa, pb) {
                return false;
            }
        } else if m_a.is_file() && m_b.is_file() {
            if std::fs::read(&pa).ok() != std::fs::read(pb).ok() {
                return false;
            }
        } else {
            return false;
        }
    }
    true
}

/// Whether two concrete filesystem writes clash: same path (or case-alias pointing to the
/// same file on disk), or a `File` at a strict ancestor of the other path. Allows writing
/// a file inside a `Directory` declared by another step, matching ordinary top-level rules.
fn filesystem_writes_clash(
    dir: &Path,
    a: &str,
    a_kind: AssetKind,
    b: &str,
    b_kind: AssetKind,
) -> bool {
    let same =
        a == b || (a.eq_ignore_ascii_case(b) && same_file_on_disk(&dir.join(a), &dir.join(b)));
    if same {
        return true;
    }
    let is_strict_parent = |parent: &str, child: &str| {
        child.len() > parent.len()
            && child.as_bytes()[parent.len()] == b'/'
            && (child.starts_with(parent)
                || (child[..parent.len()].eq_ignore_ascii_case(parent)
                    && same_file_on_disk(&dir.join(&child[..parent.len()]), &dir.join(parent))))
    };
    (a_kind == AssetKind::File && is_strict_parent(a, b))
        || (b_kind == AssetKind::File && is_strict_parent(b, a))
}

/// Decide from DuckDB's own `json_serialize_sql` parse whether a SQL file can expose the
/// `asked_at` column (including `SELECT *` and DuckDB `FROM <table>` queries, which
/// DuckDB serialises with a `STAR` node). Treats any statement DuckDB cannot parse into a
/// query tree as potentially reading `asked_at` (fail-safe).
fn sql_may_read_asked_at(sql: &str) -> bool {
    fn tree_exposes_asked_at(val: &serde_json::Value) -> bool {
        match val {
            serde_json::Value::Object(map) => {
                if map.get("class").and_then(serde_json::Value::as_str) == Some("STAR")
                    || map.get("type").and_then(serde_json::Value::as_str) == Some("STAR")
                {
                    return true;
                }
                if map.get("class").and_then(serde_json::Value::as_str) == Some("COLUMN_REF")
                    && let Some(names) = map
                        .get("column_names")
                        .and_then(serde_json::Value::as_array)
                    && names.iter().any(|n| {
                        n.as_str()
                            .is_some_and(|s| s.eq_ignore_ascii_case("asked_at"))
                    })
                {
                    return true;
                }
                map.values().any(tree_exposes_asked_at)
            }
            serde_json::Value::Array(arr) => arr.iter().any(tree_exposes_asked_at),
            _ => false,
        }
    }

    let check_query = |q: &str| -> Option<bool> {
        let tree = crate::record::duckdb_sql_tree(q)?;
        if tree.get("error") != Some(&serde_json::Value::Bool(false)) {
            return None;
        }
        let stmts = tree.get("statements")?.as_array()?;
        if stmts.is_empty() {
            return None;
        }
        Some(tree_exposes_asked_at(&tree))
    };

    if let Some(exposes) = check_query(sql) {
        return exposes;
    }

    // For DDL such as `CREATE OR REPLACE TABLE t AS <query>`, extract each statement's
    // query tail after the top-level `AS` keyword using sqlparser's tokenizer and pass
    // that query to DuckDB's `json_serialize_sql`.
    let dialect = sqlparser::dialect::DuckDbDialect {};
    let Ok(tokens) = sqlparser::tokenizer::Tokenizer::new(&dialect, sql).tokenize_with_location()
    else {
        return true;
    };
    let line_starts: Vec<usize> = std::iter::once(0)
        .chain(sql.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    let offset_of = |loc: sqlparser::tokenizer::Location| -> Option<usize> {
        let line_start = *line_starts.get(loc.line.checked_sub(1)? as usize)?;
        let mut idx = line_start;
        for _ in 1..loc.column {
            let ch = sql[idx..].chars().next()?;
            idx += ch.len_utf8();
        }
        Some(idx)
    };

    let mut depth: usize = 0;
    let mut stmts: Vec<Vec<&sqlparser::tokenizer::TokenWithSpan>> = vec![Vec::new()];
    for tok in &tokens {
        match &tok.token {
            sqlparser::tokenizer::Token::Whitespace(_) => continue,
            sqlparser::tokenizer::Token::LParen => {
                depth += 1;
                stmts.last_mut().unwrap().push(tok);
            }
            sqlparser::tokenizer::Token::RParen => {
                depth = depth.saturating_sub(1);
                stmts.last_mut().unwrap().push(tok);
            }
            sqlparser::tokenizer::Token::SemiColon if depth == 0 => {
                stmts.push(Vec::new());
            }
            _ => stmts.last_mut().unwrap().push(tok),
        }
    }

    let mut checked_any = false;
    for stmt in stmts {
        if stmt.is_empty() {
            continue;
        }
        let stmt_start = match offset_of(stmt[0].span.start) {
            Some(o) => o,
            None => return true,
        };
        let stmt_end = match offset_of(stmt.last().unwrap().span.end) {
            Some(o) => o,
            None => return true,
        };
        let stmt_text = &sql[stmt_start..stmt_end];
        if let Some(exposes) = check_query(stmt_text) {
            checked_any = true;
            if exposes {
                return true;
            }
            continue;
        }
        // Look for top-level `AS` in `CREATE ... AS <query>`.
        let mut d: usize = 0;
        let mut query_start: Option<usize> = None;
        for pair in stmt.windows(2) {
            match &pair[0].token {
                sqlparser::tokenizer::Token::LParen => d += 1,
                sqlparser::tokenizer::Token::RParen => d = d.saturating_sub(1),
                sqlparser::tokenizer::Token::Word(w)
                    if d == 0 && w.value.eq_ignore_ascii_case("AS") =>
                {
                    query_start = offset_of(pair[1].span.start);
                    break;
                }
                _ => {}
            }
        }
        let Some(qs) = query_start else {
            return true;
        };
        match check_query(&sql[qs..stmt_end]) {
            Some(true) => return true,
            Some(false) => checked_any = true,
            None => return true,
        }
    }
    !checked_any
}

/// Check whether `rel` under `root` resolves outside `root` through an existing symlinked
/// component (canonicalising the deepest existing ancestor and comparing against the
/// canonicalised `root`). When `stop_at_glob` is true (for `AssetKind::Pattern` paths),
/// stops before the first component carrying a glob wildcard (`*`, `?`, `[`); concrete
/// paths check every component including names containing `{`, `}`, or `]`.
fn escapes_root_via_symlink(root: &Path, rel: &str, stop_at_glob: bool) -> std::io::Result<bool> {
    let canon_root = std::fs::canonicalize(root)?;
    let norm = crate::manifest::normalize_declared_path(rel);
    let mut prefix = std::path::PathBuf::new();
    for comp in Path::new(&norm).components() {
        let s = comp.as_os_str().to_string_lossy();
        if stop_at_glob && s.contains(['*', '?', '[']) {
            break;
        }
        prefix.push(comp);
    }
    let mut cur = root.join(&prefix);
    loop {
        if std::fs::symlink_metadata(&cur).is_ok() {
            let canon = std::fs::canonicalize(&cur)?;
            return Ok(!canon.starts_with(&canon_root));
        }
        if cur == root {
            return Ok(false);
        }
        let Some(parent) = cur.parent() else {
            return Ok(false);
        };
        cur = parent.to_path_buf();
    }
}

/// Whether two filesystem paths refer to the exact same underlying entry (distinguishing
/// case-only aliases on case-insensitive volumes from two distinct files on case-sensitive
/// volumes).
fn same_file_on_disk(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) {
            return ma.dev() == mb.dev() && ma.ino() == mb.ino();
        }
        false
    }
    #[cfg(not(unix))]
    {
        if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            return ca == cb;
        }
        false
    }
}

/// Whether normalised paths `a` and `b` overlap exactly, or differ only in case while
/// pointing to the same underlying file on disk.
fn paths_refer_to_same_or_overlap(dir: &Path, a: &str, b: &str) -> bool {
    if crate::manifest::normalized_paths_overlap(a, b) {
        return true;
    }
    a.eq_ignore_ascii_case(b) && same_file_on_disk(&dir.join(a), &dir.join(b))
}

/// Static non-templated parent folders under which `inner_steps` may write files or
/// directories, used to resolve hashed secret-bearing paths on item removal or slug move.
fn static_output_roots(inner_steps: &[crate::manifest::Step]) -> Vec<String> {
    let mut roots: Vec<String> = Vec::new();
    let mut add_template = |tmpl: &str| {
        if crate::asset_kind::is_remote(tmpl) {
            return;
        }
        let norm = crate::manifest::normalize_declared_path(tmpl);
        let mut prefix = Vec::new();
        for comp in norm.split('/') {
            if comp.is_empty()
                || comp.contains("{{")
                || comp.contains("arcitem")
                || comp.contains(['*', '?', '[', ']', '{', '}'])
            {
                break;
            }
            prefix.push(comp);
        }
        let root = if prefix.is_empty() {
            ".".to_string()
        } else {
            prefix.join("/")
        };
        if !roots.contains(&root) {
            roots.push(root);
        }
    };
    for step in inner_steps {
        for p in &step.produces {
            add_template(p);
        }
        if let Some(op_ref) = &step.op
            && let Ok(stood) = crate::block::stand_in(step)
            && let Ok(assets) = crate::operator::assets_for(op_ref, stood.with.as_ref())
        {
            for p in &assets.produces {
                let kind = assets
                    .kinds
                    .get(p)
                    .copied()
                    .unwrap_or_else(|| crate::asset_kind::default_kind_for_declared_name(p));
                if matches!(
                    kind,
                    AssetKind::File | AssetKind::Directory | AssetKind::Pattern
                ) {
                    add_template(p);
                }
            }
        }
    }
    roots
}

/// Walk `roots` inside `dir` (without following symlinks) to resolve any secret-path hash
/// markers in `markers` back to their concrete relative paths on disk for removal.
fn resolve_hashed_outputs(
    dir: &Path,
    roots: &[String],
    markers: &[RecordedHashedOutput],
) -> Vec<RecordedOutput> {
    if markers.is_empty() {
        return Vec::new();
    }
    let marker_map: HashMap<&str, &RecordedHashedOutput> =
        markers.iter().map(|m| (m.path_hash.as_str(), m)).collect();
    let mut found: Vec<RecordedOutput> = Vec::new();
    let mut stack: Vec<std::path::PathBuf> = roots
        .iter()
        .map(|r| {
            if r == "." {
                dir.to_path_buf()
            } else {
                dir.join(r)
            }
        })
        .collect();
    while let Some(folder) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if let Ok(rel_path) = path.strip_prefix(dir) {
                let rel = crate::manifest::normalize_declared_path(&rel_path.to_string_lossy());
                let digest = crate::state::content_hash(rel.as_bytes());
                if let Some(m) = marker_map.get(digest.as_str())
                    && !found.iter().any(|e| e.path == rel)
                {
                    found.push(RecordedOutput {
                        path: rel,
                        kind: m.kind,
                        hash: m.hash.clone(),
                    });
                }
            }
            if meta.is_dir() {
                stack.push(path);
            }
        }
    }
    found
}

/// Load a list block's `list_outputs:<block>` record from `_arcform_state`, failing closed
/// on backend or deserialisation errors.
fn load_recorded_outputs(
    state: &dyn crate::state::StateBackend,
    block_name: &str,
) -> Result<std::collections::BTreeMap<String, RecordedItemOutputs>> {
    let key = format!("list_outputs:{block_name}");
    match state.get_step_state(&key)? {
        Some(row) => serde_json::from_str(&row.artifact_hash).map_err(|e| {
            Error::StateBackend(format!(
                "block '{block_name}': could not parse recorded item outputs: {e}"
            ))
        }),
        None => Ok(std::collections::BTreeMap::new()),
    }
}

/// Hash every entry inside `dir` (regular files including `.arcmeta`, symlinks by their
/// raw link target without following, subdirectories, and any other entry) so stale-folder
/// cleanup refuses to delete a directory if anything (even a `.arcmeta` file or symlink)
/// was added or modified after arc wrote it.
fn hash_dir_for_cleanup(dir: &Path) -> Option<String> {
    let mut entries: Vec<(char, String, String)> = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let read_dir = std::fs::read_dir(&current).ok()?;
        for entry in read_dir {
            let entry = entry.ok()?;
            let path = entry.path();
            let rel = path
                .strip_prefix(dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/");
            let file_type = entry.file_type().ok()?;
            if file_type.is_symlink() {
                let target = std::fs::read_link(&path).ok()?;
                entries.push((
                    'L',
                    rel,
                    crate::state::content_hash(target.to_string_lossy().as_bytes()),
                ));
            } else if file_type.is_dir() {
                entries.push(('D', rel, String::new()));
                stack.push(path);
            } else if file_type.is_file() {
                let bytes = std::fs::read(&path).ok()?;
                entries.push(('F', rel, crate::state::content_hash(&bytes)));
            } else {
                entries.push(('O', rel, String::new()));
            }
        }
    }
    entries.sort();
    let mut buf = String::new();
    for (kind, rel, hash) in &entries {
        buf.push(*kind);
        buf.push('\0');
        buf.push_str(rel);
        buf.push('\0');
        buf.push_str(hash);
        buf.push('\n');
    }
    Some(crate::state::content_hash(buf.as_bytes()))
}

/// Remove a single recorded item output strictly inside `dir`, verifying kind and (for
/// directories) matching `expected_hash` so user-added files or kind swaps are preserved
/// and reported rather than recursively deleted. Never follows symlinks or deletes outside
/// `dir`. Sidecars (`.arcmeta`) are tracked and passed in as their own `RecordedKind::File`
/// entries rather than deleted implicitly.
fn remove_recorded_output(
    dir: &Path,
    block_name: &str,
    rel: &str,
    kind: RecordedKind,
    expected_hash: &str,
) -> Result<bool> {
    if crate::block::leaves_the_folder(rel) {
        return Ok(false);
    }
    let norm = crate::manifest::normalize_declared_path(rel);
    if norm.is_empty() || crate::block::leaves_the_folder(&norm) {
        return Ok(false);
    }
    let fail = |msg: String| Error::BlockFailed {
        step: block_name.to_string(),
        reason: format!("block '{block_name}': {msg}"),
    };
    let canon_dir = std::fs::canonicalize(dir).map_err(|e| {
        fail(format!(
            "could not resolve Protocol folder {}: {e}",
            dir.display()
        ))
    })?;
    let target = dir.join(&norm);
    let meta = match std::fs::symlink_metadata(&target) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(fail(format!(
                "could not inspect stale output '{}': {e}",
                target.display()
            )));
        }
    };
    if meta.file_type().is_symlink() {
        return Ok(false);
    }
    let Some(parent) = target.parent() else {
        return Ok(false);
    };
    let canon_parent = std::fs::canonicalize(parent).map_err(|e| {
        fail(format!(
            "could not resolve parent folder of stale output '{}': {e}",
            target.display()
        ))
    })?;
    if !canon_parent.starts_with(&canon_dir) {
        return Ok(false);
    }
    let res = match kind {
        RecordedKind::File => {
            if meta.is_dir() {
                return Err(fail(format!(
                    "stale output '{norm}' was recorded as a file but is now a directory; \
                     refusing to remove"
                )));
            }
            if !meta.is_file() {
                return Ok(false);
            }
            std::fs::remove_file(&target)
        }
        RecordedKind::Dir => {
            if !meta.is_dir() {
                return Err(fail(format!(
                    "stale output '{norm}' was recorded as a directory but is no longer one; \
                     refusing to remove"
                )));
            }
            let canon_target = std::fs::canonicalize(&target).map_err(|e| {
                fail(format!(
                    "could not resolve stale folder '{}': {e}",
                    target.display()
                ))
            })?;
            if !canon_target.starts_with(&canon_dir) || canon_target == canon_dir {
                return Ok(false);
            }
            let current_hash = hash_dir_for_cleanup(&canon_target);
            if current_hash.as_deref() != Some(expected_hash) {
                return Err(fail(format!(
                    "stale folder '{norm}' has changed since arc wrote it; refusing to remove"
                )));
            }
            std::fs::remove_dir_all(&canon_target)
        }
    };
    match res {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(fail(format!(
            "could not remove stale output '{}': {e}",
            target.display()
        ))),
    }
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

    #[test]
    fn remove_recorded_output_and_load_recorded_outputs_report_block_errors() {
        let missing_dir = tempfile::tempdir().unwrap();
        let gone = missing_dir.path().join("does-not-exist");
        let err = remove_recorded_output(&gone, "fetch_all", "build/a.csv", RecordedKind::File, "")
            .unwrap_err();
        let Error::BlockFailed { step, reason } = err else {
            panic!("expected BlockFailed, got {err:?}");
        };
        assert_eq!(step, "fetch_all");
        assert!(reason.contains("block 'fetch_all'"), "{reason}");

        // A recorded file replaced by a directory must not be recursively deleted.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("build/a.csv")).unwrap();
        std::fs::write(dir.path().join("build/a.csv/user.txt"), "keep").unwrap();
        let err = remove_recorded_output(
            dir.path(),
            "fetch_all",
            "build/a.csv",
            RecordedKind::File,
            "",
        )
        .unwrap_err();
        assert!(matches!(err, Error::BlockFailed { .. }));
        assert!(dir.path().join("build/a.csv/user.txt").exists());

        // A recorded directory with a user-added file, `.arcmeta` sidecar, or symlink must
        // be preserved and reported.
        let d = dir.path().join("build/item_dir");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("arc.csv"), "a\n").unwrap();
        let orig_hash = hash_dir_for_cleanup(&d).unwrap();
        std::fs::write(d.join("user_extra.txt"), "do not delete").unwrap();
        let err = remove_recorded_output(
            dir.path(),
            "fetch_all",
            "build/item_dir",
            RecordedKind::Dir,
            &orig_hash,
        )
        .unwrap_err();
        assert!(matches!(err, Error::BlockFailed { .. }));
        assert!(d.join("user_extra.txt").exists());
        std::fs::remove_file(d.join("user_extra.txt")).unwrap();

        std::fs::write(d.join("arc.csv.arcmeta"), "{}").unwrap();
        let err = remove_recorded_output(
            dir.path(),
            "fetch_all",
            "build/item_dir",
            RecordedKind::Dir,
            &orig_hash,
        )
        .unwrap_err();
        assert!(matches!(err, Error::BlockFailed { .. }));
        std::fs::remove_file(d.join("arc.csv.arcmeta")).unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(d.join("arc.csv"), d.join("link.csv")).unwrap();
            let err = remove_recorded_output(
                dir.path(),
                "fetch_all",
                "build/item_dir",
                RecordedKind::Dir,
                &orig_hash,
            )
            .unwrap_err();
            assert!(matches!(err, Error::BlockFailed { .. }));
            std::fs::remove_file(d.join("link.csv")).unwrap();
        }

        // Once all added entries are gone and the hash matches, directory removal succeeds.
        assert!(
            remove_recorded_output(
                dir.path(),
                "fetch_all",
                "build/item_dir",
                RecordedKind::Dir,
                &orig_hash,
            )
            .unwrap()
        );
        assert!(!d.exists());

        let state = crate::state::mock::MockStateBackend::new();
        assert!(
            load_recorded_outputs(&state, "fetch_all")
                .unwrap()
                .is_empty()
        );
        state
            .record_step(
                "list_outputs:fetch_all",
                RanWith {
                    sql_hash: "list:outputs",
                    artifact_hash: "{not valid json",
                    ..RanWith::default()
                },
                StepStatus::Success,
            )
            .unwrap();
        let err = load_recorded_outputs(&state, "fetch_all").unwrap_err();
        assert!(
            matches!(err, Error::StateBackend(ref m) if m.contains("block 'fetch_all'")),
            "corrupt list_outputs must fail closed: {err:?}"
        );
    }

    #[test]
    fn list_table_query_over_bigquery_view_rewrites_and_records_note() {
        let manifest: Manifest = serde_yaml::from_str(
            r#"
name: bq_list_demo
connections:
  bq:
    type: bigquery
    database: demo-proj
steps:
  - name: items
    for_each: { table: bq.analytics.tickers_view, key: ticker }
    steps:
      - name: write_item
        command: 'echo "$ARC_ITEM_TICKER" > "build/$ARC_ITEM_TICKER_FILE.txt"'
        produces: ["build/{{ticker}}.txt"]
"#,
        )
        .unwrap();
        let query = crate::block::list_table_query("bq.analytics.tickers_view").unwrap();
        let bq_conns: std::collections::BTreeMap<String, &crate::connection::Connection> =
            std::collections::BTreeMap::from([("bq".to_string(), &manifest.connections["bq"])]);
        let catalogue = std::collections::BTreeMap::from([(
            ("bq".to_string(), "analytics".to_string()),
            vec![("tickers_view".to_string(), "VIEW".to_string())],
        )]);
        let (rewritten, notes) =
            crate::database::rewrite_bigquery_views(&query, &bq_conns, &catalogue);
        assert!(
            rewritten.contains("bigquery_query('bq'"),
            "quoted list_table_query over BigQuery view must rewrite: {rewritten}"
        );
        assert_eq!(notes.len(), 1, "rewrite must emit a note: {notes:?}");

        // Offline probe via `rewrite_bigquery_views_in_sql` records a note on `block_notes`.
        let dir = tempfile::tempdir().unwrap();
        let resolver = crate::secrets::SecretResolver::new(None, HashMap::new());
        let scrubber = crate::secrets::SecretScrubber::new(Vec::new());
        let needs =
            crate::connection::Needs::Only(std::collections::BTreeSet::from(["bq".to_string()]));
        let mut block_notes = Vec::new();
        let res = super::super::step_run::rewrite_bigquery_views_in_sql(
            &super::super::step_run::BqViewRewriteContext {
                manifest: &manifest,
                dir: dir.path(),
                secret_resolver: &resolver,
                scrubber: &scrubber,
                step_name: "items",
                timeout: None,
                offline: true,
            },
            Some(&needs),
            &query,
            &mut block_notes,
        )
        .unwrap();
        assert!(res.is_none());
        assert_eq!(
            block_notes.len(),
            1,
            "offline probe must record note: {block_notes:?}"
        );
        assert!(block_notes[0].contains("bq"), "{block_notes:?}");
    }
}
