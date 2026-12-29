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
                },
            );
            return Err(err);
        }
    }

    let block_start = Instant::now();
    let start_sec = block_start.duration_since(run.pipeline_start).as_secs_f64();

    let mut condition_info: Option<ConditionInfo> = None;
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
                    let query = check::condition_query(run.manifest, block)?;
                    let extra = step_session.extra();
                    let mut ctx = check::QueryContext {
                        engine: run.engine,
                        db_path: run.db_path,
                        env: &progress.env_map,
                        timeout: step_timeout,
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
                        block_info: condition_block_info(Some(sql_text), Some(true)),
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
        condition_info = Some(ConditionInfo {
            sql_text: sql_text.to_string(),
            answer: Some(true),
        });
    }

    if block.for_each.is_some() {
        return run_list_block(run, block, progress, condition_info, block_start, start_sec);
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
) -> Result<Vec<crate::block::Item>> {
    let query = crate::block::list_table_query(table).ok_or_else(|| Error::BlockFailed {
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
            step_timeout,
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
    block_start: Instant,
    start_sec: f64,
) -> Result<()> {
    let list = block.for_each.as_ref().expect("for_each present");
    let source_label = list_source_label(list);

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
            },
        );
        err
    };

    let read_list_res = if let Some(table) = &list.table {
        read_table_list_items(run, block, table, &list.key, progress)
    } else {
        crate::block::read_list(block, run.dir, run.db_path, &run.manifest.inputs)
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
    let items_table_lower = format!("{}_items", block.name).to_lowercase();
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

    let mut filled_writes: Vec<Vec<String>> = Vec::with_capacity(total);
    for item in &items {
        let mut item_steps = Vec::with_capacity(inner_steps.len());
        let mut item_declared_writes: Vec<String> = Vec::new();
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
            let mut step_local_paths: Vec<String> = Vec::new();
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
                        step_local_paths.push(path.clone());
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
                        step_local_paths.push(path.clone());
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
                    step_local_paths.push(path.clone());
                }
            }
            for path in &filled.produces {
                let kind = crate::asset_kind::default_kind_for_declared_name(path);
                if matches!(
                    kind,
                    AssetKind::File | AssetKind::Directory | AssetKind::Pattern
                ) {
                    step_local_paths.push(path.clone());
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
            step_local_paths.extend(crate::block::filled_non_asset_local_paths(inner, &filled));
            // Defense-in-depth: refuse any filled local read or write path that escapes
            // the Protocol folder before item 1 starts.
            for path in &step_local_paths {
                if crate::block::leaves_the_folder(path) {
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
            for (path, _kind) in &step_writes {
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
                written_paths.insert(norm_lower, (item.key.clone(), filled.name.clone()));
                item_declared_writes.push(norm);
            }
            for table in &step_tables {
                steps_writing_tables.insert(filled.name.clone());
                let lower = table.trim().to_lowercase();
                let norm_lower = lower.strip_prefix("main.").unwrap_or(&lower).to_string();
                if norm_lower == items_table_lower {
                    let err = Error::BlockFailed {
                        step: block.name.clone(),
                        reason: format!(
                            "block '{}': item '{}': step '{}' writes table '{table}', which \
                             clashes with the list table '{}_items'",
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
    let mut pending_not_found_cleanups: Vec<(Vec<String>, Vec<String>)> = Vec::new();
    let mut pending_moved_files: Vec<String> = Vec::new();
    let mut removed_any_output = false;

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

        let saved_env = progress.env_map.clone();
        let saved_captured = progress.captured_hashes.clone();
        for (k, v) in crate::block::item_env(item) {
            progress.env_map.insert(k, v);
        }

        let mut this_item_steps: Vec<ItemStep> = Vec::with_capacity(filled_steps.len());
        let mut item_files: Vec<(String, String)> = Vec::new();
        let mut owned_item_files: Vec<(String, String)> = Vec::new();
        let mut this_item_file_hashes: Vec<(String, Vec<(String, String)>)> = Vec::new();
        let mut this_item_skipped_keys: Vec<(String, String)> = Vec::new();
        let mut item_failed_step: Option<String> = None;
        let mut item_not_found = false;
        let mut item_message: Option<String> = None;
        let mut item_asked_at: Option<String> = None;
        let mut item_ran_a_step = false;

        for filled in filled_steps {
            let step_res = run.run_item_step(filled, item, &list.not_found, progress);
            if step_res.entry.attempts > 0 {
                item_ran_a_step = true;
            }
            if step_res.asked {
                item_asked_at = Some(contract::now_iso());
            }
            if let Some(agg) = inner_aggs.get_mut(&filled.name) {
                if step_res.entry.attempts > 0 {
                    agg.ran += 1;
                    agg.attempts = agg.attempts.saturating_add(step_res.entry.attempts);
                    if step_res.files.as_slice().is_empty() {
                        agg.has_non_file_outputs = true;
                    }
                } else if step_res.entry.state == "skipped" {
                    agg.skipped += 1;
                    if step_res.files.as_slice().is_empty() {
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
                if !step_res.files.as_slice().is_empty() {
                    this_item_file_hashes
                        .push((filled.name.clone(), step_res.files.as_slice().to_vec()));
                }
                for pack in step_res.packs {
                    if !agg.packs.iter().any(|p| p.pack_id == pack.pack_id) {
                        agg.packs.push(pack);
                    }
                }
                if let Some(mut cr) = step_res.child_run {
                    for check in &mut cr.flagged_checks {
                        check.item = Some(match &check.item {
                            Some(inner) => format!("{scrubbed_key}/{inner}"),
                            None => scrubbed_key.clone(),
                        });
                    }
                    match agg.child_run.as_mut() {
                        Some(existing) => {
                            existing.checks.passed += cr.checks.passed;
                            existing.checks.warned += cr.checks.warned;
                            existing.checks.failed += cr.checks.failed;
                            existing.checks.not_run += cr.checks.not_run;
                            existing.flagged_checks.extend(cr.flagged_checks);
                            if cr.outcome != "success" {
                                existing.outcome = cr.outcome;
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
            owned_item_files.extend(step_res.files.owned_slice().iter().cloned());
            item_files.extend(step_res.files.into_vec());
            this_item_steps.push(step_res.entry);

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
        let merge_recorded =
            |target: &mut RecordedItemOutputs, files: &[(String, String)], step_keys: &[String]| {
                for (p, _) in files {
                    // Never persist a path containing a declared secret (raw or
                    // `path_safe`-encoded) into `_arcform_state`; record a hash marker
                    // instead so `not_found` can verify arc previously wrote that path.
                    if run.scrubber.path_contains_secret(p) {
                        let norm_lower = crate::manifest::normalize_declared_path(p).to_lowercase();
                        let marker = crate::state::content_hash(norm_lower.as_bytes());
                        if !target.file_hashes.contains(&marker) {
                            target.file_hashes.push(marker);
                        }
                    } else if !target.files.contains(p) {
                        target.files.push(p.clone());
                    }
                }
                for sk in step_keys {
                    if !target.step_keys.contains(sk) {
                        target.step_keys.push(sk.clone());
                    }
                }
            };
        let (outcome, attempts) = if pipeline_timed_out.is_some()
            && item_failed_step.is_none()
            && !item_not_found
        {
            let mut merged = prior_outputs.remove(&rec_key).unwrap_or_default();
            merge_recorded(&mut merged, &owned_item_files, &item_step_keys);
            for (p, _) in &item_files {
                active_run_files.push(crate::manifest::normalize_declared_path(p).to_lowercase());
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
            // leaves the last good outputs and state rows intact. Clean only outputs
            // arc itself previously recorded (plain paths, or declared write paths
            // matching a recorded secret-path hash marker) or wrote in earlier steps
            // of this same item, never unrecorded pre-existing files.
            let mut files_to_clean: Vec<String> = Vec::new();
            let mut keys_to_clear: Vec<String> = Vec::new();
            if let Some(prev) = prior_outputs.remove(&rec_key) {
                files_to_clean.extend(prev.files);
                keys_to_clear.extend(prev.step_keys);
                if !prev.file_hashes.is_empty() {
                    for rel in declared_writes {
                        let norm_lower =
                            crate::manifest::normalize_declared_path(rel).to_lowercase();
                        let marker = crate::state::content_hash(norm_lower.as_bytes());
                        if prev.file_hashes.contains(&marker) && !files_to_clean.contains(rel) {
                            files_to_clean.push(rel.clone());
                        }
                    }
                }
            }
            for (rel, _) in &owned_item_files {
                if !files_to_clean.contains(rel) {
                    files_to_clean.push(rel.clone());
                }
            }
            for sk in &item_step_keys {
                if !keys_to_clear.contains(sk) {
                    keys_to_clear.push(sk.clone());
                }
            }
            pending_not_found_cleanups.push((files_to_clean, keys_to_clear));
            counts.not_found += 1;
            ("not_found", max_step_attempts)
        } else if item_failed_step.is_some() {
            let mut merged = prior_outputs.remove(&rec_key).unwrap_or_default();
            merge_recorded(&mut merged, &owned_item_files, &item_step_keys);
            for (p, _) in &item_files {
                active_run_files.push(crate::manifest::normalize_declared_path(p).to_lowercase());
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
            for (p, _) in &item_files {
                active_run_files.push(crate::manifest::normalize_declared_path(p).to_lowercase());
            }
            let current_lower: std::collections::BTreeSet<String> = item_files
                .iter()
                .map(|(p, _)| crate::manifest::normalize_declared_path(p).to_lowercase())
                .collect();
            if let Some(prev) = prior_outputs.remove(&rec_key) {
                for old_rel in prev.files {
                    let old_lower =
                        crate::manifest::normalize_declared_path(&old_rel).to_lowercase();
                    if !current_lower.contains(&old_lower) {
                        pending_moved_files.push(old_rel);
                    }
                }
            }
            let mut rec = RecordedItemOutputs::default();
            merge_recorded(&mut rec, &owned_item_files, &item_step_keys);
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
            files: item_files,
        });

        if outcome != "not_run" {
            run.stream
                .item(&block.name, &scrubbed_key, outcome, idx + 1, total);
        }

        if pipeline_timed_out.is_none()
            && idx + 1 < total
            && item_ran_a_step
            && let Some(pause) = list.pause_sec
            && pause > 0.0
        {
            let delay = Duration::from_secs_f64(pause);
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
    // preserves the last good outputs, state rows, and `list_outputs` record untouched.
    let all_not_found = pipeline_timed_out.is_none()
        && counts.failed == 0
        && counts.done == 0
        && counts.not_found == total;

    let mut inner_state_err: Option<Error> = None;
    if !all_not_found {
        // Protect every path owned by a surviving item in this run, a declared `inputs:`
        // entry, or a step outside this block before deleting any recorded path.
        let mut protected_paths: Vec<String> = normalized_inputs
            .iter()
            .map(|(_, p)| p.to_lowercase())
            .collect();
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
                    protected_paths
                        .push(crate::manifest::normalize_declared_path(p).to_lowercase());
                }
            }
        }
        protected_paths.extend(progress.list_active_files.iter().cloned());
        protected_paths.extend(active_run_files.iter().cloned());
        let mut protected_hashes: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        for rec in next_outputs.values() {
            for p in &rec.files {
                protected_paths.push(crate::manifest::normalize_declared_path(p).to_lowercase());
            }
            protected_hashes.extend(rec.file_hashes.iter().cloned());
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
                    for p in &rec.files {
                        protected_paths
                            .push(crate::manifest::normalize_declared_path(p).to_lowercase());
                    }
                    protected_hashes.extend(rec.file_hashes.iter().cloned());
                }
            }
            let is_protected = |rel: &str| {
                let norm = crate::manifest::normalize_declared_path(rel).to_lowercase();
                protected_paths
                    .iter()
                    .any(|owned| crate::manifest::normalized_paths_overlap(&norm, owned))
                    || protected_hashes.contains(&crate::state::content_hash(norm.as_bytes()))
            };
            for (files, step_keys) in &pending_not_found_cleanups {
                for rel in files {
                    if !is_protected(rel) && remove_recorded_output(run.dir, &block.name, rel)? {
                        removed_any_output = true;
                    }
                }
                for sk in step_keys {
                    if !active_step_keys.contains(sk.as_str()) && run.state.clear_step_state(sk)? {
                        removed_any_output = true;
                    }
                }
            }
            for rel in &pending_moved_files {
                if !is_protected(rel) && remove_recorded_output(run.dir, &block.name, rel)? {
                    removed_any_output = true;
                }
            }
            if pipeline_timed_out.is_none() && counts.failed == 0 {
                for (_, old) in prior_outputs {
                    for rel in &old.files {
                        if !is_protected(rel) && remove_recorded_output(run.dir, &block.name, rel)?
                        {
                            removed_any_output = true;
                        }
                    }
                    for sk in &old.step_keys {
                        if !active_step_keys.contains(sk.as_str())
                            && run.state.clear_step_state(sk)?
                        {
                            removed_any_output = true;
                        }
                    }
                }
            } else {
                for (old_key, old) in prior_outputs {
                    next_outputs.entry(old_key).or_insert(old);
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
            Ok(())
        })();
        if let Err(err) = cleanup_res {
            inner_state_err = Some(run.scrubber.scrub_error(err));
        }
        progress.list_active_files.extend(active_run_files);
    }

    // Record summary outcomes and state rows for each inner step.
    let leaves = run.manifest.leaves();
    for inner in inner_steps {
        let agg = inner_aggs.get(&inner.name).expect("seeded for each inner");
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
        if state_str == "success" || state_str == "skipped" {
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
            },
        );
        return Err(err);
    }

    if counts.failed > 0 {
        let err = run.scrubber.scrub_error(Error::ItemsFailed {
            block: block.name.clone(),
            failed: counts.failed,
            total,
            first: first_failure.unwrap_or_default(),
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
            },
        );
        return Err(err);
    }

    if counts.done == 0 && counts.not_found == total {
        let err = run.scrubber.scrub_error(Error::BlockFailed {
            step: block.name.clone(),
            reason: format!(
                "block '{}': none of the {total} items was found",
                block.name
            ),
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
            },
        );
        return Err(err);
    }

    // Record the block's state row (for every list block, conditional or plain) using a
    // content hash over `<block>_items` without `attempts` or `asked_at`. Updating the
    // row when that hash changes moves `last_run_at` so downstream readers of
    // `<block>_items` re-run whenever the items table changed and skip when it did not.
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
            },
        );
        return Err(err);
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
        },
    );
    Ok(())
}

/// Files and per-item state keys arc recorded for one item of a `for_each` block, kept
/// in `_arcform_state` under `list_outputs:<block>` so a subsequent `not_found` answer or
/// item removal deletes only outputs arc itself wrote inside the Protocol folder.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
struct RecordedItemOutputs {
    files: Vec<String>,
    /// SHA-256 digests of normalised lowercase paths containing declared secrets (stored
    /// instead of raw paths so secrets never reach `_arcform_state`, while `not_found`
    /// can still verify arc wrote a declared write path before deleting it).
    file_hashes: Vec<String>,
    step_keys: Vec<String>,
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

/// Remove a single recorded item output path (and its `.arcmeta` sidecar, if present)
/// strictly inside `dir`. Never follows symlinks or deletes outside `dir`. Treats an
/// already-absent file as a no-op (`Ok(false)`), and propagates any other filesystem
/// error with `block_name` so hooks receive `ARC_FAILED_STEP` and stale files cannot
/// silently survive a successful run.
fn remove_recorded_output(dir: &Path, block_name: &str, rel: &str) -> Result<bool> {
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
    let remove_one = |target: &Path| -> Result<bool> {
        let meta = match std::fs::symlink_metadata(target) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                return Err(fail(format!(
                    "could not inspect stale output '{}': {e}",
                    target.display()
                )));
            }
        };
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
        let res = if meta.file_type().is_symlink() || meta.is_file() {
            std::fs::remove_file(target)
        } else if meta.is_dir() {
            let canon_target = std::fs::canonicalize(target).map_err(|e| {
                fail(format!(
                    "could not resolve stale folder '{}': {e}",
                    target.display()
                ))
            })?;
            if !canon_target.starts_with(&canon_dir) || canon_target == canon_dir {
                return Ok(false);
            }
            std::fs::remove_dir_all(&canon_target)
        } else {
            return Ok(false);
        };
        match res {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(fail(format!(
                "could not remove stale output '{}': {e}",
                target.display()
            ))),
        }
    };
    let full = dir.join(&norm);
    let removed_main = remove_one(&full)?;
    let mut sidecar = full.as_os_str().to_os_string();
    sidecar.push(".arcmeta");
    let removed_sidecar = remove_one(Path::new(&sidecar))?;
    Ok(removed_main || removed_sidecar)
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
        let err = remove_recorded_output(&gone, "fetch_all", "build/a.csv").unwrap_err();
        let Error::BlockFailed { step, reason } = err else {
            panic!("expected BlockFailed, got {err:?}");
        };
        assert_eq!(step, "fetch_all");
        assert!(reason.contains("block 'fetch_all'"), "{reason}");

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
}
