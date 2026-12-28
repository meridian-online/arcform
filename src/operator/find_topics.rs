//! `find_topics@1` (model) — discover topics across a text column using scikit-learn's
//! latent Dirichlet allocation, writing both the top terms per topic (`out`) and each
//! document's mixture weights across topics (`weights`). `op: find_topics@1` addresses
//! the exact frozen script bytes embedded below.
//!
//! Why a managed environment: arc's vetted DuckDB extensions hold no topic modelling,
//! and crates.io has no maintained latent Dirichlet allocation crate.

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

/// The topic modelling script, pinned into the binary. `@1` == these exact bytes.
const FIND_TOPICS_PY: &str = include_str!("../../operators/find_topics/find_topics.py");

/// The script's file name in its cache directory.
pub(super) const FIND_TOPICS_SCRIPT_FILE: &str = "find_topics.py";

/// Accepted `stop_words` choices, shared with the operator's JSON Schema.
pub(super) const FIND_TOPICS_STOP_WORDS: &[&str] = &["english", "none"];

/// Columns `find_topics.py` always writes into `weights`, so `id` may not collide with them.
const WEIGHTS_FIXED_COLUMNS: &[&str] = &["topic", "weight"];

pub(super) struct FindTopics;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct FindTopicsConfig {
    /// Parquet file holding the texts (a `reads` asset).
    input: String,
    /// Column of `input` holding each document's text.
    column: String,
    /// Optional document identifier column carried into `weights`.
    id: Option<String>,
    /// Number of topics to find (at least 2).
    topics: u64,
    /// How many top terms to write per topic in `out`. Unset: script default (10).
    top_words: Option<u64>,
    /// Maximum vocabulary size kept. Unset: script default (5000).
    max_features: Option<u64>,
    /// Minimum number of documents a term must appear in. Unset: script default (2).
    min_df: Option<u64>,
    /// Maximum fraction of documents a term may appear in, in `(0, 1]`. Unset: script default (0.95).
    max_df: Option<f64>,
    /// Stop-word list (`english` or `none`). Unset: script default (`english`).
    stop_words: Option<String>,
    /// Maximum EM passes over the corpus. Unset: script default (20).
    max_iter: Option<u64>,
    /// Random seed in `0..=2^32-1`. Unset: script default (123456).
    seed: Option<u64>,
    /// Destination Parquet for topics and their top terms (a `produces` asset).
    out: String,
    /// Destination Parquet for each document's topic weights (a `produces` asset).
    weights: String,
}

impl FindTopicsConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("find_topics: invalid `with:` config: {e}"))
        })
    }

    /// Refuse at manifest load everything decidable without opening the Parquet file.
    pub(super) fn validate(&self) -> Result<()> {
        let refuse = |why: String| Err(Error::ManifestValidation(format!("find_topics: {why}")));
        refuse_column_names(
            "find_topics",
            &[
                ("column", Some(self.column.as_str())),
                ("id", self.id.as_deref()),
            ],
        )?;
        if let Some(id) = &self.id
            && WEIGHTS_FIXED_COLUMNS
                .iter()
                .any(|w| w.eq_ignore_ascii_case(id))
        {
            return refuse(format!(
                "`id: {id}` has the name of a column written to `weights` — rename it in a SQL \
                 step first"
            ));
        }
        if self.topics < 2 {
            return refuse(format!("`topics: {}` must be at least 2", self.topics));
        }
        if self.top_words == Some(0) {
            return refuse("`top_words: 0` must be at least 1".to_string());
        }
        if self.max_features == Some(0) {
            return refuse("`max_features: 0` must be at least 1".to_string());
        }
        if self.min_df == Some(0) {
            return refuse("`min_df: 0` must be at least 1".to_string());
        }
        if let Some(max_df) = self.max_df
            && (!max_df.is_finite() || max_df <= 0.0 || max_df > 1.0)
        {
            return refuse(format!("`max_df: {max_df}` must be in (0, 1]"));
        }
        if let Some(stop_words) = &self.stop_words
            && !FIND_TOPICS_STOP_WORDS.contains(&stop_words.as_str())
        {
            return refuse(format!(
                "`stop_words: {stop_words}` is not one of {}",
                FIND_TOPICS_STOP_WORDS.join(", ")
            ));
        }
        if self.max_iter == Some(0) {
            return refuse("`max_iter: 0` must be at least 1".to_string());
        }
        if let Some(seed) = self.seed
            && seed > u64::from(u32::MAX)
        {
            return refuse(format!("`seed: {seed}` must be at most {}", u32::MAX));
        }
        refuse_unsafe_writes("find_topics", &[&self.input], &[&self.out, &self.weights])
    }
}

impl Operator for FindTopics {
    fn name(&self) -> &'static str {
        "find_topics"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = FindTopicsConfig::parse(with)?;
        cfg.validate()?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input.clone(), crate::asset_kind::AssetKind::File);
        assets.record_produces(cfg.out.clone(), crate::asset_kind::AssetKind::File);
        assets.record_produces(cfg.weights.clone(), crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = FindTopicsConfig::parse(with)?;
        cfg.validate()?;
        refuse_file_writes_outside(
            "find_topics",
            &[("out", &cfg.out), ("weights", &cfg.weights)],
            ctx.dir,
        )?;
        for dest in [&cfg.out, &cfg.weights] {
            if let Some(parent) = ctx.dir.join(dest).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let args = find_topics_invocation(&cfg, ctx.dir)?;
        run_process("uv", &args, ctx, OutputMode::Capture, "find_topics")
    }
}

/// The full argv `run` hands `uv`: materialise the frozen script and build its arguments.
/// Optional keys are passed only when set in the manifest so the script's own defaults stand.
pub(super) fn find_topics_invocation(cfg: &FindTopicsConfig, dir: &Path) -> Result<Vec<String>> {
    let script = materialize_frozen_script_as(
        "find_topics",
        "1.0.0",
        FIND_TOPICS_SCRIPT_FILE,
        FIND_TOPICS_PY,
    )?;
    let mut extra = Vec::new();
    let mut option = |flag: &str, value: Option<String>| {
        extra.extend(value.map(|value| format!("{flag}={value}")));
    };
    option("--input", Some(path_in(dir, &cfg.input)));
    option("--column", Some(cfg.column.clone()));
    option("--id", cfg.id.clone());
    option("--topics", Some(cfg.topics.to_string()));
    option("--top-words", cfg.top_words.map(|n| n.to_string()));
    option("--max-features", cfg.max_features.map(|n| n.to_string()));
    option("--min-df", cfg.min_df.map(|n| n.to_string()));
    option("--max-df", cfg.max_df.map(|n| n.to_string()));
    option("--stop-words", cfg.stop_words.clone());
    option("--max-iter", cfg.max_iter.map(|n| n.to_string()));
    option("--seed", cfg.seed.map(|n| n.to_string()));
    option("--out", Some(path_in(dir, &cfg.out)));
    option("--weights", Some(path_in(dir, &cfg.weights)));
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}
