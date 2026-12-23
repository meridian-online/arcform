//! `rules@1` (model): find rules that describe a labelled group, by RIPPER rule induction
//! or subgroup discovery, and write one row per rule. `op: rules@1` addresses the exact
//! script bytes embedded below.
//!
//! It runs Python under `uv` because no vetted DuckDB extension and no Rust crate in wide
//! use learns rules for a label or searches for subgroups.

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

const NAME: &str = "rules";

/// The script, pinned into the binary. `@1` == these exact bytes.
const SCRIPT: &str = include_str!("../../operators/rules/rules.py");

/// The script cache directory `materialize_frozen_script` builds for this operator.
#[cfg(test)]
pub(super) const CACHE_DIR: &str = "arcform-op-rules-1.0.0";

/// The ways rules are found, as the script names them.
pub(super) const METHODS: &[&str] = &["ripper", "subgroups"];

pub(super) struct Rules;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct RulesConfig {
    /// The Parquet described (a `reads` asset).
    input: String,
    /// The column that marks the group.
    label: String,
    /// The value of `label` the group's rows hold.
    positive: String,
    /// One of [`METHODS`]; the script's default when unset, as for each option below.
    method: Option<String>,
    /// The columns a rule may test. Unset: every column but the label.
    features: Option<Vec<String>>,
    max_rules: Option<u64>,
    max_conditions: Option<u64>,
    /// How many ranges a number is cut into.
    bins: Option<u64>,
    seed: Option<u64>,
    /// The rules Parquet (a `produces` asset).
    out: String,
}

impl RulesConfig {
    /// Read the configuration, refusing at manifest load what is decidable without
    /// reading a file. The script repeats the rules its own options can break, so it
    /// refuses the same values when run outside arc.
    pub(super) fn parse(with: &Value) -> Result<Self> {
        let refuse = |why: String| Err(Error::ManifestValidation(format!("{NAME}: {why}")));
        let cfg: Self = match serde_yaml::from_value(with.clone()) {
            Ok(cfg) => cfg,
            Err(e) => return refuse(format!("invalid `with:` config: {e}")),
        };
        if let Some(method) = &cfg.method
            && !METHODS.contains(&method.as_str())
        {
            return refuse(format!(
                "`method: {method}` is not one of {}",
                METHODS.join(", ")
            ));
        }
        super::refuse_label_and_features(NAME, &cfg.label, cfg.features.as_deref())?;
        for (key, value, least) in [
            ("max_rules", cfg.max_rules, 1),
            ("max_conditions", cfg.max_conditions, 1),
            ("bins", cfg.bins, 2),
        ] {
            if let Some(value) = value.filter(|&value| value < least) {
                return refuse(format!("`{key}: {value}` must be at least {least}"));
            }
        }
        validate_relative_output_paths(std::slice::from_ref(&cfg.out), "rules: with")?;
        if normalized_paths_overlap(
            &normalize_declared_path(&cfg.input),
            &normalize_declared_path(&cfg.out),
        ) {
            return refuse(format!(
                "{:?} is written over {:?}, which the step reads",
                cfg.out, cfg.input
            ));
        }
        Ok(cfg)
    }
}

impl Operator for Rules {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = RulesConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input, AssetKind::File);
        assets.record_produces(cfg.out, AssetKind::File);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = RulesConfig::parse(with)?;
        // A symbolic link inside the folder could still carry the write out of it.
        let out = ctx.dir.join(normalize_declared_path(&cfg.out));
        if !crate::protocol_files::resolves_inside_for_replace(ctx.dir, &out)? {
            return Err(super::write_leaves_protocol(NAME, "out", &cfg.out));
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
pub(super) fn invocation(cfg: &RulesConfig, dir: &Path) -> Result<Vec<String>> {
    let script = super::materialize_frozen_script(NAME, "1.0.0", SCRIPT)?;
    let at = |p: &str| dir.join(normalize_declared_path(p)).display().to_string();
    let mut extra = Vec::new();
    let mut option = |flag: &str, value: Option<String>| {
        extra.extend(value.map(|value| format!("{flag}={value}")));
    };
    option("--input", Some(at(&cfg.input)));
    option("--label", Some(cfg.label.clone()));
    option("--positive", Some(cfg.positive.clone()));
    option("--method", cfg.method.clone());
    for feature in cfg.features.iter().flatten() {
        option("--feature", Some(feature.clone()));
    }
    option("--max-rules", cfg.max_rules.map(|n| n.to_string()));
    option(
        "--max-conditions",
        cfg.max_conditions.map(|n| n.to_string()),
    );
    option("--bins", cfg.bins.map(|n| n.to_string()));
    option("--seed", cfg.seed.map(|n| n.to_string()));
    option("--out", Some(at(&cfg.out)));
    Ok(super::uv_run_args(&script.to_string_lossy(), &extra))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(extra: &str) -> Value {
        serde_yaml::from_str(&format!(
            "input: build/in.parquet\nlabel: churned\npositive: 'yes'\nout: build/rules.parquet\n{extra}"
        ))
        .unwrap()
    }

    #[test]
    fn it_reads_the_table_and_writes_the_rules() {
        let assets = Rules.assets(&with("")).unwrap();
        assert_eq!(assets.reads, ["build/in.parquet"]);
        assert_eq!(assets.produces, ["build/rules.parquet"]);
    }

    #[test]
    fn it_refuses_what_the_script_would_before_uv_starts() {
        for (extra, says) in [
            ("method: apriori", "`method: apriori`"),
            ("features: []", "leave it out"),
            ("features: [plan, churned]", "is the label"),
            ("features: [plan, plan]", "more than once"),
            ("max_rules: 0", "`max_rules: 0` must be at least 1"),
            ("max_conditions: 0", "`max_conditions: 0`"),
            ("bins: 1", "`bins: 1` must be at least 2"),
            ("quality: lift", "unknown field"),
        ] {
            let err = RulesConfig::parse(&with(extra)).unwrap_err().to_string();
            assert!(err.contains(says), "{extra}: {err}");
        }
    }

    #[test]
    fn it_writes_only_inside_the_protocol_and_never_over_what_it_reads() {
        for (out, says) in [
            ("../out.parquet", ".."),
            ("/tmp/out.parquet", "/tmp/out.parquet"),
            ("in.parquet", "which the step reads"),
        ] {
            let with: Value = serde_yaml::from_str(&format!(
                "input: ./in.parquet\nlabel: y\npositive: a\nout: {out}"
            ))
            .unwrap();
            let err = RulesConfig::parse(&with).unwrap_err().to_string();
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
        let err = Rules.run(&with(""), &ctx).unwrap_err().to_string();
        assert!(err.contains("outside the Protocol"), "{err}");
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }

    #[test]
    fn the_argv_carries_each_key_set_in_order_and_no_other() {
        let args = |extra: &str| {
            let cfg = RulesConfig::parse(&with(extra)).unwrap();
            invocation(&cfg, Path::new("proto")).unwrap()[3..].to_vec()
        };
        assert_eq!(
            args(""),
            [
                "--input=proto/build/in.parquet",
                "--label=churned",
                "--positive=yes",
                "--out=proto/build/rules.parquet",
            ]
        );
        assert_eq!(
            args(
                "method: subgroups\nfeatures: [-x, b]\nmax_rules: 5\nmax_conditions: 2\n\
                 bins: 4\nseed: 7"
            )[3..],
            [
                "--method=subgroups",
                "--feature=-x",
                "--feature=b",
                "--max-rules=5",
                "--max-conditions=2",
                "--bins=4",
                "--seed=7",
                "--out=proto/build/rules.parquet",
            ]
        );
    }
}
