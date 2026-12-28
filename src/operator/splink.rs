//! splink (transform) — probabilistic record linkage with a model the Protocol
//! supplies. This operator holds no dataset's columns or model: the inputs, the
//! Splink settings JSON and the threshold all come from `with:`, and the frozen script scores the pairs with the model as given
//! (it never trains). `op: splink@1` addresses the exact script bytes embedded below.
//! Same uv-run substrate as the other frozen-script operators; runs in OutputMode::Inherit so the
//! script's refusals stream as they happen.

use std::path::Path;

use serde::Deserialize;
use serde_yaml::Value;

use crate::engine::StepOutput;
use crate::error::{Error, Result};

use super::packaged_script::{materialize_frozen_script, refuse_protected_writes, uv_run_args};
use super::process::{OutputMode, run_process};
use super::{OpAssets, OpContext, Operator};

/// The splink script, pinned into the binary. `@1` == these exact bytes.
const SPLINK_PY: &str = include_str!("../../operators/splink/splink.py");

/// The script cache directory `materialize_frozen_script` builds for this operator.
/// Test-only, for the same reason [`UMAP_PROJECT_CACHE_DIR`] is.
#[cfg(test)]
pub(super) const SPLINK_CACHE_DIR: &str = "arcform-op-splink-1.0.0";

pub(super) struct Splink;

/// One input: a Parquet file under the role the model's SQL and the output name it by.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct SplinkInput {
    role: String,
    path: String,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct SplinkConfig {
    /// The inputs, each a `reads` asset resolved against ctx.dir.
    inputs: Vec<SplinkInput>,
    /// The Splink settings JSON (a `reads` asset).
    model: String,
    /// The predictions Parquet (the `produces` asset).
    out: String,
    /// Keep pairs at or above this probability, in `[0, 1)`. Omitted from the argv
    /// when unset.
    #[serde(default)]
    threshold_match_probability: Option<f64>,
    /// Keep pairs at or above this weight. Omitted from the argv when unset.
    #[serde(default)]
    threshold_match_weight: Option<f64>,
}

impl SplinkConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("splink: invalid `with:` config: {}", e))
        })
    }

    /// Refuse, at manifest load, what is decidable without reading a file. The role
    /// and probability rules are the script's own, stated here so a manifest is
    /// refused before `uv` starts.
    pub(super) fn validate(&self) -> Result<()> {
        if self.inputs.is_empty() {
            return Err(Error::ManifestValidation(
                "splink: `inputs:` is empty — name at least one Parquet file to score, each \
                 with a `role` and a `path`"
                    .to_string(),
            ));
        }
        for (at, input) in self.inputs.iter().enumerate() {
            let mut chars = input.role.chars();
            let shaped = chars.next().is_some_and(|c| c.is_ascii_lowercase())
                && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
            if !shaped {
                return Err(Error::ManifestValidation(format!(
                    "splink: `inputs:` role {:?} is not a lowercase letter followed by \
                     lowercase letters, digits or underscores",
                    input.role
                )));
            }
            if self.inputs[..at].iter().any(|i| i.role == input.role) {
                return Err(Error::ManifestValidation(format!(
                    "splink: `inputs:` gives the role {:?} more than once — each input \
                     needs a role of its own",
                    input.role
                )));
            }
        }
        if self.threshold_match_probability.is_some() && self.threshold_match_weight.is_some() {
            return Err(Error::ManifestValidation(
                "splink: `threshold_match_probability` and `threshold_match_weight` are \
                 both set — set one, or neither to write every blocked pair"
                    .to_string(),
            ));
        }
        if let Some(p) = self.threshold_match_probability
            && !(0.0..1.0).contains(&p)
        {
            return Err(Error::ManifestValidation(format!(
                "splink: `threshold_match_probability: {}` is outside [0, 1)",
                p
            )));
        }
        if let Some(w) = self.threshold_match_weight
            && !w.is_finite()
        {
            return Err(Error::ManifestValidation(format!(
                "splink: `threshold_match_weight: {}` is not a finite number",
                w
            )));
        }
        Ok(())
    }
}

impl Operator for Splink {
    fn name(&self) -> &'static str {
        "splink"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = SplinkConfig::parse(with)?;
        cfg.validate()?;
        let mut assets = OpAssets::default();
        for input in &cfg.inputs {
            assets.record_reads(input.path.clone(), crate::asset_kind::AssetKind::File);
        }
        assets.record_reads(cfg.model.clone(), crate::asset_kind::AssetKind::File);
        assets.record_produces(cfg.out.clone(), crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = SplinkConfig::parse(with)?;
        cfg.validate()?;
        refuse_protected_writes("splink", &[("out", &cfg.out)], ctx.dir)?;
        let out = ctx.dir.join(&cfg.out);
        if let Some(parent) = out.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let args = splink_invocation(&cfg, ctx.dir)?;
        run_process("uv", &args, ctx, OutputMode::Inherit, "splink")
    }
}

/// The full argv `run` hands `uv`: materialise the frozen script and build its
/// arguments. One `--input ROLE=PATH` per input in manifest order, then the model and
/// the output, then the one threshold the manifest set, if any.
pub(super) fn splink_invocation(cfg: &SplinkConfig, dir: &Path) -> Result<Vec<String>> {
    let script = materialize_frozen_script("splink", "1.0.0", SPLINK_PY)?;
    let at = |p: &str| dir.join(p).display().to_string();
    let mut extra = Vec::new();
    for input in &cfg.inputs {
        extra.push("--input".to_string());
        extra.push(format!("{}={}", input.role, at(&input.path)));
    }
    extra.push("--model".to_string());
    extra.push(at(&cfg.model));
    extra.push("--out".to_string());
    extra.push(at(&cfg.out));
    if let Some(p) = cfg.threshold_match_probability {
        extra.push("--threshold-match-probability".to_string());
        extra.push(p.to_string());
    }
    if let Some(w) = cfg.threshold_match_weight {
        extra.push("--threshold-match-weight".to_string());
        extra.push(w.to_string());
    }
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}
