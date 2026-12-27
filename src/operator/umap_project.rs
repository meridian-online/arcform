//! umap_project (transform) — reduce numeric columns that ALREADY EXIST to the two
//! coordinates a map is drawn from. Reads one Parquet, builds a feature matrix from
//! the named columns, reduces it to two dimensions with UMAP, and writes a Parquet
//! carrying every input column plus `projection_x`, `projection_y` and
//! `projection_fit_id` — the last a fingerprint of the exact numbers and knobs one fit
//! consumed, broadcast to every row, so two files can be compared for "same fit" before
//! their positions are compared row for row. See operators/umap_project/README.md,
//! "Telling a refit from an append."
//!
//! `fit:` IS WHAT MAKES THE MAP HOLD STILL, and it is the one field here that names an
//! asset on BOTH sides of the step. Omit it and every run refits the whole input, so
//! appending one row moves every point and `projection_fit_id` changes to say so. Set
//! it and the first run writes the fitted projection to that path while every later
//! run reads it back: rows the fit already holds keep their exact coordinates, and
//! appended rows are placed into that layout with `UMAP.transform` instead of starting
//! a new one.
//!
//! SO THE STEP BOTH `produces` THE FIT AND `reads` IT, and that declaration is what
//! earns the caching rather than decorating it. The asset graph carries the shape
//! already: `AssetGraph::validate_order` treats a name a step reads and produces as a
//! self-contained operation rather than an ordering violation, `downstream_steps` will
//! not drag a step downstream of itself, and `produced_artifact_hash` sorts and dedups
//! the names so the fit is hashed once. What the declaration buys is that the fit's
//! BYTES are part of what the step is answerable for: delete or corrupt it and the
//! artifact hash moves, which marks the step stale and refits; leave it alone with the
//! input unchanged and the step is hash-clean and skips without spawning `uv` at all.
//! Undeclared, the fit would be a file arc could not see, and a deleted one would look
//! exactly like a fresh run.
//!
//! A FIT THAT NO LONGER MATCHES THE INPUT IS REFUSED, naming the mismatch, rather than
//! placing rows into a layout built for different columns. That covers a manifest edit
//! too: `neighbors:`, `min_dist:` and `metric:` are part of what a fit IS, so moving
//! one marks the step stale, the run finds a fit built under the old value, and it
//! stops. Refitting under new knobs means deleting the fit — an analyst's decision,
//! and not one a re-run gets to make on their behalf by moving every point.
//!
//! NO TEXT COLUMN AND NO MODEL, and that is the whole shape of it. `columns:` names
//! columns that are already numbers — a numeric scalar contributes one feature, a
//! list/array of numerics contributes one per element — so `[longitude, latitude]`
//! maps a table of places and `[embedding]` maps whatever wrote a vector column,
//! without this operator knowing which produced it. A step that insisted on embedding
//! text first could serve neither case alone.
//!
//! THE TIER, stated here because reaching past one requires naming what above cannot
//! do the job. arcform builds a capability as a DuckDB extension first, then in
//! Rust/C, and reaches a managed environment (`uv`) only when the tiers above cannot
//! carry the work. This is the third tier and the reason is UMAP: `umap-learn` is the
//! reference implementation, there is no DuckDB extension for it and no Rust one in
//! this stack, and a reimplementation would emit different coordinates from every
//! published UMAP map anyone might compare this one against. The capability is absent
//! above, not merely inconvenient.
//!
//! Same uv-run substrate + frozen-script contract as the other Python operators:
//! `op@1` addresses these exact script bytes, so the seed and the projection
//! parameters cannot drift under a manifest.
//!
//! OutputMode::Capture, not Inherit: the script reports a fixable condition (no such
//! column, a column that is not a number, a column-name collision) as one line on
//! stderr, and Capture is what carries that line into the run's error. The cost is
//! that a long projection prints nothing until it finishes.

use std::path::Path;

use serde::Deserialize;
use serde_yaml::Value;

use crate::engine::StepOutput;
use crate::error::{Error, Result};

use super::packaged_script::{materialize_frozen_script, refuse_protected_writes, uv_run_args};
use super::process::{OutputMode, run_process};
use super::{OpAssets, OpContext, Operator, bound, with_schema};

/// The projection script, pinned into the binary. `@1` == these exact bytes.
pub(super) const UMAP_PROJECT_PY: &str =
    include_str!("../../operators/umap_project/umap_project.py");

/// The script cache directory `materialize_frozen_script` builds for this operator,
/// under the system temp directory. Test-only, because production never spells the
/// path — it passes the name and version and lets the helper build it. A test traps
/// that path to drive the cache's two failure paths, and if the helper ever spells it
/// differently the trap stops biting, materialising succeeds, and the test goes RED on
/// its own `expect_err`. It cannot drift quietly.
#[cfg(test)]
pub(super) const UMAP_PROJECT_CACHE_DIR: &str = "arcform-op-umap_project-1.2.1";

/// The metrics a manifest may ask for, and the single place they are written down:
/// [`with_schema`] emits this array as the field's `enum`, so an authoring form and
/// the load-time refusal below cannot disagree about what is accepted.
///
/// umap-learn accepts many more. These two are the ones the suite drives, and they
/// are the two readings that matter: `euclidean` for an arbitrary feature matrix
/// (umap-learn's own default), `cosine` for L2-normalised vectors, which is what an
/// embedding is. A name outside the set is refused at manifest load rather than by an
/// exception from inside UMAP an hour into a run.
pub(super) const UMAP_METRICS: [&str; 2] = ["euclidean", "cosine"];

pub(super) struct UmapProject;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct UmapProjectConfig {
    /// Parquet holding the columns to project (a `reads` asset). Resolved against
    /// ctx.dir.
    pub(super) input: String,
    /// The numeric columns to reduce. Whether a named column exists, and whether its
    /// type is one that can be placed on a map, is the script's refusal rather than a
    /// load-time one — the manifest cannot know the schema.
    pub(super) columns: Vec<String>,
    /// Parquet to write: every input column, plus `projection_x` and `projection_y`
    /// as DOUBLE and `projection_fit_id` as VARCHAR (the `produces` asset). Resolved
    /// against ctx.dir.
    pub(super) out: String,
    /// Where the fitted projection is kept between runs — declared as an asset this
    /// step BOTH reads and produces, which is what lets a second run find it instead
    /// of refitting. Written by the first run, read by every later one. OMITTED when
    /// unset, in which case the operator persists nothing and every run refits the
    /// whole input, which is the behaviour every Protocol had before this field
    /// existed. Resolved against ctx.dir.
    #[serde(default)]
    pub(super) fit: Option<String>,
    /// UMAP's `n_neighbors` — how much of the input each point is placed against.
    /// Low reads local structure, high reads global. OMITTED from the argv when
    /// unset, so the script's own default stands.
    #[serde(default)]
    pub(super) neighbors: Option<u64>,
    /// UMAP's `min_dist` — how tightly points may pack. Omitted from the argv when
    /// unset. Must be in `[0, 1)`: at or above the default spread of 1.0 the layout
    /// has no room to separate anything.
    #[serde(default)]
    pub(super) min_dist: Option<f64>,
    /// How distance between two rows is measured. Omitted from the argv when unset.
    /// One of [`UMAP_METRICS`].
    #[serde(default)]
    pub(super) metric: Option<String>,
}

impl UmapProjectConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("umap_project: invalid `with:` config: {}", e))
        })
    }

    /// Refuse, at manifest load rather than an hour into a run, everything about this
    /// config that is decidable without reading the input's schema. Both UMAP bounds
    /// are UMAP's, not this operator's invention: a neighbourhood of fewer than two
    /// points has no neighbourhood, and `min_dist` is a fraction of the layout's
    /// spread.
    pub(super) fn validate(&self) -> Result<()> {
        if self.columns.is_empty() {
            return Err(Error::ManifestValidation(
                "umap_project: `columns:` is empty — there is nothing to project. Name \
                 the numeric columns the map is drawn from."
                    .to_string(),
            ));
        }
        for (at, column) in self.columns.iter().enumerate() {
            if self.columns[..at].contains(column) {
                return Err(Error::ManifestValidation(format!(
                    "umap_project: `columns:` names {:?} more than once — each column \
                     contributes its features once",
                    column
                )));
            }
        }
        if let Some(n) = self.neighbors
            && n < 2
        {
            return Err(Error::ManifestValidation(format!(
                "umap_project: `neighbors: {}` is below 2 — a point placed against \
                 fewer than two neighbours has no neighbourhood to be placed in",
                n
            )));
        }
        if let Some(d) = self.min_dist
            && !(0.0..1.0).contains(&d)
        {
            return Err(Error::ManifestValidation(format!(
                "umap_project: `min_dist: {}` is outside [0, 1) — it is a fraction of \
                 the layout's spread, so at 1.0 and above nothing can separate",
                d
            )));
        }
        if let Some(m) = &self.metric
            && !UMAP_METRICS.contains(&m.as_str())
        {
            return Err(Error::ManifestValidation(format!(
                "umap_project: `metric: {}` is not one this operator will pass to UMAP \
                 — it accepts {}",
                m,
                UMAP_METRICS.join(" or ")
            )));
        }
        Ok(())
    }

    /// Refuse a `neighbors:` above one below the input's row count, when the step
    /// runs and before anything is written.
    ///
    /// Not part of [`Self::validate`], because the manifest cannot know the row count:
    /// an earlier step may write the input. So the input is counted here, after every
    /// step before this one has run, and the refusal comes ahead of
    /// [`umap_project_invocation`], which creates the output's directory and the
    /// fit's. Above the bound the script would clamp the value and draw the same map
    /// as the bound itself, exiting 0; refusing is what makes the value mean what it
    /// says. The script keeps its clamp as a second guard, for an unset value on a
    /// small table and for a run of the script outside arc.
    ///
    /// Only a value the manifest SET is counted against: an unset one takes the
    /// script's 15 or the bound, whichever is smaller, which is the rule the schema
    /// states. And an input that cannot be read is not refused here — the script
    /// reads it next and fails naming it.
    ///
    /// `ManifestValidation`, so the runner halts on it without a retry and `arc run`
    /// exits 1, as it does for a `neighbors:` below 2.
    pub(super) fn refuse_neighbors_past_the_input(&self, dir: &Path) -> Result<()> {
        let Some(asked) = self.neighbors else {
            return Ok(());
        };
        let rule = with_schema("umap_project")
            .map(|schema| schema["properties"]["neighbors"]["x-at-most"].clone())
            .unwrap_or_default();
        let with = serde_json::json!({ "input": self.input });
        let Some(bound) = bound::work_out(&rule, &with, dir) else {
            return Ok(());
        };
        let Some(at_most) = bound.at_most else {
            return Ok(());
        };
        if asked > at_most {
            return Err(Error::ManifestValidation(bound::past_bound_sentence(
                "umap_project",
                "neighbors",
                asked,
                &bound,
            )));
        }
        Ok(())
    }
}

/// Build umap_project.py's argv tail (everything after the script path). One
/// `--column` per projected column, in the order the manifest listed them, then the
/// three optional knobs — emitted ONLY when the manifest set them, so the frozen
/// script's own defaults stay the single place they are written down. Factored out so
/// that rule — and the arg order — is unit-testable without spawning `uv`.
pub(super) fn umap_project_args(
    input: &str,
    columns: &[String],
    out: &str,
    fit: Option<&str>,
    neighbors: Option<u64>,
    min_dist: Option<f64>,
    metric: Option<&str>,
) -> Vec<String> {
    let mut a = vec!["--input".to_string(), input.to_string()];
    for column in columns {
        a.push("--column".to_string());
        a.push(column.clone());
    }
    a.push("--out".to_string());
    a.push(out.to_string());
    if let Some(f) = fit {
        a.push("--fit".to_string());
        a.push(f.to_string());
    }
    if let Some(n) = neighbors {
        a.push("--neighbors".to_string());
        a.push(n.to_string());
    }
    if let Some(d) = min_dist {
        a.push("--min-dist".to_string());
        a.push(d.to_string());
    }
    if let Some(m) = metric {
        a.push("--metric".to_string());
        a.push(m.to_string());
    }
    a
}

impl Operator for UmapProject {
    fn name(&self) -> &'static str {
        "umap_project"
    }

    // 1.2.0, not 1.1.0: the operator gained `fit:`, which is a new asset edge and a
    // new flag on the frozen script, and `op@<version>` addressing exact bytes means a
    // behaviour change is a version bump and a rebuild, never a silent edit (see
    // `materialize_frozen_script`). Additive and backward compatible — a manifest
    // that sets no `fit:` gets exactly the argv, the assets and the map it got at
    // 1.1.0 — so a minor bump; `@1` in a manifest still resolves it. 1.1.0 was the
    // bump for `projection_fit_id`, the output column that says WHICH fit a file was
    // drawn from; this one is the fit itself. 1.2.1 changes no option or output: the
    // script writes the fit to `<fit>.part` and renames it into place.
    fn version(&self) -> semver::Version {
        semver::Version::new(1, 2, 1)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = UmapProjectConfig::parse(with)?;
        cfg.validate()?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input.clone(), crate::asset_kind::AssetKind::File);
        assets.record_produces(cfg.out.clone(), crate::asset_kind::AssetKind::File);
        // The fit is declared on BOTH sides, and the two sides do NOT split the work
        // evenly — this comment used to say each carried half of it, and deleting one
        // line at a time is how that was found to be wrong. EITHER side alone puts the
        // fit's bytes into the step's artifact hash, because `produced_artifact_hash`
        // folds in what a step produces AND the reads that nothing in the manifest
        // produces; drop `record_produces` here and the staleness behaviour is
        // unchanged. What each side actually buys:
        //
        // `reads` is the lineage — this is a file the step CONSUMES, and it is the
        // side that would order this step after another if a Protocol ever had one
        // step write a fit that a second places rows into.
        //
        // `produces` is answerability. It is what `missing_declared_produces` reads,
        // so a run that "succeeds" without leaving a fit on disk says so by name
        // instead of exiting 0 in silence — the shape of an operator that took the
        // field and ignored it. Read-only, that run is indistinguishable from one
        // whose fit was simply an input it did not have to make.
        //
        // See this module's `fit:` paragraph for why the graph carries one name on
        // both sides without contradiction.
        if let Some(fit) = &cfg.fit {
            assets.record_reads(fit.clone(), crate::asset_kind::AssetKind::File);
            assets.record_produces(fit.clone(), crate::asset_kind::AssetKind::File);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = UmapProjectConfig::parse(with)?;
        cfg.validate()?;
        let mut writes = vec![("out", cfg.out.as_str())];
        writes.extend(cfg.fit.as_deref().map(|fit| ("fit", fit)));
        refuse_protected_writes("umap_project", &writes, ctx.dir)?;
        cfg.refuse_neighbors_past_the_input(ctx.dir)?;
        let args = umap_project_invocation(&cfg, ctx.dir)?;
        run_process("uv", &args, ctx, OutputMode::Capture, "umap_project")
    }
}

/// Everything that has to be decided BEFORE `uv` is spawned: materialise the frozen
/// script and build the full argv.
///
/// Split out of [`Operator::run`] rather than left inline, and the reason is that the
/// projection needs a `uv` on PATH while the decision to attempt it does not. Inline,
/// every one of these lines was reachable only through a test that runs Python — so on
/// a machine without `uv`, nothing checked that the script materialised at all, that
/// `op@1` addressed the embedded bytes, or that an out-of-range knob stopped the step. As a function it is driven directly, argv and
/// all, by a test that spawns nothing.
pub(super) fn umap_project_invocation(cfg: &UmapProjectConfig, dir: &Path) -> Result<Vec<String>> {
    let input = dir.join(&cfg.input);
    let out = dir.join(&cfg.out);
    if let Some(parent) = out.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // The fit gets the same treatment as the output, and for the same reason: the
    // script is asked to WRITE this path on a first run, so a `fit:` under a `build/`
    // that no step has created yet must not fail on the directory rather than on
    // anything about the projection. `None` when the manifest set no `fit:`, which is
    // the whole of what "this operator persists nothing" now means.
    let fit = cfg.fit.as_ref().map(|f| dir.join(f));
    if let Some(parent) = fit.as_ref().and_then(|f| f.parent()) {
        let _ = std::fs::create_dir_all(parent);
    }

    let script = materialize_frozen_script("umap_project", "1.2.1", UMAP_PROJECT_PY)?;
    let extra = umap_project_args(
        &input.display().to_string(),
        &cfg.columns,
        &out.display().to_string(),
        fit.as_ref().map(|f| f.display().to_string()).as_deref(),
        cfg.neighbors,
        cfg.min_dist,
        cfg.metric.as_deref(),
    );
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}
