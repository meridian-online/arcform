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
    // A check, measure, wait, or conditional block that reads `measures` or `measure_history`
    // and names a measure taken by earlier steps whose takers were all condition-skipped
    // must be skipped as `upstream_skipped` rather than silently reading an empty row.
    if assets.reads_measures {
        let sql_text = if let Some(cond) = check::question(step) {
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

/// Record that a block whose condition said yes failed before any of its steps ran.
fn fail_after_yes(
    run: &mut StepRun<'_>,
    block: &crate::manifest::Step,
    progress: &mut Progress,
    err: &Error,
    notes: Vec<String>,
    block_start: Instant,
    start_sec: f64,
) {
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
            error: Some(step_error_text(err, run.scrubber)),
            start_sec: Some(start_sec),
            duration_sec: Some(elapsed.as_secs_f64()),
            report: None,
            check: None,
            measure: None,
            packs: Vec::new(),
            child_run: None,
            block_info: condition_block_info(block.only_if.as_deref(), Some(true)),
            notes,
        },
    );
}

/// Ask the yes-or-no question `step` holds, a block's `only_if` or a wait's `query`, within
/// `limit`. `notes` takes what the run log notes about the step.
pub(super) fn ask_yes_or_no(
    run: &mut StepRun,
    step: &crate::manifest::Step,
    limit: Option<std::time::Duration>,
    progress: &Progress,
    notes: &mut Vec<String>,
) -> Result<bool> {
    let source = ProtocolSql::condition(step)
        .or_else(|| ProtocolSql::wait_query(step))
        .expect("the step asks a question");
    let sql_text = source.inline.as_deref().unwrap_or_default();
    check_again(run.extensions, run.engine, &source)?;
    let conn = run
        .session
        .for_inline_sql(run.manifest, sql_text, run.engine, run.extensions);
    run.session
        .sync_scrubber(run.scrubber, Some(run.stream), &mut None);
    let conn = conn?;
    let context = StepContext {
        manifest: run.manifest,
        engine: run.engine,
        resolver: run.secret_resolver,
        strip_env: run.all_declared_secret_vars,
        scrubber: run.scrubber,
    };
    let step_session = StepSqlSession::with_connection(step, conn, &context, run.extensions)?;
    let mut query = check::condition_query(run.manifest, step)?;
    let probe_start = Instant::now();
    if let Some(rewritten) = super::step_run::rewrite_bigquery_views_in_sql(
        &super::step_run::BqViewRewriteContext {
            manifest: run.manifest,
            dir: run.dir,
            secret_resolver: run.secret_resolver,
            scrubber: run.scrubber,
            step_name: &step.name,
            timeout: limit,
            offline: run.assets.offline || crate::local_assets::run_plan::offline_from_env(),
        },
        step_session.needs.as_ref(),
        &query.query.sql,
        notes,
    )? {
        query.query.sql = rewritten;
    }
    let remaining_timeout =
        super::step_run::remaining_after_probe(limit, probe_start.elapsed(), &step.name)?;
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
    check::run_condition(step, &query, &mut ctx, include_reserved).map_err(|e| {
        let e = crate::engine::scrub_error(e, extra.secrets_to_scrub);
        run.scrubber.scrub_error(e)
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
        resolve_deferred_list_cleanups_on_skip(run, &block.name, progress)?;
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
        let answer = ask_yes_or_no(run, block, step_timeout, progress, &mut block_notes);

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
            resolve_deferred_list_cleanups_on_skip(run, &block.name, progress)?;
            return Ok(());
        }

        // This conditional block answered yes, so any earlier list block's deferred
        // cleanup waiting on this block is cancelled (this block still owns those outputs).
        progress
            .deferred_list_cleanups
            .retain(|d| !d.waiting_on_blocks.iter().any(|b| b == &block.name));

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
                fail_after_yes(
                    run,
                    block,
                    progress,
                    &err,
                    block_notes,
                    block_start,
                    start_sec,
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
        // Before any step, so that a run which fails or is killed part-way still leaves word
        // that this block may have written over another's results.
        if let Err(err) =
            record_block_run(run.state, &block_started_state_key(&block.name), progress)
        {
            let err = run.scrubber.scrub_error(err);
            fail_after_yes(
                run,
                block,
                progress,
                &err,
                block_notes,
                block_start,
                start_sec,
            );
            return Err(err);
        }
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

    let recorded = run
        .state
        .record_step(
            &block.name,
            RanWith {
                sql_hash: CONDITION_YES,
                ..RanWith::default()
            },
            StepStatus::Success,
        )
        .and_then(|()| {
            record_block_run(run.state, &block_finished_state_key(&block.name), progress)
        });
    if let Err(err) = recorded {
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
    let conn = run
        .session
        .for_inline_sql(run.manifest, &query, run.engine, run.extensions);
    run.session
        .sync_scrubber(run.scrubber, Some(run.stream), &mut None);
    let conn = conn?;
    let context = StepContext {
        manifest: run.manifest,
        engine: run.engine,
        resolver: run.secret_resolver,
        strip_env: run.all_declared_secret_vars,
        scrubber: run.scrubber,
    };
    let step_session = StepSqlSession::with_connection(block, conn, &context, run.extensions)?;
    let extra = step_session.extra();
    if extra.prelude_sql.is_none() {
        return crate::block::read_list(block, run.dir, run.db_path, &run.manifest.inputs);
    }

    let step_timeout = run
        .pipeline_timeout
        .map(|pt| pt.saturating_sub(run.pipeline_start.elapsed()));
    let map_pipeline_timeout = |e: Error| -> Error {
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
    };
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
    )
    .map_err(&map_pipeline_timeout)?
    {
        query = rewritten;
    }
    let remaining_timeout =
        super::step_run::remaining_after_probe(step_timeout, probe_start.elapsed(), &block.name)
            .map_err(&map_pipeline_timeout)?;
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
            let e = map_pipeline_timeout(e);
            if matches!(e, Error::PipelineTimeout { .. }) {
                return e;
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
    // norm_lower -> (item_key, step_name, write_kind)
    let mut written_paths: HashMap<String, (String, String, AssetKind)> = HashMap::new();
    // strict ancestor dir norm_lower -> (item_key, step_name, child_path)
    let mut written_ancestors: HashMap<String, (String, String, String)> = HashMap::new();
    let mut written_tables: HashMap<String, (String, String)> = HashMap::new();
    let mut steps_writing_tables: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let own_items_table =
        crate::block::normalize_local_table_ident(&format!("{}_items", block.name));
    let all_items_tables: Vec<(String, String)> = run
        .manifest
        .blocks()
        .filter(|b| b.for_each.is_some())
        .map(|b| {
            (
                b.name.clone(),
                crate::block::normalize_local_table_ident(&format!("{}_items", b.name)),
            )
        })
        .collect();
    let list_source_file: Option<String> = list
        .file
        .as_deref()
        .map(crate::manifest::normalize_declared_path);
    let list_source_table: Option<String> = list
        .table
        .as_deref()
        .map(crate::block::normalize_local_table_ident);
    let step_writes_sidecar = |step_name: &str| {
        run.manifest
            .leaves()
            .into_iter()
            .find(|s| s.name == step_name)
            .and_then(|s| s.op.as_deref())
            .and_then(|op| crate::operator::resolve(op).ok())
            .is_some_and(|op| op.writes_sidecar())
    };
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
        let other_writes_sidecar = step_writes_sidecar(step_name);
        for p in &sa.produces {
            let kind = sa
                .declared_kind
                .get(p)
                .copied()
                .unwrap_or_else(|| crate::asset_kind::default_kind_for_declared_name(p));
            if matches!(kind, AssetKind::File | AssetKind::Directory) {
                let norm = crate::manifest::normalize_declared_path(sa.as_written(p));
                outside_file_producers.push((step_name.clone(), norm.clone(), kind));
                if other_writes_sidecar && kind == AssetKind::File {
                    outside_file_producers.push((
                        step_name.clone(),
                        format!("{norm}.arcmeta"),
                        AssetKind::File,
                    ));
                }
            } else if kind == AssetKind::Table {
                outside_table_producers.push((
                    step_name.clone(),
                    crate::block::outside_table_key(run.manifest, step_name, p),
                ));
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

    let mut preflight_resolver = PathResolver::new(run.dir);
    let mut active_other_index = ResolvedPathIndex::default();
    for active_other in progress
        .list_active_files
        .iter()
        .chain(progress.list_active_unowned_dirs.iter())
    {
        active_other_index.insert(&mut preflight_resolver, active_other);
    }

    // Preload each inner SQL/check file once, re-parsing and re-validating any SQL file
    // generated or rewritten after `AssetGraph::build`, and map each SQL-created table
    // (lowercased) to the inner step that produces it for stacked-table diagnostics.
    let has_any_sql_inner = inner_steps.iter().any(|s| s.sql_file().is_some());
    let mut raw_sql_files: HashMap<String, String> = HashMap::new();
    let mut runtime_step_assets: HashMap<String, crate::asset::StepAssets> = HashMap::new();
    let mut any_sql_changed_from_graph = false;
    for inner in inner_steps {
        if let Some(sql_file) = inner.sql_file()
            && let Ok(text) = std::fs::read_to_string(run.dir.join(sql_file))
                .or_else(|_| std::fs::read_to_string(run.effective_source_dir.join(sql_file)))
        {
            let current_digest = crate::asset::sha256_bytes(text.as_bytes());
            let graph_digest = run
                .asset_graph
                .steps
                .get(&inner.name)
                .and_then(|sa| sa.sql_file_digest);
            if graph_digest != Some(current_digest) {
                any_sql_changed_from_graph = true;
            }
            raw_sql_files.insert(inner.name.clone(), text);
        }
    }
    let mut refreshed_sqls: std::collections::BTreeMap<String, crate::introspect::StepSql> =
        std::collections::BTreeMap::new();
    let mut effective_graph_override: Option<crate::asset::AssetGraph> = None;
    let conn_catalog = crate::connection::connection_catalog(run.manifest);
    let declared_conn_files = declared_conn_file_paths(&conn_catalog);
    if any_sql_changed_from_graph {
        let mut effective_graph = run.asset_graph.clone();
        for inner in inner_steps {
            let Some(text) = raw_sql_files.get(&inner.name) else {
                continue;
            };
            let conn_type = crate::connection::resolved_step_connection(run.manifest, inner)
                .map(|(_, kind)| kind);
            if let Err(err) = crate::block::refuse_sql_placeholders_outside_quotes(
                &inner.name,
                text,
                Some(run.engine),
                conn_type,
            ) {
                return Err(fail_early(
                    run,
                    progress,
                    err,
                    Some(list_info),
                    condition_info,
                ));
            }
            let (step_sql, fresh_sa) = match crate::asset::refresh_list_sql_step_assets(
                run.manifest,
                inner,
                text,
                None,
                &conn_catalog,
            ) {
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
            if inner.sql.is_some() && crate::check::creates_remote_url(&fresh_sa) {
                let err = Error::BlockFailed {
                    step: block.name.clone(),
                    reason: format!(
                        "block '{}': '{}' publishes, so it can't be inside a list: put it after \
                         the block",
                        block.name, inner.name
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
            for created in &fresh_sa.creates {
                let kind = fresh_sa
                    .declared_kind
                    .get(created)
                    .copied()
                    .unwrap_or(AssetKind::Table);
                if matches!(kind, AssetKind::File | AssetKind::Directory) {
                    let written = fresh_sa.as_written(created);
                    let err = Error::BlockFailed {
                        step: block.name.clone(),
                        reason: format!(
                            "block '{}': step '{}' writes {written} for each item: use a column \
                             in its path, such as {{{{{}}}}}",
                            block.name, inner.name, list.key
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
            effective_graph
                .steps
                .insert(inner.name.clone(), fresh_sa.clone());
            runtime_step_assets.insert(inner.name.clone(), fresh_sa);
            refreshed_sqls.insert(inner.name.clone(), step_sql);
        }
        if let Err(err) = crate::block::refuse_list_block_sql_rules(
            run.manifest,
            block,
            run.dir,
            &effective_graph,
            &refreshed_sqls,
            &raw_sql_files,
            false,
        ) {
            return Err(fail_early(
                run,
                progress,
                err,
                Some(list_info),
                condition_info,
            ));
        }
        effective_graph_override = Some(effective_graph);
    }
    let effective_step_sqls = if any_sql_changed_from_graph {
        &refreshed_sqls
    } else {
        run.step_sqls
    };
    let effective_graph = effective_graph_override.as_ref().unwrap_or(run.asset_graph);
    let mut sql_table_producers: HashMap<String, String> = crate::block::surviving_item_sql_tables(
        inner_steps,
        &raw_sql_files,
        effective_step_sqls,
        effective_graph,
    );
    let mut forbidden_tables: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(src) = &list_source_table {
        forbidden_tables.insert(src.clone());
    }
    for (_, tbl) in &outside_table_producers {
        forbidden_tables.insert(tbl.clone());
    }
    for (_, tbl) in &progress.list_active_tables {
        forbidden_tables.insert(tbl.clone());
    }
    for (_, tbl) in &all_items_tables {
        forbidden_tables.insert(tbl.clone());
    }
    for (norm_lower, producer_step) in &sql_table_producers {
        if list_source_table.as_deref() == Some(norm_lower.as_str()) {
            let err = Error::BlockFailed {
                step: block.name.clone(),
                reason: format!(
                    "block '{}': step '{producer_step}' writes table '{norm_lower}', which \
                     clashes with the list's own source table",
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
        if let Some((other_step, _)) = outside_table_producers
            .iter()
            .find(|(_, t)| *t == *norm_lower)
        {
            let err = Error::BlockFailed {
                step: block.name.clone(),
                reason: format!(
                    "block '{}': step '{producer_step}' writes table '{norm_lower}', which \
                     collides with step '{other_step}'",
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
        if let Some((earlier_block, _)) = progress
            .list_active_tables
            .iter()
            .find(|(_, t)| *t == *norm_lower)
        {
            let err = Error::BlockFailed {
                step: block.name.clone(),
                reason: format!(
                    "block '{}': step '{producer_step}' writes table '{norm_lower}', which \
                     collides with block '{earlier_block}'",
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
    }

    let mut filled_writes: Vec<Vec<(String, AssetKind)>> = Vec::with_capacity(total);
    let mut filled_step_tables: Vec<Vec<Vec<String>>> = Vec::with_capacity(total);
    for item in &items {
        let mut item_steps = Vec::with_capacity(inner_steps.len());
        let mut item_declared_writes: Vec<(String, AssetKind)> = Vec::new();
        let mut item_step_tables: Vec<Vec<String>> = Vec::with_capacity(inner_steps.len());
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
            // (path, kind, is_implicit_sidecar)
            let mut step_writes: Vec<(String, AssetKind, bool)> = Vec::new();
            let mut step_tables: Vec<String> = Vec::new();
            let mut step_rollback_tables: Vec<String> = Vec::new();
            let mut step_table_reads: Vec<String> = Vec::new();
            // (path, is_read, from_source_dir, is_pattern)
            let mut step_local_paths: Vec<(String, bool, bool, bool)> = Vec::new();
            let is_carried_script = filled
                .op
                .as_deref()
                .and_then(|op| op.split('@').next())
                .map(str::trim)
                .is_some_and(crate::operator::pinned_script::runs_a_carried_script);
            if let Some(raw_sql) = raw_sql_files.get(&inner.name) {
                let default_sa = crate::asset::StepAssets::default();
                let sa = runtime_step_assets
                    .get(&inner.name)
                    .or_else(|| run.asset_graph.steps.get(&inner.name))
                    .unwrap_or(&default_sa);
                let conn_type = crate::connection::resolved_step_connection(run.manifest, inner)
                    .map(|(_, kind)| kind);
                let filled_sql = match crate::block::fill_sql_detailed(
                    &inner.name,
                    raw_sql,
                    item,
                    sa,
                    Some(run.engine),
                    conn_type,
                ) {
                    Ok(f) => f,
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
                for (path, is_read, is_pattern) in
                    list_sql_local_paths(sa, &filled_sql, &declared_conn_files)
                {
                    step_local_paths.push((path, is_read, false, is_pattern));
                }
                for (path, kind) in filled_sql.local_write_paths {
                    if matches!(kind, AssetKind::File | AssetKind::Directory)
                        && !step_writes
                            .iter()
                            .any(|(existing, _, is_sc)| !is_sc && existing == &path)
                    {
                        step_writes.push((path, kind, false));
                    }
                }
            }
            if let Some(op_ref) = &filled.op {
                let op_impl = crate::operator::resolve(op_ref).ok();
                let op_writes_sidecar = op_impl.is_some_and(|op| op.writes_sidecar());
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
                    if kind == AssetKind::Table
                        || (is_carried_script
                            && kind == AssetKind::File
                            && !path.contains(['/', '\\']))
                    {
                        step_table_reads.push(path.clone());
                    }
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
                        let sidecar_path = (op_writes_sidecar && kind == AssetKind::File)
                            .then(|| format!("{path}.arcmeta"));
                        if is_carried_script
                            && kind == AssetKind::File
                            && !path.contains(['/', '\\'])
                            && !crate::asset_kind::is_remote(&path)
                            && !step_rollback_tables.iter().any(|t| t == &path)
                        {
                            step_rollback_tables.push(path.clone());
                        }
                        step_writes.push((path, kind, false));
                        if let Some(sidecar) = sidecar_path {
                            step_local_paths.push((sidecar.clone(), false, false, false));
                            step_writes.push((sidecar, AssetKind::File, true));
                        }
                    } else if kind == AssetKind::Table {
                        step_tables.push(path);
                    }
                }
            }
            for path in &filled.depends_on {
                let kind = crate::asset_kind::default_kind_for_declared_name(path);
                if kind == AssetKind::Table
                    || (kind == AssetKind::File && !path.contains(['/', '\\']))
                {
                    step_table_reads.push(path.clone());
                }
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
                    && !step_writes
                        .iter()
                        .any(|(existing, _, is_sc)| !is_sc && existing == path)
                {
                    step_writes.push((path.clone(), kind, false));
                    if !path.contains(['/', '\\'])
                        && !crate::asset_kind::is_remote(path)
                        && !step_rollback_tables.iter().any(|t| t == path)
                    {
                        step_rollback_tables.push(path.clone());
                    }
                } else if kind == AssetKind::Table
                    && !step_tables.iter().any(|existing| existing == path)
                {
                    step_tables.push(path.clone());
                }
            }
            for pre in &filled.preconditions {
                match pre {
                    crate::precondition::Precondition::ModifiedAfter { modified_after } => {
                        step_local_paths.push((modified_after.path.clone(), true, false, false));
                    }
                    crate::precondition::Precondition::Fresh { fresh } => {
                        step_local_paths.push((fresh.path.clone(), true, false, false));
                        step_local_paths.push((
                            format!("{}.arcmeta", fresh.path),
                            false,
                            false,
                            false,
                        ));
                    }
                    crate::precondition::Precondition::Command { .. }
                    | crate::precondition::Precondition::Tool { .. } => {}
                }
            }
            if let Some(file) = filled.wait.as_ref().and_then(|w| w.r#for.file.as_ref()) {
                step_local_paths.push((file.clone(), true, false, false));
            }
            for (path, from_source) in crate::block::filled_non_asset_local_paths(inner, &filled) {
                step_local_paths.push((path, true, from_source, false));
            }
            for tbl_read in &step_table_reads {
                let norm_read = crate::block::normalize_local_table_ident(tbl_read);
                if norm_read == own_items_table {
                    let err = Error::BlockFailed {
                        step: block.name.clone(),
                        reason: format!(
                            "block '{}': item '{}': step '{}' reads '{tbl_read}', which is \
                             this block's own items table '{}_items'",
                            block.name, item.key, filled.name, block.name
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
                if filled.op.is_some()
                    && let Some(sql_step) = sql_table_producers.get(&norm_read)
                {
                    let err = Error::BlockFailed {
                        step: block.name.clone(),
                        reason: format!(
                            "block '{}': item '{}': operator step '{}' reads '{tbl_read}', \
                             which is made by SQL step '{sql_step}' inside the same list \
                             (operators cannot read an item's private tables)",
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
            // Defense-in-depth: refuse any filled local read or write path that escapes
            // the Protocol (or source) folder, either lexically or via a symlinked
            // existing component, before item 1 starts. Preserve recorded staged inputs, whose
            // files may come only while an item waits for them.
            for (path, is_read, from_source, is_pattern) in &step_local_paths {
                let root = if *from_source {
                    run.effective_source_dir
                } else {
                    run.dir
                };
                if let Err(err) = verify_list_local_path(
                    root,
                    &run.manifest.inputs,
                    &block.name,
                    &item.key,
                    &filled.name,
                    path,
                    *is_read,
                    *from_source,
                    *is_pattern,
                ) {
                    return Err(fail_early(
                        run,
                        progress,
                        err,
                        Some(list_info),
                        condition_info,
                    ));
                }
            }
            for (path, write_kind, is_implicit_sidecar) in &step_writes {
                let norm = crate::manifest::normalize_declared_path(path);
                let resolved_lower = preflight_resolver.resolve(&norm).to_lowercase();
                let clash_with = |prev_key: &str, prev_step: &str| {
                    if prev_key == item.key {
                        Error::BlockFailed {
                            step: block.name.clone(),
                            reason: format!(
                                "block '{}': item '{}': steps '{prev_step}' and '{}' both \
                                 write '{path}'",
                                block.name, item.key, filled.name
                            ),
                        }
                    } else {
                        Error::BlockFailed {
                            step: block.name.clone(),
                            reason: format!(
                                "block '{}': items '{prev_key}' and '{}' both write '{path}' \
                                 (steps '{prev_step}' and '{}')",
                                block.name, item.key, filled.name
                            ),
                        }
                    }
                };
                if let Some((prev_key, prev_step, _)) = written_paths.get(&resolved_lower)
                    && (prev_key != &item.key || prev_step != &filled.name)
                {
                    let err = clash_with(prev_key, prev_step);
                    return Err(fail_early(
                        run,
                        progress,
                        err,
                        Some(list_info),
                        condition_info,
                    ));
                }
                // Check strict ancestors:
                // - Between DISTINCT items (`prev_key != &item.key`), ANY strict
                //   ancestor/descendant overlap (whether `File` or `Directory`) is refused
                //   so one item cannot write inside another item's recorded folder.
                // - Within the SAME item, a `File` cannot sit at a strict ancestor of
                //   another step's write, while writing a `File` inside another step's
                //   `Directory` of the same item stays allowed.
                let mut cur_prefix = resolved_lower.as_str();
                while let Some(slash) = cur_prefix.rfind('/') {
                    let parent = &cur_prefix[..slash];
                    if let Some((prev_key, prev_step, prev_kind)) = written_paths.get(parent)
                        && (prev_key != &item.key
                            || (prev_step != &filled.name && *prev_kind == AssetKind::File))
                    {
                        let err = clash_with(prev_key, prev_step);
                        return Err(fail_early(
                            run,
                            progress,
                            err,
                            Some(list_info),
                            condition_info,
                        ));
                    }
                    cur_prefix = parent;
                }
                if let Some((prev_key, prev_step, _)) = written_ancestors.get(&resolved_lower)
                    && (prev_key != &item.key
                        || (*write_kind == AssetKind::File && prev_step != &filled.name))
                {
                    let err = clash_with(prev_key, prev_step);
                    return Err(fail_early(
                        run,
                        progress,
                        err,
                        Some(list_info),
                        condition_info,
                    ));
                }
                for (slot, input_norm) in &normalized_inputs {
                    if paths_refer_to_same_or_overlap(run.dir, &norm, input_norm) {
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
                if let Some(active_other) =
                    active_other_index.overlapping_path(&mut preflight_resolver, &norm)
                {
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
                let mut anc = resolved_lower.as_str();
                while let Some(slash) = anc.rfind('/') {
                    let parent = &anc[..slash];
                    written_ancestors
                        .entry(parent.to_string())
                        .or_insert_with(|| (item.key.clone(), filled.name.clone(), norm.clone()));
                    anc = parent;
                }
                written_paths.insert(
                    resolved_lower,
                    (item.key.clone(), filled.name.clone(), *write_kind),
                );
                if !*is_implicit_sidecar {
                    item_declared_writes.push((norm, *write_kind));
                }
            }
            for table in &step_tables {
                steps_writing_tables.insert(filled.name.clone());
                if !step_rollback_tables.iter().any(|t| t == table) {
                    step_rollback_tables.push(table.clone());
                }
                let norm_lower = crate::block::normalize_local_table_ident(table);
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
                    && (prev_key != &item.key || prev_step != &filled.name)
                {
                    let err = if prev_key == &item.key {
                        Error::BlockFailed {
                            step: block.name.clone(),
                            reason: format!(
                                "block '{}': item '{}': steps '{prev_step}' and '{}' both \
                                 write table '{table}'",
                                block.name, item.key, filled.name
                            ),
                        }
                    } else {
                        Error::BlockFailed {
                            step: block.name.clone(),
                            reason: format!(
                                "block '{}': items '{prev_key}' and '{}' both write table '{table}' \
                                 (steps '{prev_step}' and '{}')",
                                block.name, item.key, filled.name
                            ),
                        }
                    };
                    return Err(fail_early(
                        run,
                        progress,
                        err,
                        Some(list_info),
                        condition_info,
                    ));
                }
                if let Some(sql_step) = sql_table_producers.get(&norm_lower) {
                    let err = Error::BlockFailed {
                        step: block.name.clone(),
                        reason: format!(
                            "block '{}': item '{}': step '{}' writes table '{table}', which \
                             collides with SQL step '{sql_step}'",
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
            item_step_tables.push(step_rollback_tables);
        }
        filled_all.push(item_steps);
        filled_writes.push(item_declared_writes);
        filled_step_tables.push(item_step_tables);
    }
    forbidden_tables.extend(written_tables.keys().cloned());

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
        for tbl in written_tables.keys().chain(sql_table_producers.keys()) {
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
        check_agg: Option<contract::CheckSection>,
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
    let mut asked_any_source = false;

    // Load prior recorded outputs per item fail-closed so items that become `not_found`,
    // move their output path, or leave the list have their earlier files (and `.arcmeta`
    // sidecars) and per-item state rows removed cleanly, inside the Protocol folder only.
    let outputs_state_key = list_outputs_state_key(&block.name);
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
    let mut active_run_unowned_dirs: Vec<String> = Vec::new();
    // Resolve ownership transfers across item keys up front (including key renames,
    // output reassignments to an existing key, and slug swaps between two current keys)
    // before any item runs, so swaps are order-independent and no giving key's records
    // are consumed mid-loop.
    transfer_prior_outputs_between_keys(
        &mut preflight_resolver,
        &block.name,
        &items,
        &filled_writes,
        &mut prior_outputs,
        run.scrubber,
    );
    // Also seed prior ownership from OTHER list blocks' recorded outputs when an item
    // moves from a later list block into this block (so a precondition-gated skip in this
    // block preserves arc ownership and original recorded hashes instead of dropping the
    // output into an unowned state after the other list block releases it).
    let mut other_list_records: Vec<RecordedItemOutputs> = Vec::new();
    for other_block in run.manifest.blocks() {
        if other_block.name == block.name || other_block.for_each.is_none() {
            continue;
        }
        match load_recorded_outputs(run.state, &other_block.name) {
            Ok(parsed) => other_list_records.extend(parsed.into_values()),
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
    let (seeded_other_paths, seeded_other_hashes) = seed_prior_outputs_from_other_lists(
        &mut preflight_resolver,
        &block.name,
        &items,
        &filled_writes,
        &other_list_records,
        &mut prior_outputs,
        run.scrubber,
    );
    // Snapshot what was recorded BEFORE this run so cleanup only marks `removed_any_output`
    // (advancing inner step summary rows) when removing an output or state row that existed
    // before this run, not temporary outputs/rows created and deleted in this same run for a
    // persistently `not_found` item.
    let pre_run_keys: std::collections::HashSet<String> = prior_outputs
        .values()
        .flat_map(|o| o.step_keys.iter().cloned())
        .collect();
    let pre_run_output_hashes: std::collections::HashSet<String> = prior_outputs
        .values()
        .flat_map(|o| {
            o.files
                .iter()
                .map(|f| crate::state::content_hash(f.path.as_bytes()))
                .chain(o.file_hashes.iter().map(|h| h.path_hash.clone()))
        })
        .collect();
    let mut pending_not_found_cleanups: Vec<(String, Vec<RecordedOutput>, Vec<String>)> =
        Vec::new();
    let mut pending_not_found_hashes: Vec<(String, RecordedHashedOutput)> = Vec::new();
    let mut pending_moved_files: Vec<(String, RecordedOutput)> = Vec::new();
    let mut pending_moved_hashes: Vec<(String, RecordedHashedOutput)> = Vec::new();
    let mut removed_any_output = false;
    // Snapshots taken before each item starts ONLY when `not_found:` is configured and
    // rollback is still possible (`counts.done == 0 && counts.failed == 0`). Uses bounded-
    // memory on-disk copies inside a private temporary folder and releases everything as
    // soon as an item succeeds or fails normally.
    let mut all_nf_saved_files: Vec<(String, std::path::PathBuf, Option<std::time::SystemTime>)> =
        Vec::new();
    let mut all_nf_saved_dirs: Vec<(String, std::path::PathBuf)> = Vec::new();
    let mut all_nf_saved_symlinks: Vec<(String, std::path::PathBuf)> = Vec::new();
    let mut all_nf_saved_tables: Vec<SavedTableRollback> = Vec::new();
    let mut all_nf_absent_tables: Vec<(String, String)> = Vec::new();
    let mut all_nf_seen_tables: std::collections::BTreeSet<(String, String)> =
        std::collections::BTreeSet::new();
    let mut all_nf_touched_tables: std::collections::BTreeSet<(String, String)> =
        std::collections::BTreeSet::new();
    let mut all_nf_backup_root: Option<crate::engine::AnswerDir> = None;
    let mut all_nf_absent_files: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    let mut all_nf_created_outputs: Vec<RecordedOutput> = Vec::new();
    let mut all_nf_saved_states: Vec<(String, Option<crate::state::StepState>)> = Vec::new();
    let mut all_nf_touched_states: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    let mut all_nf_seen_files: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    let static_roots = static_output_roots(inner_steps);

    // What each item was asked and how it went last time, for the steps passed over now.
    let held_answers = match load_item_answers(run.state, &block.name) {
        Ok(held) => held,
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
    let mut next_answers: std::collections::BTreeMap<String, ItemAnswers> =
        std::collections::BTreeMap::new();
    // A conditional list that was skipped last time, or whose results another conditional
    // block has made again since, runs every step: what is there may be the other block's
    // work.
    if block.only_if.is_some() {
        let due = (|| -> Result<Vec<String>> {
            let skipped_last = run
                .state
                .get_step_state(&block.name)?
                .is_some_and(|prior| prior.sql_hash != CONDITION_YES);
            let mut due = Vec::new();
            for inner in inner_steps {
                if skipped_last
                    || remade_by_another_condition(
                        run.manifest,
                        run.asset_graph,
                        run.state,
                        block,
                        &inner.name,
                        this_run(progress),
                    )?
                {
                    due.push(inner.name.clone());
                }
            }
            Ok(due)
        })();
        match due {
            Ok(due) => progress.forced_stale.extend(due),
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

    // Crash-recovery marker for an item whose SQL ran before the process was stopped: if
    // a previous run died mid-item before `keep_item` committed, clear that interrupted
    // item's SQL/check per-item state rows up front before clearing the marker (failing
    // closed on any state error) and clear any leftover scratch tables before item 1 starts.
    // Clearing the per-item state rows at block start ensures the recovery obligation cannot
    // be lost even if that item later fails before SQL runs while another item runs SQL.
    let inflight_state_key = item_sql_inflight_key(&block.name);
    let pub_state_key = list_tables_published_key(&block.name);
    if has_any_sql_inner {
        let recover_res: Result<()> = (|| {
            if let Some(st) = run.state.get_step_state(&inflight_state_key)?
                && !st.artifact_hash.is_empty()
            {
                let keys_to_clear: Vec<String> =
                    serde_json::from_str(&st.artifact_hash).map_err(|e| {
                        Error::StateBackend(format!(
                            "block '{}': could not parse in-flight SQL recovery keys: {e}",
                            block.name
                        ))
                    })?;
                for sk in &keys_to_clear {
                    run.state.clear_step_state(sk)?;
                }
                run.state.clear_step_state(&inflight_state_key)?;
            }
            crate::block_tables::clear_item(run.db_path)
        })();
        if let Err(err) = recover_res {
            return Err(fail_early(
                run,
                progress,
                err,
                Some(list_info),
                condition_info,
            ));
        }
    }
    let base_session_catalog = if has_any_sql_inner {
        match run
            .session
            .database_session_objects(run.db_path, &block.name)
        {
            Ok(session) => session,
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
    } else {
        crate::connection::SessionCatalog::default()
    };
    let mut any_item_kept_tables = false;
    let mut outstanding_recovery_keys: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    let mut inflight_state_err: Option<Error> = None;

    for (idx, (((item, filled_steps), declared_writes), step_tables_for_item)) in items
        .iter()
        .zip(filled_all.iter())
        .zip(filled_writes.iter())
        .zip(filled_step_tables.iter())
        .enumerate()
    {
        let rec_key = super::step_run::item_state_key(&block.name, &item.key, run.scrubber);
        let item_answers_key = rec_key.clone();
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
        if pipeline_timed_out.is_some() || inflight_state_err.is_some() {
            if let Some(held) = held_answers.get(&rec_key) {
                next_answers.insert(rec_key.clone(), held.clone());
            }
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

        // Snapshot pre-existing files, folders, local DuckDB tables, and per-item state
        // rows before this item starts ONLY when `not_found:` is non-empty and all items so
        // far could still end in `all_not_found`.
        if !list.not_found.is_empty() && counts.done == 0 && counts.failed == 0 {
            let ensure_backup_dir =
                |root: &mut Option<crate::engine::AnswerDir>| -> Result<std::path::PathBuf> {
                    if let Some(d) = root.as_ref() {
                        return Ok(d.path().to_path_buf());
                    }
                    let Some(d) = crate::engine::AnswerDir::new() else {
                        return Err(Error::BlockFailed {
                            step: block.name.clone(),
                            reason: format!(
                                "block '{}': could not create private backup folder",
                                block.name
                            ),
                        });
                    };
                    #[cfg(unix)]
                    if let Err(e) = std::fs::set_permissions(
                        d.path(),
                        std::os::unix::fs::PermissionsExt::from_mode(0o700),
                    ) {
                        return Err(Error::BlockFailed {
                            step: block.name.clone(),
                            reason: format!(
                                "block '{}': could not tighten backup folder permissions: {e}",
                                block.name
                            ),
                        });
                    }
                    let p = d.path().to_path_buf();
                    *root = Some(d);
                    Ok(p)
                };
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
            let mut backup_queue: std::collections::VecDeque<String> = declared_writes
                .iter()
                .flat_map(|(rel, _)| [rel.clone(), format!("{rel}.arcmeta")])
                .collect();
            while let Some(cand) = backup_queue.pop_front() {
                if !all_nf_seen_files.insert(cand.clone()) {
                    continue;
                }
                let full = run.dir.join(&cand);
                match std::fs::symlink_metadata(&full) {
                    Ok(m) if m.is_file() => {
                        let backup_dir = match ensure_backup_dir(&mut all_nf_backup_root) {
                            Ok(p) => p,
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
                        let dst = backup_dir.join(format!("file_{}", all_nf_saved_files.len()));
                        let orig_mtime = m.modified().ok();
                        if let Err(e) = std::fs::copy(&full, &dst) {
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
                        all_nf_saved_files.push((cand, dst, orig_mtime));
                    }
                    Ok(m) if m.is_dir() => {
                        let backup_dir = match ensure_backup_dir(&mut all_nf_backup_root) {
                            Ok(p) => p,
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
                    Ok(m) if m.file_type().is_symlink() => {
                        let link_target = match std::fs::read_link(&full) {
                            Ok(t) => t,
                            Err(e) => {
                                let err = Error::BlockFailed {
                                    step: block.name.clone(),
                                    reason: format!(
                                        "block '{}': could not inspect symlink '{}' before running: {e}",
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
                        };
                        all_nf_saved_symlinks.push((cand.clone(), link_target));
                        // If the symlink resolves to an existing file or folder inside the
                        // Protocol's folder, enqueue that resolved target so writes through
                        // the symlink roll back cleanly on `all_not_found`.
                        if let (Ok(canon_dir), Ok(canon_target)) =
                            (std::fs::canonicalize(run.dir), std::fs::canonicalize(&full))
                            && let Ok(rel_target) = canon_target.strip_prefix(&canon_dir)
                            && !rel_target.as_os_str().is_empty()
                        {
                            let target_rel = crate::manifest::normalize_declared_path(
                                &rel_target.to_string_lossy().replace('\\', "/"),
                            );
                            backup_queue.push_back(target_rel);
                        }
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
            for tbl in step_tables_for_item.iter().flatten() {
                let (schema, name) = split_local_table_schema_and_name(tbl);
                if !all_nf_seen_tables.insert((schema.to_lowercase(), name.to_lowercase())) {
                    continue;
                }
                if let Err(err) = snapshot_local_table_for_rollback(
                    &block.name,
                    run.db_path,
                    &schema,
                    &name,
                    &mut all_nf_backup_root,
                    &ensure_backup_dir,
                    &mut all_nf_saved_tables,
                    &mut all_nf_absent_tables,
                ) {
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

        // Track any previously recorded directory or file output for this item that already
        // differs on disk before this run touches it (for example a user placed a file
        // inside a folder or replaced an output file between runs), plus the set of paths
        // this item already owned from earlier runs (including any records transferred from
        // another key in the pre-loop pass).
        let mut prior_dirty_dirs: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        let mut prior_dirty_files: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        let mut item_prior_owned: std::collections::HashSet<(String, bool)> =
            std::collections::HashSet::new();
        if let Some(prev) = prior_outputs.get(&rec_key) {
            for rec in &prev.files {
                item_prior_owned.insert((rec.path.clone(), matches!(rec.kind, RecordedKind::Dir)));
                let full = run.dir.join(&rec.path);
                match rec.kind {
                    RecordedKind::Dir => {
                        if std::fs::symlink_metadata(&full).is_ok()
                            && crate::state::hash_dir_for_cleanup(&full).as_deref()
                                != Some(rec.hash.as_str())
                        {
                            prior_dirty_dirs.insert(rec.path.clone());
                        }
                    }
                    RecordedKind::File => {
                        if !rec.hash.is_empty()
                            && std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_file())
                            && std::fs::read(&full)
                                .ok()
                                .map(|b| crate::state::content_hash(&b))
                                .as_deref()
                                != Some(rec.hash.as_str())
                        {
                            prior_dirty_files.insert(rec.path.clone());
                        }
                    }
                }
            }
            if !prev.file_hashes.is_empty() {
                for (rel, kind) in declared_writes {
                    let mut cands = vec![rel.clone()];
                    if *kind == AssetKind::File {
                        cands.push(format!("{rel}.arcmeta"));
                    }
                    for cand in cands {
                        let norm = crate::manifest::normalize_declared_path(&cand);
                        let marker = crate::state::content_hash(norm.as_bytes());
                        if let Some(h) = prev.file_hashes.iter().find(|e| e.path_hash == marker) {
                            item_prior_owned
                                .insert((norm.clone(), matches!(h.kind, RecordedKind::Dir)));
                            let full = run.dir.join(&norm);
                            match h.kind {
                                RecordedKind::Dir => {
                                    if std::fs::symlink_metadata(&full).is_ok()
                                        && crate::state::hash_dir_for_cleanup(&full).as_deref()
                                            != Some(h.hash.as_str())
                                    {
                                        prior_dirty_dirs.insert(norm);
                                    }
                                }
                                RecordedKind::File => {
                                    if !h.hash.is_empty()
                                        && std::fs::symlink_metadata(&full)
                                            .is_ok_and(|m| m.is_file())
                                        && std::fs::read(&full)
                                            .ok()
                                            .map(|b| crate::state::content_hash(&b))
                                            .as_deref()
                                            != Some(h.hash.as_str())
                                    {
                                        prior_dirty_files.insert(norm);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Snapshot any declared output directory that already exists on disk before this
        // item runs and is not owned by this item from a prior run, so pre-existing user
        // directories (and any unrelated files already inside them) are never adopted as
        // arc-owned and recursively deleted when the item leaves, while directories newly
        // created by an earlier inner step of this same item ARE recognised as arc-owned
        // and previously owned child files inside pre-existing directories stay tracked.
        let mut item_preexisting_unowned_dirs: HashMap<
            String,
            HashMap<String, super::step_run::PreFileState>,
        > = HashMap::new();
        for (rel, kind) in declared_writes {
            if *kind != AssetKind::Directory {
                continue;
            }
            let norm = crate::manifest::normalize_declared_path(rel);
            let already_owned = item_prior_owned.contains(&(norm.clone(), true))
                || item_prior_owned
                    .iter()
                    .any(|(p, is_dir)| *is_dir && same_recorded_path(run.dir, p, &norm));
            if already_owned {
                continue;
            }
            let full = run.dir.join(&norm);
            if std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir()) {
                item_preexisting_unowned_dirs
                    .insert(norm, super::step_run::snapshot_dir_files(&full));
            }
        }
        // Recover prior ownership and pre-run dirty state for secret-bearing child files
        // inside pre-existing unowned directories (stored only as path hashes).
        if let Some(prev) = prior_outputs.get(&rec_key) {
            for (dir_rel, pre_files) in &item_preexisting_unowned_dirs {
                for (child_rel, pre_state) in pre_files {
                    let full_rel =
                        crate::manifest::normalize_declared_path(&format!("{dir_rel}/{child_rel}"));
                    let marker = crate::state::content_hash(full_rel.as_bytes());
                    if let Some(h) = prev
                        .file_hashes
                        .iter()
                        .find(|e| e.path_hash == marker && matches!(e.kind, RecordedKind::File))
                    {
                        item_prior_owned.insert((full_rel.clone(), false));
                        if !h.hash.is_empty() && pre_state.hash != h.hash {
                            prior_dirty_files.insert(full_rel);
                        }
                    }
                }
            }
        }

        let saved_env = progress.env_map.clone();
        let saved_captured = progress.captured_hashes.clone();
        let saved_session_defs = run.session.snapshot_definitions();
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
        let mut item_asked_a_source = false;
        let held = held_answers.get(&rec_key).cloned().unwrap_or_default();
        let mut answers = ItemAnswers::default();
        let mut earlier_steps: Vec<(String, String)> = Vec::with_capacity(filled_steps.len());
        let mut earlier_for_question: Vec<(String, String)> = Vec::new();
        let mut item_sql_due = false;
        let mut item_sql_started = false;
        let mut item_sql_step_indices: Vec<usize> = Vec::new();
        let mut item_sql_producer_budgets: HashMap<String, Duration> = HashMap::new();
        let mut item_session_catalog = base_session_catalog.clone();

        for (step_idx, filled) in filled_steps.iter().enumerate() {
            let owned = super::step_run::ItemOwned {
                prior_paths: &item_prior_owned,
                preexisting_dirs: &item_preexisting_unowned_dirs,
                table_producers: &written_tables,
                earlier_steps: &earlier_steps,
            };
            let question = super::step_run::ItemQuestion {
                not_found: &list.not_found,
                held: held.not_found.as_ref(),
                earlier_steps: &earlier_for_question,
            };
            let mut preflight_freshness = None;
            if filled.sql_file().is_some() {
                if !item_sql_started {
                    if !item_sql_due {
                        let (due, first) = run.item_sql_chain_due(
                            &block.name,
                            !sql_table_producers.is_empty(),
                            item,
                            &filled_steps[step_idx..],
                            &owned,
                            &question,
                            &runtime_step_assets,
                            progress,
                        );
                        item_sql_due = due;
                        preflight_freshness = first;
                    }
                    if item_sql_due {
                        item_sql_started = true;
                        let mut inflight_keys = outstanding_recovery_keys.clone();
                        for (si, s) in filled_steps.iter().enumerate() {
                            if s.sql_file().is_some() {
                                inflight_keys.insert(item_step_keys[si].clone());
                            }
                        }
                        let inflight_vec: Vec<String> = inflight_keys.into_iter().collect();
                        let prep_err = serde_json::to_string(&inflight_vec)
                            .map_err(|e| {
                                Error::StateBackend(format!(
                                    "block '{}': could not serialize in-flight SQL keys: {e}",
                                    block.name
                                ))
                            })
                            .and_then(|inflight_json| {
                                crate::block_tables::clear_item(run.db_path).and_then(|()| {
                                    run.state.record_step(
                                        &inflight_state_key,
                                        RanWith {
                                            sql_hash: "list:inflight",
                                            artifact_hash: &inflight_json,
                                            ..RanWith::default()
                                        },
                                        StepStatus::Success,
                                    )
                                })
                            });
                        if let Err(err) = prep_err {
                            let err = run.scrubber.scrub_error(err);
                            let msg = concise_item_error(&err, run.scrubber);
                            let check = filled.is_check().then(|| {
                                let mut c = crate::check::not_run(filled, &err);
                                run.scrubber.scrub_check_section(&mut c);
                                c
                            });
                            item_failed_step = Some(filled.name.clone());
                            item_message = Some(msg.clone());
                            if first_failure.is_none() {
                                first_failure =
                                    Some(format!("{} ({}: {})", scrubbed_key, filled.name, msg));
                            }
                            if let Some(agg) = inner_aggs.get_mut(&filled.name) {
                                agg.failed += 1;
                                if agg.first_error.is_none() {
                                    agg.first_error = Some(step_error_text(&err, run.scrubber));
                                }
                                if let Some(ref c) = check {
                                    fold_item_check(&mut agg.check_agg, c.clone());
                                }
                            }
                            this_item_steps.push(ItemStep {
                                step: filled.name.clone(),
                                state: "failed".to_string(),
                                attempts: 0,
                                start_sec: None,
                                duration_sec: None,
                                check,
                                child_run: None,
                            });
                            break;
                        }
                    }
                }
                if item_sql_due {
                    item_sql_step_indices.push(step_idx);
                }
            }
            let asked_with = run.asks_with(filled, item, &owned, &question, progress);
            let asking_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |now| now.as_secs());
            let remembered =
                run.remembered_not_found(filled, item, &question, asked_with.as_deref(), progress);
            let from_memory = remembered.is_some();
            let mut step_res = match remembered {
                Some(res) => res,
                None if filled.wait.is_some() => {
                    let later = &filled_steps[step_idx + 1..];
                    run.run_item_wait(filled, item, later, &owned, &question, progress)
                }
                None => {
                    let (has_later_table_mutator, later_may_use_scratch) = later_step_sql_signals(
                        &filled_steps[step_idx + 1..],
                        run.dir,
                        run.effective_source_dir,
                        &runtime_step_assets,
                        run.asset_graph,
                    );
                    run.run_item_step(
                        filled,
                        item,
                        &list.not_found,
                        &owned,
                        super::step_run::ItemSqlMode {
                            force_run_sql: item_sql_due,
                            preflight_freshness,
                            has_later_table_mutator,
                            later_may_use_scratch,
                            session_catalog: &mut item_session_catalog,
                            runtime_step_assets: &mut runtime_step_assets,
                            sql_table_producers: &mut sql_table_producers,
                            forbidden_tables: &forbidden_tables,
                            producer_budgets: &mut item_sql_producer_budgets,
                        },
                        progress,
                    )
                }
            };
            if step_res.state_touched {
                all_nf_touched_states.insert(item_step_keys[step_idx].clone());
            }
            if step_res.entry.attempts > 0 {
                // A look at a file or a query asks nobody outside for anything, so it
                // earns no `pause_sec`.
                item_ran_a_step |= filled.wait.as_ref().is_none_or(|w| w.r#for.url.is_some());
                for tbl in &step_tables_for_item[step_idx] {
                    let (schema, name) = split_local_table_schema_and_name(tbl);
                    all_nf_touched_tables.insert((schema.to_lowercase(), name.to_lowercase()));
                }
            }
            // A step passed over keeps how many tries its last run took, and a fetch that
            // didn't ask keeps when its source was last asked.
            let passed_over = from_memory || step_res.entry.state == "skipped";
            let step_attempts = if passed_over || step_res.entry.attempts == 0 {
                held.attempts.get(&filled.name).copied().unwrap_or(0)
            } else {
                step_res.entry.attempts
            };
            answers.attempts.insert(filled.name.clone(), step_attempts);
            if step_res.asked {
                item_asked_at = Some(contract::now_iso());
                asked_any_source = true;
                item_asked_a_source = true;
            } else if item_asked_at.is_none() && step_fetches(filled) {
                item_asked_at = held.asked_at.clone();
            }
            if from_memory {
                answers.not_found = held.not_found.clone();
            } else if step_res.not_found
                && let Some(asked_with) = asked_with
                && let Some(Error::SourceAnswered {
                    answer, message, ..
                }) = &step_res.error
            {
                answers.not_found = Some(super::step_run::NotFoundAnswer {
                    step: filled.name.clone(),
                    status: match answer {
                        crate::error::Answer::Status { code, .. } => Some(*code),
                        crate::error::Answer::Missing => None,
                    },
                    message: run.scrubber.scrub(message),
                    asked_with,
                    asked_unix: asking_at,
                });
            }
            let non_sidecar_hashes: Vec<(String, String)> = step_res
                .files
                .iter()
                .filter(|f| !f.is_sidecar)
                .map(|f| (f.path.clone(), f.hash.clone()))
                .collect();
            if step_res.error.is_none() {
                match run.item_marks(
                    filled,
                    item,
                    &non_sidecar_hashes,
                    &owned,
                    &question,
                    progress,
                ) {
                    Ok((ran, given)) => {
                        earlier_steps.push(ran);
                        earlier_for_question.push(given);
                    }
                    Err(err) => step_res.error = Some(run.scrubber.scrub_error(err)),
                }
            }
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
                let step_has_unhashed_output =
                    step_has_unhashed_declared_output(filled, &non_sidecar_hashes);
                if step_res.entry.attempts > 0 {
                    agg.ran += 1;
                    agg.attempts = agg.attempts.saturating_add(step_res.entry.attempts);
                    if step_res.entry.state == "success" {
                        if non_sidecar_hashes.is_empty() || step_has_unhashed_output {
                            agg.has_non_file_outputs = true;
                        }
                        let missing = super::step_run::missing_item_declared_produces(
                            filled,
                            run.dir,
                            run.db_path,
                        );
                        if !missing.is_empty() {
                            agg.missing_produces.push((scrubbed_key.clone(), missing));
                        }
                    }
                } else if step_res.entry.state == "skipped" {
                    agg.skipped += 1;
                    if non_sidecar_hashes.is_empty() || step_has_unhashed_output {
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
                if let Some(check_sec) = step_res.check {
                    fold_item_check(&mut agg.check_agg, check_sec);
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
            for f in &step_res.files {
                if f.owned {
                    item_prior_owned
                        .insert((crate::manifest::normalize_declared_path(&f.path), f.is_dir));
                    if let Some(existing) = owned_item_files
                        .iter_mut()
                        .find(|e| e.path == f.path && e.is_dir == f.is_dir)
                    {
                        existing.hash = f.hash.clone();
                        existing.rewritten |= f.rewritten;
                    } else {
                        owned_item_files.push(f.clone());
                    }
                }
            }
            item_files.extend(step_res.files);
            this_item_steps.push(step_res.entry);

            // Checkpoint in-flight outputs between inner steps when an all-`not_found`
            // rollback is already impossible, so a kill during a later inner step (such as
            // a stalled fetch) never leaves a rewritten file or folder looking user-edited
            // on the next run. Also re-hash clean prior recorded folders that an earlier
            // inner step just wrote inside (before a later step declares that outer folder).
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
                let mut in_flight_recs: Vec<(RecordedOutput, bool)> = owned_item_files
                    .iter()
                    .map(|f| {
                        let full = run.dir.join(&f.path);
                        let hash = if f.is_dir {
                            crate::state::hash_dir_for_cleanup(&full)
                                .unwrap_or_else(|| f.hash.clone())
                        } else {
                            std::fs::read(&full)
                                .ok()
                                .map(|b| crate::state::content_hash(&b))
                                .unwrap_or_else(|| f.hash.clone())
                        };
                        (
                            RecordedOutput {
                                path: crate::manifest::normalize_declared_path(&f.path),
                                kind: if f.is_dir {
                                    RecordedKind::Dir
                                } else {
                                    RecordedKind::File
                                },
                                hash,
                                from_dir: f.from_dir,
                            },
                            f.rewritten,
                        )
                    })
                    .collect();
                for rec in overlapped_prior_dirs {
                    if !in_flight_recs
                        .iter()
                        .any(|(e, _)| same_recorded_path(run.dir, &e.path, &rec.path))
                    {
                        in_flight_recs.push((rec, true));
                    }
                }
                persist_list_outputs_checkpoint(
                    run.state,
                    &outputs_state_key,
                    &next_outputs,
                    &prior_outputs,
                    &pending_not_found_cleanups,
                    &pending_not_found_hashes,
                    &pending_moved_files,
                    &pending_moved_hashes,
                    Some(InFlightCheckpoint {
                        item_key: &rec_key,
                        recs: &in_flight_recs,
                        step_keys: &item_step_keys,
                        prior_dirty_dirs: &prior_dirty_dirs,
                        prior_dirty_files: &prior_dirty_files,
                        dir: run.dir,
                    }),
                    run.scrubber,
                );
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

        // If SQL ran for this item, either commit its `_arcform_item` tables into
        // `_arcform_blocks` (when every step of the item succeeded) or discard them and
        // invalidate its SQL per-item state rows (so a failed or timed-out item rebuilds
        // `_arcform_item` on the next run).
        if item_sql_started {
            let item_ok =
                pipeline_timed_out.is_none() && item_failed_step.is_none() && !item_not_found;
            let clear_item_sql_states = |outstanding: &mut std::collections::BTreeSet<String>| {
                for &si in &item_sql_step_indices {
                    let key = &item_step_keys[si];
                    if run.state.clear_step_state(key).is_err() {
                        outstanding.insert(key.clone());
                    }
                }
            };
            if item_ok {
                let keep_timeouts = crate::block_tables::KeepTimeouts {
                    pipeline_deadline: run
                        .pipeline_timeout
                        .and_then(|pt| run.pipeline_start.checked_add(pt)),
                    pipeline_start: run.pipeline_start,
                    producer_budgets: item_sql_producer_budgets,
                };
                // Invalidate the published marker before `keep_item` writes to
                // `_arcform_blocks` so if a later item fails before `publish_tables` runs,
                // the next recovery run still republishes this item's new rows.
                let keep_res = run.state.clear_step_state(&pub_state_key).and_then(|_| {
                    crate::block_tables::keep_item(
                        run.db_path,
                        block,
                        item,
                        &sql_table_producers,
                        &forbidden_tables,
                        Some(&keep_timeouts),
                    )
                });
                match keep_res {
                    Ok(kept) => {
                        any_item_kept_tables |= kept;
                    }
                    Err(err @ Error::PipelineTimeout { .. }) => {
                        pipeline_timed_out = Some(run.scrubber.scrub_error(err));
                        clear_item_sql_states(&mut outstanding_recovery_keys);
                    }
                    Err(err) => {
                        let err = run.scrubber.scrub_error(err);
                        let producer = match &err {
                            Error::BlockFailed { step, .. } | Error::StepTimeout { step } => {
                                step.clone()
                            }
                            _ => block.name.clone(),
                        };
                        let msg = concise_item_error(&err, run.scrubber);
                        item_failed_step = Some(producer.clone());
                        item_message = Some(msg.clone());
                        if first_failure.is_none() {
                            first_failure =
                                Some(format!("{} ({}: {})", scrubbed_key, producer, msg));
                        }
                        if let Some(agg) = inner_aggs.get_mut(&producer) {
                            agg.failed += 1;
                            if agg.first_error.is_none() {
                                agg.first_error = Some(step_error_text(&err, run.scrubber));
                            }
                        }
                        if let Some(step_entry) =
                            this_item_steps.iter_mut().find(|s| s.step == producer)
                        {
                            step_entry.state = "failed".to_string();
                        }
                        clear_item_sql_states(&mut outstanding_recovery_keys);
                    }
                }
            } else {
                clear_item_sql_states(&mut outstanding_recovery_keys);
            }
            if outstanding_recovery_keys.is_empty() {
                if let Err(err) = run.state.clear_step_state(&inflight_state_key) {
                    inflight_state_err = Some(run.scrubber.scrub_error(err));
                }
            } else {
                let remaining_vec: Vec<String> =
                    outstanding_recovery_keys.iter().cloned().collect();
                let persist_res = serde_json::to_string(&remaining_vec)
                    .map_err(|e| {
                        Error::StateBackend(format!(
                            "block '{}': could not serialize remaining recovery keys: {e}",
                            block.name
                        ))
                    })
                    .and_then(|json| {
                        run.state.record_step(
                            &inflight_state_key,
                            RanWith {
                                sql_hash: "list:inflight",
                                artifact_hash: &json,
                                ..RanWith::default()
                            },
                            StepStatus::Success,
                        )
                    });
                if let Err(err) = persist_res {
                    inflight_state_err = Some(run.scrubber.scrub_error(err));
                }
            }
            let _ = crate::block_tables::clear_item(run.db_path);
        }

        progress.env_map = saved_env;
        progress.captured_hashes = saved_captured;
        run.session.restore_definitions(saved_session_defs);

        // Re-hash every owned directory and regular file now that all inner steps of this
        // item have finished, so modifications by a later step of the same item are covered
        // by the recorded hash (including `.arcmeta` sidecars and symlinks in folders).
        for f in &mut owned_item_files {
            let full = run.dir.join(&f.path);
            if f.is_dir {
                if let Some(fresh) = crate::state::hash_dir_for_cleanup(&full) {
                    f.hash = fresh;
                }
            } else if std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_file())
                && let Ok(bytes) = std::fs::read(&full)
            {
                f.hash = crate::state::content_hash(&bytes);
            }
        }

        // Re-scrub values in case child runs forwarded new secrets mid-item.
        for val in scrubbed_values.values_mut() {
            run.scrubber.scrub_json_values(val);
        }
        let scrubbed_key = run.scrubber.scrub(&item.key);
        let item_message = item_message.map(|m| run.scrubber.scrub(&m));

        let max_step_attempts = answers.attempts.values().copied().max().unwrap_or(0);
        // A step this run didn't reach may be passed over next time, and what its source
        // last said still holds.
        if answers.not_found.is_none() {
            answers.not_found = held
                .not_found
                .clone()
                .filter(|answer| !answers.attempts.contains_key(&answer.step));
        }
        answers.asked_at = item_asked_at.clone().or_else(|| {
            let fetch_reached = filled_steps
                .iter()
                .any(|s| step_fetches(s) && answers.attempts.contains_key(&s.name));
            held.asked_at.clone().filter(|_| !fetch_reached)
        });
        for inner in inner_steps {
            if let Some(tries) = held.attempts.get(&inner.name) {
                answers.attempts.entry(inner.name.clone()).or_insert(*tries);
            }
        }
        let to_recorded = |f: &super::step_run::ProducedFile| RecordedOutput {
            path: crate::manifest::normalize_declared_path(&f.path),
            kind: if f.is_dir {
                RecordedKind::Dir
            } else {
                RecordedKind::File
            },
            hash: f.hash.clone(),
            from_dir: f.from_dir,
        };
        let is_prior_dirty_dir = |path: &str| {
            prior_dirty_dirs.contains(path)
                || prior_dirty_dirs
                    .iter()
                    .any(|d| same_recorded_path(run.dir, d, path))
        };
        let is_prior_dirty_file = |path: &str| {
            prior_dirty_files.contains(path)
                || prior_dirty_files
                    .iter()
                    .any(|d| same_recorded_path(run.dir, d, path))
        };
        let merge_recorded = |target: &mut RecordedItemOutputs,
                              files: &[super::step_run::ProducedFile],
                              step_keys: &[String]| {
            for f in files {
                let rec = to_recorded(f);
                let preserve_prior_hash = match rec.kind {
                    RecordedKind::Dir => is_prior_dirty_dir(&rec.path),
                    RecordedKind::File => !f.rewritten && is_prior_dirty_file(&rec.path),
                };
                // Never persist a path containing a declared secret (raw or
                // `path_safe`-encoded) into `_arcform_state`; record a hash marker
                // instead so `not_found`, moves, and removals can verify ownership.
                if run.scrubber.path_contains_secret(&rec.path) {
                    let marker = crate::state::content_hash(rec.path.as_bytes());
                    let entry = RecordedHashedOutput {
                        path_hash: marker,
                        kind: rec.kind,
                        hash: rec.hash,
                        root: non_secret_parent_root(&rec.path, run.scrubber),
                        from_dir: rec.from_dir,
                    };
                    if let Some(existing) = target
                        .file_hashes
                        .iter_mut()
                        .find(|e| e.path_hash == entry.path_hash)
                    {
                        if !preserve_prior_hash {
                            *existing = entry;
                        }
                    } else if !preserve_prior_hash {
                        target.file_hashes.push(entry);
                    }
                } else if let Some(existing) = target
                    .files
                    .iter_mut()
                    .find(|e| same_recorded_path(run.dir, &e.path, &rec.path))
                {
                    if !preserve_prior_hash {
                        *existing = rec;
                    }
                } else if !preserve_prior_hash {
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
                        .find(|e| same_recorded_path(run.dir, &e.path, &rec.path))
                    {
                        existing.hash = rec.hash.clone();
                    }
                }
            };
        let mut record_active_item_files = |files: &[super::step_run::ProducedFile]| {
            for f in files {
                let norm = crate::manifest::normalize_declared_path(&f.path);
                if f.owned || !f.is_dir {
                    active_run_files.push(norm);
                } else {
                    active_run_unowned_dirs.push(norm);
                }
            }
        };
        let (outcome, attempts) = if pipeline_timed_out.is_some()
            && item_failed_step.is_none()
            && !item_not_found
        {
            for f in &owned_item_files {
                let rec = to_recorded(f);
                if all_nf_absent_files.contains(&rec.path)
                    && !all_nf_created_outputs.iter().any(|e| e.path == rec.path)
                {
                    all_nf_created_outputs.push(rec);
                }
            }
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
            record_active_item_files(&item_files);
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
                    let mut matched_markers: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    for (rel, _) in declared_writes {
                        for cand in [rel.clone(), format!("{rel}.arcmeta")] {
                            let norm = crate::manifest::normalize_declared_path(&cand);
                            let marker = crate::state::content_hash(norm.as_bytes());
                            if let Some(h) = prev.file_hashes.iter().find(|e| e.path_hash == marker)
                            {
                                matched_markers.insert(marker);
                                if !files_to_clean.iter().any(|e| e.path == norm) {
                                    files_to_clean.push(RecordedOutput {
                                        path: norm,
                                        kind: h.kind,
                                        hash: h.hash.clone(),
                                        from_dir: h.from_dir,
                                    });
                                }
                            }
                        }
                    }
                    // Queue any unmatched prior secret-path markers (e.g. when a secret
                    // output moved path and the item simultaneously returned `not_found`)
                    // through the unified hash-resolution pass so old secret files are
                    // still cleaned up or retained on error.
                    for h in prev.file_hashes {
                        if !matched_markers.contains(&h.path_hash) {
                            pending_not_found_hashes.push((rec_key.clone(), h));
                        }
                    }
                }
            }
            for rec in refreshed_prior_dirs {
                if let Some(existing) = files_to_clean
                    .iter_mut()
                    .find(|e| same_recorded_path(run.dir, &e.path, &rec.path))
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
                let preserve_prior_hash = match rec.kind {
                    RecordedKind::Dir => is_prior_dirty_dir(&rec.path),
                    RecordedKind::File => !f.rewritten && is_prior_dirty_file(&rec.path),
                };
                if let Some(existing) = files_to_clean
                    .iter_mut()
                    .find(|e| same_recorded_path(run.dir, &e.path, &rec.path))
                {
                    if !preserve_prior_hash {
                        *existing = rec;
                    }
                } else if !preserve_prior_hash {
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
            record_active_item_files(&item_files);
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
            // Do not let an unowned pre-existing parent directory mask a previously owned
            // child file that the item no longer writes.
            let current_covering: Vec<String> = item_files
                .iter()
                .filter(|f| f.owned || !f.is_dir)
                .map(|f| crate::manifest::normalize_declared_path(&f.path))
                .collect();
            record_active_item_files(&item_files);
            let mut rec = RecordedItemOutputs::default();
            let prev_opt = prior_outputs.remove(&rec_key);
            if let Some(ref prev) = prev_opt
                && (!prior_dirty_dirs.is_empty() || !prior_dirty_files.is_empty())
            {
                // Carry forward the earlier recorded hash for dirty directories that this
                // item still produces as a directory, and for dirty files that this item
                // still owns without rewriting them in this run, so succeeding never adopts
                // pre-existing user edits while moved or kind-swapped dirty outputs still
                // go through `pending_moved_*` and surface refusals.
                let matching_owned = |old_path: &str, want_dir: bool| -> Option<(String, bool)> {
                    owned_item_files.iter().find_map(|f| {
                        if f.is_dir != want_dir {
                            return None;
                        }
                        let cur = crate::manifest::normalize_declared_path(&f.path);
                        let same = same_recorded_path(run.dir, &cur, old_path);
                        same.then_some((cur, f.rewritten))
                    })
                };
                for old in &prev.files {
                    let carry = match old.kind {
                        RecordedKind::Dir => prior_dirty_dirs
                            .contains(&old.path)
                            .then(|| matching_owned(&old.path, true).map(|(cur, _)| cur))
                            .flatten(),
                        RecordedKind::File => prior_dirty_files
                            .contains(&old.path)
                            .then(|| {
                                matching_owned(&old.path, false)
                                    .filter(|(_, rewritten)| !*rewritten)
                                    .map(|(cur, _)| cur)
                            })
                            .flatten(),
                    };
                    if let Some(cur_path) = carry {
                        if run.scrubber.path_contains_secret(&cur_path) {
                            let marker = crate::state::content_hash(cur_path.as_bytes());
                            if !rec.file_hashes.iter().any(|e| e.path_hash == marker) {
                                rec.file_hashes.push(RecordedHashedOutput {
                                    path_hash: marker,
                                    kind: old.kind,
                                    hash: old.hash.clone(),
                                    root: non_secret_parent_root(&cur_path, run.scrubber),
                                    from_dir: old.from_dir,
                                });
                            }
                        } else if !rec.files.iter().any(|e| e.path == cur_path) {
                            rec.files.push(RecordedOutput {
                                path: cur_path,
                                kind: old.kind,
                                hash: old.hash.clone(),
                                from_dir: old.from_dir,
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
                        && let Some((cur_path, _)) = matching_owned(dirty_path, true)
                    {
                        let cur_marker = crate::state::content_hash(cur_path.as_bytes());
                        if !rec.file_hashes.iter().any(|e| e.path_hash == cur_marker) {
                            rec.file_hashes.push(RecordedHashedOutput {
                                path_hash: cur_marker,
                                kind: RecordedKind::Dir,
                                hash: old_h.hash.clone(),
                                root: non_secret_parent_root(&cur_path, run.scrubber),
                                from_dir: old_h.from_dir,
                            });
                        }
                    }
                }
                for dirty_path in &prior_dirty_files {
                    let marker = crate::state::content_hash(dirty_path.as_bytes());
                    if let Some(old_h) = prev
                        .file_hashes
                        .iter()
                        .find(|h| h.path_hash == marker && matches!(h.kind, RecordedKind::File))
                        && let Some((cur_path, false)) = matching_owned(dirty_path, false)
                    {
                        let cur_marker = crate::state::content_hash(cur_path.as_bytes());
                        if !rec.file_hashes.iter().any(|e| e.path_hash == cur_marker) {
                            rec.file_hashes.push(RecordedHashedOutput {
                                path_hash: cur_marker,
                                kind: RecordedKind::File,
                                hash: old_h.hash.clone(),
                                root: non_secret_parent_root(&cur_path, run.scrubber),
                                from_dir: old_h.from_dir,
                            });
                        }
                    }
                }
            }
            merge_recorded(&mut rec, &owned_item_files, &item_step_keys);
            if let Some(prev) = prev_opt {
                for old in prev.files {
                    let still_current = current_covering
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

        // Once an item has succeeded or failed normally, `all_not_found` rollback is
        // impossible: release all temporary backup files, folders, tables, and saved state
        // snapshots immediately rather than holding them for the rest of the loop.
        if counts.done > 0 || counts.failed > 0 {
            all_nf_saved_files.clear();
            all_nf_saved_dirs.clear();
            all_nf_saved_tables.clear();
            all_nf_absent_tables.clear();
            all_nf_seen_tables.clear();
            all_nf_touched_tables.clear();
            all_nf_absent_files.clear();
            all_nf_created_outputs.clear();
            all_nf_saved_states.clear();
            all_nf_touched_states.clear();
            all_nf_seen_files.clear();
            all_nf_backup_root = None;
        }

        next_answers.insert(item_answers_key, answers);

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

        // Persist a checkpoint of `:list_outputs:<block>` after each item once an
        // all-`not_found` fault is no longer possible, so a crash or Ctrl-C part-way
        // through the list never leaves files or folders arc already rewrote looking like
        // user-edited outputs on the next run. Untouched items and uncleaned moved or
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
                &pending_not_found_hashes,
                &pending_moved_files,
                &pending_moved_hashes,
                None,
                run.scrubber,
            );
        }

        if pipeline_timed_out.is_none()
            && inflight_state_err.is_none()
            && idx + 1 < total
            && (item_ran_a_step || item_asked_a_source)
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

    if has_any_sql_inner {
        let _ = crate::block_tables::clear_item(run.db_path);
    }

    // Determine whether every item returned `not_found`, or a pipeline timeout interrupted
    // a run where every item asked so far returned `not_found` (undecided fault), before
    // carrying out any deferred file/state cleanup or recording inner step summaries: both
    // cases restore any files/folders/tables/state modified by earlier inner steps and keep
    // the last good outputs and `:list_outputs:<block>` record untouched.
    let all_not_found = pipeline_timed_out.is_none()
        && counts.failed == 0
        && counts.done == 0
        && counts.not_found == total;
    let undecided_not_found_timeout = pipeline_timed_out.is_some()
        && counts.failed == 0
        && counts.done == 0
        && counts.not_found > 0;
    let rollback_not_found = all_not_found || undecided_not_found_timeout;

    let mut inner_state_err: Option<Error> = inflight_state_err;
    // A list where nothing was found is a fault, so its answers aren't kept: the next run
    // asks about every item again.
    if rollback_not_found {
        next_answers = held_answers.clone();
        for held in next_answers.values_mut() {
            held.not_found = None;
        }
    }
    if next_answers != held_answers
        && let Err(err) = save_item_answers(run.state, &block.name, &next_answers)
    {
        inner_state_err = Some(run.scrubber.scrub_error(err));
    }
    let mut all_nf_restore_errors: Vec<String> = Vec::new();
    if rollback_not_found {
        // Attempt every restoration action independently (files, folders, local DuckDB
        // tables, newly created output removals, and modified per-item state rows) so one
        // failure never leaves remaining outputs or state rows unrestored, and surface all
        // accumulated errors on the `all_not_found` block error.
        for (rel, backup_src, orig_mtime) in all_nf_saved_files {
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
            if std::fs::symlink_metadata(&full)
                .is_ok_and(|m| m.is_file() && m.modified().ok() == orig_mtime)
                && files_equal(&full, &backup_src)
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
            if let Err(e) = std::fs::copy(&backup_src, &full) {
                all_nf_restore_errors.push(format!("could not restore '{rel}': {e}"));
            } else if let Some(mtime) = orig_mtime
                && let Err(e) = set_path_mtime(&full, mtime)
            {
                all_nf_restore_errors.push(format!("could not restore timestamp of '{rel}': {e}"));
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
        for (rel, link_target) in all_nf_saved_symlinks {
            if let Some(parent_rel) = Path::new(&rel)
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
            {
                match escapes_root_via_symlink(run.dir, &parent_rel.to_string_lossy(), false) {
                    Ok(false) => {}
                    Ok(true) => {
                        all_nf_restore_errors.push(format!(
                            "refusing to restore symlink '{rel}': parent escapes the Protocol's folder"
                        ));
                        continue;
                    }
                    Err(e) => {
                        all_nf_restore_errors
                            .push(format!("could not verify parent of symlink '{rel}': {e}"));
                        continue;
                    }
                }
            }
            let full = run.dir.join(&rel);
            if std::fs::symlink_metadata(&full).is_ok_and(|m| m.file_type().is_symlink())
                && std::fs::read_link(&full).ok().as_ref() == Some(&link_target)
            {
                continue;
            }
            if let Some(parent) = full.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                all_nf_restore_errors
                    .push(format!("could not restore parent of symlink '{rel}': {e}"));
                continue;
            }
            match std::fs::symlink_metadata(&full) {
                Ok(meta) if meta.is_dir() => {
                    if let Err(e) = std::fs::remove_dir_all(&full) {
                        all_nf_restore_errors.push(format!(
                            "could not replace directory at symlink '{rel}': {e}"
                        ));
                        continue;
                    }
                }
                Ok(_) => {
                    if let Err(e) = std::fs::remove_file(&full) {
                        all_nf_restore_errors
                            .push(format!("could not replace entry at symlink '{rel}': {e}"));
                        continue;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    all_nf_restore_errors
                        .push(format!("could not inspect entry at symlink '{rel}': {e}"));
                    continue;
                }
            }
            if let Err(e) = create_restored_symlink(&link_target, &full) {
                all_nf_restore_errors.push(format!("could not restore symlink '{rel}': {e}"));
            }
        }
        restore_local_tables_for_rollback(
            run.db_path,
            all_nf_backup_root.as_ref().map(|d| d.path()),
            &all_nf_saved_tables,
            &all_nf_absent_tables,
            &all_nf_touched_tables,
            &mut all_nf_restore_errors,
        );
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
        let mut touched_tool_keys: Vec<String> = Vec::new();
        for (sk, prev) in all_nf_saved_states {
            if !all_nf_touched_states.contains(&sk) {
                continue;
            }
            touched_tool_keys.push(sk.clone());
            let res = match prev {
                Some(row) => run.state.restore_step_state(&sk, &row),
                None => run.state.clear_step_state(&sk).map(|_| ()),
            };
            if let Err(e) = res {
                all_nf_restore_errors.push(format!("could not restore state '{sk}': {e}"));
            }
        }
        if let Err(e) = crate::precondition::clear_tool_stamps(run.dir, &touched_tool_keys) {
            all_nf_restore_errors.push(format!("could not clear tool identities: {e}"));
        }
    } else {
        // Protect every path owned by a surviving item in this run, a declared `inputs:`
        // entry, this block's or another active list block's `for_each.file` source, or a
        // step outside this block before deleting any recorded path.
        // Outside steps keep their declared case and `AssetKind` so files a list wrote
        // inside an outside step's declared `Directory` are still cleaned up when their
        // item leaves, while an outside step's exact file or directory (including uppercase
        // names on case-sensitive volumes) is preserved.
        let mut protected_overlap: Vec<String> =
            normalized_inputs.iter().map(|(_, p)| p.clone()).collect();
        if let Some(ref src_file) = list_source_file {
            protected_overlap.push(src_file.clone());
        }
        for other_block in run.manifest.blocks() {
            if other_block.name == block.name {
                continue;
            }
            if contract::is_condition_skipped(&progress.step_outcomes, &other_block.name) {
                continue;
            }
            if let Some(other_file) = other_block
                .for_each
                .as_ref()
                .and_then(|f| f.file.as_deref())
            {
                protected_overlap.push(crate::manifest::normalize_declared_path(other_file));
            }
        }
        let mut protected_outside: Vec<(String, AssetKind)> = Vec::new();
        for (step_name, sa) in &run.asset_graph.steps {
            if run.manifest.block_of(step_name).map(|b| b.name.as_str())
                == Some(block.name.as_str())
            {
                continue;
            }
            let other_writes_sidecar = step_writes_sidecar(step_name);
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
                            let norm = crate::manifest::normalize_declared_path(raw);
                            protected_outside.push((norm.clone(), kind));
                            if other_writes_sidecar && kind == AssetKind::File {
                                protected_outside
                                    .push((format!("{norm}.arcmeta"), AssetKind::File));
                            }
                        }
                    } else {
                        let norm = crate::manifest::normalize_declared_path(sa.as_written(p));
                        protected_outside.push((norm.clone(), kind));
                        if other_writes_sidecar && kind == AssetKind::File {
                            protected_outside.push((format!("{norm}.arcmeta"), AssetKind::File));
                        }
                    }
                }
            }
        }
        protected_overlap.extend(progress.list_active_files.iter().cloned());
        protected_overlap.extend(active_run_files.iter().cloned());
        for dir in progress
            .list_active_unowned_dirs
            .iter()
            .chain(active_run_unowned_dirs.iter())
        {
            protected_outside.push((dir.clone(), AssetKind::Directory));
        }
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
            let mut cleanup_resolver = PathResolver::new(run.dir);
            // Protect concrete paths (and secret-path hash markers) recorded by other
            // list blocks:
            // - Earlier condition-skipped list blocks do NOT protect paths this block
            //   actively took over via seeding (so `not_found` cleans up the stale file).
            // - Later unevaluated conditional list blocks hold seeded paths in
            //   `deferred_protectors` so cleanup runs once those blocks are skipped and is
            //   cancelled if any answers yes.
            // - Active / unconditional list blocks always protect their recorded paths.
            let mut deferred_file_protectors: Vec<(String, ResolvedPathIndex)> = Vec::new();
            let mut deferred_hash_protectors: Vec<(String, std::collections::HashSet<String>)> =
                Vec::new();
            for other_block in run.manifest.blocks() {
                if other_block.name == block.name {
                    continue;
                }
                let other_skipped =
                    contract::is_condition_skipped(&progress.step_outcomes, &other_block.name);
                let other_pending_conditional = other_block.only_if.is_some()
                    && !progress.step_outcomes.contains_key(&other_block.name);
                let mut def_paths = ResolvedPathIndex::default();
                let mut def_hashes = std::collections::HashSet::new();
                let mut has_deferred = false;
                for rec in load_recorded_outputs(run.state, &other_block.name)?.values() {
                    for f in &rec.files {
                        let norm = crate::manifest::normalize_declared_path(&f.path);
                        let is_seeded =
                            seeded_other_paths.contains_same(&mut cleanup_resolver, &norm);
                        if other_skipped && is_seeded {
                            continue;
                        }
                        if other_pending_conditional && is_seeded {
                            def_paths.insert(&mut cleanup_resolver, &norm);
                            has_deferred = true;
                        } else {
                            protected_overlap.push(norm);
                        }
                    }
                    for h in &rec.file_hashes {
                        let is_seeded = seeded_other_hashes.contains(&h.path_hash);
                        if other_skipped && is_seeded {
                            continue;
                        }
                        if other_pending_conditional && is_seeded {
                            def_hashes.insert(h.path_hash.clone());
                            has_deferred = true;
                        } else {
                            protected_hashes.insert(h.path_hash.clone());
                        }
                    }
                }
                if has_deferred {
                    deferred_file_protectors.push((other_block.name.clone(), def_paths));
                    deferred_hash_protectors.push((other_block.name.clone(), def_hashes));
                }
            }
            let mut protected_overlap_index = ResolvedPathIndex::default();
            for owned in &protected_overlap {
                protected_overlap_index.insert(&mut cleanup_resolver, owned);
            }
            let protected_outside_resolved: Vec<(String, AssetKind)> = protected_outside
                .iter()
                .map(|(owned, kind)| (cleanup_resolver.resolve(owned), *kind))
                .collect();
            let is_protected =
                |resolver: &mut PathResolver<'_>, rel: &str, rec_kind: RecordedKind| {
                    let norm = crate::manifest::normalize_declared_path(rel);
                    if protected_overlap_index
                        .overlapping_path(resolver, &norm)
                        .is_some()
                        || protected_hashes.contains(&crate::state::content_hash(norm.as_bytes()))
                    {
                        return true;
                    }
                    let resolved_norm = resolver.resolve(&norm);
                    protected_outside_resolved
                        .iter()
                        .any(|(owned, owned_kind)| match rec_kind {
                            RecordedKind::File => resolved_writes_clash(
                                run.dir,
                                &resolved_norm,
                                AssetKind::File,
                                owned,
                                *owned_kind,
                            ),
                            RecordedKind::Dir => {
                                let child_of_outside_dir = *owned_kind == AssetKind::Directory
                                    && resolved_is_strict_parent(run.dir, owned, &resolved_norm);
                                resolved_paths_overlap(run.dir, &resolved_norm, owned)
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
            pending_hashed.extend(pending_not_found_hashes.iter().cloned());
            pending_hashed.extend(pending_moved_hashes.iter().cloned());
            if pipeline_timed_out.is_none() && counts.failed == 0 && inner_state_err.is_none() {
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
            let mut first_cleanup_err: Option<Error> = None;
            if !pending_hashed.is_empty() {
                let all_markers: Vec<RecordedHashedOutput> =
                    pending_hashed.iter().map(|(_, h)| h.clone()).collect();
                let mut walk_roots = static_roots.clone();
                for m in &all_markers {
                    if !m.root.is_empty() && !walk_roots.contains(&m.root) {
                        walk_roots.push(m.root.clone());
                    }
                }
                let (resolved, walk_errors) =
                    resolve_hashed_outputs(run.dir, &walk_roots, &all_markers);
                let mut resolved_hashes: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                for rec in resolved {
                    let marker = crate::state::content_hash(rec.path.as_bytes());
                    resolved_hashes.insert(marker.clone());
                    for (owner_key, old_h) in &pending_hashed {
                        if old_h.path_hash == marker {
                            candidates.push((owner_key.clone(), rec.clone(), Some(old_h.clone())));
                        }
                    }
                }
                if let Some(first_walk_err) = walk_errors.into_iter().next() {
                    if first_cleanup_err.is_none() {
                        first_cleanup_err = Some(Error::BlockFailed {
                            step: block.name.clone(),
                            reason: format!(
                                "block '{}': could not inspect output folder during cleanup: \
                                 {first_walk_err}",
                                block.name
                            ),
                        });
                    }
                    for (owner_key, old_h) in &pending_hashed {
                        if !resolved_hashes.contains(&old_h.path_hash)
                            && !protected_hashes.contains(&old_h.path_hash)
                        {
                            let entry = next_outputs.entry(owner_key.clone()).or_default();
                            if !entry
                                .file_hashes
                                .iter()
                                .any(|e| e.path_hash == old_h.path_hash)
                            {
                                entry.file_hashes.push(old_h.clone());
                            }
                        }
                    }
                }
            }

            let is_inside_refused_dir = |rel: &str, refused_dirs: &[String]| {
                refused_dirs
                    .iter()
                    .any(|dir_rel| is_strict_parent_path(run.dir, dir_rel, rel))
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

            let mut refused_dirs: Vec<String> = Vec::new();
            let mut cleaned_paths: Vec<String> = Vec::new();
            let mut cleaned_hashes: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let inner_step_names: Vec<String> =
                inner_steps.iter().map(|s| s.name.clone()).collect();
            for (owner_key, rec, hashed) in &candidates {
                if is_protected(&mut cleanup_resolver, &rec.path, rec.kind) {
                    continue;
                }
                let norm_cand = crate::manifest::normalize_declared_path(&rec.path);
                let cand_hash = hashed.as_ref().map_or_else(
                    || crate::state::content_hash(norm_cand.as_bytes()),
                    |h| h.path_hash.clone(),
                );
                let mut waiting_on: Vec<String> = Vec::new();
                for (other_name, idx) in &deferred_file_protectors {
                    if idx
                        .overlapping_path(&mut cleanup_resolver, &norm_cand)
                        .is_some()
                        && !waiting_on.contains(other_name)
                    {
                        waiting_on.push(other_name.clone());
                    }
                }
                for (other_name, hashes) in &deferred_hash_protectors {
                    if hashes.contains(&cand_hash) && !waiting_on.contains(other_name) {
                        waiting_on.push(other_name.clone());
                    }
                }
                if !waiting_on.is_empty() {
                    let exact_in_waiting = deferred_file_protectors
                        .iter()
                        .any(|(_, idx)| idx.contains_same(&mut cleanup_resolver, &norm_cand))
                        || deferred_hash_protectors
                            .iter()
                            .any(|(_, hashes)| hashes.contains(&cand_hash));
                    if !exact_in_waiting {
                        retain_entry(&mut next_outputs, owner_key, rec, hashed.as_ref());
                    }
                    progress.deferred_list_cleanups.push(DeferredListCleanup {
                        block_name: block.name.clone(),
                        waiting_on_blocks: waiting_on,
                        rec: rec.clone(),
                        hashed: hashed.clone(),
                        inner_steps: inner_step_names.clone(),
                    });
                    continue;
                }
                if is_inside_refused_dir(&rec.path, &refused_dirs) {
                    retain_entry(&mut next_outputs, owner_key, rec, hashed.as_ref());
                    continue;
                }
                match remove_recorded_output(run.dir, &block.name, &rec.path, rec.kind, &rec.hash) {
                    Ok(removed) => {
                        let norm = crate::manifest::normalize_declared_path(&rec.path);
                        let path_hash = hashed.as_ref().map_or_else(
                            || crate::state::content_hash(norm.as_bytes()),
                            |h| h.path_hash.clone(),
                        );
                        cleaned_paths.push(norm);
                        cleaned_hashes.insert(path_hash.clone());
                        if removed && pre_run_output_hashes.contains(&path_hash) {
                            removed_any_output = true;
                        }
                    }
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
            let mut cleared_tool_keys: Vec<(String, String)> = Vec::new();
            for (owner_key, sk) in pending_key_clears {
                if !active_step_keys.contains(sk.as_str()) {
                    match run.state.clear_step_state(&sk) {
                        Ok(true) => {
                            if pre_run_keys.contains(&sk) {
                                removed_any_output = true;
                            }
                            cleared_tool_keys.push((owner_key, sk));
                        }
                        Ok(false) => {
                            cleared_tool_keys.push((owner_key, sk));
                        }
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
            let tool_key_names: Vec<String> =
                cleared_tool_keys.iter().map(|(_, sk)| sk.clone()).collect();
            if let Err(err) = crate::precondition::clear_tool_stamps(run.dir, &tool_key_names) {
                for (owner_key, sk) in cleared_tool_keys {
                    let entry = next_outputs.entry(owner_key).or_default();
                    if !entry.step_keys.contains(&sk) {
                        entry.step_keys.push(sk);
                    }
                }
                if first_cleanup_err.is_none() {
                    first_cleanup_err = Some(Error::BlockFailed {
                        step: block.name.clone(),
                        reason: format!(
                            "block '{}': could not clear tool identities during cleanup: {err}",
                            block.name
                        ),
                    });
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
            // Maintain a single owning list block per path across `:list_outputs:*` so
            // when one conditional or re-ordered list block takes over or rewrites a path
            // previously recorded by another list block, the old record is pruned and
            // cannot later block cleanup or fail with a stale hash mismatch.
            prune_claimed_outputs_from_other_lists(
                run.state,
                run.manifest,
                Some(&block.name),
                &block.name,
                &next_outputs,
                &cleaned_paths,
                &cleaned_hashes,
                &mut cleanup_resolver,
            )?;
            if let Some(err) = first_cleanup_err {
                return Err(err);
            }
            Ok(())
        })();
        if let Err(err) = cleanup_res
            && inner_state_err.is_none()
        {
            inner_state_err = Some(run.scrubber.scrub_error(err));
        }
        progress.list_active_files.extend(active_run_files);
        progress
            .list_active_unowned_dirs
            .extend(active_run_unowned_dirs);
        for tbl in written_tables.keys().chain(sql_table_producers.keys()) {
            progress
                .list_active_tables
                .push((block.name.clone(), tbl.clone()));
        }
        if let Some(yb) = progress
            .yes_blocks
            .iter_mut()
            .find(|yb| yb.name == block.name)
        {
            for tbl in sql_table_producers.keys() {
                yb.assets.push((tbl.clone(), AssetKind::Table));
            }
        }
    }

    // Stack every `done` item's tables from `_arcform_blocks` into `main` in one
    // transaction when the block has no failed items and was not rolled back or timed out.
    let mut tables_republished = false;
    if has_any_sql_inner
        && pipeline_timed_out.is_none()
        && counts.failed == 0
        && !rollback_not_found
        && inner_state_err.is_none()
    {
        match crate::block_tables::block_has_staged_tables(run.db_path, &block.name) {
            Ok(true) => {
                let done_keys: Vec<String> = items
                    .iter()
                    .zip(&item_states)
                    .filter(|(_, st)| st.outcome == "done")
                    .map(|(it, _)| it.key.clone())
                    .collect();
                let pub_sig =
                    crate::state::content_hash(&serde_json::to_vec(&done_keys).unwrap_or_default());
                match run.state.get_step_state(&pub_state_key) {
                    Err(err) => {
                        inner_state_err = Some(run.scrubber.scrub_error(err));
                    }
                    Ok(prior_row) => {
                        let prior_pub_sig = prior_row
                            .filter(|s| s.status == StepStatus::Success)
                            .map(|s| s.artifact_hash);
                        let overwritten_any_sql = block.only_if.is_some()
                            && inner_steps.iter().any(|inner| {
                                inner.sql.is_some()
                                    && remade_by_another_condition(
                                        run.manifest,
                                        run.asset_graph,
                                        run.state,
                                        block,
                                        &inner.name,
                                        this_run(progress),
                                    )
                                    .unwrap_or(true)
                            });
                        let published_missing =
                            match crate::block_tables::all_published_tables_exist(
                                run.db_path,
                                &block.name,
                                &done_keys,
                            ) {
                                Ok(all_exist) => !all_exist,
                                Err(err) => {
                                    inner_state_err = Some(run.scrubber.scrub_error(err));
                                    false
                                }
                            };
                        let need_publish = inner_state_err.is_none()
                            && (any_item_kept_tables
                                || run.force
                                || prior_pub_sig.as_deref() != Some(pub_sig.as_str())
                                || overwritten_any_sql
                                || published_missing);
                        if need_publish {
                            match crate::block_tables::publish_tables(
                                run.db_path,
                                block,
                                &done_keys,
                                &sql_table_producers,
                                &forbidden_tables,
                            ) {
                                Ok(_published) => {
                                    tables_republished = true;
                                    if let Err(err) = run.state.record_step(
                                        &pub_state_key,
                                        RanWith {
                                            sql_hash: "list:tables",
                                            artifact_hash: &pub_sig,
                                            ..RanWith::default()
                                        },
                                        StepStatus::Success,
                                    ) {
                                        inner_state_err = Some(run.scrubber.scrub_error(err));
                                    }
                                }
                                Err(err) => {
                                    inner_state_err = Some(run.scrubber.scrub_error(err));
                                }
                            }
                        }
                    }
                }
            }
            Ok(false) => {}
            Err(err) => {
                inner_state_err = Some(run.scrubber.scrub_error(err));
            }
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
        let step_republished = tables_republished && inner.sql.is_some();
        if !rollback_not_found
            && inner_state_err.is_none()
            && (state_str == "success" || state_str == "skipped")
        {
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
                // When another conditional block making the same asset has run more
                // recently than this step's summary row (for example `full` -> `incr` ->
                // `full`, even across a failed middle run), advance this step's summary
                // row so downstream multi-producer readers rebuild against this block's
                // files rather than keeping the other block's data.
                let overwritten_since = block.only_if.is_some()
                    && remade_by_another_condition(
                        run.manifest,
                        run.asset_graph,
                        run.state,
                        block,
                        &inner.name,
                        this_run(progress),
                    )?;
                let prior_same = !agg.has_non_file_outputs
                    && !agg.item_file_hashes.is_empty()
                    && !overwritten_since
                    && prior_state.as_ref().is_some_and(|prev| {
                        prev.status == StepStatus::Success && prev.artifact_hash == summary_hash
                    });
                if state_str == "skipped" {
                    if prior_same && !removed_any_output && !step_republished {
                        return Ok(false);
                    }
                    let summary_ts = prior_state
                        .filter(|s| s.status == StepStatus::Success)
                        .map(|s| s.last_run_at);
                    let mut behind = removed_any_output || overwritten_since || step_republished;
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
                if !prior_same || removed_any_output || step_republished || run.force {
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
        // Keep `step.check` and `run.checks` consistent with `state_str == "failed"` when
        // a check step ran for earlier items and was then interrupted by a pipeline
        // timeout or failed while persisting summary state.
        let mut step_check = agg.check_agg.clone();
        if inner.is_check()
            && state_str == "failed"
            && step_check
                .as_ref()
                .is_none_or(|c| c.success || (c.error.is_none() && c.severity == "warn"))
        {
            let fallback;
            let err_for_check: &Error = if let Some(ref err) = pipeline_timed_out {
                err
            } else if let Some(ref err) = inner_state_err {
                err
            } else {
                fallback = Error::BlockFailed {
                    step: inner.name.clone(),
                    reason: step_error
                        .clone()
                        .unwrap_or_else(|| format!("step '{}' failed", inner.name)),
                };
                &fallback
            };
            let mut c = crate::check::not_run(inner, err_for_check);
            run.scrubber.scrub_check_section(&mut c);
            fold_item_check(&mut step_check, c);
        }
        run.stream.step(&inner.name, state_str);
        progress.step_outcomes.insert(
            inner.name.clone(),
            StepOutcome {
                state: state_str.to_string(),
                attempts: agg.attempts,
                skip_reason: (state_str == "skipped").then_some(SkipReason::HashClean),
                error: step_error,
                start_sec: agg.first_start,
                duration_sec: (agg.ran > 0).then_some(agg.total_duration),
                report: None,
                check: step_check,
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
        if !all_nf_restore_errors.is_empty() {
            let restore_msg = run.scrubber.scrub(&all_nf_restore_errors.join("; "));
            terminal::eprintln_warning_scrubbed(
                format!("block '{}': rollback error: {restore_msg}", block.name),
                run.scrubber,
            );
            outcome_err.push_str(&format!("; rollback error: {restore_msg}"));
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
    // content hash over `<block>_items` including ordered column names/values and
    // `attempts` (excluding only wall-clock `asked_at`, which is handled separately for
    // downstream readers that select it).
    let items_hash = {
        let snapshot: Vec<_> = item_states
            .iter()
            .map(|it| {
                let ordered_values: Vec<(&String, &serde_json::Value)> = it.values.iter().collect();
                serde_json::json!({
                    "key": &it.key,
                    "values": ordered_values,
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
    let has_asked_at = item_states.iter().any(|it| it.asked_at.is_some());
    let asked_at_fp = if has_asked_at {
        let pairs: Vec<(&str, Option<&str>)> = item_states
            .iter()
            .map(|it| (it.key.as_str(), it.asked_at.as_deref()))
            .collect();
        let bytes = serde_json::to_vec(&pairs).unwrap_or_default();
        crate::state::content_hash(&bytes)
    } else {
        String::new()
    };
    let prev_block_state = match run.state.get_step_state(&block.name) {
        Ok(prev) => prev,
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
    let block_prior_same = prev_block_state.as_ref().is_some_and(|prev| {
        prev.status == StepStatus::Success
            && prev.sql_hash == block_sql_hash
            && prev.artifact_hash == items_hash
    });
    let asked_at_changed = asked_any_source
        || prev_block_state
            .as_ref()
            .is_some_and(|prev| prev.param_hash != asked_at_fp);
    let mut effective_asked_at_changed_at = prev_block_state
        .as_ref()
        .map(|prev| prev.remote_state.clone())
        .unwrap_or_default();
    let state_write_res = if !block_prior_same || run.force {
        effective_asked_at_changed_at.clear();
        run.state.record_step(
            &block.name,
            RanWith {
                sql_hash: block_sql_hash,
                artifact_hash: &items_hash,
                param_hash: &asked_at_fp,
                remote_state: "",
                ..RanWith::default()
            },
            StepStatus::Success,
        )
    } else if asked_at_changed {
        let changed_at = utc_now_timestamp();
        let mut updated = prev_block_state
            .clone()
            .expect("block_prior_same implies previous state row");
        updated.param_hash = asked_at_fp.clone();
        updated.remote_state = changed_at.clone();
        effective_asked_at_changed_at = changed_at;
        run.state.restore_step_state(&block.name, &updated)
    } else {
        Ok(())
    };
    let state_write_res = state_write_res.and_then(|()| {
        if block.only_if.is_some() {
            record_block_run(run.state, &block_finished_state_key(&block.name), progress)?;
        }
        Ok(())
    });
    if let Err(err) = state_write_res {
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
    // `asked_at` was refreshed in this run, transitioned between timestamp and `NULL`,
    // or changed in an earlier run whose downstream reader did not finish yet.
    if block_prior_same && (asked_at_changed || !effective_asked_at_changed_at.is_empty()) {
        let items_tbl = crate::block::normalize_local_table_ident(&format!("{}_items", block.name));
        let mut stale_readers: Vec<String> = Vec::new();
        for leaf in &leaves {
            if run.manifest.block_of(&leaf.name).map(|b| b.name.as_str())
                == Some(block.name.as_str())
            {
                continue;
            }
            let reads_items = run.asset_graph.steps.get(&leaf.name).is_some_and(|sa| {
                sa.reads
                    .iter()
                    .any(|r| crate::block::normalize_local_table_ident(r) == items_tbl)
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
                let stale = asked_at_changed
                    || match run.state.get_step_state(&leaf.name) {
                        Ok(Some(st)) if st.status == StepStatus::Success => {
                            pad_utc_timestamp(&st.last_run_at)
                                < pad_utc_timestamp(&effective_asked_at_changed_at)
                        }
                        _ => true,
                    };
                if stale {
                    stale_readers.push(leaf.name.clone());
                }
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

/// The id of the run under way.
fn this_run(progress: &Progress) -> &str {
    progress
        .env_map
        .get(super::RUN_ID_ENV)
        .map_or("", String::as_str)
}

/// A conditional block's row for the last run in which it said yes and started its steps.
fn block_started_state_key(block_name: &str) -> String {
    format!(":block_started:{block_name}")
}

/// A conditional block's row for the last run in which it finished.
fn block_finished_state_key(block_name: &str) -> String {
    format!(":block_finished:{block_name}")
}

/// Record that a conditional block started or finished in this run.
fn record_block_run(
    state: &dyn crate::state::StateBackend,
    key: &str,
    progress: &Progress,
) -> Result<()> {
    state.record_step(
        key,
        RanWith {
            artifact_hash: this_run(progress),
            ..RanWith::default()
        },
        StepStatus::Success,
    )
}

/// Whether another conditional block may have written over what `inner`, a step of `block`,
/// made: the two make something in common, and the other has started in a run since the last
/// one `block` finished.
///
/// Two blocks that both say yes in one run share nothing, or that run is refused, so a start
/// in the run `block` last finished, or in `this_run`, is no sign of it. It stays true until
/// `block` finishes, since a run that stops part-way may have reached some of its items and
/// steps and not others. A start and a finish at the same instant count as written over,
/// since running a step again is the safe side.
pub(super) fn remade_by_another_condition(
    manifest: &crate::manifest::Manifest,
    asset_graph: &crate::asset::AssetGraph,
    state: &dyn crate::state::StateBackend,
    block: &crate::manifest::Step,
    inner: &str,
    this_run: &str,
) -> Result<bool> {
    let Some(sa) = asset_graph.steps.get(inner) else {
        return Ok(false);
    };
    let makes_the_same = |other: &crate::manifest::Step| {
        asset_graph.steps.get(&other.name).is_some_and(|theirs| {
            sa.creates.iter().any(|asset| {
                let kind = sa
                    .declared_kind
                    .get(asset)
                    .copied()
                    .unwrap_or(AssetKind::Table);
                // A list's tables are a pattern (`clean_*`) and a block's may be one name
                // it covers, whichever side asks.
                let bare = |name: &str| !name.contains(['/', '\\']);
                theirs.feeds_read(asset, kind)
                    || (bare(asset)
                        && theirs.creates.iter().any(|made| {
                            bare(made)
                                && crate::asset_kind::component_patterns_meet(
                                    asset.strip_prefix("main.").unwrap_or(asset),
                                    made.strip_prefix("main.").unwrap_or(made),
                                )
                        }))
            }) || sa
                .through_creates
                .iter()
                .any(|table| theirs.through_creates.contains(table))
        })
    };
    let finished = state.get_step_state(&block_finished_state_key(&block.name))?;
    // top level: a conditional block is always a top-level entry.
    for other in manifest.top_level_steps() {
        if other.only_if.is_none()
            || other.name == block.name
            || !other
                .steps
                .as_deref()
                .unwrap_or_default()
                .iter()
                .any(makes_the_same)
        {
            continue;
        }
        let Some(started) = state.get_step_state(&block_started_state_key(&other.name))? else {
            continue;
        };
        let started_in = started.artifact_hash.as_str();
        if started_in != this_run
            && finished.as_ref().is_none_or(|mine| {
                started_in != mine.artifact_hash
                    && pad_utc_timestamp(&started.last_run_at)
                        >= pad_utc_timestamp(&mine.last_run_at)
            })
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a recorded list output is a regular file or a directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) enum RecordedKind {
    File,
    Dir,
}

/// One plain (non-secret) output path recorded for an item of a `for_each` block.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct RecordedOutput {
    pub(super) path: String,
    pub(super) kind: RecordedKind,
    /// For `Dir`: `hash_dir_for_cleanup` when arc wrote the directory. For `File`:
    /// SHA-256 hex digest of the file's bytes when arc wrote it.
    pub(super) hash: String,
    /// `true` for child files tracked inside a pre-existing unowned directory output.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) from_dir: bool,
}

/// One secret-bearing output recorded only by the SHA-256 digest of its normalised path.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct RecordedHashedOutput {
    pub(super) path_hash: String,
    pub(super) kind: RecordedKind,
    pub(super) hash: String,
    /// Longest non-secret parent directory prefix under the Protocol folder where this
    /// output lived, so moving a secret output to a different folder in a later run still
    /// locates and removes the old file without ever storing any secret component.
    #[serde(default)]
    pub(super) root: String,
    /// `true` for child files tracked inside a pre-existing unowned directory output.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) from_dir: bool,
}

/// A seeded cleanup candidate deferred while later conditional list blocks that also
/// recorded the path have not yet evaluated their `only_if:` condition.
pub(super) struct DeferredListCleanup {
    pub(super) block_name: String,
    pub(super) waiting_on_blocks: Vec<String>,
    pub(super) rec: RecordedOutput,
    pub(super) hashed: Option<RecordedHashedOutput>,
    pub(super) inner_steps: Vec<String>,
}

/// Resolve any deferred list cleanups that were waiting on `skipped_block`: once every
/// waiting conditional block has been skipped (and before any downstream step reads the
/// files), verify and delete the file, prune it from other list blocks' `:list_outputs`
/// records, and advance the originating list's inner step summary rows.
fn resolve_deferred_list_cleanups_on_skip(
    run: &mut StepRun<'_>,
    skipped_block: &str,
    progress: &mut Progress,
) -> Result<()> {
    let mut remaining = Vec::new();
    let mut ready = Vec::new();
    for mut item in std::mem::take(&mut progress.deferred_list_cleanups) {
        item.waiting_on_blocks.retain(|b| b != skipped_block);
        if item.waiting_on_blocks.is_empty() {
            ready.push(item);
        } else {
            remaining.push(item);
        }
    }
    progress.deferred_list_cleanups = remaining;
    ready.sort_by_key(|d| {
        let norm = crate::manifest::normalize_declared_path(&d.rec.path);
        (
            matches!(d.rec.kind, RecordedKind::File),
            norm.split('/').count(),
            norm.len(),
        )
    });
    let mut resolver = PathResolver::new(run.dir);
    let mut active_claimed = ResolvedPathIndex::default();
    for active in &progress.list_active_files {
        active_claimed.insert(&mut resolver, active);
    }
    let active_unowned_dirs: Vec<String> = progress
        .list_active_unowned_dirs
        .iter()
        .map(|d| resolver.resolve(d))
        .collect();
    let leaves = run.manifest.leaves();
    let empty_claimed = std::collections::BTreeMap::new();
    let mut block_errors: IndexMap<String, Error> = IndexMap::new();
    let mut refused_dirs: Vec<String> = Vec::new();
    let mut steps_to_bump: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    for item in ready {
        let norm_item = crate::manifest::normalize_declared_path(&item.rec.path);
        if active_claimed
            .overlapping_path(&mut resolver, &norm_item)
            .is_some()
        {
            continue;
        }
        let resolved_item = resolver.resolve(&norm_item);
        if active_unowned_dirs.iter().any(|dir| {
            resolved_writes_clash(
                run.dir,
                &resolved_item,
                AssetKind::File,
                dir,
                AssetKind::Directory,
            )
        }) {
            continue;
        }
        if refused_dirs
            .iter()
            .any(|dir_rel| is_strict_parent_path(run.dir, dir_rel, &norm_item))
        {
            continue;
        }
        match remove_recorded_output(
            run.dir,
            &item.block_name,
            &item.rec.path,
            item.rec.kind,
            &item.rec.hash,
        ) {
            Ok(removed) => {
                let path_hash = item.hashed.as_ref().map_or_else(
                    || crate::state::content_hash(norm_item.as_bytes()),
                    |h| h.path_hash.clone(),
                );
                let cleaned_paths = vec![norm_item];
                let mut cleaned_hashes = std::collections::HashSet::new();
                cleaned_hashes.insert(path_hash);
                if let Err(err) = prune_claimed_outputs_from_other_lists(
                    run.state,
                    run.manifest,
                    None,
                    &item.block_name,
                    &empty_claimed,
                    &cleaned_paths,
                    &cleaned_hashes,
                    &mut resolver,
                ) {
                    block_errors
                        .entry(item.block_name.clone())
                        .or_insert_with(|| run.scrubber.scrub_error(err));
                }
                if removed {
                    for inner_step in item.inner_steps {
                        steps_to_bump
                            .entry(inner_step)
                            .or_insert_with(|| item.block_name.clone());
                    }
                }
            }
            Err(err) => {
                if matches!(item.rec.kind, RecordedKind::Dir) {
                    refused_dirs.push(norm_item);
                }
                block_errors
                    .entry(item.block_name.clone())
                    .or_insert_with(|| run.scrubber.scrub_error(err));
            }
        }
    }
    for (step_name, owner_block) in steps_to_bump {
        match run.state.get_step_state(&step_name) {
            Ok(Some(prev)) => {
                if let Err(err) = run.state.record_step(
                    &step_name,
                    RanWith {
                        sql_hash: &prev.sql_hash,
                        artifact_hash: &prev.artifact_hash,
                        param_hash: &prev.param_hash,
                        remote_state: &prev.remote_state,
                        pack_hash: &prev.pack_hash,
                        ..RanWith::default()
                    },
                    prev.status,
                ) {
                    block_errors
                        .entry(owner_block.clone())
                        .or_insert_with(|| run.scrubber.scrub_error(err));
                }
            }
            Ok(None) => {}
            Err(err) => {
                block_errors
                    .entry(owner_block.clone())
                    .or_insert_with(|| run.scrubber.scrub_error(err));
            }
        }
        progress.live_stale.extend(downstream_for_step(
            &step_name,
            &leaves,
            run.dir,
            run.asset_graph,
        ));
    }
    for (failed_block, err) in &block_errors {
        let err_text = step_error_text(err, run.scrubber);
        println!(
            "{}",
            terminal::format_verb_line(
                run.stdout_style,
                VerbTone::Fail,
                "Failed",
                failed_block,
                None,
                None,
            )
        );
        run.stream.step(failed_block, "failed");
        if let Some(outcome) = progress.step_outcomes.get_mut(failed_block) {
            outcome.state = "failed".to_string();
            outcome.skip_reason = None;
            outcome.error = Some(err_text);
        }
        let prev = run.state.get_step_state(failed_block).ok().flatten();
        let _ = run.state.record_step(
            failed_block,
            RanWith {
                sql_hash: prev.as_ref().map_or("list:failed", |s| s.sql_hash.as_str()),
                artifact_hash: prev.as_ref().map_or("", |s| s.artifact_hash.as_str()),
                param_hash: prev.as_ref().map_or("", |s| s.param_hash.as_str()),
                remote_state: prev.as_ref().map_or("", |s| s.remote_state.as_str()),
                ..RanWith::default()
            },
            StepStatus::Failed,
        );
    }
    if let Some((_, err)) = block_errors.into_iter().next() {
        return Err(err);
    }
    Ok(())
}

/// Transfer recorded outputs (and secret-path hash markers) between item keys of the same
/// block before the item loop runs: whenever a prior key recorded a path (or a child file
/// recorded from a pre-existing unowned directory) that the prior key no longer declares in
/// this run, and another current item now declares that path (or that directory), move the
/// record and its original recorded hash to the receiving item. Resolves and indexes item
/// paths once via `resolver` so transfers scale linearly with the number of paths.
fn transfer_prior_outputs_between_keys(
    resolver: &mut PathResolver<'_>,
    block_name: &str,
    items: &[crate::block::Item],
    filled_writes: &[Vec<(String, AssetKind)>],
    prior_outputs: &mut std::collections::BTreeMap<String, RecordedItemOutputs>,
    scrubber: &crate::secrets::SecretScrubber,
) {
    struct ItemWriteSpec {
        rec_key: String,
        dirs: Vec<String>,
        file_markers: std::collections::HashSet<String>,
        dir_markers: std::collections::HashSet<String>,
    }

    let mut files_by_lower: HashMap<String, Vec<(usize, String)>> = HashMap::new();
    let mut dirs_by_lower: HashMap<String, Vec<(usize, String)>> = HashMap::new();
    let mut file_marker_owner: HashMap<String, usize> = HashMap::new();
    let mut dir_marker_owner: HashMap<String, usize> = HashMap::new();
    let mut item_specs: Vec<ItemWriteSpec> = Vec::with_capacity(items.len());
    for (idx, (item, writes)) in items.iter().zip(filled_writes.iter()).enumerate() {
        let rec_key = super::step_run::item_state_key(block_name, &item.key, scrubber);
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        for (rel, kind) in writes {
            let norm = crate::manifest::normalize_declared_path(rel);
            match kind {
                AssetKind::Directory => {
                    let resolved = resolver.resolve(&norm);
                    dirs_by_lower
                        .entry(resolved.to_lowercase())
                        .or_default()
                        .push((idx, resolved));
                    dirs.push(norm);
                }
                AssetKind::File => {
                    for cand in [format!("{norm}.arcmeta"), norm] {
                        let resolved = resolver.resolve(&cand);
                        files_by_lower
                            .entry(resolved.to_lowercase())
                            .or_default()
                            .push((idx, resolved));
                        files.push(cand);
                    }
                }
                _ => {}
            }
        }
        let file_markers: std::collections::HashSet<String> = files
            .iter()
            .map(|p| crate::state::content_hash(p.as_bytes()))
            .collect();
        for m in &file_markers {
            file_marker_owner.entry(m.clone()).or_insert(idx);
        }
        let dir_markers: std::collections::HashSet<String> = dirs
            .iter()
            .map(|p| crate::state::content_hash(p.as_bytes()))
            .collect();
        for m in &dir_markers {
            dir_marker_owner.entry(m.clone()).or_insert(idx);
        }
        item_specs.push(ItemWriteSpec {
            rec_key,
            dirs,
            file_markers,
            dir_markers,
        });
    }

    let dir = resolver.dir;
    let mut dir_child_markers: HashMap<String, std::collections::HashSet<String>> = HashMap::new();
    let mut dir_contains_hash = |dir_rel: &str, path_hash: &str| -> bool {
        let set = dir_child_markers
            .entry(dir_rel.to_string())
            .or_insert_with(|| {
                let base = dir.join(dir_rel);
                let mut markers = std::collections::HashSet::new();
                if !std::fs::symlink_metadata(&base).is_ok_and(|m| m.is_dir()) {
                    return markers;
                }
                let mut stack = vec![base.clone()];
                while let Some(cur) = stack.pop() {
                    let Ok(read_dir) = std::fs::read_dir(&cur) else {
                        continue;
                    };
                    for entry in read_dir.flatten() {
                        let path = entry.path();
                        let Ok(ft) = entry.file_type() else {
                            continue;
                        };
                        if ft.is_symlink() {
                            continue;
                        }
                        if ft.is_dir() {
                            stack.push(path);
                        } else if ft.is_file()
                            && let Ok(rel) = path.strip_prefix(&base)
                        {
                            let rel_str = rel
                                .to_string_lossy()
                                .replace(std::path::MAIN_SEPARATOR, "/");
                            let full_rel = crate::manifest::normalize_declared_path(&format!(
                                "{dir_rel}/{rel_str}"
                            ));
                            markers.insert(crate::state::content_hash(full_rel.as_bytes()));
                        }
                    }
                }
                markers
            });
        set.contains(path_hash)
    };

    let mut find_file_claimant = |rec: &RecordedOutput,
                                  self_idx: Option<usize>|
     -> (bool, Option<usize>) {
        let rec_r = resolver.resolve(&rec.path);
        let mut self_claimed = false;
        let mut lowest: Option<usize> = None;
        let mut visit = |bucket: Option<&Vec<(usize, String)>>, target: &str| {
            if let Some(entries) = bucket {
                for (idx, cand_r) in entries {
                    if cand_r == target || same_file_on_disk(&dir.join(cand_r), &dir.join(target)) {
                        if Some(*idx) == self_idx {
                            self_claimed = true;
                        }
                        lowest = Some(lowest.map_or(*idx, |cur| cur.min(*idx)));
                    }
                }
            }
        };
        match rec.kind {
            RecordedKind::Dir => {
                visit(dirs_by_lower.get(&rec_r.to_lowercase()), &rec_r);
            }
            RecordedKind::File => {
                visit(files_by_lower.get(&rec_r.to_lowercase()), &rec_r);
                if rec.from_dir {
                    let mut cur = rec_r.as_str();
                    while let Some(slash) = cur.rfind('/') {
                        let parent_r = &cur[..slash];
                        visit(dirs_by_lower.get(&parent_r.to_lowercase()), parent_r);
                        cur = parent_r;
                    }
                }
            }
        }
        (self_claimed, lowest)
    };

    let rec_key_to_idx: HashMap<&str, usize> = item_specs
        .iter()
        .enumerate()
        .map(|(i, spec)| (spec.rec_key.as_str(), i))
        .collect();

    let source = std::mem::take(prior_outputs);
    let mut transferred: std::collections::BTreeMap<String, RecordedItemOutputs> =
        std::collections::BTreeMap::new();
    for (old_key, mut old) in source {
        let self_idx = rec_key_to_idx.get(old_key.as_str()).copied();
        let mut keep_files = Vec::new();
        for rec in std::mem::take(&mut old.files) {
            let (self_claimed, target) = find_file_claimant(&rec, self_idx);
            if !self_claimed && let Some(target_idx) = target {
                transferred
                    .entry(item_specs[target_idx].rec_key.clone())
                    .or_default()
                    .files
                    .push(rec);
            } else {
                keep_files.push(rec);
            }
        }
        old.files = keep_files;

        let mut keep_hashes = Vec::new();
        for h in std::mem::take(&mut old.file_hashes) {
            let self_claimed = self_idx.is_some_and(|idx| {
                let spec = &item_specs[idx];
                match h.kind {
                    RecordedKind::Dir => spec.dir_markers.contains(&h.path_hash),
                    RecordedKind::File => {
                        spec.file_markers.contains(&h.path_hash)
                            || (h.from_dir
                                && spec.dirs.iter().any(|d| dir_contains_hash(d, &h.path_hash)))
                    }
                }
            });
            let target = if self_claimed {
                None
            } else {
                match h.kind {
                    RecordedKind::Dir => dir_marker_owner.get(&h.path_hash).copied(),
                    RecordedKind::File => {
                        let direct = file_marker_owner.get(&h.path_hash).copied();
                        let from_dir_idx = if h.from_dir {
                            item_specs.iter().enumerate().find_map(|(i, spec)| {
                                spec.dirs
                                    .iter()
                                    .any(|d| dir_contains_hash(d, &h.path_hash))
                                    .then_some(i)
                            })
                        } else {
                            None
                        };
                        match (direct, from_dir_idx) {
                            (Some(a), Some(b)) => Some(a.min(b)),
                            (a, b) => a.or(b),
                        }
                    }
                }
            };
            if let Some(target_idx) = target {
                transferred
                    .entry(item_specs[target_idx].rec_key.clone())
                    .or_default()
                    .file_hashes
                    .push(h);
            } else {
                keep_hashes.push(h);
            }
        }
        old.file_hashes = keep_hashes;

        prior_outputs.insert(old_key, old);
    }
    for (target_key, moved) in transferred {
        let entry = prior_outputs.entry(target_key).or_default();
        entry.files.extend(moved.files);
        entry.file_hashes.extend(moved.file_hashes);
    }
}

/// Seed `prior_outputs` with matching records from OTHER list blocks' `:list_outputs` when
/// an item moves from another list block into `block_name`, preserving arc ownership and
/// original recorded hashes across precondition-gated skips without adopting hand-placed
/// files that no list block ever wrote. Indexes `other_records` once via `resolver` so
/// seeding scales linearly with the number of paths rather than quadratically.
fn seed_prior_outputs_from_other_lists(
    resolver: &mut PathResolver<'_>,
    block_name: &str,
    items: &[crate::block::Item],
    filled_writes: &[Vec<(String, AssetKind)>],
    other_records: &[RecordedItemOutputs],
    prior_outputs: &mut std::collections::BTreeMap<String, RecordedItemOutputs>,
    scrubber: &crate::secrets::SecretScrubber,
) -> (ResolvedPathIndex, std::collections::HashSet<String>) {
    let mut seeded_paths = ResolvedPathIndex::default();
    let mut seeded_hashes: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut other_files_by_lower: HashMap<String, Vec<(String, &RecordedOutput)>> = HashMap::new();
    let mut other_from_dir_by_parent: HashMap<String, Vec<(String, &RecordedOutput)>> =
        HashMap::new();
    let mut other_hashes_by_marker: HashMap<&str, Vec<&RecordedHashedOutput>> = HashMap::new();
    for other in other_records {
        for rec in &other.files {
            let resolved = resolver.resolve(&rec.path);
            let rl = resolved.to_lowercase();
            if rec.from_dir && matches!(rec.kind, RecordedKind::File) {
                let mut cur = resolved.as_str();
                while let Some(slash) = cur.rfind('/') {
                    let parent_r = &cur[..slash];
                    other_from_dir_by_parent
                        .entry(parent_r.to_lowercase())
                        .or_default()
                        .push((parent_r.to_string(), rec));
                    cur = parent_r;
                }
            }
            other_files_by_lower
                .entry(rl)
                .or_default()
                .push((resolved, rec));
        }
        for h in &other.file_hashes {
            other_hashes_by_marker
                .entry(h.path_hash.as_str())
                .or_default()
                .push(h);
        }
    }

    let dir = resolver.dir;
    let push_plain = |entry: &mut RecordedItemOutputs,
                      resolved_seen: &mut HashMap<String, Vec<(RecordedKind, String)>>,
                      rec: &RecordedOutput,
                      resolved_rec: &str| {
        let rl = resolved_rec.to_lowercase();
        let bucket = resolved_seen.entry(rl).or_default();
        if !bucket.iter().any(|(k, p)| {
            *k == rec.kind
                && (p == resolved_rec || same_file_on_disk(&dir.join(p), &dir.join(resolved_rec)))
        }) {
            bucket.push((rec.kind, resolved_rec.to_string()));
            entry.files.push(rec.clone());
        }
    };

    for (item, writes) in items.iter().zip(filled_writes.iter()) {
        let rec_key = super::step_run::item_state_key(block_name, &item.key, scrubber);
        let mut resolved_seen: HashMap<String, Vec<(RecordedKind, String)>> = HashMap::new();
        if let Some(existing) = prior_outputs.get(&rec_key) {
            for e in &existing.files {
                let r = resolver.resolve(&e.path);
                resolved_seen
                    .entry(r.to_lowercase())
                    .or_default()
                    .push((e.kind, r));
            }
        }
        for (rel, kind) in writes {
            let norm = crate::manifest::normalize_declared_path(rel);
            let candidates: Vec<(String, RecordedKind)> = match kind {
                AssetKind::Directory => vec![(norm, RecordedKind::Dir)],
                AssetKind::File => vec![
                    (format!("{norm}.arcmeta"), RecordedKind::File),
                    (norm, RecordedKind::File),
                ],
                _ => continue,
            };
            for (cand, want_kind) in candidates {
                let target_r = resolver.resolve(&cand);
                let target_l = target_r.to_lowercase();
                if let Some(bucket) = other_files_by_lower.get(&target_l) {
                    for (rec_r, rec) in bucket {
                        if rec.kind == want_kind
                            && (rec_r == &target_r
                                || same_file_on_disk(&dir.join(rec_r), &dir.join(&target_r)))
                        {
                            let entry = prior_outputs.entry(rec_key.clone()).or_default();
                            push_plain(entry, &mut resolved_seen, rec, rec_r);
                            seeded_paths.insert(resolver, &rec.path);
                            seeded_hashes.insert(crate::state::content_hash(
                                crate::manifest::normalize_declared_path(&rec.path).as_bytes(),
                            ));
                        }
                    }
                }
                if matches!(want_kind, RecordedKind::Dir)
                    && let Some(bucket) = other_from_dir_by_parent.get(&target_l)
                {
                    for (parent_r, rec) in bucket {
                        if parent_r == &target_r
                            || same_file_on_disk(&dir.join(parent_r), &dir.join(&target_r))
                        {
                            let rec_r = resolver.resolve(&rec.path);
                            let entry = prior_outputs.entry(rec_key.clone()).or_default();
                            push_plain(entry, &mut resolved_seen, rec, &rec_r);
                            seeded_paths.insert(resolver, &rec.path);
                            seeded_hashes.insert(crate::state::content_hash(
                                crate::manifest::normalize_declared_path(&rec.path).as_bytes(),
                            ));
                        }
                    }
                }
                let marker = crate::state::content_hash(cand.as_bytes());
                if let Some(bucket) = other_hashes_by_marker.get(marker.as_str()) {
                    for h in bucket {
                        if h.kind == want_kind {
                            let entry = prior_outputs.entry(rec_key.clone()).or_default();
                            if !entry
                                .file_hashes
                                .iter()
                                .any(|e| e.path_hash == h.path_hash && e.kind == h.kind)
                            {
                                entry.file_hashes.push((*h).clone());
                            }
                            seeded_hashes.insert(h.path_hash.clone());
                        }
                    }
                }
            }
        }
    }
    (seeded_paths, seeded_hashes)
}

/// Remove any path (or secret path-hash marker) now recorded in `claimed_outputs` or
/// cleanly deleted during this block's cleanup (`cleaned_paths` / `cleaned_hashes`) from
/// every other list block's `:list_outputs:<other>` record so no two list blocks retain
/// conflicting or stale hashes for the same output path.
#[allow(clippy::too_many_arguments)]
fn prune_claimed_outputs_from_other_lists(
    state: &dyn crate::state::StateBackend,
    manifest: &Manifest,
    skip_block: Option<&str>,
    caller_block: &str,
    claimed_outputs: &std::collections::BTreeMap<String, RecordedItemOutputs>,
    cleaned_paths: &[String],
    cleaned_hashes: &std::collections::HashSet<String>,
    resolver: &mut PathResolver<'_>,
) -> Result<()> {
    let mut claimed_paths = ResolvedPathIndex::default();
    let mut claimed_hashes: std::collections::HashSet<String> = cleaned_hashes.clone();
    for norm in cleaned_paths {
        claimed_paths.insert(resolver, norm);
    }
    for rec in claimed_outputs.values() {
        for f in &rec.files {
            let norm = crate::manifest::normalize_declared_path(&f.path);
            claimed_paths.insert(resolver, &norm);
            claimed_hashes.insert(crate::state::content_hash(norm.as_bytes()));
        }
        for h in &rec.file_hashes {
            claimed_hashes.insert(h.path_hash.clone());
        }
    }
    for other_block in manifest.blocks() {
        if skip_block == Some(other_block.name.as_str()) || other_block.for_each.is_none() {
            continue;
        }
        let mut other_outputs = load_recorded_outputs(state, &other_block.name)?;
        let mut changed = false;
        for entry in other_outputs.values_mut() {
            let orig_files = entry.files.len();
            entry.files.retain(|f| {
                let norm = crate::manifest::normalize_declared_path(&f.path);
                !claimed_paths.contains_same(resolver, &norm)
                    && !claimed_hashes.contains(&crate::state::content_hash(norm.as_bytes()))
            });
            if entry.files.len() != orig_files {
                changed = true;
            }
            let orig_hashes = entry.file_hashes.len();
            entry
                .file_hashes
                .retain(|h| !claimed_hashes.contains(&h.path_hash));
            if entry.file_hashes.len() != orig_hashes {
                changed = true;
            }
        }
        if changed {
            other_outputs.retain(|_, e| {
                !e.files.is_empty() || !e.file_hashes.is_empty() || !e.step_keys.is_empty()
            });
            let json = serde_json::to_string(&other_outputs).map_err(|e| {
                Error::StateBackend(format!(
                    "block '{}': could not serialize pruned item outputs for '{}': {e}",
                    caller_block, other_block.name
                ))
            })?;
            state.record_step(
                &list_outputs_state_key(&other_block.name),
                RanWith {
                    sql_hash: "list:outputs",
                    artifact_hash: &json,
                    ..RanWith::default()
                },
                StepStatus::Success,
            )?;
        }
    }
    Ok(())
}

/// Longest non-secret parent folder prefix of `rel` (or `"."` if the first component
/// already carries a secret or `rel` has no parent folder).
fn non_secret_parent_root(rel: &str, scrubber: &crate::secrets::SecretScrubber) -> String {
    let norm = crate::manifest::normalize_declared_path(rel);
    let mut parts: Vec<&str> = norm.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() <= 1 {
        return ".".to_string();
    }
    parts.pop();
    let mut prefix: Vec<&str> = Vec::new();
    for comp in parts {
        let candidate = if prefix.is_empty() {
            comp.to_string()
        } else {
            format!("{}/{comp}", prefix.join("/"))
        };
        if scrubber.path_contains_secret(&candidate) {
            break;
        }
        prefix.push(comp);
    }
    if prefix.is_empty() {
        ".".to_string()
    } else {
        prefix.join("/")
    }
}

/// Files and per-item state keys arc recorded for one item of a `for_each` block, kept
/// in `_arcform_state` under `:list_outputs:<block>` (disjoint from step names and
/// `<step>:<item>` per-item state keys, since step names cannot be empty or contain `:`)
/// so a subsequent `not_found` answer or item removal deletes only outputs arc itself
/// wrote inside the Protocol folder.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
struct RecordedItemOutputs {
    files: Vec<RecordedOutput>,
    /// SHA-256 digests of normalised paths containing declared secrets (stored instead of
    /// raw paths so secrets never reach `_arcform_state`, while cleanup can still verify
    /// ownership before deleting).
    file_hashes: Vec<RecordedHashedOutput>,
    step_keys: Vec<String>,
}

/// `_arcform_state` key for a list block's recorded item outputs. Opening with `:` makes
/// the namespace disjoint from both plain step names (which cannot contain `:`) and
/// per-item step state keys `<step>:<item>` (whose `<step>` prefix is always non-empty
/// and contains no `:`).
fn list_outputs_state_key(block_name: &str) -> String {
    format!(":list_outputs:{block_name}")
}

/// `_arcform_state` key tracking the item whose SQL is currently running in `_arcform_item`,
/// cleared once `keep_item` commits so a killed run re-runs that item's SQL next time.
fn item_sql_inflight_key(block_name: &str) -> String {
    format!(":item_sql_inflight:{block_name}")
}

/// `_arcform_state` key recording the last published `done`-items digest for a list block's
/// stacked tables in `main`.
fn list_tables_published_key(block_name: &str) -> String {
    format!(":list_tables_published:{block_name}")
}

/// Inspect the steps remaining after the current SQL step in a list block and return
/// `(has_later_table_mutator, later_may_use_scratch)` from their current on-disk SQL
/// files and cached [`StepAssets`].
///
/// A later `sql:` step is treated as a possible local-table mutator if an intervening
/// command or operator step could rewrite its file before it runs, its current file cannot
/// be read, its on-disk digest differs from its cached `sql_file_digest`, or its cached
/// assets mark `mutates_local_database`. A later `sql:` or `check:` step may use a
/// `__arc_*` scratch view if an intervening command/operator sits before it, its file
/// cannot be read, or its current text mentions `__arc_` (case-insensitively).
fn later_step_sql_signals(
    later_steps: &[crate::manifest::Step],
    dir: &Path,
    effective_source_dir: &Path,
    runtime_step_assets: &HashMap<String, crate::asset::StepAssets>,
    asset_graph: &AssetGraph,
) -> (bool, bool) {
    let mut has_later_table_mutator = false;
    let mut later_may_use_scratch = false;
    for (offset, later) in later_steps.iter().enumerate() {
        let Some(sql_file) = later.sql_file() else {
            continue;
        };
        let has_intervening_writer = later_steps[..offset]
            .iter()
            .any(|mid| mid.command.is_some() || mid.op.is_some());
        let text = if has_intervening_writer {
            None
        } else {
            std::fs::read_to_string(dir.join(sql_file))
                .or_else(|_| std::fs::read_to_string(effective_source_dir.join(sql_file)))
                .ok()
        };
        later_may_use_scratch |= match text.as_deref() {
            Some(src) => src
                .to_ascii_lowercase()
                .contains(crate::introspect::SCRATCH_PREFIX),
            None => true,
        };
        if later.sql.is_some() {
            has_later_table_mutator |= match text.as_deref() {
                Some(src) => {
                    let current_digest = crate::asset::sha256_bytes(src.as_bytes());
                    let cached = runtime_step_assets
                        .get(&later.name)
                        .or_else(|| asset_graph.steps.get(&later.name));
                    cached.is_none_or(|sa| {
                        sa.sql_file_digest != Some(current_digest) || sa.mutates_local_database
                    })
                }
                None => true,
            };
        }
    }
    (has_later_table_mutator, later_may_use_scratch)
}

/// Lowercased normalised paths of declared local-file connections in `conn_catalog`.
pub(super) fn declared_conn_file_paths(
    conn_catalog: &std::collections::BTreeMap<String, crate::connection::ConnectionAssetTarget>,
) -> std::collections::HashSet<String> {
    conn_catalog
        .values()
        .filter_map(|t| match t {
            crate::connection::ConnectionAssetTarget::LocalFile(p) => {
                Some(crate::manifest::normalize_declared_path(p).to_lowercase())
            }
            crate::connection::ConnectionAssetTarget::Remote => None,
        })
        .collect()
}

/// Local `(path, is_read, is_pattern)` entries from a list SQL step: both
/// placeholder-substituted literals in `filled` and static templates in `sa`
/// (excluding declared local-file connections).
pub(super) fn list_sql_local_paths(
    sa: &crate::asset::StepAssets,
    filled: &crate::block::FilledSql,
    declared_conn_files: &std::collections::HashSet<String>,
) -> Vec<(String, bool, bool)> {
    let mut out = Vec::new();
    for (path, kind) in &filled.local_read_paths {
        out.push((path.clone(), true, *kind == AssetKind::Pattern));
    }
    for (path, kind) in &filled.local_write_paths {
        out.push((path.clone(), false, *kind == AssetKind::Pattern));
    }
    for (tpl, kind) in &sa.sql_read_templates {
        if crate::block::placeholders(tpl).is_empty()
            && !declared_conn_files
                .contains(&crate::manifest::normalize_declared_path(tpl).to_lowercase())
        {
            out.push((tpl.clone(), true, *kind == AssetKind::Pattern));
        }
    }
    for (tpl, kind) in &sa.sql_write_templates {
        if crate::block::placeholders(tpl).is_empty()
            && !declared_conn_files
                .contains(&crate::manifest::normalize_declared_path(tpl).to_lowercase())
        {
            out.push((tpl.clone(), false, *kind == AssetKind::Pattern));
        }
    }
    out
}

/// Verify that a local path used by a list item step does not escape `root` lexically or
/// through a symlinked component (while preserving staged top-level `inputs:` reads).
#[allow(clippy::too_many_arguments)]
pub(super) fn verify_list_local_path(
    root: &Path,
    inputs: &IndexMap<String, crate::manifest::InputSpec>,
    block_name: &str,
    item_key: &str,
    step_name: &str,
    path: &str,
    is_read: bool,
    from_source: bool,
    is_pattern: bool,
) -> Result<()> {
    let is_staged_input = is_read
        && !from_source
        && matches!(
            crate::subflow::staged_place(
                root,
                inputs,
                &crate::manifest::normalize_declared_path(path),
            ),
            Ok(Some(_))
        );
    let escapes_lexically = crate::block::leaves_the_folder(path);
    let escapes_symlink = if escapes_lexically || is_staged_input {
        false
    } else {
        escapes_root_via_symlink(root, path, is_pattern).map_err(|e| Error::BlockFailed {
            step: block_name.to_string(),
            reason: format!(
                "block '{block_name}': item '{item_key}': step '{step_name}' could not verify path \
                 '{path}': {e}"
            ),
        })?
    };
    if escapes_lexically || escapes_symlink {
        return Err(Error::BlockFailed {
            step: block_name.to_string(),
            reason: format!(
                "block '{block_name}': item '{item_key}': step '{step_name}' uses path '{path}', \
                 which leaves the Protocol's folder"
            ),
        });
    }
    Ok(())
}

/// Fold one item's check execution into the check step's own aggregated [`CheckSection`].
/// Sums `rows_returned` across every item that ran and collects up to 20 flagged sample rows,
/// aligning rows by column name when different items return differently ordered or shaped
/// columns.
fn fold_item_check(agg: &mut Option<contract::CheckSection>, mut section: contract::CheckSection) {
    const MAX_SAMPLE_ROWS: usize = 20;
    section.item = None;
    match agg {
        None => {
            if section.sample.len() > MAX_SAMPLE_ROWS {
                section.sample.truncate(MAX_SAMPLE_ROWS);
            }
            *agg = Some(section);
        }
        Some(existing) => {
            existing.success &= section.success;
            existing.rows_returned = existing.rows_returned.saturating_add(section.rows_returned);
            if existing.sample_columns.is_empty() && !section.sample_columns.is_empty() {
                existing.sample_columns = section.sample_columns.clone();
                let width = existing.sample_columns.len();
                for row in &mut existing.sample {
                    if row.len() < width {
                        row.resize(width, None);
                    }
                }
            }
            if existing.sample.len() < MAX_SAMPLE_ROWS && !section.sample.is_empty() {
                let take = MAX_SAMPLE_ROWS - existing.sample.len();
                if existing.sample_columns.is_empty()
                    || section.sample_columns.is_empty()
                    || existing.sample_columns == section.sample_columns
                {
                    let width = existing.sample_columns.len();
                    for mut row in section.sample.into_iter().take(take) {
                        if width > 0 && row.len() < width {
                            row.resize(width, None);
                        }
                        existing.sample.push(row);
                    }
                } else {
                    for col in &section.sample_columns {
                        if !existing.sample_columns.iter().any(|c| c == col) {
                            existing.sample_columns.push(col.clone());
                        }
                    }
                    let width = existing.sample_columns.len();
                    for row in &mut existing.sample {
                        if row.len() < width {
                            row.resize(width, None);
                        }
                    }
                    let col_map: Vec<Option<usize>> = existing
                        .sample_columns
                        .iter()
                        .map(|c| section.sample_columns.iter().position(|sc| sc == c))
                        .collect();
                    for row in section.sample.into_iter().take(take) {
                        let aligned: Vec<Option<String>> = col_map
                            .iter()
                            .map(|pos| pos.and_then(|idx| row.get(idx)).cloned().flatten())
                            .collect();
                        existing.sample.push(aligned);
                    }
                }
            }
            if existing.error.is_none() && section.error.is_some() {
                existing.error = section.error;
            }
        }
    }
}

/// What a list block keeps about each item between runs beside its files, in
/// `_arcform_state` under `:list_answers:<block>`, so that an item passed over reads in
/// `<block>_items` as its last run left it.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ItemAnswers {
    /// When the item's source was last asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asked_at: Option<String>,
    /// How many tries each step took when it last ran.
    #[serde(default)]
    attempts: std::collections::BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    not_found: Option<super::step_run::NotFoundAnswer>,
}

fn item_answers_state_key(block_name: &str) -> String {
    format!(":list_answers:{block_name}")
}

fn load_item_answers(
    state: &dyn crate::state::StateBackend,
    block_name: &str,
) -> Result<std::collections::BTreeMap<String, ItemAnswers>> {
    // A row that can't be read costs a question to the source, never a wrong answer.
    Ok(state
        .get_step_state(&item_answers_state_key(block_name))?
        .and_then(|row| serde_json::from_str(&row.artifact_hash).ok())
        .unwrap_or_default())
}

fn save_item_answers(
    state: &dyn crate::state::StateBackend,
    block_name: &str,
    answers: &std::collections::BTreeMap<String, ItemAnswers>,
) -> Result<()> {
    let json = serde_json::to_string(answers).map_err(|e| {
        Error::StateBackend(format!(
            "block '{block_name}': could not write what its items answered: {e}"
        ))
    })?;
    state.record_step(
        &item_answers_state_key(block_name),
        RanWith {
            sql_hash: "list:answers",
            artifact_hash: &json,
            ..RanWith::default()
        },
        StepStatus::Success,
    )
}

/// Whether the step fetches from a source, whose asking `asked_at` records.
fn step_fetches(step: &crate::manifest::Step) -> bool {
    step.op
        .as_deref()
        .is_some_and(|op| crate::operator::resolve(op).is_ok_and(|o| o.ingress()))
}

/// Whether a filled inner step declares any output that is not represented in
/// `non_sidecar_hashes` (for example a `command:` or carried script declaring both a bare
/// DuckDB table `clean_{{part}}` and a real file `build/{{part}}.done`, or an operator
/// declaring a `Table` or `Remote` output).
pub(super) fn step_has_unhashed_declared_output(
    step: &crate::manifest::Step,
    non_sidecar_hashes: &[(String, String)],
) -> bool {
    let has_hashed = |norm: &str| {
        non_sidecar_hashes
            .iter()
            .any(|(p, _)| crate::manifest::normalize_declared_path(p) == norm)
    };
    if let Some(op_ref) = &step.op
        && let Ok(assets) = crate::operator::assets_for(op_ref, step.with.as_ref())
    {
        for p in &assets.produces {
            let kind = assets
                .kinds
                .get(p)
                .copied()
                .unwrap_or_else(|| crate::asset_kind::default_kind_for_declared_name(p));
            match kind {
                AssetKind::Table | AssetKind::Remote => return true,
                AssetKind::File | AssetKind::Directory => {
                    let norm = crate::manifest::normalize_declared_path(p);
                    if !has_hashed(&norm) {
                        return true;
                    }
                }
                AssetKind::Pattern => return true,
            }
        }
    }
    for p in &step.produces {
        let kind = crate::asset_kind::default_kind_for_declared_name(p);
        match kind {
            AssetKind::Table | AssetKind::Remote | AssetKind::Pattern => return true,
            AssetKind::File | AssetKind::Directory => {
                let norm = crate::manifest::normalize_declared_path(p);
                if !has_hashed(&norm) {
                    return true;
                }
            }
        }
    }
    false
}

/// Split a local table name into `(schema, name)` with unquoted components (defaulting
/// schema to `"main"`).
fn split_local_table_schema_and_name(table: &str) -> (String, String) {
    if let Some(parts) = crate::block::parse_table_ident_parts(table) {
        if parts.len() >= 2 {
            return (
                parts[parts.len() - 2].clone(),
                parts[parts.len() - 1].clone(),
            );
        }
        if let Some(name) = parts.into_iter().next() {
            return ("main".to_string(), name);
        }
    }
    ("main".to_string(), table.trim().to_string())
}

fn quote_sql_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Current UTC wall-clock timestamp formatted to match DuckDB's `TIMESTAMP` string
/// representation (`YYYY-MM-DD HH:MM:SS.ffffff`).
fn utc_now_timestamp() -> String {
    humantime::format_rfc3339_micros(std::time::SystemTime::now())
        .to_string()
        .replace('T', " ")
        .trim_end_matches('Z')
        .to_string()
}

/// Normalise a UTC timestamp string (`YYYY-MM-DD HH:MM:SS` or `YYYY-MM-DD HH:MM:SS.f..`)
/// to 6 fractional digits so string comparison matches DuckDB timestamp order even when
/// DuckDB omits trailing zeroes in `CAST(last_run_at AS VARCHAR)`.
fn pad_utc_timestamp(ts: &str) -> String {
    let trimmed = ts.trim();
    match trimmed.split_once('.') {
        Some((whole, frac)) => {
            let mut padded = String::new();
            padded.push_str(whole);
            padded.push('.');
            for ch in frac.chars().take(6) {
                padded.push(ch);
            }
            for _ in frac.chars().count()..6 {
                padded.push('0');
            }
            padded
        }
        None => format!("{trimmed}.000000"),
    }
}

/// Snapshot metadata for one local DuckDB table backed up before an item runs while
/// `all_not_found` rollback is still possible, preserving its exact `CREATE TABLE` DDL
/// (including constraints, defaults, and generated columns), non-generated column list,
/// and secondary index definitions.
struct SavedTableRollback {
    schema: String,
    name: String,
    bak_name: String,
    table_ddl: Option<String>,
    data_columns: String,
    index_ddls: Vec<String>,
}

/// Snapshot a local DuckDB table before an item runs (while `all_not_found` rollback is
/// still possible) into a private temporary DuckDB file inside `backup_root`, or record
/// it as absent so an `all_not_found` fault can drop any newly created table.
#[allow(clippy::too_many_arguments)]
fn snapshot_local_table_for_rollback<F>(
    block_name: &str,
    db_path: &Path,
    schema: &str,
    name: &str,
    backup_root: &mut Option<crate::engine::AnswerDir>,
    ensure_backup_dir: &F,
    saved_tables: &mut Vec<SavedTableRollback>,
    absent_tables: &mut Vec<(String, String)>,
) -> Result<()>
where
    F: Fn(&mut Option<crate::engine::AnswerDir>) -> Result<std::path::PathBuf>,
{
    if !db_path.is_file() {
        absent_tables.push((schema.to_string(), name.to_string()));
        return Ok(());
    }
    let conn = crate::scratch_duckdb::open(db_path).map_err(|e| Error::BlockFailed {
        step: block_name.to_string(),
        reason: format!(
            "block '{block_name}': could not open database {} to back up table '{name}': {e}",
            db_path.display()
        ),
    })?;
    let found: Option<(String, String, String)> = match conn.query_row(
        "SELECT table_schema, table_name, table_type FROM information_schema.tables \
         WHERE lower(table_schema) = lower(?1) AND lower(table_name) = lower(?2) \
         LIMIT 1",
        duckdb::params![schema, name],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ) {
        Ok(triple) => Some(triple),
        Err(duckdb::Error::QueryReturnedNoRows) => None,
        Err(e) => {
            return Err(Error::BlockFailed {
                step: block_name.to_string(),
                reason: format!(
                    "block '{block_name}': could not inspect table '{name}' before running: {e}"
                ),
            });
        }
    };
    let Some((exact_schema, exact_name, table_type)) = found else {
        absent_tables.push((schema.to_string(), name.to_string()));
        return Ok(());
    };
    if !table_type.eq_ignore_ascii_case("BASE TABLE") {
        return Ok(());
    }
    let table_ddl: Option<String> = conn
        .query_row(
            "SELECT sql FROM duckdb_tables() \
             WHERE schema_name = ?1 AND table_name = ?2 AND NOT temporary \
             LIMIT 1",
            duckdb::params![&exact_schema, &exact_name],
            |row| row.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty());
    let mut data_cols: Vec<String> = Vec::new();
    let mut col_stmt = conn
        .prepare(
            "SELECT column_name FROM information_schema.columns \
             WHERE table_schema = ?1 AND table_name = ?2 \
               AND upper(coalesce(is_generated, 'NEVER')) = 'NEVER' \
             ORDER BY ordinal_position",
        )
        .map_err(|e| Error::BlockFailed {
            step: block_name.to_string(),
            reason: format!(
                "block '{block_name}': could not inspect columns of table '{exact_name}': {e}"
            ),
        })?;
    let col_rows = col_stmt
        .query_map(duckdb::params![&exact_schema, &exact_name], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|e| Error::BlockFailed {
            step: block_name.to_string(),
            reason: format!(
                "block '{block_name}': could not read columns of table '{exact_name}': {e}"
            ),
        })?;
    for col in col_rows {
        data_cols.push(col.map_err(|e| Error::BlockFailed {
            step: block_name.to_string(),
            reason: format!(
                "block '{block_name}': could not decode column of table '{exact_name}': {e}"
            ),
        })?);
    }
    let data_columns = data_cols
        .iter()
        .map(|c| quote_sql_ident(c))
        .collect::<Vec<_>>()
        .join(", ");
    let mut index_ddls: Vec<String> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT sql FROM duckdb_indexes() \
         WHERE schema_name = ?1 AND table_name = ?2 AND sql IS NOT NULL",
    ) && let Ok(rows) = stmt.query_map(duckdb::params![&exact_schema, &exact_name], |row| {
        row.get::<_, String>(0)
    }) {
        for ddl in rows.flatten() {
            if !ddl.trim().is_empty() {
                index_ddls.push(ddl);
            }
        }
    }
    let backup_dir = ensure_backup_dir(backup_root)?;
    let backup_db = backup_dir.join("tables_backup.duckdb");
    let escaped_db = backup_db.display().to_string().replace('\'', "''");
    let bak_name = format!("bak_{}", saved_tables.len());
    let sql = format!(
        "ATTACH '{escaped_db}' AS _arc_nf_bak;\n\
         CREATE OR REPLACE TABLE _arc_nf_bak.{} AS SELECT {data_columns} FROM {}.{};\n\
         DETACH _arc_nf_bak;",
        quote_sql_ident(&bak_name),
        quote_sql_ident(&exact_schema),
        quote_sql_ident(&exact_name),
    );
    conn.execute_batch(&sql).map_err(|e| Error::BlockFailed {
        step: block_name.to_string(),
        reason: format!(
            "block '{block_name}': could not back up table '{exact_name}' before running: {e}"
        ),
    })?;
    saved_tables.push(SavedTableRollback {
        schema: exact_schema,
        name: exact_name,
        bak_name,
        table_ddl,
        data_columns,
        index_ddls,
    });
    Ok(())
}

/// Restore backed-up local DuckDB tables (rebuilding their original DDL, constraints,
/// defaults, generated columns, and secondary indexes inside a per-table transaction)
/// and drop newly created tables during an `all_not_found` rollback, skipping any table
/// whose producing step never ran.
fn restore_local_tables_for_rollback(
    db_path: &Path,
    backup_root: Option<&Path>,
    saved_tables: &[SavedTableRollback],
    absent_tables: &[(String, String)],
    touched_tables: &std::collections::BTreeSet<(String, String)>,
    errors: &mut Vec<String>,
) {
    let touched_saved: Vec<&SavedTableRollback> = saved_tables
        .iter()
        .filter(|t| touched_tables.contains(&(t.schema.to_lowercase(), t.name.to_lowercase())))
        .collect();
    let touched_absent: Vec<&(String, String)> = absent_tables
        .iter()
        .filter(|(s, n)| touched_tables.contains(&(s.to_lowercase(), n.to_lowercase())))
        .collect();
    if (touched_saved.is_empty() && touched_absent.is_empty()) || !db_path.is_file() {
        return;
    }
    let conn = match crate::scratch_duckdb::open(db_path) {
        Ok(c) => c,
        Err(e) => {
            errors.push(format!(
                "could not open database {} to restore tables: {e}",
                db_path.display()
            ));
            return;
        }
    };
    if !touched_saved.is_empty()
        && let Some(root) = backup_root
    {
        let backup_db = root.join("tables_backup.duckdb");
        let escaped_db = backup_db.display().to_string().replace('\'', "''");
        if let Err(e) = conn.execute_batch(&format!(
            "ATTACH '{escaped_db}' AS _arc_nf_bak (READ_ONLY);"
        )) {
            errors.push(format!("could not attach backup database: {e}"));
        } else {
            for saved in touched_saved {
                let target_sql = format!(
                    "{}.{}",
                    quote_sql_ident(&saved.schema),
                    quote_sql_ident(&saved.name)
                );
                let bak_sql = format!("_arc_nf_bak.{}", quote_sql_ident(&saved.bak_name));
                let restore_res = if let Some(ref ddl) = saved.table_ddl {
                    let ddl_body = ddl.trim().trim_end_matches(';');
                    let cols = &saved.data_columns;
                    let mut batch = format!(
                        "BEGIN TRANSACTION;\n\
                         DROP TABLE IF EXISTS {target_sql};\n\
                         {ddl_body};\n\
                         INSERT INTO {target_sql} ({cols}) SELECT {cols} FROM {bak_sql};"
                    );
                    for idx_ddl in &saved.index_ddls {
                        batch.push('\n');
                        batch.push_str(idx_ddl.trim().trim_end_matches(';'));
                        batch.push(';');
                    }
                    batch.push_str("\nCOMMIT;");
                    let res = conn.execute_batch(&batch);
                    if res.is_err() {
                        let _ = conn.execute_batch("ROLLBACK;");
                    }
                    res
                } else {
                    conn.execute_batch(&format!(
                        "CREATE OR REPLACE TABLE {target_sql} AS SELECT * FROM {bak_sql};"
                    ))
                };
                if let Err(e) = restore_res {
                    errors.push(format!("could not restore table '{}': {e}", saved.name));
                }
            }
            let _ = conn.execute_batch("DETACH _arc_nf_bak;");
        }
    }
    for (schema, name) in touched_absent {
        let sql = format!(
            "DROP TABLE IF EXISTS {}.{};",
            quote_sql_ident(schema),
            quote_sql_ident(name),
        );
        if let Err(e) = conn.execute_batch(&sql) {
            errors.push(format!("could not drop table '{name}': {e}"));
        }
    }
}

/// Compare two regular files in bounded-memory chunks without loading either file into RAM.
fn files_equal(a: &Path, b: &Path) -> bool {
    use std::io::Read;
    let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) else {
        return false;
    };
    if !ma.is_file() || !mb.is_file() || ma.len() != mb.len() {
        return false;
    }
    let (Ok(mut fa), Ok(mut fb)) = (std::fs::File::open(a), std::fs::File::open(b)) else {
        return false;
    };
    let mut ba = [0u8; 65_536];
    let mut bb = [0u8; 65_536];
    loop {
        let Ok(na) = fa.read(&mut ba) else {
            return false;
        };
        if na == 0 {
            return true;
        }
        let mut read_b = 0;
        while read_b < na {
            match fb.read(&mut bb[read_b..na]) {
                Ok(0) | Err(_) => return false,
                Ok(n) => read_b += n,
            }
        }
        if ba[..na] != bb[..na] {
            return false;
        }
    }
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
    let is_dirty_dir = |path: &str| {
        prior_dirty_dirs.contains(path)
            || prior_dirty_dirs
                .iter()
                .any(|d| same_recorded_path(dir, d, path))
    };
    let owned_norms: Vec<String> = owned_item_files
        .iter()
        .map(|f| crate::manifest::normalize_declared_path(&f.path))
        .collect();
    let mut refreshed: Vec<RecordedOutput> = Vec::new();
    let mut maybe_add = |dir_path: &str| {
        let norm = crate::manifest::normalize_declared_path(dir_path);
        if is_dirty_dir(&norm)
            || refreshed
                .iter()
                .any(|e| same_recorded_path(dir, &e.path, &norm))
            || !owned_norms
                .iter()
                .any(|o| paths_refer_to_same_or_overlap(dir, &norm, o))
        {
            return;
        }
        if let Some(fresh) = crate::state::hash_dir_for_cleanup(&dir.join(&norm)) {
            refreshed.push(RecordedOutput {
                path: norm,
                kind: RecordedKind::Dir,
                hash: fresh,
                from_dir: false,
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

/// In-flight item outputs merged into a mid-item `:list_outputs:<block>` checkpoint.
struct InFlightCheckpoint<'a> {
    item_key: &'a str,
    recs: &'a [(RecordedOutput, bool)],
    step_keys: &'a [String],
    prior_dirty_dirs: &'a std::collections::BTreeSet<String>,
    prior_dirty_files: &'a std::collections::BTreeSet<String>,
    dir: &'a Path,
}

/// Persist a `:list_outputs:<block>` checkpoint combining finished items, untouched prior
/// items, pending uncleaned outputs, and (optionally) the current in-flight item's
/// freshly hashed outputs while keeping pre-existing dirty hashes intact.
#[allow(clippy::too_many_arguments)]
fn persist_list_outputs_checkpoint(
    state: &dyn crate::state::StateBackend,
    outputs_state_key: &str,
    next_outputs: &std::collections::BTreeMap<String, RecordedItemOutputs>,
    prior_outputs: &std::collections::BTreeMap<String, RecordedItemOutputs>,
    pending_not_found_cleanups: &[(String, Vec<RecordedOutput>, Vec<String>)],
    pending_not_found_hashes: &[(String, RecordedHashedOutput)],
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
        prior_dirty_files,
        dir,
    }) = in_flight
    {
        let is_dirty_dir = |path: &str| {
            prior_dirty_dirs.contains(path)
                || prior_dirty_dirs
                    .iter()
                    .any(|d| same_recorded_path(dir, d, path))
        };
        let is_dirty_file = |path: &str| {
            prior_dirty_files.contains(path)
                || prior_dirty_files
                    .iter()
                    .any(|d| same_recorded_path(dir, d, path))
        };
        let entry = checkpoint.entry(item_key.to_string()).or_default();
        for (rec, rewritten) in recs {
            let preserve_prior = match rec.kind {
                RecordedKind::Dir => is_dirty_dir(&rec.path),
                RecordedKind::File => !*rewritten && is_dirty_file(&rec.path),
            };
            if scrubber.path_contains_secret(&rec.path) {
                let marker = crate::state::content_hash(rec.path.as_bytes());
                let h = RecordedHashedOutput {
                    path_hash: marker,
                    kind: rec.kind,
                    hash: rec.hash.clone(),
                    root: non_secret_parent_root(&rec.path, scrubber),
                    from_dir: rec.from_dir,
                };
                if let Some(existing) = entry
                    .file_hashes
                    .iter_mut()
                    .find(|e| e.path_hash == h.path_hash)
                {
                    if !preserve_prior {
                        *existing = h;
                    }
                } else if !preserve_prior {
                    entry.file_hashes.push(h);
                }
            } else if let Some(existing) = entry
                .files
                .iter_mut()
                .find(|e| same_recorded_path(dir, &e.path, &rec.path))
            {
                if !preserve_prior {
                    *existing = rec.clone();
                }
            } else if !preserve_prior {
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
    for (nf_key, old_h) in pending_not_found_hashes {
        let entry = checkpoint.entry(nf_key.clone()).or_default();
        if !entry
            .file_hashes
            .iter()
            .any(|e| e.path_hash == old_h.path_hash)
        {
            entry.file_hashes.push(old_h.clone());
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
                root: non_secret_parent_root(&rec.path, scrubber),
                from_dir: rec.from_dir,
            });
        }
    } else if !target.files.iter().any(|e| e.path == rec.path) {
        target.files.push(rec);
    }
}

/// Set the modification time of a regular file or directory so rolled-back outputs keep
/// their pre-run age for `modified_after` preconditions across platforms.
fn set_path_mtime(path: &Path, mtime: std::time::SystemTime) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(path)?.set_modified(mtime)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        std::fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?
            .set_modified(mtime)
    }
}

/// Recursively copy a directory tree (files, subdirectories, modification times, and
/// symlinks recreated as symlinks without following them) for lossless `all_not_found`
/// backup and restoration.
fn copy_dir_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    let src_mtime = std::fs::symlink_metadata(src)?.modified().ok();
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
            if let Ok(mtime) = meta.modified() {
                set_path_mtime(&target, mtime)?;
            }
        }
    }
    if let Some(mtime) = src_mtime {
        set_path_mtime(dst, mtime)?;
    }
    Ok(())
}

/// Whether two directory trees on disk have identical entries (names, kinds, file bytes,
/// modification times, and symlink targets) so unchanged folders are left untouched during
/// `all_not_found` rollback.
fn dir_trees_equal(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) else {
        return false;
    };
    if !ma.is_dir() || !mb.is_dir() || ma.modified().ok() != mb.modified().ok() {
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
            if m_a.modified().ok() != m_b.modified().ok()
                || std::fs::read(&pa).ok() != std::fs::read(pb).ok()
            {
                return false;
            }
        } else {
            return false;
        }
    }
    true
}

/// Whether two concrete filesystem writes clash: same path (or case/symlink alias pointing
/// to the same entry inside `dir`), or a `File` at a strict ancestor of the other path.
/// Allows writing a file inside a `Directory` declared by another step, matching ordinary
/// top-level rules.
fn filesystem_writes_clash(
    dir: &Path,
    a: &str,
    a_kind: AssetKind,
    b: &str,
    b_kind: AssetKind,
) -> bool {
    if same_recorded_path(dir, a, b) {
        return true;
    }
    (a_kind == AssetKind::File && is_strict_parent_path(dir, a, b))
        || (b_kind == AssetKind::File && is_strict_parent_path(dir, b, a))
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
pub(super) fn escapes_root_via_symlink(
    root: &Path,
    rel: &str,
    stop_at_glob: bool,
) -> std::io::Result<bool> {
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

/// Recreate a symlink at `link` pointing to `target` during `all_not_found` rollback.
fn create_restored_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        let resolved = link
            .parent()
            .map(|p| p.join(target))
            .unwrap_or_else(|| target.to_path_buf());
        if resolved.is_dir() {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        }
    }
}

/// Per-block cache for resolving relative paths through in-root symlinks, canonicalising
/// the Protocol root once instead of on every pairwise path comparison.
struct PathResolver<'a> {
    dir: &'a Path,
    canon_root: Option<std::path::PathBuf>,
    cache: HashMap<String, String>,
}

impl<'a> PathResolver<'a> {
    fn new(dir: &'a Path) -> Self {
        Self {
            dir,
            canon_root: std::fs::canonicalize(dir).ok(),
            cache: HashMap::new(),
        }
    }

    fn resolve(&mut self, rel: &str) -> String {
        let norm = crate::manifest::normalize_declared_path(rel);
        if let Some(hit) = self.cache.get(&norm) {
            return hit.clone();
        }
        let resolved = resolve_in_root_with_canon(self.dir, self.canon_root.as_deref(), &norm);
        self.cache.insert(norm, resolved.clone());
        resolved
    }
}

/// O(1) exact and O(depth) ancestor/descendant index over resolved in-root paths,
/// avoiding O(N*M) pairwise `canonicalize` scans across large list blocks while
/// preserving exact, symlink-aliased, and case-insensitive on-disk aliasing semantics.
#[derive(Default)]
struct ResolvedPathIndex {
    /// `resolved.to_lowercase()` -> distinct `resolved` spellings inserted.
    exact: HashMap<String, Vec<String>>,
    /// Strict ancestor prefix `parent.to_lowercase()` -> `(parent_resolved, full_resolved)`.
    ancestors: HashMap<String, Vec<(String, String)>>,
}

impl ResolvedPathIndex {
    fn insert(&mut self, resolver: &mut PathResolver<'_>, rel: &str) {
        let resolved = resolver.resolve(rel);
        let rl = resolved.to_lowercase();
        let entry = self.exact.entry(rl.clone()).or_default();
        if !entry.contains(&resolved) {
            entry.push(resolved.clone());
        }
        let mut cur = resolved.as_str();
        while let Some(slash) = cur.rfind('/') {
            let parent_r = &cur[..slash];
            let anc = self.ancestors.entry(parent_r.to_lowercase()).or_default();
            if !anc.iter().any(|(p, _)| p == parent_r) {
                anc.push((parent_r.to_string(), resolved.clone()));
            }
            cur = parent_r;
        }
    }

    fn contains_same(&self, resolver: &mut PathResolver<'_>, rel: &str) -> bool {
        let resolved = resolver.resolve(rel);
        let rl = resolved.to_lowercase();
        let dir = resolver.dir;
        self.exact.get(&rl).is_some_and(|vals| {
            vals.iter()
                .any(|v| v == &resolved || same_file_on_disk(&dir.join(v), &dir.join(&resolved)))
        })
    }

    fn overlapping_path(&self, resolver: &mut PathResolver<'_>, rel: &str) -> Option<String> {
        let resolved = resolver.resolve(rel);
        let rl = resolved.to_lowercase();
        let dir = resolver.dir;
        if let Some(vals) = self.exact.get(&rl)
            && let Some(hit) = vals
                .iter()
                .find(|v| *v == &resolved || same_file_on_disk(&dir.join(v), &dir.join(&resolved)))
        {
            return Some(hit.clone());
        }
        if let Some(vals) = self.ancestors.get(&rl)
            && let Some((_, full)) = vals.iter().find(|(p, _)| {
                p == &resolved || same_file_on_disk(&dir.join(p), &dir.join(&resolved))
            })
        {
            return Some(full.clone());
        }
        let mut cur = resolved.as_str();
        while let Some(slash) = cur.rfind('/') {
            let parent_r = &cur[..slash];
            let parent_l = parent_r.to_lowercase();
            if let Some(vals) = self.exact.get(&parent_l)
                && let Some(hit) = vals.iter().find(|v| {
                    v.as_str() == parent_r || same_file_on_disk(&dir.join(v), &dir.join(parent_r))
                })
            {
                return Some(hit.clone());
            }
            cur = parent_r;
        }
        None
    }
}

fn resolve_in_root_with_canon(dir: &Path, canon_root: Option<&Path>, norm: &str) -> String {
    let Some(canon_root) = canon_root else {
        return norm.to_string();
    };
    let comps: Vec<&str> = norm.split('/').filter(|c| !c.is_empty()).collect();
    for len in (1..=comps.len()).rev() {
        let prefix_path = dir.join(comps[..len].join("/"));
        if std::fs::symlink_metadata(&prefix_path).is_ok()
            && let Ok(canon) = std::fs::canonicalize(&prefix_path)
            && let Ok(stripped) = canon.strip_prefix(canon_root)
        {
            let mut out: Vec<String> = stripped
                .components()
                .filter_map(|c| {
                    let s = c.as_os_str().to_string_lossy();
                    (!s.is_empty()).then(|| s.into_owned())
                })
                .collect();
            out.extend(comps[len..].iter().map(|s| (*s).to_string()));
            return crate::manifest::normalize_declared_path(&out.join("/"));
        }
    }
    norm.to_string()
}

/// Resolve `rel` relative to `dir` through any existing in-root symlinks (resolving the
/// deepest existing prefix whose canonical target stays within canonical `dir`), returning
/// a normalised forward-slash relative path. Leaves dangling symlinks or paths outside
/// `dir` unresolved past their deepest valid in-root ancestor.
fn resolve_in_root_path(dir: &Path, rel: &str) -> String {
    let norm = crate::manifest::normalize_declared_path(rel);
    let canon_root = std::fs::canonicalize(dir).ok();
    resolve_in_root_with_canon(dir, canon_root.as_deref(), &norm)
}

fn resolved_is_strict_parent(dir: &Path, rp: &str, rc: &str) -> bool {
    rc.len() > rp.len()
        && rc.as_bytes()[rp.len()] == b'/'
        && (rc.starts_with(rp)
            || (rc[..rp.len()].eq_ignore_ascii_case(rp)
                && same_file_on_disk(&dir.join(&rc[..rp.len()]), &dir.join(rp))))
}

fn resolved_paths_overlap(dir: &Path, ra: &str, rb: &str) -> bool {
    if crate::manifest::normalized_paths_overlap(ra, rb) {
        return true;
    }
    ra.eq_ignore_ascii_case(rb) && same_file_on_disk(&dir.join(ra), &dir.join(rb))
}

fn resolved_writes_clash(
    dir: &Path,
    ra: &str,
    a_kind: AssetKind,
    rb: &str,
    b_kind: AssetKind,
) -> bool {
    if ra == rb || (ra.eq_ignore_ascii_case(rb) && same_file_on_disk(&dir.join(ra), &dir.join(rb)))
    {
        return true;
    }
    (a_kind == AssetKind::File && resolved_is_strict_parent(dir, ra, rb))
        || (b_kind == AssetKind::File && resolved_is_strict_parent(dir, rb, ra))
}

/// Whether `parent` is a strict ancestor folder of `child` under `dir`, resolving in-root
/// symlinks and case-only aliases on case-insensitive volumes.
fn is_strict_parent_path(dir: &Path, parent: &str, child: &str) -> bool {
    let rp = resolve_in_root_path(dir, parent);
    let rc = resolve_in_root_path(dir, child);
    resolved_is_strict_parent(dir, &rp, &rc)
}

/// Whether two normalised relative paths name the same recorded entry: exact match after
/// resolving in-root symlinks, or a case-only alias pointing to the same underlying entry.
pub(super) fn same_recorded_path(dir: &Path, a: &str, b: &str) -> bool {
    let ra = resolve_in_root_path(dir, a);
    let rb = resolve_in_root_path(dir, b);
    if ra == rb {
        return true;
    }
    ra.eq_ignore_ascii_case(&rb) && same_file_on_disk(&dir.join(&ra), &dir.join(&rb))
}

/// Whether normalised paths `a` and `b` overlap after resolving in-root symlinks, or differ
/// only in case while pointing to the same underlying entry on disk.
fn paths_refer_to_same_or_overlap(dir: &Path, a: &str, b: &str) -> bool {
    let ra = resolve_in_root_path(dir, a);
    let rb = resolve_in_root_path(dir, b);
    resolved_paths_overlap(dir, &ra, &rb)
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
/// Distinguishes confirmed-missing folders (`NotFound`) from permission or I/O errors and
/// returns any traversal errors alongside resolved entries so callers retain unresolved
/// markers for a later retry.
fn resolve_hashed_outputs(
    dir: &Path,
    roots: &[String],
    markers: &[RecordedHashedOutput],
) -> (Vec<RecordedOutput>, Vec<String>) {
    let marker_map: HashMap<&str, &RecordedHashedOutput> =
        markers.iter().map(|m| (m.path_hash.as_str(), m)).collect();
    let mut found: Vec<RecordedOutput> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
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
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                errors.push(format!("could not read '{}': {e}", folder.display()));
                continue;
            }
        };
        for entry_res in entries {
            let entry = match entry_res {
                Ok(entry) => entry,
                Err(e) => {
                    errors.push(format!(
                        "could not read entry in '{}': {e}",
                        folder.display()
                    ));
                    continue;
                }
            };
            let path = entry.path();
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    errors.push(format!("could not inspect '{}': {e}", path.display()));
                    continue;
                }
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
                        from_dir: m.from_dir,
                    });
                }
            }
            if meta.is_dir() {
                stack.push(path);
            }
        }
    }
    (found, errors)
}

/// Load a list block's `:list_outputs:<block>` record from `_arcform_state`, failing closed
/// on backend or deserialisation errors.
fn load_recorded_outputs(
    state: &dyn crate::state::StateBackend,
    block_name: &str,
) -> Result<std::collections::BTreeMap<String, RecordedItemOutputs>> {
    let key = list_outputs_state_key(block_name);
    match state.get_step_state(&key)? {
        Some(row) => serde_json::from_str(&row.artifact_hash).map_err(|e| {
            Error::StateBackend(format!(
                "block '{block_name}': could not parse recorded item outputs: {e}"
            ))
        }),
        None => Ok(std::collections::BTreeMap::new()),
    }
}

/// Remove a single recorded item output strictly inside `dir`, verifying kind and matching
/// `expected_hash` (for both regular files and directories) so user-edited files, user-
/// added directory entries, or kind swaps are preserved and reported rather than deleted.
/// Never follows symlinks or deletes outside `dir`. Sidecars (`.arcmeta`) are tracked and
/// passed in as their own `RecordedKind::File` entries rather than deleted implicitly.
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
            if !expected_hash.is_empty() {
                let bytes = std::fs::read(&target).map_err(|e| {
                    fail(format!(
                        "could not read stale output '{norm}' before removal: {e}"
                    ))
                })?;
                if crate::state::content_hash(&bytes) != expected_hash {
                    return Err(fail(format!(
                        "stale output '{norm}' has changed since arc wrote it; refusing to remove"
                    )));
                }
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
            let current_hash = crate::state::hash_dir_for_cleanup(&canon_target);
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
        let orig_hash = crate::state::hash_dir_for_cleanup(&d).unwrap();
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
                &list_outputs_state_key("fetch_all"),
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
    fn read_table_list_items_records_bigquery_note_and_maps_pipeline_timeout() {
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
        let block = &manifest.top_level_steps()[0];
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("p.duckdb");
        let graph = crate::asset::AssetGraph::build(&manifest, dir.path());
        let state = crate::state::mock::MockStateBackend::new();
        let resolver = crate::secrets::SecretResolver::new(None, HashMap::new());
        let mut scrubber = crate::secrets::SecretScrubber::new(Vec::new());
        let forwarded_secrets = std::sync::Mutex::new(Vec::new());
        let mut synced_forwarded_len = 0;
        let dotenv_vars = HashMap::new();
        let resolved_params = HashMap::new();
        let all_produced = std::collections::HashSet::new();
        let all_declared_secret_vars = std::collections::BTreeSet::new();
        let mut pack_plan = crate::local_assets::run_plan::PackPlan::default();
        let mut stream = contract::RunStream::create(dir.path(), "test-run");
        let staleness = super::staleness::Staleness {
            stale: std::collections::HashSet::new(),
            skip_reasons: HashMap::new(),
            stale_reasons: HashMap::new(),
            undecided: std::collections::HashSet::new(),
            propagated: HashMap::new(),
            op_config_hashes: std::collections::BTreeMap::new(),
        };
        let descriptors = Vec::new();
        let step_needs = HashMap::new();
        let overrides = RunOverrides::default();
        let assets = crate::local_assets::run_plan::AssetRunOptions {
            offline: true,
            ..Default::default()
        };
        let mut session =
            super::ConnectionSession::new(&manifest, dir.path(), &db_path, &resolver, None);
        let mut extensions = crate::runner::ExtensionRecheck::default();

        // Case 1: calling `read_table_list_items` directly with `MockEngine` + `offline: true`
        // records the BigQuery view-probe note into `block_notes` before SQL execution.
        let engine = crate::engine::mock::MockEngine::new();
        engine.set_failure(1, "mock bq execution stopped");
        let empty_step_sqls = std::collections::BTreeMap::new();
        let mut run = StepRun {
            manifest: &manifest,
            dir: dir.path(),
            effective_source_dir: dir.path(),
            db_path: &db_path,
            local_catalog: "p",
            engine: &engine,
            state: &state,
            asset_graph: &graph,
            step_sqls: &empty_step_sqls,
            staleness: &staleness,
            descriptors: &descriptors,
            step_needs: &step_needs,
            all_produced: &all_produced,
            force: false,
            publish: false,
            overrides: &overrides,
            resolved_params: &resolved_params,
            dotenv_vars: &dotenv_vars,
            secret_resolver: &resolver,
            all_declared_secret_vars: &all_declared_secret_vars,
            scrubber: &mut scrubber,
            forwarded_secrets: &forwarded_secrets,
            synced_forwarded_len: &mut synced_forwarded_len,
            fetch_cache: None,
            assets,
            pack_plan: &mut pack_plan,
            session: &mut session,
            extensions: &mut extensions,
            pipeline_start: Instant::now(),
            pipeline_timeout: None,
            stdout_style: crate::terminal::Style::plain(),
            stream: &mut stream,
        };
        let progress = Progress {
            env_map: HashMap::new(),
            captured_hashes: HashMap::new(),
            step_outcomes: HashMap::new(),
            run_measures: IndexMap::new(),
            run_history: Vec::new(),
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
        let mut block_notes = Vec::new();
        let err = read_table_list_items(
            &mut run,
            block,
            "bq.analytics.tickers_view",
            "ticker",
            &progress,
            &mut block_notes,
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::BlockFailed { .. }),
            "mock SQL error should wrap as BlockFailed: {err:?}"
        );
        assert_eq!(
            block_notes.len(),
            1,
            "read_table_list_items must record the BigQuery offline probe note: {block_notes:?}"
        );
        assert!(block_notes[0].contains("bq"), "{block_notes:?}");

        // Case 2: expired `pipeline_timeout` during `rewrite_bigquery_views_in_sql` maps
        // `Error::StepTimeout` to `Error::PipelineTimeout` (not escaping as `StepTimeout`).
        run.pipeline_timeout = Some(Duration::ZERO);
        let mut timeout_notes = Vec::new();
        let timeout_err = read_table_list_items(
            &mut run,
            block,
            "bq.analytics.tickers_view",
            "ticker",
            &progress,
            &mut timeout_notes,
        )
        .unwrap_err();
        assert!(
            matches!(timeout_err, Error::PipelineTimeout { ref step, .. } if step == "items"),
            "expired pipeline_timeout in read_table_list_items must return PipelineTimeout: {timeout_err:?}"
        );
    }

    #[test]
    fn resolve_hashed_outputs_reports_io_errors_distinct_from_missing_roots() {
        let dir = tempfile::tempdir().unwrap();
        let marker = RecordedHashedOutput {
            path_hash: crate::state::content_hash(b"build/secret.csv"),
            kind: RecordedKind::File,
            hash: "abc".to_string(),
            root: "build".to_string(),
            from_dir: false,
        };

        // Missing root folder is confirmed absent (no error).
        let (found, errors) = resolve_hashed_outputs(
            dir.path(),
            &["build".to_string()],
            std::slice::from_ref(&marker),
        );
        assert!(found.is_empty());
        assert!(
            errors.is_empty(),
            "missing root should not error: {errors:?}"
        );

        // A regular file where a root directory is expected causes a read_dir error
        // (NotADirectory), which must be surfaced rather than treated as confirmed absent.
        std::fs::write(dir.path().join("build"), b"not a directory").unwrap();
        let (found, errors) = resolve_hashed_outputs(dir.path(), &["build".to_string()], &[marker]);
        assert!(found.is_empty());
        assert!(
            !errors.is_empty(),
            "non-NotFound read_dir error must be surfaced to caller"
        );
    }

    #[test]
    fn same_recorded_path_matches_exact_absent_and_rejects_mismatched_case() {
        let dir = tempfile::tempdir().unwrap();
        assert!(same_recorded_path(dir.path(), "build/a.csv", "build/a.csv"));
        assert!(!same_recorded_path(
            dir.path(),
            "build/A.csv",
            "build/a.csv"
        ));
        assert!(!same_recorded_path(
            dir.path(),
            "build/a.csv",
            "build/b.csv"
        ));
    }

    #[test]
    fn restore_local_tables_for_rollback_skips_open_when_empty_or_db_missing() {
        let dir = tempfile::tempdir().unwrap();
        let corrupt = dir.path().join("corrupt.duckdb");
        std::fs::write(&corrupt, b"not a duckdb database").unwrap();
        let mut errors = Vec::new();
        let touched = std::collections::BTreeSet::from([("main".to_string(), "t".to_string())]);
        restore_local_tables_for_rollback(&corrupt, None, &[], &[], &touched, &mut errors);
        assert!(
            errors.is_empty(),
            "empty table rollback must not open db: {errors:?}"
        );

        let missing = dir.path().join("missing.duckdb");
        restore_local_tables_for_rollback(
            &missing,
            None,
            &[],
            &[("main".to_string(), "t".to_string())],
            &touched,
            &mut errors,
        );
        assert!(errors.is_empty());
        assert!(
            !missing.exists(),
            "missing db must not be created during rollback"
        );
    }

    #[test]
    fn table_rollback_restores_primary_key_constraints_generated_columns_and_is_transactional() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("p.duckdb");
        {
            let conn = crate::scratch_duckdb::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE clean_a (
                     id INTEGER PRIMARY KEY,
                     label VARCHAR NOT NULL DEFAULT 'x',
                     qty INTEGER NOT NULL,
                     price INTEGER NOT NULL,
                     total INTEGER GENERATED ALWAYS AS (qty * price) VIRTUAL
                 );
                 CREATE INDEX idx_clean_a_label ON clean_a (label);
                 INSERT INTO clean_a (id, label, qty, price) VALUES (1, 'orig', 3, 7);",
            )
            .unwrap();
        }
        let mut backup_root = None;
        let ensure_backup_dir =
            |root: &mut Option<crate::engine::AnswerDir>| -> Result<std::path::PathBuf> {
                if let Some(d) = root.as_ref() {
                    return Ok(d.path().to_path_buf());
                }
                let d = crate::engine::AnswerDir::new().unwrap();
                let p = d.path().to_path_buf();
                *root = Some(d);
                Ok(p)
            };
        let mut saved_tables = Vec::new();
        let mut absent_tables = Vec::new();
        snapshot_local_table_for_rollback(
            "items",
            &db,
            "main",
            "clean_a",
            &mut backup_root,
            &ensure_backup_dir,
            &mut saved_tables,
            &mut absent_tables,
        )
        .unwrap();
        assert_eq!(saved_tables.len(), 1);

        // Overwrite table without constraints or generated column, then roll back.
        {
            let conn = crate::scratch_duckdb::open(&db).unwrap();
            conn.execute_batch(
                "CREATE OR REPLACE TABLE clean_a AS SELECT 2 AS id, 'mut' AS label, 1 AS qty, 1 AS price;",
            )
            .unwrap();
        }
        let touched =
            std::collections::BTreeSet::from([("main".to_string(), "clean_a".to_string())]);
        let mut errors = Vec::new();
        restore_local_tables_for_rollback(
            &db,
            backup_root.as_ref().map(|d| d.path()),
            &saved_tables,
            &absent_tables,
            &touched,
            &mut errors,
        );
        assert!(errors.is_empty(), "restore errors: {errors:?}");

        let conn = crate::scratch_duckdb::open(&db).unwrap();
        let (val, total): (String, i32) = conn
            .query_row("SELECT label, total FROM clean_a WHERE id = 1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(val, "orig");
        assert_eq!(total, 21, "generated column must compute restored value");
        let pk_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM duckdb_constraints() \
                 WHERE table_name = 'clean_a' AND constraint_type = 'PRIMARY KEY'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pk_count, 1, "PRIMARY KEY constraint must survive rollback");
        let idx_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM duckdb_indexes() \
                 WHERE table_name = 'clean_a' AND index_name = 'idx_clean_a_label'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(idx_count, 1, "secondary index must survive rollback");
        drop(conn);

        // Inject a failing statement after DROP TABLE on `clean_a` alongside a second
        // healthy table `clean_b`, proving the per-table transaction rolls back so
        // `clean_a` stays intact AND the connection resets so `clean_b` still restores.
        {
            let conn = crate::scratch_duckdb::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE clean_b (id INTEGER PRIMARY KEY, label VARCHAR);
                 INSERT INTO clean_b VALUES (10, 'b_orig');",
            )
            .unwrap();
        }
        snapshot_local_table_for_rollback(
            "items",
            &db,
            "main",
            "clean_b",
            &mut backup_root,
            &ensure_backup_dir,
            &mut saved_tables,
            &mut absent_tables,
        )
        .unwrap();
        {
            let conn = crate::scratch_duckdb::open(&db).unwrap();
            conn.execute_batch("UPDATE clean_b SET label = 'b_mut';")
                .unwrap();
        }
        saved_tables[0]
            .index_ddls
            .push("CREATE INDEX idx_broken ON no_such_table (label)".to_string());
        let touched_both = std::collections::BTreeSet::from([
            ("main".to_string(), "clean_a".to_string()),
            ("main".to_string(), "clean_b".to_string()),
        ]);
        let mut tx_errors = Vec::new();
        restore_local_tables_for_rollback(
            &db,
            backup_root.as_ref().map(|d| d.path()),
            &saved_tables,
            &absent_tables,
            &touched_both,
            &mut tx_errors,
        );
        assert_eq!(tx_errors.len(), 1, "expected restore error on broken index");
        let conn = crate::scratch_duckdb::open(&db).unwrap();
        let still_there: i64 = conn
            .query_row("SELECT COUNT(*) FROM clean_a", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            still_there, 1,
            "failed restore transaction must leave existing table intact"
        );
        let b_val: String = conn
            .query_row("SELECT label FROM clean_b WHERE id = 10", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            b_val, "b_orig",
            "ROLLBACK after failed table must let subsequent tables restore cleanly"
        );
    }

    #[test]
    fn pad_utc_timestamp_and_utc_now_format_consistently() {
        assert_eq!(
            pad_utc_timestamp("2026-12-30 03:00:00"),
            "2026-12-30 03:00:00.000000"
        );
        assert_eq!(
            pad_utc_timestamp("2026-12-30 03:00:00.5"),
            "2026-12-30 03:00:00.500000"
        );
        assert_eq!(
            pad_utc_timestamp("2026-12-30 03:00:00.123456"),
            "2026-12-30 03:00:00.123456"
        );
        assert!(
            pad_utc_timestamp("2026-12-30 03:00:00")
                < pad_utc_timestamp("2026-12-30 03:00:00.000001")
        );
        assert_eq!(
            pad_utc_timestamp("2026-12-30 03:00:00.50"),
            pad_utc_timestamp("2026-12-30 03:00:00.5")
        );
        let now = utc_now_timestamp();
        assert_eq!(now.len(), 26, "expected YYYY-MM-DD HH:MM:SS.ffffff: {now}");
        assert_eq!(&now[10..11], " ");
        assert_eq!(&now[19..20], ".");
        assert!(!now.contains('T') && !now.contains('Z'));
    }

    #[test]
    fn copy_dir_tree_and_set_path_mtime_preserve_file_and_directory_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        let file = src.join("a.txt");
        std::fs::write(&file, b"hello").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 3600);
        set_path_mtime(&file, old).unwrap();
        set_path_mtime(&src, old).unwrap();

        copy_dir_tree(&src, &dst).unwrap();
        assert!(dir_trees_equal(&src, &dst));
        let dst_file_age = std::fs::symlink_metadata(dst.join("a.txt"))
            .unwrap()
            .modified()
            .unwrap()
            .elapsed()
            .unwrap();
        let dst_dir_age = std::fs::symlink_metadata(&dst)
            .unwrap()
            .modified()
            .unwrap()
            .elapsed()
            .unwrap();
        assert!(
            dst_file_age.as_secs() >= 47 * 3600,
            "copied file must preserve old mtime: {dst_file_age:?}"
        );
        assert!(
            dst_dir_age.as_secs() >= 47 * 3600,
            "copied directory must preserve old mtime: {dst_dir_age:?}"
        );

        // Touching ONLY the directory mtime must make `dir_trees_equal` return false.
        set_path_mtime(&dst, std::time::SystemTime::now()).unwrap();
        assert!(!dir_trees_equal(&src, &dst));
        set_path_mtime(&dst, old).unwrap();
        assert!(dir_trees_equal(&src, &dst));

        // Touching ONLY the copied file's mtime must also make `dir_trees_equal` return false.
        set_path_mtime(&dst.join("a.txt"), std::time::SystemTime::now()).unwrap();
        assert!(!dir_trees_equal(&src, &dst));
    }

    #[test]
    fn seed_prior_outputs_from_other_lists_claims_files_dirs_children_and_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let scrubber = crate::secrets::SecretScrubber::new(Vec::new());
        let mut vals = IndexMap::new();
        vals.insert("id".to_string(), serde_json::json!("A"));
        let items = vec![crate::block::Item {
            key: "A".to_string(),
            values: vals,
        }];
        let filled_writes = vec![vec![
            ("build/a.csv".to_string(), AssetKind::File),
            ("build/dir_a".to_string(), AssetKind::Directory),
            ("build/sec_file.csv".to_string(), AssetKind::File),
            ("build/sec_dir".to_string(), AssetKind::Directory),
        ]];
        let other = vec![RecordedItemOutputs {
            files: vec![
                RecordedOutput {
                    path: "build/a.csv".to_string(),
                    kind: RecordedKind::File,
                    hash: "h_file".to_string(),
                    from_dir: false,
                },
                RecordedOutput {
                    path: "build/dir_a".to_string(),
                    kind: RecordedKind::Dir,
                    hash: "h_dir".to_string(),
                    from_dir: false,
                },
                RecordedOutput {
                    path: "build/dir_a/child.txt".to_string(),
                    kind: RecordedKind::File,
                    hash: "h_child".to_string(),
                    from_dir: true,
                },
                RecordedOutput {
                    path: "build/other.csv".to_string(),
                    kind: RecordedKind::File,
                    hash: "h_other".to_string(),
                    from_dir: false,
                },
            ],
            file_hashes: vec![
                RecordedHashedOutput {
                    path_hash: crate::state::content_hash(b"build/sec_file.csv"),
                    kind: RecordedKind::File,
                    hash: "h_sf".to_string(),
                    root: "build".to_string(),
                    from_dir: false,
                },
                RecordedHashedOutput {
                    path_hash: crate::state::content_hash(b"build/sec_dir"),
                    kind: RecordedKind::Dir,
                    hash: "h_sd".to_string(),
                    root: "build".to_string(),
                    from_dir: false,
                },
                RecordedHashedOutput {
                    path_hash: crate::state::content_hash(b"build/unrelated"),
                    kind: RecordedKind::File,
                    hash: "h_u".to_string(),
                    root: "build".to_string(),
                    from_dir: false,
                },
            ],
            step_keys: Vec::new(),
        }];
        let mut prior = std::collections::BTreeMap::new();
        let mut resolver = PathResolver::new(dir.path());
        seed_prior_outputs_from_other_lists(
            &mut resolver,
            "us",
            &items,
            &filled_writes,
            &other,
            &mut prior,
            &scrubber,
        );
        // Calling a second time must not duplicate records.
        seed_prior_outputs_from_other_lists(
            &mut resolver,
            "us",
            &items,
            &filled_writes,
            &other,
            &mut prior,
            &scrubber,
        );
        let rec = prior.get("us:A").expect("seeded entry for us:A");
        assert_eq!(rec.files.len(), 3);
        assert!(rec.files.iter().any(|f| f.path == "build/a.csv"));
        assert!(rec.files.iter().any(|f| f.path == "build/dir_a"));
        assert!(rec.files.iter().any(|f| f.path == "build/dir_a/child.txt"));
        assert_eq!(rec.file_hashes.len(), 2);
    }

    #[test]
    fn fold_item_check_aligns_sample_columns_by_name() {
        let mut agg: Option<contract::CheckSection> = None;
        let first = contract::CheckSection {
            name: "flag".to_string(),
            severity: "warn".to_string(),
            risk: "mismatch".to_string(),
            success: false,
            rows_returned: 1,
            sample_columns: vec!["a".to_string(), "b".to_string()],
            sample: vec![vec![Some("1".to_string()), Some("2".to_string())]],
            error: None,
            item: Some("ACME".to_string()),
        };
        let second = contract::CheckSection {
            name: "flag".to_string(),
            severity: "warn".to_string(),
            risk: "mismatch".to_string(),
            success: false,
            rows_returned: 1,
            sample_columns: vec!["b".to_string(), "c".to_string(), "a".to_string()],
            sample: vec![vec![
                Some("20".to_string()),
                Some("30".to_string()),
                Some("10".to_string()),
            ]],
            error: None,
            item: Some("APEX".to_string()),
        };
        fold_item_check(&mut agg, first);
        fold_item_check(&mut agg, second);
        let merged = agg.expect("merged check");
        assert_eq!(merged.rows_returned, 2);
        assert_eq!(merged.sample_columns, vec!["a", "b", "c"]);
        assert_eq!(
            merged.sample,
            vec![
                vec![Some("1".to_string()), Some("2".to_string()), None],
                vec![
                    Some("10".to_string()),
                    Some("20".to_string()),
                    Some("30".to_string()),
                ],
            ]
        );
    }

    #[test]
    fn list_sql_local_paths_includes_static_templates_and_excludes_declared_connections() {
        let mut catalog = std::collections::BTreeMap::new();
        catalog.insert(
            "ext_db".to_string(),
            crate::connection::ConnectionAssetTarget::LocalFile(
                "./External/Ref.duckdb".to_string(),
            ),
        );
        catalog.insert(
            "warehouse".to_string(),
            crate::connection::ConnectionAssetTarget::Remote,
        );
        let declared = declared_conn_file_paths(&catalog);
        assert!(declared.contains("external/ref.duckdb"));
        assert_eq!(declared.len(), 1);

        let mut sa = crate::asset::StepAssets::default();
        sa.sql_read_templates
            .insert("data/ref.csv".to_string(), AssetKind::File);
        sa.sql_read_templates
            .insert("data/*.csv".to_string(), AssetKind::Pattern);
        sa.sql_read_templates
            .insert("data/{{ticker}}.csv".to_string(), AssetKind::File);
        sa.sql_read_templates
            .insert("External/Ref.duckdb".to_string(), AssetKind::File);
        sa.sql_write_templates
            .insert("out/static.parquet".to_string(), AssetKind::File);
        sa.sql_write_templates
            .insert("out/glob_*.parquet".to_string(), AssetKind::Pattern);
        sa.sql_write_templates
            .insert("out/{{ticker}}.parquet".to_string(), AssetKind::File);
        sa.sql_write_templates
            .insert("./External/Ref.duckdb".to_string(), AssetKind::File);

        let filled = crate::block::FilledSql {
            sql: String::new(),
            local_read_paths: vec![
                ("data/ACME.csv".to_string(), AssetKind::File),
                ("data/ACME/*.csv".to_string(), AssetKind::Pattern),
            ],
            local_write_paths: vec![
                ("out/ACME.parquet".to_string(), AssetKind::File),
                ("out/ACME_*.parquet".to_string(), AssetKind::Pattern),
            ],
            has_uncacheable_read: false,
            replaced_graph_reads: Default::default(),
        };

        let paths = list_sql_local_paths(&sa, &filled, &declared);
        assert_eq!(
            paths,
            vec![
                ("data/ACME.csv".to_string(), true, false),
                ("data/ACME/*.csv".to_string(), true, true),
                ("out/ACME.parquet".to_string(), false, false),
                ("out/ACME_*.parquet".to_string(), false, true),
                ("data/*.csv".to_string(), true, true),
                ("data/ref.csv".to_string(), true, false),
                ("out/glob_*.parquet".to_string(), false, true),
                ("out/static.parquet".to_string(), false, false),
            ]
        );
    }

    #[test]
    fn later_step_sql_signals_tracks_live_disk_files_digests_and_intervening_writers() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = tempfile::tempdir().unwrap();
        let readonly_sql = "SELECT 1;";
        let mutating_sql = "INSERT INTO raw VALUES (2);";
        let scratch_sql = "ALTER VIEW __ARC_TMP RENAME TO out_v;";
        std::fs::write(dir.path().join("s_ro.sql"), readonly_sql).unwrap();
        std::fs::write(dir.path().join("s_mut.sql"), mutating_sql).unwrap();
        std::fs::write(dir.path().join("s_arc.sql"), scratch_sql).unwrap();
        std::fs::write(
            src_dir.path().join("c1.sql"),
            "SELECT * FROM out_v WHERE false;",
        )
        .unwrap();
        std::fs::write(
            src_dir.path().join("c_arc.sql"),
            "SELECT * FROM __arc_tmp WHERE false;",
        )
        .unwrap();

        let mut s_ro = crate::manifest::Step::new("s_ro");
        s_ro.sql = Some("s_ro.sql".to_string());
        let mut s_mut = crate::manifest::Step::new("s_mut");
        s_mut.sql = Some("s_mut.sql".to_string());
        let mut s_arc = crate::manifest::Step::new("s_arc");
        s_arc.sql = Some("s_arc.sql".to_string());
        let mut s_missing = crate::manifest::Step::new("s_missing");
        s_missing.sql = Some("missing.sql".to_string());
        let mut chk_plain = crate::manifest::Step::new("c1");
        chk_plain.check = Some("c1.sql".to_string());
        let mut chk_scratch = crate::manifest::Step::new("c_arc");
        chk_scratch.check = Some("c_arc.sql".to_string());
        let mut cmd = crate::manifest::Step::new("gen");
        cmd.command = Some("true".to_string());
        let mut op = crate::manifest::Step::new("fetch");
        op.op = Some("http_fetch@1".to_string());

        let empty_manifest = Manifest::from_yaml_str("name: p\nsteps: []\n").unwrap();
        let mut graph = AssetGraph::build(&empty_manifest, dir.path());
        graph.steps.insert(
            "s_ro".to_string(),
            crate::asset::StepAssets {
                sql_file_digest: Some(crate::asset::sha256_bytes(readonly_sql.as_bytes())),
                mutates_local_database: false,
                ..Default::default()
            },
        );
        graph.steps.insert(
            "s_arc".to_string(),
            crate::asset::StepAssets {
                sql_file_digest: Some(crate::asset::sha256_bytes(scratch_sql.as_bytes())),
                mutates_local_database: false,
                ..Default::default()
            },
        );

        let mut runtime_assets = HashMap::new();
        runtime_assets.insert(
            "s_mut".to_string(),
            crate::asset::StepAssets {
                sql_file_digest: Some(crate::asset::sha256_bytes(mutating_sql.as_bytes())),
                mutates_local_database: true,
                ..Default::default()
            },
        );

        let check = |steps: &[crate::manifest::Step]| {
            later_step_sql_signals(steps, dir.path(), src_dir.path(), &runtime_assets, &graph)
        };

        assert_eq!(check(&[]), (false, false));
        assert_eq!(check(std::slice::from_ref(&cmd)), (false, false));
        assert_eq!(check(std::slice::from_ref(&s_ro)), (false, false));
        assert_eq!(check(std::slice::from_ref(&s_mut)), (true, false));
        assert_eq!(check(std::slice::from_ref(&chk_plain)), (false, false));
        assert_eq!(check(std::slice::from_ref(&chk_scratch)), (false, true));
        assert_eq!(check(&[s_arc.clone(), s_ro.clone()]), (false, true));
        assert_eq!(check(&[cmd, s_ro.clone()]), (true, true));
        assert_eq!(check(&[op, s_ro.clone()]), (true, true));
        assert_eq!(check(std::slice::from_ref(&s_missing)), (true, true));

        // Overwriting an existing read-only SQL file changes its digest (marking mutator)
        // and adding `__arc_` is observed immediately.
        std::fs::write(dir.path().join("s_ro.sql"), mutating_sql).unwrap();
        assert_eq!(check(std::slice::from_ref(&s_ro)), (true, false));
        std::fs::write(dir.path().join("s_ro.sql"), scratch_sql).unwrap();
        assert_eq!(check(std::slice::from_ref(&s_ro)), (true, true));
    }
}
