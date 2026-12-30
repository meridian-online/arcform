//! `ydf_analyze@1` (model): explain a saved decision forest that `ydf@1` wrote, through
//! variable importances, partial dependence grids, per-row TreeSHAP values, or a
//! readable node-and-text tree structure. `op: ydf_analyze@1` addresses the exact script
//! bytes embedded below.
//!
//! It runs Python under `uv` because YDF's own interface is its Python package: no
//! DuckDB extension and no Rust crate reads or explains a YDF model.

use std::path::Path;

use serde::Deserialize;
use serde_yaml::Value;

use super::packaged_script::{
    materialize_frozen_script, path_in, refuse_file_writes_outside, refuse_unsafe_writes,
    uv_run_args,
};
use super::process::{OutputMode, run_process};
use super::{OpAssets, OpContext, Operator};
use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::manifest::normalize_declared_path;

const NAME: &str = "ydf_analyze";

/// The script, pinned into the binary. `@1` == these exact bytes.
pub(super) const SCRIPT: &str = include_str!("../../operators/ydf_analyze/ydf_analyze.py");

/// The script cache directory `materialize_frozen_script` builds for this operator.
#[cfg(test)]
pub(super) const CACHE_DIR: &str = "arcform-op-ydf_analyze-1.0.0";

/// The explanation modes `ydf_analyze@1` supports.
pub(super) const MODES: &[&str] = &["partial_dependence", "shap", "structure", "importance"];

pub(super) struct YdfAnalyze;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct YdfAnalyzeConfig {
    /// The directory holding the saved YDF model (a `reads` asset).
    model: String,
    /// Explanation mode: `importance`, `partial_dependence`, `shap`, or `structure`.
    mode: String,
    /// The output Parquet table (a `produces` asset).
    out: String,
    /// Optional Parquet table read by `partial_dependence`, `shap`, or permutation `importance`.
    data: Option<String>,
    /// Optional subset of model features for `partial_dependence`.
    features: Option<Vec<String>>,
    /// Number of grid points per numerical feature in `partial_dependence` (default 20).
    num_bins: Option<u64>,
    /// Permutation rounds when `data` is supplied in `importance` (default 1).
    permutation_rounds: Option<u64>,
    /// Optional limit on the number of trees inspected in `structure`.
    max_trees: Option<u64>,
    /// Optional limit on node depth inspected in `structure`.
    max_depth: Option<u64>,
}

impl YdfAnalyzeConfig {
    /// Read the configuration, refusing at manifest load what is decidable without
    /// reading a file.
    pub(super) fn parse(with: &Value) -> Result<Self> {
        let refuse = |why: String| Err(Error::ManifestValidation(format!("{NAME}: {why}")));
        let cfg: Self = match serde_yaml::from_value(with.clone()) {
            Ok(cfg) => cfg,
            Err(e) => return refuse(format!("invalid `with:` config: {e}")),
        };
        if !MODES.contains(&cfg.mode.as_str()) {
            return refuse(format!(
                "`mode: {}` is not one of {}",
                cfg.mode,
                MODES.join(", ")
            ));
        }
        let mode = cfg.mode.as_str();
        if matches!(mode, "partial_dependence" | "shap") && cfg.data.is_none() {
            return refuse(format!("`mode: {mode}` requires `data`"));
        }
        if mode == "structure" && cfg.data.is_some() {
            return refuse("`mode: structure` takes no `data`".to_string());
        }
        if let Some(features) = &cfg.features {
            if features.is_empty() {
                return refuse(
                    "`features` is empty — leave it out to explain every model feature".to_string(),
                );
            }
            for (at, feature) in features.iter().enumerate() {
                if feature.is_empty() {
                    return refuse("`features` holds an empty column name".to_string());
                }
                if features[..at].contains(feature) {
                    return refuse(format!("feature {feature:?} is named more than once"));
                }
            }
        }
        if let Some(bins) = cfg.num_bins
            && bins < 2
        {
            return refuse("`num_bins` must be at least 2".to_string());
        }
        if let Some(rounds) = cfg.permutation_rounds
            && rounds < 1
        {
            return refuse("`permutation_rounds` must be at least 1".to_string());
        }
        if let Some(max_trees) = cfg.max_trees
            && max_trees < 1
        {
            return refuse("`max_trees` must be at least 1".to_string());
        }
        if let Some(max_depth) = cfg.max_depth
            && max_depth < 1
        {
            return refuse("`max_depth` must be at least 1".to_string());
        }
        let reads: Vec<&String> = std::iter::once(&cfg.model).chain(&cfg.data).collect();
        refuse_unsafe_writes(NAME, &reads, &[&cfg.out])?;
        Ok(cfg)
    }
}

impl Operator for YdfAnalyze {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = YdfAnalyzeConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.model, AssetKind::Directory);
        if let Some(data) = cfg.data {
            assets.record_reads(data, AssetKind::File);
        }
        assets.record_produces(cfg.out, AssetKind::File);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = YdfAnalyzeConfig::parse(with)?;
        refuse_file_writes_outside(NAME, &[("out", &cfg.out)], ctx.dir)?;
        let out = ctx.dir.join(normalize_declared_path(&cfg.out));
        if let Some(parent) = out.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        run_process(
            "uv",
            &invocation(&cfg, ctx.dir)?,
            ctx,
            OutputMode::Inherit,
            NAME,
        )
    }
}

/// The full argv `run` hands `uv`: the frozen script and its arguments.
pub(super) fn invocation(cfg: &YdfAnalyzeConfig, dir: &Path) -> Result<Vec<String>> {
    let script = materialize_frozen_script(NAME, "1.0.0", SCRIPT)?;
    let mut extra = vec![
        "--model".to_string(),
        path_in(dir, &cfg.model),
        "--mode".to_string(),
        cfg.mode.clone(),
        "--out".to_string(),
        path_in(dir, &cfg.out),
    ];
    if let Some(data) = &cfg.data {
        extra.push("--data".to_string());
        extra.push(path_in(dir, data));
    }
    for feature in cfg.features.iter().flatten() {
        extra.push("--feature".to_string());
        extra.push(feature.clone());
    }
    if let Some(bins) = cfg.num_bins {
        extra.push("--num-bins".to_string());
        extra.push(bins.to_string());
    }
    if let Some(rounds) = cfg.permutation_rounds {
        extra.push("--permutation-rounds".to_string());
        extra.push(rounds.to_string());
    }
    if let Some(max_trees) = cfg.max_trees {
        extra.push("--max-trees".to_string());
        extra.push(max_trees.to_string());
    }
    if let Some(max_depth) = cfg.max_depth {
        extra.push("--max-depth".to_string());
        extra.push(max_depth.to_string());
    }
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(yaml: &str) -> Value {
        serde_yaml::from_str(yaml).unwrap()
    }

    #[test]
    fn it_reads_the_model_and_optional_data_and_writes_out() {
        let assets = YdfAnalyze
            .assets(&with(
                "model: build/m\nmode: structure\nout: build/s.parquet",
            ))
            .unwrap();
        assert_eq!(assets.reads, ["build/m"]);
        assert_eq!(assets.kinds["build/m"], AssetKind::Directory);
        assert_eq!(assets.produces, ["build/s.parquet"]);

        let assets = YdfAnalyze
            .assets(&with(
                "model: build/m\nmode: shap\ndata: build/d.parquet\nout: build/shap.parquet",
            ))
            .unwrap();
        assert_eq!(assets.reads, ["build/m", "build/d.parquet"]);
        assert_eq!(assets.produces, ["build/shap.parquet"]);
    }

    #[test]
    fn it_refuses_invalid_mode_option_combinations() {
        for (yaml, says) in [
            ("model: m\nmode: bogus\nout: o.parquet", "not one of"),
            ("model: m\nmode: shap\nout: o.parquet", "requires `data`"),
            (
                "model: m\nmode: partial_dependence\nout: o.parquet",
                "requires `data`",
            ),
            (
                "model: m\nmode: structure\ndata: d.parquet\nout: o.parquet",
                "takes no `data`",
            ),
            (
                "model: m\nmode: importance\npermutation_rounds: 0\nout: o.parquet",
                "at least 1",
            ),
            (
                "model: m\nmode: partial_dependence\ndata: d.parquet\nfeatures: [x, x]\nout: o.parquet",
                "named more than once",
            ),
            (
                "model: m\nmode: partial_dependence\ndata: d.parquet\nnum_bins: 1\nout: o.parquet",
                "at least 2",
            ),
            (
                "model: m\nmode: structure\nmax_trees: 0\nout: o.parquet",
                "at least 1",
            ),
        ] {
            let err = YdfAnalyzeConfig::parse(&with(yaml))
                .unwrap_err()
                .to_string();
            assert!(err.contains(says), "{yaml}: {err}");
        }
    }

    #[test]
    fn it_writes_only_inside_the_protocol_and_never_over_what_it_reads() {
        for (out, says) in [
            ("../out.parquet", ".."),
            ("/tmp/out.parquet", "/tmp/out.parquet"),
            ("d.parquet", "which the step reads"),
            ("m/out.parquet", "which the step reads"),
        ] {
            let err = YdfAnalyzeConfig::parse(&with(&format!(
                "model: m/\nmode: shap\ndata: ./d.parquet\nout: {out}"
            )))
            .unwrap_err()
            .to_string();
            assert!(err.contains(says), "{out}: {err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn it_refuses_a_write_a_symbolic_link_carries_outside_the_protocol() {
        let protocol = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), protocol.path().join("build")).unwrap();
        let env = std::collections::HashMap::new();
        let ctx = crate::operator::tests::test_ctx(protocol.path(), &env);
        let err = YdfAnalyze
            .run(
                &with("model: m\nmode: structure\nout: build/out.parquet"),
                &ctx,
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("outside the Protocol"), "{err}");
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }
}
