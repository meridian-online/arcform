//! `ydf_apply@1` (model): score a table with a decision forest `ydf@1` saved, without
//! its training data. `op: ydf_apply@1` addresses the exact script bytes embedded below.
//!
//! It is an operator of its own because `ydf@1` is frozen, and that step always trains.
//! It runs Python under `uv` because YDF's own interface is its Python package: no
//! DuckDB extension and no Rust crate reads a YDF model.

use std::path::Path;

use serde::Deserialize;
use serde_yaml::Value;

use super::packaged_script::{materialize_frozen_script, uv_run_args};
use super::process::{OutputMode, run_process};
use super::{OpAssets, OpContext, Operator};
use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::manifest::{
    normalize_declared_path, normalized_paths_overlap, validate_relative_output_paths,
};

const NAME: &str = "ydf_apply";

/// The script, pinned into the binary. `@1` == these exact bytes.
pub(super) const SCRIPT: &str = include_str!("../../operators/ydf_apply/ydf_apply.py");

/// The script cache directory `materialize_frozen_script` builds for this operator.
#[cfg(test)]
pub(super) const CACHE_DIR: &str = "arcform-op-ydf_apply-1.0.0";

pub(super) struct YdfApply;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct YdfApplyConfig {
    /// The directory holding the saved model (a `reads` asset).
    model: String,
    /// The Parquet scored (a `reads` asset).
    score: String,
    /// The predictions Parquet (a `produces` asset).
    out: String,
    #[serde(default)]
    prediction_column: Option<String>,
}

impl YdfApplyConfig {
    /// Read the configuration, refusing at manifest load what is decidable without
    /// reading a file.
    pub(super) fn parse(with: &Value) -> Result<Self> {
        let refuse = |why: String| Err(Error::ManifestValidation(format!("{NAME}: {why}")));
        let cfg: Self = match serde_yaml::from_value(with.clone()) {
            Ok(cfg) => cfg,
            Err(e) => return refuse(format!("invalid `with:` config: {e}")),
        };
        if cfg.prediction_column.as_deref() == Some("") {
            return refuse("`prediction_column` is empty".to_string());
        }
        validate_relative_output_paths(std::slice::from_ref(&cfg.out), "ydf_apply: with")?;
        let out = normalize_declared_path(&cfg.out);
        for read in [&cfg.model, &cfg.score] {
            if normalized_paths_overlap(&normalize_declared_path(read), &out) {
                return refuse(format!(
                    "{:?} is written over {read:?}, which the step reads",
                    cfg.out
                ));
            }
        }
        Ok(cfg)
    }
}

impl Operator for YdfApply {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = YdfApplyConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.model, AssetKind::Directory);
        assets.record_reads(cfg.score, AssetKind::File);
        assets.record_produces(cfg.out, AssetKind::File);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = YdfApplyConfig::parse(with)?;
        // A symbolic link inside the folder could still carry the write out of it.
        let out = ctx.dir.join(normalize_declared_path(&cfg.out));
        if !crate::protocol_files::resolves_inside_for_replace(ctx.dir, &out)? {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: `out: {}` resolves outside the Protocol's folder through a symbolic \
                 link, and the step writes only inside it",
                cfg.out
            )));
        }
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
pub(super) fn invocation(cfg: &YdfApplyConfig, dir: &Path) -> Result<Vec<String>> {
    let script = materialize_frozen_script(NAME, "1.0.0", SCRIPT)?;
    let mut extra = Vec::new();
    for (flag, path) in [
        ("--model", &cfg.model),
        ("--score", &cfg.score),
        ("--out", &cfg.out),
    ] {
        extra.push(flag.to_string());
        extra.push(
            dir.join(normalize_declared_path(path))
                .display()
                .to_string(),
        );
    }
    if let Some(column) = &cfg.prediction_column {
        extra.push("--prediction-column".to_string());
        extra.push(column.clone());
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
    fn it_reads_the_model_and_the_table_and_writes_the_predictions() {
        let assets = YdfApply
            .assets(&with(
                "model: build/m\nscore: build/new.parquet\nout: build/out.parquet",
            ))
            .unwrap();
        assert_eq!(assets.reads, ["build/m", "build/new.parquet"]);
        assert_eq!(assets.kinds["build/m"], AssetKind::Directory);
        assert_eq!(assets.produces, ["build/out.parquet"]);
    }

    #[test]
    fn it_writes_only_inside_the_protocol_and_never_over_what_it_reads() {
        for (out, says) in [
            ("../out.parquet", ".."),
            ("/tmp/out.parquet", "/tmp/out.parquet"),
            ("new.parquet", "which the step reads"),
            ("m/out.parquet", "which the step reads"),
        ] {
            let err = YdfApplyConfig::parse(&with(&format!(
                "model: m/\nscore: ./new.parquet\nout: {out}"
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
        let err = YdfApply
            .run(
                &with("model: m\nscore: new.parquet\nout: build/out.parquet"),
                &ctx,
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("outside the Protocol"), "{err}");
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }
}
