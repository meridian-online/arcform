//! Running one step of a Protocol: whether it is due, its attempts, and what the run records
//! of it.

use sha2::{Digest, Sha256};

use super::staleness::{
    Staleness, earlier_steps_to_rebaseline, rebaselined_artifact_hash, rebaselined_input_hash,
};
use super::*;
use crate::precondition::Precondition;

/// What a run holds for each step.
pub(super) struct StepRun<'a> {
    pub(super) manifest: &'a Manifest,
    pub(super) dir: &'a Path,
    /// Where the Protocol's own files are, when `dir` is a copy of its folder.
    pub(super) effective_source_dir: &'a Path,
    pub(super) db_path: &'a Path,
    /// The run's database as DuckDB names it in a query.
    pub(super) local_catalog: &'a str,
    pub(super) engine: &'a dyn Engine,
    pub(super) state: &'a dyn StateBackend,
    pub(super) asset_graph: &'a AssetGraph,
    pub(super) step_sqls: &'a std::collections::BTreeMap<String, crate::introspect::StepSql>,
    pub(super) all_produced: &'a std::collections::HashSet<String>,
    pub(super) staleness: &'a Staleness,
    pub(super) descriptors: &'a [crate::connection::ConnectionDescriptor],
    pub(super) step_needs: &'a HashMap<String, crate::connection::Needs>,
    pub(super) session: &'a mut ConnectionSession,
    pub(super) pack_plan: &'a mut PackPlan,
    pub(super) fetch_cache: Option<&'a crate::fetch_cache::FetchCache>,
    pub(super) resolved_params: &'a HashMap<String, String>,
    pub(super) dotenv_vars: &'a HashMap<String, String>,
    pub(super) secret_resolver: &'a crate::secrets::SecretResolver,
    pub(super) all_declared_secret_vars: &'a std::collections::BTreeSet<String>,
    /// The secret values child runs have handed back so far.
    pub(super) forwarded_secrets: &'a std::sync::Mutex<Vec<String>>,
    /// How many of `forwarded_secrets` the scrubber already holds.
    pub(super) synced_forwarded_len: &'a mut usize,
    pub(super) scrubber: &'a mut crate::secrets::SecretScrubber,
    pub(super) extensions: &'a mut ExtensionRecheck,
    pub(super) stream: &'a mut contract::RunStream,
    pub(super) overrides: &'a RunOverrides,
    pub(super) assets: AssetRunOptions,
    pub(super) force: bool,
    pub(super) publish: bool,
    pub(super) pipeline_start: Instant,
    pub(super) pipeline_timeout: Option<Duration>,
    pub(super) stdout_style: terminal::Style,
}

/// What steps add to a run.
pub(super) struct Progress {
    /// The environment of each step to come, with the outputs earlier steps captured.
    pub(super) env_map: HashMap<String, String>,
    /// The hash of the value each step has captured in this run, by step name.
    pub(super) captured_hashes: HashMap<String, String>,
    /// Each step's outcome so far, for the run log.
    pub(super) step_outcomes: HashMap<String, contract::StepOutcome>,
    /// Every measure this run has taken so far, in run order: what a check reads as
    /// `measures`.
    pub(super) run_measures: IndexMap<String, Option<f64>>,
    /// Earlier runs' measures: what a check reads as `measure_history`.
    pub(super) run_history: Vec<check::HistoryRow>,
    pub(super) run_written: Vec<WrittenOutput>,
    /// Downstream steps made stale at runtime after an upstream step executed.
    pub(super) live_stale: std::collections::HashSet<String>,
    /// Downstream steps forced stale at runtime even when `upstream_unchanged` would see
    /// an unchanged block timestamp (for example, readers of `asked_at` after a refresh).
    pub(super) forced_stale: std::collections::HashSet<String>,
    /// What was decided about the steps to come after a wait, since what they read may have
    /// arrived after the run's first decision.
    pub(super) rechecked: Option<Staleness>,
    /// Whether a wait has ended since the steps to come were last judged.
    pub(super) recheck: bool,
    /// Conditional blocks that already answered yes in this run, with the assets and
    /// connection-table targets their inner steps create, so a second block saying yes
    /// and sharing one is stopped before its steps start.
    pub(super) yes_blocks: Vec<YesBlock>,
    /// Normalised lowercase paths claimed by surviving items of earlier `for_each` blocks
    /// in this run (including files from precondition-gated skips that were not recorded
    /// in `list_outputs`), so a later list block's stale-output cleanup never deletes them.
    pub(super) list_active_files: Vec<String>,
    /// Pre-existing unowned directories declared by earlier `for_each` blocks in this run:
    /// kept out of `list_active_files` so they still block overlapping writes from later
    /// list blocks and protect the directory itself without masking cleanup of moved,
    /// dropped, or `not_found` child files recorded by a later list block.
    pub(super) list_active_unowned_dirs: Vec<String>,
    /// `(block_name, table_lower)` pairs written by earlier `for_each` blocks in this run,
    /// so a later list block filling the same concrete table name is refused before item 1.
    pub(super) list_active_tables: Vec<(String, String)>,
    /// Seeded `not_found` cleanup candidates held until later unevaluated conditional list
    /// blocks are decided: deleted and pruned if those blocks are skipped, dropped if any
    /// answers yes.
    pub(super) deferred_list_cleanups: Vec<super::block_run::DeferredListCleanup>,
    /// Indirect connection needs captured against the live Protocol `Definitions` active
    /// when each step was reached in this run, so a later `DROP VIEW` / `CREATE OR REPLACE`
    /// cannot erase an earlier step's indirect reach before re-baselining checks run.
    pub(super) step_indirect_needs: HashMap<String, crate::connection::Needs>,
    /// Steps whose on-disk `sql:` file differed from the text `AssetGraph` read before
    /// the run when they executed (for example, generated or rewritten by an earlier step).
    pub(super) sql_changed_from_graph: std::collections::HashSet<String>,
    pub(super) executed: usize,
    pub(super) succeeded: usize,
    pub(super) skipped: usize,
    pub(super) total_retries: usize,
}

/// A conditional block that answered yes in the current run, recording the created
/// assets and connection-table targets its steps own.
pub(super) struct YesBlock {
    pub(super) name: String,
    pub(super) assets: Vec<(String, crate::asset_kind::AssetKind)>,
    pub(super) through_creates: std::collections::BTreeSet<String>,
}

/// The status the run's state row takes when a step ends the run with `err`.
pub(super) fn run_status(err: &Error) -> &'static str {
    match err {
        Error::PipelineTimeout { .. } => "timeout",
        // Failures `retry:` may try again, once the attempts are used up.
        Error::StepFailed { .. }
        | Error::SourceAnswered { .. }
        | Error::ItemsFailed { .. }
        | Error::ChildRunFailed { .. }
        | Error::StepTimeout { .. } => "failed",
        _ => "error",
    }
}

impl StepRun<'_> {
    /// Whether `step`'s live connection needs (from its current SQL file and the
    /// session's live view/macro definitions after `on_init` and executed steps) differ
    /// from the planned needs certified during pre-run staleness. Returns `true` if the
    /// SQL file disappeared or became unreadable mid-run so execution reaches the standard
    /// missing/unreadable SQL failure path and records the failure in every run artefact.
    fn live_needs_stale(&self, step: &crate::manifest::Step) -> bool {
        let Some(sql_file) = step.sql_file() else {
            return false;
        };
        let Some(planned_needs) = self.step_needs.get(&step.name) else {
            return false;
        };
        match self
            .session
            .needs_for_step(self.manifest, step, &self.dir.join(sql_file))
        {
            Ok(live_needs) => live_needs != *planned_needs,
            Err(_) => true,
        }
    }

    /// Whether `step` is due to run as things stand now, and why it may be skipped when it
    /// is not.
    fn freshness(
        &self,
        step: &crate::manifest::Step,
        progress: &Progress,
    ) -> Result<(bool, Option<SkipReason>)> {
        if self.overrides.no_publish && step_publishes(step) {
            Ok((false, Some(SkipReason::ChildPublishDisabled)))
        } else {
            // A step due for a reason of its own after a wait runs, whatever was decided
            // before the first step. Any other that is due then is decided below, as one
            // that was due from the start is.
            let rechecked = progress.rechecked.as_ref();
            let forced = progress.forced_stale.contains(&step.name)
                || rechecked.is_some_and(|now| {
                    now.stale.contains(&step.name) && !now.propagated.contains_key(&step.name)
                });
            let mut is_stale = forced
                || self.staleness.stale.contains(&step.name)
                || rechecked.is_some_and(|now| now.stale.contains(&step.name))
                || progress.live_stale.contains(&step.name);
            let mut skip_reason = self.staleness.skip_reasons.get(&step.name).copied();
            // Stale only because a step upstream of it is: if the steps that ran left
            // everything this one reads as it last read it, it is fresh after all.
            let propagated_reason = self
                .staleness
                .propagated
                .get(&step.name)
                .copied()
                .or(skip_reason);
            if !forced
                && is_stale
                && let Some(reason) = propagated_reason
            {
                match upstream_unchanged(
                    step,
                    &self.manifest.leaves(),
                    self.dir,
                    self.state,
                    self.asset_graph,
                    self.all_produced,
                ) {
                    Ok(true) => {
                        is_stale = false;
                        skip_reason = Some(reason);
                    }
                    Ok(false) => {}
                    Err(err) => return Err(err),
                }
            }
            if is_stale || self.live_needs_stale(step) {
                Ok((true, None))
            } else {
                Ok((false, skip_reason))
            }
        }
    }

    /// Judge `step` and those after it again once a wait has ended, from the files, remote
    /// assets and preconditions as they are now: what the run waited for may be what they
    /// read. Those already due for a reason of their own stay due and are not asked about.
    fn judge_again(&self, step: &crate::manifest::Step, progress: &mut Progress) -> Result<()> {
        if !progress.recheck || self.force {
            return Ok(());
        }
        let to_come: std::collections::HashSet<String> = self
            .manifest
            .in_run_order()
            .into_iter()
            .skip_while(|other| other.name != step.name)
            .map(|other| other.name.clone())
            .filter(|name| {
                !self.staleness.stale.contains(name) || self.staleness.propagated.contains_key(name)
            })
            .collect();
        let now = super::staleness::compute_staleness(&mut super::staleness::StalenessInputs {
            protocol: super::staleness::ProtocolAssets {
                manifest: self.manifest,
                dir: self.dir,
                source_dir: self.effective_source_dir,
                state: self.state,
                asset_graph: self.asset_graph,
                all_produced: self.all_produced,
            },
            force: false,
            no_publish: self.overrides.no_publish,
            env: Some(&progress.env_map),
            strip_env: self.all_declared_secret_vars,
            secret_resolver: Some(self.secret_resolver),
            scrubber: Some(self.scrubber),
            resolved_params: self.resolved_params,
            packs: self.pack_plan,
            step_needs: Some(self.step_needs),
            external_cache: None,
            only: Some(&to_come),
        })?;
        progress.rechecked = Some(now);
        progress.recheck = false;
        Ok(())
    }

    /// Make the checks a run makes before its first step for `step`, when it became due only
    /// after a wait: its secrets, its connections' credentials and its packs, and the
    /// captured values it names. Its connections themselves are checked as it opens them.
    fn prepare_late_step(
        &mut self,
        step: &crate::manifest::Step,
        progress: &Progress,
    ) -> Result<()> {
        let late = !self.staleness.stale.contains(&step.name)
            && progress
                .rechecked
                .as_ref()
                .is_some_and(|now| now.stale.contains(&step.name));
        if !late {
            return Ok(());
        }
        // A captured value is not kept between runs, and the step that captures it may have
        // been passed over before the wait. The next run finds this step due from the start
        // and runs that one too.
        let in_order = self.manifest.in_run_order();
        for (name, capturers) in
            super::staleness::step_captures(step, &in_order, self.dir).unwrap_or_default()
        {
            if let Some(last) = capturers.last()
                && !capturers
                    .iter()
                    .any(|c| progress.captured_hashes.contains_key(&c.name))
            {
                return Err(Error::BlockFailed {
                    step: step.name.clone(),
                    reason: format!(
                        "step '{}': what it reads changed while the run waited, and it needs \
                         ARC_PARAM_{name}, which step '{}' captures and was skipped; run again, \
                         and both will run",
                        step.name, last.name
                    ),
                });
            }
        }
        let only_this = std::collections::HashSet::from([step.name.clone()]);
        let needs = self
            .step_needs
            .get(&step.name)
            .cloned()
            .unwrap_or_else(crate::connection::Needs::none);
        crate::secrets::check_missing_secrets(
            self.manifest,
            &only_this,
            Some(&needs),
            self.publish,
            self.secret_resolver,
        )?;
        self.pack_plan.ensure(&only_this, self.assets)
    }

    /// Whether a step after the pause `step` would run: one in its block, or in the
    /// Protocol when the pause stands outside one. A wait is not counted, since it is there
    /// for the steps after it. A list's steps, and those of a block whose condition did not
    /// last say yes, count as due: whether they run is known only once the run is there.
    fn work_follows(&self, step: &crate::manifest::Step, progress: &Progress) -> Result<bool> {
        let steps: Vec<&crate::manifest::Step> = match self.manifest.block_of(&step.name) {
            Some(block) => block.steps.iter().flatten().collect(),
            None => self.manifest.leaves(),
        };
        let after = steps
            .into_iter()
            .skip_while(|other| other.name != step.name)
            .skip(1)
            .filter(|later| later.wait.is_none());
        for later in after {
            let skipped = super::block_run::is_upstream_skipped(
                later,
                self.manifest,
                self.dir,
                self.asset_graph,
                &progress.step_outcomes,
            )?;
            if !skipped && self.freshness(later, progress)?.0 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Run the wait `step`, or pass over a fixed pause that nothing after it needs, and
    /// record it as any step is.
    fn run_wait_step(
        &mut self,
        step: &crate::manifest::Step,
        progress: &mut Progress,
    ) -> Result<()> {
        if is_pause(step) && !self.force {
            match self.work_follows(step, progress) {
                Ok(true) => {}
                Ok(false) => {
                    super::block_run::skip_leaf(self, step, SkipReason::HashClean, progress);
                    return Ok(());
                }
                Err(err) => return Err(self.fail_step_state(step, progress, None, err)),
            }
        }
        let started = Instant::now();
        let start_sec = started.duration_since(self.pipeline_start).as_secs_f64();
        let mut notes = Vec::new();
        let waited = super::wait_run::run_wait(self, step, progress, &mut notes);
        progress.recheck = true;
        let elapsed = started.elapsed();
        if waited.asked > 0 {
            progress.executed += 1;
        }
        if let Err(err) = waited.result {
            // A run out of time before the first look leaves the row as it was, as it does
            // for any step.
            if waited.asked > 0 || !matches!(err, Error::PipelineTimeout { .. }) {
                record_failed_step_state(self.state, &step.name, WAIT_HASH, self.scrubber);
            }
            println!(
                "{}",
                terminal::format_verb_line(
                    self.stdout_style,
                    VerbTone::Fail,
                    "Failed",
                    &step.name,
                    None,
                    Some(elapsed),
                )
            );
            self.stream.step(&step.name, "failed");
            let error = Some(step_error_text(&err, self.scrubber));
            let outcome = wait_outcome("failed", waited.asked, error, start_sec, elapsed, notes);
            progress.step_outcomes.insert(step.name.clone(), outcome);
            return Err(err);
        }
        if let Err(err) = self.state.record_step(
            &step.name,
            RanWith {
                sql_hash: WAIT_HASH,
                ..RanWith::default()
            },
            StepStatus::Success,
        ) {
            let executed = ExecutedState {
                attempts: waited.asked,
                start_sec,
                elapsed,
                check: None,
                child_run: None,
            };
            return Err(self.fail_step_state(step, progress, Some(executed), err));
        }
        progress.succeeded += 1;
        println!(
            "{}",
            terminal::format_verb_line(
                self.stdout_style,
                VerbTone::Done,
                "Waited",
                &step.name,
                None,
                Some(elapsed),
            )
        );
        self.stream.step(&step.name, "success");
        let outcome = wait_outcome("success", waited.asked, None, start_sec, elapsed, notes);
        progress.step_outcomes.insert(step.name.clone(), outcome);
        Ok(())
    }

    /// Run the filled wait `step` for one item of a list, or pass over a fixed pause when
    /// none of `later`, the item's steps after it, would run.
    pub(super) fn run_item_wait(
        &mut self,
        step: &crate::manifest::Step,
        item: &crate::block::Item,
        later: &[crate::manifest::Step],
        owned: &ItemOwned<'_>,
        question: &ItemQuestion<'_>,
        progress: &mut Progress,
    ) -> ItemStepRun {
        let ended = |state: &str, attempts: u32, error: Option<Error>| ItemStepRun {
            entry: contract::ItemStep {
                step: step.name.clone(),
                state: state.to_string(),
                attempts,
                start_sec: None,
                duration_sec: None,
                check: None,
                child_run: None,
            },
            files: Vec::new(),
            asked: false,
            not_found: false,
            state_touched: false,
            packs: Vec::new(),
            check: None,
            child_run: None,
            error,
        };
        if is_pause(step)
            && !self.force
            && !self.item_work_follows(step, item, later, owned, question, progress)
        {
            return ended("skipped", 0, None);
        }
        let started = Instant::now();
        let start_sec = started.duration_since(self.pipeline_start).as_secs_f64();
        let waited = super::wait_run::run_wait(self, step, progress, &mut Vec::new());
        progress.recheck = true;
        let state_key = item_state_key(&step.name, &item.key, self.scrubber);
        let result = waited.result.and_then(|()| {
            let ran_with = RanWith {
                sql_hash: WAIT_HASH,
                ..RanWith::default()
            };
            self.state
                .record_step(&state_key, ran_with, StepStatus::Success)
                .map_err(|e| self.scrubber.scrub_error(e))
        });
        let mut done = match result {
            Ok(()) => ended("success", waited.asked, None),
            Err(err) if waited.asked == 0 && matches!(err, Error::PipelineTimeout { .. }) => {
                return ended("failed", 0, Some(err));
            }
            Err(err) => {
                record_failed_step_state(self.state, &state_key, WAIT_HASH, self.scrubber);
                ended("failed", waited.asked, Some(err))
            }
        };
        done.state_touched = true;
        if waited.asked > 0 {
            done.entry.start_sec = Some(start_sec);
            done.entry.duration_sec = Some(started.elapsed().as_secs_f64());
        }
        done
    }

    /// Whether any of `later`, the item's steps after its fixed `pause`, would run as things
    /// stand now. Waits don't count, and a source remembered not to have the item ends it.
    fn item_work_follows(
        &self,
        pause: &crate::manifest::Step,
        item: &crate::block::Item,
        later: &[crate::manifest::Step],
        owned: &ItemOwned<'_>,
        question: &ItemQuestion<'_>,
        progress: &Progress,
    ) -> bool {
        let mut left = owned.earlier_steps.to_vec();
        let mut given = question.earlier_steps.to_vec();
        for step in std::iter::once(pause).chain(later) {
            let owned = ItemOwned {
                earlier_steps: &left,
                ..*owned
            };
            let question = ItemQuestion {
                earlier_steps: &given,
                ..*question
            };
            let mut files = Vec::new();
            if step.wait.is_none() {
                let asked_with = self.asks_with(step, item, &owned, &question, progress);
                if self
                    .remembered_not_found(step, item, &question, asked_with.as_deref(), progress)
                    .is_some()
                {
                    return false;
                }
                let hashes = self.item_step_hashes(step, item, None, progress);
                let ItemFreshness::Fresh(made) =
                    self.item_freshness(step, item, &hashes, None, &owned, progress)
                else {
                    return true;
                };
                files.extend(
                    made.into_iter()
                        .filter(|f| !f.is_sidecar)
                        .map(|f| (f.path, f.hash)),
                );
            }
            let Ok((ran, asked)) = self.item_marks(step, item, &files, &owned, &question, progress)
            else {
                return true;
            };
            left.push(ran);
            given.push(asked);
        }
        false
    }

    /// Runs `step`, or skips it when it is fresh, and records its state row, stream line,
    /// printed line and outcome. Never calls `state.finish_run`: the caller does, once,
    /// because a step that fails does not always end the run.
    pub(super) fn run(
        &mut self,
        step: &crate::manifest::Step,
        progress: &mut Progress,
    ) -> Result<()> {
        let at_step = self.session.indirect_needs_for_step(self.manifest, step);
        progress
            .step_indirect_needs
            .entry(step.name.clone())
            .and_modify(|existing| existing.merge(at_step.clone()))
            .or_insert(at_step);

        if super::block_run::is_upstream_skipped(
            step,
            self.manifest,
            self.dir,
            self.asset_graph,
            &progress.step_outcomes,
        )? {
            super::block_run::skip_leaf(self, step, SkipReason::UpstreamSkipped, progress);
            return Ok(());
        }

        // Any other wait asks whatever comes after it, so the steps to come are judged later.
        if (step.wait.is_none() || is_pause(step))
            && let Err(err) = self.judge_again(step, progress)
        {
            return Err(self.fail_step_state(step, progress, None, err));
        }
        if step.wait.is_some() {
            return self.run_wait_step(step, progress);
        }

        let (is_stale, skip_reason) = match self.freshness(step, progress) {
            Ok(decided) => decided,
            Err(err) => return Err(self.fail_step_state(step, progress, None, err)),
        };

        if !is_stale {
            // Fresh: report the typed reason (hash_clean / precondition_*) and record
            // it so history selectors can read it back.
            let detail = skip_reason.map(|r| self.stdout_style.dimmed(format!("({})", r.as_str())));
            println!(
                "{}",
                terminal::format_verb_line(
                    self.stdout_style,
                    VerbTone::Skipped,
                    "Skipped",
                    &step.name,
                    detail.as_deref(),
                    None,
                )
            );
            progress.skipped += 1;
            self.stream.step(&step.name, "skipped");
            // A fresh step's tables are measured as a step that ran has them, so the
            // run's measures have no hole where nothing changed.
            let measure = measure_section(
                IndexMap::new(),
                step,
                self.db_path,
                self.asset_graph,
                &mut progress.run_measures,
            );
            progress.step_outcomes.insert(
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
                    block_info: None,
                    notes: Vec::new(),
                },
            );
            return Ok(());
        }
        if let Err(err) = self.prepare_late_step(step, progress) {
            // A failed row makes the next run find the step due from the start.
            let hash = match self.state.get_step_state(&step.name) {
                Ok(prior) => prior.map(|prior| prior.sql_hash).unwrap_or_default(),
                Err(_) => String::new(),
            };
            record_failed_step_state(self.state, &step.name, &hash, self.scrubber);
            return Err(self.fail_step_state(step, progress, None, err));
        }

        // Check pipeline timeout before executing.
        if let Some(pt) = self.pipeline_timeout {
            let elapsed = self.pipeline_start.elapsed();
            if elapsed >= pt {
                let detail = self.stdout_style.dimmed("(pipeline timeout)");
                println!(
                    "{}",
                    terminal::format_verb_line(
                        self.stdout_style,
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
                self.stream.step(&step.name, "failed");
                let check = step.is_check().then(|| {
                    let mut c = check::not_run(step, &err);
                    self.scrubber.scrub_check_section(&mut c);
                    c
                });
                progress.step_outcomes.insert(
                    step.name.clone(),
                    contract::StepOutcome {
                        state: "failed".to_string(),
                        attempts: 0,
                        skip_reason: None,
                        error: Some(step_error_text(&err, self.scrubber)),
                        start_sec: None,
                        duration_sec: None,
                        report: None,
                        check,
                        measure: None,
                        packs: Vec::new(),
                        child_run: None,
                        block_info: None,
                        notes: Vec::new(),
                    },
                );
                return Err(err);
            }
        }

        // Compute the SQL hash for this step (for state recording).
        let (mut sql_hash, sql_content) = if let Some(sql) = step.sql_file() {
            let sql_path = self.dir.join(sql);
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
                            self.stdout_style,
                            VerbTone::Fail,
                            "Failed",
                            &step.name,
                            None,
                            None,
                        )
                    );
                    self.stream.step(&step.name, "failed");
                    let check = step.is_check().then(|| {
                        let mut c = check::not_run(step, &err);
                        self.scrubber.scrub_check_section(&mut c);
                        c
                    });
                    progress.step_outcomes.insert(
                        step.name.clone(),
                        contract::StepOutcome {
                            state: "failed".to_string(),
                            attempts: 0,
                            skip_reason: None,
                            error: Some(step_error_text(&err, self.scrubber)),
                            start_sec: None,
                            duration_sec: None,
                            report: None,
                            check,
                            measure: None,
                            packs: Vec::new(),
                            child_run: None,
                            block_info: None,
                            notes: Vec::new(),
                        },
                    );
                    return Err(err);
                }
            };
            let hash = sql_config_hash_with_needs(
                self.manifest,
                step,
                &content,
                self.asset_graph.steps.get(&step.name),
                self.descriptors,
                self.step_needs.get(&step.name),
            );
            (hash, Some(content))
        } else if step.op.is_some() {
            (
                progress
                    .rechecked
                    .as_ref()
                    .and_then(|now| now.op_config_hashes.get(&step.name))
                    .or_else(|| self.staleness.op_config_hashes.get(&step.name))
                    .cloned()
                    .unwrap_or_else(|| op_config_hash(step, self.effective_source_dir))
                    .unwrap_or_default(),
                None,
            )
        } else if step.command.is_some() {
            (command_config_hash(step), None)
        } else {
            (String::new(), None)
        };

        // Whether this exact SQL step has previously succeeded in `_arcform_state`
        // (preserved across any intervening failed attempt via `last_success_sql_hash`),
        // used to safely drop a previously created `manage-ddl` `rename_table`
        // destination on re-run without touching untracked tables or table comments.
        let prior_sql_state = if step.sql.is_some() {
            match self.state.get_step_state(&step.name) {
                Ok(prev) => prev,
                Err(err) => return Err(self.fail_step_state(step, progress, None, err)),
            }
        } else {
            None
        };
        let rerun_owned_rename =
            prior_sql_state.is_some_and(|prev| prev.last_success_sql_hash == sql_hash);

        let capture_stdout = step.output.is_some();

        // Resolve effective retry policy: step-level overrides defaults wholesale.
        // Hooks do not inherit manifest defaults — only pipeline steps do.
        let effective_retry = step.retry.as_ref().or_else(|| {
            self.manifest
                .defaults
                .as_ref()
                .and_then(|d| d.retry.as_ref())
        });

        let max_attempts = effective_retry.map_or(1, |r| r.max_attempts);

        let mut last_error = None;
        // What a check step found on its last attempt, for the record.
        let mut check_section: Option<contract::CheckSection> = None;
        // What a measure step measured, for the record and for the checks after it.
        let mut measured: IndexMap<String, Option<f64>> = IndexMap::new();
        // Live connection needs actually attached by a regular SQL step when it ran, so
        // generated/rewritten SQL files and view-redirected steps record accurate hashes.
        let mut executed_needs: Option<crate::connection::Needs> = None;
        // Advisory notes recorded on the step's last attempt (e.g. BigQuery view rewrites).
        let mut step_notes: Vec<String> = Vec::new();

        // Wall-clock timer for this step — spans every attempt and its backoff sleep,
        // captured into the contract as `duration_sec` (per-step timing, replacing the
        // discarded pipeline-wide retry count).
        let step_start = Instant::now();
        let start_sec = step_start.duration_since(self.pipeline_start).as_secs_f64();

        // Snapshot earlier steps that read verified disjoint base tables of any local
        // database file this step mutates in place (and currently match their recorded
        // `artifact_hash` and `input_hash`), so their baseline advances once this step
        // succeeds without hiding external edits or view dependencies.
        let leaves = self.manifest.leaves();
        let rebaseline_candidates = match earlier_steps_to_rebaseline(
            step,
            &leaves,
            self.manifest,
            self.dir,
            self.state,
            self.asset_graph,
            self.all_produced,
            |earlier| {
                let mut indirect = self.session.indirect_needs_for_step(self.manifest, earlier);
                if let Some(at_step) = progress.step_indirect_needs.get(&earlier.name) {
                    indirect.merge(at_step.clone());
                }
                indirect
            },
        ) {
            Ok(candidates) => candidates,
            Err(err) => return Err(self.fail_step_state(step, progress, None, err)),
        };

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
                    if self
                        .pipeline_timeout
                        .is_some_and(|limit| outlasts(self.pipeline_start.elapsed(), delay, limit))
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
                progress.total_retries += 1;
            }

            // Capture external remote read validators BEFORE execution (and before
            // clamping `step_timeout` to the remaining pipeline time, so probe time
            // is accounted for in the pipeline budget). Re-probed per retry attempt
            // so a retry never reuses an earlier attempt's validator.
            let step_remote = if step_can_skip(step) {
                step_remote_assets(step, self.asset_graph, self.all_produced)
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
            let attempt_start = Instant::now();
            let step_timeout = {
                let step_t = step.timeout_sec.map(Duration::from_secs_f64);
                if let Some(pt) = self.pipeline_timeout {
                    let remaining = pt.saturating_sub(self.pipeline_start.elapsed());
                    match step_t {
                        Some(st) => Some(st.min(remaining)),
                        None => Some(remaining),
                    }
                } else {
                    step_t
                }
            };

            let context = StepContext {
                manifest: self.manifest,
                engine: self.engine,
                resolver: self.secret_resolver,
                strip_env: self.all_declared_secret_vars,
                scrubber: self.scrubber,
            };
            let result = if step.is_check()
                && let Some(source) = ProtocolSql::step(step, self.dir)
            {
                // Recheck the file before building the step's connection session so a file
                // rewritten mid-run is refused before any unused connection is attached or
                // validated, matching regular SQL steps and hooks.
                check_again(self.extensions, self.engine, &source)
                    .and_then(|()| {
                        StepSqlSession::for_step(
                            step,
                            &source.path,
                            &context,
                            self.session,
                            self.extensions,
                        )
                    })
                    .and_then(|step_session| {
                        step_notes.clear();
                        run_step_query(
                            &SqlRun {
                                engine: self.engine,
                                db_path: self.db_path,
                                source: &source,
                                env: &progress.env_map,
                                timeout: step_timeout,
                                extra: step_session.extra(),
                            },
                            &StepQuery {
                                step,
                                dir: self.dir,
                                manifest: self.manifest,
                                local_catalog: self.local_catalog,
                                measures: &progress.run_measures,
                                history: &progress.run_history,
                                secret_resolver: self.secret_resolver,
                                scrubber: self.scrubber,
                                needs: step_session.needs.as_ref(),
                                offline: self.assets.offline
                                    || crate::local_assets::run_plan::offline_from_env(),
                            },
                            &mut step_notes,
                            self.extensions,
                            |query, ctx| check::run_check(step, query, ctx),
                        )
                    })
                    .and_then(|mut section| {
                        self.scrubber.scrub_check_section(&mut section);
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
                                self.scrubber,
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
                && let Some(source) = ProtocolSql::step(step, self.dir)
            {
                // Recheck the file before building the step's connection session, matching
                // regular SQL steps, checks and hooks.
                check_again(self.extensions, self.engine, &source)
                    .and_then(|()| {
                        StepSqlSession::for_step(
                            step,
                            &source.path,
                            &context,
                            self.session,
                            self.extensions,
                        )
                    })
                    .and_then(|step_session| {
                        step_notes.clear();
                        run_step_query(
                            &SqlRun {
                                engine: self.engine,
                                db_path: self.db_path,
                                source: &source,
                                env: &progress.env_map,
                                timeout: step_timeout,
                                extra: step_session.extra(),
                            },
                            &StepQuery {
                                step,
                                dir: self.dir,
                                manifest: self.manifest,
                                local_catalog: self.local_catalog,
                                measures: &progress.run_measures,
                                history: &progress.run_history,
                                secret_resolver: self.secret_resolver,
                                scrubber: self.scrubber,
                                needs: step_session.needs.as_ref(),
                                offline: self.assets.offline
                                    || crate::local_assets::run_plan::offline_from_env(),
                            },
                            &mut step_notes,
                            self.extensions,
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
            } else if let Some(source) = ProtocolSql::step(step, self.dir) {
                // Before each attempt: a step earlier in the run, or an earlier attempt of
                // this one, can have written over the file since a check read it.
                check_and_prepare(self.extensions, self.engine, &source).and_then(|prepared| {
                    let step_session = StepSqlSession::for_step(
                        step,
                        &source.path,
                        &context,
                        self.session,
                        self.extensions,
                    )?;
                    executed_needs = step_session.needs.clone();
                    let sql_run = SqlRun {
                        engine: self.engine,
                        db_path: self.db_path,
                        source: &source,
                        env: &progress.env_map,
                        timeout: step_timeout,
                        extra: step_session.extra(),
                    };
                    // A step on a connection runs its one query there, through the
                    // connection's extension, and lands the result in a local table.
                    if let Some((alias, kind)) =
                        crate::connection::resolved_step_connection(self.manifest, step)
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
                            Some(self.local_catalog),
                        )?;
                        let prepared = PreparedSql::copy(&source.path, wrapped.as_bytes())?;
                        return execute_prepared_sql(&sql_run, &prepared, self.extensions);
                    }
                    step_notes.clear();
                    let probe_start = Instant::now();
                    let prepared = rewrite_bigquery_views_for_step(
                        &BqViewRewriteContext {
                            manifest: self.manifest,
                            dir: self.dir,
                            secret_resolver: self.secret_resolver,
                            scrubber: self.scrubber,
                            step_name: &step.name,
                            timeout: step_timeout,
                            offline: self.assets.offline
                                || crate::local_assets::run_plan::offline_from_env(),
                        },
                        executed_needs.as_ref(),
                        &source.path,
                        prepared,
                        &mut step_notes,
                    )?;
                    let remaining_timeout =
                        remaining_after_probe(step_timeout, probe_start.elapsed(), &step.name)?;
                    let sql_run = SqlRun {
                        timeout: remaining_timeout,
                        ..sql_run
                    };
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
                    ensure_sql_output_parents(step, self.dir, self.asset_graph)?;
                    let ready_folder = ready_output_folder(step, self.dir, prepared.path())?;
                    let result = execute_prepared_sql(&sql_run, &prepared, self.extensions);
                    if let Some(folder) = ready_folder {
                        folder.finish(result.is_ok());
                    }
                    result
                })
            } else if step.op.is_some() {
                self.execute_op_once(step, step_timeout, attempt_start, None, progress)
            } else if step.command.is_some() {
                self.execute_command_once(step, capture_stdout, step_timeout, progress)
            } else {
                unreachable!("validation ensures sql, command, or op is present")
            };

            {
                let forwarded = self
                    .forwarded_secrets
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if forwarded.len() > *self.synced_forwarded_len {
                    *self.scrubber = self
                        .scrubber
                        .merged_with(&forwarded[*self.synced_forwarded_len..]);
                    *self.synced_forwarded_len = forwarded.len();
                    self.stream.set_scrubber(self.scrubber.clone());
                }
            }

            match result {
                Ok(mut output) => {
                    if let Some(sql_file) = step.sql_file() {
                        let bytes = std::fs::read(self.dir.join(sql_file)).ok();
                        if let Some(sql_text) =
                            bytes.as_deref().and_then(|b| std::str::from_utf8(b).ok())
                        {
                            self.session.record_sql(sql_text);
                        }
                        let expected = self
                            .asset_graph
                            .steps
                            .get(&step.name)
                            .and_then(|sa| sa.sql_file_digest);
                        let actual = bytes.map(|b| <[u8; 32]>::from(Sha256::digest(&b)));
                        if actual.is_none_or(|digest| expected != Some(digest)) {
                            progress.sql_changed_from_graph.insert(step.name.clone());
                        }
                    }
                    let runtime_graph = executed_needs
                        .as_ref()
                        .filter(|actual| self.step_needs.get(&step.name) != Some(*actual))
                        .map(|actual| {
                            self.asset_graph.with_step_local_connection_reads(
                                self.manifest,
                                &step.name,
                                actual,
                            )
                        });
                    let record_graph = runtime_graph.as_ref().unwrap_or(self.asset_graph);
                    if let (Some(content), Some(actual)) =
                        (sql_content.as_deref(), executed_needs.as_ref())
                        && runtime_graph.is_some()
                    {
                        sql_hash = sql_config_hash_with_needs(
                            self.manifest,
                            step,
                            content,
                            record_graph.steps.get(&step.name),
                            self.descriptors,
                            Some(actual),
                        );
                    }
                    if let Some(ref mut cr) = output.child_run {
                        for check in &mut cr.flagged_checks {
                            self.scrubber.scrub_check_section(check);
                        }
                    }
                    progress.executed += 1;
                    // An operator that captures its child's output (to parse its
                    // stdout, or to keep its stderr for a failure's error) holds
                    // back what the child wrote to stderr until it exits. Pass it
                    // on now: a streaming operator or a `command:` step shows the
                    // same lines live, and a diagnostic written on success, such
                    // as a count of rows that embedded as zero vectors, is meant
                    // to be read.
                    write_held_stderr(&self.scrubber.scrub(&output.stderr));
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
                            self.dir,
                            record_graph,
                            self.all_produced,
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
                            let missing = missing_declared_produces(step, self.dir, record_graph);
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
                    let (pack_usages, pack_hash) = self.pack_plan.usage_for_step(&step.name);
                    if step.output.is_some() {
                        let value = output.stdout.as_deref().unwrap_or_default();
                        progress
                            .captured_hashes
                            .insert(step.name.clone(), captured_hash(value, self.scrubber));
                    }
                    let param_hash = with_captures(
                        step_param_fingerprint(
                            step,
                            self.dir,
                            &self.manifest.params,
                            self.resolved_params,
                        ),
                        step,
                        &self.manifest.leaves(),
                        self.dir,
                        &progress.captured_hashes,
                    );
                    // What it read from upstream, for a later run's upstream re-run to
                    // compare against. A step with no skip path never needs it.
                    let input_hash = if step_can_skip(step) {
                        match upstream_inputs(
                            step,
                            &self.manifest.leaves(),
                            self.dir,
                            self.state,
                            record_graph,
                            self.all_produced,
                        ) {
                            Ok(inputs) => inputs.map(|inputs| inputs.to_row()).unwrap_or_default(),
                            Err(err) => {
                                return Err(self.fail_step_state(
                                    step,
                                    progress,
                                    Some(ExecutedState {
                                        attempts: attempt,
                                        start_sec,
                                        elapsed: step_start.elapsed(),
                                        check: None,
                                        child_run: output.child_run,
                                    }),
                                    err,
                                ));
                            }
                        }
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
                    if let Err(err) = self.state.record_step(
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
                    ) {
                        return Err(self.fail_step_state(
                            step,
                            progress,
                            Some(ExecutedState {
                                attempts: attempt,
                                start_sec,
                                elapsed: step_start.elapsed(),
                                check: check_section.take(),
                                child_run: output.child_run,
                            }),
                            err,
                        ));
                    }
                    if step_sql_matches_graph(step, self.dir, record_graph, progress) {
                        for cand in &rebaseline_candidates {
                            if !step_sql_matches_graph(cand.step, self.dir, record_graph, progress)
                            {
                                continue;
                            }
                            let mut indirect = self
                                .session
                                .indirect_needs_for_step(self.manifest, cand.step);
                            if let Some(at_step) = progress.step_indirect_needs.get(&cand.step.name)
                            {
                                indirect.merge(at_step.clone());
                            }
                            if record_graph
                                .rebaseline_check(step, cand.step, self.manifest, &indirect)
                                .is_none()
                            {
                                continue;
                            }
                            let Some(post_artifact) = rebaselined_artifact_hash(
                                cand,
                                self.dir,
                                record_graph,
                                self.all_produced,
                            ) else {
                                continue;
                            };
                            let post_input = if let Some(snap) = &cand.input_hash {
                                match upstream_inputs(
                                    cand.step,
                                    &leaves,
                                    self.dir,
                                    self.state,
                                    record_graph,
                                    self.all_produced,
                                ) {
                                    Ok(Some(inputs)) => {
                                        let Some(row) = rebaselined_input_hash(
                                            step,
                                            cand.step,
                                            snap,
                                            inputs,
                                            record_graph,
                                        ) else {
                                            continue;
                                        };
                                        Some(row)
                                    }
                                    Ok(None) => continue,
                                    Err(err) => {
                                        // `step` has already executed and committed `Success`
                                        // in `_arcform_state`. Re-baselining is a skip
                                        // optimisation; skipping it keeps every run record in
                                        // agreement and safely lets `cand` re-run next time.
                                        terminal::eprintln_warning_scrubbed(
                                            format!(
                                                "could not refresh recorded inputs for '{}' after '{}': {err}",
                                                cand.step.name, step.name
                                            ),
                                            self.scrubber,
                                        );
                                        continue;
                                    }
                                }
                            } else {
                                None
                            };
                            if let Err(err) = self.state.update_step_hashes(
                                &cand.step.name,
                                &post_artifact,
                                post_input.as_deref(),
                            ) {
                                terminal::eprintln_warning_scrubbed(
                                    format!(
                                        "could not refresh recorded hashes for '{}' after '{}': {err}",
                                        cand.step.name, step.name
                                    ),
                                    self.scrubber,
                                );
                            }
                        }
                    }
                    progress.succeeded += 1;
                    progress.live_stale.extend(downstream_for_step(
                        &step.name,
                        &self.manifest.leaves(),
                        self.dir,
                        record_graph,
                    ));
                    // What the step's declared tools were at the moment it ran — the
                    // identity the next run compares against. Recorded here rather
                    // than at plan time so a step that was un-skipped and then never
                    // reached keeps its old identity and runs again.
                    let record_env_owned = step_uses_env_secrets(step).then(|| {
                        env_with_step_secrets(
                            &progress.env_map,
                            &step.secrets,
                            self.secret_resolver,
                        )
                    });
                    let record_env = record_env_owned.as_ref().unwrap_or(&progress.env_map);
                    precondition::record_all(
                        &step.preconditions,
                        self.dir,
                        &step.name,
                        record_env,
                        self.all_declared_secret_vars,
                        Some(&*self.scrubber),
                    );

                    // If this step captures output, inject it as ARC_PARAM_ for downstream steps.
                    if let Some(ref output_name) = step.output {
                        let captured = output.stdout.unwrap_or_default();
                        let env_key = format!("ARC_PARAM_{}", output_name.to_uppercase());
                        progress.env_map.insert(env_key, captured);
                    }

                    last_error = None;
                    self.stream.step(&step.name, "success");
                    let measure_own_count = measured.len();
                    let measure = measure_section(
                        std::mem::take(&mut measured),
                        step,
                        self.db_path,
                        self.asset_graph,
                        &mut progress.run_measures,
                    );
                    let step_elapsed = step_start.elapsed();
                    let written =
                        collect_written_outputs(step, self.dir, self.asset_graph, measure.as_ref());
                    record_run_written(&mut progress.run_written, &written);
                    if step.is_check() {
                        if let Some(section) = check_section.as_ref().filter(|c| !c.success) {
                            let rows = section.rows_returned;
                            let detail = self.stdout_style.dimmed(format!(
                                "({} {})",
                                terminal::format_count(rows),
                                if rows == 1 { "row" } else { "rows" }
                            ));
                            println!(
                                "{}",
                                terminal::format_verb_line(
                                    self.stdout_style,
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
                                    self.stdout_style,
                                    VerbTone::Done,
                                    "Checked",
                                    &step.name,
                                    None,
                                    Some(step_elapsed),
                                )
                            );
                        }
                    } else if step.is_measure() {
                        let detail = self.stdout_style.dimmed(format!(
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
                                self.stdout_style,
                                VerbTone::Done,
                                "Measured",
                                &step.name,
                                Some(&detail),
                                Some(step_elapsed),
                            )
                        );
                    } else {
                        let detail = combine_step_detail(
                            format_step_outputs(&written, self.stdout_style),
                            self.staleness
                                .stale_reasons
                                .get(&step.name)
                                .map(String::as_str),
                            self.stdout_style,
                        );
                        println!(
                            "{}",
                            terminal::format_verb_line(
                                self.stdout_style,
                                VerbTone::Done,
                                "Ran",
                                &step.name,
                                detail.as_deref(),
                                Some(step_elapsed),
                            )
                        );
                    }
                    progress.step_outcomes.insert(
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
                            block_info: None,
                            notes: std::mem::take(&mut step_notes),
                        },
                    );
                    break;
                }
                Err(Error::StepFailed { code, stderr, .. }) => {
                    let stderr = self.scrubber.scrub(&stderr);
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
                        message: self.scrubber.scrub(&message),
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
                    let message = self.scrubber.scrub(&message);
                    if let Some(ref mut cr) = child_run {
                        for check in &mut cr.flagged_checks {
                            self.scrubber.scrub_check_section(check);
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
                    let e = self.scrubber.scrub_error(e);
                    // Non-retryable errors (StepExecution, a refusal by the check just
                    // before the step runs, a failed error check, etc.) — halt immediately.
                    let check = match &e {
                        Error::CheckFailed { check, .. } => Some((**check).clone()),
                        _ if step.is_check() => {
                            let mut c = check::not_run(step, &e);
                            self.scrubber.scrub_check_section(&mut c);
                            Some(c)
                        }
                        _ => None,
                    };
                    let step_elapsed = step_start.elapsed();
                    let fail_detail = match &e {
                        Error::CheckFailed { check, .. } => {
                            Some(self.stdout_style.dimmed(format!(
                                "({} {})",
                                terminal::format_count(check.rows_returned),
                                if check.rows_returned == 1 {
                                    "row"
                                } else {
                                    "rows"
                                }
                            )))
                        }
                        _ => None,
                    };
                    println!(
                        "{}",
                        terminal::format_verb_line(
                            self.stdout_style,
                            VerbTone::Fail,
                            "Failed",
                            &step.name,
                            fail_detail.as_deref(),
                            Some(step_elapsed),
                        )
                    );
                    record_failed_step_state(self.state, &step.name, &sql_hash, self.scrubber);
                    self.stream.step(&step.name, "failed");
                    progress.step_outcomes.insert(
                        step.name.clone(),
                        contract::StepOutcome {
                            state: "failed".to_string(),
                            attempts: attempt,
                            skip_reason: None,
                            error: Some(step_error_text(&e, self.scrubber)),
                            start_sec: Some(start_sec),
                            duration_sec: Some(step_elapsed.as_secs_f64()),
                            report: None,
                            check,
                            measure: None,
                            packs: Vec::new(),
                            child_run: None,
                            block_info: None,
                            notes: std::mem::take(&mut step_notes),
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
                    self.stdout_style,
                    VerbTone::Fail,
                    "Failed",
                    &step.name,
                    None,
                    Some(step_elapsed),
                )
            );
            progress.executed += 1;
            record_failed_step_state(self.state, &step.name, &sql_hash, self.scrubber);
            self.stream.step(&step.name, "failed");
            let child_run = match &err {
                Error::ChildRunFailed { child_run, .. } => child_run.as_deref().cloned(),
                _ => None,
            };
            progress.step_outcomes.insert(
                step.name.clone(),
                contract::StepOutcome {
                    state: "failed".to_string(),
                    attempts: attempts_made,
                    skip_reason: None,
                    error: Some(step_error_text(&err, self.scrubber)),
                    start_sec: Some(start_sec),
                    duration_sec: Some(step_elapsed.as_secs_f64()),
                    report: None,
                    // A check whose query did not run counts as failed, whatever its
                    // severity.
                    check: step.is_check().then(|| {
                        let mut c = check::not_run(step, &err);
                        self.scrubber.scrub_check_section(&mut c);
                        c
                    }),
                    measure: None,
                    packs: Vec::new(),
                    child_run,
                    block_info: None,
                    notes: std::mem::take(&mut step_notes),
                },
            );
            return Err(err);
        }

        Ok(())
    }

    /// Record a step that failed while reading or writing its state row: print `Failed`,
    /// emit its stream event and `StepOutcome` (preserving any check or child-run results
    /// already produced when the step executed), and return the scrubbed error.
    fn fail_step_state(
        &mut self,
        step: &crate::manifest::Step,
        progress: &mut Progress,
        executed: Option<ExecutedState>,
        err: Error,
    ) -> Error {
        let err = self.scrubber.scrub_error(err);
        let (attempts, start_sec, duration_sec, elapsed, check, child_run) = match executed {
            Some(exec) => (
                exec.attempts,
                Some(exec.start_sec),
                Some(exec.elapsed.as_secs_f64()),
                Some(exec.elapsed),
                exec.check,
                exec.child_run,
            ),
            None => (0, None, None, None, None, None),
        };
        println!(
            "{}",
            terminal::format_verb_line(
                self.stdout_style,
                VerbTone::Fail,
                "Failed",
                &step.name,
                None,
                elapsed,
            )
        );
        self.stream.step(&step.name, "failed");
        progress.step_outcomes.insert(
            step.name.clone(),
            contract::StepOutcome {
                state: "failed".to_string(),
                attempts,
                skip_reason: None,
                error: Some(step_error_text(&err, self.scrubber)),
                start_sec,
                duration_sec,
                report: None,
                check,
                measure: None,
                packs: Vec::new(),
                child_run,
                block_info: None,
                notes: Vec::new(),
            },
        );
        err
    }

    /// Run an operator step once, resolving packs, secrets, and any operator connection.
    fn execute_op_once(
        &mut self,
        step: &crate::manifest::Step,
        step_timeout: Option<Duration>,
        attempt_start: Instant,
        workspace_key: Option<&str>,
        progress: &Progress,
    ) -> Result<StepOutput> {
        self.execute_op_once_tracking_contact(
            step,
            step_timeout,
            attempt_start,
            workspace_key,
            progress,
        )
        .map(|(out, _)| out)
    }

    fn execute_op_once_tracking_contact(
        &mut self,
        step: &crate::manifest::Step,
        step_timeout: Option<Duration>,
        attempt_start: Instant,
        workspace_key: Option<&str>,
        progress: &Progress,
    ) -> Result<(StepOutput, bool)> {
        let op_ref = step.op.as_deref().expect("execute_op_once requires op");
        operator::resolve(op_ref)
            .and_then(|op| Ok((op, self.pack_plan.resolved_for_step(&step.name)?)))
            .and_then(|(op, packs)| {
                let with = step.with.clone().unwrap_or(serde_yaml::Value::Null);
                let (step_env_owned, step_secrets) =
                    if operator::pinned_script::runs_a_carried_script(op.name()) {
                        (
                            Some(env_with_step_secrets(
                                &progress.env_map,
                                &step.secrets,
                                self.secret_resolver,
                            )),
                            self.secret_resolver
                                .resolve_step_secrets(step.secrets.iter().map(String::as_str)),
                        )
                    } else {
                        let reqs = op.required_secrets(&with)?;
                        (
                            None,
                            self.secret_resolver
                                .resolve_step_secrets(reqs.iter().map(|r| r.env_var.as_str())),
                        )
                    };
                let op_env = step_env_owned.as_ref().unwrap_or(&progress.env_map);
                let connection = match op.connection(&with) {
                    Some(uses) => {
                        let Some(declared) = self.manifest.connections.get(uses.name) else {
                            return Err(Error::ManifestValidation(format!(
                                "step '{}': connection '{}' is not declared under connections:",
                                step.name, uses.name
                            )));
                        };
                        if uses.writes
                            && let Some(path) = declared.path.as_deref()
                            && declared.r#type.is_local_file(Some(path))
                        {
                            let file = operator::canonical_path(&self.dir.join(path));
                            for (input, spec) in &self.manifest.inputs {
                                let theirs = operator::canonical_path(&self.dir.join(&spec.path));
                                if file.starts_with(&theirs)
                                    || operator::same_file_within(&file, &theirs)
                                {
                                    return Err(Error::ManifestValidation(format!(
                                        "step '{}': connection '{}' writes to '{path}', which is \
                                         the declared input inputs.{input} ('{}') (an input comes \
                                         from outside the Protocol)",
                                        step.name, uses.name, spec.path
                                    )));
                                }
                            }
                        }
                        let attaches = self.session.for_operator(
                            self.manifest,
                            &uses,
                            self.db_path,
                            self.engine,
                            self.extensions,
                        )?;
                        Some(operator::OpConnection {
                            name: uses.name.to_string(),
                            connection: declared.clone(),
                            prelude: attaches.prelude,
                            sources: attaches.sources,
                            made: self.state.made_table(workspace_key.unwrap_or(&step.name))?,
                            made_now: std::sync::Mutex::new(None),
                            env: self.session.lookup.clone(),
                            scrub: attaches.scrub,
                            extensions: self.manifest.extensions.clone(),
                        })
                    }
                    None => None,
                };
                let ctx = operator::OpContext {
                    dir: self.dir,
                    db_path: self.db_path,
                    env: op_env,
                    dotenv: self.dotenv_vars,
                    timeout: step_timeout
                        .map(|limit| limit.saturating_sub(attempt_start.elapsed())),
                    cache: self.fetch_cache,
                    packs,
                    step_name: &step.name,
                    workspace_key,
                    source_dir: self.effective_source_dir,
                    force: self.force,
                    publish: self.publish,
                    no_publish: self.overrides.no_publish,
                    offline: self.assets.offline
                        || crate::local_assets::run_plan::offline_from_env(),
                    assets: self.assets,
                    forwarded_secrets: self.forwarded_secrets,
                    secrets: &step_secrets,
                    strip_env: self.all_declared_secret_vars,
                    scrubber: self.scrubber,
                    parent_inputs: &self.manifest.inputs,
                    connection,
                };
                let ran = op.run_tracking_contact(&with, &ctx);
                let made = ctx.connection.as_ref().and_then(|handed| {
                    handed
                        .made_now
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                });
                match made {
                    Some(made) => {
                        let recorded = self
                            .state
                            .record_made_table(workspace_key.unwrap_or(&step.name), &made);
                        match (ran, recorded) {
                            (Ok(output), Ok(())) => Ok(output),
                            (Err(e), _) => Err(e),
                            (Ok(_), Err(e)) => Err(Error::StateBackend(format!(
                                "step '{}' wrote {}, but arc could not record that it made that \
                                 table, so its next run will refuse it unless the step says \
                                 existing: true: {e}",
                                step.name, made.table
                            ))),
                        }
                    }
                    None => ran,
                }
            })
    }

    /// Run a `command:` step once with its resolved environment and secret stripping.
    fn execute_command_once(
        &mut self,
        step: &crate::manifest::Step,
        capture_stdout: bool,
        step_timeout: Option<Duration>,
        progress: &Progress,
    ) -> Result<StepOutput> {
        let command = step
            .command
            .as_deref()
            .expect("execute_command_once requires command");
        let step_env =
            env_with_step_secrets(&progress.env_map, &step.secrets, self.secret_resolver);
        let step_readonly_vars = crate::precondition::ToolConfig::env_vars_for(&step.preconditions);
        self.engine.execute_command(
            command,
            &step_env,
            self.all_declared_secret_vars,
            &step_readonly_vars,
            capture_stdout,
            Some(&*self.scrubber),
            step_timeout,
        )
    }

    /// Whether any SQL or check step in `remaining` (or any non-SQL step before the last
    /// SQL or check step in `remaining`) is due for `item`, or staged tables for `item` are
    /// absent from `_arcform_blocks`. When true, every SQL and check step of `item` runs so
    /// `_arcform_item` holds every table a later SQL step or check reads without needing to
    /// reconstruct the scratch schema.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn item_sql_chain_due(
        &self,
        block_name: &str,
        expect_staged_tables: bool,
        item: &crate::block::Item,
        remaining: &[crate::manifest::Step],
        owned: &ItemOwned<'_>,
        question: &ItemQuestion<'_>,
        runtime_step_assets: &HashMap<String, crate::asset::StepAssets>,
        progress: &Progress,
    ) -> (bool, Option<ItemFreshness>) {
        let Some(last_sql_idx) = remaining.iter().rposition(|s| s.sql_file().is_some()) else {
            return (false, None);
        };
        let mut left = owned.earlier_steps.to_vec();
        let mut given = question.earlier_steps.to_vec();
        let mut first_freshness: Option<ItemFreshness> = None;
        for (idx, step) in remaining[..=last_sql_idx].iter().enumerate() {
            let owned = ItemOwned {
                earlier_steps: &left,
                ..*owned
            };
            let question = ItemQuestion {
                earlier_steps: &given,
                ..*question
            };
            let mut files = Vec::new();
            if step.wait.is_some() {
                // Any non-pause wait before a later SQL/check step asks an external source
                // that may change before the wait finishes, so rebuild the item's SQL chain
                // together rather than letting the later SQL step run alone with an empty
                // `_arcform_item` schema.
                if !is_pause(step) {
                    return (true, first_freshness);
                }
            } else {
                let sa_override = runtime_step_assets.get(&step.name);
                let hashes = self.item_step_hashes(step, item, sa_override, progress);
                match self.item_freshness(step, item, &hashes, sa_override, &owned, progress) {
                    ItemFreshness::Fresh(made) => {
                        files.extend(
                            made.iter()
                                .filter(|f| !f.is_sidecar)
                                .map(|f| (f.path.clone(), f.hash.clone())),
                        );
                        if idx == 0 {
                            first_freshness = Some(ItemFreshness::Fresh(made));
                        }
                    }
                    ItemFreshness::Due => {
                        if idx == 0 {
                            first_freshness = Some(ItemFreshness::Due);
                        }
                        return (true, first_freshness);
                    }
                    err_freshness @ (ItemFreshness::Unread(_)
                    | ItemFreshness::PreconditionFailed(_)) => {
                        if idx == 0 {
                            first_freshness = Some(err_freshness);
                        }
                        return (false, first_freshness);
                    }
                }
            }
            let Ok((ran, asked)) = self.item_marks(step, item, &files, &owned, &question, progress)
            else {
                return (false, first_freshness);
            };
            left.push(ran);
            given.push(asked);
        }
        if expect_staged_tables {
            match crate::block_tables::item_has_staged_tables(self.db_path, block_name, &item.key) {
                Ok(true) => {}
                Ok(false) => return (true, Some(ItemFreshness::Due)),
                Err(err) => return (false, Some(ItemFreshness::Unread(err))),
            }
        }
        (false, first_freshness)
    }

    /// Fill `{{column}}` placeholders inside quoted string literals of `sql_text` for a
    /// list item's SQL or check step.
    fn fill_item_sql(
        &self,
        step: &crate::manifest::Step,
        item: &crate::block::Item,
        sql_text: &str,
        step_assets_override: Option<&crate::asset::StepAssets>,
    ) -> Result<crate::block::FilledSql> {
        let default_sa = crate::asset::StepAssets::default();
        let sa = step_assets_override
            .or_else(|| self.asset_graph.steps.get(&step.name))
            .unwrap_or(&default_sa);
        let conn_type =
            crate::connection::resolved_step_connection(self.manifest, step).map(|(_, kind)| kind);
        crate::block::fill_sql_detailed(
            &step.name,
            sql_text,
            item,
            sa,
            Some(self.engine),
            conn_type,
        )
    }

    /// Read and fill a list item's SQL or check file from `self.dir` (falling back to
    /// `self.effective_source_dir` when absent), returning `None` for non-SQL steps or on
    /// read/fill error.
    fn filled_item_sql_for_step(
        &self,
        step: &crate::manifest::Step,
        item: &crate::block::Item,
        step_assets_override: Option<&crate::asset::StepAssets>,
    ) -> Option<crate::block::FilledSql> {
        let sql_file = step.sql_file()?;
        let path = self.dir.join(sql_file);
        let text = std::fs::read_to_string(&path)
            .or_else(|_| std::fs::read_to_string(self.effective_source_dir.join(sql_file)))
            .ok()?;
        self.fill_item_sql(step, item, &text, step_assets_override)
            .ok()
    }

    /// Re-validate a list SQL or check file right before execution when its on-disk bytes
    /// differ from the digest validated in `AssetGraph::build` / block preflight (for
    /// example when an earlier step of the same item generated or rewrote the SQL file).
    /// Always validates filled local read and write paths for the current item, including
    /// on the digest-match fast path (for items 2+ after an earlier item cached generated SQL).
    #[allow(clippy::too_many_arguments)]
    fn validate_runtime_list_sql(
        manifest: &Manifest,
        dir: &Path,
        effective_source_dir: &Path,
        engine: &dyn Engine,
        asset_graph: &AssetGraph,
        step: &crate::manifest::Step,
        item: &crate::block::Item,
        raw_sql: &str,
        conn_type: Option<crate::connection::ConnectionType>,
        runtime_step_assets: &mut HashMap<String, crate::asset::StepAssets>,
        sql_table_producers: &mut HashMap<String, String>,
        forbidden_tables: &std::collections::HashSet<String>,
    ) -> Result<(crate::asset::StepAssets, crate::block::FilledSql)> {
        let block_name = manifest
            .block_of(&step.name)
            .map_or(step.name.as_str(), |b| b.name.as_str());
        let current_digest = crate::asset::sha256_bytes(raw_sql.as_bytes());
        let existing_sa = runtime_step_assets
            .get(&step.name)
            .or_else(|| asset_graph.steps.get(&step.name));
        if let Some(sa) = existing_sa
            && sa.sql_file_digest == Some(current_digest)
        {
            let filled = crate::block::fill_sql_detailed(
                &step.name,
                raw_sql,
                item,
                sa,
                Some(engine),
                conn_type,
            )?;
            for (path, kind) in &filled.local_read_paths {
                super::block_run::verify_list_local_path(
                    dir,
                    &manifest.inputs,
                    block_name,
                    &item.key,
                    &step.name,
                    path,
                    true,
                    false,
                    *kind == AssetKind::Pattern,
                )?;
            }
            for (path, kind) in &filled.local_write_paths {
                super::block_run::verify_list_local_path(
                    dir,
                    &manifest.inputs,
                    block_name,
                    &item.key,
                    &step.name,
                    path,
                    false,
                    false,
                    *kind == AssetKind::Pattern,
                )?;
            }
            return Ok((sa.clone(), filled));
        }

        crate::block::refuse_list_sql_isolation_escape(&step.name, raw_sql, false)?;
        crate::block::refuse_sql_placeholders_outside_quotes(
            &step.name,
            raw_sql,
            Some(engine),
            conn_type,
        )?;
        let conn_catalog = crate::connection::connection_catalog(manifest);
        let declared_conn_files: std::collections::HashSet<String> = conn_catalog
            .values()
            .filter_map(|t| match t {
                crate::connection::ConnectionAssetTarget::LocalFile(p) => {
                    Some(crate::manifest::normalize_declared_path(p).to_lowercase())
                }
                crate::connection::ConnectionAssetTarget::Remote => None,
            })
            .collect();
        let (step_sql, fresh_sa) = crate::asset::refresh_list_sql_step_assets(
            manifest,
            step,
            raw_sql,
            None,
            &conn_catalog,
        )?;
        if step.sql.is_some() && crate::check::creates_remote_url(&fresh_sa) {
            return Err(Error::BlockFailed {
                step: step.name.clone(),
                reason: format!(
                    "step '{}' publishes, so it can't be inside a list: put it after the block",
                    step.name
                ),
            });
        }
        let list_key = manifest
            .block_of(&step.name)
            .and_then(|b| b.for_each.as_ref())
            .map_or("item", |f| f.key.as_str());
        for created in &fresh_sa.creates {
            let kind = fresh_sa
                .declared_kind
                .get(created)
                .copied()
                .unwrap_or(AssetKind::Table);
            if matches!(kind, AssetKind::File | AssetKind::Directory) {
                let written = fresh_sa.as_written(created);
                return Err(Error::BlockFailed {
                    step: step.name.clone(),
                    reason: format!(
                        "step '{}' writes {written} for each item: use a column in its path, \
                         such as {{{{{list_key}}}}}",
                        step.name
                    ),
                });
            }
        }
        let mut updated_surviving: Option<HashMap<String, String>> = None;
        if let Some(block) = manifest.block_of(&step.name) {
            let mut effective_graph = asset_graph.clone();
            for (k, v) in runtime_step_assets.iter() {
                effective_graph.steps.insert(k.clone(), v.clone());
            }
            effective_graph
                .steps
                .insert(step.name.clone(), fresh_sa.clone());
            let mut raw_overrides: HashMap<String, String> = HashMap::new();
            let mut block_sqls: std::collections::BTreeMap<String, crate::introspect::StepSql> =
                std::collections::BTreeMap::new();
            for inner in block.steps.as_deref().unwrap_or_default() {
                if inner.name == step.name {
                    raw_overrides.insert(inner.name.clone(), raw_sql.to_string());
                    block_sqls.insert(inner.name.clone(), step_sql.clone());
                } else if let Some(sf) = inner.sql_file()
                    && let Ok(text) = std::fs::read_to_string(dir.join(sf))
                        .or_else(|_| std::fs::read_to_string(effective_source_dir.join(sf)))
                {
                    if let Ok((parsed, parsed_sa)) = crate::asset::refresh_list_sql_step_assets(
                        manifest,
                        inner,
                        &text,
                        None,
                        &conn_catalog,
                    ) {
                        effective_graph.steps.insert(inner.name.clone(), parsed_sa);
                        block_sqls.insert(inner.name.clone(), parsed);
                    }
                    raw_overrides.insert(inner.name.clone(), text);
                }
            }
            crate::block::refuse_list_block_sql_rules(
                manifest,
                block,
                dir,
                &effective_graph,
                &block_sqls,
                &raw_overrides,
                false,
            )?;
            let surviving = crate::block::surviving_item_sql_tables(
                block.steps.as_deref().unwrap_or_default(),
                &raw_overrides,
                &block_sqls,
                &effective_graph,
            );
            for (norm, producer) in &surviving {
                if crate::block::is_reserved_internal_table(norm) || forbidden_tables.contains(norm)
                {
                    return Err(Error::BlockFailed {
                        step: producer.clone(),
                        reason: format!(
                            "step '{producer}' writes table '{norm}', which is reserved or \
                             collides with another step or block"
                        ),
                    });
                }
            }
            updated_surviving = Some(surviving);
        }
        let filled = crate::block::fill_sql_detailed(
            &step.name,
            raw_sql,
            item,
            &fresh_sa,
            Some(engine),
            conn_type,
        )?;
        for (path, kind) in &filled.local_read_paths {
            super::block_run::verify_list_local_path(
                dir,
                &manifest.inputs,
                block_name,
                &item.key,
                &step.name,
                path,
                true,
                false,
                *kind == AssetKind::Pattern,
            )?;
        }
        for (path, kind) in &filled.local_write_paths {
            super::block_run::verify_list_local_path(
                dir,
                &manifest.inputs,
                block_name,
                &item.key,
                &step.name,
                path,
                false,
                false,
                *kind == AssetKind::Pattern,
            )?;
        }
        for (tpl, kind) in &fresh_sa.sql_read_templates {
            if crate::block::placeholders(tpl).is_empty()
                && !declared_conn_files
                    .contains(&crate::manifest::normalize_declared_path(tpl).to_lowercase())
            {
                super::block_run::verify_list_local_path(
                    dir,
                    &manifest.inputs,
                    block_name,
                    &item.key,
                    &step.name,
                    tpl,
                    true,
                    false,
                    *kind == AssetKind::Pattern,
                )?;
            }
        }
        for (tpl, kind) in &fresh_sa.sql_write_templates {
            if crate::block::placeholders(tpl).is_empty()
                && !declared_conn_files
                    .contains(&crate::manifest::normalize_declared_path(tpl).to_lowercase())
            {
                super::block_run::verify_list_local_path(
                    dir,
                    &manifest.inputs,
                    block_name,
                    &item.key,
                    &step.name,
                    tpl,
                    false,
                    false,
                    *kind == AssetKind::Pattern,
                )?;
            }
        }
        if let Some(surviving) = updated_surviving {
            *sql_table_producers = surviving;
        }
        runtime_step_assets.insert(step.name.clone(), fresh_sa.clone());
        Ok((fresh_sa, filled))
    }

    /// What `step`, filled for `item`, is checked against to see whether it may be passed
    /// over: its settings with the item's values, and the parameters and captured values it
    /// names.
    fn item_step_hashes(
        &self,
        step: &crate::manifest::Step,
        item: &crate::block::Item,
        step_assets_override: Option<&crate::asset::StepAssets>,
        progress: &Progress,
    ) -> ItemStepHashes {
        let filled_sql = self.filled_item_sql_for_step(step, item, step_assets_override);
        let config = if step.sql_file().is_some() {
            filled_sql.as_ref().map(|filled| {
                item_sql_config_hash(
                    self.manifest,
                    step,
                    item,
                    &filled.sql,
                    self.dir,
                    self.effective_source_dir,
                    step_assets_override.or_else(|| self.asset_graph.steps.get(&step.name)),
                    self.descriptors,
                    self.step_needs.get(&step.name),
                )
            })
        } else {
            item_step_config_hash(step, item, self.effective_source_dir, always_runs(step))
        };
        ItemStepHashes {
            config,
            param: with_captures(
                step_param_fingerprint(step, self.dir, &self.manifest.params, self.resolved_params),
                step,
                &self.manifest.leaves(),
                self.dir,
                &progress.captured_hashes,
            ),
            filled_sql,
        }
    }

    /// Whether `step`, filled for `item`, may be passed over as things stand now. It records
    /// nothing, so a fixed pause before the step can ask too.
    fn item_freshness(
        &self,
        step: &crate::manifest::Step,
        item: &crate::block::Item,
        hashes: &ItemStepHashes,
        step_assets_override: Option<&crate::asset::StepAssets>,
        owned: &ItemOwned<'_>,
        progress: &Progress,
    ) -> ItemFreshness {
        let state_key = item_state_key(&step.name, &item.key, self.scrubber);
        let preexisting_unowned_dirs = owned.preexisting_dirs;
        let same_list_table_producers = owned.table_producers;
        let is_prior_owned = |norm: &str, is_dir: bool| owned.has(self.dir, norm, is_dir);
        let is_prior_owned_file = |norm: &str| is_prior_owned(norm, false);

        // Decide whether this item's step is up to date, unless `--force` was given or the
        // block or an upstream `asked_at` refresh marked the step forced stale. With no
        // preconditions, `evaluate_all` passes and the hashes below decide alone.
        if !self.force && !progress.forced_stale.contains(&step.name) {
            let eval_env_owned = step_uses_env_secrets(step).then(|| {
                env_with_step_secrets(&progress.env_map, &step.secrets, self.secret_resolver)
            });
            let eval_env = eval_env_owned.as_ref().unwrap_or(&progress.env_map);
            match precondition::evaluate_all(
                &step.preconditions,
                self.dir,
                &state_key,
                eval_env,
                self.all_declared_secret_vars,
                Some(&*self.scrubber),
            ) {
                Ok(true) if !item_step_may_skip(step, self.dir, &self.manifest.inputs) => {}
                Ok(true) => {
                    let current_files = collect_item_produced_files_with_sql(
                        step,
                        self.dir,
                        hashes.filled_sql.as_ref(),
                    );
                    let (mut current_reads, has_uncacheable_read) =
                        match collect_item_read_fingerprint_with_sql(
                            self.manifest,
                            step,
                            &item.key,
                            self.dir,
                            self.asset_graph,
                            step_assets_override,
                            self.state,
                            self.scrubber,
                            same_list_table_producers,
                            hashes.filled_sql.as_ref(),
                        ) {
                            Ok(res) => res,
                            Err(err) => {
                                return ItemFreshness::Unread(err);
                            }
                        };
                    current_reads.extend_from_slice(owned.earlier_steps);
                    let current_artifact_hash = hash_item_state(&current_reads, &current_files);
                    let prior = match self.state.get_step_state(&state_key) {
                        Ok(prior) => prior,
                        Err(err) => {
                            return ItemFreshness::Unread(err);
                        }
                    };
                    let can_skip = if has_uncacheable_read
                        || !missing_item_declared_produces(step, self.dir, self.db_path).is_empty()
                    {
                        false
                    } else {
                        match prior {
                            Some(ref prev) => {
                                prev.status == StepStatus::Success
                                    && hashes
                                        .config
                                        .as_deref()
                                        .is_some_and(|ch| !ch.is_empty() && prev.sql_hash == ch)
                                    && prev.param_hash == hashes.param
                                    && prev.artifact_hash == current_artifact_hash
                                    && self
                                        .pack_plan
                                        .staleness_reason(&step.name, &prev.pack_hash)
                                        .is_none()
                            }
                            // A command's own preconditions may vouch for work done before
                            // arc kept a record of it; its hashes alone can't.
                            None => step.command.is_some() && !step.preconditions.is_empty(),
                        }
                    };
                    if can_skip {
                        let mut files: Vec<ProducedFile> = Vec::with_capacity(current_files.len());
                        for mut f in current_files {
                            if f.is_dir && preexisting_unowned_dirs.contains_key(&f.path) {
                                f.owned = false;
                                f.rewritten = false;
                                let dir_rel = f.path.clone();
                                files.push(f);
                                files.extend(prior_owned_files_in_dir(
                                    self.dir,
                                    &dir_rel,
                                    &is_prior_owned_file,
                                ));
                            } else {
                                f.owned = is_prior_owned(&f.path, f.is_dir);
                                f.rewritten = false;
                                files.push(f);
                            }
                        }
                        return ItemFreshness::Fresh(files);
                    }
                }
                Ok(false) => {}
                Err(err) => {
                    return ItemFreshness::PreconditionFailed(err);
                }
            }
        }
        ItemFreshness::Due
    }

    /// Run one filled step for a single item of a `for_each` block. Evaluates any filled
    /// preconditions, uses the step's own retry policy and timeout, stops immediately
    /// without retrying on a `not_found:` answer, records per-item state under a key that
    /// never exposes a declared secret, captures `output:` into `progress.env_map` (which
    /// the caller resets after the item), and returns the item-step record alongside any
    /// child run and pack usage without emitting top-level stream lines or stdout verbs.
    pub(super) fn run_item_step(
        &mut self,
        step: &crate::manifest::Step,
        item: &crate::block::Item,
        not_found: &[crate::block::NotFound],
        owned: &ItemOwned<'_>,
        sql_mode: ItemSqlMode<'_>,
        progress: &mut Progress,
    ) -> ItemStepRun {
        let ItemSqlMode {
            force_run_sql,
            preflight_freshness,
            has_later_table_mutator,
            session_catalog,
            runtime_step_assets,
            sql_table_producers,
            forbidden_tables,
            producer_budgets,
        } = sql_mode;
        let preexisting_unowned_dirs = owned.preexisting_dirs;
        let same_list_table_producers = owned.table_producers;
        let item_key = item.key.as_str();
        let state_key = item_state_key(&step.name, item_key, self.scrubber);

        if let Some(pt) = self.pipeline_timeout {
            let elapsed = self.pipeline_start.elapsed();
            if elapsed >= pt {
                let err = Error::PipelineTimeout {
                    step: step.name.clone(),
                    elapsed_sec: elapsed.as_secs_f64(),
                };
                let check = step.is_check().then(|| {
                    let mut c = check::not_run(step, &err);
                    self.scrubber.scrub_check_section(&mut c);
                    c
                });
                return ItemStepRun {
                    entry: contract::ItemStep {
                        step: step.name.clone(),
                        state: "failed".to_string(),
                        attempts: 0,
                        start_sec: None,
                        duration_sec: None,
                        check: check.clone(),
                        child_run: None,
                    },
                    files: Vec::new(),
                    asked: false,
                    not_found: false,
                    state_touched: false,
                    packs: Vec::new(),
                    check,
                    child_run: None,
                    error: Some(err),
                };
            }
        }

        let initial_sa_override = runtime_step_assets.get(&step.name).cloned();
        let hashes = self.item_step_hashes(step, item, initial_sa_override.as_ref(), progress);
        let sql_hash = hashes.config.as_deref().unwrap_or_default();
        let param_hash = hashes.param.as_str();

        let is_prior_owned = |norm: &str, is_dir: bool| owned.has(self.dir, norm, is_dir);
        let is_prior_owned_file = |norm: &str| is_prior_owned(norm, false);

        // A check whose query did not run counts as failed, whatever its severity.
        let check_not_run = |err: &Error,
                             scrubber: &crate::secrets::SecretScrubber|
         -> Option<contract::CheckSection> {
            step.is_check().then(|| {
                let mut c = check::not_run(step, err);
                scrubber.scrub_check_section(&mut c);
                c
            })
        };

        // A failure to decide ends the item, as a failure to run does.
        let undecided =
            |err: Error, state_touched: bool, scrubber: &crate::secrets::SecretScrubber| {
                let check = check_not_run(&err, scrubber);
                ItemStepRun {
                    entry: contract::ItemStep {
                        step: step.name.clone(),
                        state: "failed".to_string(),
                        attempts: 0,
                        start_sec: None,
                        duration_sec: None,
                        check: check.clone(),
                        child_run: None,
                    },
                    files: Vec::new(),
                    asked: false,
                    not_found: false,
                    state_touched,
                    packs: Vec::new(),
                    check,
                    child_run: None,
                    error: Some(err),
                }
            };
        let force_this_sql = force_run_sql && step.sql_file().is_some();
        let freshness = preflight_freshness.unwrap_or_else(|| {
            self.item_freshness(
                step,
                item,
                &hashes,
                initial_sa_override.as_ref(),
                owned,
                progress,
            )
        });
        match freshness {
            ItemFreshness::Due => {}
            ItemFreshness::Fresh(_) if force_this_sql => {}
            ItemFreshness::Fresh(files) => {
                return ItemStepRun {
                    entry: contract::ItemStep {
                        step: step.name.clone(),
                        state: "skipped".to_string(),
                        attempts: 0,
                        start_sec: None,
                        duration_sec: None,
                        check: None,
                        child_run: None,
                    },
                    files,
                    asked: asked_by_precondition(step),
                    not_found: false,
                    state_touched: false,
                    packs: Vec::new(),
                    check: None,
                    child_run: None,
                    error: None,
                };
            }
            ItemFreshness::Unread(err) => {
                return undecided(self.scrubber.scrub_error(err), false, self.scrubber);
            }
            ItemFreshness::PreconditionFailed(err) => {
                let err = self.scrubber.scrub_error(err);
                record_failed_step_state(self.state, &state_key, sql_hash, self.scrubber);
                return undecided(err, true, self.scrubber);
            }
        }

        // Snapshot pre-existing declared outputs before execution so both successful and
        // failed/timed-out attempts distinguish newly written or previously owned outputs
        // from untouched hand-placed files and unrelated files inside pre-existing folders.
        let before_snapshot =
            snapshot_item_declared_outputs_with_sql(step, self.dir, hashes.filled_sql.as_ref());
        let classify_outputs =
            |all_after: Vec<ProducedFile>, include_unchanged_prior: bool| -> Vec<ProducedFile> {
                let mut out: Vec<ProducedFile> = Vec::with_capacity(all_after.len());
                for mut f in all_after {
                    if f.is_dir {
                        if let Some(pre_files) = preexisting_unowned_dirs.get(&f.path) {
                            // Directory already existed on disk before this item started
                            // and was not owned by this item: never adopt the directory
                            // itself for recursive deletion. Track newly created files,
                            // files modified by this step, and previously owned child
                            // files inside it (preserving untouched pre-existing user files).
                            f.owned = false;
                            f.rewritten = false;
                            let dir_rel = f.path.clone();
                            if include_unchanged_prior {
                                out.push(f);
                            }
                            out.extend(owned_files_in_preexisting_dir(
                                self.dir,
                                &dir_rel,
                                pre_files,
                                include_unchanged_prior,
                                &is_prior_owned_file,
                            ));
                        } else {
                            let full = self.dir.join(&f.path);
                            let after_cleanup = crate::state::hash_dir_for_cleanup(&full);
                            match before_snapshot.dirs.get(&f.path) {
                                None => {
                                    // Newly created directory by this step.
                                    f.owned = true;
                                    f.rewritten = true;
                                    out.push(f);
                                }
                                Some(prev_dir) => {
                                    // Either already owned by this item from an earlier
                                    // run or created by an earlier inner step of this item.
                                    let changed = prev_dir.cleanup_hash != after_cleanup;
                                    let newly_made_this_item = !is_prior_owned(&f.path, true);
                                    f.owned =
                                        include_unchanged_prior || changed || newly_made_this_item;
                                    f.rewritten = changed || newly_made_this_item;
                                    if f.owned {
                                        out.push(f);
                                    }
                                }
                            }
                        }
                    } else {
                        match before_snapshot.files.get(&f.path) {
                            None => {
                                // Newly created file or sidecar.
                                f.owned = true;
                                f.rewritten = true;
                                out.push(f);
                            }
                            Some(prev_file) => {
                                let after_meta = file_identity(&self.dir.join(&f.path));
                                let modified = prev_file.hash != f.hash
                                    || after_meta.as_ref() != Some(&prev_file.identity);
                                if modified {
                                    f.owned = true;
                                    f.rewritten = true;
                                    out.push(f);
                                } else if include_unchanged_prior {
                                    f.owned = is_prior_owned(&f.path, false);
                                    f.rewritten = false;
                                    out.push(f);
                                }
                            }
                        }
                    }
                }
                out
            };
        let dirty_outputs = || -> Vec<ProducedFile> {
            classify_outputs(
                collect_item_produced_files_with_sql(step, self.dir, hashes.filled_sql.as_ref()),
                false,
            )
        };

        let capture_stdout = step.output.is_some();
        let effective_retry = if step.is_check() {
            None
        } else {
            step.retry.as_ref().or_else(|| {
                self.manifest
                    .defaults
                    .as_ref()
                    .and_then(|d| d.retry.as_ref())
            })
        };
        let max_attempts = effective_retry.map_or(1, |r| r.max_attempts);

        let step_start = Instant::now();
        let start_sec = step_start.duration_since(self.pipeline_start).as_secs_f64();
        let mut last_error: Option<Error> = None;
        let mut attempts_made = 0;
        // Relations already in `_arcform_item` before attempt 1, snapshotted lazily once
        // so a retried `CREATE VIEW IF NOT EXISTS` still materialises a view left behind
        // by its own failed first attempt while never clobbering an earlier step's object.
        let mut pre_step_relations: Option<std::collections::HashSet<String>> = None;

        for attempt in 1..=max_attempts {
            attempts_made = attempt;
            if attempt > 1 {
                if let Some(policy) = effective_retry {
                    let retry_after = match &last_error {
                        Some(Error::SourceAnswered { answer, .. }) => answer.retry_after(),
                        _ => None,
                    };
                    let delay = wait_before(policy, attempt, retry_after);
                    if let Some(limit) = self.pipeline_timeout {
                        let elapsed = self.pipeline_start.elapsed();
                        if outlasts(elapsed, delay, limit) {
                            attempts_made = attempt - 1;
                            // Only turn the failure into PipelineTimeout when the deadline
                            // has actually elapsed; if time remains and only the retry
                            // backoff would outlast it, keep the real step error so the
                            // item records its failure and remaining items can continue.
                            if elapsed >= limit {
                                last_error = Some(Error::PipelineTimeout {
                                    step: step.name.clone(),
                                    elapsed_sec: elapsed.as_secs_f64(),
                                });
                            }
                            break;
                        }
                    }
                    std::thread::sleep(delay);
                }
                progress.total_retries += 1;
            }

            let attempt_start = Instant::now();
            let (step_timeout, clamped_by_pipeline) = {
                let step_t = step.timeout_sec.map(Duration::from_secs_f64);
                if let Some(pt) = self.pipeline_timeout {
                    let remaining = pt.saturating_sub(self.pipeline_start.elapsed());
                    match step_t {
                        Some(st) if remaining <= st => (Some(remaining), true),
                        Some(st) => (Some(st), false),
                        None => (Some(remaining), true),
                    }
                } else {
                    (step_t, false)
                }
            };

            let context = StepContext {
                manifest: self.manifest,
                engine: self.engine,
                resolver: self.secret_resolver,
                strip_env: self.all_declared_secret_vars,
                scrubber: self.scrubber,
            };
            let mut check_section: Option<contract::CheckSection> = None;
            let mut executed_filled_sql: Option<crate::block::FilledSql> = None;
            let mut executed_step_assets: Option<crate::asset::StepAssets> = None;
            let mut next_session_catalog: Option<crate::connection::SessionCatalog> = None;
            let result: Result<(StepOutput, bool)> = if step.is_check()
                && let Some(source) = ProtocolSql::step(step, self.dir)
            {
                check_again(self.extensions, self.engine, &source)
                    .and_then(|()| {
                        let raw_sql =
                            std::fs::read_to_string(&source.path).map_err(|e| Error::FileRead {
                                path: source.path.clone(),
                                source: e,
                            })?;
                        let conn_type =
                            crate::connection::resolved_step_connection(self.manifest, step)
                                .map(|(_, kind)| kind);
                        let (sa, filled) = Self::validate_runtime_list_sql(
                            self.manifest,
                            self.dir,
                            self.effective_source_dir,
                            self.engine,
                            self.asset_graph,
                            step,
                            item,
                            &raw_sql,
                            conn_type,
                            runtime_step_assets,
                            sql_table_producers,
                            forbidden_tables,
                        )?;
                        let query = check::check_query_from_text(
                            self.manifest,
                            step,
                            &filled.sql,
                            self.local_catalog,
                        )?;
                        executed_step_assets = Some(sa);
                        executed_filled_sql = Some(filled);
                        let step_session = StepSqlSession::for_step(
                            step,
                            &source.path,
                            &context,
                            self.session,
                            self.extensions,
                        )?
                        .with_item_prelude();
                        let mut step_notes = Vec::new();
                        run_step_query_with(
                            &SqlRun {
                                engine: self.engine,
                                db_path: self.db_path,
                                source: &source,
                                env: &progress.env_map,
                                timeout: step_timeout,
                                extra: step_session.extra(),
                            },
                            &StepQuery {
                                step,
                                dir: self.dir,
                                manifest: self.manifest,
                                local_catalog: self.local_catalog,
                                measures: &progress.run_measures,
                                history: &progress.run_history,
                                secret_resolver: self.secret_resolver,
                                scrubber: self.scrubber,
                                needs: step_session.needs.as_ref(),
                                offline: self.assets.offline
                                    || crate::local_assets::run_plan::offline_from_env(),
                            },
                            query,
                            &mut step_notes,
                            self.extensions,
                            |q, ctx| check::run_check(step, q, ctx),
                        )
                    })
                    .and_then(|mut section| {
                        self.scrubber.scrub_check_section(&mut section);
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
                                    "check '{}' found {} rows for {}: {}",
                                    step.name, section.rows_returned, item.key, section.risk
                                ),
                                self.scrubber,
                            );
                        }
                        check_section = Some(section);
                        Ok((
                            StepOutput {
                                stderr: String::new(),
                                stdout: None,
                                report: None,
                                child_run: None,
                            },
                            false,
                        ))
                    })
            } else if let Some(source) = ProtocolSql::step(step, self.dir) {
                check_and_prepare(self.extensions, self.engine, &source).and_then(|prepared| {
                    let raw_sql =
                        std::fs::read_to_string(prepared.path()).map_err(|e| Error::FileRead {
                            path: source.path.clone(),
                            source: e,
                        })?;
                    let conn_type =
                        crate::connection::resolved_step_connection(self.manifest, step)
                            .map(|(_, kind)| kind);
                    let (sa, filled) = Self::validate_runtime_list_sql(
                        self.manifest,
                        self.dir,
                        self.effective_source_dir,
                        self.engine,
                        self.asset_graph,
                        step,
                        item,
                        &raw_sql,
                        conn_type,
                        runtime_step_assets,
                        sql_table_producers,
                        forbidden_tables,
                    )?;
                    let step_session = StepSqlSession::for_step(
                        step,
                        &source.path,
                        &context,
                        self.session,
                        self.extensions,
                    )?
                    .with_item_prelude();
                    let executed_needs = step_session.needs.clone();
                    let sql_run = SqlRun {
                        engine: self.engine,
                        db_path: self.db_path,
                        source: &source,
                        env: &progress.env_map,
                        timeout: step_timeout,
                        extra: step_session.extra(),
                    };
                    let write_paths = filled.local_write_paths.clone();
                    let filled_sql_text = filled.sql.clone();
                    executed_step_assets = Some(sa);
                    executed_filled_sql = Some(filled);
                    if let Some((alias, kind)) =
                        crate::connection::resolved_step_connection(self.manifest, step)
                    {
                        let query = crate::connection::extract_passthrough_query(
                            &filled_sql_text,
                            &step.name,
                            kind,
                        )?;
                        let wrapped = crate::connection::render_passthrough_sql_in_schema(
                            alias,
                            kind,
                            &query,
                            Some(self.local_catalog),
                            "_arcform_item",
                        )?;
                        let prepared = PreparedSql::copy(&source.path, wrapped.as_bytes())?;
                        return execute_prepared_sql(&sql_run, &prepared, self.extensions)
                            .map(|out| (out, false));
                    }
                    let prepared = if filled_sql_text != raw_sql {
                        PreparedSql::copy(&source.path, filled_sql_text.as_bytes())?
                    } else {
                        prepared
                    };
                    let mut step_notes = Vec::new();
                    let probe_start = Instant::now();
                    let prepared = rewrite_bigquery_views_for_step(
                        &BqViewRewriteContext {
                            manifest: self.manifest,
                            dir: self.dir,
                            secret_resolver: self.secret_resolver,
                            scrubber: self.scrubber,
                            step_name: &step.name,
                            timeout: step_timeout,
                            offline: self.assets.offline
                                || crate::local_assets::run_plan::offline_from_env(),
                        },
                        executed_needs.as_ref(),
                        &source.path,
                        prepared,
                        &mut step_notes,
                    )?;
                    let remaining_timeout =
                        remaining_after_probe(step_timeout, probe_start.elapsed(), &step.name)?;
                    let sql_run = SqlRun {
                        timeout: remaining_timeout,
                        ..sql_run
                    };
                    // Materialise persistent views created by this list SQL step in the
                    // same DuckDB process when no later SQL step can mutate local tables,
                    // when the step loads step-level extensions, or for any individual
                    // view whose own definition (or any persistent macro it calls) relies
                    // on session-local state. When no later step can mutate local tables,
                    // skip per-view SQL re-parsing and materialise every created view.
                    let catalog = crate::connection::connection_catalog(self.manifest);
                    let classify_session = has_later_table_mutator;
                    let analysis = self.session.item_created_views(
                        &filled_sql_text,
                        &catalog,
                        session_catalog,
                        !step.extensions.is_empty(),
                        classify_session,
                    );
                    if classify_session {
                        next_session_catalog = Some(analysis.session);
                    }
                    let candidate_views: Vec<_> = analysis
                        .views
                        .into_iter()
                        .filter(|v| !classify_session || v.needs_session_materialization)
                        .collect();
                    let prepared = if candidate_views.is_empty() {
                        prepared
                    } else {
                        if candidate_views.iter().any(|v| v.if_not_exists)
                            && pre_step_relations.is_none()
                        {
                            pre_step_relations = Some(crate::block_tables::item_relation_names(
                                self.db_path,
                                &step.name,
                            )?);
                        }
                        let views_to_materialize: Vec<&str> = candidate_views
                            .iter()
                            .filter(|v| {
                                !v.if_not_exists
                                    || !pre_step_relations
                                        .as_ref()
                                        .is_some_and(|rels| rels.contains(&v.name.to_lowercase()))
                            })
                            .map(|v| v.name.as_str())
                            .collect();
                        if views_to_materialize.is_empty() {
                            prepared
                        } else {
                            let mut combined =
                                std::fs::read_to_string(prepared.path()).map_err(|e| {
                                    Error::FileRead {
                                        path: source.path.clone(),
                                        source: e,
                                    }
                                })?;
                            append_item_view_materialization(
                                &mut combined,
                                &step.name,
                                &views_to_materialize,
                            );
                            PreparedSql::copy(&source.path, combined.as_bytes())?
                        }
                    };
                    for (rel, _) in &write_paths {
                        let full = self.dir.join(rel);
                        // Create only the parent directory, never the leaf directory for
                        // `AssetKind::Directory` (DuckDB creates or populates it itself).
                        if let Some(parent) = full.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                    }
                    execute_prepared_sql(&sql_run, &prepared, self.extensions)
                        .map(|out| (out, false))
                })
            } else if step.op.is_some() {
                self.execute_op_once_tracking_contact(
                    step,
                    step_timeout,
                    attempt_start,
                    Some(&state_key),
                    progress,
                )
            } else if step.command.is_some() {
                self.execute_command_once(step, capture_stdout, step_timeout, progress)
                    .map(|out| (out, false))
            } else {
                unreachable!("validation ensures sql, check, command, or op is present")
            };

            {
                let forwarded = self
                    .forwarded_secrets
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if forwarded.len() > *self.synced_forwarded_len {
                    *self.scrubber = self
                        .scrubber
                        .merged_with(&forwarded[*self.synced_forwarded_len..]);
                    *self.synced_forwarded_len = forwarded.len();
                    self.stream.set_scrubber(self.scrubber.clone());
                }
            }

            match result {
                Ok((mut output, contacted)) => {
                    if let Some(ref filled) = executed_filled_sql {
                        self.session.record_sql(&filled.sql);
                    }
                    if let Some(next_session) = next_session_catalog {
                        *session_catalog = next_session;
                    }
                    let effective_filled =
                        executed_filled_sql.as_ref().or(hashes.filled_sql.as_ref());
                    if let Some(ref mut cr) = output.child_run {
                        for check in &mut cr.flagged_checks {
                            self.scrubber.scrub_check_section(check);
                        }
                    }
                    write_held_stderr(&self.scrubber.scrub(&output.stderr));
                    let raw_files =
                        collect_item_produced_files_with_sql(step, self.dir, effective_filled);
                    let files = classify_outputs(raw_files.clone(), true);
                    let effective_sa = executed_step_assets
                        .as_ref()
                        .or(initial_sa_override.as_ref());
                    let (mut reads, _) = match collect_item_read_fingerprint_with_sql(
                        self.manifest,
                        step,
                        item_key,
                        self.dir,
                        self.asset_graph,
                        effective_sa,
                        self.state,
                        self.scrubber,
                        same_list_table_producers,
                        effective_filled,
                    ) {
                        Ok(res) => res,
                        Err(err) => {
                            let err = self.scrubber.scrub_error(err);
                            let elapsed = step_start.elapsed().as_secs_f64();
                            let check =
                                check_section.or_else(|| check_not_run(&err, self.scrubber));
                            return ItemStepRun {
                                entry: contract::ItemStep {
                                    step: step.name.clone(),
                                    state: "failed".to_string(),
                                    attempts: attempt,
                                    start_sec: Some(start_sec),
                                    duration_sec: Some(elapsed),
                                    check: check.clone(),
                                    child_run: None,
                                },
                                files,
                                asked: contacted,
                                not_found: false,
                                state_touched: false,
                                packs: Vec::new(),
                                check,
                                child_run: output.child_run,
                                error: Some(err),
                            };
                        }
                    };
                    reads.extend_from_slice(owned.earlier_steps);
                    let artifact_hash = hash_item_state(&reads, &raw_files);
                    let (pack_usages, pack_hash) = self.pack_plan.usage_for_step(&step.name);
                    if step.output.is_some() {
                        let value = output.stdout.as_deref().unwrap_or_default();
                        progress
                            .captured_hashes
                            .insert(step.name.clone(), captured_hash(value, self.scrubber));
                    }
                    let effective_sql_hash_owned = executed_filled_sql.as_ref().map(|filled| {
                        item_sql_config_hash(
                            self.manifest,
                            step,
                            item,
                            &filled.sql,
                            self.dir,
                            self.effective_source_dir,
                            effective_sa.or_else(|| self.asset_graph.steps.get(&step.name)),
                            self.descriptors,
                            self.step_needs.get(&step.name),
                        )
                    });
                    let check_warned = check_section.as_ref().is_some_and(|c| !c.success);
                    let recorded_sql_hash = if check_warned
                        || output
                            .child_run
                            .as_ref()
                            .is_some_and(|c| c.checks.warned > 0 || c.checks.failed > 0)
                    {
                        ""
                    } else {
                        effective_sql_hash_owned.as_deref().unwrap_or(sql_hash)
                    };
                    if let Err(err) = self.state.record_step(
                        &state_key,
                        RanWith {
                            sql_hash: recorded_sql_hash,
                            artifact_hash: &artifact_hash,
                            pack_hash: &pack_hash,
                            param_hash,
                            ..RanWith::default()
                        },
                        StepStatus::Success,
                    ) {
                        let err = self.scrubber.scrub_error(err);
                        let elapsed = step_start.elapsed().as_secs_f64();
                        let check = check_section.or_else(|| check_not_run(&err, self.scrubber));
                        return ItemStepRun {
                            entry: contract::ItemStep {
                                step: step.name.clone(),
                                state: "failed".to_string(),
                                attempts: attempt,
                                start_sec: Some(start_sec),
                                duration_sec: Some(elapsed),
                                check: check.clone(),
                                child_run: None,
                            },
                            files,
                            asked: contacted,
                            not_found: false,
                            state_touched: true,
                            packs: pack_usages,
                            check,
                            child_run: output.child_run,
                            error: Some(err),
                        };
                    }
                    let record_env_owned = step_uses_env_secrets(step).then(|| {
                        env_with_step_secrets(
                            &progress.env_map,
                            &step.secrets,
                            self.secret_resolver,
                        )
                    });
                    let record_env = record_env_owned.as_ref().unwrap_or(&progress.env_map);
                    precondition::record_all(
                        &step.preconditions,
                        self.dir,
                        &state_key,
                        record_env,
                        self.all_declared_secret_vars,
                        Some(&*self.scrubber),
                    );
                    if let Some(ref output_name) = step.output {
                        let captured = output.stdout.unwrap_or_default();
                        let env_key = format!("ARC_PARAM_{}", output_name.to_uppercase());
                        progress.env_map.insert(env_key, captured);
                    }
                    let entry_check = check_section.as_ref().filter(|c| !c.success).cloned();
                    if step.sql.is_some()
                        && let Some(t) = step.timeout_sec
                        && let Ok(limit) = Duration::try_from_secs_f64(t)
                    {
                        producer_budgets.insert(
                            step.name.clone(),
                            limit.saturating_sub(attempt_start.elapsed()),
                        );
                    }
                    let elapsed = step_start.elapsed().as_secs_f64();
                    return ItemStepRun {
                        entry: contract::ItemStep {
                            step: step.name.clone(),
                            state: "success".to_string(),
                            attempts: attempt,
                            start_sec: Some(start_sec),
                            duration_sec: Some(elapsed),
                            check: entry_check,
                            child_run: None,
                        },
                        files,
                        asked: contacted,
                        not_found: false,
                        state_touched: true,
                        packs: pack_usages,
                        check: check_section,
                        child_run: output.child_run,
                        error: None,
                    };
                }
                Err(Error::CheckFailed { step: s, check }) => {
                    record_failed_step_state(self.state, &state_key, sql_hash, self.scrubber);
                    let elapsed = step_start.elapsed().as_secs_f64();
                    let section = (*check).clone();
                    return ItemStepRun {
                        entry: contract::ItemStep {
                            step: step.name.clone(),
                            state: "failed".to_string(),
                            attempts: attempt,
                            start_sec: Some(start_sec),
                            duration_sec: Some(elapsed),
                            check: Some(section.clone()),
                            child_run: None,
                        },
                        files: dirty_outputs(),
                        asked: false,
                        not_found: false,
                        state_touched: true,
                        packs: Vec::new(),
                        check: Some(section),
                        child_run: None,
                        error: Some(Error::CheckFailed { step: s, check }),
                    };
                }
                Err(Error::StepFailed { code, stderr, .. }) => {
                    let stderr = self.scrubber.scrub(&stderr);
                    let retry = effective_retry.is_some_and(|p| p.retries(Some(code), &stderr));
                    last_error = Some(Error::StepFailed {
                        step: step.name.clone(),
                        code,
                        stderr,
                    });
                    if !retry {
                        break;
                    }
                }
                Err(Error::SourceAnswered {
                    answer, message, ..
                }) => {
                    let scrubbed = self.scrubber.scrub(&message);
                    let err = Error::SourceAnswered {
                        step: step.name.clone(),
                        answer,
                        message: scrubbed,
                    };
                    if crate::block::is_not_found(not_found, &answer) {
                        let elapsed = step_start.elapsed().as_secs_f64();
                        return ItemStepRun {
                            entry: contract::ItemStep {
                                step: step.name.clone(),
                                state: "not_found".to_string(),
                                attempts: attempt,
                                start_sec: Some(start_sec),
                                duration_sec: Some(elapsed),
                                check: None,
                                child_run: None,
                            },
                            files: dirty_outputs(),
                            asked: true,
                            not_found: true,
                            state_touched: false,
                            packs: Vec::new(),
                            check: None,
                            child_run: None,
                            error: Some(err),
                        };
                    }
                    last_error = Some(err);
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
                    let message = self.scrubber.scrub(&message);
                    if let Some(ref mut cr) = child_run {
                        for check in &mut cr.flagged_checks {
                            self.scrubber.scrub_check_section(check);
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
                    if clamped_by_pipeline
                        && self
                            .pipeline_timeout
                            .is_some_and(|pt| self.pipeline_start.elapsed() >= pt)
                    {
                        record_failed_step_state(self.state, &state_key, sql_hash, self.scrubber);
                        let elapsed = step_start.elapsed().as_secs_f64();
                        let err = Error::PipelineTimeout {
                            step: step.name.clone(),
                            elapsed_sec: self.pipeline_start.elapsed().as_secs_f64(),
                        };
                        let check = check_not_run(&err, self.scrubber);
                        return ItemStepRun {
                            entry: contract::ItemStep {
                                step: step.name.clone(),
                                state: "failed".to_string(),
                                attempts: attempt,
                                start_sec: Some(start_sec),
                                duration_sec: Some(elapsed),
                                check: check.clone(),
                                child_run: None,
                            },
                            files: dirty_outputs(),
                            asked: false,
                            not_found: false,
                            state_touched: true,
                            packs: Vec::new(),
                            check,
                            child_run: None,
                            error: Some(err),
                        };
                    }
                    let retry = effective_retry.is_some_and(|p| p.retries(None, ""));
                    last_error = Some(Error::StepTimeout {
                        step: step.name.clone(),
                    });
                    if !retry {
                        break;
                    }
                }
                Err(e) => {
                    let e = self.scrubber.scrub_error(e);
                    record_failed_step_state(self.state, &state_key, sql_hash, self.scrubber);
                    let elapsed = step_start.elapsed().as_secs_f64();
                    let check = check_not_run(&e, self.scrubber);
                    return ItemStepRun {
                        entry: contract::ItemStep {
                            step: step.name.clone(),
                            state: "failed".to_string(),
                            attempts: attempt,
                            start_sec: Some(start_sec),
                            duration_sec: Some(elapsed),
                            check: check.clone(),
                            child_run: None,
                        },
                        files: dirty_outputs(),
                        asked: false,
                        not_found: false,
                        state_touched: true,
                        packs: Vec::new(),
                        check,
                        child_run: None,
                        error: Some(e),
                    };
                }
            }
        }

        let err = last_error.expect("retry loop ended without Ok or error");
        let asked_on_err = matches!(err, Error::SourceAnswered { .. });
        let child_run = match &err {
            Error::ChildRunFailed { child_run, .. } => child_run.as_deref().cloned(),
            _ => None,
        };
        record_failed_step_state(self.state, &state_key, sql_hash, self.scrubber);
        let elapsed = step_start.elapsed().as_secs_f64();
        let check = check_not_run(&err, self.scrubber);
        ItemStepRun {
            entry: contract::ItemStep {
                step: step.name.clone(),
                state: "failed".to_string(),
                attempts: attempts_made,
                start_sec: Some(start_sec),
                duration_sec: Some(elapsed),
                check: check.clone(),
                child_run: None,
            },
            files: dirty_outputs(),
            asked: asked_on_err,
            not_found: false,
            state_touched: true,
            packs: Vec::new(),
            check,
            child_run,
            error: Some(err),
        }
    }
}

/// Whether a filled item step may be passed over at all when its preconditions pass and its
/// hashes hold.
///
/// Never one that always runs; one that declares `output:`, since later steps of the item
/// need its value; or one that writes a remote address, which isn't probed for each item.
/// A fetch asks its source on every run unless its bytes are pinned or a `modified_after` or
/// `fresh` says when to ask. A command with no preconditions has to say what it reads in
/// `depends_on:`, since arc can't see what else would make it due.
fn item_step_may_skip(
    step: &crate::manifest::Step,
    dir: &Path,
    inputs: &IndexMap<String, crate::manifest::InputSpec>,
) -> bool {
    if always_runs(step) || step.output.is_some() || step_has_remote_produces(step) {
        return false;
    }
    if step.sql_file().is_some() {
        return true;
    }
    if step.command.is_some() {
        return !step.preconditions.is_empty() || !step.depends_on.is_empty();
    }
    let with = step.with.as_ref().unwrap_or(&serde_yaml::Value::Null);
    let Some(op) = step.op.as_deref().and_then(|op| operator::resolve(op).ok()) else {
        return false;
    };
    let says_when_to_ask = step.preconditions.iter().any(|p| {
        matches!(
            p,
            Precondition::ModifiedAfter { .. } | Precondition::Fresh { .. }
        )
    });
    !op.stale_for_inputs(with, dir, inputs) && (!op.asks_source(with) || says_when_to_ask)
}

/// Whether passing the step's preconditions asked its source: a `fresh` does.
fn asked_by_precondition(step: &crate::manifest::Step) -> bool {
    step.preconditions
        .iter()
        .any(|p| matches!(p, Precondition::Fresh { .. }))
}

/// What a fetch of an item last answered when that was "not here", kept so that a
/// `modified_after` period counts for an item with no file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct NotFoundAnswer {
    pub(super) step: String,
    /// The status, or `None` for a store's "no such object".
    pub(super) status: Option<u16>,
    pub(super) message: String,
    /// The step's settings and what it read when it asked ([`StepRun::ask_fingerprint`]).
    pub(super) asked_with: String,
    pub(super) asked_unix: u64,
}

impl StepRun<'_> {
    /// A digest of everything that decides what a filled fetch asks for, so a remembered
    /// answer is used only for the same question. `None` when that can't be told.
    pub(super) fn ask_fingerprint(
        &self,
        step: &crate::manifest::Step,
        item: &crate::block::Item,
        same_list_table_producers: &HashMap<String, (String, String)>,
        earlier_steps: &[(String, String)],
        progress: &Progress,
    ) -> Option<String> {
        let hashes = self.item_step_hashes(step, item, None, progress);
        let config = hashes.config?;
        let params = hashes.param;
        let (mut reads, uncacheable) = collect_item_read_fingerprint_with_sql(
            self.manifest,
            step,
            &item.key,
            self.dir,
            self.asset_graph,
            None,
            self.state,
            self.scrubber,
            same_list_table_producers,
            hashes.filled_sql.as_ref(),
        )
        .ok()?;
        if uncacheable {
            return None;
        }
        reads.extend_from_slice(earlier_steps);
        let text = format!("{config}\n{params}\n{}", hash_item_state(&reads, &[]));
        Some(crate::state::content_hash(text.as_bytes()))
    }

    /// A digest of what `step` asks for, when it is a fetch with a period in a list that
    /// says what "not here" is. Only such a one can go without asking about an item that
    /// wasn't there.
    pub(super) fn asks_with(
        &self,
        step: &crate::manifest::Step,
        item: &crate::block::Item,
        owned: &ItemOwned<'_>,
        question: &ItemQuestion<'_>,
        progress: &Progress,
    ) -> Option<String> {
        let has_a_period = step
            .preconditions
            .iter()
            .any(|p| matches!(p, Precondition::ModifiedAfter { .. }));
        (!question.not_found.is_empty() && has_a_period)
            .then(|| {
                let earlier = question.earlier_steps;
                self.ask_fingerprint(step, item, owned.table_producers, earlier, progress)
            })
            .flatten()
    }

    /// A digest of what a finished step was given, or `None` for one that runs every time,
    /// since arc can't see all it depends on.
    fn given_to_step(
        &self,
        step: &crate::manifest::Step,
        item: &crate::block::Item,
        same_list_table_producers: &HashMap<String, (String, String)>,
        progress: &Progress,
    ) -> Option<String> {
        item_step_may_skip(step, self.dir, &self.manifest.inputs)
            .then(|| self.ask_fingerprint(step, item, same_list_table_producers, &[], progress))
            .flatten()
    }

    /// The outcome of `step` for an item its source said it doesn't have, without asking
    /// again, while the step's `modified_after` period still runs. `None` when the step has
    /// to run.
    pub(super) fn remembered_not_found(
        &self,
        step: &crate::manifest::Step,
        item: &crate::block::Item,
        question: &ItemQuestion<'_>,
        asked_with: Option<&str>,
        progress: &Progress,
    ) -> Option<ItemStepRun> {
        let held = question.held?;
        if self.force
            || progress.forced_stale.contains(&step.name)
            || held.step != step.name
            || asked_with != Some(held.asked_with.as_str())
        {
            return None;
        }
        let answer = match held.status {
            Some(code) => crate::error::Answer::Status {
                code,
                retry_after: None,
            },
            None => crate::error::Answer::Missing,
        };
        if !crate::block::is_not_found(question.not_found, &answer) {
            return None;
        }
        let outputs = operator::assets_for(step.op.as_deref()?, step.with.as_ref())
            .ok()?
            .produces;
        let state_key = item_state_key(&step.name, &item.key, self.scrubber);
        let stands = precondition::missing_answer_stands(
            &step.preconditions,
            &outputs,
            held.asked_unix,
            |others| {
                let env = step_uses_env_secrets(step).then(|| {
                    env_with_step_secrets(&progress.env_map, &step.secrets, self.secret_resolver)
                });
                precondition::evaluate_all(
                    others,
                    self.dir,
                    &state_key,
                    env.as_ref().unwrap_or(&progress.env_map),
                    self.all_declared_secret_vars,
                    Some(&*self.scrubber),
                )
            },
            self.dir,
        );
        // A precondition that can't be evaluated fails the step when it runs.
        if !stands.unwrap_or(false) {
            return None;
        }
        Some(ItemStepRun {
            entry: contract::ItemStep {
                step: step.name.clone(),
                state: "not_found".to_string(),
                attempts: 0,
                start_sec: None,
                duration_sec: None,
                check: None,
                child_run: None,
            },
            files: Vec::new(),
            asked: false,
            not_found: true,
            state_touched: false,
            packs: Vec::new(),
            check: None,
            child_run: None,
            error: Some(Error::SourceAnswered {
                step: step.name.clone(),
                answer,
                message: held.message.clone(),
            }),
        })
    }

    /// The marks a finished step leaves for the item's later steps ([`earlier_step_mark`]),
    /// `files` being what it made: one from what it left, and one for a later fetch's
    /// question. A missing item's state rows are cleared, so its steps before the fetch run
    /// again each time, and what they were given says whether the question changed.
    pub(super) fn item_marks(
        &self,
        step: &crate::manifest::Step,
        item: &crate::block::Item,
        files: &[(String, String)],
        owned: &ItemOwned<'_>,
        question: &ItemQuestion<'_>,
        progress: &Progress,
    ) -> Result<((String, String), (String, String))> {
        let state_key = item_state_key(&step.name, &item.key, self.scrubber);
        let all_hashed = !super::block_run::step_has_unhashed_declared_output(step, files);
        let mark = |given: &dyn Fn() -> Option<String>| {
            self.earlier_step_mark(step, &state_key, files, all_hashed, given, progress)
        };
        let given = || {
            (!question.not_found.is_empty())
                .then(|| self.given_to_step(step, item, owned.table_producers, progress))
                .flatten()
        };
        Ok((mark(&|| None)?, mark(&given)?))
    }

    /// What a finished step left for its item, as a later step of the item compares it: the
    /// hashes of its files and the value it captured. A step that left something neither of
    /// those shows, or declares nothing, is marked by `given`, or else by when it last ran.
    /// One that declares nothing and runs every time is no sign that anything changed, so its
    /// mark is always the same: a later step follows what it made by reading it. `given` reads
    /// the step's inputs, so it is called only for a step it marks.
    fn earlier_step_mark(
        &self,
        step: &crate::manifest::Step,
        state_key: &str,
        files: &[(String, String)],
        all_outputs_hashed: bool,
        given: &dyn Fn() -> Option<String>,
        progress: &Progress,
    ) -> Result<(String, String)> {
        let captured = progress.captured_hashes.get(&step.name);
        let mut text = String::new();
        for (path, hash) in files {
            text.push_str(&format!("{path}={hash}\n"));
        }
        if let Some(value) = captured {
            text.push_str(&format!("captured={value}\n"));
        }
        if !all_outputs_hashed
            || (text.is_empty() && item_step_may_skip(step, self.dir, &self.manifest.inputs))
        {
            if let Some(given) = given() {
                text.push_str(&format!("given={given}\n"));
            } else {
                let last_run = self.state.get_step_state(state_key)?.map(|s| s.last_run_at);
                text.push_str(&format!("ran={}\n", last_run.unwrap_or_default()));
            }
        }
        Ok((
            format!(":earlier:{}", step.name),
            crate::state::content_hash(text.as_bytes()),
        ))
    }
}

/// The state row's hash for a wait. Nothing is decided from it: a wait asks on each run.
const WAIT_HASH: &str = "wait";

/// Whether `step` is a fixed pause (`wait: { for: { sec: ... } }`).
fn is_pause(step: &crate::manifest::Step) -> bool {
    step.wait.as_ref().is_some_and(|w| w.r#for.sec.is_some())
}

/// The run log's entry for a wait that ran.
fn wait_outcome(
    state: &str,
    attempts: u32,
    error: Option<String>,
    start_sec: f64,
    elapsed: Duration,
    notes: Vec<String>,
) -> contract::StepOutcome {
    contract::StepOutcome {
        state: state.to_string(),
        attempts,
        skip_reason: None,
        error,
        start_sec: Some(start_sec),
        duration_sec: Some(elapsed.as_secs_f64()),
        report: None,
        check: None,
        measure: None,
        packs: Vec::new(),
        child_run: None,
        block_info: None,
        notes,
    }
}

/// What an item of a list held before the step in hand.
pub(super) struct ItemOwned<'a> {
    /// The files and folders arc wrote for the item, each with whether it is a folder.
    pub(super) prior_paths: &'a std::collections::HashSet<(String, bool)>,
    /// The folders the item's steps write into that somebody else made.
    pub(super) preexisting_dirs: &'a HashMap<String, HashMap<String, PreFileState>>,
    /// The item and step that make each table of the list.
    pub(super) table_producers: &'a HashMap<String, (String, String)>,
    /// What each step before it left for this item ([`StepRun::item_marks`]): the step runs
    /// again when any of them differs.
    pub(super) earlier_steps: &'a [(String, String)],
}

/// What decides whether a fetch of an item that wasn't there asks its source again.
pub(super) struct ItemQuestion<'a> {
    /// The answers the list counts as "not here".
    pub(super) not_found: &'a [crate::block::NotFound],
    /// The last such answer for this item.
    pub(super) held: Option<&'a NotFoundAnswer>,
    /// What the steps before it were given, or left.
    pub(super) earlier_steps: &'a [(String, String)],
}

impl ItemOwned<'_> {
    /// Whether arc wrote the path `norm` for this item.
    fn has(&self, dir: &Path, norm: &str, is_dir: bool) -> bool {
        self.prior_paths.contains(&(norm.to_string(), is_dir))
            || self.prior_paths.iter().any(|(path, folder)| {
                *folder == is_dir && super::block_run::same_recorded_path(dir, path, norm)
            })
    }
}

/// See [`StepRun::item_step_hashes`].
struct ItemStepHashes {
    config: Option<String>,
    param: String,
    filled_sql: Option<crate::block::FilledSql>,
}

/// Whether an item's step may be passed over.
pub(super) struct ItemSqlMode<'a> {
    pub(super) force_run_sql: bool,
    pub(super) preflight_freshness: Option<ItemFreshness>,
    pub(super) has_later_table_mutator: bool,
    pub(super) session_catalog: &'a mut crate::connection::SessionCatalog,
    pub(super) runtime_step_assets: &'a mut HashMap<String, crate::asset::StepAssets>,
    pub(super) sql_table_producers: &'a mut HashMap<String, String>,
    pub(super) forbidden_tables: &'a std::collections::HashSet<String>,
    pub(super) producer_budgets: &'a mut HashMap<String, Duration>,
}

pub(super) enum ItemFreshness {
    /// It may, and these are the files it made before.
    Fresh(Vec<ProducedFile>),
    Due,
    /// What it reads or its state row could not be read.
    Unread(Error),
    /// A precondition could not be evaluated.
    PreconditionFailed(Error),
}

/// One file or directory produced by a filled item step, with its content hash and kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProducedFile {
    pub(super) path: String,
    pub(super) hash: String,
    pub(super) is_dir: bool,
    /// `true` for operator-written `.arcmeta` sidecars or newly created child files inside
    /// a pre-existing unowned directory tracked independently for cleanup (not hashed into
    /// the step's own summary artifact hash).
    pub(super) is_sidecar: bool,
    /// `true` when arc owns this path (newly written, modified by this step, or already
    /// owned by this item from a prior run); `false` for untouched pre-existing files or
    /// pre-existing unowned directories.
    pub(super) owned: bool,
    /// `true` when this step created or modified the path on disk during this run.
    pub(super) rewritten: bool,
    /// `true` for child files discovered inside a pre-existing unowned directory output
    /// (as opposed to explicitly declared file outputs or `.arcmeta` sidecars).
    pub(super) from_dir: bool,
}

/// Result of running one filled step for a single item of a `for_each` block.
pub(super) struct ItemStepRun {
    pub(super) entry: contract::ItemStep,
    pub(super) files: Vec<ProducedFile>,
    pub(super) asked: bool,
    pub(super) not_found: bool,
    /// Whether this step wrote or modified its `_arcform_state` row during this attempt.
    pub(super) state_touched: bool,
    pub(super) packs: Vec<contract::PackUsage>,
    /// What a check step found for this item (even when it passed, so the block aggregates
    /// across all items that ran).
    pub(super) check: Option<contract::CheckSection>,
    pub(super) child_run: Option<contract::ChildRunInfo>,
    pub(super) error: Option<Error>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileIdentity {
    modified: Option<std::time::SystemTime>,
    len: u64,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

pub(super) struct PreFileState {
    pub(super) hash: String,
    identity: FileIdentity,
}

struct PreDirState {
    cleanup_hash: Option<String>,
}

struct PreStepSnapshot {
    files: HashMap<String, PreFileState>,
    dirs: HashMap<String, PreDirState>,
}

fn file_identity(path: &Path) -> Option<FileIdentity> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileIdentity {
            modified: meta.modified().ok(),
            len: meta.len(),
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        Some(FileIdentity {
            modified: meta.modified().ok(),
            len: meta.len(),
        })
    }
}

pub(super) fn snapshot_dir_files(dir: &Path) -> HashMap<String, PreFileState> {
    let mut files = HashMap::new();
    let mut stack = vec![dir.to_path_buf()];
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
                && let Ok(rel) = path.strip_prefix(dir)
                && let Some(identity) = file_identity(&path)
                && let Ok(bytes) = std::fs::read(&path)
            {
                let norm = rel
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/");
                files.insert(
                    norm,
                    PreFileState {
                        hash: crate::state::content_hash(&bytes),
                        identity,
                    },
                );
            }
        }
    }
    files
}

fn snapshot_item_declared_outputs_with_sql(
    step: &crate::manifest::Step,
    dir: &Path,
    filled_sql: Option<&crate::block::FilledSql>,
) -> PreStepSnapshot {
    let mut files = HashMap::new();
    let mut dirs = HashMap::new();
    for f in collect_item_produced_files_with_sql(step, dir, filled_sql) {
        let full = dir.join(&f.path);
        if f.is_dir {
            dirs.insert(
                f.path,
                PreDirState {
                    cleanup_hash: crate::state::hash_dir_for_cleanup(&full),
                },
            );
        } else if let Some(identity) = file_identity(&full) {
            files.insert(
                f.path,
                PreFileState {
                    hash: f.hash,
                    identity,
                },
            );
        }
    }
    PreStepSnapshot { files, dirs }
}

fn owned_files_in_preexisting_dir(
    root: &Path,
    dir_rel: &str,
    pre_files: &HashMap<String, PreFileState>,
    include_unchanged_prior: bool,
    is_prior_owned: &dyn Fn(&str) -> bool,
) -> Vec<ProducedFile> {
    let base = root.join(dir_rel);
    let mut owned = Vec::new();
    let mut stack = vec![base.clone()];
    while let Some(cur) = stack.pop() {
        let Ok(read_dir) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in read_dir.flatten() {
            let path = entry.path();
            let Ok(rel) = path.strip_prefix(&base) else {
                continue;
            };
            let rel_str = rel
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/");
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file()
                && let Ok(bytes) = std::fs::read(&path)
            {
                let full_rel =
                    crate::manifest::normalize_declared_path(&format!("{dir_rel}/{rel_str}"));
                let hash = crate::state::content_hash(&bytes);
                match pre_files.get(&rel_str) {
                    None => {
                        owned.push(ProducedFile {
                            path: full_rel,
                            hash,
                            is_dir: false,
                            is_sidecar: true,
                            owned: true,
                            rewritten: true,
                            from_dir: true,
                        });
                    }
                    Some(prev_file) => {
                        let after_meta = file_identity(&path);
                        let modified = prev_file.hash != hash
                            || after_meta.as_ref() != Some(&prev_file.identity);
                        if modified {
                            owned.push(ProducedFile {
                                path: full_rel,
                                hash,
                                is_dir: false,
                                is_sidecar: true,
                                owned: true,
                                rewritten: true,
                                from_dir: true,
                            });
                        } else if include_unchanged_prior && is_prior_owned(&full_rel) {
                            owned.push(ProducedFile {
                                path: full_rel,
                                hash,
                                is_dir: false,
                                is_sidecar: true,
                                owned: true,
                                rewritten: false,
                                from_dir: true,
                            });
                        }
                    }
                }
            }
        }
    }
    owned
}

fn prior_owned_files_in_dir(
    root: &Path,
    dir_rel: &str,
    is_prior_owned: &dyn Fn(&str) -> bool,
) -> Vec<ProducedFile> {
    let base = root.join(dir_rel);
    let mut owned = Vec::new();
    let mut stack = vec![base.clone()];
    while let Some(cur) = stack.pop() {
        let Ok(read_dir) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in read_dir.flatten() {
            let path = entry.path();
            let Ok(rel) = path.strip_prefix(&base) else {
                continue;
            };
            let rel_str = rel
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/");
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                let full_rel =
                    crate::manifest::normalize_declared_path(&format!("{dir_rel}/{rel_str}"));
                if is_prior_owned(&full_rel)
                    && let Ok(bytes) = std::fs::read(&path)
                {
                    owned.push(ProducedFile {
                        path: full_rel,
                        hash: crate::state::content_hash(&bytes),
                        is_dir: false,
                        is_sidecar: true,
                        owned: true,
                        rewritten: false,
                        from_dir: true,
                    });
                }
            }
        }
    }
    owned
}

/// Append two-pass DuckDB SQL to materialise every view in `views` into a per-step
/// scratch table under `_arcform_item` and re-point each view at its scratch table inside
/// the step's own DuckDB process. Keeping each object as a view preserves later steps'
/// `CREATE OR REPLACE VIEW`, `DROP VIEW`, and `ALTER VIEW` statements while ensuring
/// `keep_item` ignores the `__arc_mat_*` backing tables and `clear_item` cleans them up.
fn append_item_view_materialization(sql: &mut String, step_name: &str, views: &[&str]) {
    let quote_ident = |ident: &str| format!("\"{}\"", ident.replace('"', "\"\""));
    let step_tag = &crate::state::content_hash(step_name.as_bytes())[..8];
    sql.push_str("\n;\n");
    for (idx, view) in views.iter().enumerate() {
        let tmp = format!("__arc_mat_{step_tag}_{idx}");
        sql.push_str(&format!(
            "CREATE OR REPLACE TABLE _arcform_item.{} AS SELECT * FROM _arcform_item.{};\n",
            quote_ident(&tmp),
            quote_ident(view),
        ));
    }
    for (idx, view) in views.iter().enumerate() {
        let tmp = format!("__arc_mat_{step_tag}_{idx}");
        sql.push_str(&format!(
            "CREATE OR REPLACE VIEW _arcform_item.{} AS SELECT * FROM _arcform_item.{};\n",
            quote_ident(view),
            quote_ident(&tmp),
        ));
    }
}

/// Collect each file, directory, and operator-owned `.arcmeta` sidecar that a filled item
/// step produces on disk.
#[cfg(test)]
fn collect_item_produced_files(step: &crate::manifest::Step, dir: &Path) -> Vec<ProducedFile> {
    collect_item_produced_files_with_sql(step, dir, None)
}

fn collect_item_produced_files_with_sql(
    step: &crate::manifest::Step,
    dir: &Path,
    filled_sql: Option<&crate::block::FilledSql>,
) -> Vec<ProducedFile> {
    use crate::asset_kind::{AssetKind, default_kind_for_declared_name};

    let mut paths: Vec<(String, AssetKind)> = Vec::new();
    if let Some(op_ref) = &step.op
        && let Ok(assets) = operator::assets_for(op_ref, step.with.as_ref())
    {
        for path in assets.produces {
            let kind = assets
                .kinds
                .get(&path)
                .copied()
                .unwrap_or_else(|| default_kind_for_declared_name(&path));
            if matches!(kind, AssetKind::File | AssetKind::Directory) {
                paths.push((path, kind));
            }
        }
    }
    if let Some(filled) = filled_sql {
        for (path, kind) in &filled.local_write_paths {
            if matches!(kind, AssetKind::File | AssetKind::Directory)
                && !paths.iter().any(|(existing, _)| existing == path)
            {
                paths.push((path.clone(), *kind));
            }
        }
    }
    for path in &step.produces {
        let kind = default_kind_for_declared_name(path);
        if matches!(kind, AssetKind::File | AssetKind::Directory)
            && !paths.iter().any(|(existing, _)| existing == path)
        {
            paths.push((path.clone(), kind));
        }
    }
    let writes_sidecar = step
        .op
        .as_deref()
        .and_then(|op| operator::resolve(op).ok())
        .is_some_and(|op| op.writes_sidecar());
    let mut recorded = Vec::new();
    for (path, kind) in paths {
        let full = dir.join(&path);
        let norm = crate::manifest::normalize_declared_path(&path);
        match kind {
            AssetKind::Directory => {
                if std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir())
                    && let Some(hash) = crate::state::hash_directory_contents(&full)
                {
                    recorded.push(ProducedFile {
                        path: norm,
                        hash,
                        is_dir: true,
                        is_sidecar: false,
                        owned: false,
                        rewritten: false,
                        from_dir: false,
                    });
                }
            }
            AssetKind::File => {
                if std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_file())
                    && let Ok(bytes) = std::fs::read(&full)
                {
                    recorded.push(ProducedFile {
                        path: norm.clone(),
                        hash: crate::state::content_hash(&bytes),
                        is_dir: false,
                        is_sidecar: false,
                        owned: false,
                        rewritten: false,
                        from_dir: false,
                    });
                    // Track operator-written `.arcmeta` sidecars explicitly as regular files
                    // only for operators that actually write sidecars (`http_fetch`,
                    // `opendal_fetch`), never for `command:` or non-sidecar operators.
                    if writes_sidecar {
                        let sidecar_rel = format!("{norm}.arcmeta");
                        let sidecar_full = dir.join(&sidecar_rel);
                        if std::fs::symlink_metadata(&sidecar_full).is_ok_and(|m| m.is_file())
                            && let Ok(sb) = std::fs::read(&sidecar_full)
                        {
                            recorded.push(ProducedFile {
                                path: sidecar_rel,
                                hash: crate::state::content_hash(&sb),
                                is_dir: false,
                                is_sidecar: true,
                                owned: false,
                                rewritten: false,
                                from_dir: false,
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }
    recorded
}

/// Whether the local DuckDB database at `db_path` already contains a table or view named
/// `table_name` (in `main` when unqualified, or the named schema when qualified).
fn local_duckdb_has_relation(db_path: &Path, table_name: &str) -> bool {
    if !db_path.is_file() {
        return false;
    }
    let Ok(conn) = crate::scratch_duckdb::open(db_path) else {
        return false;
    };
    let norm = crate::block::normalize_local_table_ident(table_name);
    let (schema, name) = match norm.split_once('.') {
        Some((s, n)) => (s, n),
        None => ("main", norm.as_str()),
    };
    conn.query_row(
        "SELECT 1 FROM information_schema.tables \
         WHERE lower(table_schema) = ? AND lower(table_name) = ? LIMIT 1",
        duckdb::params![schema, name],
        |_| Ok(()),
    )
    .is_ok()
}

/// Declared local file or directory outputs of a filled item step that do not exist with
/// the expected kind on disk right after the step succeeded (also accepting an existing
/// local DuckDB table/view for bare separator- and extension-free `produces:` names on
/// commands and carried scripts). Skips operators that always run (such as
/// `lake_descriptor`), matching the ordinary step warning path.
pub(super) fn missing_item_declared_produces(
    step: &crate::manifest::Step,
    dir: &Path,
    db_path: &Path,
) -> Vec<String> {
    use crate::asset_kind::{AssetKind, default_kind_for_declared_name};

    if always_runs(step) {
        return Vec::new();
    }
    let is_carried_script = step
        .op
        .as_deref()
        .and_then(|op| op.split('@').next())
        .map(str::trim)
        .is_some_and(operator::pinned_script::runs_a_carried_script);
    let mut paths: Vec<(String, AssetKind, bool)> = Vec::new();
    if let Some(op_ref) = &step.op
        && let Ok(assets) = operator::assets_for(op_ref, step.with.as_ref())
    {
        for path in assets.produces {
            let kind = assets
                .kinds
                .get(&path)
                .copied()
                .unwrap_or_else(|| default_kind_for_declared_name(&path));
            if matches!(kind, AssetKind::File | AssetKind::Directory) {
                paths.push((path, kind, is_carried_script));
            }
        }
    }
    for path in &step.produces {
        let kind = default_kind_for_declared_name(path);
        if matches!(kind, AssetKind::File | AssetKind::Directory)
            && !paths.iter().any(|(existing, _, _)| existing == path)
        {
            paths.push((path.clone(), kind, true));
        }
    }
    let mut missing = Vec::new();
    for (path, kind, allow_bare_table) in paths {
        let full = dir.join(&path);
        let present = match kind {
            AssetKind::File => {
                std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_file())
                    || (allow_bare_table
                        && !path.contains(['/', '\\', '.'])
                        && local_duckdb_has_relation(db_path, &path))
            }
            AssetKind::Directory => std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir()),
            _ => true,
        };
        if !present {
            missing.push(path);
        }
    }
    missing
}

/// Whether a filled item step declares any remote output (`produces:` or operator
/// `assets.produces` with `AssetKind::Remote`), so a precondition-gated list step does
/// not skip without probing remote validators.
fn step_has_remote_produces(step: &crate::manifest::Step) -> bool {
    use crate::asset_kind::{AssetKind, default_kind_for_declared_name};

    if step
        .produces
        .iter()
        .any(|p| default_kind_for_declared_name(p) == AssetKind::Remote)
    {
        return true;
    }
    if let Some(op_ref) = &step.op
        && let Ok(assets) = operator::assets_for(op_ref, step.with.as_ref())
    {
        return assets.produces.iter().any(|p| {
            assets
                .kinds
                .get(p)
                .copied()
                .unwrap_or_else(|| default_kind_for_declared_name(p))
                == AssetKind::Remote
        });
    }
    false
}

/// Never write a declared secret value into `_arcform_state` or `tools.json`: hash
/// `item_key` when scrubbing alters it so distinct secret keys still stay distinct.
pub(super) fn item_state_key(
    step_name: &str,
    item_key: &str,
    scrubber: &crate::secrets::SecretScrubber,
) -> String {
    if scrubber.scrub(item_key) == item_key {
        format!("{step_name}:{item_key}")
    } else {
        let digest = crate::state::content_hash(item_key.as_bytes());
        format!("{step_name}:sha256:{}", &digest[..16])
    }
}

/// Config hash for a filled SQL or check step inside a list, covering the filled SQL text,
/// the owning block name, the block's ordered SQL chain (so removing, adding, or reordering
/// SQL steps invalidates cached per-item rows), check severity, connection/extension/secret
/// configuration, and every item column value (covering both direct and indirect `getenv`
/// reads through views or macros).
#[allow(clippy::too_many_arguments)]
fn item_sql_config_hash(
    manifest: &Manifest,
    step: &crate::manifest::Step,
    item: &crate::block::Item,
    filled_sql: &str,
    dir: &Path,
    effective_source_dir: &Path,
    step_assets: Option<&crate::asset::StepAssets>,
    descriptors: &[crate::connection::ConnectionDescriptor],
    needs: Option<&crate::connection::Needs>,
) -> String {
    let base = sql_config_hash_with_needs(
        manifest,
        step,
        filled_sql.as_bytes(),
        step_assets,
        descriptors,
        needs,
    );
    let mut extra = String::new();
    if let Some(block) = manifest.block_of(&step.name) {
        extra.push_str(":block=");
        extra.push_str(&block.name);
        if let Some(key) = block.for_each.as_ref().map(|f| f.key.as_str()) {
            extra.push_str(":list_key=");
            extra.push_str(key);
        }
        let mut chain_buf = String::new();
        for inner in block.steps.as_deref().unwrap_or_default() {
            if let Some(sql_file) = inner.sql.as_deref() {
                chain_buf.push_str(&inner.name);
                chain_buf.push('\x1f');
                chain_buf.push_str(sql_file);
                chain_buf.push('\x1f');
                if let Ok(bytes) = std::fs::read(dir.join(sql_file))
                    .or_else(|_| std::fs::read(effective_source_dir.join(sql_file)))
                {
                    chain_buf.push_str(&crate::state::content_hash(&bytes));
                }
                chain_buf.push('\n');
            }
        }
        extra.push_str(":chain=");
        extra.push_str(&crate::state::content_hash(chain_buf.as_bytes()));
    }
    if step.is_check() {
        extra.push_str(":severity=");
        extra.push_str(step.severity_or_default().as_str());
    }
    let bytes = serde_json::to_vec(&item.values).unwrap_or_default();
    extra.push_str(":item=");
    extra.push_str(&crate::state::content_hash(&bytes));
    crate::state::content_hash(format!("{base}{extra}").as_bytes())
}

/// Config hash for one filled item step. Folds a SHA-256 hash of `item.values` (never
/// storing raw secrets) for `command:` steps and carried-script operators (`uv@1`, `bun@1`,
/// `uvr@1`), since both receive every item column through `ARC_ITEM_*`.
fn item_step_config_hash(
    step: &crate::manifest::Step,
    item: &crate::block::Item,
    source_dir: &Path,
    step_always_runs: bool,
) -> Option<String> {
    let item_values_hash = || {
        let bytes = serde_json::to_vec(&item.values).unwrap_or_default();
        crate::state::content_hash(&bytes)
    };
    if let Some(op_ref) = step.op.as_deref() {
        if step_always_runs {
            return None;
        }
        let base = op_config_hash(step, source_dir)?;
        let runs_script = op_ref
            .split('@')
            .next()
            .is_some_and(crate::operator::pinned_script::runs_a_carried_script);
        if runs_script {
            Some(format!("{base}:{}", item_values_hash()))
        } else {
            Some(base)
        }
    } else if step.command.is_some() {
        Some(format!(
            "{}:{}",
            command_config_hash(step),
            item_values_hash()
        ))
    } else {
        Some(String::new())
    }
}

/// Collect `(asset, fingerprint)` for everything a filled item step reads (`depends_on:`
/// and operator reads) so a precondition-gated list step re-runs when a script, input file,
/// upstream table (including per-item tables from an earlier step in the same list), or
/// earlier step's output for that item changes.
#[cfg(test)]
fn collect_item_read_fingerprint(
    manifest: &Manifest,
    step: &crate::manifest::Step,
    dir: &Path,
    asset_graph: &AssetGraph,
    state: &dyn StateBackend,
    scrubber: &crate::secrets::SecretScrubber,
    same_list_table_producers: &HashMap<String, (String, String)>,
) -> Result<(Vec<(String, String)>, bool)> {
    collect_item_read_fingerprint_with_sql(
        manifest,
        step,
        "",
        dir,
        asset_graph,
        None,
        state,
        scrubber,
        same_list_table_producers,
        None,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "item read fingerprinting requires manifest, step, item key, paths, graph, step assets override, state, scrubber, table producers, and filled SQL"
)]
fn collect_item_read_fingerprint_with_sql(
    manifest: &Manifest,
    step: &crate::manifest::Step,
    item_key: &str,
    dir: &Path,
    asset_graph: &AssetGraph,
    step_assets_override: Option<&crate::asset::StepAssets>,
    state: &dyn StateBackend,
    scrubber: &crate::secrets::SecretScrubber,
    same_list_table_producers: &HashMap<String, (String, String)>,
    filled_sql: Option<&crate::block::FilledSql>,
) -> Result<(Vec<(String, String)>, bool)> {
    use crate::asset_kind::{AssetKind, default_kind_for_declared_name};

    let strip_main = |name: &str| {
        let lower = name.to_lowercase();
        lower.strip_prefix("main.").unwrap_or(&lower).to_string()
    };

    let declared_input_kinds: HashMap<String, AssetKind> = manifest
        .inputs
        .values()
        .map(|spec| {
            let key = crate::manifest::normalize_declared_path(&spec.path).to_lowercase();
            let kind = match spec.kind {
                crate::manifest::InputKind::File => AssetKind::File,
                crate::manifest::InputKind::Directory => AssetKind::Directory,
            };
            (key, kind)
        })
        .collect();
    let resolve_read_kind = |raw: &str, base_kind: AssetKind| -> AssetKind {
        if base_kind == AssetKind::File {
            let key = crate::manifest::normalize_declared_path(raw).to_lowercase();
            declared_input_kinds.get(&key).copied().unwrap_or(base_kind)
        } else {
            base_kind
        }
    };

    let mut reads: std::collections::BTreeMap<String, (AssetKind, bool)> =
        std::collections::BTreeMap::new();
    let is_carried_script = step
        .op
        .as_deref()
        .and_then(|op| op.split('@').next())
        .map(str::trim)
        .is_some_and(operator::pinned_script::runs_a_carried_script);
    if let Some(op_ref) = &step.op
        && let Ok(assets) = operator::assets_for(op_ref, step.with.as_ref())
    {
        for path in assets.reads {
            let base_kind = assets
                .kinds
                .get(&path)
                .copied()
                .unwrap_or_else(|| default_kind_for_declared_name(&path));
            let kind = resolve_read_kind(&path, base_kind);
            let may_be_table = is_carried_script && !path.contains(['/', '\\']);
            let key = match kind {
                AssetKind::File | AssetKind::Directory | AssetKind::Pattern => {
                    crate::manifest::normalize_declared_path(&path)
                }
                _ => path,
            };
            reads
                .entry(key)
                .and_modify(|(_, flag)| *flag |= may_be_table)
                .or_insert((kind, may_be_table));
        }
    }
    let mut has_uncacheable_read = false;
    let mut self_created_tables: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    if step.sql_file().is_some()
        && let Some(sa) = step_assets_override.or_else(|| asset_graph.steps.get(&step.name))
    {
        if sa.reads_whole_database || sa.reads_measures {
            has_uncacheable_read = true;
        }
        for created in &sa.creates {
            if sa
                .declared_kind
                .get(created)
                .copied()
                .unwrap_or(AssetKind::Table)
                == AssetKind::Table
            {
                self_created_tables.insert(strip_main(created));
            }
        }
        let replaced = filled_sql.map(|f| &f.replaced_graph_reads);
        if let Some(filled) = filled_sql {
            if filled.has_uncacheable_read {
                has_uncacheable_read = true;
            }
            for (path, base_kind) in &filled.local_read_paths {
                let kind = resolve_read_kind(path, *base_kind);
                let key = match kind {
                    AssetKind::File | AssetKind::Directory | AssetKind::Pattern => {
                        crate::manifest::normalize_declared_path(path)
                    }
                    _ => path.clone(),
                };
                reads.entry(key).or_insert((kind, false));
            }
        }
        for path in &sa.reads {
            if replaced.is_some_and(|r| r.contains(path)) {
                continue;
            }
            let written = sa.as_written(path);
            let base_kind = sa
                .declared_kind
                .get(path)
                .copied()
                .unwrap_or(AssetKind::Table);
            let kind = resolve_read_kind(written, base_kind);
            let key = match kind {
                AssetKind::File | AssetKind::Directory | AssetKind::Pattern => {
                    crate::manifest::normalize_declared_path(written)
                }
                _ => path.clone(),
            };
            reads.entry(key).or_insert((kind, false));
        }
    }
    for path in &step.depends_on {
        let kind = resolve_read_kind(path, default_kind_for_declared_name(path));
        let may_be_table = kind == AssetKind::File && !path.contains(['/', '\\']);
        let key = match kind {
            AssetKind::File | AssetKind::Directory | AssetKind::Pattern => {
                crate::manifest::normalize_declared_path(path)
            }
            _ => path.clone(),
        };
        reads
            .entry(key)
            .and_modify(|(_, flag)| *flag |= may_be_table)
            .or_insert((kind, may_be_table));
    }

    let my_pos = asset_graph.step_order.iter().position(|s| s == &step.name);
    let untyped_producers: std::collections::BTreeSet<&str> = manifest
        .leaves()
        .into_iter()
        .filter(|s| {
            s.command.is_some()
                || s.op
                    .as_deref()
                    .and_then(|op| op.split('@').next())
                    .map(str::trim)
                    .is_some_and(operator::pinned_script::runs_a_carried_script)
        })
        .map(|s| s.name.as_str())
        .collect();
    let table_producer_stamps = |table_name: &str| -> Result<Option<String>> {
        let read_key = strip_main(table_name);
        let mut stamps: Vec<String> = Vec::new();
        for (producer, sa) in &asset_graph.steps {
            let prod_pos = asset_graph.step_order.iter().position(|s| s == producer);
            if my_pos
                .zip(prod_pos)
                .is_none_or(|(mine, theirs)| theirs >= mine)
            {
                continue;
            }
            let producer_untyped = untyped_producers.contains(producer.as_str());
            let mut matched_exact = false;
            let mut matched_pattern = false;
            for p in &sa.produces {
                let prod_kind = sa
                    .declared_kind
                    .get(p)
                    .copied()
                    .unwrap_or_else(|| crate::asset_kind::default_kind_for_declared_name(p));
                let is_bare_untyped_pattern = prod_kind == AssetKind::Pattern
                    && producer_untyped
                    && !p.contains(['/', '\\'])
                    && sa
                        .declared_case
                        .get(p)
                        .is_some_and(|raws| raws.iter().any(|r| !r.contains(['/', '\\'])));
                let prod_key = if prod_kind == AssetKind::Table || is_bare_untyped_pattern {
                    strip_main(p)
                } else {
                    p.clone()
                };
                if crate::asset::assets_match(&prod_key, prod_kind, &read_key, AssetKind::Table) {
                    matched_exact = true;
                } else if (prod_kind == AssetKind::Table || is_bare_untyped_pattern)
                    && p.contains('*')
                    && (prod_key.contains('.') || !read_key.contains('.'))
                    && crate::asset_kind::component_patterns_meet(&prod_key, &read_key)
                {
                    matched_pattern = true;
                }
            }
            if !matched_exact && !matched_pattern {
                continue;
            }
            // A per-item table producer in the SAME list writes its per-item state row
            // immediately as each item runs (its plain summary row is written only after
            // the whole list finishes), so look up the exact item key that produces this
            // concrete table (even when one item reads a table produced by an earlier item).
            // A per-item table producer in an EARLIER list has already written its plain
            // summary row (and may use completely different item keys), so read its plain
            // summary stamp.
            let same_block = manifest.block_of(producer).map(|b| b.name.as_str())
                == manifest.block_of(&step.name).map(|b| b.name.as_str());
            let producer_is_sql = manifest
                .leaves()
                .into_iter()
                .find(|s| s.name == *producer)
                .is_some_and(|s| s.sql.is_some());
            let lookup_key = if same_block && producer_is_sql && matched_exact {
                item_state_key(producer, item_key, scrubber)
            } else if matched_pattern && !matched_exact && same_block {
                let table_id = crate::block::normalize_local_table_ident(table_name);
                match same_list_table_producers.get(&table_id) {
                    Some((prod_item_key, prod_step)) if prod_step == producer => {
                        item_state_key(producer, prod_item_key, scrubber)
                    }
                    _ if !producer_untyped => continue,
                    _ => return Ok(None),
                }
            } else {
                producer.clone()
            };
            let ts = state
                .get_step_state(&lookup_key)?
                .map(|s| format!("{}|{}|{}", s.last_run_at, s.remote_state, s.param_hash))
                .unwrap_or_else(|| "<none>".to_string());
            stamps.push(format!("{lookup_key}@{ts}"));
        }
        if stamps.is_empty() {
            return Ok(None);
        }
        stamps.sort();
        Ok(Some(stamps.join(",")))
    };

    let mut out = Vec::with_capacity(reads.len());
    for (asset, (kind, may_be_table)) in reads {
        let fp = match kind {
            AssetKind::File => match std::fs::read(dir.join(&asset)) {
                Ok(b) => crate::state::content_hash(&b),
                Err(_) => {
                    let stamps = if may_be_table {
                        table_producer_stamps(&asset)?
                    } else {
                        None
                    };
                    // A folder may be written without its trailing slash.
                    match stamps
                        .or_else(|| crate::state::hash_directory_contents(&dir.join(&asset)))
                    {
                        Some(fp) => fp,
                        None if may_be_table => {
                            has_uncacheable_read = true;
                            "<external>".to_string()
                        }
                        None => "<missing>".to_string(),
                    }
                }
            },
            AssetKind::Directory => crate::state::hash_directory_contents(&dir.join(&asset))
                .unwrap_or_else(|| "<missing>".to_string()),
            AssetKind::Pattern => {
                super::staleness::hash_pattern_files(dir, &asset, None, false, false)
                    .unwrap_or_else(|| "<unreadable>".to_string())
            }
            AssetKind::Table => match table_producer_stamps(&asset)? {
                Some(stamps) => stamps,
                None if self_created_tables.contains(&strip_main(&asset)) => "<self>".to_string(),
                None => {
                    // An external or untracked table has no state stamp we can trust;
                    // mark uncacheable so precondition-gated steps do not skip over edits.
                    has_uncacheable_read = true;
                    "<external>".to_string()
                }
            },
            AssetKind::Remote => {
                has_uncacheable_read = true;
                "<remote>".to_string()
            }
        };
        // What can't be read looks the same every time, so it says nothing about whether the
        // step is up to date. Only the step's own preconditions can vouch for it then.
        if step.preconditions.is_empty() && (fp == "<missing>" || fp == "<unreadable>") {
            has_uncacheable_read = true;
        }
        out.push((asset, fp));
    }
    Ok((out, has_uncacheable_read))
}

fn hash_item_state(reads: &[(String, String)], produced: &[ProducedFile]) -> String {
    let mut joined = String::new();
    for (asset, fp) in reads {
        joined.push_str("read:");
        joined.push_str(asset);
        joined.push('=');
        joined.push_str(fp);
        joined.push('\n');
    }
    for f in produced {
        if f.is_sidecar {
            continue;
        }
        joined.push_str("prod:");
        joined.push_str(&f.path);
        joined.push('=');
        joined.push_str(&f.hash);
        joined.push('\n');
    }
    if joined.is_empty() {
        return String::new();
    }
    crate::state::content_hash(joined.as_bytes())
}

pub(super) struct BqViewRewriteContext<'a> {
    pub(super) manifest: &'a Manifest,
    pub(super) dir: &'a Path,
    pub(super) secret_resolver: &'a crate::secrets::SecretResolver,
    pub(super) scrubber: &'a crate::secrets::SecretScrubber,
    pub(super) step_name: &'a str,
    pub(super) timeout: Option<Duration>,
    pub(super) offline: bool,
}

/// Subtract `elapsed` from an optional step timeout, returning `Error::StepTimeout`
/// when the metadata probe exhausts the budget.
pub(super) fn remaining_after_probe(
    timeout: Option<Duration>,
    elapsed: Duration,
    step_name: &str,
) -> Result<Option<Duration>> {
    match timeout {
        Some(limit) => {
            let left = limit.saturating_sub(elapsed);
            if left.is_zero() {
                return Err(Error::StepTimeout {
                    step: step_name.to_string(),
                });
            }
            Ok(Some(left))
        }
        None => Ok(None),
    }
}

fn needed_bigquery_connections<'a>(
    manifest: &'a Manifest,
    needs: Option<&crate::connection::Needs>,
) -> std::collections::BTreeMap<String, &'a crate::connection::Connection> {
    let Some(needs) = needs else {
        return std::collections::BTreeMap::new();
    };
    manifest
        .connections
        .iter()
        .filter(|(name, conn)| {
            conn.r#type == crate::connection::ConnectionType::Bigquery && needs.includes(name)
        })
        .map(|(name, conn)| (name.clone(), conn))
        .collect()
}

/// If a DuckDB SQL string names any BigQuery view or external table directly, rewrite
/// each reference to `bigquery_query(...)` over the whole view/table, emit each warning,
/// record it in `step_notes`, and return `Ok(Some(rewritten))`.
pub(super) fn rewrite_bigquery_views_in_sql(
    ctx: &BqViewRewriteContext<'_>,
    needs: Option<&crate::connection::Needs>,
    sql_text: &str,
    step_notes: &mut Vec<String>,
) -> Result<Option<String>> {
    let bq_conns = needed_bigquery_connections(ctx.manifest, needs);
    if bq_conns.is_empty() {
        return Ok(None);
    }
    let refs = crate::database::find_bigquery_refs(sql_text, &bq_conns);
    if refs.is_empty() {
        return Ok(None);
    }
    let deadline = ctx.timeout.map(|limit| Instant::now() + limit);
    let remaining_secs = || -> Result<u64> {
        match deadline {
            Some(limit) => {
                let left = limit.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(Error::StepTimeout {
                        step: ctx.step_name.to_string(),
                    });
                }
                Ok((left.as_secs_f64().ceil() as u64).max(1))
            }
            None => Ok(30),
        }
    };
    let mut by_conn_dataset: std::collections::BTreeMap<(String, String), Vec<String>> =
        std::collections::BTreeMap::new();
    for r in &refs {
        by_conn_dataset
            .entry((r.alias.clone(), r.dataset.clone()))
            .or_default()
            .push(r.table.clone());
    }
    let env = ctx.secret_resolver.connection_env_map();
    let mut catalogue: std::collections::BTreeMap<(String, String), Vec<(String, String)>> =
        std::collections::BTreeMap::new();
    // Memoise failed opens as `None` so an unreachable connection is attempted at most once.
    let mut opened: std::collections::BTreeMap<String, Option<crate::database::Attached>> =
        std::collections::BTreeMap::new();
    for ((alias, dataset), tables) in &by_conn_dataset {
        let Some(conn) = bq_conns.get(alias) else {
            continue;
        };
        if !opened.contains_key(alias) {
            let secs = remaining_secs()?;
            // If BigQuery cannot be contacted for the metadata probe, warn and leave the
            // original SQL untouched so base tables still run and any real view or
            // connection error surfaces with the failed probe reason alongside it.
            let handle = match crate::database::open_before_write_offline(
                alias,
                conn,
                &env,
                ctx.dir,
                secs,
                ctx.manifest.extensions.clone(),
                ctx.offline,
            ) {
                Ok(attached) => Some(attached),
                Err(err) => {
                    let note = ctx.scrubber.scrub(&format!(
                        "could not check whether BigQuery tables on '{alias}' are views or \
                         external tables (running SQL as written): {}",
                        err.message
                    ));
                    terminal::eprintln_warning_scrubbed(&note, ctx.scrubber);
                    step_notes.push(note);
                    None
                }
            };
            opened.insert(alias.clone(), handle);
        }
        let Some(Some(attached)) = opened.get(alias) else {
            continue;
        };
        let secs = remaining_secs()?;
        let names: Vec<&str> = tables.iter().map(String::as_str).collect();
        match attached.bq_table_types(dataset, &names, secs) {
            Ok(found) if !found.is_empty() => {
                let entry = catalogue
                    .entry((alias.to_ascii_lowercase(), dataset.clone()))
                    .or_default();
                for pair in found {
                    if !entry.contains(&pair) {
                        entry.push(pair);
                    }
                }
            }
            Ok(_) => {}
            Err(err) => {
                let note = ctx.scrubber.scrub(&format!(
                    "could not check whether BigQuery tables in '{alias}.{dataset}' are views \
                     or external tables (running SQL as written): {}",
                    err.message
                ));
                terminal::eprintln_warning_scrubbed(&note, ctx.scrubber);
                step_notes.push(note);
            }
        }
    }
    if catalogue.is_empty() {
        return Ok(None);
    }
    let (rewritten, notes) =
        crate::database::rewrite_bigquery_views(sql_text, &bq_conns, &catalogue);
    if notes.is_empty() {
        return Ok(None);
    }
    for note in &notes {
        terminal::eprintln_warning(note);
    }
    step_notes.extend(notes);
    Ok(Some(rewritten))
}

/// If a DuckDB SQL step or hook names any BigQuery view or external table directly,
/// rewrite each reference to `bigquery_query(...)` over the whole view/table and record
/// a note saying that filters in the query were not applied in BigQuery.
pub(super) fn rewrite_bigquery_views_for_step(
    ctx: &BqViewRewriteContext<'_>,
    needs: Option<&crate::connection::Needs>,
    source_path: &Path,
    prepared: PreparedSql,
    step_notes: &mut Vec<String>,
) -> Result<PreparedSql> {
    if needed_bigquery_connections(ctx.manifest, needs).is_empty() {
        return Ok(prepared);
    }
    let sql_text = std::fs::read_to_string(prepared.path()).map_err(|e| Error::FileRead {
        path: source_path.to_path_buf(),
        source: e,
    })?;
    let Some(rewritten) = rewrite_bigquery_views_in_sql(ctx, needs, &sql_text, step_notes)? else {
        return Ok(prepared);
    };
    PreparedSql::copy(source_path, rewritten.as_bytes())
}

/// What a step had already produced before a post-execution state read or write failed.
struct ExecutedState {
    attempts: u32,
    start_sec: f64,
    elapsed: Duration,
    check: Option<contract::CheckSection>,
    child_run: Option<contract::ChildRunInfo>,
}

/// Whether `step`'s executed SQL matches the text `AssetGraph` inspected before the run.
/// Returns `false` if the step's `sql:` file was generated or rewritten mid-run, so
/// re-baselining never trusts stale table-disjointness keys.
fn step_sql_matches_graph(
    step: &crate::manifest::Step,
    dir: &Path,
    graph: &AssetGraph,
    progress: &Progress,
) -> bool {
    if progress.sql_changed_from_graph.contains(&step.name) {
        return false;
    }
    let Some(sql_file) = step.sql_file() else {
        return true;
    };
    let expected = graph
        .steps
        .get(&step.name)
        .and_then(|sa| sa.sql_file_digest);
    std::fs::read(dir.join(sql_file))
        .ok()
        .map(|bytes| <[u8; 32]>::from(Sha256::digest(&bytes)))
        .is_some_and(|actual| expected == Some(actual))
}

/// Record a failed step's row in the state backend, warning on stderr if the write also
/// fails so the step's own error stays the one reported.
fn record_failed_step_state(
    state: &dyn StateBackend,
    step_name: &str,
    sql_hash: &str,
    scrubber: &crate::secrets::SecretScrubber,
) {
    if let Err(err) = state.record_step(
        step_name,
        RanWith {
            sql_hash,
            ..RanWith::default()
        },
        StepStatus::Failed,
    ) {
        terminal::eprintln_warning_scrubbed(
            format!("could not record step '{step_name}' failure in run state: {err}"),
            scrubber,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::mock::MockEngine;
    use crate::state::mock::MockStateBackend;

    fn run_one_item_step(
        manifest: &Manifest,
        dir: &Path,
        filled: &crate::manifest::Step,
        item: &crate::block::Item,
        state: &dyn crate::state::StateBackend,
        pack_plan: &mut PackPlan,
    ) -> ItemStepRun {
        let engine = MockEngine::new();
        let graph = AssetGraph::build(manifest, dir);
        let all_produced = super::super::staleness::all_produced_assets(&graph);
        let staleness = super::super::staleness::Staleness {
            stale: std::collections::HashSet::new(),
            skip_reasons: HashMap::new(),
            stale_reasons: HashMap::new(),
            undecided: std::collections::HashSet::new(),
            propagated: HashMap::new(),
            op_config_hashes: std::collections::BTreeMap::new(),
        };
        let descriptors = Vec::new();
        let step_needs = HashMap::new();
        let mut session = ConnectionSession::default();
        let resolved_params = HashMap::new();
        let dotenv_vars = HashMap::new();
        let secret_resolver = crate::secrets::SecretResolver::new(None, HashMap::new());
        let all_declared_secret_vars = std::collections::BTreeSet::new();
        let forwarded_secrets = std::sync::Mutex::new(Vec::new());
        let mut synced_forwarded_len = 0;
        let mut scrubber = crate::secrets::SecretScrubber::new(Vec::new());
        let mut extensions = ExtensionRecheck::default();
        let mut stream = contract::RunStream::create(dir, "test-run");
        let overrides = RunOverrides::default();
        let db_path = dir.join("build/p.duckdb");

        let empty_step_sqls = std::collections::BTreeMap::new();
        let mut step_run = StepRun {
            manifest,
            dir,
            effective_source_dir: dir,
            db_path: &db_path,
            local_catalog: "p",
            engine: &engine,
            state,
            asset_graph: &graph,
            step_sqls: &empty_step_sqls,
            all_produced: &all_produced,
            staleness: &staleness,
            descriptors: &descriptors,
            step_needs: &step_needs,
            session: &mut session,
            pack_plan,
            fetch_cache: None,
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
            assets: AssetRunOptions::default(),
            force: false,
            publish: false,
            pipeline_start: Instant::now(),
            pipeline_timeout: None,
            stdout_style: terminal::Style::plain(),
        };

        let mut env_map = HashMap::new();
        for (k, v) in crate::block::item_env(item) {
            env_map.insert(k, v);
        }
        let mut progress = Progress {
            env_map,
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
        let state_key = item_state_key(&filled.name, &item.key, step_run.scrubber);
        let prior_owned: std::collections::HashSet<(String, bool)> =
            if state.get_step_state(&state_key).ok().flatten().is_some() {
                collect_item_produced_files(filled, dir)
                    .into_iter()
                    .map(|f| (f.path, f.is_dir))
                    .collect()
            } else {
                std::collections::HashSet::new()
            };
        let mut session_catalog = crate::connection::SessionCatalog::default();
        let mut runtime_step_assets = HashMap::new();
        let mut sql_table_producers = HashMap::new();
        let forbidden_tables = std::collections::HashSet::new();
        let mut producer_budgets = HashMap::new();
        step_run.run_item_step(
            filled,
            item,
            &[],
            &ItemOwned {
                prior_paths: &prior_owned,
                preexisting_dirs: &HashMap::new(),
                table_producers: &HashMap::new(),
                earlier_steps: &[],
            },
            ItemSqlMode {
                force_run_sql: false,
                preflight_freshness: None,
                has_later_table_mutator: false,
                session_catalog: &mut session_catalog,
                runtime_step_assets: &mut runtime_step_assets,
                sql_table_producers: &mut sql_table_producers,
                forbidden_tables: &forbidden_tables,
                producer_budgets: &mut producer_budgets,
            },
            &mut progress,
        )
    }

    #[test]
    fn carried_script_item_step_skips_when_unchanged_and_reruns_when_env_column_changes() {
        let dir = tempfile::tempdir().unwrap();
        let script = b"print('hi')\n";
        std::fs::write(dir.path().join("run.py"), script).unwrap();
        std::fs::write(dir.path().join("in.txt"), b"input\n").unwrap();
        std::fs::create_dir_all(dir.path().join("build")).unwrap();
        std::fs::write(dir.path().join("build/ACME.csv"), b"v1\n").unwrap();
        let sha = crate::state::content_hash(script);

        let yaml = format!(
            r#"name: p
steps:
  - name: items
    for_each:
      key: ticker
      values:
        - {{ ticker: ACME, url: "https://a.example" }}
    steps:
      - name: run_uv
        op: uv@1
        with:
          script: run.py
          sha256: "{sha}"
          reads: ["in.txt"]
          produces: ["build/{{{{ticker}}}}.csv"]
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_TICKER_FILE.csv"'
"#
        );
        let manifest = Manifest::from_yaml_str(&yaml).unwrap();
        let inner = &manifest.top_level_steps()[0].steps.as_ref().unwrap()[0];

        let mut vals_a = IndexMap::new();
        vals_a.insert("ticker".to_string(), serde_json::json!("ACME"));
        vals_a.insert("url".to_string(), serde_json::json!("https://a.example"));
        let item_a = crate::block::Item {
            key: "ACME".to_string(),
            values: vals_a,
        };
        let mut vals_b = IndexMap::new();
        vals_b.insert("ticker".to_string(), serde_json::json!("ACME"));
        vals_b.insert("url".to_string(), serde_json::json!("https://b.example"));
        let item_b = crate::block::Item {
            key: "ACME".to_string(),
            values: vals_b,
        };

        let filled_a = crate::block::fill(inner, &item_a).unwrap();
        let filled_b = crate::block::fill(inner, &item_b).unwrap();
        let hash_a = item_step_config_hash(&filled_a, &item_a, dir.path(), false).unwrap();
        let hash_b = item_step_config_hash(&filled_b, &item_b, dir.path(), false).unwrap();
        assert_ne!(
            hash_a, hash_b,
            "changing an env-only item column must change a carried-script step's config hash"
        );

        let state = MockStateBackend::new();
        let graph = AssetGraph::build(&manifest, dir.path());
        let scrubber = crate::secrets::SecretScrubber::new(Vec::new());
        let files = collect_item_produced_files(&filled_a, dir.path());
        let (reads, _) = collect_item_read_fingerprint(
            &manifest,
            &filled_a,
            dir.path(),
            &graph,
            &state,
            &scrubber,
            &HashMap::new(),
        )
        .unwrap();
        let artifact_hash = hash_item_state(&reads, &files);
        state
            .record_step(
                "run_uv:ACME",
                RanWith {
                    sql_hash: &hash_a,
                    artifact_hash: &artifact_hash,
                    ..RanWith::default()
                },
                StepStatus::Success,
            )
            .unwrap();

        let mut packs = PackPlan::default();
        // Unchanged item skips via precondition against its recorded Success row.
        let skipped = run_one_item_step(
            &manifest,
            dir.path(),
            &filled_a,
            &item_a,
            &state,
            &mut packs,
        );
        assert_eq!(skipped.entry.state, "skipped");
        assert_eq!(skipped.entry.attempts, 0);
        assert!(skipped.files.iter().any(|f| f.owned));

        // Changing only `url` (read via `ARC_ITEM_URL`) prevents skipping and attempts to run.
        let rerun = run_one_item_step(
            &manifest,
            dir.path(),
            &filled_b,
            &item_b,
            &state,
            &mut packs,
        );
        assert_ne!(rerun.entry.state, "skipped");
        assert_eq!(rerun.entry.attempts, 1);
    }

    #[test]
    fn gated_item_step_reruns_when_pack_digest_changes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("in.txt"), b"hello\n").unwrap();

        let yaml = r#"name: p
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: pack_it
        op: archive_create@1
        with:
          files: ["in.txt"]
          dest: "build/{{ticker}}.zip"
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_TICKER_FILE.zip"'
"#;
        let manifest = Manifest::from_yaml_str(yaml).unwrap();
        let inner = &manifest.top_level_steps()[0].steps.as_ref().unwrap()[0];
        let mut vals = IndexMap::new();
        vals.insert("ticker".to_string(), serde_json::json!("ACME"));
        let item = crate::block::Item {
            key: "ACME".to_string(),
            values: vals,
        };
        let filled = crate::block::fill(inner, &item).unwrap();

        let state = MockStateBackend::new();
        let mut pack_v1 = PackPlan::for_step_digest("pack_it", "p", "aaa");
        let mut pack_v2 = PackPlan::for_step_digest("pack_it", "p", "bbb");

        // Run 1: zip does not exist yet -> runs and records pack_hash `p@aaa`.
        let r1 = run_one_item_step(&manifest, dir.path(), &filled, &item, &state, &mut pack_v1);
        assert_eq!(r1.entry.state, "success", "{:?}", r1.error);
        assert_eq!(r1.entry.attempts, 1);

        // Run 2: same pack digest -> precondition passes and step skips against prior Success.
        let r2 = run_one_item_step(&manifest, dir.path(), &filled, &item, &state, &mut pack_v1);
        assert_eq!(r2.entry.state, "skipped", "{:?}", r2.error);
        assert_eq!(r2.entry.attempts, 0);
        assert!(r2.files.iter().any(|f| f.owned));

        // Run 3: updated pack digest -> pack staleness invalidates skip and step re-runs.
        let r3 = run_one_item_step(&manifest, dir.path(), &filled, &item, &state, &mut pack_v2);
        assert_eq!(r3.entry.state, "success", "{:?}", r3.error);
        assert_eq!(r3.entry.attempts, 1);
        assert!(r3.files.iter().any(|f| f.owned));
        assert_eq!(
            state
                .get_step_state("pack_it:ACME")
                .unwrap()
                .unwrap()
                .pack_hash,
            "p@bbb"
        );
    }

    #[test]
    fn item_step_keeps_owns_files_when_record_step_fails() {
        struct FailingRecordState(MockStateBackend);
        impl crate::state::StateBackend for FailingRecordState {
            fn init(&self) -> Result<()> {
                self.0.init()
            }
            fn get_step_state(&self, step_name: &str) -> Result<Option<crate::state::StepState>> {
                self.0.get_step_state(step_name)
            }
            fn record_step(&self, _: &str, _: RanWith<'_>, _: StepStatus) -> Result<()> {
                Err(Error::StateBackend("disk full".to_string()))
            }
            fn clear_step_state(&self, step_name: &str) -> Result<bool> {
                self.0.clear_step_state(step_name)
            }
            fn record_made_table(
                &self,
                step_name: &str,
                made: &crate::state::MadeTable,
            ) -> Result<()> {
                self.0.record_made_table(step_name, made)
            }
            fn made_table(&self, step_name: &str) -> Result<Option<crate::state::MadeTable>> {
                self.0.made_table(step_name)
            }
            fn start_run(&self) -> Result<String> {
                self.0.start_run()
            }
            fn finish_run(
                &self,
                run_id: &str,
                steps_run: usize,
                status: &str,
                retries: usize,
            ) -> Result<()> {
                self.0.finish_run(run_id, steps_run, status, retries)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("in.txt"), b"hello\n").unwrap();
        let yaml = r#"name: p
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: pack_it
        op: archive_create@1
        with:
          files: ["in.txt"]
          dest: "build/{{ticker}}.zip"
"#;
        let manifest = Manifest::from_yaml_str(yaml).unwrap();
        let inner = &manifest.top_level_steps()[0].steps.as_ref().unwrap()[0];
        let mut vals = IndexMap::new();
        vals.insert("ticker".to_string(), serde_json::json!("ACME"));
        let item = crate::block::Item {
            key: "ACME".to_string(),
            values: vals,
        };
        let filled = crate::block::fill(inner, &item).unwrap();

        let state = FailingRecordState(MockStateBackend::new());
        let res = run_one_item_step(
            &manifest,
            dir.path(),
            &filled,
            &item,
            &state,
            &mut PackPlan::default(),
        );
        assert_eq!(res.entry.state, "failed");
        assert!(res.error.is_some());
        assert!(!res.files.is_empty());
        assert!(
            res.files.iter().any(|f| f.owned),
            "files actually produced before record_step failed must stay marked owned"
        );
    }

    #[test]
    fn remaining_after_probe_subtracts_elapsed_and_fails_on_expiry() {
        assert_eq!(
            remaining_after_probe(None, Duration::from_secs(5), "s").unwrap(),
            None
        );
        assert_eq!(
            remaining_after_probe(Some(Duration::from_secs(10)), Duration::from_secs(3), "s")
                .unwrap(),
            Some(Duration::from_secs(7))
        );
        let err = remaining_after_probe(
            Some(Duration::from_secs(5)),
            Duration::from_secs(5),
            "check_view",
        )
        .expect_err("exhausted probe budget must time out");
        assert!(matches!(err, Error::StepTimeout { step } if step == "check_view"));
    }

    #[test]
    fn needed_bigquery_connections_filters_by_type_and_needs() {
        let manifest: Manifest = serde_yaml::from_str(
            r#"
name: demo
connections:
  bq_used:
    type: bigquery
    database: proj-a
  bq_unused:
    type: bigquery
    database: proj-b
  pg_used:
    type: postgres
    host: localhost
steps:
  - name: s
    command: echo ok
"#,
        )
        .unwrap();
        assert!(needed_bigquery_connections(&manifest, None).is_empty());
        let needs = crate::connection::Needs::Only(std::collections::BTreeSet::from([
            "bq_used".to_string(),
            "pg_used".to_string(),
        ]));
        let picked = needed_bigquery_connections(&manifest, Some(&needs));
        let keys: Vec<&str> = picked.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["bq_used"]);
    }

    #[test]
    fn untyped_same_list_table_producer_alongside_typed_producer_stays_uncacheable() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"name: p
steps:
  - name: items
    for_each: { values: [a], key: k }
    steps:
      - name: load
        op: convert_charset@1
        with:
          input: raw
          output: "t_{{k}}"
          column: txt
          from: utf-8
          to: utf-8
      - name: mutate
        command: "true"
        produces: ["t_{{k}}"]
      - name: export
        op: parquet_export@1
        with:
          input: "t_{{k}}"
          dest: "build/{{k}}.parquet"
        preconditions:
          - command: "true"
"#;
        let manifest = Manifest::from_yaml_str(yaml).unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        let state = MockStateBackend::new();
        let scrubber = crate::secrets::SecretScrubber::new(Vec::new());
        let mut vals = IndexMap::new();
        vals.insert("k".to_string(), serde_json::json!("a"));
        let item = crate::block::Item {
            key: "a".to_string(),
            values: vals,
        };
        let export_step = &manifest.top_level_steps()[0].steps.as_ref().unwrap()[2];
        let filled_export = crate::block::fill(export_step, &item).unwrap();
        let mut same_list_producers = HashMap::new();
        same_list_producers.insert("t_a".to_string(), ("a".to_string(), "load".to_string()));

        let (_, has_uncacheable) = collect_item_read_fingerprint(
            &manifest,
            &filled_export,
            dir.path(),
            &graph,
            &state,
            &scrubber,
            &same_list_producers,
        )
        .unwrap();
        assert!(
            has_uncacheable,
            "untyped same-list command declaring produces: [t_{{k}}] alongside a typed producer \
             must mark the read uncacheable so edits to the command cannot be skipped"
        );
    }
}
