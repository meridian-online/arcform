//! statsforecast (model) — forecast the next periods of time series with statsforecast. The
//! table, its series, time and value columns, the horizon and the model all come from
//! `with:`; the frozen script writes one row for each series and future period, with
//! prediction intervals, to `out`. `op: statsforecast@1` addresses the exact script bytes
//! embedded below.
//!
//! Why a managed environment: the vetted DuckDB extensions hold no ARIMA, ETS and Theta
//! forecasting, and no one Rust crate offers the three with automatic selection.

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

/// The statsforecast script, pinned into the binary. `@1` == these exact bytes.
const STATSFORECAST_PY: &str =
    include_str!("../../operators/statsforecast/statsforecast_series.py");

/// The script's file name in its cache directory: never `statsforecast.py`, which would
/// shadow the `statsforecast` package (see [`materialize_frozen_script_as`]).
pub(super) const STATSFORECAST_SCRIPT_FILE: &str = "statsforecast_series.py";

/// The script cache directory `materialize_frozen_script` builds for this operator.
/// Test-only, for the same reason [`UMAP_PROJECT_CACHE_DIR`] is.
#[cfg(test)]
pub(super) const STATSFORECAST_CACHE_DIR: &str = "arcform-op-statsforecast-1.0.0";

/// The models `statsforecast@1` fits, as the script names them.
pub(super) const STATSFORECAST_MODELS: &[&str] = &[
    "auto",
    "arima",
    "drift",
    "ets",
    "mean",
    "naive",
    "seasonal_naive",
    "theta",
];

/// The prediction intervals written when the step names none, as in the script.
const STATSFORECAST_LEVELS: &[u64] = &[80, 95];

pub(super) struct Statsforecast;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct StatsforecastConfig {
    /// The Parquet of known values (a `reads` asset).
    input: String,
    /// The column naming each row's series; the whole table is one series when unset.
    series: Option<String>,
    /// The date, timestamp or integer column that orders a series.
    time: String,
    /// The number forecast.
    value: String,
    /// How many periods to forecast.
    horizon: u64,
    /// One of [`STATSFORECAST_MODELS`]; the script's default when unset.
    model: Option<String>,
    /// Periods in a season; read from the time step by the script when unset.
    season_length: Option<u64>,
    /// Prediction interval percentages; [`STATSFORECAST_LEVELS`] when unset.
    levels: Option<Vec<u64>>,
    /// The forecasts Parquet (a `produces` asset).
    out: String,
}

impl StatsforecastConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("statsforecast: invalid `with:` config: {}", e))
        })
    }

    /// Refuse, at manifest load, what is decidable without reading a file. The script
    /// repeats each rule, so it refuses the same things when run outside arc.
    pub(super) fn validate(&self) -> Result<()> {
        let refuse = |why: String| Err(Error::ManifestValidation(format!("statsforecast: {why}")));
        if let Some(model) = &self.model
            && !STATSFORECAST_MODELS.contains(&model.as_str())
        {
            return refuse(format!(
                "`model: {model}` is not one of {}",
                STATSFORECAST_MODELS.join(", ")
            ));
        }
        if self.horizon == 0 {
            return refuse("`horizon: 0` — a forecast needs at least one period".to_string());
        }
        match self.season_length {
            Some(0) => return refuse("`season_length: 0` must be at least 1".to_string()),
            Some(1) if self.model.as_deref() == Some("seasonal_naive") => {
                return refuse("`seasonal_naive` needs a `season_length` of 2 or more".to_string());
            }
            _ => {}
        }
        if let Some(levels) = &self.levels {
            if levels.is_empty() {
                return refuse("`levels` is empty — leave it out for 80 and 95".to_string());
            }
            for (at, level) in levels.iter().enumerate() {
                if !(1..=99).contains(level) {
                    return refuse(format!("level {level} must be between 1 and 99"));
                }
                if levels[..at].contains(level) {
                    return refuse(format!("level {level} is given more than once"));
                }
            }
        }
        let mut written = vec!["model".to_string(), "forecast".to_string()];
        for level in self.levels.as_deref().unwrap_or(STATSFORECAST_LEVELS) {
            written.push(format!("lower_{level}"));
            written.push(format!("upper_{level}"));
        }
        let keys = [
            ("series", self.series.as_deref()),
            ("time", Some(self.time.as_str())),
        ];
        refuse_column_names(
            "statsforecast",
            &[keys[0], keys[1], ("value", Some(self.value.as_str()))],
        )?;
        for (key, column) in keys {
            if let Some(column) = column
                // DuckDB reads `Model` and `model` as one name.
                && written.iter().any(|w| w.eq_ignore_ascii_case(column))
            {
                return refuse(format!(
                    "`{key}: {column}` has the name of a column the step writes — rename it in \
                     a SQL step first"
                ));
            }
        }
        refuse_unsafe_writes("statsforecast", &[&self.input], &[&self.out])
    }
}

impl Operator for Statsforecast {
    fn name(&self) -> &'static str {
        "statsforecast"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = StatsforecastConfig::parse(with)?;
        cfg.validate()?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input.clone(), crate::asset_kind::AssetKind::File);
        assets.record_produces(cfg.out.clone(), crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = StatsforecastConfig::parse(with)?;
        cfg.validate()?;
        refuse_file_writes_outside("statsforecast", &[("out", &cfg.out)], ctx.dir)?;
        if let Some(parent) = ctx.dir.join(&cfg.out).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let args = statsforecast_invocation(&cfg, ctx.dir)?;
        run_process("uv", &args, ctx, OutputMode::Inherit, "statsforecast")
    }
}

/// The full argv `run` hands `uv`: materialise the frozen script and build its
/// arguments. Every optional key only when the manifest set it, so the script's
/// defaults are the one place they are applied. A value goes in one argument with its
/// flag, so a column named `-x` is not read as an option.
pub(super) fn statsforecast_invocation(
    cfg: &StatsforecastConfig,
    dir: &Path,
) -> Result<Vec<String>> {
    let script = materialize_frozen_script_as(
        "statsforecast",
        "1.0.0",
        STATSFORECAST_SCRIPT_FILE,
        STATSFORECAST_PY,
    )?;
    let mut extra = Vec::new();
    let mut option = |flag: &str, value: Option<String>| {
        extra.extend(value.map(|value| format!("{flag}={value}")));
    };
    option("--input", Some(path_in(dir, &cfg.input)));
    option("--series", cfg.series.clone());
    option("--time", Some(cfg.time.clone()));
    option("--value", Some(cfg.value.clone()));
    option("--horizon", Some(cfg.horizon.to_string()));
    option("--model", cfg.model.clone());
    option("--season-length", cfg.season_length.map(|n| n.to_string()));
    for level in cfg.levels.iter().flatten() {
        option("--level", Some(level.to_string()));
    }
    option("--out", Some(path_in(dir, &cfg.out)));
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}
