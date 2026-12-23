//! `mlp_train@1` (model): train a small neural network with scikit-learn, save it, and
//! score a table with it when asked. `op: mlp_train@1` addresses the exact script bytes
//! embedded below.
//!
//! It runs Python under `uv` because no vetted DuckDB extension trains a multilayer
//! perceptron for both classification and regression, and the Rust crates that could are
//! frameworks to write a training method in, not one that is ready to use.

use std::path::Path;

use serde::Deserialize;
use serde_yaml::Value;

use super::{OpAssets, OpContext, Operator, OutputMode};
use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::manifest::{
    normalize_declared_path, normalized_paths_overlap, validate_relative_output_paths,
};

const NAME: &str = "mlp_train";

/// The script, pinned into the binary. `@1` == these exact bytes.
const SCRIPT: &str = include_str!("../../operators/mlp_train/mlp_train.py");

/// The script cache directory `materialize_frozen_script` builds for this operator.
#[cfg(test)]
pub(super) const CACHE_DIR: &str = "arcform-op-mlp_train-1.0.0";

/// What the network learns to predict, how its units respond and how it is trained, as
/// the script names them.
pub(super) const TASKS: &[&str] = &["classification", "regression"];
pub(super) const ACTIVATIONS: &[&str] = &["identity", "logistic", "relu", "tanh"];
pub(super) const SOLVERS: &[&str] = &["adam", "lbfgs", "sgd"];

/// The largest seed scikit-learn's random generator takes.
const MAX_SEED: u64 = u32::MAX as u64;

pub(super) struct MlpTrain;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct MlpTrainConfig {
    /// The training Parquet (a `reads` asset).
    train: String,
    /// The column the network learns to predict.
    label: String,
    /// The directory the trained network is saved to (a `produces` asset).
    model: String,
    /// One of [`TASKS`]; the script's default when unset, as for each option below.
    task: Option<String>,
    /// The columns learnt from. Unset: every column but the label.
    features: Option<Vec<String>>,
    /// How many units each hidden layer has, from the input side.
    hidden_layers: Option<Vec<u64>>,
    /// One of [`ACTIVATIONS`].
    activation: Option<String>,
    /// One of [`SOLVERS`].
    solver: Option<String>,
    max_iter: Option<u64>,
    /// The share of the training rows held back to decide when to stop.
    validation_fraction: Option<f64>,
    seed: Option<u64>,
    /// The Parquet scored (a `reads` asset); `train` when unset. Needs `out`.
    score: Option<String>,
    /// The predictions Parquet (a `produces` asset). Unset: nothing is scored.
    out: Option<String>,
    prediction_column: Option<String>,
}

impl MlpTrainConfig {
    /// Read the configuration, refusing at manifest load what is decidable without
    /// reading a file. The script repeats the rules its own options can break, so it
    /// refuses the same values when run outside arc.
    pub(super) fn parse(with: &Value) -> Result<Self> {
        let refuse = |why: String| Err(Error::ManifestValidation(format!("{NAME}: {why}")));
        let cfg: Self = match serde_yaml::from_value(with.clone()) {
            Ok(cfg) => cfg,
            Err(e) => return refuse(format!("invalid `with:` config: {e}")),
        };
        for (key, value, allowed) in [
            ("task", &cfg.task, TASKS),
            ("activation", &cfg.activation, ACTIVATIONS),
            ("solver", &cfg.solver, SOLVERS),
        ] {
            if let Some(value) = value
                && !allowed.contains(&value.as_str())
            {
                return refuse(format!(
                    "`{key}: {value}` is not one of {}",
                    allowed.join(", ")
                ));
            }
        }
        super::refuse_label_and_features(NAME, &cfg.label, cfg.features.as_deref())?;
        match cfg.hidden_layers.as_deref() {
            Some([]) => {
                return refuse(
                    "`hidden_layers` is empty; leave it out for one layer of 100 units".to_string(),
                );
            }
            Some(layers) if layers.contains(&0) => {
                return refuse(
                    "`hidden_layers` holds 0; a layer needs at least 1 unit".to_string(),
                );
            }
            _ => {}
        }
        if cfg.max_iter == Some(0) {
            return refuse("`max_iter: 0` must be at least 1".to_string());
        }
        if let Some(fraction) = cfg.validation_fraction {
            if !(fraction > 0.0 && fraction < 1.0) {
                return refuse(format!(
                    "`validation_fraction: {fraction}` must be between 0 and 1"
                ));
            }
            if cfg.solver.as_deref() == Some("lbfgs") {
                return refuse(
                    "`validation_fraction` is set, but lbfgs trains on every row at once and \
                     holds none back"
                        .to_string(),
                );
            }
        }
        if let Some(seed) = cfg.seed.filter(|&seed| seed > MAX_SEED) {
            return refuse(format!("`seed: {seed}` must be at most {MAX_SEED}"));
        }
        if cfg.out.is_none() {
            for (key, set) in [
                ("score", cfg.score.is_some()),
                ("prediction_column", cfg.prediction_column.is_some()),
            ] {
                if set {
                    return refuse(format!(
                        "`{key}` is set without `out`, so its predictions would be written \
                         nowhere"
                    ));
                }
            }
        }
        if cfg.prediction_column.as_deref() == Some("") {
            return refuse("`prediction_column` is empty".to_string());
        }
        // The model directory is replaced whole on every run, so it stays inside the
        // Protocol's folder and clear of what the step reads.
        let written: Vec<String> = std::iter::once(&cfg.model)
            .chain(&cfg.out)
            .cloned()
            .collect();
        validate_relative_output_paths(&written, "mlp_train: with")?;
        for read in std::iter::once(&cfg.train).chain(&cfg.score) {
            let read_at = normalize_declared_path(read);
            if let Some(over) = written
                .iter()
                .find(|w| normalized_paths_overlap(&read_at, &normalize_declared_path(w)))
            {
                return refuse(format!(
                    "{over:?} is written over {read:?}, which the step reads"
                ));
            }
        }
        Ok(cfg)
    }
}

impl Operator for MlpTrain {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = MlpTrainConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.train, AssetKind::File);
        if let Some(score) = cfg.score {
            assets.record_reads(score, AssetKind::File);
        }
        assets.record_produces(cfg.model, AssetKind::Directory);
        if let Some(out) = cfg.out {
            assets.record_produces(out, AssetKind::File);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = MlpTrainConfig::parse(with)?;
        // A symbolic link inside the folder could still carry a write out of it. The
        // script renames its file over a link at `out` itself, but refuses one at `model`.
        let model = ctx.dir.join(normalize_declared_path(&cfg.model));
        let mut inside = vec![(
            "model",
            &cfg.model,
            crate::protocol_files::resolves_inside(ctx.dir, &model)?,
        )];
        if let Some(out) = &cfg.out {
            let at = ctx.dir.join(normalize_declared_path(out));
            inside.push((
                "out",
                out,
                crate::protocol_files::resolves_inside_for_replace(ctx.dir, &at)?,
            ));
        }
        if let Some((key, path, _)) = inside.into_iter().find(|(_, _, inside)| !inside) {
            return Err(super::write_leaves_protocol(NAME, key, path));
        }
        super::run_process(
            "uv",
            &invocation(&cfg, ctx.dir)?,
            ctx,
            OutputMode::Inherit,
            NAME,
        )
    }
}

/// The full argv `run` hands `uv`: the frozen script and its arguments, each optional
/// one only when the manifest set it, so the script's defaults are the one place they are
/// applied. A value goes in one argument with its flag, so a column named `-x` is not
/// read as an option.
pub(super) fn invocation(cfg: &MlpTrainConfig, dir: &Path) -> Result<Vec<String>> {
    let script = super::materialize_frozen_script(NAME, "1.0.0", SCRIPT)?;
    let at = |p: &String| dir.join(normalize_declared_path(p)).display().to_string();
    let mut extra = Vec::new();
    let mut option = |flag: &str, value: Option<String>| {
        extra.extend(value.map(|value| format!("{flag}={value}")));
    };
    option("--train", Some(at(&cfg.train)));
    option("--label", Some(cfg.label.clone()));
    option("--model", Some(at(&cfg.model)));
    option("--task", cfg.task.clone());
    for feature in cfg.features.iter().flatten() {
        option("--feature", Some(feature.clone()));
    }
    for units in cfg.hidden_layers.iter().flatten() {
        option("--hidden-layer", Some(units.to_string()));
    }
    option("--activation", cfg.activation.clone());
    option("--solver", cfg.solver.clone());
    option("--max-iter", cfg.max_iter.map(|n| n.to_string()));
    option(
        "--validation-fraction",
        cfg.validation_fraction.map(|f| f.to_string()),
    );
    option("--seed", cfg.seed.map(|n| n.to_string()));
    option("--score", cfg.score.as_ref().map(at));
    option("--out", cfg.out.as_ref().map(at));
    option("--prediction-column", cfg.prediction_column.clone());
    Ok(super::uv_run_args(&script.to_string_lossy(), &extra))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(extra: &str) -> Value {
        serde_yaml::from_str(&format!(
            "train: build/train.parquet\nlabel: kind\nmodel: build/net\n{extra}"
        ))
        .unwrap()
    }

    #[test]
    fn it_reads_the_tables_and_writes_the_model_and_the_predictions() {
        let assets = MlpTrain
            .assets(&with("score: build/new.parquet\nout: build/out.parquet"))
            .unwrap();
        assert_eq!(assets.reads, ["build/train.parquet", "build/new.parquet"]);
        assert_eq!(assets.produces, ["build/net", "build/out.parquet"]);
        assert_eq!(assets.kinds["build/net"], AssetKind::Directory);
        let bare = MlpTrain.assets(&with("")).unwrap();
        assert_eq!(bare.reads, ["build/train.parquet"]);
        assert_eq!(bare.produces, ["build/net"]);
    }

    #[test]
    fn it_refuses_what_the_script_would_before_uv_starts() {
        for (extra, says) in [
            ("task: ranking", "`task: ranking`"),
            ("activation: swish", "`activation: swish`"),
            ("solver: rmsprop", "`solver: rmsprop`"),
            ("features: []", "leave it out"),
            ("features: [size, kind]", "is the label"),
            ("features: [size, size]", "more than once"),
            ("hidden_layers: []", "one layer of 100"),
            ("hidden_layers: [8, 0]", "at least 1 unit"),
            ("max_iter: 0", "at least 1"),
            ("validation_fraction: 0", "between 0 and 1"),
            ("validation_fraction: 1.0", "between 0 and 1"),
            ("validation_fraction: .nan", "between 0 and 1"),
            ("solver: lbfgs\nvalidation_fraction: 0.1", "holds none back"),
            ("seed: 4294967296", "at most 4294967295"),
            ("score: build/new.parquet", "`score` is set without `out`"),
            (
                "prediction_column: guess",
                "`prediction_column` is set without `out`",
            ),
            (
                "out: o.parquet\nprediction_column: ''",
                "`prediction_column` is empty",
            ),
            ("threads: 4", "unknown field"),
        ] {
            let err = MlpTrainConfig::parse(&with(extra)).unwrap_err().to_string();
            assert!(err.contains(says), "{extra}: {err}");
        }
    }

    /// The model directory is replaced whole on every run, so neither it nor the
    /// predictions may name a path outside the Protocol, or one the step reads.
    #[test]
    fn it_writes_only_inside_the_protocol_and_never_over_what_it_reads() {
        for (model, out) in [
            ("..", "o.parquet"),
            ("/tmp/net", "o.parquet"),
            (".", "o.parquet"),
            ("build", "o.parquet"),
            ("net", "net/o.parquet"),
            ("net", "../o.parquet"),
            ("net", "./build/train.parquet"),
        ] {
            let with: Value = serde_yaml::from_str(&format!(
                "train: build/train.parquet\nlabel: kind\nmodel: {model}\nout: {out}"
            ))
            .unwrap();
            assert!(MlpTrainConfig::parse(&with).is_err(), "{model}, {out}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn it_refuses_a_write_a_symbolic_link_carries_outside_the_protocol() {
        let protocol = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), protocol.path().join("away")).unwrap();
        let env = std::collections::HashMap::new();
        let ctx = crate::operator::tests::test_ctx(protocol.path(), &env);
        for (key, model, out) in [
            ("model", "away/net", "out.parquet"),
            ("out", "net", "away/out.parquet"),
        ] {
            let with: Value = serde_yaml::from_str(&format!(
                "train: t.parquet\nlabel: kind\nmodel: {model}\nout: {out}"
            ))
            .unwrap();
            let err = MlpTrain.run(&with, &ctx).unwrap_err().to_string();
            assert!(
                err.contains(&format!("`{key}: ")) && err.contains("outside the Protocol"),
                "{err}"
            );
            assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn the_argv_carries_each_key_set_in_order_and_no_other() {
        let args = |extra: &str| {
            let cfg = MlpTrainConfig::parse(&with(extra)).unwrap();
            invocation(&cfg, Path::new("proto")).unwrap()[3..].to_vec()
        };
        let required = [
            "--train=proto/build/train.parquet",
            "--label=kind",
            "--model=proto/build/net",
        ];
        assert_eq!(args(""), required);
        let all = args(
            "task: regression\nfeatures: [-x, b]\nhidden_layers: [16, 8]\nactivation: tanh\n\
             solver: sgd\nmax_iter: 50\nvalidation_fraction: 0.25\nseed: 7\n\
             score: new.parquet\nout: o.parquet\nprediction_column: guess",
        );
        assert_eq!(all[..3], required);
        assert_eq!(
            all[3..],
            [
                "--task=regression",
                "--feature=-x",
                "--feature=b",
                "--hidden-layer=16",
                "--hidden-layer=8",
                "--activation=tanh",
                "--solver=sgd",
                "--max-iter=50",
                "--validation-fraction=0.25",
                "--seed=7",
                "--score=proto/new.parquet",
                "--out=proto/o.parquet",
                "--prediction-column=guess",
            ]
        );
    }
}
