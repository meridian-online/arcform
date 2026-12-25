//! surprise (model) — learn from users' ratings of items with Surprise, and recommend.
//! The ratings table, its user, item and rating columns and the algorithm all come from
//! `with:`; the frozen script writes the top items for each user to `out`, and predicted
//! ratings to `predictions` when asked. `op: surprise@1` addresses the exact script
//! bytes embedded below.
//!
//! Why a managed environment: none of the vetted DuckDB extensions does collaborative
//! filtering, and no Rust crate in wide use does.

use std::path::Path;

use serde::Deserialize;
use serde_yaml::Value;

use crate::engine::StepOutput;
use crate::error::{Error, Result};

use super::packaged_script::{
    materialize_frozen_script_as, path_in, refuse_column_names, refuse_file_writes_outside,
    refuse_unsafe_writes, uv_run_args,
};
use super::process::{OutputMode, run_process};
use super::{OpAssets, OpContext, Operator};

/// The surprise script, pinned into the binary. `@1` == these exact bytes.
const SURPRISE_PY: &str = include_str!("../../operators/surprise/surprise_ratings.py");

/// The script's file name in its cache directory: never `surprise.py`, which would
/// shadow the `surprise` package (see [`materialize_frozen_script_as`]).
pub(super) const SURPRISE_SCRIPT_FILE: &str = "surprise_ratings.py";

/// The script cache directory `materialize_frozen_script` builds for this operator.
/// Test-only, for the same reason [`UMAP_PROJECT_CACHE_DIR`] is.
#[cfg(test)]
pub(super) const SURPRISE_CACHE_DIR: &str = "arcform-op-surprise-1.0.0";

/// The algorithms `surprise@1` learns with, as the script names them.
pub(super) const SURPRISE_ALGORITHMS: &[&str] = &["knn", "nmf", "svd"];

pub(super) struct Surprise;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct SurpriseConfig {
    /// The Parquet of known ratings (a `reads` asset).
    ratings: String,
    user: String,
    item: String,
    rating: String,
    /// One of [`SURPRISE_ALGORITHMS`]; the script's default when unset.
    algorithm: Option<String>,
    factors: Option<u64>,
    epochs: Option<u64>,
    seed: Option<u64>,
    top_n: Option<u64>,
    /// The top items for each user (a `produces` asset).
    out: String,
    /// The pairs to predict a rating for (a `reads` asset); every unrated pair when unset.
    pairs: Option<String>,
    /// The predicted ratings (a `produces` asset); not written when unset.
    predictions: Option<String>,
}

impl SurpriseConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("surprise: invalid `with:` config: {}", e))
        })
    }

    /// Refuse, at manifest load, what is decidable without reading a file. The script
    /// repeats each rule, so it refuses the same things when run outside arc.
    pub(super) fn validate(&self) -> Result<()> {
        let refuse = |why: String| Err(Error::ManifestValidation(format!("surprise: {why}")));
        let algorithm = self.algorithm.as_deref().unwrap_or("svd");
        if !SURPRISE_ALGORITHMS.contains(&algorithm) {
            return refuse(format!(
                "`algorithm: {algorithm}` is not one of {}",
                SURPRISE_ALGORITHMS.join(", ")
            ));
        }
        for (key, value, used) in [
            ("factors", self.factors, algorithm != "knn"),
            ("epochs", self.epochs, algorithm != "knn"),
            ("top_n", self.top_n, true),
        ] {
            if value.is_some() && !used {
                return refuse(format!("`{key}` is set, but `{algorithm}` does not use it"));
            }
            if value == Some(0) {
                return refuse(format!("`{key}: 0` must be at least 1"));
            }
        }
        if let Some(seed) = self.seed
            && seed > u64::from(u32::MAX)
        {
            return refuse(format!("`seed: {seed}` must be at most {}", u32::MAX));
        }
        if self.pairs.is_some() && self.predictions.is_none() {
            return refuse(
                "`pairs` is set without `predictions`, so its ratings would be written nowhere"
                    .to_string(),
            );
        }
        refuse_column_names(
            "surprise",
            &[
                ("user", Some(&self.user)),
                ("item", Some(&self.item)),
                ("rating", Some(&self.rating)),
            ],
        )?;
        for (key, column) in [("user", &self.user), ("item", &self.item)] {
            // DuckDB reads `Rank` and `rank` as one name.
            if ["rank", "predicted_rating"]
                .iter()
                .any(|w| w.eq_ignore_ascii_case(column))
            {
                return refuse(format!(
                    "`{key}: {column}` has the name of a column the step writes — rename it in \
                     a SQL step first"
                ));
            }
        }
        let reads: Vec<&String> = std::iter::once(&self.ratings).chain(&self.pairs).collect();
        let writes: Vec<&String> = std::iter::once(&self.out)
            .chain(&self.predictions)
            .collect();
        refuse_unsafe_writes("surprise", &reads, &writes)
    }
}

impl Operator for Surprise {
    fn name(&self) -> &'static str {
        "surprise"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = SurpriseConfig::parse(with)?;
        cfg.validate()?;
        let mut assets = OpAssets::default();
        for read in std::iter::once(&cfg.ratings).chain(&cfg.pairs) {
            assets.record_reads(read.clone(), crate::asset_kind::AssetKind::File);
        }
        for write in std::iter::once(&cfg.out).chain(&cfg.predictions) {
            assets.record_produces(write.clone(), crate::asset_kind::AssetKind::File);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = SurpriseConfig::parse(with)?;
        cfg.validate()?;
        let mut writes = vec![("out", cfg.out.as_str())];
        writes.extend(cfg.predictions.as_deref().map(|p| ("predictions", p)));
        refuse_file_writes_outside("surprise", &writes, ctx.dir)?;
        for (_, path) in writes {
            if let Some(parent) = ctx.dir.join(path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let args = surprise_invocation(&cfg, ctx.dir)?;
        run_process("uv", &args, ctx, OutputMode::Inherit, "surprise")
    }
}

/// The full argv `run` hands `uv`, built as [`statsforecast_invocation`] builds its own.
pub(super) fn surprise_invocation(cfg: &SurpriseConfig, dir: &Path) -> Result<Vec<String>> {
    let script =
        materialize_frozen_script_as("surprise", "1.0.0", SURPRISE_SCRIPT_FILE, SURPRISE_PY)?;
    let mut extra = Vec::new();
    let mut option = |flag: &str, value: Option<String>| {
        extra.extend(value.map(|value| format!("{flag}={value}")));
    };
    option("--ratings", Some(path_in(dir, &cfg.ratings)));
    option("--user", Some(cfg.user.clone()));
    option("--item", Some(cfg.item.clone()));
    option("--rating", Some(cfg.rating.clone()));
    option("--algorithm", cfg.algorithm.clone());
    option("--factors", cfg.factors.map(|n| n.to_string()));
    option("--epochs", cfg.epochs.map(|n| n.to_string()));
    option("--seed", cfg.seed.map(|n| n.to_string()));
    option("--top-n", cfg.top_n.map(|n| n.to_string()));
    option("--out", Some(path_in(dir, &cfg.out)));
    option("--pairs", cfg.pairs.as_deref().map(|p| path_in(dir, p)));
    option(
        "--predictions",
        cfg.predictions.as_deref().map(|p| path_in(dir, p)),
    );
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}
