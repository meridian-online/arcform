//! ydf (model) — train a decision forest with YDF and apply it. The training table,
//! label, features, learner and optional tuning, feature selection and out-of-fold
//! settings all come from `with:`; the frozen script trains one model on `train`,
//! writes `score` (or `train`) back with a prediction column to `out`, writes any
//! requested tuning log, feature-selection log and out-of-fold predictions, and saves
//! the model to `model` when asked. `op: ydf@1` addresses the exact script bytes
//! embedded below.
//!
//! Why a managed environment: no DuckDB extension trains gradient boosted trees and
//! keeps the model as a file a later step can read, and no Rust crate offers YDF's
//! learners; YDF's own interface is its Python package.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_yaml::Value;

use crate::engine::StepOutput;
use crate::error::{Error, Result};

use super::packaged_script::{
    materialize_frozen_script_as, refuse_file_writes_outside, refuse_protected_dir,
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
pub(super) const YDF_TASKS: &[&str] = &["regression", "classification"];

/// The learners `ydf@1` trains with, as the script names them.
pub(super) const YDF_LEARNERS: &[&str] = &["cart", "gradient_boosted_trees", "random_forest"];

/// Feature selection methods `ydf@1` supports.
pub(super) const YDF_SELECT_METHODS: &[&str] = &["backward"];

/// Metrics accepted by `tune_metric`.
pub(super) const YDF_TUNE_METRICS: &[&str] =
    &["loss", "accuracy", "pr-auc", "rmse", "mae", "mse", "auc"];
const YDF_TUNE_METRICS_CLASSIFICATION: &[&str] = &["loss", "accuracy", "auc", "pr-auc"];
const YDF_TUNE_METRICS_REGRESSION: &[&str] = &["loss", "rmse", "mae", "mse"];

/// Metrics accepted by `select_metric`.
pub(super) const YDF_SELECT_METRICS: &[&str] = &["loss", "rmse", "accuracy"];
const YDF_SELECT_METRICS_CLASSIFICATION: &[&str] = &["loss", "accuracy"];
const YDF_SELECT_METRICS_REGRESSION: &[&str] = &["loss", "rmse"];

/// Parameter names disallowed inside `tune`, matching `TUNE_RESERVED_KEYS` in the script.
const TUNE_RESERVED_KEYS: &[&str] = &[
    "trial",
    "score",
    "is_best",
    "params_json",
    "label",
    "task",
    "features",
    "random_seed",
    "num_threads",
    "tuner",
    "feature_selector",
];

pub(super) struct Ydf;

#[derive(Deserialize, Serialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(untagged)]
pub(super) enum TuneValue {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
}

impl TuneValue {
    fn kind(&self) -> &'static str {
        match self {
            Self::Bool(_) => "bool",
            Self::Int(_) | Self::Float(_) => "number",
            Self::Str(_) => "str",
        }
    }
}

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
    /// Hyperparameter search space: learner parameter name -> candidate values.
    tune: Option<BTreeMap<String, Vec<TuneValue>>>,
    /// Number of random-search trials; default 20 when `tune` is set.
    tune_trials: Option<u64>,
    /// Optional fold count for cross-validated tuning when `tune` is set.
    tune_folds: Option<u64>,
    /// Optional metric optimised by `tune`.
    tune_metric: Option<String>,
    /// Optional Parquet file recording each tuning trial (a `produces` asset).
    tune_log: Option<String>,
    /// When set (`backward`), prune weak inputs with backward feature selection.
    select_features: Option<String>,
    /// Optional metric optimised by `select_features`.
    select_metric: Option<String>,
    /// Fraction of features dropped per round of `select_features`, in `(0, 1)`.
    select_removal_ratio: Option<f64>,
    /// Fixed number of features dropped per round of `select_features`.
    select_removal_count: Option<u64>,
    /// Optional Parquet file recording each feature-selection round (a `produces` asset).
    feature_selection_log: Option<String>,
    /// Optional Parquet file of out-of-fold predictions for stacking (a `produces` asset).
    out_of_fold: Option<String>,
    /// Number of folds for `out_of_fold`; default 5 when `out_of_fold` is set.
    folds: Option<u64>,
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
        let task = self.task.as_deref().unwrap_or("classification");
        let learner = self.learner.as_deref().unwrap_or("gradient_boosted_trees");
        if let Some(task_val) = &self.task
            && !YDF_TASKS.contains(&task_val.as_str())
        {
            return refuse(format!(
                "`task: {task_val}` is not one of {}",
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
            if self.select_features.is_some() && features.len() < 2 {
                return refuse(
                    "`select_features` needs at least two features to choose between".to_string(),
                );
            }
        }
        if self.prediction_column.as_deref() == Some("") {
            return refuse("`prediction_column` is empty".to_string());
        }

        if let Some(tune) = &self.tune {
            if tune.is_empty() {
                return refuse(
                    "`tune` is empty — name at least one learner hyperparameter to search"
                        .to_string(),
                );
            }
            for (key, values) in tune {
                if key.trim().is_empty() {
                    return refuse("`tune` holds an empty parameter name".to_string());
                }
                if TUNE_RESERVED_KEYS.contains(&key.as_str()) {
                    return refuse(format!(
                        "`tune` parameter {key:?} is reserved; tune learner hyperparameters instead"
                    ));
                }
                if values.is_empty() {
                    return refuse(format!(
                        "`tune.{key}` is empty — give at least one candidate value"
                    ));
                }
                let mut expected_kind: Option<&'static str> = None;
                for v in values {
                    if let TuneValue::Float(f) = v
                        && !f.is_finite()
                    {
                        return refuse(format!("`tune.{key}` holds a non-finite number"));
                    }
                    let kind = v.kind();
                    if let Some(prev) = expected_kind
                        && prev != kind
                    {
                        return refuse(format!(
                            "`tune.{key}` mixes incompatible value types ({prev} and {kind})"
                        ));
                    }
                    expected_kind = Some(kind);
                }
            }
            if tune.contains_key("num_trees") && self.num_trees.is_some() {
                return refuse(
                    "`num_trees` is set both at top level and inside `tune`".to_string(),
                );
            }
            if tune.contains_key("num_trees") && self.learner.as_deref() == Some("cart") {
                return refuse(
                    "`tune` sets `num_trees`, but a cart learner grows one tree".to_string(),
                );
            }
        } else {
            if self.tune_trials.is_some() {
                return refuse("`tune_trials` is set without `tune`".to_string());
            }
            if self.tune_folds.is_some() {
                return refuse("`tune_folds` is set without `tune`".to_string());
            }
            if self.tune_metric.is_some() {
                return refuse("`tune_metric` is set without `tune`".to_string());
            }
            if self.tune_log.is_some() {
                return refuse("`tune_log` is set without `tune`".to_string());
            }
        }
        if self.tune_trials == Some(0) {
            return refuse("`tune_trials` must be at least 1".to_string());
        }
        if let Some(tf) = self.tune_folds
            && tf < 2
        {
            return refuse("`tune_folds` must be at least 2".to_string());
        }
        if let Some(metric) = &self.tune_metric {
            let allowed = if task == "classification" {
                YDF_TUNE_METRICS_CLASSIFICATION
            } else {
                YDF_TUNE_METRICS_REGRESSION
            };
            if !allowed.contains(&metric.as_str()) {
                return refuse(format!(
                    "`tune_metric: {metric}` is not valid for {task}; use one of {}",
                    allowed.join(", ")
                ));
            }
            if metric == "loss" && learner != "gradient_boosted_trees" {
                let alternatives = if task == "classification" {
                    "accuracy, auc or pr-auc"
                } else {
                    "rmse, mae or mse"
                };
                return refuse(format!(
                    "`tune_metric: loss` is not produced by {learner} {task}; use {alternatives}"
                ));
            }
        }

        if let Some(method) = &self.select_features
            && !YDF_SELECT_METHODS.contains(&method.as_str())
        {
            return refuse(format!(
                "`select_features: {method}` is not one of {}",
                YDF_SELECT_METHODS.join(", ")
            ));
        }
        let selecting = self.select_features.is_some();
        if !selecting {
            if self.select_metric.is_some() {
                return refuse("`select_metric` is set without `select_features`".to_string());
            }
            if self.select_removal_ratio.is_some() {
                return refuse(
                    "`select_removal_ratio` is set without `select_features`".to_string(),
                );
            }
            if self.select_removal_count.is_some() {
                return refuse(
                    "`select_removal_count` is set without `select_features`".to_string(),
                );
            }
            if self.feature_selection_log.is_some() {
                return refuse(
                    "`feature_selection_log` is set without `select_features`".to_string(),
                );
            }
        } else {
            if let Some(metric) = &self.select_metric {
                let allowed = if task == "classification" {
                    YDF_SELECT_METRICS_CLASSIFICATION
                } else {
                    YDF_SELECT_METRICS_REGRESSION
                };
                if !allowed.contains(&metric.as_str()) {
                    return refuse(format!(
                        "`select_metric: {metric}` is not valid for {task}; use one of {}",
                        allowed.join(", ")
                    ));
                }
                if task == "regression" && metric == "loss" && learner != "gradient_boosted_trees" {
                    return refuse(format!(
                        "`select_metric: loss` is not produced by {learner} regression; use rmse"
                    ));
                }
            }
            if self.select_removal_ratio.is_some() && self.select_removal_count.is_some() {
                return refuse(
                    "set at most one of `select_removal_ratio` and `select_removal_count`"
                        .to_string(),
                );
            }
            if let Some(ratio) = self.select_removal_ratio
                && !(ratio.is_finite() && ratio > 0.0 && ratio < 1.0)
            {
                return refuse(
                    "`select_removal_ratio` must be strictly between 0 and 1".to_string(),
                );
            }
            if self.select_removal_count == Some(0) {
                return refuse("`select_removal_count` must be at least 1".to_string());
            }
        }

        if self.out_of_fold.is_none() && self.folds.is_some() {
            return refuse("`folds` is set without `out_of_fold`".to_string());
        }
        if let Some(f) = self.folds
            && f < 2
        {
            return refuse("`folds` must be at least 2".to_string());
        }
        if self.out_of_fold.is_some()
            && self
                .prediction_column
                .as_deref()
                .is_some_and(|col| col.eq_ignore_ascii_case("fold"))
        {
            return refuse(
                "`prediction_column` cannot be `fold` when `out_of_fold` is set; \
                 set `prediction_column` to another name"
                    .to_string(),
            );
        }

        // What the step writes stays inside the Protocol's folder: the model directory
        // is replaced whole on every run.
        let written: Vec<&String> = std::iter::once(&self.out)
            .chain(&self.model)
            .chain(&self.tune_log)
            .chain(&self.feature_selection_log)
            .chain(&self.out_of_fold)
            .collect();
        let reads: Vec<&String> = std::iter::once(&self.train).chain(&self.score).collect();
        refuse_unsafe_writes("ydf", &reads, &written)
    }

    fn written_files(&self) -> Vec<(&'static str, &str)> {
        let mut files = vec![("out", self.out.as_str())];
        if let Some(p) = self.tune_log.as_deref() {
            files.push(("tune_log", p));
        }
        if let Some(p) = self.feature_selection_log.as_deref() {
            files.push(("feature_selection_log", p));
        }
        if let Some(p) = self.out_of_fold.as_deref() {
            files.push(("out_of_fold", p));
        }
        files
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
        if let Some(tune_log) = &cfg.tune_log {
            assets.record_produces(tune_log.clone(), crate::asset_kind::AssetKind::File);
        }
        if let Some(fs_log) = &cfg.feature_selection_log {
            assets.record_produces(fs_log.clone(), crate::asset_kind::AssetKind::File);
        }
        if let Some(oof) = &cfg.out_of_fold {
            assets.record_produces(oof.clone(), crate::asset_kind::AssetKind::File);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = YdfConfig::parse(with)?;
        cfg.validate()?;
        ydf_refuse_writes_outside(&cfg, ctx.dir)?;
        for (_, path) in cfg.written_files() {
            let resolved = ctx.dir.join(crate::manifest::normalize_declared_path(path));
            if let Some(parent) = resolved.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let args = ydf_invocation(&cfg, ctx.dir)?;
        run_process("uv", &args, ctx, OutputMode::Inherit, "ydf")
    }
}

/// Refuse any output that resolves outside the Protocol's folder on disk, before
/// anything is created: [`YdfConfig::validate`] checks the paths by their names, and a
/// symbolic link inside the folder (`build` pointing elsewhere) could still carry a
/// write, or the model directory's replacement, out of it. A dangling link at a file
/// output itself is allowed, since the script renames its file over the link. A spec or
/// a version log, or a place one links to, is refused for every output.
pub(super) fn ydf_refuse_writes_outside(cfg: &YdfConfig, dir: &Path) -> Result<()> {
    let files = cfg.written_files();
    refuse_file_writes_outside("ydf", &files, dir)?;
    if let Some(model) = &cfg.model {
        let at = dir.join(crate::manifest::normalize_declared_path(model));
        if !crate::protocol_files::resolves_inside(dir, &at)? {
            return Err(write_resolves_outside("ydf", "model", model));
        }
        refuse_protected_dir("ydf", "model", model, dir)?;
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
    if let Some(tune) = &cfg.tune {
        let json = serde_json::to_string(tune).expect("validated tune values serialise as JSON");
        option("--tune-json", Some(json));
    }
    option("--tune-trials", cfg.tune_trials.map(|n| n.to_string()));
    option("--tune-folds", cfg.tune_folds.map(|n| n.to_string()));
    option("--tune-metric", cfg.tune_metric.clone());
    option("--tune-log", cfg.tune_log.as_deref().map(at));
    option("--select-features", cfg.select_features.clone());
    option("--select-metric", cfg.select_metric.clone());
    option(
        "--select-removal-ratio",
        cfg.select_removal_ratio.map(|r| r.to_string()),
    );
    option(
        "--select-removal-count",
        cfg.select_removal_count.map(|n| n.to_string()),
    );
    option(
        "--feature-selection-log",
        cfg.feature_selection_log.as_deref().map(at),
    );
    option("--out-of-fold", cfg.out_of_fold.as_deref().map(at));
    option("--folds", cfg.folds.map(|n| n.to_string()));
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}
