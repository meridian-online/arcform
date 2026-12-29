//! Survival analysis, named probability distributions and density estimation:
//! `fit-survival`, `evaluate-distribution` and `estimate-density`.
//!
//! `fit-survival` runs in plain DuckDB SQL for both Kaplan-Meier (one row per
//! event time, with Greenwood log-log intervals) and Cox proportional hazards
//! (Newton-Raphson with Efron or Breslow ties and Gauss-Jordan inversion).
//! `estimate-density` runs in plain DuckDB SQL too, by Gaussian kernels or a
//! Ram and Gray density estimation tree. `evaluate-distribution` uses the
//! vetted `stochastic` extension from Query.Farm.

use super::extension_ops::{arg_str, forbid_args, require_arg};
use super::join_ops::{format_sql_number, sql_literal};
use super::table_ops::{check_disjoint_columns, check_no_duplicate_columns};
use super::*;

pub(super) const FIT_SURVIVAL: &str = "fit-survival";
pub(super) const EVALUATE_DISTRIBUTION: &str = "evaluate-distribution";
pub(super) const ESTIMATE_DENSITY: &str = "estimate-density";

const SURVIVAL_METHODS: [&str; 2] = ["kaplan_meier", "cox"];
const COX_TIES: [&str; 2] = ["efron", "breslow"];
const COX_MAX_ITER: usize = 50;
const COX_MAX_FEATURES: usize = 50;

const KM_RESERVED_COLUMNS: [&str; 7] = [
    "time",
    "at_risk",
    "events",
    "survival",
    "std_error",
    "ci_lower",
    "ci_upper",
];

const DIST_FUNCTIONS: [&str; 4] = ["density", "cdf", "quantile", "sample"];

const DENSITY_METHODS: [&str; 2] = ["gaussian_kernel", "density_tree"];
const BANDWIDTH_RULES: [&str; 2] = ["scott", "silverman"];
const DENSITY_MAX_COLUMNS: usize = 20;

/// Largest whole number represented exactly in an IEEE-754 `f64`.
const MAX_WHOLE: f64 = 9_007_199_254_740_991.0;

const fn table_role(description: &'static str) -> Role {
    Role {
        name: "table",
        kind: "table",
        list: false,
        required: true,
        of: None,
        min_items: None,
        description,
    }
}

const fn column_role(description: &'static str) -> Role {
    Role {
        name: "column",
        kind: "column",
        list: false,
        required: false,
        of: Some("table"),
        min_items: None,
        description,
    }
}

pub(super) const FIT_SURVIVAL_OP: Operation = Operation {
    long_name: FIT_SURVIVAL,
    stage: Stage::Model,
    summary: "Fits a Kaplan-Meier survival curve (one row per event time) or a Cox proportional hazards regression, in DuckDB SQL.",
    reads: &[
        table_role("The table of subjects, one row per observation."),
        column_role("A duration, event, group or covariate column of `table`."),
    ],
    writes: &[STEP_TABLE],
    parameters: fit_survival_parameters,
    sql: fit_survival_sql,
    recognised: None,
    checks: Some(fit_survival_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const EVALUATE_DISTRIBUTION_OP: Operation = Operation {
    long_name: EVALUATE_DISTRIBUTION,
    stage: Stage::Model,
    summary: "Adds a column from a named probability distribution's density, cumulative probability, quantile or random sample.",
    reads: &[
        table_role("The table to add the distribution column to."),
        column_role(
            "The numeric input column (`x` for density and cdf, probability `p` for quantile), when `function` is not `sample`.",
        ),
    ],
    writes: &[STEP_TABLE],
    parameters: evaluate_distribution_parameters,
    sql: evaluate_distribution_sql,
    recognised: None,
    checks: Some(evaluate_distribution_checks),
    reads_checks: None,
    notes: None,
    extensions: Some(stochastic_extension),
    extension_hint: Some(ExtensionHint::Fixed(&["stochastic"])),
    preview_sql: None,
    outputs: None,
};

pub(super) const ESTIMATE_DENSITY_OP: Operation = Operation {
    long_name: ESTIMATE_DENSITY,
    stage: Stage::Model,
    summary: "Fits a probability density to a sample by Gaussian kernels or a density tree and evaluates it at query points, in DuckDB SQL.",
    reads: &[
        table_role("The sample table the density is fitted to."),
        column_role("A numeric column of the sample table, which `columns` may name."),
        Role {
            name: "queries",
            kind: "table",
            list: false,
            required: false,
            of: None,
            min_items: None,
            description: "Optional table of query points at which to evaluate the fitted density; when omitted, evaluates at the rows of `table` or on an evenly spaced grid when `grid_points` is set.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: estimate_density_parameters,
    sql: estimate_density_sql,
    recognised: None,
    checks: Some(estimate_density_checks),
    reads_checks: Some(estimate_density_reads_checks),
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

fn stochastic_extension(_: &Recording) -> Vec<&'static str> {
    vec!["stochastic"]
}

fn closed_object(properties: serde_json::Value, required: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": properties,
        "required": required,
    })
}

fn column_schema(role: &str, description: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "string",
        "x-kind": "column",
        "x-of": [role],
        "description": description,
    })
}

fn all_present<'a>(columns: impl IntoIterator<Item = &'a str>) -> String {
    columns
        .into_iter()
        .map(|c| format!("{} IS NOT NULL", column_ident(c)))
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn arg_f64(arguments: &serde_json::Map<String, serde_json::Value>, key: &str, default: f64) -> f64 {
    arguments
        .get(key)
        .and_then(serde_json::Value::as_f64)
        .unwrap_or(default)
}

fn arg_u64(arguments: &serde_json::Map<String, serde_json::Value>, key: &str, default: u64) -> u64 {
    arguments
        .get(key)
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(default)
}

/// Acklam's rational approximation to the inverse standard normal CDF
/// $\Phi^{-1}(p)$ for $0 < p < 1$ (relative error below $1.15 \times 10^{-9}$).
fn normal_quantile(p: f64) -> f64 {
    assert!(p > 0.0 && p < 1.0);
    const A: [f64; 6] = [
        -3.969_683_028_665_376e1,
        2.209_460_984_245_205e2,
        -2.759_285_104_469_687e2,
        1.383_577_518_672_69e2,
        -3.066_479_806_614_716e1,
        2.506_628_277_459_239,
    ];
    const B: [f64; 5] = [
        -5.447_609_879_822_406e1,
        1.615_858_368_580_409e2,
        -1.556_989_798_598_866e2,
        6.680_131_188_771_972e1,
        -1.328_068_155_288_572e1,
    ];
    const C: [f64; 6] = [
        -7.784_894_002_430_293e-3,
        -3.223_964_580_411_365e-1,
        -2.400_758_277_161_838,
        -2.549_732_539_343_734,
        4.374_664_141_464_968,
        2.938_163_982_698_783,
    ];
    const D: [f64; 4] = [
        7.784_695_709_041_462e-3,
        3.224_671_290_700_398e-1,
        2.445_134_137_142_996,
        3.754_408_661_907_416,
    ];
    const P_LOW: f64 = 0.02425;
    const P_HIGH: f64 = 1.0 - P_LOW;

    if p < P_LOW {
        let q = (-2.0 * p.ln()).sqrt();
        (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    } else if p <= P_HIGH {
        let q = p - 0.5;
        let r = q * q;
        (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
    } else {
        let q = (-2.0 * (1.0 - p).ln()).sqrt();
        -(((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    }
}

/// Two-sided standard normal Wald p-value $2\Phi(-|z|) = \operatorname{erfc}(|z|/\sqrt{2})$
/// via the Numerical Recipes Chebyshev approximation (relative error below $1.2 \times 10^{-7}$
/// across all $z \ge 0$, including deep tails), given `u = abs(z) / sqrt(2.0)` and
/// `t = 1.0 / (1.0 + 0.5 * u)`.
fn wald_p_value_sql(u_col: &str, t_col: &str) -> String {
    format!(
        "least(1.0, {t_col} * exp(-{u_col} * {u_col} - 1.26551223 \
         + {t_col} * (1.00002368 + {t_col} * (0.37409196 + {t_col} * (0.09678418 \
         + {t_col} * (-0.18628806 + {t_col} * (0.27886807 + {t_col} * (-1.13520398 \
         + {t_col} * (1.48851587 + {t_col} * (-0.82215223 + {t_col} * 0.17087277))))))))))"
    )
}

// ------------------------------------------------------------- fit-survival

fn fit_survival_parameters() -> serde_json::Value {
    closed_object(
        serde_json::json!({
            "time_column": column_schema(
                "table",
                "The numeric column holding each subject's observed duration (time to event or right-censoring). Must be finite and non-negative; rows with NULL in `time_column`, `event_column`, `group_column` (`kaplan_meier`) or `features` (`cox`) are left out of the fit."
            ),
            "event_column": column_schema(
                "table",
                "The event indicator column: `true` or `1` when the event occurred, `false` or `0` when right-censored. Rows with NULL in this column are left out of the fit."
            ),
            "method": {
                "type": "string",
                "enum": SURVIVAL_METHODS,
                "default": SURVIVAL_METHODS[0],
                "description": "`kaplan_meier` computes the product-limit survival curve, one row per event time (per group when `group_column` is set); `cox` fits a Cox proportional hazards regression on `features`.",
            },
            "group_column": column_schema(
                "table",
                "Optional grouping column for `kaplan_meier`, fitting a separate survival curve per group. Rows with NULL in `group_column` are left out of the fit."
            ),
            "features": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "maxItems": COX_MAX_FEATURES,
                "description": "Numeric covariate columns for `cox`. Turn categories into numbers with `encode-column` first; rows with NULL in any feature column are left out of the fit.",
            },
            "ties": {
                "type": "string",
                "enum": COX_TIES,
                "default": COX_TIES[0],
                "description": "How `cox` handles tied event times: `efron` (default) or `breslow`.",
            },
            "confidence": {
                "type": "number",
                "exclusiveMinimum": 0,
                "exclusiveMaximum": 1,
                "default": 0.95,
                "description": "Confidence level for survival intervals (`kaplan_meier`, Greenwood log-log interval) or coefficient and hazard-ratio intervals (`cox`).",
            },
        }),
        &["time_column", "event_column"],
    )
}

fn fit_survival_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let time = arg_str(arguments, "time_column").unwrap_or_default();
    let event = arg_str(arguments, "event_column").unwrap_or_default();
    check_disjoint_columns(
        FIT_SURVIVAL,
        "time_column",
        &[time],
        "event_column",
        &[event],
    )?;
    let method = arg_str(arguments, "method").unwrap_or(SURVIVAL_METHODS[0]);
    let context = format!("with `method: \"{method}\"`");
    match method {
        "kaplan_meier" => {
            forbid_args(FIT_SURVIVAL, &context, arguments, &["features", "ties"])?;
            if let Some(group) = arg_str(arguments, "group_column") {
                check_disjoint_columns(
                    FIT_SURVIVAL,
                    "group_column",
                    &[group],
                    "time_column",
                    &[time],
                )?;
                check_disjoint_columns(
                    FIT_SURVIVAL,
                    "group_column",
                    &[group],
                    "event_column",
                    &[event],
                )?;
                if KM_RESERVED_COLUMNS
                    .iter()
                    .any(|r| r.eq_ignore_ascii_case(group))
                {
                    return Err(refused(format!(
                        "`group_column` `{group}` of `{FIT_SURVIVAL}` clashes with the fixed output column `{}`; rename it first",
                        group.to_ascii_lowercase()
                    )));
                }
            }
        }
        _ => {
            require_arg(FIT_SURVIVAL, &context, arguments, "features")?;
            forbid_args(FIT_SURVIVAL, &context, arguments, &["group_column"])?;
            let features = string_list(arguments, "features");
            if features.len() > COX_MAX_FEATURES {
                return Err(refused(format!(
                    "`features` of `{FIT_SURVIVAL}` takes at most {COX_MAX_FEATURES} columns, not {}",
                    features.len()
                )));
            }
            check_no_duplicate_columns(FIT_SURVIVAL, "features", &features)?;
            check_disjoint_columns(FIT_SURVIVAL, "time_column", &[time], "features", &features)?;
            check_disjoint_columns(
                FIT_SURVIVAL,
                "event_column",
                &[event],
                "features",
                &features,
            )?;
        }
    }
    Ok(())
}

fn fit_survival_sql(recording: &Recording) -> String {
    match arg_str(recording.arguments, "method").unwrap_or(SURVIVAL_METHODS[0]) {
        "kaplan_meier" => kaplan_meier_sql(recording),
        _ => cox_sql(recording),
    }
}

/// Validates and converts an event column (boolean or 0/1 numeric) to `BOOLEAN`.
fn checked_event_sql(event_ident: &str) -> String {
    format!(
        "CASE WHEN CAST({event_ident} AS DOUBLE) IN (0.0, 1.0) \
         THEN CAST({event_ident} AS DOUBLE) = 1.0 \
         ELSE error('{FIT_SURVIVAL}: event values must be 0, 1, false or true') END"
    )
}

/// Validates and converts a time column to finite non-negative `DOUBLE`.
fn checked_time_sql(time_ident: &str) -> String {
    format!(
        "CASE WHEN isfinite(CAST({time_ident} AS DOUBLE)) AND CAST({time_ident} AS DOUBLE) >= 0.0 \
         THEN CAST({time_ident} AS DOUBLE) \
         ELSE error('{FIT_SURVIVAL}: time values must be finite and non-negative') END"
    )
}

fn kaplan_meier_sql(recording: &Recording) -> String {
    let step = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let time_col = recording.column("time_column");
    let event_col = recording.column("event_column");
    let group_name = arg_str(recording.arguments, "group_column");
    let confidence = arg_f64(recording.arguments, "confidence", 0.95);
    let z = normal_quantile(1.0 - (1.0 - confidence) * 0.5);
    let z_sql = format!("{z:.17}");

    let present = match group_name {
        Some(g) => all_present([
            recording.text("time_column"),
            recording.text("event_column"),
            g,
        ]),
        None => all_present([
            recording.text("time_column"),
            recording.text("event_column"),
        ]),
    };

    let checked_t = checked_time_sql(&time_col);
    let checked_e = checked_event_sql(&event_col);

    let (grp_select, grp_col, grp_group, grp_part, grp_order, grp_out) = match group_name {
        Some(g) => {
            let gi = column_ident(g);
            (
                format!("{gi} AS __arc_g, "),
                "__arc_g, ",
                "__arc_g, ",
                "PARTITION BY __arc_g ",
                "__arc_g, ",
                format!("__arc_g AS {gi}, "),
            )
        }
        None => (String::new(), "", "", "", "", String::new()),
    };

    let group_event_check = if group_name.is_some() {
        format!(
            "WHEN (SELECT min(CAST(__arc_g AS VARCHAR)) FROM (\
               SELECT __arc_g FROM __arc_raw GROUP BY __arc_g HAVING count(*) FILTER (WHERE __arc_ev) = 0\
             )) IS NOT NULL THEN error('{FIT_SURVIVAL}: group ''' || (\
               SELECT min(CAST(__arc_g AS VARCHAR)) FROM (\
                 SELECT __arc_g FROM __arc_raw GROUP BY __arc_g HAVING count(*) FILTER (WHERE __arc_ev) = 0\
               )\
             ) || ''' has no events; at least one event is required per group')\n    "
        )
    } else {
        String::new()
    };

    format!(
        "CREATE OR REPLACE TABLE {step} AS\n\
         WITH __arc_raw AS MATERIALIZED (\n  \
           SELECT {grp_select}{checked_t} AS __arc_t, {checked_e} AS __arc_ev\n  \
           FROM {from}\n  \
           WHERE {present}\n\
         ),\n\
         __arc_checked AS MATERIALIZED (\n  \
           SELECT CASE\n    \
             WHEN count(*) = 0 THEN error('{FIT_SURVIVAL}: no complete rows to fit')\n    \
             WHEN count(*) FILTER (WHERE __arc_ev) = 0 THEN error('{FIT_SURVIVAL}: at least one event is required')\n    \
             {group_event_check}ELSE count(*) END AS __arc_n\n  \
           FROM __arc_raw\n\
         ),\n\
         __arc_times AS (\n  \
           SELECT {grp_col}__arc_t AS time,\n         \
             count(*) AS __arc_exits,\n         \
             count(*) FILTER (WHERE __arc_ev) AS events\n  \
           FROM __arc_raw, __arc_checked\n  \
           WHERE __arc_n > 0\n  \
           GROUP BY {grp_group}__arc_t\n\
         ),\n\
         __arc_risk AS (\n  \
           SELECT {grp_col}time,\n         \
             CAST(sum(__arc_exits) OVER ({grp_part}ORDER BY time DESC ROWS UNBOUNDED PRECEDING) AS BIGINT) AS at_risk,\n         \
             CAST(events AS BIGINT) AS events\n  \
           FROM __arc_times\n\
         ),\n\
         __arc_events AS (\n  \
           SELECT {grp_col}time, at_risk, events,\n         \
             CASE WHEN max(CASE WHEN events = at_risk THEN 1 ELSE 0 END) OVER ({grp_part}ORDER BY time ROWS UNBOUNDED PRECEDING) = 1\n              \
               THEN 0.0\n              \
               ELSE exp(sum(CASE WHEN events < at_risk THEN ln(1.0 - CAST(events AS DOUBLE) / CAST(at_risk AS DOUBLE)) ELSE 0.0 END) OVER ({grp_part}ORDER BY time ROWS UNBOUNDED PRECEDING))\n             END AS survival,\n         \
             sum(CASE WHEN events < at_risk THEN CAST(events AS DOUBLE) / (CAST(at_risk AS DOUBLE) * CAST(at_risk - events AS DOUBLE)) ELSE 0.0 END) OVER ({grp_part}ORDER BY time ROWS UNBOUNDED PRECEDING) AS __arc_gsum\n  \
           FROM __arc_risk\n  \
           WHERE events > 0\n\
         )\n\
         SELECT {grp_out}time, at_risk, events, survival,\n       \
           CASE WHEN survival <= 0.0 THEN 0.0 ELSE survival * sqrt(__arc_gsum) END AS std_error,\n       \
           CASE WHEN survival <= 0.0 THEN 0.0\n            \
                WHEN survival >= 1.0 THEN 1.0\n            \
                ELSE pow(survival, exp(({z_sql}::DOUBLE) * sqrt(__arc_gsum) / (-ln(survival))))\n           END AS ci_lower,\n       \
           CASE WHEN survival <= 0.0 THEN 0.0\n            \
                WHEN survival >= 1.0 THEN 1.0\n            \
                ELSE pow(survival, exp(-({z_sql}::DOUBLE) * sqrt(__arc_gsum) / (-ln(survival))))\n           END AS ci_upper\n\
         FROM __arc_events\n\
         ORDER BY {grp_order}time;\n"
    )
}

fn cox_sql(recording: &Recording) -> String {
    let step = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let time_col = recording.column("time_column");
    let event_col = recording.column("event_column");
    let features = string_list(recording.arguments, "features");
    let ties = arg_str(recording.arguments, "ties").unwrap_or(COX_TIES[0]);
    let confidence = arg_f64(recording.arguments, "confidence", 0.95);
    let z_crit = normal_quantile(1.0 - (1.0 - confidence) * 0.5);
    let z_crit_sql = format!("{z_crit:.17}");

    let p = features.len();
    let w = 2 * p + 1;

    let present = all_present(
        [
            recording.text("time_column"),
            recording.text("event_column"),
        ]
        .into_iter()
        .chain(features.iter().copied()),
    );
    let checked_t = checked_time_sql(&time_col);
    let checked_e = checked_event_sql(&event_col);

    let feat_casts: Vec<String> = features
        .iter()
        .map(|f| {
            let fi = column_ident(f);
            let msg = sql_literal(&format!(
                "{FIT_SURVIVAL}: feature `{f}` holds a non-finite value"
            ));
            format!(
                "CASE WHEN isfinite(CAST({fi} AS DOUBLE)) THEN CAST({fi} AS DOUBLE) \
                 ELSE error({msg}) END"
            )
        })
        .collect();
    let mu_exprs: Vec<String> = (1..=p).map(|j| format!("avg(x[{j}])")).collect();
    let sd_exprs: Vec<String> = (1..=p)
        .enumerate()
        .map(|(idx, j)| {
            let name = features[idx];
            let msg = sql_literal(&format!(
                "{FIT_SURVIVAL}: feature `{name}` is constant or invalid and cannot be fitted in Cox regression"
            ));
            format!(
                "CASE WHEN stddev_pop(x[{j}]) IS NULL OR stddev_pop(x[{j}]) <= 0.0 OR NOT isfinite(stddev_pop(x[{j}])) \
                 THEN error({msg}) \
                 ELSE stddev_pop(x[{j}]) END"
            )
        })
        .collect();
    let z_std_exprs: Vec<String> = (1..=p)
        .map(|j| format!("(x[{j}] - mu[{j}]) / sd[{j}]"))
        .collect();

    let s2_pairs: Vec<(usize, usize)> = (0..p).flat_map(|i| (i..p).map(move |j| (i, j))).collect();
    let s1_exprs: Vec<String> = (1..=p).map(|j| format!("sum(w * z[{j}])")).collect();
    let e1_exprs: Vec<String> = (1..=p)
        .map(|j| format!("sum(CASE WHEN ev THEN w * z[{j}] ELSE 0.0 END)"))
        .collect();
    let s2_exprs: Vec<String> = s2_pairs
        .iter()
        .map(|&(i, j)| format!("sum(w * z[{}] * z[{}])", i + 1, j + 1))
        .collect();
    let e2_exprs: Vec<String> = s2_pairs
        .iter()
        .map(|&(i, j)| {
            format!(
                "sum(CASE WHEN ev THEN w * z[{}] * z[{}] ELSE 0.0 END)",
                i + 1,
                j + 1
            )
        })
        .collect();
    let rs1_exprs: Vec<String> = (1..=p)
        .map(|j| format!("sum(t_s1[{j}]) OVER (ORDER BY t DESC ROWS UNBOUNDED PRECEDING)"))
        .collect();
    let rs2_exprs: Vec<String> = (1..=s2_pairs.len())
        .map(|idx| format!("sum(t_s2[{idx}]) OVER (ORDER BY t DESC ROWS UNBOUNDED PRECEDING)"))
        .collect();
    let ev_z_exprs: Vec<String> = (1..=p)
        .map(|j| format!("sum(CASE WHEN ev THEN z[{j}] ELSE 0.0 END)"))
        .collect();

    let a_source = if ties == "efron" {
        "CAST(unnest(range(0, d)) AS DOUBLE) / CAST(d AS DOUBLE) AS a, 1.0::DOUBLE AS mult"
    } else {
        "0.0::DOUBLE AS a, CAST(d AS DOUBLE) AS mult"
    };

    let grad_exprs: Vec<String> = (1..=p)
        .map(|j| {
            format!(
                "sum(mult * (ev_z[{j}] / CAST(d AS DOUBLE) - (r_s1[{j}] - a * e1[{j}]) / (r_s0 - a * e0)))"
            )
        })
        .collect();
    let h_upper_exprs: Vec<String> = s2_pairs
        .iter()
        .enumerate()
        .map(|(idx, &(i, j))| {
            let idx1 = idx + 1;
            let i1 = i + 1;
            let j1 = j + 1;
            format!(
                "sum(mult * ((r_s2[{idx1}] - a * e2[{idx1}]) / (r_s0 - a * e0) \
                 - ((r_s1[{i1}] - a * e1[{i1}]) / (r_s0 - a * e0)) * ((r_s1[{j1}] - a * e1[{j1}]) / (r_s0 - a * e0))))"
            )
        })
        .collect();

    let mut pair_idx = std::collections::BTreeMap::new();
    for (idx, &pair) in s2_pairs.iter().enumerate() {
        pair_idx.insert(pair, idx + 1);
    }
    let mut mat_cells = Vec::with_capacity(p * w);
    let mut diag_cells = Vec::with_capacity(p);
    for r in 0..p {
        diag_cells.push(format!("abs(h_u[{}])", pair_idx[&(r, r)]));
        for c in 0..p {
            let key = (r.min(c), r.max(c));
            mat_cells.push(format!("h_u[{}]", pair_idx[&key]));
        }
        for c in 0..p {
            mat_cells.push(if r == c { "1.0" } else { "0.0" }.to_string());
        }
        mat_cells.push(format!("g[{}]", r + 1));
    }
    let mat_init = format!("[{}]", mat_cells.join(", "));
    let diag_scale = format!("greatest(1.0, {})", diag_cells.join(", "));
    let zeros_p = format!("[{}]", vec!["0.0"; p].join(", "));
    let feat_literals = format!(
        "[{}]",
        features
            .iter()
            .map(|f| sql_literal(f))
            .collect::<Vec<_>>()
            .join(", ")
    );

    let raw_delta_terms: Vec<String> = (0..p).map(|r| format!("m[{}]", r * w + w)).collect();
    let max_raw_delta = if p == 1 {
        format!("abs({})", raw_delta_terms[0])
    } else {
        format!(
            "greatest({})",
            raw_delta_terms
                .iter()
                .map(|t| format!("abs({t})"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    // Cap the initial step magnitude to 5.0 (in standardised units) so steep
    // first gradients do not overflow exp() before line-search backtracking.
    let damped_scale =
        format!("CASE WHEN {max_raw_delta} > 5.0 THEN 5.0 / {max_raw_delta} ELSE 1.0 END");
    let delta_extract = format!(
        "[{}]",
        raw_delta_terms
            .iter()
            .map(|t| format!("({t}) * ({damped_scale})"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let beta_plus_delta = format!(
        "[{}]",
        raw_delta_terms
            .iter()
            .enumerate()
            .map(|(r, t)| format!("beta[{}] + ({t}) * ({damped_scale})", r + 1))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let beta_half = format!(
        "[{}]",
        (1..=p)
            .map(|j| format!("prev_beta[{j}] + (step * 0.5) * delta[{j}]"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let max_step_delta = if p == 1 {
        "abs(step * delta[1])".to_string()
    } else {
        format!(
            "greatest({})",
            (1..=p)
                .map(|j| format!("abs(step * delta[{j}])"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };

    let p_val = wald_p_value_sql("__arc_u", "__arc_t");
    let reject = "iter > 0 AND (NOT isfinite(ll) OR ll < prev_ll - 1e-10 * greatest(1.0, abs(prev_ll))) AND step > 1e-8";

    format!(
        "CREATE OR REPLACE TABLE {step} AS\n\
         WITH RECURSIVE\n\
         __arc_raw AS MATERIALIZED (\n  \
           SELECT {checked_t} AS t, {checked_e} AS ev, [{}] AS x\n  \
           FROM {from}\n  \
           WHERE {present}\n\
         ),\n\
         __arc_checked AS MATERIALIZED (\n  \
           SELECT CASE\n    \
             WHEN count(*) <= {p} THEN error('{FIT_SURVIVAL}: Cox regression needs more complete rows than features ({p})')\n    \
             WHEN count(*) FILTER (WHERE ev) = 0 THEN error('{FIT_SURVIVAL}: at least one event is required')\n    \
             ELSE count(*) END AS n\n  \
           FROM __arc_raw\n\
         ),\n\
         __arc_stats AS MATERIALIZED (\n  \
           SELECT [{}] AS mu, [{}] AS sd\n  \
           FROM __arc_raw, __arc_checked\n  \
           WHERE n > 0\n\
         ),\n\
         __arc_x AS MATERIALIZED (\n  \
           SELECT t, ev, [{}] AS z\n  \
           FROM __arc_raw, __arc_stats\n\
         ),\n\
         __arc_nr(iter, phase, k, beta, prev_beta, prev_ll, delta, step, mat, scale, ll, status, done) AS (\n  \
           SELECT 0, 'eval', 0, {zeros_p}::DOUBLE[], {zeros_p}::DOUBLE[], '-inf'::DOUBLE, {zeros_p}::DOUBLE[], 1.0::DOUBLE, []::DOUBLE[], 1.0::DOUBLE, '-inf'::DOUBLE, 'running', false\n  \
           UNION ALL\n  \
           (\n    \
             WITH cur AS MATERIALIZED (SELECT * FROM __arc_nr WHERE NOT done),\n    \
             eval_pass AS (\n      \
               SELECT\n        \
                 any_value(iter) AS iter,\n        \
                 any_value(beta) AS beta,\n        \
                 any_value(prev_beta) AS prev_beta,\n        \
                 any_value(prev_ll) AS prev_ll,\n        \
                 any_value(delta) AS delta,\n        \
                 any_value(step) AS step,\n        \
                 sum(mult * (ev_eta / CAST(d AS DOUBLE) - ln(r_s0 - a * e0))) AS ll,\n        \
                 [{}] AS g,\n        \
                 [{}] AS h_u\n      \
               FROM (\n        \
                 SELECT iter, beta, prev_beta, prev_ll, delta, step,\n               \
                   d, ev_eta, ev_z, e0, e1, e2, r_s0, r_s1, r_s2,\n               \
                   {a_source}\n        \
                 FROM (\n          \
                   SELECT iter, beta, prev_beta, prev_ll, delta, step,\n                 \
                     t, d, ev_eta, ev_z, e0, e1, e2,\n                 \
                     sum(t_s0) OVER (ORDER BY t DESC ROWS UNBOUNDED PRECEDING) AS r_s0,\n                 \
                     [{}] AS r_s1,\n                 \
                     [{}] AS r_s2\n          \
                   FROM (\n            \
                     SELECT any_value(iter) AS iter, any_value(beta) AS beta,\n                   \
                       any_value(prev_beta) AS prev_beta, any_value(prev_ll) AS prev_ll,\n                   \
                       any_value(delta) AS delta, any_value(step) AS step,\n                   \
                       t,\n                   \
                       count(*) FILTER (WHERE ev) AS d,\n                   \
                       sum(CASE WHEN ev THEN eta ELSE 0.0 END) AS ev_eta,\n                   \
                       [{}] AS ev_z,\n                   \
                       sum(w) AS t_s0,\n                   \
                       [{}] AS t_s1,\n                   \
                       [{}] AS t_s2,\n                   \
                       sum(CASE WHEN ev THEN w ELSE 0.0 END) AS e0,\n                   \
                       [{}] AS e1,\n                   \
                       [{}] AS e2\n            \
                     FROM (\n              \
                       SELECT c.iter, c.beta, c.prev_beta, c.prev_ll, c.delta, c.step,\n                     \
                         x.t, x.ev, x.z,\n                     \
                         list_dot_product(x.z, c.beta) AS eta,\n                     \
                         exp(greatest(least(list_dot_product(x.z, c.beta), 500.0), -500.0)) AS w\n              \
                       FROM cur c, __arc_x x\n              \
                       WHERE c.phase = 'eval'\n            \
                     )\n            \
                     GROUP BY t\n          \
                   )\n        \
                 )\n        \
                 WHERE d > 0\n      \
               )\n      \
               HAVING count(*) > 0\n    \
             ),\n    \
             elim_pass AS (\n      \
               SELECT\n        \
                 iter, k, beta, prev_beta, prev_ll, delta, step, scale, ll, piv_val,\n        \
                 CASE WHEN abs(piv_val) <= 1e-12 * scale OR NOT isfinite(piv_val) THEN mat\n             \
                      ELSE list_transform(range(0, {}), lambda idx:\n               \
                        CASE WHEN (idx // {w}) + 1 = k\n                 \
                          THEN mat[(piv - 1) * {w} + (idx % {w}) + 1] / piv_val\n                 \
                          ELSE mat[(CASE WHEN (idx // {w}) + 1 = piv THEN k ELSE (idx // {w}) + 1 END - 1) * {w} + (idx % {w}) + 1]\n                      \
                               - mat[(CASE WHEN (idx // {w}) + 1 = piv THEN k ELSE (idx // {w}) + 1 END - 1) * {w} + k]\n                        \
                                 * (mat[(piv - 1) * {w} + (idx % {w}) + 1] / piv_val)\n               \
                        END)\n        \
                 END AS m\n      \
               FROM (\n        \
                 SELECT *, mat[(piv - 1) * {w} + k] AS piv_val\n        \
                 FROM (\n          \
                   SELECT iter, k, beta, prev_beta, prev_ll, delta, step, mat, scale, ll,\n                 \
                     list_reduce(range(k, {}), lambda best, r: CASE WHEN abs(mat[(r - 1) * {w} + k]) > abs(mat[(best - 1) * {w} + k]) THEN r ELSE best END) AS piv\n          \
                   FROM cur\n          \
                   WHERE phase = 'elim'\n        \
                 )\n      \
               )\n    \
             )\n    \
             SELECT\n      \
               iter,\n      \
               CASE WHEN {reject} THEN 'eval' ELSE 'elim' END,\n      \
               CASE WHEN {reject} THEN 0 ELSE 1 END,\n      \
               CASE WHEN {reject} THEN {beta_half} ELSE beta END,\n      \
               prev_beta, prev_ll, delta,\n      \
               CASE WHEN {reject} THEN step * 0.5 ELSE step END,\n      \
               CASE WHEN {reject} THEN []::DOUBLE[] ELSE {mat_init} END,\n      \
               {diag_scale},\n      \
               ll,\n      \
               'running',\n      \
               false\n    \
             FROM eval_pass\n    \
             UNION ALL\n    \
             SELECT\n      \
               CASE WHEN k < {p} THEN iter ELSE iter + 1 END,\n      \
               CASE WHEN k < {p} THEN 'elim' ELSE 'eval' END,\n      \
               CASE WHEN k < {p} THEN k + 1 ELSE 0 END,\n      \
               CASE WHEN k < {p} OR abs(piv_val) <= 1e-12 * scale OR NOT isfinite(piv_val) OR {max_raw_delta} < 1e-9 OR (step <= 1e-8 AND {max_step_delta} < 1e-7) OR iter >= {COX_MAX_ITER}\n            \
                 THEN beta ELSE {beta_plus_delta} END,\n      \
               CASE WHEN k < {p} THEN prev_beta ELSE beta END,\n      \
               CASE WHEN k < {p} THEN prev_ll ELSE ll END,\n      \
               CASE WHEN k < {p} THEN delta ELSE {delta_extract} END,\n      \
               CASE WHEN k < {p} THEN step ELSE 1.0::DOUBLE END,\n      \
               m, scale, ll,\n      \
               CASE WHEN abs(piv_val) <= 1e-12 * scale OR NOT isfinite(piv_val) THEN 'singular'\n            \
                    WHEN k = {p} AND ({max_raw_delta} < 1e-9 OR (step <= 1e-8 AND {max_step_delta} < 1e-7)) THEN 'converged'\n            \
                    WHEN k = {p} AND iter >= {COX_MAX_ITER} THEN 'diverged'\n            \
                    ELSE 'running' END,\n      \
               (abs(piv_val) <= 1e-12 * scale OR NOT isfinite(piv_val))\n         \
                 OR (k = {p} AND ({max_raw_delta} < 1e-9 OR (step <= 1e-8 AND {max_step_delta} < 1e-7) OR iter >= {COX_MAX_ITER}))\n    \
             FROM elim_pass\n  \
           )\n\
         ),\n\
         __arc_final AS (\n  \
           SELECT\n    \
             CASE\n      \
               WHEN status = 'singular' THEN error('{FIT_SURVIVAL}: singular information matrix; check for collinear covariates or complete separation')\n      \
               WHEN status <> 'converged' THEN error('{FIT_SURVIVAL}: Cox regression did not converge; check for collinear covariates or complete separation')\n      \
               ELSE beta END AS beta,\n    \
             mat\n  \
           FROM __arc_nr\n  \
           WHERE done\n  \
           LIMIT 1\n\
         ),\n\
         __arc_rows AS (\n  \
           SELECT\n    \
             j,\n    \
             {feat_literals}[j] AS feature,\n    \
             beta[j] / sd[j] AS coefficient,\n    \
             CASE WHEN mat[(j - 1) * {w} + {p} + j] > 0.0 AND isfinite(mat[(j - 1) * {w} + {p} + j])\n          \
               THEN sqrt(mat[(j - 1) * {w} + {p} + j]) / sd[j]\n          \
               ELSE error('{FIT_SURVIVAL}: non-positive variance estimate; check for collinear covariates or complete separation') END AS std_error\n  \
           FROM __arc_final, __arc_stats, unnest(range(1, {})) AS _(j)\n\
         ),\n\
         __arc_scored AS (\n  \
           SELECT j, feature, coefficient, exp(coefficient) AS hazard_ratio, std_error,\n         \
             coefficient / std_error AS z_score,\n         \
             abs(coefficient / std_error) / sqrt(2.0) AS __arc_u,\n         \
             1.0 / (1.0 + 0.5 * (abs(coefficient / std_error) / sqrt(2.0))) AS __arc_t\n  \
           FROM __arc_rows\n\
         )\n\
         SELECT feature, coefficient, hazard_ratio, std_error, z_score,\n       \
           {p_val} AS p_value,\n       \
           coefficient - ({z_crit_sql}::DOUBLE) * std_error AS ci_lower,\n       \
           coefficient + ({z_crit_sql}::DOUBLE) * std_error AS ci_upper,\n       \
           exp(coefficient - ({z_crit_sql}::DOUBLE) * std_error) AS hazard_ratio_lower,\n       \
           exp(coefficient + ({z_crit_sql}::DOUBLE) * std_error) AS hazard_ratio_upper\n\
         FROM __arc_scored\n\
         ORDER BY j;\n",
        feat_casts.join(", "),
        mu_exprs.join(", "),
        sd_exprs.join(", "),
        z_std_exprs.join(", "),
        grad_exprs.join(", "),
        h_upper_exprs.join(", "),
        rs1_exprs.join(", "),
        rs2_exprs.join(", "),
        ev_z_exprs.join(", "),
        s1_exprs.join(", "),
        s2_exprs.join(", "),
        e1_exprs.join(", "),
        e2_exprs.join(", "),
        p * w,
        p + 1,
        p + 1,
    )
}

// --------------------------------------------------- evaluate-distribution

#[derive(Clone, Copy)]
enum ParamKind {
    /// Any finite real number.
    Real,
    /// Strictly positive real number (> 0).
    Positive,
    /// Non-negative real number (>= 0).
    NonNegative,
    /// Probability in [0, 1].
    ProbClosed,
    /// Probability in (0, 1].
    ProbOpenZero,
    /// Whole number >= 1 (passed as BIGINT).
    PosInt,
    /// Whole number >= 0 (passed as BIGINT).
    NonNegInt,
    /// Whole number (passed as DOUBLE to `uniform_int`).
    WholeReal,
}

#[derive(Clone, Copy)]
struct ParamSpec {
    name: &'static str,
    kind: ParamKind,
}

#[derive(Clone, Copy)]
enum ExtraCheck {
    None,
    /// First param strictly less than second (`min < max`).
    FirstLtSecond,
    /// First param less than or equal to second (`min <= max`, e.g. `uniform_int`).
    FirstLeSecond,
    /// Triangular: `lower <= mode <= upper` and `lower < upper`.
    Triangular,
    /// Hypergeometric: `successes <= population`, `draws <= population`, `population >= 1`.
    Hypergeometric,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Support {
    /// Continuous distribution evaluated directly on `CAST(x AS DOUBLE)`.
    Continuous,
    /// Discrete distribution whose `stochastic` PDF/CDF takes `DOUBLE` (floored).
    DiscreteDouble,
    /// Discrete distribution whose `stochastic` PDF/CDF takes `BIGINT` (floored and cast).
    DiscreteInt,
}

struct DistSpec {
    name: &'static str,
    params: &'static [ParamSpec],
    support: Support,
    extra: ExtraCheck,
}

const fn p(name: &'static str, kind: ParamKind) -> ParamSpec {
    ParamSpec { name, kind }
}

const fn cont(name: &'static str, params: &'static [ParamSpec], extra: ExtraCheck) -> DistSpec {
    DistSpec {
        name,
        params,
        support: Support::Continuous,
        extra,
    }
}

const fn disc(name: &'static str, params: &'static [ParamSpec], extra: ExtraCheck) -> DistSpec {
    DistSpec {
        name,
        params,
        support: Support::DiscreteDouble,
        extra,
    }
}

const fn disc_int(name: &'static str, params: &'static [ParamSpec], extra: ExtraCheck) -> DistSpec {
    DistSpec {
        name,
        params,
        support: Support::DiscreteInt,
        extra,
    }
}

const DISTRIBUTIONS: &[DistSpec] = &[
    cont(
        "arcsine",
        &[p("min", ParamKind::Real), p("max", ParamKind::Real)],
        ExtraCheck::FirstLtSecond,
    ),
    disc(
        "bernoulli",
        &[p("prob", ParamKind::ProbClosed)],
        ExtraCheck::None,
    ),
    cont(
        "beta",
        &[
            p("alpha", ParamKind::Positive),
            p("beta", ParamKind::Positive),
        ],
        ExtraCheck::None,
    ),
    disc(
        "binomial",
        &[
            p("trials", ParamKind::PosInt),
            p("prob", ParamKind::ProbClosed),
        ],
        ExtraCheck::None,
    ),
    cont(
        "cauchy",
        &[
            p("location", ParamKind::Real),
            p("scale", ParamKind::Positive),
        ],
        ExtraCheck::None,
    ),
    cont(
        "chi_squared",
        &[p("degrees_of_freedom", ParamKind::Positive)],
        ExtraCheck::None,
    ),
    cont(
        "exponential",
        &[p("rate", ParamKind::Positive)],
        ExtraCheck::None,
    ),
    cont(
        "extreme_value",
        &[
            p("location", ParamKind::Real),
            p("scale", ParamKind::Positive),
        ],
        ExtraCheck::None,
    ),
    cont(
        "fisher_f",
        &[p("d1", ParamKind::Positive), p("d2", ParamKind::Positive)],
        ExtraCheck::None,
    ),
    cont(
        "gamma",
        &[
            p("shape", ParamKind::Positive),
            p("scale", ParamKind::Positive),
        ],
        ExtraCheck::None,
    ),
    disc(
        "geometric",
        &[p("prob", ParamKind::ProbOpenZero)],
        ExtraCheck::None,
    ),
    disc(
        "hypergeometric",
        &[
            p("successes", ParamKind::NonNegInt),
            p("draws", ParamKind::NonNegInt),
            p("population", ParamKind::PosInt),
        ],
        ExtraCheck::Hypergeometric,
    ),
    cont(
        "inverse_chi_squared",
        &[
            p("degrees_of_freedom", ParamKind::Positive),
            p("scale", ParamKind::Positive),
        ],
        ExtraCheck::None,
    ),
    cont(
        "inverse_gamma",
        &[
            p("shape", ParamKind::Positive),
            p("scale", ParamKind::Positive),
        ],
        ExtraCheck::None,
    ),
    cont(
        "inverse_gaussian",
        &[
            p("mean", ParamKind::Positive),
            p("shape", ParamKind::Positive),
        ],
        ExtraCheck::None,
    ),
    cont(
        "kolmogorov_smirnov",
        &[p("sample_size", ParamKind::Positive)],
        ExtraCheck::None,
    ),
    cont(
        "laplace",
        &[
            p("location", ParamKind::Real),
            p("scale", ParamKind::Positive),
        ],
        ExtraCheck::None,
    ),
    cont(
        "logistic",
        &[
            p("location", ParamKind::Real),
            p("scale", ParamKind::Positive),
        ],
        ExtraCheck::None,
    ),
    cont(
        "lognormal",
        &[
            p("log_mean", ParamKind::Real),
            p("log_sd", ParamKind::Positive),
        ],
        ExtraCheck::None,
    ),
    disc(
        "negative_binomial",
        &[
            p("successes", ParamKind::PosInt),
            p("prob", ParamKind::ProbOpenZero),
        ],
        ExtraCheck::None,
    ),
    cont(
        "non_central_beta",
        &[
            p("alpha", ParamKind::Positive),
            p("beta", ParamKind::Positive),
            p("noncentrality", ParamKind::NonNegative),
        ],
        ExtraCheck::None,
    ),
    cont(
        "non_central_chi_squared",
        &[
            p("degrees_of_freedom", ParamKind::Positive),
            p("noncentrality", ParamKind::NonNegative),
        ],
        ExtraCheck::None,
    ),
    cont(
        "non_central_f",
        &[
            p("d1", ParamKind::Positive),
            p("d2", ParamKind::Positive),
            p("noncentrality", ParamKind::NonNegative),
        ],
        ExtraCheck::None,
    ),
    cont(
        "non_central_t",
        &[
            p("degrees_of_freedom", ParamKind::Positive),
            p("noncentrality", ParamKind::Real),
        ],
        ExtraCheck::None,
    ),
    cont(
        "normal",
        &[p("mean", ParamKind::Real), p("stddev", ParamKind::Positive)],
        ExtraCheck::None,
    ),
    cont(
        "pareto",
        &[
            p("scale", ParamKind::Positive),
            p("shape", ParamKind::Positive),
        ],
        ExtraCheck::None,
    ),
    disc(
        "poisson",
        &[p("rate", ParamKind::Positive)],
        ExtraCheck::None,
    ),
    cont(
        "rayleigh",
        &[p("scale", ParamKind::Positive)],
        ExtraCheck::None,
    ),
    cont(
        "skew_normal",
        &[
            p("location", ParamKind::Real),
            p("scale", ParamKind::Positive),
            p("shape", ParamKind::Real),
        ],
        ExtraCheck::None,
    ),
    cont(
        "students_t",
        &[p("degrees_of_freedom", ParamKind::Positive)],
        ExtraCheck::None,
    ),
    cont(
        "triangular",
        &[
            p("lower", ParamKind::Real),
            p("mode", ParamKind::Real),
            p("upper", ParamKind::Real),
        ],
        ExtraCheck::Triangular,
    ),
    disc_int(
        "uniform_int",
        &[
            p("min", ParamKind::WholeReal),
            p("max", ParamKind::WholeReal),
        ],
        ExtraCheck::FirstLeSecond,
    ),
    cont(
        "uniform_real",
        &[p("min", ParamKind::Real), p("max", ParamKind::Real)],
        ExtraCheck::FirstLtSecond,
    ),
    cont(
        "weibull",
        &[
            p("shape", ParamKind::Positive),
            p("scale", ParamKind::Positive),
        ],
        ExtraCheck::None,
    ),
];

fn find_distribution(name: &str) -> &'static DistSpec {
    DISTRIBUTIONS
        .iter()
        .find(|d| d.name == name)
        .expect("admitted distribution")
}

fn evaluate_distribution_parameters() -> serde_json::Value {
    let dist_names: Vec<&str> = DISTRIBUTIONS.iter().map(|d| d.name).collect();
    let param_listing: String = DISTRIBUTIONS
        .iter()
        .map(|d| {
            let names: Vec<String> = d.params.iter().map(|p| format!("`{}`", p.name)).collect();
            format!("`{}` ({})", d.name, names.join(", "))
        })
        .collect::<Vec<_>>()
        .join("; ");
    let params_desc = format!(
        "Named numeric parameters for `distribution`. For `lognormal`, `log_mean` and `log_sd` are \
         the mean and standard deviation of the natural logarithm. `geometric` and `negative_binomial` \
         count failures from 0 before the required successes. Parameters by distribution: {param_listing}."
    );
    closed_object(
        serde_json::json!({
            "distribution": {
                "type": "string",
                "enum": dist_names,
                "description": "The named probability distribution to evaluate, backed by the `stochastic` extension.",
            },
            "function": {
                "type": "string",
                "enum": DIST_FUNCTIONS,
                "description": "`density` computes the PDF (or PMF for discrete distributions) at `column`; `cdf` computes the cumulative probability P(X <= x); `quantile` computes the inverse CDF at probability `column`; `sample` draws one random value per row.",
            },
            "parameters": {
                "type": "object",
                "description": params_desc,
            },
            "column": column_schema(
                "table",
                "The numeric column of points (`x` for `density` and `cdf`, probability `p` in [0, 1] for `quantile`). Required unless `function` is `sample`, and forbidden for `sample`."
            ),
            "into": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "default": "value",
                "description": "Name of the evaluated column appended to every row of `table`.",
            },
            "seed": {
                "type": "number",
                "description": "Optional random seed for repeatable `sample` draws, independent of thread count. Each row's draw depends on the seed, the output column name (`into`) and the row number, so two steps with the same seed and different `into` names produce independent draws. Allowed only when `function` is `sample`.",
            },
        }),
        &["distribution", "function", "parameters"],
    )
}

fn evaluate_distribution_checks(
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let function = arg_str(arguments, "function").unwrap_or_default();
    let context = format!("with `function: \"{function}\"`");
    if function == "sample" {
        forbid_args(EVALUATE_DISTRIBUTION, &context, arguments, &["column"])?;
    } else {
        require_arg(EVALUATE_DISTRIBUTION, &context, arguments, "column")?;
        forbid_args(EVALUATE_DISTRIBUTION, &context, arguments, &["seed"])?;
    }

    let dist_name = arg_str(arguments, "distribution").unwrap_or_default();
    let spec = find_distribution(dist_name);
    let params = arguments
        .get("parameters")
        .and_then(serde_json::Value::as_object)
        .expect("admitted object");

    let expected_names: Vec<&str> = spec.params.iter().map(|param| param.name).collect();
    for key in params.keys() {
        if !expected_names.contains(&key.as_str()) {
            return Err(refused(format!(
                "`parameters.{key}` of `{EVALUATE_DISTRIBUTION}` is not a parameter of `{dist_name}`; it takes {}",
                expected_names
                    .iter()
                    .map(|n| format!("`{n}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    }

    let mut values = Vec::with_capacity(spec.params.len());
    for param in spec.params {
        let Some(raw) = params.get(param.name) else {
            return Err(refused(format!(
                "`parameters` of `{EVALUATE_DISTRIBUTION}` for `{dist_name}` requires `{}`",
                param.name
            )));
        };
        let Some(v) = raw.as_f64() else {
            return Err(refused(format!(
                "`parameters.{}` of `{EVALUATE_DISTRIBUTION}` must be a number, not {raw}",
                param.name
            )));
        };
        match param.kind {
            ParamKind::Real => {}
            ParamKind::Positive => {
                if v <= 0.0 {
                    return Err(refused(format!(
                        "`parameters.{}` of `{EVALUATE_DISTRIBUTION}` for `{dist_name}` must be greater than 0, not {raw}",
                        param.name
                    )));
                }
            }
            ParamKind::NonNegative => {
                if v < 0.0 {
                    return Err(refused(format!(
                        "`parameters.{}` of `{EVALUATE_DISTRIBUTION}` for `{dist_name}` must be at least 0, not {raw}",
                        param.name
                    )));
                }
            }
            ParamKind::ProbClosed => {
                if !(0.0..=1.0).contains(&v) {
                    return Err(refused(format!(
                        "`parameters.{}` of `{EVALUATE_DISTRIBUTION}` for `{dist_name}` must be between 0 and 1, not {raw}",
                        param.name
                    )));
                }
            }
            ParamKind::ProbOpenZero => {
                if v <= 0.0 || v > 1.0 {
                    return Err(refused(format!(
                        "`parameters.{}` of `{EVALUATE_DISTRIBUTION}` for `{dist_name}` must be greater than 0 and at most 1, not {raw}",
                        param.name
                    )));
                }
            }
            ParamKind::PosInt => {
                if v.fract() != 0.0 || !(1.0..=MAX_WHOLE).contains(&v) {
                    return Err(refused(format!(
                        "`parameters.{}` of `{EVALUATE_DISTRIBUTION}` for `{dist_name}` must be a positive whole number, not {raw}",
                        param.name
                    )));
                }
            }
            ParamKind::NonNegInt => {
                if v.fract() != 0.0 || !(0.0..=MAX_WHOLE).contains(&v) {
                    return Err(refused(format!(
                        "`parameters.{}` of `{EVALUATE_DISTRIBUTION}` for `{dist_name}` must be a non-negative whole number, not {raw}",
                        param.name
                    )));
                }
            }
            ParamKind::WholeReal => {
                if v.fract() != 0.0 || v.abs() > MAX_WHOLE {
                    return Err(refused(format!(
                        "`parameters.{}` of `{EVALUATE_DISTRIBUTION}` for `{dist_name}` must be a whole number, not {raw}",
                        param.name
                    )));
                }
            }
        }
        values.push(v);
    }

    match spec.extra {
        ExtraCheck::None => {}
        ExtraCheck::FirstLtSecond => {
            if values[0] >= values[1] || !(values[1] - values[0]).is_finite() {
                return Err(refused(format!(
                    "`parameters` of `{EVALUATE_DISTRIBUTION}` for `{dist_name}` requires `{}` < `{}`, not {} and {}",
                    spec.params[0].name, spec.params[1].name, values[0], values[1]
                )));
            }
        }
        ExtraCheck::FirstLeSecond => {
            if values[0] > values[1] || !(values[1] - values[0]).is_finite() {
                return Err(refused(format!(
                    "`parameters` of `{EVALUATE_DISTRIBUTION}` for `{dist_name}` requires `{}` <= `{}`, not {} and {}",
                    spec.params[0].name, spec.params[1].name, values[0], values[1]
                )));
            }
        }
        ExtraCheck::Triangular => {
            let (lo, mode, hi) = (values[0], values[1], values[2]);
            if lo >= hi || !(hi - lo).is_finite() {
                return Err(refused(format!(
                    "`parameters` of `{EVALUATE_DISTRIBUTION}` for `{dist_name}` requires `lower` < `upper`, not {lo} and {hi}"
                )));
            }
            if !(lo..=hi).contains(&mode) {
                return Err(refused(format!(
                    "`parameters` of `{EVALUATE_DISTRIBUTION}` for `{dist_name}` requires `mode` between {lo} and {hi}, not {mode}"
                )));
            }
        }
        ExtraCheck::Hypergeometric => {
            let (successes, draws, population) = (values[0], values[1], values[2]);
            if population > u32::MAX as f64 {
                return Err(refused(format!(
                    "`parameters.population` of `{EVALUATE_DISTRIBUTION}` for `{dist_name}` must be at most {}, not {population}",
                    u32::MAX
                )));
            }
            if successes > population {
                return Err(refused(format!(
                    "`parameters` of `{EVALUATE_DISTRIBUTION}` for `{dist_name}` requires `successes` ({successes}) <= `population` ({population})"
                )));
            }
            if draws > population {
                return Err(refused(format!(
                    "`parameters` of `{EVALUATE_DISTRIBUTION}` for `{dist_name}` requires `draws` ({draws}) <= `population` ({population})"
                )));
            }
        }
    }

    Ok(())
}

fn evaluate_distribution_sql(recording: &Recording) -> String {
    let step = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let dist_name = recording.text("distribution");
    let spec = find_distribution(dist_name);
    let function = recording.text("function");
    let suffix = match function {
        "density" => "pdf",
        other => other,
    };
    let into = arg_str(recording.arguments, "into").unwrap_or("value");
    let params = recording.arguments["parameters"]
        .as_object()
        .expect("admitted object");

    let mut args: Vec<String> = spec
        .params
        .iter()
        .map(|param| {
            let raw = &params[param.name];
            match param.kind {
                ParamKind::PosInt | ParamKind::NonNegInt => {
                    format!("CAST({} AS BIGINT)", raw.as_f64().expect("number") as i64)
                }
                _ => format!("CAST({} AS DOUBLE)", format_sql_number(raw)),
            }
        })
        .collect();

    let value_expr = if function != "sample" {
        let col = recording.column("column");
        let discrete_arg = match spec.support {
            Support::Continuous => None,
            Support::DiscreteDouble => Some(format!("floor(CAST({col} AS DOUBLE))")),
            Support::DiscreteInt => Some(format!("CAST(floor(CAST({col} AS DOUBLE)) AS BIGINT)")),
        };
        match (discrete_arg, function) {
            (Some(floored_arg), "cdf") => {
                // Discrete CDF P(X <= x) evaluates at floor(x) so fractional inputs
                // neither round up on BIGINT cast nor interpolate between integers.
                args.push(floored_arg);
                format!("dist_{dist_name}_{suffix}({})", args.join(", "))
            }
            (Some(floored_arg), "density") => {
                // Discrete PMF is 0 at non-integer finite points, preserving NULLs.
                args.push(floored_arg);
                format!(
                    "CASE WHEN {col} IS NULL THEN NULL \
                     WHEN isfinite(CAST({col} AS DOUBLE)) AND CAST({col} AS DOUBLE) = floor(CAST({col} AS DOUBLE)) \
                     THEN dist_{dist_name}_{suffix}({}) ELSE 0.0 END",
                    args.join(", ")
                )
            }
            _ => {
                args.push(format!("CAST({col} AS DOUBLE)"));
                format!("dist_{dist_name}_{suffix}({})", args.join(", "))
            }
        }
    } else {
        format!("dist_{dist_name}_{suffix}({})", args.join(", "))
    };

    let prelude = load_extensions_sql(&["stochastic"]);
    if let Some(seed) = recording
        .arguments
        .get("seed")
        .and_then(serde_json::Value::as_f64)
    {
        // Derive a thread-independent uniform draw in (0, 1) per row from a hash of
        // the seed, the output column name (`into`) and row number, then invert with
        // `dist_<name>_quantile`, so seeded samples repeat identically across thread
        // counts and row-group boundaries while distinct `into` columns stay independent.
        let seed_lit = sql_literal(&format!("{seed:?}"));
        let into_lit = sql_literal(into);
        args.push("__arc_u".to_string());
        let q_call = format!("dist_{dist_name}_quantile({})", args.join(", "));
        let draw_expr = match dist_name {
            "bernoulli" => format!("CAST({q_call} >= 1.0 AS BOOLEAN)"),
            "geometric" | "poisson" => format!("CAST({q_call} AS BIGINT)"),
            _ => q_call,
        };
        let guard = refuse_working_columns(
            EVALUATE_DISTRIBUTION,
            &[(recording.on, &["__arc_rn", "__arc_u", "__arc_val"])],
        );
        return format!(
            "{prelude}BEGIN TRANSACTION;\n\
             {guard}CREATE OR REPLACE TABLE {step} AS\n\
             WITH __arc_t AS (\n  \
               SELECT row_number() OVER () AS __arc_rn, * FROM {from}\n\
             ),\n\
             __arc_u AS (\n  \
               SELECT *, ((md5_number_lower(concat('arc-dist:', {seed_lit}, ':', {into_lit}, ':', CAST(__arc_rn AS VARCHAR))) >> 11)::DOUBLE + 0.5) / 9007199254740992.0 AS __arc_u\n  \
               FROM __arc_t\n\
             )\n\
             SELECT * EXCLUDE (__arc_rn, __arc_u), {draw_expr} AS __arc_val\n\
             FROM __arc_u\n\
             ORDER BY __arc_rn;\n\
             ALTER TABLE {step} RENAME COLUMN __arc_val TO {};\n\
             COMMIT;\n",
            column_ident(into),
        );
    }

    let guard = refuse_working_columns(EVALUATE_DISTRIBUTION, &[(recording.on, &["__arc_val"])]);

    format!(
        "{prelude}BEGIN TRANSACTION;\n\
         {guard}CREATE OR REPLACE TABLE {step} AS\n\
         SELECT *, {value_expr} AS __arc_val\n\
         FROM {from};\n\
         ALTER TABLE {step} RENAME COLUMN __arc_val TO {};\n\
         COMMIT;\n",
        column_ident(into),
    )
}

// -------------------------------------------------------- estimate-density

fn estimate_density_parameters() -> serde_json::Value {
    closed_object(
        serde_json::json!({
            "columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "maxItems": DENSITY_MAX_COLUMNS,
                "description": "Numeric columns of `table` the density is fitted over. Rows with NULL in any of these columns are excluded from the fit.",
            },
            "query_columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["queries"] },
                "minItems": 1,
                "maxItems": DENSITY_MAX_COLUMNS,
                "description": "Numeric columns on `queries` matching `columns` in length and order. Defaults to `columns`. Allowed only when `queries` is read.",
            },
            "method": {
                "type": "string",
                "enum": DENSITY_METHODS,
                "default": DENSITY_METHODS[0],
                "description": "`gaussian_kernel` fits a Gaussian kernel density estimator; `density_tree` recursively partitions the sample bounding box to minimise integrated squared error.",
            },
            "bandwidth": {
                "type": "number",
                "exclusiveMinimum": 0,
                "description": "Positive isotropic kernel bandwidth `h` for `gaussian_kernel`. When omitted, uses `bandwidth_rule` per dimension.",
            },
            "bandwidth_rule": {
                "type": "string",
                "enum": BANDWIDTH_RULES,
                "default": BANDWIDTH_RULES[0],
                "description": "Automatic bandwidth rule for `gaussian_kernel` when `bandwidth` is omitted: `scott` ($n^{-1/(d+4)} \\hat{\\sigma}_j$) or `silverman` ($(n(d+2)/4)^{-1/(d+4)} \\hat{\\sigma}_j$).",
            },
            "max_depth": {
                "type": "integer",
                "minimum": 0,
                "maximum": 12,
                "default": 6,
                "description": "Maximum split depth for `density_tree`.",
            },
            "min_leaf_size": {
                "type": "integer",
                "minimum": 1,
                "default": 5,
                "description": "Minimum number of sample points in each leaf of `density_tree`.",
            },
            "grid_points": {
                "type": "integer",
                "minimum": 2,
                "maximum": 10000,
                "description": "When `queries` is omitted and `columns` has one column, evaluates the fitted density on this many evenly spaced points from the sample minimum to the sample maximum instead of at the rows of `table`.",
            },
            "density_column": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "default": "density",
                "description": "Name of the estimated density column written to the output table.",
            },
        }),
        &["columns"],
    )
}

fn estimate_density_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let columns = string_list(arguments, "columns");
    if columns.len() > DENSITY_MAX_COLUMNS {
        return Err(refused(format!(
            "`columns` of `{ESTIMATE_DENSITY}` takes at most {DENSITY_MAX_COLUMNS} columns, not {}",
            columns.len()
        )));
    }
    check_no_duplicate_columns(ESTIMATE_DENSITY, "columns", &columns)?;
    let method = arg_str(arguments, "method").unwrap_or(DENSITY_METHODS[0]);
    let context = format!("with `method: \"{method}\"`");
    match method {
        "gaussian_kernel" => {
            forbid_args(
                ESTIMATE_DENSITY,
                &context,
                arguments,
                &["max_depth", "min_leaf_size"],
            )?;
            if arguments.contains_key("bandwidth") && arguments.contains_key("bandwidth_rule") {
                return Err(refused(format!(
                    "`{ESTIMATE_DENSITY}` cannot set both `bandwidth` and `bandwidth_rule`"
                )));
            }
        }
        _ => {
            forbid_args(
                ESTIMATE_DENSITY,
                &context,
                arguments,
                &["bandwidth", "bandwidth_rule"],
            )?;
        }
    }
    Ok(())
}

fn estimate_density_reads_checks(
    reads: &Reads,
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let columns = string_list(arguments, "columns");
    let has_queries = reads.maybe_one("queries").is_some();
    if has_queries {
        if arguments.contains_key("grid_points") {
            return Err(refused(format!(
                "`{ESTIMATE_DENSITY}` cannot set `grid_points` when a `queries` table is read"
            )));
        }
        if arguments.contains_key("query_columns") {
            let query_cols = string_list(arguments, "query_columns");
            check_no_duplicate_columns(ESTIMATE_DENSITY, "query_columns", &query_cols)?;
            if query_cols.len() != columns.len() {
                return Err(refused(format!(
                    "`query_columns` of `{ESTIMATE_DENSITY}` must match `columns` in length ({} vs {})",
                    query_cols.len(),
                    columns.len()
                )));
            }
        }
    } else {
        if arguments.contains_key("query_columns") {
            return Err(refused(format!(
                "`query_columns` of `{ESTIMATE_DENSITY}` requires a `queries` table to be read"
            )));
        }
        if arguments.contains_key("grid_points") {
            if columns.len() != 1 {
                return Err(refused(format!(
                    "`grid_points` of `{ESTIMATE_DENSITY}` is supported only for a single column, not {}",
                    columns.len()
                )));
            }
            let density_col = arg_str(arguments, "density_column").unwrap_or("density");
            if columns[0].eq_ignore_ascii_case(density_col) {
                return Err(refused(format!(
                    "`density_column` `{density_col}` of `{ESTIMATE_DENSITY}` clashes with the grid column `{}`",
                    columns[0]
                )));
            }
        }
    }
    Ok(())
}

fn estimate_density_sql(recording: &Recording) -> String {
    let step = quote_ident(recording.name);
    let sample_from = from_ident(recording.on);
    let columns = string_list(recording.arguments, "columns");
    let d = columns.len();
    let method = arg_str(recording.arguments, "method").unwrap_or(DENSITY_METHODS[0]);
    let density_col = arg_str(recording.arguments, "density_column").unwrap_or("density");
    let queries_table = recording.reads.maybe_one("queries");
    let grid_points = recording
        .arguments
        .get("grid_points")
        .and_then(serde_json::Value::as_u64);

    let query_cols: Vec<&str> = if recording.arguments.contains_key("query_columns") {
        string_list(recording.arguments, "query_columns")
    } else {
        columns.clone()
    };

    let sample_present = all_present(columns.iter().copied());
    let sample_vec: Vec<String> = columns
        .iter()
        .map(|c| {
            let ci = column_ident(c);
            let msg = sql_literal(&format!(
                "{ESTIMATE_DENSITY}: sample column `{c}` holds a non-finite value"
            ));
            format!(
                "CASE WHEN isfinite(CAST({ci} AS DOUBLE)) THEN CAST({ci} AS DOUBLE) \
                 ELSE error({msg}) END"
            )
        })
        .collect();

    let (query_table_cte, query_points_cte, query_guard, final_select, final_rename) = if let Some(
        grid_n,
    ) =
        grid_points
    {
        let col_ident = column_ident(columns[0]);
        let last_idx = grid_n - 1;
        let grid_cte = format!(
            "__arc_grid_bounds AS MATERIALIZED (\n  \
                   SELECT CASE\n    \
                     WHEN count(*) = 0 THEN error('{ESTIMATE_DENSITY}: sample table has no complete rows')\n    \
                     WHEN max(v[1]) <= min(v[1]) THEN error('{ESTIMATE_DENSITY}: grid_points requires a sample with max > min')\n    \
                     ELSE min(v[1]) END AS lo, max(v[1]) AS hi\n  \
                   FROM __arc_sample\n\
                 ),\n\
                 __arc_q AS MATERIALIZED (\n  \
                   SELECT CAST(i + 1 AS BIGINT) AS __arc_rn,\n         \
                     [CASE WHEN i = 0 THEN lo\n              \
                           WHEN i = {last_idx} THEN hi\n              \
                           ELSE least(hi, greatest(lo, lo + (hi - lo) * CAST(i AS DOUBLE) / CAST({last_idx} AS DOUBLE)))\n                      \
                      END] AS qv,\n         \
                     true AS __arc_valid\n  \
                   FROM __arc_grid_bounds, range(0, {grid_n}) AS _(i)\n\
                 )"
        );
        (
            String::new(),
            grid_cte,
            String::new(),
            format!(
                "SELECT __arc_q.qv[1] AS {col_ident}, __arc_out.__arc_density AS {}\n\
                     FROM __arc_q LEFT JOIN __arc_out USING (__arc_rn)\n\
                     ORDER BY __arc_q.__arc_rn;\n",
                column_ident(density_col),
            ),
            String::new(),
        )
    } else {
        let target_raw = queries_table.unwrap_or(recording.on);
        let target_from = from_ident(target_raw);
        let q_present = all_present(query_cols.iter().copied());
        let q_finite = query_cols
            .iter()
            .map(|c| format!("isfinite(CAST({} AS DOUBLE))", column_ident(c)))
            .collect::<Vec<_>>()
            .join(" AND ");
        let q_vec = query_cols
            .iter()
            .map(|c| format!("CAST({} AS DOUBLE)", column_ident(c)))
            .collect::<Vec<_>>()
            .join(", ");
        let guard = refuse_working_columns(
            ESTIMATE_DENSITY,
            &[(target_raw, &["__arc_rn", "__arc_density"])],
        );
        (
            format!(
                "__arc_qt AS MATERIALIZED (SELECT row_number() OVER () AS __arc_rn, * FROM {target_from}),\n"
            ),
            format!(
                "__arc_q AS MATERIALIZED (\n  \
                       SELECT __arc_rn,\n         \
                         CASE WHEN {q_present} AND {q_finite} THEN [{q_vec}] ELSE NULL END AS qv,\n         \
                         ({q_present} AND {q_finite}) AS __arc_valid\n  \
                       FROM __arc_qt\n\
                     )"
            ),
            guard,
            "SELECT __arc_qt.* EXCLUDE (__arc_rn), __arc_out.__arc_density\n\
                 FROM __arc_qt LEFT JOIN __arc_out USING (__arc_rn)\n\
                 ORDER BY __arc_qt.__arc_rn;\n"
                .to_string(),
            format!(
                "ALTER TABLE {step} RENAME COLUMN __arc_density TO {};\n",
                column_ident(density_col)
            ),
        )
    };

    let body_ctes = match method {
        "gaussian_kernel" => gaussian_kernel_ctes(recording, d),
        _ => density_tree_ctes(recording, d),
    };

    let needs_txn = !final_rename.is_empty();
    let (txn_begin, txn_end) = if needs_txn {
        ("BEGIN TRANSACTION;\n", "COMMIT;\n")
    } else {
        ("", "")
    };

    format!(
        "{txn_begin}{query_guard}CREATE OR REPLACE TABLE {step} AS\n\
         WITH RECURSIVE\n\
         __arc_sample AS MATERIALIZED (\n  \
           SELECT [{}] AS v\n  \
           FROM {sample_from}\n  \
           WHERE {sample_present}\n\
         ),\n\
         {query_table_cte}{query_points_cte},\n\
         {body_ctes}\n\
         {final_select}{final_rename}{txn_end}",
        sample_vec.join(", "),
    )
}

fn gaussian_kernel_ctes(recording: &Recording, d: usize) -> String {
    let explicit_bw = recording.arguments.get("bandwidth").map(format_sql_number);
    let rule = arg_str(recording.arguments, "bandwidth_rule").unwrap_or(BANDWIDTH_RULES[0]);
    let exp_pow = -1.0 / ((d + 4) as f64);

    let bw_cte = if let Some(h) = explicit_bw {
        let hs = vec![format!("CAST({h} AS DOUBLE)"); d].join(", ");
        format!(
            "__arc_bw AS MATERIALIZED (\n  \
               SELECT CASE WHEN count(*) = 0\n              \
                 THEN error('{ESTIMATE_DENSITY}: sample table has no complete rows')\n              \
                 ELSE count(*) END AS n,\n         \
                 [{hs}] AS h\n  \
               FROM __arc_sample\n\
             )"
        )
    } else {
        let factor = if rule == "silverman" {
            format!(
                "pow(CAST(count(*) AS DOUBLE) * CAST({} AS DOUBLE) / 4.0, {exp_pow:.17}::DOUBLE)",
                d + 2
            )
        } else {
            format!("pow(CAST(count(*) AS DOUBLE), {exp_pow:.17}::DOUBLE)")
        };
        let hs: Vec<String> = (1..=d)
            .map(|j| {
                format!(
                    "CASE WHEN stddev_samp(v[{j}]) IS NULL OR stddev_samp(v[{j}]) <= 0.0 OR NOT isfinite(stddev_samp(v[{j}])) \
                     THEN error('{ESTIMATE_DENSITY}: automatic bandwidth requires at least 2 sample rows with positive variance in every column; pass an explicit `bandwidth` instead') \
                     ELSE stddev_samp(v[{j}]) * ({factor}) END"
                )
            })
            .collect();
        format!(
            "__arc_bw AS MATERIALIZED (\n  \
               SELECT CASE WHEN count(*) < 2\n              \
                 THEN error('{ESTIMATE_DENSITY}: automatic bandwidth requires at least 2 complete sample rows')\n              \
                 ELSE count(*) END AS n,\n         \
                 [{}] AS h\n  \
               FROM __arc_sample\n\
             )",
            hs.join(", ")
        )
    };

    let norm_prod = (1..=d)
        .map(|j| format!("(sqrt(2.0 * pi()) * bw.h[{j}])"))
        .collect::<Vec<_>>()
        .join(" * ");
    let sq_dist = (1..=d)
        .map(|j| format!("pow((q.qv[{j}] - s.v[{j}]) / bw.h[{j}], 2)"))
        .collect::<Vec<_>>()
        .join(" + ");

    format!(
        "{bw_cte},\n\
         __arc_out AS (\n  \
           SELECT q.__arc_rn,\n         \
             CASE WHEN any_value(q.__arc_valid)\n              \
               THEN sum(exp(-0.5 * ({sq_dist}))) / (CAST(any_value(bw.n) AS DOUBLE) * any_value({norm_prod}))\n              \
               ELSE NULL END AS __arc_density\n  \
           FROM __arc_q q\n  \
           CROSS JOIN __arc_sample s\n  \
           CROSS JOIN __arc_bw bw\n  \
           GROUP BY q.__arc_rn\n\
         )"
    )
}

fn density_tree_ctes(recording: &Recording, d: usize) -> String {
    let max_depth = arg_u64(recording.arguments, "max_depth", 6);
    let min_leaf = arg_u64(recording.arguments, "min_leaf_size", 5);

    let lo_exprs = (1..=d)
        .map(|j| format!("min(v[{j}])"))
        .collect::<Vec<_>>()
        .join(", ");
    let hi_exprs = (1..=d)
        .map(|j| {
            format!(
                "CASE WHEN max(v[{j}]) <= min(v[{j}]) \
                 THEN error('{ESTIMATE_DENSITY}: density_tree requires every column to have positive range (max > min)') \
                 ELSE max(v[{j}]) END"
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let lo_closed_init = vec!["true"; d].join(", ");

    let inside_sample = (1..=d)
        .map(|j| {
            format!(
                "(CASE WHEN c.lo_closed[{j}] THEN s.v[{j}] >= c.lo[{j}] ELSE s.v[{j}] > c.lo[{j}] END AND s.v[{j}] <= c.hi[{j}])"
            )
        })
        .collect::<Vec<_>>()
        .join("\n       AND ");
    let unpivot_dims = (1..=d)
        .map(|j| format!("SELECT node_id, {j} AS dim, v[{j}] AS val, lo, hi, cnt FROM pts"))
        .collect::<Vec<_>>()
        .join("\n        UNION ALL\n        ");
    let left_hi = (1..=d)
        .map(|j| format!("CASE WHEN b.split_dim = {j} THEN b.split_val ELSE c.hi[{j}] END"))
        .collect::<Vec<_>>()
        .join(", ");
    let right_lo = (1..=d)
        .map(|j| format!("CASE WHEN b.split_dim = {j} THEN b.split_val ELSE c.lo[{j}] END"))
        .collect::<Vec<_>>()
        .join(", ");
    let right_closed = (1..=d)
        .map(|j| format!("CASE WHEN b.split_dim = {j} THEN false ELSE c.lo_closed[{j}] END"))
        .collect::<Vec<_>>()
        .join(", ");
    let leaf_vol = (1..=d)
        .map(|j| format!("(nd.hi[{j}] - nd.lo[{j}])"))
        .collect::<Vec<_>>()
        .join(" * ");
    let inside_query = (1..=d)
        .map(|j| {
            format!(
                "(CASE WHEN l.lo_closed[{j}] THEN q.qv[{j}] >= l.lo[{j}] ELSE q.qv[{j}] > l.lo[{j}] END AND q.qv[{j}] <= l.hi[{j}])"
            )
        })
        .collect::<Vec<_>>()
        .join("\n   AND ");

    format!(
        "__arc_bounds AS MATERIALIZED (\n  \
           SELECT CASE WHEN count(*) = 0\n              \
             THEN error('{ESTIMATE_DENSITY}: sample table has no complete rows')\n              \
             ELSE CAST(count(*) AS BIGINT) END AS n,\n         \
             [{lo_exprs}] AS lo,\n         \
             [{hi_exprs}] AS hi\n  \
           FROM __arc_sample\n\
         ),\n\
         __arc_nodes(node_id, depth, lo, hi, lo_closed, is_leaf, cnt) AS (\n  \
           SELECT 1::BIGINT, 0, lo, hi, [{lo_closed_init}], false, n\n  \
           FROM __arc_bounds\n  \
           UNION ALL\n  \
           (\n    \
             WITH cur AS MATERIALIZED (SELECT * FROM __arc_nodes WHERE NOT is_leaf),\n    \
             pts AS MATERIALIZED (\n      \
               SELECT c.node_id, c.depth, c.lo, c.hi, c.lo_closed, c.cnt, s.v\n      \
               FROM cur c\n      \
               JOIN __arc_sample s\n        \
                 ON {inside_sample}\n      \
               WHERE c.depth < {max_depth} AND c.cnt >= {}\n    \
             ),\n    \
             val_counts AS (\n      \
               SELECT node_id, dim, val, count(*) AS c_val,\n             \
                 any_value(lo) AS lo, any_value(hi) AS hi, any_value(cnt) AS cnt\n      \
               FROM (\n        \
                 {unpivot_dims}\n      \
               )\n      \
               GROUP BY node_id, dim, val\n    \
             ),\n    \
             candidates AS (\n      \
               SELECT node_id, dim,\n             \
                 0.5 * (val + next_val) AS split_val,\n             \
                 nl, cnt - nl AS nr,\n             \
                 (hi[dim] - lo[dim]) * (\n               \
                   (CAST(nl AS DOUBLE) * CAST(nl AS DOUBLE)) / (0.5 * (val + next_val) - lo[dim])\n               \
                   + (CAST(cnt - nl AS DOUBLE) * CAST(cnt - nl AS DOUBLE)) / (hi[dim] - 0.5 * (val + next_val))\n             \
                 ) - (CAST(cnt AS DOUBLE) * CAST(cnt AS DOUBLE)) AS gain\n      \
               FROM (\n        \
                 SELECT node_id, dim, val, lo, hi, cnt,\n               \
                   lead(val) OVER (PARTITION BY node_id, dim ORDER BY val) AS next_val,\n               \
                   sum(c_val) OVER (PARTITION BY node_id, dim ORDER BY val ROWS UNBOUNDED PRECEDING) AS nl\n        \
                 FROM val_counts\n      \
               )\n      \
               WHERE next_val IS NOT NULL\n        \
                 AND hi[dim] > lo[dim]\n        \
                 AND 0.5 * (val + next_val) > lo[dim]\n        \
                 AND 0.5 * (val + next_val) < hi[dim]\n        \
                 AND nl >= {min_leaf}\n        \
                 AND cnt - nl >= {min_leaf}\n    \
             ),\n    \
             best_split AS MATERIALIZED (\n      \
               SELECT node_id,\n             \
                 arg_max(dim, (gain, -dim, -split_val)) AS split_dim,\n             \
                 arg_max(split_val, (gain, -dim, -split_val)) AS split_val,\n             \
                 arg_max(nl, (gain, -dim, -split_val)) AS nl,\n             \
                 arg_max(nr, (gain, -dim, -split_val)) AS nr\n      \
               FROM candidates\n      \
               WHERE gain > 1e-12\n      \
               GROUP BY node_id\n    \
             )\n    \
             SELECT c.node_id, c.depth, c.lo, c.hi, c.lo_closed, true, c.cnt\n    \
             FROM cur c LEFT JOIN best_split b USING (node_id)\n    \
             WHERE b.node_id IS NULL\n    \
             UNION ALL\n    \
             SELECT c.node_id * 2, c.depth + 1, c.lo, [{left_hi}], c.lo_closed, false, b.nl\n    \
             FROM cur c JOIN best_split b USING (node_id)\n    \
             UNION ALL\n    \
             SELECT c.node_id * 2 + 1, c.depth + 1, [{right_lo}], c.hi, [{right_closed}], false, b.nr\n    \
             FROM cur c JOIN best_split b USING (node_id)\n  \
           )\n\
         ),\n\
         __arc_leaves AS MATERIALIZED (\n  \
           SELECT nd.node_id, nd.lo, nd.hi, nd.lo_closed,\n         \
             CAST(nd.cnt AS DOUBLE) / (CAST(b.n AS DOUBLE) * ({leaf_vol})) AS density\n  \
           FROM __arc_nodes nd, __arc_bounds b\n  \
           WHERE nd.is_leaf\n\
         ),\n\
         __arc_out AS (\n  \
           SELECT q.__arc_rn,\n         \
             CASE WHEN q.__arc_valid THEN coalesce(l.density, 0.0) ELSE NULL END AS __arc_density\n  \
           FROM __arc_q q\n  \
           LEFT JOIN __arc_leaves l\n    \
             ON q.__arc_valid\n   \
            AND {inside_query}\n\
         )",
        2 * min_leaf,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        v.as_object().expect("json object").clone()
    }

    fn reads_map(pairs: &[(&'static str, &str)]) -> Reads {
        Reads(
            pairs
                .iter()
                .map(|&(role, table)| (role, vec![table.to_string()]))
                .collect(),
        )
    }

    fn rec<'a>(
        name: &'a str,
        on: &'a str,
        reads: &'a Reads,
        arguments: &'a serde_json::Map<String, serde_json::Value>,
    ) -> Recording<'a> {
        Recording {
            name,
            on,
            reads,
            arguments,
        }
    }

    fn sample_params_for(spec: &DistSpec) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        match spec.extra {
            ExtraCheck::FirstLtSecond => {
                map.insert(spec.params[0].name.to_string(), serde_json::json!(1.0));
                map.insert(spec.params[1].name.to_string(), serde_json::json!(5.0));
            }
            ExtraCheck::FirstLeSecond => {
                map.insert(spec.params[0].name.to_string(), serde_json::json!(1));
                map.insert(spec.params[1].name.to_string(), serde_json::json!(6));
            }
            ExtraCheck::Triangular => {
                map.insert("lower".to_string(), serde_json::json!(0.0));
                map.insert("mode".to_string(), serde_json::json!(0.5));
                map.insert("upper".to_string(), serde_json::json!(2.0));
            }
            ExtraCheck::Hypergeometric => {
                map.insert("successes".to_string(), serde_json::json!(4));
                map.insert("draws".to_string(), serde_json::json!(3));
                map.insert("population".to_string(), serde_json::json!(10));
            }
            ExtraCheck::None => {
                for param in spec.params {
                    let v = match param.kind {
                        ParamKind::Real => serde_json::json!(0.0),
                        ParamKind::Positive => serde_json::json!(2.0),
                        ParamKind::NonNegative => serde_json::json!(1.0),
                        ParamKind::ProbClosed | ParamKind::ProbOpenZero => serde_json::json!(0.5),
                        ParamKind::PosInt | ParamKind::NonNegInt | ParamKind::WholeReal => {
                            serde_json::json!(5)
                        }
                    };
                    map.insert(param.name.to_string(), v);
                }
            }
        }
        serde_json::Value::Object(map)
    }

    #[test]
    fn operations_metadata_and_schemas_are_complete() {
        let fs = &FIT_SURVIVAL_OP;
        assert_eq!(fs.long_name, FIT_SURVIVAL);
        assert_eq!(fs.stage, Stage::Model);
        assert!(!fs.summary.is_empty());
        assert_eq!(fs.reads.len(), 2);
        assert_eq!(fs.reads[0].name, "table");
        assert_eq!(fs.reads[0].kind, "table");
        assert!(!fs.reads[0].list);
        assert!(fs.reads[0].required);
        assert_eq!(fs.reads[1].name, "column");
        assert_eq!(fs.reads[1].kind, "column");
        assert!(!fs.reads[1].list);
        assert!(!fs.reads[1].required);
        assert_eq!(fs.reads[1].of, Some("table"));
        assert_eq!(fs.writes.len(), 1);
        assert!(fs.checks.is_some());
        let fs_schema = (fs.parameters)();
        assert_eq!(fs_schema["additionalProperties"], false);
        assert_eq!(fs_schema["properties"]["time_column"]["x-kind"], "column");

        let ed = &EVALUATE_DISTRIBUTION_OP;
        assert_eq!(ed.long_name, EVALUATE_DISTRIBUTION);
        assert_eq!(ed.stage, Stage::Model);
        assert!(!ed.summary.is_empty());
        assert_eq!(ed.reads.len(), 2);
        assert_eq!(ed.reads[1].name, "column");
        assert_eq!(ed.reads[1].kind, "column");
        assert!(!ed.reads[1].list);
        assert!(!ed.reads[1].required);
        assert_eq!(ed.reads[1].of, Some("table"));
        assert!(ed.checks.is_some());
        assert!(ed.extensions.is_some());
        assert_eq!(
            ed.extension_hint,
            Some(ExtensionHint::Fixed(&["stochastic"]))
        );
        let empty_reads = reads_map(&[]);
        let dummy_args = args(serde_json::json!({}));
        assert_eq!(
            (ed.extensions.unwrap())(&rec("s", "t", &empty_reads, &dummy_args)),
            vec!["stochastic"]
        );
        let ed_schema = (ed.parameters)();
        assert_eq!(ed_schema["additionalProperties"], false);
        assert_eq!(ed_schema["properties"]["into"]["x-new"], true);

        let dens = &ESTIMATE_DENSITY_OP;
        assert_eq!(dens.long_name, ESTIMATE_DENSITY);
        assert_eq!(dens.stage, Stage::Model);
        assert!(!dens.summary.is_empty());
        assert_eq!(dens.reads.len(), 3);
        assert_eq!(dens.reads[1].name, "column");
        assert_eq!(dens.reads[2].name, "queries");
        assert_eq!(dens.reads[2].kind, "table");
        assert!(!dens.reads[2].description.is_empty());
        assert!(dens.checks.is_some());
        assert!(dens.reads_checks.is_some());
        let dens_schema = (dens.parameters)();
        assert_eq!(dens_schema["additionalProperties"], false);
        assert_eq!(dens_schema["properties"]["density_column"]["x-new"], true);
    }

    #[test]
    fn normal_quantile_matches_standard_critical_values() {
        let cases = [
            (0.005, -2.575_829_303_548_900_4),
            (0.025, -1.959_963_984_540_054),
            (0.05, -1.644_853_626_951_472_2),
            (0.5, 0.0),
            (0.95, 1.644_853_626_951_472_2),
            (0.975, 1.959_963_984_540_054),
            (0.995, 2.575_829_303_548_900_4),
        ];
        for (p, expected) in cases {
            let got = normal_quantile(p);
            assert!(
                (got - expected).abs() < 1e-8,
                "normal_quantile({p}) = {got}, expected {expected}"
            );
        }
        // Exact spline knots (P_LOW = 0.02425, P_HIGH = 1 - P_LOW) use the central
        // rational approximation, which differs from the tail branches by ~4.4e-9.
        let at_low = normal_quantile(0.02425);
        let at_high = normal_quantile(1.0 - 0.02425);
        assert!((at_low + 1.972_961_049_084_871_2).abs() < 1e-12);
        assert!((at_high - 1.972_961_049_084_871_2).abs() < 1e-12);
    }

    #[test]
    #[should_panic]
    fn normal_quantile_rejects_zero() {
        let _ = normal_quantile(0.0);
    }

    #[test]
    #[should_panic]
    fn normal_quantile_rejects_one() {
        let _ = normal_quantile(1.0);
    }

    #[test]
    fn fit_survival_checks_and_sql_cover_all_branches() {
        // Valid KM ungrouped and grouped
        assert!(
            fit_survival_checks(&args(serde_json::json!({
                "time_column": "t",
                "event_column": "ev",
            })))
            .is_ok()
        );
        assert!(
            fit_survival_checks(&args(serde_json::json!({
                "time_column": "t",
                "event_column": "ev",
                "group_column": "arm",
            })))
            .is_ok()
        );
        // KM refusals
        for bad in [
            serde_json::json!({"time_column": "t", "event_column": "t"}),
            serde_json::json!({"time_column": "t", "event_column": "ev", "features": ["x"]}),
            serde_json::json!({"time_column": "t", "event_column": "ev", "ties": "breslow"}),
            serde_json::json!({"time_column": "t", "event_column": "ev", "group_column": "t"}),
            serde_json::json!({"time_column": "t", "event_column": "ev", "group_column": "ev"}),
            serde_json::json!({"time_column": "t", "event_column": "ev", "group_column": "SURVIVAL"}),
        ] {
            assert!(fit_survival_checks(&args(bad)).is_err());
        }

        // Cox boundary: exact COX_MAX_FEATURES succeeds, +1 fails
        let exact_max: Vec<String> = (1..=COX_MAX_FEATURES).map(|i| format!("x{i}")).collect();
        assert!(
            fit_survival_checks(&args(serde_json::json!({
                "time_column": "t",
                "event_column": "ev",
                "method": "cox",
                "features": exact_max,
            })))
            .is_ok()
        );
        let too_many: Vec<String> = (1..=COX_MAX_FEATURES + 1)
            .map(|i| format!("x{i}"))
            .collect();
        for bad in [
            serde_json::json!({"time_column": "t", "event_column": "ev", "method": "cox"}),
            serde_json::json!({"time_column": "t", "event_column": "ev", "method": "cox", "features": ["x1"], "group_column": "g"}),
            serde_json::json!({"time_column": "t", "event_column": "ev", "method": "cox", "features": too_many}),
            serde_json::json!({"time_column": "t", "event_column": "ev", "method": "cox", "features": ["x1", "x1"]}),
            serde_json::json!({"time_column": "t", "event_column": "ev", "method": "cox", "features": ["t"]}),
            serde_json::json!({"time_column": "t", "event_column": "ev", "method": "cox", "features": ["ev"]}),
        ] {
            assert!(fit_survival_checks(&args(bad)).is_err());
        }

        // SQL generation branches
        let r = reads_map(&[("table", "src")]);
        let km_a = args(serde_json::json!({"time_column": "t", "event_column": "ev"}));
        let km_sql = fit_survival_sql(&rec("km", "src", &r, &km_a));
        assert!(km_sql.contains("t IS NOT NULL AND ev IS NOT NULL"));
        assert!(!km_sql.contains("PARTITION BY __arc_g"));

        let km_ga = args(serde_json::json!({
            "time_column": "t",
            "event_column": "ev",
            "group_column": "arm",
        }));
        let km_g_sql = fit_survival_sql(&rec("km_g", "src", &r, &km_ga));
        assert!(km_g_sql.contains("arm IS NOT NULL"));
        assert!(km_g_sql.contains("PARTITION BY __arc_g"));
        assert!(km_g_sql.contains("has no events"));

        let cox1_a = args(serde_json::json!({
            "time_column": "t",
            "event_column": "ev",
            "method": "cox",
            "features": ["x1"],
            "ties": "efron",
        }));
        let cox1_sql = fit_survival_sql(&rec("c1", "src", &r, &cox1_a));
        assert!(cox1_sql.contains("abs(m[3])"));
        assert!(cox1_sql.contains("abs(step * delta[1])"));
        assert!(cox1_sql.contains("unnest(range(0, d))"));
        assert!(cox1_sql.contains("1.26551223"));

        let cox2_a = args(serde_json::json!({
            "time_column": "t",
            "event_column": "ev",
            "method": "cox",
            "features": ["x1", "x2"],
            "ties": "breslow",
        }));
        let cox2_sql = fit_survival_sql(&rec("c2", "src", &r, &cox2_a));
        assert!(cox2_sql.contains("greatest(abs(m[5]), abs(m[10]))"));
        assert!(cox2_sql.contains("greatest(abs(step * delta[1]), abs(step * delta[2]))"));
        assert!(!cox2_sql.contains("unnest(range(0, d))"));
        assert!(cox2_sql.contains("0.0::DOUBLE AS a, CAST(d AS DOUBLE) AS mult"));
    }

    #[test]
    fn evaluate_distribution_checks_cover_every_domain_and_extra_check() {
        // Every distribution passes with valid parameters.
        for spec in DISTRIBUTIONS {
            let a = args(serde_json::json!({
                "distribution": spec.name,
                "function": "density",
                "column": "x",
                "parameters": sample_params_for(spec),
            }));
            assert!(
                evaluate_distribution_checks(&a).is_ok(),
                "valid params refused for {}",
                spec.name
            );
        }

        // Sample mode vs non-sample mode column/seed rules
        assert!(
            evaluate_distribution_checks(&args(serde_json::json!({
                "distribution": "normal",
                "function": "sample",
                "seed": 42,
                "parameters": {"mean": 0, "stddev": 1},
            })))
            .is_ok()
        );
        for bad in [
            // sample forbids column
            serde_json::json!({"distribution": "normal", "function": "sample", "column": "x", "parameters": {"mean": 0, "stddev": 1}}),
            // non-sample requires column and forbids seed
            serde_json::json!({"distribution": "normal", "function": "density", "parameters": {"mean": 0, "stddev": 1}}),
            serde_json::json!({"distribution": "normal", "function": "density", "column": "x", "seed": 1, "parameters": {"mean": 0, "stddev": 1}}),
            // unknown, missing, non-number parameters
            serde_json::json!({"distribution": "normal", "function": "density", "column": "x", "parameters": {"mean": 0, "stddev": 1, "extra": 2}}),
            serde_json::json!({"distribution": "normal", "function": "density", "column": "x", "parameters": {"mean": 0}}),
            serde_json::json!({"distribution": "normal", "function": "density", "column": "x", "parameters": {"mean": "zero", "stddev": 1}}),
            // Positive: 0 and negative refused
            serde_json::json!({"distribution": "normal", "function": "density", "column": "x", "parameters": {"mean": 0, "stddev": 0}}),
            serde_json::json!({"distribution": "normal", "function": "density", "column": "x", "parameters": {"mean": 0, "stddev": -1}}),
            // NonNegative: negative refused (0 tested ok below)
            serde_json::json!({"distribution": "non_central_chi_squared", "function": "density", "column": "x", "parameters": {"degrees_of_freedom": 2, "noncentrality": -0.1}}),
            // ProbClosed: <0 and >1 refused (0 and 1 tested ok below)
            serde_json::json!({"distribution": "bernoulli", "function": "density", "column": "x", "parameters": {"prob": -0.1}}),
            serde_json::json!({"distribution": "bernoulli", "function": "density", "column": "x", "parameters": {"prob": 1.1}}),
            // ProbOpenZero: 0 and >1 refused (1 tested ok below)
            serde_json::json!({"distribution": "geometric", "function": "density", "column": "x", "parameters": {"prob": 0.0}}),
            serde_json::json!({"distribution": "geometric", "function": "density", "column": "x", "parameters": {"prob": 1.1}}),
            // PosInt: 0, fractional, huge refused
            serde_json::json!({"distribution": "binomial", "function": "density", "column": "x", "parameters": {"trials": 0, "prob": 0.5}}),
            serde_json::json!({"distribution": "binomial", "function": "density", "column": "x", "parameters": {"trials": 2.5, "prob": 0.5}}),
            serde_json::json!({"distribution": "binomial", "function": "density", "column": "x", "parameters": {"trials": 1e20, "prob": 0.5}}),
            // NonNegInt: negative, fractional, huge refused (0 tested ok below)
            serde_json::json!({"distribution": "hypergeometric", "function": "density", "column": "x", "parameters": {"successes": -1, "draws": 1, "population": 5}}),
            serde_json::json!({"distribution": "hypergeometric", "function": "density", "column": "x", "parameters": {"successes": 1.5, "draws": 1, "population": 5}}),
            serde_json::json!({"distribution": "hypergeometric", "function": "density", "column": "x", "parameters": {"successes": 1e20, "draws": 1, "population": 5}}),
            // WholeReal: fractional, huge refused
            serde_json::json!({"distribution": "uniform_int", "function": "density", "column": "x", "parameters": {"min": 1.5, "max": 5}}),
            serde_json::json!({"distribution": "uniform_int", "function": "density", "column": "x", "parameters": {"min": -1e20, "max": 5}}),
            // ExtraCheck::FirstLtSecond: equal, reversed, overflow span
            serde_json::json!({"distribution": "uniform_real", "function": "density", "column": "x", "parameters": {"min": 2, "max": 2}}),
            serde_json::json!({"distribution": "uniform_real", "function": "density", "column": "x", "parameters": {"min": 3, "max": 2}}),
            serde_json::json!({"distribution": "uniform_real", "function": "density", "column": "x", "parameters": {"min": -1e308, "max": 1e308}}),
            // ExtraCheck::FirstLeSecond: reversed (equal tested ok below)
            serde_json::json!({"distribution": "uniform_int", "function": "density", "column": "x", "parameters": {"min": 5, "max": 4}}),
            // ExtraCheck::Triangular: lo == hi, lo > hi, mode out of [lo, hi]
            serde_json::json!({"distribution": "triangular", "function": "density", "column": "x", "parameters": {"lower": 1, "mode": 1, "upper": 1}}),
            serde_json::json!({"distribution": "triangular", "function": "density", "column": "x", "parameters": {"lower": 2, "mode": 1.5, "upper": 1}}),
            serde_json::json!({"distribution": "triangular", "function": "density", "column": "x", "parameters": {"lower": 0, "mode": -0.1, "upper": 1}}),
            serde_json::json!({"distribution": "triangular", "function": "density", "column": "x", "parameters": {"lower": 0, "mode": 1.1, "upper": 1}}),
            // ExtraCheck::Hypergeometric: population > u32::MAX, successes > pop, draws > pop
            serde_json::json!({"distribution": "hypergeometric", "function": "density", "column": "x", "parameters": {"successes": 10, "draws": 5, "population": 4_294_967_296_u64}}),
            serde_json::json!({"distribution": "hypergeometric", "function": "density", "column": "x", "parameters": {"successes": 6, "draws": 3, "population": 5}}),
            serde_json::json!({"distribution": "hypergeometric", "function": "density", "column": "x", "parameters": {"successes": 3, "draws": 6, "population": 5}}),
        ] {
            assert!(
                evaluate_distribution_checks(&args(bad.clone())).is_err(),
                "expected refusal for {bad}"
            );
        }

        // Exact inclusive boundary acceptances (pins <= vs < and >= vs >)
        for ok in [
            serde_json::json!({"distribution": "non_central_chi_squared", "function": "density", "column": "x", "parameters": {"degrees_of_freedom": 2, "noncentrality": 0.0}}),
            serde_json::json!({"distribution": "bernoulli", "function": "density", "column": "x", "parameters": {"prob": 0.0}}),
            serde_json::json!({"distribution": "bernoulli", "function": "density", "column": "x", "parameters": {"prob": 1.0}}),
            serde_json::json!({"distribution": "geometric", "function": "density", "column": "x", "parameters": {"prob": 1.0}}),
            serde_json::json!({"distribution": "binomial", "function": "density", "column": "x", "parameters": {"trials": 1, "prob": 0.5}}),
            serde_json::json!({"distribution": "hypergeometric", "function": "density", "column": "x", "parameters": {"successes": 0, "draws": 5, "population": 5}}),
            serde_json::json!({"distribution": "hypergeometric", "function": "density", "column": "x", "parameters": {"successes": 5, "draws": 5, "population": 5}}),
            serde_json::json!({"distribution": "hypergeometric", "function": "density", "column": "x", "parameters": {"successes": 10, "draws": 5, "population": 4_294_967_295_u64}}),
            serde_json::json!({"distribution": "uniform_int", "function": "density", "column": "x", "parameters": {"min": 3, "max": 3}}),
            serde_json::json!({"distribution": "triangular", "function": "density", "column": "x", "parameters": {"lower": 0, "mode": 0, "upper": 1}}),
            serde_json::json!({"distribution": "triangular", "function": "density", "column": "x", "parameters": {"lower": 0, "mode": 1, "upper": 1}}),
        ] {
            assert!(
                evaluate_distribution_checks(&args(ok.clone())).is_ok(),
                "expected ok for {ok}"
            );
        }
    }

    #[test]
    fn evaluate_distribution_sql_covers_continuous_discrete_and_sampling() {
        const EXPECTED_DISCRETE: &[&str] = &[
            "bernoulli",
            "binomial",
            "geometric",
            "hypergeometric",
            "negative_binomial",
            "poisson",
            "uniform_int",
        ];
        const EXPECTED_INT_INPUT: &[&str] = &["uniform_int"];
        assert_eq!(DISTRIBUTIONS.len(), 34);

        let r = reads_map(&[("table", "src")]);

        // Check every distribution's continuous vs discrete SQL shape against the
        // independent expected sets above (not against `spec.support`).
        for spec in DISTRIBUTIONS {
            assert_eq!(find_distribution(spec.name).name, spec.name);
            let params = sample_params_for(spec);

            let pdf_a = args(serde_json::json!({
                "distribution": spec.name,
                "function": "density",
                "column": "x",
                "parameters": params.clone(),
            }));
            let pdf_sql = evaluate_distribution_sql(&rec("s", "src", &r, &pdf_a));
            assert!(pdf_sql.contains(&format!("dist_{}_pdf(", spec.name)));

            let cdf_a = args(serde_json::json!({
                "distribution": spec.name,
                "function": "cdf",
                "column": "x",
                "parameters": params.clone(),
            }));
            let cdf_sql = evaluate_distribution_sql(&rec("s", "src", &r, &cdf_a));
            assert!(cdf_sql.contains(&format!("dist_{}_cdf(", spec.name)));

            let q_a = args(serde_json::json!({
                "distribution": spec.name,
                "function": "quantile",
                "column": "p",
                "parameters": params,
            }));
            let q_sql = evaluate_distribution_sql(&rec("s", "src", &r, &q_a));
            assert!(q_sql.contains(&format!("dist_{}_quantile(", spec.name)));
            assert!(
                !q_sql.contains("floor("),
                "quantile must not floor p for {}",
                spec.name
            );

            if EXPECTED_DISCRETE.contains(&spec.name) {
                assert!(
                    pdf_sql.contains("CASE WHEN x IS NULL THEN NULL"),
                    "discrete pdf must guard fractional inputs for {}",
                    spec.name
                );
                assert!(
                    cdf_sql.contains("floor(CAST(x AS DOUBLE))"),
                    "discrete cdf must floor x for {}",
                    spec.name
                );
                if EXPECTED_INT_INPUT.contains(&spec.name) {
                    assert!(
                        cdf_sql.contains("CAST(floor(CAST(x AS DOUBLE)) AS BIGINT)"),
                        "int_input discrete cdf must cast floored x to BIGINT for {}",
                        spec.name
                    );
                } else {
                    assert!(
                        !cdf_sql.contains("CAST(floor(CAST(x AS DOUBLE)) AS BIGINT)"),
                        "double-input discrete cdf must not cast x to BIGINT for {}",
                        spec.name
                    );
                }
            } else {
                assert!(
                    pdf_sql.contains(", CAST(x AS DOUBLE)) AS __arc_val")
                        && !pdf_sql.contains("floor(")
                        && !pdf_sql.contains("CASE WHEN x IS NULL"),
                    "continuous pdf must not floor x for {}",
                    spec.name
                );
                assert!(
                    cdf_sql.contains(", CAST(x AS DOUBLE)) AS __arc_val")
                        && !cdf_sql.contains("floor("),
                    "continuous cdf must not floor x for {}",
                    spec.name
                );
            }
        }

        // PosInt / NonNegInt parameters cast to BIGINT; real parameters cast to DOUBLE.
        let binom_a = args(serde_json::json!({
            "distribution": "binomial",
            "function": "density",
            "column": "x",
            "parameters": {"trials": 10, "prob": 0.5},
        }));
        let binom_sql = evaluate_distribution_sql(&rec("s", "src", &r, &binom_a));
        assert!(binom_sql.contains("CAST(10 AS BIGINT), CAST(0.5 AS DOUBLE)"));

        // Unseeded sample vs seeded sample type-parity casts
        let unseeded_a = args(serde_json::json!({
            "distribution": "normal",
            "function": "sample",
            "parameters": {"mean": 0, "stddev": 1},
        }));
        let unseeded_sql = evaluate_distribution_sql(&rec("s", "src", &r, &unseeded_a));
        assert!(unseeded_sql.contains("dist_normal_sample(CAST(0 AS DOUBLE), CAST(1 AS DOUBLE))"));

        let seeded_norm = evaluate_distribution_sql(&rec(
            "s",
            "src",
            &r,
            &args(serde_json::json!({
                "distribution": "normal",
                "function": "sample",
                "seed": 7,
                "into": "z",
                "parameters": {"mean": 0, "stddev": 1},
            })),
        ));
        assert!(seeded_norm.contains(
            "dist_normal_quantile(CAST(0 AS DOUBLE), CAST(1 AS DOUBLE), __arc_u) AS __arc_val"
        ));
        assert!(!seeded_norm.contains("AS BOOLEAN"));
        assert!(!seeded_norm.contains("AS BIGINT"));

        let seeded_bern = evaluate_distribution_sql(&rec(
            "s",
            "src",
            &r,
            &args(serde_json::json!({
                "distribution": "bernoulli",
                "function": "sample",
                "seed": 7,
                "parameters": {"prob": 0.3},
            })),
        ));
        assert!(seeded_bern.contains(
            "CAST(dist_bernoulli_quantile(CAST(0.3 AS DOUBLE), __arc_u) >= 1.0 AS BOOLEAN)"
        ));

        for (dist, params) in [
            ("poisson", serde_json::json!({"rate": 3.0})),
            ("geometric", serde_json::json!({"prob": 0.4})),
        ] {
            let sql = evaluate_distribution_sql(&rec(
                "s",
                "src",
                &r,
                &args(serde_json::json!({
                    "distribution": dist,
                    "function": "sample",
                    "seed": 7,
                    "parameters": params,
                })),
            ));
            assert!(
                sql.contains(&format!("CAST(dist_{dist}_quantile("))
                    && sql.contains("AS BIGINT) AS __arc_val"),
                "{dist}: {sql}"
            );
        }
    }

    #[test]
    fn estimate_density_checks_and_sql_cover_all_branches() {
        let exact_max: Vec<String> = (1..=DENSITY_MAX_COLUMNS).map(|i| format!("x{i}")).collect();
        let too_many: Vec<String> = (1..=DENSITY_MAX_COLUMNS + 1)
            .map(|i| format!("x{i}"))
            .collect();
        assert!(estimate_density_checks(&args(serde_json::json!({"columns": exact_max}))).is_ok());
        assert!(
            estimate_density_checks(&args(serde_json::json!({
                "columns": ["x"],
                "bandwidth": 0.5,
            })))
            .is_ok()
        );
        assert!(
            estimate_density_checks(&args(serde_json::json!({
                "columns": ["x"],
                "bandwidth_rule": "silverman",
            })))
            .is_ok()
        );
        assert!(
            estimate_density_checks(&args(serde_json::json!({
                "columns": ["x"],
                "method": "density_tree",
                "max_depth": 4,
            })))
            .is_ok()
        );
        for bad in [
            serde_json::json!({"columns": too_many}),
            serde_json::json!({"columns": ["x", "x"]}),
            serde_json::json!({"columns": ["x"], "bandwidth": 0.5, "bandwidth_rule": "scott"}),
            serde_json::json!({"columns": ["x"], "max_depth": 3}),
            serde_json::json!({"columns": ["x"], "method": "density_tree", "bandwidth": 0.5}),
        ] {
            assert!(estimate_density_checks(&args(bad)).is_err());
        }

        let no_q = reads_map(&[("table", "s")]);
        let with_q = reads_map(&[("table", "s"), ("queries", "q")]);
        assert!(
            estimate_density_reads_checks(
                &with_q,
                &args(serde_json::json!({"columns": ["x", "y"], "query_columns": ["qx", "qy"]}))
            )
            .is_ok()
        );
        assert!(
            estimate_density_reads_checks(
                &no_q,
                &args(serde_json::json!({"columns": ["x"], "grid_points": 10}))
            )
            .is_ok()
        );
        for (reads, bad) in [
            (
                &with_q,
                serde_json::json!({"columns": ["x"], "grid_points": 10}),
            ),
            (
                &with_q,
                serde_json::json!({"columns": ["x", "y"], "query_columns": ["qx", "qx"]}),
            ),
            (
                &with_q,
                serde_json::json!({"columns": ["x", "y"], "query_columns": ["qx"]}),
            ),
            (
                &no_q,
                serde_json::json!({"columns": ["x"], "query_columns": ["qx"]}),
            ),
            (
                &no_q,
                serde_json::json!({"columns": ["x", "y"], "grid_points": 10}),
            ),
            (
                &no_q,
                serde_json::json!({"columns": ["density"], "grid_points": 10}),
            ),
        ] {
            assert!(estimate_density_reads_checks(reads, &args(bad)).is_err());
        }

        // SQL generation: queries + query_columns, grid_points, scott vs silverman, density_tree
        let q_sql = estimate_density_sql(&rec(
            "d_q",
            "s",
            &with_q,
            &args(serde_json::json!({
                "columns": ["x"],
                "query_columns": ["qx"],
                "bandwidth_rule": "silverman",
            })),
        ));
        assert!(q_sql.contains("qx IS NOT NULL"));
        assert!(q_sql.contains("CAST(3 AS DOUBLE) / 4.0"));

        let scott_sql = estimate_density_sql(&rec(
            "d_s",
            "s",
            &no_q,
            &args(serde_json::json!({
                "columns": ["x"],
                "grid_points": 5,
                "bandwidth_rule": "scott",
            })),
        ));
        assert!(scott_sql.contains("range(0, 5) AS _(i)"));
        assert!(!scott_sql.contains("/ 4.0"));

        let tree_sql = estimate_density_sql(&rec(
            "d_t",
            "s",
            &no_q,
            &args(serde_json::json!({
                "columns": ["x"],
                "method": "density_tree",
                "max_depth": 3,
                "min_leaf_size": 2,
            })),
        ));
        assert!(tree_sql.contains("__arc_leaves"));
    }
}
