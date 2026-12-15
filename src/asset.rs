//! Asset graph construction and dependency validation.
//!
//! Builds a graph of data assets from three sources:
//! 1. **Inferred** — sqlparser-rs parses SQL files to discover outputs/inputs
//! 2. **Declared** — command steps' `produces`/`depends_on` fields
//! 3. **Overrides** — the manifest's top-level `assets:` section
//!
//! The merged graph is validated against step declaration order before execution.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use crate::asset_kind::{AssetKind, default_kind_for_declared_name};
use crate::error::{Error, Result};
use crate::introspect;
use crate::manifest::Manifest;

/// The assets associated with a single step.
#[derive(Debug, Clone, Default)]
pub struct StepAssets {
    /// Asset names this step produces (creates/writes/modifies) — lowercased. A
    /// DuckDB table identifier is case-insensitive, so two spellings of the same
    /// table have to land on one graph node; this is the identity every other
    /// consumer (propagation, `all_produced`, the printed graph) matches on.
    pub produces: BTreeSet<String>,
    /// Asset names this step creates (`CREATE ...`, `COPY ... TO`, operator/declared
    /// `produces:`), lowercased.
    pub(crate) creates: BTreeSet<String>,
    /// Asset names this step modifies (`INSERT`, `UPDATE`, `DELETE`, `MERGE`, `ALTER`,
    /// `COPY ... FROM`), lowercased.
    pub(crate) changes: BTreeSet<String>,
    /// Asset names this step reads data from (external dependencies) — lowercased,
    /// same reasoning as `produces`.
    pub reads: BTreeSet<String>,
    /// CTE names — step-internal assets visible in lineage but not cross-step dependencies.
    pub internal: BTreeSet<String>,
    /// Asset names this step destroys (DROP operations).
    pub destroys: BTreeSet<String>,
    /// Asset names whose earlier creators (`creates`) this step tracks without
    /// reading row data or producing the table (such as `CREATE [UNIQUE] INDEX`
    /// and a `manage-ddl` `drop_index` linked to a `target` table).
    pub(crate) tracks_creates: BTreeSet<String>,
    /// For every lowercased name in `produces` or `reads`, every RAW (case-preserved,
    /// exactly as declared) spelling that lowercased to it — almost always exactly
    /// one. More than one means two declarations collapsed onto the same graph node
    /// purely by case, which `AssetGraph::validate_no_case_collisions` refuses at
    /// load for BOTH `produces:` and `depends_on:`. That gate is what a manifest
    /// author sees; it does not make this field a singleton by construction — a
    /// caller reaching this map without having gone through `AssetGraph::build` plus
    /// that validation (or a future insertion site the gate does not yet cover) can
    /// still see 2+ entries here, so `produced_artifact_hash` treats that count, not
    /// this doc comment, as the source of truth and refuses to pick one by iteration
    /// order. This is what `produced_artifact_hash` reads bytes from — the lowercased
    /// name is graph identity, never a filesystem path; no amount of scanning a
    /// directory recovers a real file's case once this is thrown away, so it has to
    /// be carried, not reconstructed.
    pub declared_case: BTreeMap<String, BTreeSet<String>>,
    /// For every lowercased name in `produces` or `reads`, what it actually is —
    /// carried from wherever it was declared (SQL introspection already knows a
    /// `COPY … PARTITION_BY` target is a directory; an operator's typed config
    /// already knows `dest:` is a file; only `produces:`/`depends_on:`/`assets:`
    /// entries with no operator or parser to consult fall back to a guess). Never
    /// reconstructed later from the string or the filesystem — this is what
    /// `produced_artifact_hash` reads to decide HOW to hash a produced asset, not
    /// WHETHER to hash it at all.
    pub declared_kind: BTreeMap<String, AssetKind>,
}

impl StepAssets {
    /// Insert `raw` (a name exactly as declared — a SQL-introspected path, an
    /// operator's config value, an explicit `produces:`/`depends_on:` entry, or an
    /// `assets:` override) into `set`, lowercased for graph identity, while recording
    /// `raw` itself in `declared_case` under that same lowercased key and `kind` in
    /// `declared_kind` under the same key. The one path every insertion into
    /// `produces`/`reads` goes through, so the three can never drift apart.
    ///
    /// `declared_kind` keeps the FIRST kind recorded for a given lowered name within
    /// a step (`or_insert`, not overwrite): Phase 1 (SQL introspection) and Phase 1b
    /// (operator config) carry real, source-derived kind; Phase 2/3's declaration
    /// sites have no parser or operator to consult and fall back to a guess
    /// (`default_kind_for_declared_name`). Running phases in that fixed order means
    /// a later guess can never downgrade an earlier, better-informed answer for the
    /// same step.
    fn record(
        set: &mut BTreeSet<String>,
        declared_case: &mut BTreeMap<String, BTreeSet<String>>,
        declared_kind: &mut BTreeMap<String, AssetKind>,
        raw: &str,
        kind: AssetKind,
    ) {
        let lowered = raw.to_lowercase();
        declared_case
            .entry(lowered.clone())
            .or_default()
            .insert(raw.to_string());
        declared_kind.entry(lowered.clone()).or_insert(kind);
        set.insert(lowered);
    }

    fn record_output(&mut self, raw: &str, kind: AssetKind, is_change: bool) {
        let target = if is_change {
            &mut self.changes
        } else {
            &mut self.creates
        };
        Self::record(
            target,
            &mut self.declared_case,
            &mut self.declared_kind,
            raw,
            kind,
        );
        self.produces.insert(raw.to_lowercase());
    }

    fn record_created(&mut self, raw: &str, kind: AssetKind) {
        self.record_output(raw, kind, false);
    }

    fn record_changed(&mut self, raw: &str, kind: AssetKind) {
        self.record_output(raw, kind, true);
    }
}

/// The asset graph together with the per-step SQL readings computed while building it.
pub(crate) struct BuiltAssetGraph {
    pub(crate) graph: AssetGraph,
    pub(crate) sql_steps: BTreeMap<String, introspect::StepSql>,
}

/// The complete asset graph for a pipeline.
#[derive(Debug)]
pub struct AssetGraph {
    /// Per-step asset information, keyed by step name.
    pub steps: BTreeMap<String, StepAssets>,
    /// Declared order of steps in the manifest, used to propagate staleness
    /// from producers to later steps that change or destroy the same table.
    pub(crate) step_order: Vec<String>,
    /// Warnings generated during graph construction (e.g. parse failures).
    pub warnings: Vec<String>,
    /// Each SQL step a DuckDB 2 answered for with an answer arc could not read, which
    /// sqlparser-rs read instead: `arc run` refuses it, and any other command warns.
    pub unreadable: Vec<UnreadableStep>,
}

/// A SQL step DuckDB's answer could not be read for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableStep {
    pub step: String,
    pub file: String,
    /// DuckDB's answer, and why it could not be read.
    pub reason: String,
}

impl UnreadableStep {
    /// The warning a command that reads the graph without running it prints.
    pub fn warning(&self) -> String {
        introspect::unreadable_warning(&self.step, &self.file, &self.reason)
    }

    /// The refusal `arc run` gives.
    pub fn refusal(&self) -> String {
        introspect::unreadable_refusal(&self.step, &self.file, &self.reason)
    }
}

impl AssetGraph {
    /// Build the asset graph from a manifest.
    ///
    /// For each step:
    /// 1. If it's a SQL step, parse the SQL file to discover assets
    /// 2. If it has explicit produces/depends_on, add those
    /// 3. Apply any overrides from the top-level assets: section
    ///
    /// `manifest_dir` is the directory containing arcform.yaml, used to
    /// resolve relative SQL file paths.
    pub fn build(manifest: &Manifest, manifest_dir: &Path) -> Self {
        Self::build_with_sql(manifest, manifest_dir, None).graph
    }

    /// Build the asset graph and retain each SQL step's introspection reading, using
    /// `duckdb` when given instead of `ARC_DUCKDB_BIN`/PATH.
    pub(crate) fn build_with_sql(
        manifest: &Manifest,
        manifest_dir: &Path,
        duckdb: Option<&Path>,
    ) -> BuiltAssetGraph {
        let mut graph = AssetGraph {
            steps: BTreeMap::new(),
            step_order: manifest.steps.iter().map(|s| s.name.clone()).collect(),
            warnings: Vec::new(),
            unreadable: Vec::new(),
        };
        let mut sql_steps = BTreeMap::new();

        // Map declared top-level `inputs:` paths (normalised and lowercased) to their
        // declared `AssetKind` so external input directories without a trailing slash keep
        // `Directory` kind in `StepAssets::declared_kind`.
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

        // Each (step, table function) pair where a SQL step calls a function with
        // arguments arc does not read — warned about after Phase 3, once everything the
        // step declares is known.
        let mut unread_calls: Vec<(&str, String)> = Vec::new();

        // Phase 1 & 2: Infer from SQL + merge declared fields.
        for step in &manifest.steps {
            let mut step_assets = StepAssets::default();

            // Phase 1: SQL introspection. Already case-preserved — a path embedded
            // in SQL text (e.g. `read_csv('build/ncen/2026q2/REGISTRANT.tsv')`) is
            // captured verbatim by the parser, never lowercased here, so its graph
            // node IS its real on-disk spelling; `record` still runs so
            // `declared_case` holds a uniform entry regardless of provenance.
            if let Some(sql_path) = step.sql_file() {
                let full_path = manifest_dir.join(sql_path);
                match std::fs::read_to_string(&full_path) {
                    Ok(sql_content) => {
                        let step_sql = introspect::read_sql_for_engine_with(
                            &sql_content,
                            &manifest.engine,
                            duckdb,
                        );
                        if let Some(reason) = &step_sql.unreadable {
                            graph.unreadable.push(UnreadableStep {
                                step: step.name.clone(),
                                file: sql_path.to_string(),
                                reason: reason.clone(),
                            });
                        }
                        // A statement no reader could read reads nothing, and says so.
                        for unread in &step_sql.unread {
                            graph
                                .warnings
                                .push(introspect::unread_warning(&step.name, sql_path, unread));
                        }
                        let sql_assets = step_sql.merged();
                        for asset in &sql_assets.creates {
                            let kind = sql_assets
                                .kinds
                                .get(asset)
                                .copied()
                                .unwrap_or(AssetKind::Table);
                            step_assets.record_created(asset, kind);
                        }
                        for asset in &sql_assets.changes {
                            let kind = sql_assets
                                .kinds
                                .get(asset)
                                .copied()
                                .unwrap_or(AssetKind::Table);
                            step_assets.record_changed(asset, kind);
                        }
                        for asset in &sql_assets.inputs {
                            // The tables a run's checks and measures read of arc's own
                            // are not graph assets: a step cannot make them.
                            if (step.is_check() || step.is_measure())
                                && crate::check::is_reserved_table(asset)
                            {
                                continue;
                            }
                            let base_kind = sql_assets
                                .kinds
                                .get(asset)
                                .copied()
                                .unwrap_or(AssetKind::Table);
                            let kind = resolve_read_kind(asset, base_kind);
                            StepAssets::record(
                                &mut step_assets.reads,
                                &mut step_assets.declared_case,
                                &mut step_assets.declared_kind,
                                asset,
                                kind,
                            );
                        }
                        step_assets.internal.extend(sql_assets.internal);
                        step_assets.destroys.extend(sql_assets.destroys);
                        step_assets.tracks_creates.extend(sql_assets.tracks_creates);
                        if let Some(target) =
                            crate::record::manage_ddl_drop_index_target(&sql_content)
                        {
                            step_assets.tracks_creates.insert(target.to_lowercase());
                        }
                        unread_calls.extend(
                            sql_assets
                                .unread_table_functions
                                .into_iter()
                                .map(|function| (step.name.as_str(), function)),
                        );
                        sql_steps.insert(step.name.clone(), step_sql);
                    }
                    Err(e) => {
                        // File read errors are not asset graph errors — the
                        // runner will catch missing files during execution.
                        graph.warnings.push(format!(
                            "could not read {}: {} — treating as opaque step",
                            sql_path, e
                        ));
                    }
                }
            }

            // Phase 1b: Operator asset declaration. An `op:` step declares its
            // reads/produces from its typed config, so lineage + stale-propagation hold
            // at its boundary exactly as SQL introspection does — no manual depends_on.
            if let Some(ref op_ref) = step.op {
                match crate::operator::assets_for(op_ref, step.with.as_ref()) {
                    Ok(op_assets) => {
                        for asset in &op_assets.produces {
                            let kind = op_assets
                                .kinds
                                .get(asset)
                                .copied()
                                .unwrap_or_else(|| default_kind_for_declared_name(asset));
                            step_assets.record_created(asset, kind);
                        }
                        for asset in &op_assets.reads {
                            let base_kind = op_assets
                                .kinds
                                .get(asset)
                                .copied()
                                .unwrap_or_else(|| default_kind_for_declared_name(asset));
                            let kind = resolve_read_kind(asset, base_kind);
                            StepAssets::record(
                                &mut step_assets.reads,
                                &mut step_assets.declared_case,
                                &mut step_assets.declared_kind,
                                asset,
                                kind,
                            );
                        }
                    }
                    Err(e) => {
                        // Manifest validation already rejects bad op steps; this is
                        // defensive (treat as opaque rather than panic).
                        graph.warnings.push(format!(
                            "operator step '{}': {} — treating as opaque",
                            step.name, e
                        ));
                    }
                }
            }

            // Phase 2: Explicit declarations (primarily for command steps). Both
            // sides take the same default — see `default_kind_for_declared_name`
            // for what a separator-free `produces:` token costs and why that cost
            // is the one taken.
            for asset in &step.produces {
                step_assets.record_created(asset, default_kind_for_declared_name(asset));
            }
            for asset in &step.depends_on {
                StepAssets::record(
                    &mut step_assets.reads,
                    &mut step_assets.declared_case,
                    &mut step_assets.declared_kind,
                    asset,
                    resolve_read_kind(asset, default_kind_for_declared_name(asset)),
                );
            }

            graph.steps.insert(step.name.clone(), step_assets);
        }

        // Phase 3: Apply overrides from the top-level assets: section.
        for (asset_name, override_entry) in &manifest.assets {
            if let Some(step_assets) = graph.steps.get_mut(&override_entry.produced_by) {
                // Override: ensure this step produces the asset.
                step_assets.record_created(asset_name, default_kind_for_declared_name(asset_name));

                // Add override dependencies as reads for the producing step.
                for dep in &override_entry.depends_on {
                    StepAssets::record(
                        &mut step_assets.reads,
                        &mut step_assets.declared_case,
                        &mut step_assets.declared_kind,
                        dep,
                        resolve_read_kind(dep, default_kind_for_declared_name(dep)),
                    );
                }
            } else {
                graph.warnings.push(format!(
                    "asset '{}' references step '{}' which does not exist",
                    asset_name, override_entry.produced_by
                ));
            }
        }

        // A table function called with a string or a quoted identifier records no input
        // (see `SqlAssets::unread_table_functions`), so arc cannot tell what the step
        // reads or writes. It asks for a declaration rather than inferring one: which
        // arguments are tables is the function's signature, and arc does not carry
        // extension signatures. A step that declares anything — `depends_on:`,
        // `produces:`, or a top-level `assets:` entry it produces — has answered.
        for (step_name, function) in unread_calls {
            let declares = manifest
                .steps
                .iter()
                .find(|step| step.name == step_name)
                .is_some_and(|step| !step.depends_on.is_empty() || !step.produces.is_empty())
                || manifest
                    .assets
                    .values()
                    .any(|entry| entry.produced_by == step_name);
            if !declares {
                graph.warnings.push(format!(
                    "step '{step_name}' calls the table function '{function}', whose arguments arc does not read, \
                     so what the step reads and writes is unknown — `depends_on:` and `produces:` declare what the step reads and writes"
                ));
            }
        }

        BuiltAssetGraph { graph, sql_steps }
    }

    /// Refuse a manifest where two declarations collapse onto the same graph node
    /// purely because they differ only by case, **and there is no single producer to
    /// arbitrate between them**. `asset.rs`'s lowercasing is what makes that collapse
    /// happen at all (needed so a case-insensitive DuckDB table lands on one node).
    ///
    /// **Exempt: a step's `produces:` and another step's `depends_on:` naming the
    /// same asset with different case.** That is the ordinary shape of a
    /// producer→consumer edge, not a collision — the real edgar_gleif manifest has
    /// exactly this, eight times over (`archive_extract` preserves `REGISTRANT.tsv`'s
    /// real case in each quarter's `produces:`; `load`'s hand-written `depends_on:`
    /// spells all eight lowercase), and refusing it would make the gate reject the
    /// flagship manifest it exists to protect. The exemption is keyed on the ASSET,
    /// not the step: any number of readers, in any steps, may spell it however they
    /// like as long as exactly one producer spelling exists, because
    /// `produced_artifact_hash` never consults a reader's own spelling for an asset
    /// something else produces in the first place (`all_produced` filters it out
    /// before `declared_case` is ever reached for it; propagation carries the
    /// staleness instead) — so a reader's case variance was never going to be read
    /// from disk under its own name regardless of what this gate decided.
    ///
    /// **Refused: two or more DISTINCT producer spellings** (`build/Report.csv` and
    /// `build/report.csv` each declared as `produces:` — probe2's shape) — **or two
    /// or more distinct spellings with no producer at all** (two `depends_on:`
    /// entries and nothing that creates either file — an external input's declared
    /// case is the only identity it has, so disagreement there is exactly as real as
    /// disagreement between producers). This is a manifest defect independent of
    /// anything happening on disk, caught here at load rather than left for a
    /// staleness check to discover only once both files are already written.
    ///
    /// It is a complement to, not a replacement for, `produced_artifact_hash`'s own
    /// read-time refusal to pick a raw spelling by iteration order — that refusal is
    /// the backstop for a `declared_case` entry this gate did not (or could not yet)
    /// inspect; it is not covering a *different kind* of collision. Nothing here
    /// inspects the filesystem, so a coincidental, undeclared file sharing a
    /// case-folded name with something real is not this gate's concern — no
    /// declaration collides with it, and `produced_artifact_hash` never looks it up
    /// at all.
    pub fn validate_no_case_collisions(&self) -> Result<()> {
        // (kind, step, raw), grouped by lowered name — kind labels the error with the
        // manifest key a reader would actually go fix, since a `produces:` and a
        // `depends_on:` entry can collide with each other, not just with their own kind.
        let mut by_lowered: BTreeMap<&str, BTreeSet<(&str, &str, &str)>> = BTreeMap::new();
        for (step_name, assets) in &self.steps {
            for (kind, names) in [
                ("produces:", &assets.produces),
                ("depends_on:", &assets.reads),
            ] {
                for lowered in names {
                    let Some(raws) = assets.declared_case.get(lowered) else {
                        continue;
                    };
                    for raw in raws {
                        by_lowered.entry(lowered.as_str()).or_default().insert((
                            kind,
                            step_name.as_str(),
                            raw.as_str(),
                        ));
                    }
                }
            }
        }

        for (lowered, entries) in &by_lowered {
            // A SINGLE producer spelling makes any number of differently-cased
            // READERS harmless, regardless of which step reads them — this is not a
            // narrower "same step" exemption, because the shape it exists for is
            // cross-step: the real edgar_gleif manifest has `archive_extract`
            // preserve `REGISTRANT.tsv`'s real case in `extract_ncen_2025q3`'s
            // `produces:`, while `load`'s hand-written `depends_on:` spells the same
            // file lowercase eight times over (four quarters × two members). That is
            // one asset referenced twice, not two assets colliding — and
            // `produced_artifact_hash` already treats it that way structurally: a
            // reader's own `reads` entry for an asset something else produces is
            // filtered out by `all_produced` before `declared_case` is ever
            // consulted for it (propagation carries the staleness instead), so the
            // reader's spelling was never going to be read from disk under its own
            // name regardless of what this gate decided.
            let produces_raw: BTreeSet<&str> = entries
                .iter()
                .filter(|(kind, _, _)| *kind == "produces:")
                .map(|(_, _, raw)| *raw)
                .collect();
            if produces_raw.len() == 1 {
                continue;
            }

            // Otherwise: two or more PRODUCER spellings disagree (the genuine
            // collision this gate exists for), or nothing produces this asset at all
            // and two or more READERS disagree with no producer to arbitrate between
            // them — an external input's own case is then the only identity it has,
            // so ambiguity there is exactly as real as ambiguity between producers.
            let distinct_raw: BTreeSet<&str> = entries.iter().map(|(_, _, raw)| *raw).collect();
            if distinct_raw.len() > 1 {
                let detail: Vec<String> = entries
                    .iter()
                    .map(|(kind, step, raw)| format!("'{raw}' ({kind} step '{step}')"))
                    .collect();
                return Err(Error::ManifestValidation(format!(
                    "case collision — {} all collapse to the same asset '{}' by case alone; rename one so the spellings are genuinely distinct, or declare it once",
                    detail.join(", "),
                    lowered
                )));
            }
        }

        Ok(())
    }

    /// Validate that the declared step order is consistent with the
    /// dependency graph.
    ///
    /// For each step, check that every asset it reads has been produced
    /// by a step that runs before it in the declared order.
    ///
    /// Returns `Ok(())` if ordering is valid, or the first dependency
    /// violation found.
    pub fn validate_order(&self, step_order: &[String]) -> Result<()> {
        // Build a set of assets produced so far, tracking which step
        // produced each one.
        let mut produced: HashMap<String, String> = HashMap::new();

        for step_name in step_order {
            let Some(step_assets) = self.steps.get(step_name) else {
                continue;
            };

            // Check: does this step read or track any asset that hasn't been produced yet?
            for read_asset in step_assets.reads.iter().chain(&step_assets.tracks_creates) {
                // Skip self-references: a step that reads and writes the same
                // table (e.g. INSERT INTO t SELECT * FROM t) is a self-contained
                // operation, not a cross-step dependency violation.
                if step_assets.produces.contains(read_asset) {
                    continue;
                }

                // Skip assets not in our graph (external tables, CTEs, etc.)
                let is_produced_by_any_step = step_order.iter().any(|s| {
                    self.steps
                        .get(s)
                        .is_some_and(|sa| sa.produces.contains(read_asset))
                });

                if is_produced_by_any_step && !produced.contains_key(read_asset) {
                    // This asset IS produced by a step in the pipeline,
                    // but that step hasn't run yet — ordering violation.
                    let producer = step_order
                        .iter()
                        .find(|s| {
                            self.steps
                                .get(*s)
                                .is_some_and(|sa| sa.produces.contains(read_asset))
                        })
                        .unwrap();

                    return Err(Error::DependencyOrder {
                        reader: step_name.clone(),
                        asset: read_asset.clone(),
                        producer: producer.clone(),
                    });
                }
            }

            // Record all assets this step produces.
            for produced_asset in &step_assets.produces {
                produced.insert(produced_asset.clone(), step_name.clone());
            }
        }

        Ok(())
    }

    /// Compute the transitive set of downstream steps affected when the
    /// given steps are stale. A step is downstream if it reads an asset
    /// produced by an affected step (directly or transitively), or if it
    /// appears later in `step_order` and changes, destroys, or tracks
    /// (`tracks_creates`) an asset that an earlier affected step creates or
    /// rebuilds (`creates`). In-place mutators (`changes` only) do not
    /// propagate through that second rule to later mutators or index steps.
    ///
    /// Returns step names in arbitrary order (callers should not rely on ordering).
    pub fn downstream_steps(&self, stale_steps: &[String]) -> Vec<String> {
        let mut affected: std::collections::HashSet<String> = stale_steps.iter().cloned().collect();
        let index_of: HashMap<&str, usize> = self
            .step_order
            .iter()
            .enumerate()
            .map(|(i, name)| (name.as_str(), i))
            .collect();
        let mut changed = true;

        // Iterate until no new steps are added (fixed-point).
        while changed {
            changed = false;
            for (step_name, step_assets) in &self.steps {
                if affected.contains(step_name) {
                    continue;
                }
                // Check if this step reads any asset produced by an affected step.
                let reads_affected = step_assets.reads.iter().any(|read_asset| {
                    affected.iter().any(|s| {
                        self.steps
                            .get(s)
                            .is_some_and(|sa| sa.produces.contains(read_asset))
                    })
                });
                // Or if it runs later and mutates, destroys, or tracks an asset created/rebuilt by an earlier affected step.
                let mutates_earlier_affected =
                    index_of.get(step_name.as_str()).is_some_and(|&step_pos| {
                        step_assets
                            .changes
                            .iter()
                            .chain(&step_assets.destroys)
                            .chain(&step_assets.tracks_creates)
                            .any(|mutated| {
                                affected.iter().any(|s| {
                                    index_of.get(s.as_str()).is_some_and(|&p| p < step_pos)
                                        && self
                                            .steps
                                            .get(s)
                                            .is_some_and(|sa| sa.creates.contains(mutated))
                                })
                            })
                    });
                if reads_affected || mutates_earlier_affected {
                    affected.insert(step_name.clone());
                    changed = true;
                }
            }
        }

        // Remove the original stale steps — return only newly-affected downstream steps.
        for s in stale_steps {
            affected.remove(s);
        }

        affected.into_iter().collect()
    }

    /// The given assets plus every asset any producer of one of them reads, to a fixed
    /// point: everything the given assets are built from. Names are lowercased, as the
    /// graph's are.
    pub fn upstream_assets(&self, assets: &BTreeSet<String>) -> BTreeSet<String> {
        let mut found = assets.clone();
        let mut changed = true;
        while changed {
            changed = false;
            for step_assets in self.steps.values() {
                if step_assets.produces.iter().any(|a| found.contains(a)) {
                    for read in &step_assets.reads {
                        changed |= found.insert(read.clone());
                    }
                }
            }
        }
        found
    }

    /// Check if this graph has any asset information worth validating.
    /// Returns false if no steps have any known assets (pure v0.1 manifest).
    pub fn has_assets(&self) -> bool {
        self.steps
            .values()
            .any(|sa| !sa.produces.is_empty() || !sa.reads.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{AssetOverride, Manifest, Step};
    use std::fs;

    /// Helper: create a SQL step.
    fn sql_step(name: &str, sql: &str) -> Step {
        Step {
            name: name.to_string(),
            sql: Some(sql.to_string()),
            description: None,
            command: None,
            produces: vec![],
            depends_on: vec![],
            preconditions: vec![],
            op: None,
            with: None,
            output: None,
            retry: None,
            timeout_sec: None,
            check: None,
            measure: None,
            risk: None,
            severity: None,
        }
    }

    /// Helper: create a command step with asset declarations.
    fn cmd_step_with_assets(
        name: &str,
        command: &str,
        produces: Vec<&str>,
        depends_on: Vec<&str>,
    ) -> Step {
        Step {
            name: name.to_string(),
            sql: None,
            description: None,
            command: Some(command.to_string()),
            produces: produces.into_iter().map(String::from).collect(),
            depends_on: depends_on.into_iter().map(String::from).collect(),
            preconditions: vec![],
            op: None,
            with: None,
            output: None,
            retry: None,
            timeout_sec: None,
            check: None,
            measure: None,
            risk: None,
            severity: None,
        }
    }

    /// Helper: create a bare command step (no assets).
    fn cmd_step(name: &str, command: &str) -> Step {
        Step {
            name: name.to_string(),
            sql: None,
            description: None,
            command: Some(command.to_string()),
            produces: vec![],
            depends_on: vec![],
            preconditions: vec![],
            op: None,
            with: None,
            output: None,
            retry: None,
            timeout_sec: None,
            check: None,
            measure: None,
            risk: None,
            severity: None,
        }
    }

    /// Helper: create an `op:` step with a typed `with:` config.
    fn op_step(name: &str, op_ref: &str, with: serde_yaml::Value) -> Step {
        Step {
            name: name.to_string(),
            sql: None,
            description: None,
            command: None,
            produces: vec![],
            depends_on: vec![],
            preconditions: vec![],
            op: Some(op_ref.to_string()),
            with: Some(with),
            output: None,
            retry: None,
            timeout_sec: None,
            check: None,
            measure: None,
            risk: None,
            severity: None,
        }
    }

    /// Helper: set up a project directory with SQL files and build the graph.
    fn build_graph(
        dir: &Path,
        steps: Vec<Step>,
        assets: HashMap<String, AssetOverride>,
        sql_files: &[(&str, &str)],
    ) -> AssetGraph {
        build_graph_for_engine("duckdb", dir, steps, assets, sql_files)
    }

    /// [`build_graph`] for a manifest whose `engine:` is `engine`.
    fn build_graph_for_engine(
        engine: &str,
        dir: &Path,
        steps: Vec<Step>,
        assets: HashMap<String, AssetOverride>,
        sql_files: &[(&str, &str)],
    ) -> AssetGraph {
        for (path, content) in sql_files {
            let full = dir.join(path);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(full, content).unwrap();
        }

        let manifest = Manifest {
            name: "test".to_string(),
            engine: engine.to_string(),
            engine_version: None,
            extensions: Default::default(),
            packs: Default::default(),
            db: None,
            params: indexmap::IndexMap::new(),
            inputs: indexmap::IndexMap::new(),
            dotenv: Vec::new(),
            timeout_sec: None,
            defaults: None,
            hooks: crate::manifest::Hooks::default(),
            steps,
            assets,
            outputs: Vec::new(),
            measure_history: Default::default(),
            check_samples: true,
            notify: None,
            targets: Default::default(),
            selected_target: None,
        };

        AssetGraph::build(&manifest, dir)
    }

    // A Protocol of another engine is read in that engine's dialect, by sqlparser-rs alone:
    // DuckDB is not asked, and the graph still joins the steps on what they read and produce.
    #[test]
    fn a_non_duckdb_manifest_is_read_in_its_engines_dialect_without_duckdb() {
        let dir = tempfile::tempdir().unwrap();
        let graph = introspect::test_reading::with(
            |_| panic!("a step of another engine must not be read by DuckDB"),
            || {
                build_graph_for_engine(
                    "postgres",
                    dir.path(),
                    vec![
                        sql_step("latest", "models/latest.sql"),
                        sql_step("paths", "models/paths.sql"),
                    ],
                    HashMap::new(),
                    &[
                        (
                            "models/latest.sql",
                            "CREATE TABLE latest AS\n\
                             SELECT DISTINCT ON (k) k, v::text FROM raw_events;\n",
                        ),
                        (
                            "models/paths.sql",
                            "CREATE TABLE paths AS\n\
                             SELECT data\n#>> '{a,b}' AS p FROM latest;\n",
                        ),
                    ],
                )
            },
        );

        assert!(graph.unreadable.is_empty(), "{:?}", graph.unreadable);
        assert_eq!(
            graph.steps["latest"].produces,
            BTreeSet::from(["latest".to_string()])
        );
        assert_eq!(
            graph.steps["latest"].reads,
            BTreeSet::from(["raw_events".to_string()])
        );
        assert_eq!(
            graph.steps["paths"].produces,
            BTreeSet::from(["paths".to_string()])
        );
        assert_eq!(
            graph.steps["paths"].reads,
            BTreeSet::from(["latest".to_string()])
        );
    }

    // The tables arc keeps its measures in are not graph assets for a check or a measure,
    // but a plain SQL step that reads one still reads it.
    #[test]
    fn a_checks_and_measures_reads_leave_out_arcs_own_tables() {
        let dir = tempfile::tempdir().unwrap();
        let mut check = sql_step("c", "");
        check.sql = None;
        check.check = Some("checks/c.sql".to_string());
        let mut measure = sql_step("m", "");
        measure.sql = None;
        measure.measure = Some("measures/m.sql".to_string());
        let plain = sql_step("p", "models/p.sql");
        let graph = build_graph(
            dir.path(),
            vec![check, measure, plain],
            HashMap::new(),
            &[
                ("checks/c.sql", "SELECT * FROM measures JOIN t ON true;"),
                (
                    "measures/m.sql",
                    "SELECT * FROM measure_history JOIN t ON true;",
                ),
                ("models/p.sql", "SELECT * FROM measures JOIN t ON true;"),
            ],
        );

        let c = &graph.steps["c"].reads;
        assert!(c.contains("t") && !c.contains("measures"), "{c:?}");
        let m = &graph.steps["m"].reads;
        assert!(m.contains("t") && !m.contains("measure_history"), "{m:?}");
        let p = &graph.steps["p"].reads;
        assert!(p.contains("t") && p.contains("measures"), "{p:?}");
    }

    // SQL steps auto-discover produced assets.
    #[test]
    fn test_sql_discovers_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![sql_step("load", "models/load.sql")],
            HashMap::new(),
            &[(
                "models/load.sql",
                "CREATE TABLE customers (id INT, name TEXT);",
            )],
        );

        let step = graph.steps.get("load").unwrap();
        assert!(step.produces.contains("customers"));
        assert!(graph.warnings.is_empty());
        // A bare CREATE TABLE target carries Table, not guessed from the name later.
        assert_eq!(step.declared_kind.get("customers"), Some(&AssetKind::Table));
    }

    // SQL introspection's kind survives into `declared_kind` end to end — a
    // `COPY … PARTITION_BY` target is a directory by the time it reaches the graph,
    // not by the time something later stats the filesystem.
    #[test]
    fn test_sql_copy_partition_by_kind_reaches_declared_kind() {
        // A `COPY`'s options are DuckDB's to parse: read from its recorded answers.
        use crate::introspect::test_reading;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_reading::with(test_reading::recorded, || {
            build_graph(
                dir.path(),
                vec![sql_step("export", "models/export.sql")],
                HashMap::new(),
                &[(
                    "models/export.sql",
                    "COPY orders TO 'build/orders' (FORMAT parquet, PARTITION_BY (year));",
                )],
            )
        });

        let step = graph.steps.get("export").unwrap();
        assert!(step.produces.contains("build/orders"));
        assert_eq!(
            step.declared_kind.get("build/orders"),
            Some(&AssetKind::Directory)
        );
    }

    // An operator's typed config carries kind into the graph exactly as SQL
    // introspection does — `archive_extract`'s pattern-only `dest:` lands as a
    // Directory, not guessed later from whether the path has a `/` in it.
    #[test]
    fn test_op_declared_kind_reaches_declared_kind() {
        let dir = tempfile::tempdir().unwrap();
        let with: serde_yaml::Value =
            serde_yaml::from_str("archive: build/in.zip\npattern: '\\.tsv$'\ndest: build/out")
                .unwrap();
        let graph = build_graph(
            dir.path(),
            vec![op_step("extract", "archive_extract", with)],
            HashMap::new(),
            &[],
        );

        let step = graph.steps.get("extract").unwrap();
        assert!(step.produces.contains("build/out"));
        assert_eq!(
            step.declared_kind.get("build/out"),
            Some(&AssetKind::Directory)
        );
        assert_eq!(
            step.declared_kind.get("build/in.zip"),
            Some(&AssetKind::File)
        );
    }

    // An explicit `produces:` entry with no operator or parser to consult falls
    // back to `default_kind_for_declared_name`: File, unless it's a glob.
    #[test]
    fn test_explicit_produces_falls_back_to_default_kind() {
        let dir = tempfile::tempdir().unwrap();
        let mut step = cmd_step("build", "make build");
        step.produces = vec!["build/out.bin".to_string(), "build/*.tmp".to_string()];
        let graph = build_graph(dir.path(), vec![step], HashMap::new(), &[]);

        let sa = graph.steps.get("build").unwrap();
        assert_eq!(
            sa.declared_kind.get("build/out.bin"),
            Some(&AssetKind::File)
        );
        assert_eq!(
            sa.declared_kind.get("build/*.tmp"),
            Some(&AssetKind::Pattern)
        );
    }

    // SQL steps auto-discover consumed assets.
    #[test]
    fn test_sql_discovers_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![sql_step("summary", "models/summary.sql")],
            HashMap::new(),
            &[(
                "models/summary.sql",
                "CREATE TABLE summary AS SELECT count(*) FROM customers JOIN orders ON customers.id = orders.cid;",
            )],
        );

        let step = graph.steps.get("summary").unwrap();
        assert!(step.produces.contains("summary"));
        assert!(step.reads.contains("customers"));
        assert!(step.reads.contains("orders"));
    }

    // INSERT INTO is recognised as an output.
    #[test]
    fn test_insert_into_output() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![sql_step("append", "models/append.sql")],
            HashMap::new(),
            &[(
                "models/append.sql",
                "INSERT INTO summary SELECT count(*) FROM customers;",
            )],
        );

        let step = graph.steps.get("append").unwrap();
        assert!(step.produces.contains("summary"));
        assert!(step.reads.contains("customers"));
    }

    // Command steps with produces/depends_on are included in graph.
    #[test]
    fn test_command_step_declared_assets() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![cmd_step_with_assets(
                "export",
                "duckdb db -c \"COPY ...\"",
                vec!["customers_csv"],
                vec!["customers"],
            )],
            HashMap::new(),
            &[],
        );

        let step = graph.steps.get("export").unwrap();
        assert!(step.produces.contains("customers_csv"));
        assert!(step.reads.contains("customers"));
    }

    // Top-level assets: section overrides inferred graph.
    #[test]
    fn test_override_adds_dependency() {
        let dir = tempfile::tempdir().unwrap();
        let mut assets = HashMap::new();
        assets.insert(
            "customers".to_string(),
            AssetOverride {
                produced_by: "load".to_string(),
                depends_on: vec!["raw_data".to_string(), "lookups".to_string()],
            },
        );

        let graph = build_graph(
            dir.path(),
            vec![sql_step("load", "models/load.sql")],
            assets,
            &[("models/load.sql", "CREATE TABLE customers (id INT);")],
        );

        let step = graph.steps.get("load").unwrap();
        assert!(step.produces.contains("customers"));
        // Override added these dependencies.
        assert!(step.reads.contains("raw_data"));
        assert!(step.reads.contains("lookups"));
    }

    // Dependency order violation is detected.
    #[test]
    fn test_dependency_order_violation() {
        let dir = tempfile::tempdir().unwrap();
        // Step order: summary runs BEFORE load-customers.
        // summary reads from customers, which load-customers creates.
        let graph = build_graph(
            dir.path(),
            vec![
                sql_step("summary", "models/summary.sql"),
                sql_step("load-customers", "models/load.sql"),
            ],
            HashMap::new(),
            &[
                (
                    "models/summary.sql",
                    "CREATE TABLE summary AS SELECT count(*) FROM customers;",
                ),
                (
                    "models/load.sql",
                    "CREATE TABLE customers (id INT, name TEXT);",
                ),
            ],
        );

        let step_order: Vec<String> = vec!["summary".into(), "load-customers".into()];
        let err = graph.validate_order(&step_order).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("summary"), "should name reader: {msg}");
        assert!(msg.contains("customers"), "should name asset: {msg}");
        assert!(
            msg.contains("load-customers"),
            "should name producer: {msg}"
        );
    }

    // A table function called with quoted identifiers records no input under its own
    // name, and the step is asked — once, naming the step and the function — for a
    // `depends_on:` and a `produces:`.
    #[test]
    fn test_unread_table_function_warns_once_naming_step_and_function() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![sql_step("train", "models/train.sql")],
            HashMap::new(),
            &[(
                "models/train.sql",
                // Two statements call the same function: still one warning.
                r#"CREATE TABLE fitted AS SELECT * FROM mlpack_random_forest_train("X", "Y", "params", "model");
                   CREATE TABLE refit AS SELECT * FROM mlpack_random_forest_train("X2", "Y", "params", "model");"#,
            )],
        );

        let step = graph.steps.get("train").unwrap();
        assert!(!step.reads.contains("mlpack_random_forest_train"));
        assert!(step.reads.is_empty(), "reads: {:?}", step.reads);
        assert!(step.produces.contains("fitted") && step.produces.contains("refit"));
        assert_eq!(graph.warnings.len(), 1, "warnings: {:?}", graph.warnings);
        let warning = &graph.warnings[0];
        assert!(
            warning.contains("step 'train'"),
            "names the step: {warning}"
        );
        assert!(
            warning.contains("'mlpack_random_forest_train'"),
            "names the function: {warning}"
        );
        assert!(
            warning
                .contains("`depends_on:` and `produces:` declare what the step reads and writes"),
            "asks for the declarations: {warning}"
        );
    }

    // With `depends_on:` and `produces:` declared, the step reads what it declared,
    // produces what it declared and what the SQL creates, and there is no warning.
    #[test]
    fn test_unread_table_function_with_declarations_reads_them_and_does_not_warn() {
        let dir = tempfile::tempdir().unwrap();
        let mut step = sql_step("train", "models/train.sql");
        step.depends_on = vec!["x".into(), "y".into(), "params".into()];
        step.produces = vec!["model".into()];
        let graph = build_graph(
            dir.path(),
            vec![step],
            HashMap::new(),
            &[(
                "models/train.sql",
                r#"CREATE TABLE fitted AS SELECT * FROM mlpack_random_forest_train("X", "Y", "params", "model");"#,
            )],
        );

        let step = graph.steps.get("train").unwrap();
        let reads: Vec<&str> = step.reads.iter().map(String::as_str).collect();
        assert_eq!(reads, ["params", "x", "y"]);
        let produces: Vec<&str> = step.produces.iter().map(String::as_str).collect();
        assert_eq!(produces, ["fitted", "model"]);
        assert!(graph.warnings.is_empty(), "warnings: {:?}", graph.warnings);
    }

    // Declaring one of the two, or an `assets:` entry the step produces, is an answer
    // too: arc asks, and does not keep asking once the step has been told anything.
    #[test]
    fn test_unread_table_function_with_any_declaration_does_not_warn() {
        let sql = r#"CREATE TABLE fitted AS SELECT * FROM mlpack_random_forest_train("X", "Y", "params", "model");"#;
        let mut depends_only = sql_step("train", "models/train.sql");
        depends_only.depends_on = vec!["x".into()];
        let mut produces_only = sql_step("train", "models/train.sql");
        produces_only.produces = vec!["model".into()];
        let by_assets_entry = sql_step("train", "models/train.sql");

        for (label, step, assets) in [
            ("depends_on only", depends_only, HashMap::new()),
            ("produces only", produces_only, HashMap::new()),
            (
                "assets: entry",
                by_assets_entry,
                HashMap::from([(
                    "model".to_string(),
                    AssetOverride {
                        produced_by: "train".to_string(),
                        depends_on: vec![],
                    },
                )]),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let graph = build_graph(dir.path(), vec![step], assets, &[("models/train.sql", sql)]);
            assert!(
                graph.warnings.is_empty(),
                "{label}: warnings {:?}",
                graph.warnings
            );
        }
    }

    // The declaration that silences the warning is the step's own: an `assets:` entry
    // another step produces, and a declaration on another step, leave this one asked.
    #[test]
    fn test_unread_table_function_warning_is_not_silenced_by_another_steps_declaration() {
        let dir = tempfile::tempdir().unwrap();
        let mut other = sql_step("other", "models/other.sql");
        other.produces = vec!["model".into()];
        other.depends_on = vec!["x".into()];
        let graph = build_graph(
            dir.path(),
            vec![other, sql_step("train", "models/train.sql")],
            HashMap::from([(
                "elsewhere".to_string(),
                AssetOverride {
                    produced_by: "other".to_string(),
                    depends_on: vec![],
                },
            )]),
            &[
                ("models/other.sql", "CREATE TABLE t AS SELECT 1;"),
                (
                    "models/train.sql",
                    r#"CREATE TABLE fitted AS SELECT * FROM mlpack_random_forest_train("X", "Y", "params", "model");"#,
                ),
            ],
        );

        assert_eq!(graph.warnings.len(), 1, "warnings: {:?}", graph.warnings);
        assert!(graph.warnings[0].contains("step 'train'"));
    }

    // Valid order passes validation.
    #[test]
    fn test_valid_order_passes() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![
                sql_step("load-customers", "models/load.sql"),
                sql_step("summary", "models/summary.sql"),
            ],
            HashMap::new(),
            &[
                (
                    "models/load.sql",
                    "CREATE TABLE customers (id INT, name TEXT);",
                ),
                (
                    "models/summary.sql",
                    "CREATE TABLE summary AS SELECT count(*) FROM customers;",
                ),
            ],
        );

        let step_order: Vec<String> = vec!["load-customers".into(), "summary".into()];
        graph.validate_order(&step_order).unwrap();
    }

    // The graph's own tests read with sqlparser-rs; these read DuckDB v2.0.1's parse, from
    // its recorded answers, as `arc run` reads a step by default.
    #[test]
    fn the_default_graph_reads_duckdbs_parse() {
        use crate::introspect::test_reading;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_reading::with(test_reading::recorded, || {
            build_graph(
                dir.path(),
                vec![sql_step("asof", "models/asof.sql")],
                HashMap::new(),
                &[(
                    "models/asof.sql",
                    "CREATE TABLE r AS SELECT * EXCLUDE (a) FROM t ASOF LEFT JOIN u USING (k);",
                )],
            )
        });
        let step = graph.steps.get("asof").unwrap();
        assert_eq!(step.produces, BTreeSet::from(["r".to_string()]));
        assert_eq!(
            step.reads,
            BTreeSet::from(["t".to_string(), "u".to_string()]),
            "DuckDB reads the ASOF join sqlparser-rs cannot parse"
        );
        assert_eq!(graph.warnings, [] as [String; 0]);
        assert_eq!(graph.unreadable, []);
    }

    #[test]
    fn a_step_duckdbs_answer_cannot_be_read_for_is_named() {
        use crate::duckdb_lineage::Refusal;
        use crate::introspect::test_reading;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_reading::with(
            |_| Err(Refusal::Unreadable("binder: m".to_string())),
            || {
                build_graph(
                    dir.path(),
                    vec![sql_step("load", "models/load.sql")],
                    HashMap::new(),
                    &[("models/load.sql", "CREATE TABLE r AS SELECT * FROM t;")],
                )
            },
        );
        assert_eq!(
            graph.unreadable,
            [UnreadableStep {
                step: "load".to_string(),
                file: "models/load.sql".to_string(),
                reason: "binder: m".to_string(),
            }]
        );
        assert_eq!(
            graph.unreadable[0].warning(),
            "arc read models/load.sql of step 'load' with its own parser, because DuckDB's \
             answer for it could not be read: binder: m"
        );
        let step = graph.steps.get("load").unwrap();
        assert!(
            step.reads.contains("t"),
            "sqlparser-rs read the step: {step:?}"
        );
    }

    // SQL no reader can read produces a warning naming the statement, and reads nothing.
    #[test]
    fn test_unparseable_sql_warns() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![sql_step("pivot", "models/pivot.sql")],
            HashMap::new(),
            &[("models/pivot.sql", "THIS IS NOT VALID SQL %%%")],
        );

        let step = graph.steps.get("pivot").unwrap();
        assert!(step.produces.is_empty(), "opaque step has no outputs");
        assert!(step.reads.is_empty(), "opaque step has no inputs");
        assert!(!graph.warnings.is_empty(), "should have a warning");
        assert_eq!(
            graph.warnings,
            [
                "could not read statement 1 of pivot (models/pivot.sql:1) \u{2014} treating it as \
              reading nothing"
            ],
            "the warning names the statement no reader could read"
        );
    }

    // Multi-step chain validates correctly.
    #[test]
    fn test_multi_step_chain() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![
                sql_step("step-a", "models/a.sql"),
                sql_step("step-b", "models/b.sql"),
                sql_step("step-c", "models/c.sql"),
            ],
            HashMap::new(),
            &[
                ("models/a.sql", "CREATE TABLE x (id INT);"),
                ("models/b.sql", "CREATE TABLE y AS SELECT * FROM x;"),
                ("models/c.sql", "CREATE TABLE z AS SELECT * FROM y;"),
            ],
        );

        // Correct order: a → b → c.
        let order: Vec<String> = vec!["step-a".into(), "step-b".into(), "step-c".into()];
        graph.validate_order(&order).unwrap();

        // Reversed B and C — C reads y before B produces it.
        let bad_order: Vec<String> = vec!["step-a".into(), "step-c".into(), "step-b".into()];
        let err = graph.validate_order(&bad_order).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("step-c"), "should name reader: {msg}");
        assert!(msg.contains("y"), "should name asset: {msg}");
    }

    // Bare command steps are opaque in the graph.
    #[test]
    fn test_opaque_command_step() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![
                sql_step("load", "models/load.sql"),
                cmd_step("notify", "echo done"),
                sql_step("summary", "models/summary.sql"),
            ],
            HashMap::new(),
            &[
                ("models/load.sql", "CREATE TABLE customers (id INT);"),
                (
                    "models/summary.sql",
                    "CREATE TABLE summary AS SELECT count(*) FROM customers;",
                ),
            ],
        );

        let notify = graph.steps.get("notify").unwrap();
        assert!(notify.produces.is_empty(), "opaque step has no outputs");
        assert!(notify.reads.is_empty(), "opaque step has no inputs");

        // The pipeline should still validate fine — the opaque step
        // doesn't participate in dependency checking.
        let order: Vec<String> = vec!["load".into(), "notify".into(), "summary".into()];
        graph.validate_order(&order).unwrap();
    }

    // Edge case: self-referencing step (reads and writes same table) is not a violation.
    #[test]
    fn test_self_reference_not_a_violation() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![sql_step("update-summary", "models/update.sql")],
            HashMap::new(),
            &[(
                "models/update.sql",
                "INSERT INTO summary SELECT count(*) FROM summary WHERE date > '2026-01-01';",
            )],
        );

        let step = graph.steps.get("update-summary").unwrap();
        assert!(step.produces.contains("summary"), "should produce summary");
        assert!(step.reads.contains("summary"), "should read summary");

        // Should NOT be flagged as a violation — self-reference is fine.
        let order: Vec<String> = vec!["update-summary".into()];
        graph.validate_order(&order).unwrap();
    }

    // Empty graph (no assets at all) has_assets returns false.
    #[test]
    fn test_no_assets_graph() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![cmd_step("greet", "echo hello")],
            HashMap::new(),
            &[],
        );

        assert!(!graph.has_assets(), "bare command step has no assets");
    }

    // upstream_assets walks producers' reads to a fixed point, and stops on a cycle.
    #[test]
    fn test_upstream_assets_chain_and_cycle() {
        let set =
            |names: &[&str]| -> BTreeSet<String> { names.iter().map(|n| n.to_string()).collect() };
        let empty = || AssetGraph {
            steps: BTreeMap::new(),
            step_order: vec![],
            warnings: vec![],
            unreadable: vec![],
        };
        let step = |produces: &[&str], reads: &[&str]| StepAssets {
            produces: set(produces),
            reads: set(reads),
            ..Default::default()
        };
        let mut graph = empty();
        graph.steps.insert("a".into(), step(&["x"], &[]));
        graph.steps.insert("b".into(), step(&["y"], &["x"]));
        graph.steps.insert("c".into(), step(&["z"], &["y"]));
        assert_eq!(graph.upstream_assets(&set(&["z"])), set(&["x", "y", "z"]));
        assert_eq!(graph.upstream_assets(&set(&["x"])), set(&["x"]));

        let mut cyclic = empty();
        cyclic.steps.insert("a".into(), step(&["p"], &["q"]));
        cyclic.steps.insert("b".into(), step(&["q"], &["p"]));
        assert_eq!(cyclic.upstream_assets(&set(&["p"])), set(&["p", "q"]));
    }

    // downstream_steps computes transitive downstream.
    #[test]
    fn test_v03_downstream_steps() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![
                sql_step("step-a", "models/a.sql"),
                sql_step("step-b", "models/b.sql"),
                sql_step("step-c", "models/c.sql"),
            ],
            HashMap::new(),
            &[
                ("models/a.sql", "CREATE TABLE x (id INT);"),
                ("models/b.sql", "CREATE TABLE y AS SELECT * FROM x;"),
                ("models/c.sql", "CREATE TABLE z AS SELECT * FROM y;"),
            ],
        );

        let downstream = graph.downstream_steps(&["step-a".into()]);
        assert!(
            downstream.contains(&"step-b".to_string()),
            "step-b depends on step-a's output"
        );
        assert!(
            downstream.contains(&"step-c".to_string()),
            "step-c transitively depends on step-a"
        );
    }

    // downstream_steps with opaque middle step — chain breaks.
    #[test]
    fn test_v03_downstream_opaque_breaks_chain() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![
                sql_step("step-a", "models/a.sql"),
                cmd_step("step-b", "echo transform"),
                sql_step("step-c", "models/c.sql"),
            ],
            HashMap::new(),
            &[
                ("models/a.sql", "CREATE TABLE x (id INT);"),
                ("models/c.sql", "CREATE TABLE z AS SELECT * FROM y;"),
            ],
        );

        // step-b is opaque (no produces/reads), so step-c doesn't transitively
        // depend on step-a through step-b.
        let downstream = graph.downstream_steps(&["step-a".into()]);
        // step-c reads 'y' which is not produced by step-a (step-a produces 'x'),
        // so step-c is NOT downstream of step-a in this graph.
        assert!(
            !downstream.contains(&"step-c".to_string()),
            "opaque middle step breaks propagation"
        );
    }

    // StepAssets gains internal and destroys, populated from SqlAssets.
    #[test]
    fn test_v03_step_assets_internal_from_cte() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![sql_step("transform", "models/transform.sql")],
            HashMap::new(),
            &[(
                "models/transform.sql",
                "WITH recent AS (SELECT * FROM orders WHERE date > '2026-01-01') SELECT * FROM recent;",
            )],
        );

        let step = graph.steps.get("transform").unwrap();
        assert!(
            step.internal.contains("recent"),
            "CTE name should be in step's internal set"
        );
        assert!(
            step.reads.contains("orders"),
            "real table should be in reads"
        );
        assert!(
            !step.reads.contains("recent"),
            "CTE name should NOT be in reads"
        );
    }

    // StepAssets destroys populated from DROP TABLE.
    #[test]
    fn test_v03_step_assets_destroys_from_drop() {
        let dir = tempfile::tempdir().unwrap();
        let graph = build_graph(
            dir.path(),
            vec![sql_step("cleanup", "models/cleanup.sql")],
            HashMap::new(),
            &[("models/cleanup.sql", "DROP TABLE old_data;")],
        );

        let step = graph.steps.get("cleanup").unwrap();
        assert!(
            step.destroys.contains("old_data"),
            "dropped table should be in step's destroys set"
        );
    }

    // validate_order ignores internal — CTE names don't cause false violations.
    #[test]
    fn test_v03_cte_name_no_false_violation() {
        let dir = tempfile::tempdir().unwrap();
        // step-A creates table `recent`, step-B uses WITH recent AS (...) which shadows the name.
        // validate_order should NOT flag this as a dependency violation.
        let graph = build_graph(
            dir.path(),
            vec![
                sql_step("step-b", "models/b.sql"),
                sql_step("step-a", "models/a.sql"),
            ],
            HashMap::new(),
            &[
                (
                    "models/b.sql",
                    "WITH recent AS (SELECT * FROM raw_data) CREATE TABLE summary AS SELECT * FROM recent;",
                ),
                ("models/a.sql", "CREATE TABLE recent (id INT);"),
            ],
        );

        // step-B runs before step-A. step-B's SQL has a CTE named 'recent' —
        // this should NOT trigger a violation even though step-A creates a table named 'recent'.
        let order: Vec<String> = vec!["step-b".into(), "step-a".into()];
        graph.validate_order(&order).unwrap();
    }

    // Round 6, ground 1's second requirement: no test anywhere in this repo loaded a
    // real shipping manifest through the case-collision gate before this one, which
    // is exactly why the gate could refuse one (the real edgar_gleif manifest — see
    // `validate_no_case_collisions`'s doc for the eight-collision shape it used to
    // trip) and nothing here would have gone red. Vendored copies of four manifests
    // from `open-analytics` live under `tests/fixtures/open_analytics/` (see `SOURCE.md`
    // for the sync commit and documented adjustments) so this is self-contained on CI,
    // which checks out only this repo. A future manifest edit — or a future narrowing of
    // this gate — that starts refusing a shape one of these four actually uses
    // reddens here.
    #[test]
    fn all_open_analytics_manifests_load_and_pass_the_case_collision_gate() {
        // (dataset name, arcform.yaml content, [(relative sql path, sql content)])
        type Fixture<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);
        let fixtures: &[Fixture] = &[
            (
                "gleif",
                include_str!("../tests/fixtures/open_analytics/gleif/arcform.yaml"),
                &[
                    (
                        "models/load.sql",
                        include_str!("../tests/fixtures/open_analytics/gleif/models/load.sql"),
                    ),
                    (
                        "models/package.sql",
                        include_str!("../tests/fixtures/open_analytics/gleif/models/package.sql"),
                    ),
                    (
                        "models/search.sql",
                        include_str!("../tests/fixtures/open_analytics/gleif/models/search.sql"),
                    ),
                ],
            ),
            (
                "naics",
                include_str!("../tests/fixtures/open_analytics/naics/arcform.yaml"),
                &[
                    (
                        "models/load.sql",
                        include_str!("../tests/fixtures/open_analytics/naics/models/load.sql"),
                    ),
                    (
                        "models/package.sql",
                        include_str!("../tests/fixtures/open_analytics/naics/models/package.sql"),
                    ),
                ],
            ),
            (
                "edgar",
                include_str!("../tests/fixtures/open_analytics/edgar/arcform.yaml"),
                &[
                    (
                        "models/load.sql",
                        include_str!("../tests/fixtures/open_analytics/edgar/models/load.sql"),
                    ),
                    (
                        "models/package.sql",
                        include_str!("../tests/fixtures/open_analytics/edgar/models/package.sql"),
                    ),
                ],
            ),
            (
                "edgar_gleif",
                include_str!("../tests/fixtures/open_analytics/edgar_gleif/arcform.yaml"),
                &[
                    (
                        "models/sec_entities.sql",
                        include_str!(
                            "../tests/fixtures/open_analytics/edgar_gleif/models/sec_entities.sql"
                        ),
                    ),
                    (
                        "models/load.sql",
                        include_str!(
                            "../tests/fixtures/open_analytics/edgar_gleif/models/load.sql"
                        ),
                    ),
                    (
                        "models/tier.sql",
                        include_str!(
                            "../tests/fixtures/open_analytics/edgar_gleif/models/tier.sql"
                        ),
                    ),
                    (
                        "models/splink_inputs.sql",
                        include_str!(
                            "../tests/fixtures/open_analytics/edgar_gleif/models/splink_inputs.sql"
                        ),
                    ),
                    (
                        "models/resolved.sql",
                        include_str!(
                            "../tests/fixtures/open_analytics/edgar_gleif/models/resolved.sql"
                        ),
                    ),
                    (
                        "models/package.sql",
                        include_str!(
                            "../tests/fixtures/open_analytics/edgar_gleif/models/package.sql"
                        ),
                    ),
                ],
            ),
        ];

        for (name, yaml, sql_files) in fixtures {
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join("arcform.yaml"), yaml).unwrap();
            for (path, content) in *sql_files {
                let full = dir.path().join(path);
                fs::create_dir_all(full.parent().unwrap()).unwrap();
                fs::write(full, content).unwrap();
            }

            let manifest = Manifest::load(dir.path())
                .unwrap_or_else(|e| panic!("{name}: manifest failed to load: {e}"));
            let graph = AssetGraph::build(&manifest, dir.path());
            assert!(
                graph.warnings.is_empty(),
                "{name}: unexpected asset-graph warnings (a step likely became opaque \
                 because a referenced SQL file did not vendor cleanly): {:?}",
                graph.warnings
            );
            graph.validate_no_case_collisions().unwrap_or_else(|e| {
                panic!("{name}: case-collision gate refused a real shipping manifest: {e}")
            });
        }
    }

    #[test]
    fn all_open_analytics_manifests_have_not_drifted_from_their_vendored_checksums() {
        let fixtures: &[(&str, &str, &str)] = &[
            (
                "gleif/arcform.yaml",
                include_str!("../tests/fixtures/open_analytics/gleif/arcform.yaml"),
                "a359d7583d9389a3d396d599c1a6534fe04dddbbd0087e9e69dee312969c382c",
            ),
            (
                "gleif/models/load.sql",
                include_str!("../tests/fixtures/open_analytics/gleif/models/load.sql"),
                "2f454ada74311a92c430c0bc355d0db79ff8b62b3bd3af51b8b294757b4450a6",
            ),
            (
                "gleif/models/package.sql",
                include_str!("../tests/fixtures/open_analytics/gleif/models/package.sql"),
                "359276a8bb87c39636ae74703815b00b28e7da2be506c9da1526379beabef4f4",
            ),
            (
                "gleif/models/search.sql",
                include_str!("../tests/fixtures/open_analytics/gleif/models/search.sql"),
                "342e3a53dc6c94822786c2dde9cb698b8172d1d5097332120a09b8868adf162e",
            ),
            (
                "naics/arcform.yaml",
                include_str!("../tests/fixtures/open_analytics/naics/arcform.yaml"),
                "de59d3c664fb68f50d92cb1fac94c7e5748f5919e526cc9e6b7f571080c8511d",
            ),
            (
                "naics/models/load.sql",
                include_str!("../tests/fixtures/open_analytics/naics/models/load.sql"),
                "d0381b1c7ff893e726b25280f49e563c3306db11a2985874bc803622ca5625b7",
            ),
            (
                "naics/models/package.sql",
                include_str!("../tests/fixtures/open_analytics/naics/models/package.sql"),
                "46a70be4ad7ed9ba4f22490aae8c16af7021c68bc3101c9a01b1624b585e9965",
            ),
            (
                "edgar/arcform.yaml",
                include_str!("../tests/fixtures/open_analytics/edgar/arcform.yaml"),
                "d9c22a2d1ac9aec3b5694c67e4fde0a4af313acd5acdfffb4be270047f7ba7f6",
            ),
            (
                "edgar/models/load.sql",
                include_str!("../tests/fixtures/open_analytics/edgar/models/load.sql"),
                "5f46bb84a3ff3a7873cf4a02b09198c7c0b0621050606b1c90c8bef83ee48bd9",
            ),
            (
                "edgar/models/package.sql",
                include_str!("../tests/fixtures/open_analytics/edgar/models/package.sql"),
                "b5fff7c311ac52e5c74d4602ae230af79c37f15f7d1e6925efac143070069975",
            ),
            (
                "edgar_gleif/arcform.yaml",
                include_str!("../tests/fixtures/open_analytics/edgar_gleif/arcform.yaml"),
                "8e7a77ec747a148913fbb4db635dd92e6054a65d6ab4e766f65b1112652f3a81",
            ),
            (
                "edgar_gleif/models/sec_entities.sql",
                include_str!(
                    "../tests/fixtures/open_analytics/edgar_gleif/models/sec_entities.sql"
                ),
                "296223049072b164383aa6aa8278b1adfb98cb3ac63b178eaf9a5b4fe1f39efe",
            ),
            (
                "edgar_gleif/models/load.sql",
                include_str!("../tests/fixtures/open_analytics/edgar_gleif/models/load.sql"),
                "ca253d0a59e3b5db42ce569d7821aa95b178943e618075576a236bb8aa73b5f9",
            ),
            (
                "edgar_gleif/models/tier.sql",
                include_str!("../tests/fixtures/open_analytics/edgar_gleif/models/tier.sql"),
                "b4f9aedafa4a2d624b329e60569a05f42a76e10f6b6c272ba71d366df09786dd",
            ),
            (
                "edgar_gleif/models/splink_inputs.sql",
                include_str!(
                    "../tests/fixtures/open_analytics/edgar_gleif/models/splink_inputs.sql"
                ),
                "c07d4b99879c70da37e842ae1333c0c47e5636ac8a50b83c37e56a7ee600eb83",
            ),
            (
                "edgar_gleif/models/resolved.sql",
                include_str!("../tests/fixtures/open_analytics/edgar_gleif/models/resolved.sql"),
                "21b2c3a3bca4da44707727280b5188b0d86d7afcc3932c8bdb51952a0e03f9f1",
            ),
            (
                "edgar_gleif/models/edgar_gleif_model.json",
                include_str!(
                    "../tests/fixtures/open_analytics/edgar_gleif/models/edgar_gleif_model.json"
                ),
                "f4711a91c00a7595ad8b9898d098451188a3da74bd8a2d756947bd7ab59a1276",
            ),
            (
                "edgar_gleif/models/package.sql",
                include_str!("../tests/fixtures/open_analytics/edgar_gleif/models/package.sql"),
                "1bf34dc4da5eb055b2f5eee3da86e154e1e20c5bca85c280e2baefe1bde1ab38",
            ),
        ];

        for (path, content, expected_sha256) in fixtures {
            let actual = crate::state::content_hash(content.as_bytes());
            assert_eq!(
                &actual, expected_sha256,
                "{path}: vendored fixture content does not match its recorded SHA-256 — \
                 either the copy was edited directly (revert it and re-sync from \
                 open-analytics deliberately) or this assertion needs updating as part \
                 of a documented re-sync (see SOURCE.md)"
            );
        }
    }

    #[test]
    fn asset_graph_recognises_manifest_inputs_as_external_with_declared_kind() {
        let dir = tempfile::tempdir().unwrap();
        let sql_dir = dir.path().join("models");
        fs::create_dir_all(&sql_dir).unwrap();
        fs::write(
            sql_dir.join("load.sql"),
            "CREATE TABLE items AS SELECT * FROM read_parquet('build/parts');\n",
        )
        .unwrap();

        let yaml = "\
name: child
inputs:
  raw:
    path: build/raw.csv
  parts:
    path: build/parts
    kind: directory
steps:
  - name: prep
    command: echo ok
    depends_on: [build/raw.csv, build/parts]
    produces: [build/prepped.parquet]
  - name: load
    sql: models/load.sql
";
        let manifest = Manifest::from_yaml_str(yaml).unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());

        let prep = &graph.steps["prep"];
        assert!(prep.reads.contains("build/raw.csv"));
        assert!(prep.reads.contains("build/parts"));
        assert_eq!(
            prep.declared_kind.get("build/raw.csv"),
            Some(&AssetKind::File)
        );
        assert_eq!(
            prep.declared_kind.get("build/parts"),
            Some(&AssetKind::Directory)
        );

        let load = &graph.steps["load"];
        assert!(load.reads.contains("build/parts"));
        assert_eq!(
            load.declared_kind.get("build/parts"),
            Some(&AssetKind::Directory)
        );

        let step_order: Vec<String> = manifest.steps.iter().map(|s| s.name.clone()).collect();
        graph
            .validate_order(&step_order)
            .expect("manifest inputs must be accepted as external inputs");
    }
}
