//! Running one step of a Protocol: whether it is due, its attempts, and what the run records
//! of it.

use sha2::{Digest, Sha256};

use super::staleness::{
    Staleness, earlier_steps_to_rebaseline, rebaselined_artifact_hash, rebaselined_input_hash,
};
use super::*;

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
    pub(super) all_produced: &'a std::collections::HashSet<String>,
    pub(super) staleness: &'a Staleness,
    pub(super) descriptors: &'a [crate::connection::ConnectionDescriptor],
    pub(super) step_needs: &'a HashMap<String, crate::connection::Needs>,
    pub(super) session: &'a mut ConnectionSession,
    pub(super) pack_plan: &'a PackPlan,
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
    /// Conditional blocks that already answered yes in this run, with the assets and
    /// connection-table targets their inner steps create, so a second block saying yes
    /// and sharing one is stopped before its steps start.
    pub(super) yes_blocks: Vec<YesBlock>,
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

        let (is_stale, skip_reason) = if self.overrides.no_publish && step_publishes(step) {
            (false, Some(SkipReason::ChildPublishDisabled))
        } else {
            let mut is_stale = self.staleness.stale.contains(&step.name)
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
            if is_stale && let Some(reason) = propagated_reason {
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
                    Err(err) => return Err(self.fail_step_state(step, progress, None, err)),
                }
            }
            if is_stale || self.live_needs_stale(step) {
                (true, None)
            } else {
                (false, skip_reason)
            }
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
                self.staleness
                    .op_config_hashes
                    .get(&step.name)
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
            } else if let Some(ref op_ref) = step.op {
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
                                    self.secret_resolver.resolve_step_secrets(
                                        step.secrets.iter().map(String::as_str),
                                    ),
                                )
                            } else {
                                let reqs = op.required_secrets(&with)?;
                                (
                                    None,
                                    self.secret_resolver.resolve_step_secrets(
                                        reqs.iter().map(|r| r.env_var.as_str()),
                                    ),
                                )
                            };
                        let op_env = step_env_owned.as_ref().unwrap_or(&progress.env_map);
                        // The connection the operator named, attached for this step
                        // alone, with what arc remembers the step to have made there.
                        let connection = match op.connection(&with) {
                            Some(uses) => {
                                let Some(declared) = self.manifest.connections.get(uses.name)
                                else {
                                    return Err(Error::ManifestValidation(format!(
                                        "step '{}': connection '{}' is not declared under \
                                         connections:",
                                        step.name, uses.name
                                    )));
                                };
                                // A file the step writes is not one of the Protocol's
                                // inputs, by whatever links its path reaches it.
                                if uses.writes
                                    && let Some(path) = declared.path.as_deref()
                                    && declared.r#type.is_local_file(Some(path))
                                {
                                    let file = operator::canonical_path(&self.dir.join(path));
                                    for (input, spec) in &self.manifest.inputs {
                                        let theirs =
                                            operator::canonical_path(&self.dir.join(&spec.path));
                                        if file.starts_with(&theirs)
                                            || operator::same_file_within(&file, &theirs)
                                        {
                                            return Err(Error::ManifestValidation(format!(
                                                "step '{}': connection '{}' writes to \
                                                 '{path}', which is the declared input \
                                                 inputs.{input} ('{}') (an input comes from \
                                                 outside the Protocol)",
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
                                    made: self.state.made_table(&step.name)?,
                                    made_now: std::sync::Mutex::new(None),
                                    env: self.session.lookup.clone(),
                                    scrub: attaches.scrub,
                                    extensions: self.manifest.extensions.clone(),
                                })
                            }
                            None => None,
                        };
                        // The dotenv variables ride separately, for an operator
                        // that asks for a credential by name; `env` is the run's
                        // own (plus declared `step.secrets` for a carried script), and
                        // `strip_env` clears every other declared secret from child
                        // processes.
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
                        let ran = op.run(&with, &ctx);
                        // A table the step made is remembered once its write has
                        // committed, whether or not the step then went on to fail: the
                        // table is there either way.
                        let made = ctx.connection.as_ref().and_then(|handed| {
                            handed
                                .made_now
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .take()
                        });
                        match made {
                            Some(made) => {
                                let recorded = self.state.record_made_table(&step.name, &made);
                                match (ran, recorded) {
                                    (Ok(output), Ok(())) => Ok(output),
                                    (Err(e), _) => Err(e),
                                    (Ok(_), Err(e)) => Err(Error::StateBackend(format!(
                                        "step '{}' wrote {}, but arc could not record that \
                                         it made that table, so its next run will refuse \
                                         it unless the step says existing: true: {e}",
                                        step.name, made.table
                                    ))),
                                }
                            }
                            None => ran,
                        }
                    })
            } else if let Some(ref command) = step.command {
                let step_env =
                    env_with_step_secrets(&progress.env_map, &step.secrets, self.secret_resolver);
                let step_readonly_vars =
                    crate::precondition::ToolConfig::env_vars_for(&step.preconditions);
                self.engine.execute_command(
                    command,
                    &step_env,
                    self.all_declared_secret_vars,
                    &step_readonly_vars,
                    capture_stdout,
                    Some(&*self.scrubber),
                    step_timeout,
                )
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
}
