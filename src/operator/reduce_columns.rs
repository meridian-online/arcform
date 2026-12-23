//! `reduce_columns@1` — reduces the numeric columns of a Parquet file to a few with
//! PCA, truncated SVD or t-SNE, in arc itself.
//!
//! This file holds the step's `with:` block, its refusals at manifest load and its
//! assets, which every build carries. The arithmetic is in [`solve`], behind the
//! `reduce-columns` feature that `cli` turns on, so an app that links arc only to read
//! Protocols compiles none of it.
//!
//! PCA and SVD can keep their fit in a file, declared as `umap_project`'s is: an asset
//! the step both reads and produces. t-SNE has no way to place a new row, so it takes
//! no `fit`.

use serde::{Deserialize, Serialize};
use serde_yaml::Value;

use super::{OpAssets, OpContext, Operator};
use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::manifest::{normalize_declared_path, normalized_paths_overlap};

#[cfg(feature = "reduce-columns")]
mod solve;

const NAME: &str = "reduce_columns";

/// The methods, as the schema lists them. `svd` is last because the catalogue's tests
/// build a manifest from the last value with `fit` set, which `tsne` refuses.
pub(super) const METHODS: [&str; 3] = ["pca", "tsne", "svd"];

/// The perplexity t-SNE takes when the step sets none and the input has rows enough.
#[cfg(any(feature = "reduce-columns", test))]
const USUAL_PERPLEXITY: f64 = 30.0;

pub(super) struct ReduceColumns;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Method {
    Pca,
    Tsne,
    Svd,
}

impl Method {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pca => "pca",
            Self::Tsne => "tsne",
            Self::Svd => "svd",
        }
    }
}

fn default_components() -> u32 {
    2
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
// A build that cannot run the step checks its settings and never acts on them.
#[cfg_attr(not(feature = "reduce-columns"), allow(dead_code))]
#[serde(deny_unknown_fields)]
pub(super) struct ReduceColumnsConfig {
    /// The Parquet file holding the columns.
    input: String,
    /// The numeric columns to reduce, in order.
    columns: Vec<String>,
    method: Method,
    /// The Parquet file written.
    out: String,
    /// How many columns to reduce to.
    #[serde(default = "default_components")]
    components: u32,
    /// Where PCA's or SVD's fit is kept between runs.
    #[serde(default)]
    fit: Option<String>,
    /// t-SNE's perplexity. Unset, [`USUAL_PERPLEXITY`] or the most the row count
    /// allows, whichever is smaller.
    #[serde(default)]
    perplexity: Option<f64>,
    /// Where t-SNE starts. PCA and SVD are worked out exactly, with nothing random.
    #[serde(default)]
    seed: u64,
}

fn refused(why: impl std::fmt::Display) -> Error {
    Error::ManifestValidation(format!("{NAME}: {why}"))
}

impl ReduceColumnsConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone())
            .map_err(|e| refused(format!("invalid `with:` config: {e}")))
    }

    /// Refuse, at manifest load, what can be decided without reading a file.
    fn validate(&self) -> Result<()> {
        if self.columns.is_empty() {
            return Err(refused(
                "`columns` is empty: name the numeric columns to reduce",
            ));
        }
        for (at, column) in self.columns.iter().enumerate() {
            // DuckDB reads two spellings of a name that differ only in case as one column.
            if self.columns[..at]
                .iter()
                .any(|other| other.eq_ignore_ascii_case(column))
            {
                return Err(refused(format!(
                    "`columns` names {column:?} more than once"
                )));
            }
        }
        if self.components == 0 {
            return Err(refused("`components: 0` leaves nothing to write"));
        }
        if self.method == Method::Tsne {
            if self.fit.is_some() {
                return Err(refused(
                    "`fit` is set, but t-SNE cannot place a new row in an earlier layout: \
                     use `method: pca` or `svd`, or `umap_project`, to keep a fit",
                ));
            }
            if !(2..=3).contains(&self.components) {
                return Err(refused(format!(
                    "`components: {}` is not one t-SNE takes: it lays rows out in 2 or 3 \
                     dimensions",
                    self.components
                )));
            }
        }
        if let Some(perplexity) = self.perplexity {
            if self.method != Method::Tsne {
                return Err(refused(format!(
                    "`perplexity` is set, but only t-SNE has one, and the method is {}",
                    self.method.as_str()
                )));
            }
            if !perplexity.is_finite() || perplexity < 1.0 {
                return Err(refused(format!(
                    "`perplexity: {perplexity}` is not a number of 1 or more"
                )));
            }
        }
        let written: Vec<String> = std::iter::once(&self.out)
            .chain(&self.fit)
            .cloned()
            .collect();
        crate::manifest::validate_relative_output_paths(&written, "reduce_columns: with")?;
        for write in &written {
            if normalized_paths_overlap(
                &normalize_declared_path(&self.input),
                &normalize_declared_path(write),
            ) {
                return Err(refused(format!(
                    "{write:?} is written over {:?}, which the step reads",
                    self.input
                )));
            }
        }
        Ok(())
    }

    /// Refuse an `out` or `fit` that resolves outside the Protocol's folder on disk,
    /// before anything is created: [`Self::validate`] reads the paths by name, and a
    /// symbolic link inside the folder could still carry a write out of it.
    #[cfg(feature = "reduce-columns")]
    fn refuse_writes_outside(&self, dir: &std::path::Path) -> Result<()> {
        for (key, path) in
            std::iter::once(("out", &self.out)).chain(self.fit.iter().map(|f| ("fit", f)))
        {
            let at = dir.join(normalize_declared_path(path));
            if !crate::protocol_files::resolves_inside_for_replace(dir, &at)? {
                return Err(refused(format!(
                    "`{key}: {path}` resolves outside the Protocol's folder through a \
                     symbolic link, and the step writes only inside it"
                )));
            }
        }
        Ok(())
    }
}

impl Operator for ReduceColumns {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = ReduceColumnsConfig::parse(with)?;
        cfg.validate()?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input, AssetKind::File);
        assets.record_produces(cfg.out, AssetKind::File);
        // Both sides, as `umap_project` declares its own: the step reads back the fit an
        // earlier run wrote, and a run that leaves none is reported.
        if let Some(fit) = cfg.fit {
            assets.record_reads(fit.clone(), AssetKind::File);
            assets.record_produces(fit, AssetKind::File);
        }
        Ok(assets)
    }

    #[cfg(not(feature = "reduce-columns"))]
    fn missing_feature(&self) -> Option<&'static str> {
        Some("reduce-columns")
    }

    #[cfg(not(feature = "reduce-columns"))]
    fn run(&self, _with: &Value, _ctx: &OpContext) -> Result<StepOutput> {
        Err(super::transport_missing(NAME, NAME, "reduce-columns"))
    }

    #[cfg(feature = "reduce-columns")]
    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = ReduceColumnsConfig::parse(with)?;
        cfg.validate()?;
        cfg.refuse_writes_outside(ctx.dir)?;
        let said = solve::run(&cfg, ctx.dir).map_err(|why| Error::StepFailed {
            step: String::new(), // the runner fills in the step's name
            code: 1,
            stderr: format!("{NAME}: {why}"),
        })?;
        Ok(StepOutput {
            stderr: format!("{NAME}: {said}\n"),
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}

/// What a step from `with` acts on, for the test that holds a key left out to taking no
/// value the schema does not state. It parses without [`ReduceColumnsConfig::validate`],
/// because that test sets each key beside all the others, `perplexity` beside a method
/// that has none among them.
#[cfg(test)]
pub(super) fn plan(with: &Value) -> Result<serde_json::Value> {
    let cfg = ReduceColumnsConfig::parse(with)?;
    Ok(serde_json::json!({
        "input": cfg.input,
        "columns": cfg.columns,
        "method": cfg.method.as_str(),
        "out": cfg.out,
        "components": cfg.components,
        "fit": cfg.fit,
        "perplexity": cfg.perplexity,
        "perplexity_when_unset": cfg.perplexity.is_none().then_some(USUAL_PERPLEXITY),
        "seed": cfg.seed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assets(yaml: &str) -> Result<OpAssets> {
        ReduceColumns.assets(&serde_yaml::from_str(yaml).unwrap())
    }

    const PCA: &str = "input: in.parquet\ncolumns: [a, b]\nmethod: pca\nout: build/out.parquet\n";
    const TSNE: &str = "input: in.parquet\ncolumns: [a, b]\nmethod: tsne\nout: build/out.parquet\n";

    #[test]
    fn the_fit_is_both_read_and_produced() {
        let without = assets(PCA).unwrap();
        assert_eq!(without.reads, ["in.parquet"]);
        assert_eq!(without.produces, ["build/out.parquet"]);

        let with = assets(&format!("{PCA}fit: build/fit.json\n")).unwrap();
        assert_eq!(with.reads, ["in.parquet", "build/fit.json"]);
        assert_eq!(with.produces, ["build/out.parquet", "build/fit.json"]);
    }

    #[test]
    fn a_block_that_cannot_run_is_refused_when_the_manifest_loads() {
        for (yaml, says) in [
            (PCA.replace("[a, b]", "[]"), "`columns` is empty"),
            (PCA.replace("[a, b]", "[a, b, A]"), "\"A\" more than once"),
            (format!("{PCA}components: 0\n"), "leaves nothing to write"),
            (format!("{PCA}perplexity: 5\n"), "only t-SNE has one"),
            (
                format!("{TSNE}fit: build/fit.json\n"),
                "cannot place a new row",
            ),
            (format!("{TSNE}components: 1\n"), "2 or 3"),
            (format!("{TSNE}components: 4\n"), "2 or 3"),
            (format!("{TSNE}perplexity: 0.5\n"), "1 or more"),
            (format!("{TSNE}perplexity: .nan\n"), "1 or more"),
            (PCA.replace("build/out", "../out"), "'..'"),
            (
                PCA.replace("build/out.parquet", "/tmp/o.parquet"),
                "absolute",
            ),
            (
                PCA.replace("build/out.parquet", "in.parquet"),
                "written over",
            ),
            (format!("{PCA}fit: in.parquet\n"), "written over"),
            (format!("{PCA}fit: build/out.parquet\n"), "twice"),
            (PCA.replace("pca", "umap"), "unknown variant"),
        ] {
            let said = assets(&yaml).expect_err(&yaml).to_string();
            assert!(said.contains(says), "{yaml}\nsaid: {said}");
        }
        for yaml in [
            PCA.replace("[a, b]", "[a]"),
            format!("{TSNE}components: 3\nperplexity: 1\nseed: 9\n"),
        ] {
            assets(&yaml).unwrap_or_else(|e| panic!("{yaml}\n{e}"));
        }
    }

    #[test]
    fn the_schema_lists_the_methods_the_step_takes() {
        for name in METHODS {
            let method: Method = serde_yaml::from_str(name).unwrap();
            assert_eq!(method.as_str(), name);
        }
    }
}
