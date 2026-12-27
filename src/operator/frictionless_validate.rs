//! frictionless_validate (gate) — puts a Data Package descriptor through the
//! Frictionless reference implementation in Python, rather than arc's own
//! reading of it.
//!
//! THE TIER: DuckDB extension first, then Rust, and a managed Python environment
//! (`uv`) only when the tiers above cannot carry the work. Frictionless's
//! reference implementation is a Python library; reimplementing its validation
//! in Rust or DuckDB would validate against arc's reading rather than the
//! standard's own implementation.
//!
//! The script is named `frictionless_validate.py` (never `frictionless.py`,
//! which would shadow `import frictionless` because `uv run --script` puts the
//! script's directory first on `sys.path`). It runs with `OutputMode::Capture`
//! so its refusal notes and version-mismatch errors land in `StepFailed.stderr`
//! on failure and accounted refusals are printed once the step succeeds.

use std::path::Path;

use serde::Deserialize;
use serde_yaml::Value;

use crate::engine::StepOutput;
use crate::error::{Error, Result};

use super::packaged_script::{materialize_frozen_script, uv_run_args};
use super::process::{OutputMode, run_process};
use super::{OpAssets, OpContext, Operator};

/// The validation script, pinned into the binary. `@1` == these exact bytes.
pub(super) const FRICTIONLESS_VALIDATE_PY: &str =
    include_str!("../../operators/frictionless_validate/frictionless_validate.py");

/// The script cache directory `materialize_frozen_script` builds for this
/// operator. Test-only, for the same reason [`UMAP_PROJECT_CACHE_DIR`] is.
#[cfg(test)]
pub(super) const FRICTIONLESS_VALIDATE_CACHE_DIR: &str = "arcform-op-frictionless_validate-1.0.0";

pub(super) struct FrictionlessValidate;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct FrictionlessValidateConfig {
    /// Data Package descriptor JSON file to validate (a `reads` asset).
    descriptor: String,
    /// Optional JSON file listing version-pinned expected rejections (a `reads`
    /// asset when set).
    #[serde(default)]
    rejections: Option<String>,
}

impl FrictionlessValidateConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!(
                "frictionless_validate: invalid `with:` config: {}",
                e
            ))
        })?;
        if cfg.descriptor.trim().is_empty() {
            return Err(Error::ManifestValidation(
                "frictionless_validate: `descriptor` must be a non-empty path".to_string(),
            ));
        }
        if let Some(rejections) = &cfg.rejections
            && rejections.trim().is_empty()
        {
            return Err(Error::ManifestValidation(
                "frictionless_validate: `rejections` must be a non-empty path when set".to_string(),
            ));
        }
        Ok(cfg)
    }
}

impl Operator for FrictionlessValidate {
    fn name(&self) -> &'static str {
        "frictionless_validate"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = FrictionlessValidateConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.descriptor.clone(), crate::asset_kind::AssetKind::File);
        if let Some(rejections) = &cfg.rejections {
            assets.record_reads(rejections.clone(), crate::asset_kind::AssetKind::File);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = FrictionlessValidateConfig::parse(with)?;
        let args = frictionless_validate_invocation(&cfg, ctx.dir)?;
        run_process(
            "uv",
            &args,
            ctx,
            OutputMode::Capture,
            "frictionless_validate",
        )
    }
}

/// The full argv `run` hands `uv`: materialise the frozen script and pass
/// `--descriptor` plus `--rejections` when configured.
pub(super) fn frictionless_validate_invocation(
    cfg: &FrictionlessValidateConfig,
    dir: &Path,
) -> Result<Vec<String>> {
    let script =
        materialize_frozen_script("frictionless_validate", "1.0.0", FRICTIONLESS_VALIDATE_PY)?;
    let mut extra = vec![
        "--descriptor".to_string(),
        dir.join(&cfg.descriptor).display().to_string(),
    ];
    if let Some(rejections) = &cfg.rejections {
        extra.push("--rejections".to_string());
        extra.push(dir.join(rejections).display().to_string());
    }
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}
