//! ydf (model) — train a decision forest with YDF and apply it. The training table,
//! label, features and learner all come from `with:`; the frozen script trains one
//! model on `train`, writes `score` (or `train`) back with a prediction column to `out`,
//! and saves the model to `model` when asked. `op: ydf@1` addresses the exact script
//! bytes embedded below.
//!
//! Why a managed environment: no DuckDB extension trains gradient boosted trees and
//! keeps the model as a file a later step can read, and no Rust crate offers YDF's
//! learners; YDF's own interface is its Python package.

use std::path::Path;

use serde::Deserialize;
use serde_yaml::Value;

use crate::engine::StepOutput;
use crate::error::{Error, Result};

use super::packaged_script::{
    materialize_frozen_script_as, refuse_file_writes_outside, refuse_protected_writes,
    refuse_unsafe_writes, uv_run_args, write_resolves_outside,
};
use super::process::{OutputMode, run_process};
use super::{OpAssets, OpContext, Operator};

/// The ydf script, pinned into the binary. `@1` == these exact bytes.
const YDF_PY: &str = include_str!("../../operators/ydf/ydf_forest.py");

/// The script's file name in its cache directory: never `ydf.py`, which would shadow
/// the `ydf` package (see [`materialize_frozen_script_as`]).
pub(super) const YDF_SCRIPT_FILE: &str = "ydf_forest.py";

/// The script cache directory `materialize_frozen_script_as` builds for this operator.
/// Test-only, for the same reason [`UMAP_PROJECT_CACHE_DIR`] is.
#[cfg(test)]
pub(super) const YDF_CACHE_DIR: &str = "arcform-op-ydf-1.0.0";

/// The learning tasks `ydf@1` trains for, as the script names them.
pub(super) const YDF_TASKS: &[&str] = &["classification", "regression"];

/// The learners `ydf@1` trains with, as the script names them.
pub(super) const YDF_LEARNERS: &[&str] = &["cart", "gradient_boosted_trees", "random_forest"];

pub(super) struct Ydf;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct YdfConfig {
    /// The training Parquet (a `reads` asset).
    train: String,
    /// The column the model learns to predict.
    label: String,
    /// `classification` or `regression`; the script's default when unset.
    #[serde(default)]
    task: Option<String>,
    /// One of [`YDF_LEARNERS`]; the script's default when unset.
    #[serde(default)]
    learner: Option<String>,
    /// The columns learnt from, in order. Empty: every column but the label.
    #[serde(default)]
    features: Option<Vec<String>>,
    #[serde(default)]
    num_trees: Option<u64>,
    #[serde(default)]
    seed: Option<u64>,
    /// The Parquet scored (a `reads` asset); `train` when unset.
    #[serde(default)]
    score: Option<String>,
    /// The predictions Parquet (a `produces` asset).
    out: String,
    #[serde(default)]
    prediction_column: Option<String>,
    /// The directory the trained model is saved to (a `produces` asset).
    #[serde(default)]
    model: Option<String>,
}

impl YdfConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone())
            .map_err(|e| Error::ManifestValidation(format!("ydf: invalid `with:` config: {}", e)))
    }

    /// Refuse, at manifest load, what is decidable without reading a file. The script
    /// repeats each rule, so it refuses the same things when run outside arc.
    pub(super) fn validate(&self) -> Result<()> {
        let refuse = |why: String| Err(Error::ManifestValidation(format!("ydf: {why}")));
        if let Some(task) = &self.task
            && !YDF_TASKS.contains(&task.as_str())
        {
            return refuse(format!(
                "`task: {task}` is not one of {}",
                YDF_TASKS.join(", ")
            ));
        }
        if let Some(learner) = &self.learner
            && !YDF_LEARNERS.contains(&learner.as_str())
        {
            return refuse(format!(
                "`learner: {learner}` is not one of {}",
                YDF_LEARNERS.join(", ")
            ));
        }
        if self.learner.as_deref() == Some("cart") && self.num_trees.is_some() {
            return refuse("`num_trees` is set, but a cart learner grows one tree".to_string());
        }
        if self.num_trees == Some(0) {
            return refuse("`num_trees: 0` — a forest needs at least one tree".to_string());
        }
        if self.label.is_empty() {
            return refuse("`label` is empty".to_string());
        }
        if let Some(features) = &self.features {
            if features.is_empty() {
                return refuse(
                    "`features` is empty — leave it out to learn from every column but the \
                     label"
                        .to_string(),
                );
            }
            for (at, feature) in features.iter().enumerate() {
                if feature == &self.label {
                    return refuse(format!(
                        "feature {feature:?} is the label — a model cannot learn from its own \
                         answer"
                    ));
                }
                if features[..at].contains(feature) {
                    return refuse(format!("feature {feature:?} is named more than once"));
                }
            }
        }
        if self.prediction_column.as_deref() == Some("") {
            return refuse("`prediction_column` is empty".to_string());
        }
        // What the step writes stays inside the Protocol's folder: the model directory
        // is replaced whole on every run.
        let written: Vec<&String> = std::iter::once(&self.out).chain(&self.model).collect();
        let reads: Vec<&String> = std::iter::once(&self.train).chain(&self.score).collect();
        refuse_unsafe_writes("ydf", &reads, &written)
    }
}

impl Operator for Ydf {
    fn name(&self) -> &'static str {
        "ydf"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = YdfConfig::parse(with)?;
        cfg.validate()?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.train.clone(), crate::asset_kind::AssetKind::File);
        if let Some(score) = &cfg.score {
            assets.record_reads(score.clone(), crate::asset_kind::AssetKind::File);
        }
        assets.record_produces(cfg.out.clone(), crate::asset_kind::AssetKind::File);
        if let Some(model) = &cfg.model {
            assets.record_produces(model.clone(), crate::asset_kind::AssetKind::Directory);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = YdfConfig::parse(with)?;
        cfg.validate()?;
        ydf_refuse_writes_outside(&cfg, ctx.dir)?;
        if let Some(parent) = ctx.dir.join(&cfg.out).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let args = ydf_invocation(&cfg, ctx.dir)?;
        run_process("uv", &args, ctx, OutputMode::Inherit, "ydf")
    }
}

/// Refuse an `out` or `model` that resolves outside the Protocol's folder on disk,
/// before anything is created: [`YdfConfig::validate`] checks the paths by their
/// names, and a symbolic link inside the folder (`build` pointing elsewhere) could
/// still carry a write, or the model directory's replacement, out of it. A dangling
/// link at `out` itself is allowed, since the script renames its file over the link. A
/// spec or a version log, or a place one links to, is refused for both.
pub(super) fn ydf_refuse_writes_outside(cfg: &YdfConfig, dir: &Path) -> Result<()> {
    refuse_file_writes_outside("ydf", &[("out", &cfg.out)], dir)?;
    if let Some(model) = &cfg.model {
        let at = dir.join(crate::manifest::normalize_declared_path(model));
        if !crate::protocol_files::resolves_inside(dir, &at)? {
            return Err(write_resolves_outside("ydf", "model", model));
        }
        refuse_protected_writes("ydf", &[("model", model)], dir)?;
    }
    Ok(())
}

/// The full argv `run` hands `uv`: materialise the frozen script and build its
/// arguments. Paths are joined to the Protocol's folder as their normal spelling,
/// with no trailing `/`, which would make the script follow a symbolic link at the
/// model's path. One `--feature` per feature in manifest order; every optional key only
/// when the manifest set it, so the script's defaults are the one place they are
/// written down.
pub(super) fn ydf_invocation(cfg: &YdfConfig, dir: &Path) -> Result<Vec<String>> {
    let script = materialize_frozen_script_as("ydf", "1.0.0", YDF_SCRIPT_FILE, YDF_PY)?;
    let at = |p: &str| {
        dir.join(crate::manifest::normalize_declared_path(p))
            .display()
            .to_string()
    };
    let mut extra = vec![
        "--train".to_string(),
        at(&cfg.train),
        "--label".to_string(),
        cfg.label.clone(),
    ];
    let mut option = |flag: &str, value: Option<String>| {
        if let Some(value) = value {
            extra.push(flag.to_string());
            extra.push(value);
        }
    };
    option("--task", cfg.task.clone());
    option("--learner", cfg.learner.clone());
    for feature in cfg.features.iter().flatten() {
        option("--feature", Some(feature.clone()));
    }
    option("--num-trees", cfg.num_trees.map(|n| n.to_string()));
    option("--seed", cfg.seed.map(|n| n.to_string()));
    option("--score", cfg.score.as_deref().map(at));
    option("--out", Some(at(&cfg.out)));
    option("--prediction-column", cfg.prediction_column.clone());
    option("--model", cfg.model.as_deref().map(at));
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}
