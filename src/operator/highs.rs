//! `highs@1` (model): solve a linear, mixed-integer or quadratic problem with HiGHS. The
//! tables that state the problem and the columns that hold its parts come from `with:`;
//! the frozen script writes each variable's value to `out` and the solver's status to
//! `summary`. `op: highs@1` addresses the exact script bytes embedded below.
//!
//! Why a managed environment: no vetted DuckDB extension solves these problems, and the
//! Rust binding to HiGHS takes no quadratic objective.

use std::path::Path;

use serde::Deserialize;
use serde_yaml::Value;

use super::packaged_script::{
    materialize_frozen_script, path_in, refuse_column_names, refuse_file_writes_outside,
    refuse_unsafe_writes, uv_run_args,
};
use super::process::{OutputMode, run_process};
use super::{OpAssets, OpContext, Operator};
use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};

const NAME: &str = "highs";

/// The HiGHS script, pinned into the binary. `@1` == these exact bytes.
const SCRIPT: &str = include_str!("../../operators/highs/highs.py");

/// The script cache directory `materialize_frozen_script` builds for this operator.
/// Test-only, for the same reason `UMAP_PROJECT_CACHE_DIR` is.
#[cfg(test)]
pub(super) const CACHE_DIR: &str = "arcform-op-highs-1.0.0";

/// What `highs@1` may do to an objective, as the script names it.
pub(super) const SENSES: &[&str] = &["maximise", "minimise"];

pub(super) struct Highs;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct HighsConfig {
    /// The Parquet of variables (a `reads` asset).
    variables: String,
    variable: String,
    /// One of [`SENSES`].
    sense: String,
    objective: Option<String>,
    lower: Option<String>,
    upper: Option<String>,
    r#type: Option<String>,
    /// The Parquet of constraints (a `reads` asset), with the four keys after it.
    constraints: Option<String>,
    constraint: Option<String>,
    constraint_lower: Option<String>,
    constraint_upper: Option<String>,
    /// The Parquet of the constraints' coefficients (a `reads` asset).
    coefficients: Option<String>,
    coefficient: Option<String>,
    /// The Parquet of quadratic terms (a `reads` asset).
    quadratic: Option<String>,
    other_variable: Option<String>,
    /// Seconds; the solver runs until it is done when unset.
    time_limit: Option<u64>,
    /// A fraction; HiGHS's default when unset.
    mip_gap: Option<f64>,
    /// Each variable's value (a `produces` asset).
    out: String,
    /// The solver's status and the objective (a `produces` asset).
    summary: String,
}

impl HighsConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("{NAME}: invalid `with:` config: {}", e))
        })
    }

    /// The tables the step reads.
    fn reads(&self) -> Vec<&String> {
        std::iter::once(&self.variables)
            .chain(&self.constraints)
            .chain(&self.coefficients)
            .chain(&self.quadratic)
            .collect()
    }

    /// Refuse, at manifest load, what is decidable without reading a file. The script
    /// repeats each rule, so it refuses the same things when run outside arc.
    pub(super) fn validate(&self) -> Result<()> {
        let refuse = |why: String| Err(Error::ManifestValidation(format!("{NAME}: {why}")));
        if !SENSES.contains(&self.sense.as_str()) {
            return refuse(format!(
                "`sense: {}` is not one of {}",
                self.sense,
                SENSES.join(", ")
            ));
        }
        let limited = self.constraints.is_some();
        let curved = self.quadratic.is_some();
        // (key, set, the table it belongs to, that table set, needed with that table)
        for (key, set, table, held, needed) in [
            (
                "constraint",
                self.constraint.is_some(),
                "constraints",
                limited,
                true,
            ),
            (
                "constraint_lower",
                self.constraint_lower.is_some(),
                "constraints",
                limited,
                false,
            ),
            (
                "constraint_upper",
                self.constraint_upper.is_some(),
                "constraints",
                limited,
                false,
            ),
            (
                "coefficients",
                self.coefficients.is_some(),
                "constraints",
                limited,
                true,
            ),
            (
                "other_variable",
                self.other_variable.is_some(),
                "quadratic",
                curved,
                true,
            ),
            (
                "coefficient",
                self.coefficient.is_some(),
                "constraints` or `quadratic",
                limited || curved,
                true,
            ),
        ] {
            if set && !held {
                return refuse(format!("`{key}` is set without `{table}`"));
            }
            if held && needed && !set {
                return refuse(format!("`{table}` is set without `{key}`"));
            }
        }
        if limited && self.constraint_lower.is_none() && self.constraint_upper.is_none() {
            return refuse(
                "`constraints` is set without `constraint_lower` or `constraint_upper`, so it \
                 would limit nothing"
                    .to_string(),
            );
        }
        let variable = ("variable", Some(self.variable.as_str()));
        let constraint = ("constraint", self.constraint.as_deref());
        let coefficient = ("coefficient", self.coefficient.as_deref());
        // Checked a table at a time: one name may hold different things in two tables.
        refuse_column_names(
            NAME,
            &[
                variable,
                ("objective", self.objective.as_deref()),
                ("lower", self.lower.as_deref()),
                ("upper", self.upper.as_deref()),
                ("type", self.r#type.as_deref()),
            ],
        )?;
        refuse_column_names(
            NAME,
            &[
                constraint,
                ("constraint_lower", self.constraint_lower.as_deref()),
                ("constraint_upper", self.constraint_upper.as_deref()),
            ],
        )?;
        if limited {
            refuse_column_names(NAME, &[constraint, variable, coefficient])?;
        }
        if curved {
            let other = ("other_variable", self.other_variable.as_deref());
            refuse_column_names(NAME, &[variable, other, coefficient])?;
        }
        // DuckDB reads `Value` and `value` as one name.
        if self.variable.eq_ignore_ascii_case("value") {
            return refuse(format!(
                "`variable: {}` has the name of a column the step writes — rename it in a SQL \
                 step first",
                self.variable
            ));
        }
        if self.time_limit == Some(0) {
            return refuse("`time_limit: 0` must be at least 1".to_string());
        }
        if let Some(gap) = self.mip_gap
            && !(0.0..1.0).contains(&gap)
        {
            return refuse(format!(
                "`mip_gap: {gap}` must be a fraction from 0 to below 1"
            ));
        }
        refuse_unsafe_writes(NAME, &self.reads(), &[&self.out, &self.summary])
    }
}

impl Operator for Highs {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = HighsConfig::parse(with)?;
        cfg.validate()?;
        let mut assets = OpAssets::default();
        for read in cfg.reads() {
            assets.record_reads(read.clone(), AssetKind::File);
        }
        for write in [&cfg.out, &cfg.summary] {
            assets.record_produces(write.clone(), AssetKind::File);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = HighsConfig::parse(with)?;
        cfg.validate()?;
        let writes = [("out", cfg.out.as_str()), ("summary", cfg.summary.as_str())];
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
pub(super) fn invocation(cfg: &HighsConfig, dir: &Path) -> Result<Vec<String>> {
    let script = materialize_frozen_script(NAME, "1.0.0", SCRIPT)?;
    let file = |path: &Option<String>| path.as_deref().map(|p| path_in(dir, p));
    let extra: Vec<String> = [
        ("--variables", Some(path_in(dir, &cfg.variables))),
        ("--variable", Some(cfg.variable.clone())),
        ("--sense", Some(cfg.sense.clone())),
        ("--objective", cfg.objective.clone()),
        ("--lower", cfg.lower.clone()),
        ("--upper", cfg.upper.clone()),
        ("--type", cfg.r#type.clone()),
        ("--constraints", file(&cfg.constraints)),
        ("--constraint", cfg.constraint.clone()),
        ("--constraint-lower", cfg.constraint_lower.clone()),
        ("--constraint-upper", cfg.constraint_upper.clone()),
        ("--coefficients", file(&cfg.coefficients)),
        ("--coefficient", cfg.coefficient.clone()),
        ("--quadratic", file(&cfg.quadratic)),
        ("--other-variable", cfg.other_variable.clone()),
        ("--time-limit", cfg.time_limit.map(|n| n.to_string())),
        ("--mip-gap", cfg.mip_gap.map(|n| n.to_string())),
        ("--out", Some(path_in(dir, &cfg.out))),
        ("--summary", Some(path_in(dir, &cfg.summary))),
    ]
    .into_iter()
    .filter_map(|(flag, value)| value.map(|value| format!("{flag}={value}")))
    .collect();
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::operator::tests::test_ctx;
    use crate::operator::{assets_for, resolve};

    fn with(extra: &str) -> Value {
        serde_yaml::from_str(&format!(
            "variables: build/v.parquet\nvariable: product\nsense: maximise\n\
             out: build/out.parquet\nsummary: build/summary.parquet\n{extra}"
        ))
        .unwrap()
    }

    const LIMITS: &str = "constraints: build/c.parquet\nconstraint: plant\n\
        constraint_upper: hours\ncoefficients: build/a.parquet\ncoefficient: used\n";
    const CURVE: &str = "quadratic: build/q.parquet\nother_variable: other\n";

    #[test]
    fn it_declares_what_it_reads_and_writes() {
        let a = assets_for("highs@1", Some(&with(""))).unwrap();
        assert_eq!(a.reads, vec!["build/v.parquet"]);
        assert_eq!(
            a.produces,
            vec!["build/out.parquet", "build/summary.parquet"]
        );
        let all = with(&format!("{LIMITS}{CURVE}"));
        let a = assets_for("highs@1", Some(&all)).unwrap();
        assert_eq!(
            a.reads,
            vec![
                "build/v.parquet",
                "build/c.parquet",
                "build/a.parquet",
                "build/q.parquet"
            ]
        );
        assert!(resolve("highs@2").is_err());
    }

    #[test]
    fn it_refuses_what_its_script_would_before_uv_starts() {
        for (extra, says) in [
            ("seed: 1", "unknown field"),
            ("objective: ''", "`objective` is empty"),
            ("lower: product", "both name column"),
            ("time_limit: 0", "at least 1"),
            ("mip_gap: 1.0", "from 0 to below 1"),
            ("mip_gap: -0.5", "from 0 to below 1"),
            ("mip_gap: .nan", "from 0 to below 1"),
            (
                "constraint: plant",
                "`constraint` is set without `constraints`",
            ),
            (
                "coefficients: a",
                "`coefficients` is set without `constraints`",
            ),
            (
                "coefficient: a",
                "`coefficient` is set without `constraints` or `quadratic`",
            ),
            (
                "other_variable: a",
                "`other_variable` is set without `quadratic`",
            ),
            (CURVE, "is set without `coefficient`"),
            (
                "quadratic: q\ncoefficient: a",
                "`quadratic` is set without `other_variable`",
            ),
            (
                "quadratic: q\nother_variable: product\ncoefficient: a",
                "both name column",
            ),
            (
                "constraints: c\nconstraint: p\ncoefficients: a\ncoefficient: u",
                "would limit nothing",
            ),
            (
                "constraints: c\nconstraint: product\nconstraint_upper: h\ncoefficients: a\ncoefficient: u",
                "both name column",
            ),
        ] {
            let err = assets_for(NAME, Some(&with(extra)))
                .unwrap_err()
                .to_string();
            assert!(err.contains(says), "{extra}: {err}");
        }
        for (line, says) in [
            ("variable: Value\nsense: maximise", "the step writes"),
            ("variable: v\nsense: max", "`sense: max`"),
        ] {
            let step: Value =
                serde_yaml::from_str(&format!("variables: i\nout: o\nsummary: s\n{line}")).unwrap();
            let err = assets_for(NAME, Some(&step)).unwrap_err().to_string();
            assert!(err.contains(says), "{line}: {err}");
        }
        // One name may hold different things in two tables.
        let shared = with(&format!("objective: used\n{LIMITS}"));
        assert!(assets_for(NAME, Some(&shared)).is_ok());
    }

    #[test]
    fn it_writes_only_inside_the_protocol_and_never_over_what_it_reads() {
        for path in ["../o", "/tmp/o", "build/../..", "./in", "in/x"] {
            for writes in [
                format!("out: {path}\nsummary: s"),
                format!("out: o\nsummary: {path}"),
            ] {
                let step: Value = serde_yaml::from_str(&format!(
                    "variables: in\nvariable: v\nsense: minimise\n{writes}"
                ))
                .unwrap();
                assert!(assets_for(NAME, Some(&step)).is_err(), "{step:?}");
            }
        }
        let same: Value = serde_yaml::from_str(
            "variables: i\nvariable: v\nsense: minimise\nout: o\nsummary: ./o",
        )
        .unwrap();
        assert!(assets_for(NAME, Some(&same)).is_err());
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
        let step: Value = serde_yaml::from_str(
            "variables: i\nvariable: v\nsense: minimise\nout: new/o\nsummary: away/new/s",
        )
        .unwrap();
        let err = Highs.run(&step, &ctx).unwrap_err().to_string();
        assert!(
            err.contains("`summary: ") && err.contains("outside the Protocol"),
            "{err}"
        );
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
        assert!(!protocol.path().join("new").exists());
    }

    #[test]
    fn it_argv_carries_only_the_keys_set() {
        let argv = |extra: &str| {
            let cfg = HighsConfig::parse(&with(extra)).unwrap();
            invocation(&cfg, Path::new("proto")).unwrap()[3..].to_vec()
        };
        assert_eq!(
            argv(&format!(
                "objective: -profit\nlower: least\nupper: most\ntype: kind\n\
                 constraint_lower: min\ntime_limit: 9\nmip_gap: 0.25\n\
                 {LIMITS}{CURVE}"
            )),
            [
                "--variables=proto/build/v.parquet",
                "--variable=product",
                "--sense=maximise",
                "--objective=-profit",
                "--lower=least",
                "--upper=most",
                "--type=kind",
                "--constraints=proto/build/c.parquet",
                "--constraint=plant",
                "--constraint-lower=min",
                "--constraint-upper=hours",
                "--coefficients=proto/build/a.parquet",
                "--coefficient=used",
                "--quadratic=proto/build/q.parquet",
                "--other-variable=other",
                "--time-limit=9",
                "--mip-gap=0.25",
                "--out=proto/build/out.parquet",
                "--summary=proto/build/summary.parquet",
            ]
        );
        assert_eq!(argv("").len(), 5);
    }
}
