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
) -> bool {
    let in_order = manifest.in_run_order();
    if let Some(named) = super::staleness::step_captures(step, &in_order, dir)
        && named.values().any(|capturers| {
            !capturers.is_empty()
                && capturers
                    .iter()
                    .all(|capturer| contract::is_condition_skipped(step_outcomes, &capturer.name))
        })
    {
        return true;
    }
    let Some(assets) = asset_graph.steps.get(&step.name) else {
        return false;
    };
    let Some(pos) = asset_graph
        .step_order
        .iter()
        .position(|name| name == &step.name)
    else {
        return false;
    };
    let earlier = &asset_graph.step_order[..pos];
    let placed_block_assets = check::placed_block_assets_from_env();
    for read in &assets.reads {
        if assets.produces.contains(read) {
            continue;
        }
        let read_kind = assets
            .declared_kind
            .get(read)
            .copied()
            .unwrap_or(AssetKind::Table);
        let producers: Vec<&String> = earlier
            .iter()
            .filter(|name| {
                asset_graph
                    .steps
                    .get(*name)
                    .is_some_and(|sa| sa.creates_or_contains(read, read_kind))
            })
            .collect();
        let placed_blocks: Vec<&String> = if placed_block_assets.drive_skips {
            placed_block_assets
                .blocks
                .iter()
                .filter(|(block_name, placed_sa)| {
                    earlier.iter().any(|name| name == *block_name)
                        && placed_sa.creates_or_contains(read, read_kind)
                })
                .map(|(block_name, _)| block_name)
                .collect()
        } else {
            Vec::new()
        };
        if (!producers.is_empty() || !placed_blocks.is_empty())
            && producers
                .iter()
                .all(|p| contract::is_condition_skipped(step_outcomes, p))
            && placed_blocks
                .iter()
                .all(|b| contract::is_condition_skipped(step_outcomes, b))
        {
            return true;
        }
        if let Some(conn_tables) = assets.through_reads.get(read) {
            for table in conn_tables {
                if assets.through_creates.contains(table) {
                    continue;
                }
                let table_makers: Vec<&String> = earlier
                    .iter()
                    .filter(|name| {
                        asset_graph
                            .steps
                            .get(*name)
                            .is_some_and(|sa| sa.through_creates.contains(table))
                    })
                    .collect();
                if !table_makers.is_empty()
                    && table_makers
                        .iter()
                        .all(|p| contract::is_condition_skipped(step_outcomes, p))
                {
                    return true;
                }
            }
        }
    }
    for target in assets
        .changes
        .iter()
        .chain(&assets.destroys)
        .chain(&assets.tracks_creates)
    {
        if assets.creates.contains(target) {
            continue;
        }
        let creators: Vec<&String> = earlier
            .iter()
            .filter(|name| {
                asset_graph
                    .steps
                    .get(*name)
                    .is_some_and(|sa| sa.creates.contains(target))
            })
            .collect();
        if !creators.is_empty()
            && creators
                .iter()
                .all(|c| contract::is_condition_skipped(step_outcomes, c))
        {
            return true;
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
        let creators: Vec<&String> = earlier
            .iter()
            .filter(|name| {
                asset_graph
                    .steps
                    .get(*name)
                    .is_some_and(|sa| sa.through_creates.contains(table))
            })
            .collect();
        if !creators.is_empty()
            && creators
                .iter()
                .all(|c| contract::is_condition_skipped(step_outcomes, c))
        {
            return true;
        }
    }
    // A check, measure, or conditional block that names a measure taken by earlier steps
    // whose takers were all condition-skipped must be skipped as `upstream_skipped` rather
    // than silently reading an empty `measures` row.
    let has_checks = manifest
        .leaves()
        .into_iter()
        .any(|s| s.is_check() || s.is_measure());
    if has_checks && (step.is_check() || step.is_measure() || step.only_if.is_some()) {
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
                    return true;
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
                return true;
            }
        }
    }
    false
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
    ) {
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
                    block_info: condition_block_info(sql_text, None),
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
    let mut block_assets: BTreeMap<String, String> = BTreeMap::new();
    for inner in block.steps.as_deref().unwrap_or_default() {
        if let Some(sa) = run.asset_graph.steps.get(&inner.name) {
            for created in &sa.creates {
                block_assets
                    .entry(created.clone())
                    .or_insert_with(|| sa.as_written(created).to_string());
            }
            for table in &sa.through_creates {
                block_assets
                    .entry(table.clone())
                    .or_insert_with(|| table.clone());
            }
        }
    }
    let placed = check::placed_block_assets_from_env();
    if placed.drive_skips
        && let Some(placed_sa) = placed.blocks.get(&block.name)
    {
        for created in &placed_sa.creates {
            block_assets
                .entry(created.clone())
                .or_insert_with(|| placed_sa.as_written(created).to_string());
        }
    }
    for (earlier_block, earlier_assets) in &progress.yes_blocks {
        if let Some((_, shared)) = block_assets
            .iter()
            .find(|(key, _)| earlier_assets.contains(*key))
        {
            let err = Error::BlockFailed {
                step: block.name.clone(),
                reason: format!(
                    "blocks '{earlier_block}' and '{}' both said yes, and both make '{shared}': \
                     make their conditions opposites",
                    block.name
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
                },
            );
            return Err(err);
        }
    }
    let asset_keys: BTreeSet<String> = block_assets.into_keys().collect();
    progress.yes_blocks.push((block.name.clone(), asset_keys));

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
        },
    );
    Ok(())
}
