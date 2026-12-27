//! `hmmlearn@1` (model): fit a hidden Markov model to sequences with hmmlearn. The table,
//! its sequence, order and value columns, the number of states and what a state gives off
//! all come from `with:`; the frozen script writes each row's most likely state to `out`,
//! and the model and each sequence's log-likelihood when asked. `op: hmmlearn@1`
//! addresses the exact script bytes embedded below.
//!
//! Why a managed environment: none of the vetted DuckDB extensions fits a hidden Markov
//! model, and no Rust crate in wide use does.

use std::path::Path;

use serde::Deserialize;
use serde_yaml::Value;

use super::packaged_script::{
    materialize_frozen_script_as, path_in, refuse_column_names, refuse_file_writes_outside,
    refuse_unsafe_writes, uv_run_args,
};
use super::process::{OutputMode, run_process};
use super::{OpAssets, OpContext, Operator};
use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};

const NAME: &str = "hmmlearn";

/// The hidden Markov model script, pinned into the binary. `@1` == these exact bytes.
const SCRIPT: &str = include_str!("../../operators/hmmlearn/hmmlearn_states.py");

/// The script's file name in its cache directory: never `hmmlearn.py`, which would shadow
/// the `hmmlearn` package (see [`materialize_frozen_script_as`]).
pub(super) const SCRIPT_FILE: &str = "hmmlearn_states.py";

/// The script cache directory `materialize_frozen_script` builds for this operator.
/// Test-only, for the same reason `UMAP_PROJECT_CACHE_DIR` is.
#[cfg(test)]
pub(super) const CACHE_DIR: &str = "arcform-op-hmmlearn-1.0.0";

/// What a state of `hmmlearn@1` can give off, as the script names them. `gaussian` is last
/// because the schema tests set every key at once, each to its last choice, and only
/// `gaussian` takes a `covariance`.
pub(super) const EMISSIONS: &[&str] = &["categorical", "poisson", "gaussian"];

/// The covariances Gaussian emissions can have, as the script names them.
pub(super) const COVARIANCES: &[&str] = &["diag", "full", "tied"];

pub(super) struct Hmmlearn;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct HmmlearnConfig {
    /// The Parquet of observations (a `reads` asset).
    input: String,
    /// The column naming each row's sequence; the whole table is one when unset.
    sequence: Option<String>,
    /// The number, date or time column that orders a sequence.
    order_by: String,
    /// The observed columns.
    values: Vec<String>,
    states: u64,
    /// One of [`EMISSIONS`]; the script's default when unset.
    emissions: Option<String>,
    /// One of [`COVARIANCES`]; the script's default for Gaussian emissions when unset.
    covariance: Option<String>,
    restarts: Option<u64>,
    iterations: Option<u64>,
    seed: Option<u64>,
    /// Every row with its state (a `produces` asset).
    out: String,
    /// The model (a `produces` asset); not written when unset.
    parameters: Option<String>,
    /// Each sequence's log-likelihood (a `produces` asset); not written when unset.
    log_likelihoods: Option<String>,
}

impl HmmlearnConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("{NAME}: invalid `with:` config: {}", e))
        })
    }

    /// Refuse, at manifest load, what is decidable without reading a file. The script
    /// repeats each rule, so it refuses the same things when run outside arc.
    pub(super) fn validate(&self) -> Result<()> {
        let refuse = |why: String| Err(Error::ManifestValidation(format!("{NAME}: {why}")));
        let emissions = self.emissions.as_deref().unwrap_or("gaussian");
        for (key, value, known) in [
            ("emissions", Some(emissions), EMISSIONS),
            ("covariance", self.covariance.as_deref(), COVARIANCES),
        ] {
            if let Some(value) = value
                && !known.contains(&value)
            {
                return refuse(format!(
                    "`{key}: {value}` is not one of {}",
                    known.join(", ")
                ));
            }
        }
        if self.covariance.is_some() && emissions != "gaussian" {
            return refuse(format!(
                "`covariance` is set, but `{emissions}` emissions have none"
            ));
        }
        if self.values.is_empty() {
            return refuse("`values` names no column".to_string());
        }
        if emissions == "categorical" && self.values.len() > 1 {
            return refuse(format!(
                "`categorical` emissions take one column in `values`, not {}",
                self.values.len()
            ));
        }
        for (key, value) in [
            ("states", Some(self.states)),
            ("restarts", self.restarts),
            ("iterations", self.iterations),
        ] {
            if value == Some(0) {
                return refuse(format!("`{key}: 0` must be at least 1"));
            }
        }
        if let Some(seed) = self.seed
            && seed > u64::from(u32::MAX)
        {
            return refuse(format!("`seed: {seed}` must be at most {}", u32::MAX));
        }
        let mut columns = vec![
            ("sequence", self.sequence.as_deref()),
            ("order_by", Some(self.order_by.as_str())),
        ];
        columns.extend(self.values.iter().map(|v| ("values", Some(v.as_str()))));
        refuse_column_names(NAME, &columns)?;
        if let Some(sequence) = &self.sequence
            // DuckDB reads `Rows` and `rows` as one name.
            && ["rows", "log_likelihood"]
                .iter()
                .any(|w| w.eq_ignore_ascii_case(sequence))
        {
            return refuse(format!(
                "`sequence: {sequence}` has the name of a column the step writes — rename it in \
                 a SQL step first"
            ));
        }
        let writes: Vec<&String> = self.writes().into_iter().map(|(_, path)| path).collect();
        refuse_unsafe_writes(NAME, &[&self.input], &writes)
    }

    /// Each file the step writes, with the key that names it.
    fn writes(&self) -> Vec<(&'static str, &String)> {
        let mut writes = vec![("out", &self.out)];
        writes.extend(self.parameters.as_ref().map(|p| ("parameters", p)));
        writes.extend(
            self.log_likelihoods
                .as_ref()
                .map(|p| ("log_likelihoods", p)),
        );
        writes
    }
}

impl Operator for Hmmlearn {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = HmmlearnConfig::parse(with)?;
        cfg.validate()?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input.clone(), AssetKind::File);
        for (_, write) in cfg.writes() {
            assets.record_produces(write.clone(), AssetKind::File);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = HmmlearnConfig::parse(with)?;
        cfg.validate()?;
        let writes: Vec<(&str, &str)> = cfg
            .writes()
            .into_iter()
            .map(|(key, path)| (key, path.as_str()))
            .collect();
        refuse_file_writes_outside(NAME, &writes, ctx.dir)?;
        for (_, path) in writes {
            if let Some(parent) = ctx.dir.join(path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let args = invocation(&cfg, ctx.dir)?;
        run_process("uv", &args, ctx, OutputMode::Inherit, NAME)
    }
}

/// The full argv `run` hands `uv`, built as `statsforecast@1` builds its own.
pub(super) fn invocation(cfg: &HmmlearnConfig, dir: &Path) -> Result<Vec<String>> {
    let script = materialize_frozen_script_as(NAME, "1.0.0", SCRIPT_FILE, SCRIPT)?;
    let mut extra = Vec::new();
    let mut option = |flag: &str, value: Option<String>| {
        extra.extend(value.map(|value| format!("{flag}={value}")));
    };
    option("--input", Some(path_in(dir, &cfg.input)));
    option("--sequence", cfg.sequence.clone());
    option("--order-by", Some(cfg.order_by.clone()));
    for column in &cfg.values {
        option("--value", Some(column.clone()));
    }
    option("--states", Some(cfg.states.to_string()));
    option("--emissions", cfg.emissions.clone());
    option("--covariance", cfg.covariance.clone());
    option("--restarts", cfg.restarts.map(|n| n.to_string()));
    option("--iterations", cfg.iterations.map(|n| n.to_string()));
    option("--seed", cfg.seed.map(|n| n.to_string()));
    for (key, path) in cfg.writes() {
        option(
            &format!("--{}", key.replace('_', "-")),
            Some(path_in(dir, path)),
        );
    }
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::operator::tests::test_ctx;
    use crate::operator::{assets_for, resolve};

    fn with(extra: &str) -> Value {
        let mut step: serde_yaml::Mapping = serde_yaml::from_str(
            "input: build/in.parquet\norder_by: step\nvalues: [x]\nstates: 2\nout: build/out.parquet",
        )
        .unwrap();
        step.extend(serde_yaml::from_str::<serde_yaml::Mapping>(extra).unwrap());
        step.into()
    }

    #[test]
    fn it_declares_what_it_reads_and_writes() {
        let a = assets_for("hmmlearn@1", Some(&with("{}"))).unwrap();
        assert_eq!(a.reads, vec!["build/in.parquet"]);
        assert_eq!(a.produces, vec!["build/out.parquet"]);
        let all = with("{parameters: p.parquet, log_likelihoods: l.parquet}");
        let a = assets_for("hmmlearn@1", Some(&all)).unwrap();
        assert_eq!(
            a.produces,
            vec!["build/out.parquet", "p.parquet", "l.parquet"]
        );
        assert!(resolve("hmmlearn@2").is_err());
    }

    #[test]
    fn it_refuses_what_its_script_would_before_uv_starts() {
        for (extra, says) in [
            ("emissions: gamma", "`emissions: gamma` is not one of"),
            ("covariance: spherical", "`covariance: spherical` is not"),
            (
                "{covariance: full, emissions: poisson}",
                "`poisson` emissions have none",
            ),
            ("values: []", "names no column"),
            (
                "{values: [x, y], emissions: categorical}",
                "one column in `values`, not 2",
            ),
            ("values: [x, x]", "both name column"),
            ("values: [step]", "both name column"),
            ("values: ['']", "`values` is empty"),
            ("sequence: ''", "`sequence` is empty"),
            ("sequence: Rows", "the step writes"),
            ("states: 0", "`states: 0`"),
            ("restarts: 0", "`restarts: 0`"),
            ("iterations: 0", "`iterations: 0`"),
            ("seed: 4294967296", "at most"),
            ("tolerance: 1", "unknown field"),
        ] {
            let err = assets_for(NAME, Some(&with(extra)))
                .unwrap_err()
                .to_string();
            assert!(err.contains(says), "{extra}: {err}");
        }
    }

    #[test]
    fn it_accepts_the_values_at_each_limit() {
        for extra in [
            "{states: 1, restarts: 1, iterations: 1, seed: 4294967295}",
            "seed: 0",
            "emissions: categorical",
            "{emissions: poisson, values: [x, y]}",
            "{emissions: gaussian, covariance: tied, values: [x, y]}",
            "covariance: diag",
            "sequence: row",
        ] {
            if let Err(err) = assets_for(NAME, Some(&with(extra))) {
                panic!("{extra}: {err}");
            }
        }
    }

    #[test]
    fn it_writes_only_inside_the_protocol_and_never_over_what_it_reads_or_writes() {
        for key in ["out", "parameters", "log_likelihoods"] {
            for path in ["../o", "/tmp/o", "build/../..", "./build/in.parquet"] {
                let step = with(&format!("{key}: {path}"));
                assert!(assets_for(NAME, Some(&step)).is_err(), "{key}: {path}");
            }
        }
        for key in ["parameters", "log_likelihoods"] {
            let step = with(&format!("{key}: ./build/out.parquet"));
            assert!(assets_for(NAME, Some(&step)).is_err(), "{key}");
        }
    }

    /// `run` checks the step itself, rather than trusting that loading the manifest did.
    #[test]
    fn running_refuses_a_bad_step_before_a_folder_is_made() {
        let protocol = tempfile::tempdir().unwrap();
        let env = HashMap::new();
        let err = Hmmlearn
            .run(&with("states: 0"), &test_ctx(protocol.path(), &env))
            .unwrap_err()
            .to_string();
        assert!(err.contains("`states: 0` must be at least 1"), "{err}");
        assert!(!protocol.path().join("build").exists());
    }

    /// As for `ydf`: refused before a folder is made or `uv` starts.
    #[cfg(unix)]
    #[test]
    fn it_refuses_a_write_a_symbolic_link_carries_outside() {
        let protocol = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), protocol.path().join("away")).unwrap();
        let env = HashMap::new();
        let ctx = test_ctx(protocol.path(), &env);
        for key in ["out", "parameters", "log_likelihoods"] {
            let step = with(&format!("{key}: away/new/o.parquet"));
            let err = Hmmlearn.run(&step, &ctx).unwrap_err().to_string();
            assert!(
                err.contains(&format!("`{key}: ")) && err.contains("outside the Protocol"),
                "{err}"
            );
        }
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
        assert!(!protocol.path().join("build").exists());
    }

    #[test]
    fn it_argv_carries_only_the_keys_set() {
        let argv = |step: &Value| {
            invocation(&HmmlearnConfig::parse(step).unwrap(), Path::new("proto")).unwrap()[3..]
                .to_vec()
        };
        assert_eq!(
            argv(&with(
                "{sequence: -run, values: [x, y], states: 3, emissions: gaussian, covariance: full, \
                 restarts: 4, iterations: 9, seed: 7, parameters: ./p, log_likelihoods: l}"
            )),
            [
                "--input=proto/build/in.parquet",
                "--sequence=-run",
                "--order-by=step",
                "--value=x",
                "--value=y",
                "--states=3",
                "--emissions=gaussian",
                "--covariance=full",
                "--restarts=4",
                "--iterations=9",
                "--seed=7",
                "--out=proto/build/out.parquet",
                "--parameters=proto/p",
                "--log-likelihoods=proto/l",
            ]
        );
        assert_eq!(argv(&with("{}")).len(), 5);
    }
}
