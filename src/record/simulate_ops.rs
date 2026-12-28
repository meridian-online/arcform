//! The simulation catalogue operation, `simulate-rows`: a table of samples drawn from
//! named distributions.
//!
//! Every draw is a function of the seed, the sample's number and the column's name, taken
//! from an MD5 hash and not from `random()`. So the same seed gives the same samples
//! whatever DuckDB's thread count, and adding, removing or moving a column leaves the
//! other columns' samples as they were, which `setseed` cannot promise.

use super::extension_ops::check_unique_names;
use super::table_ops::sql_string;
use super::*;

pub(super) const SIMULATE_ROWS: &str = "simulate-rows";

const DEFAULT_SEED: i64 = 123_456;

/// The largest whole number a DOUBLE holds with every smaller one.
const MAX_WHOLE: f64 = 9_007_199_254_740_991.0;

/// The most `binomial` trials, and the greatest `poisson` mean. Each writes a table of
/// that many running probabilities when the step runs.
const MAX_EVENTS: f64 = 1_000_000.0;

/// Each distribution with the parameters it needs, in the order its error names them.
const DISTRIBUTIONS: [(&str, &[&str]); 11] = [
    ("uniform", &["low", "high"]),
    ("uniform_integer", &["low", "high"]),
    ("normal", &["mean", "sd"]),
    ("lognormal", &["log_mean", "log_sd"]),
    ("exponential", &["mean"]),
    ("triangular", &["low", "mode", "high"]),
    ("weibull", &["shape", "scale"]),
    ("bernoulli", &["probability"]),
    ("binomial", &["trials", "probability"]),
    ("poisson", &["mean"]),
    ("categorical", &["values"]),
];

/// The one parameter a distribution may leave out.
const OPTIONAL: (&str, &str) = ("categorical", "weights");

pub(super) const SIMULATE_ROWS_OP: Operation = Operation {
    long_name: SIMULATE_ROWS,
    stage: Stage::Model,
    summary: "Draws a table of random samples from named distributions, one column for each, with a seed that repeats.",
    reads: &[],
    writes: &[STEP_TABLE],
    parameters: simulate_rows_parameters,
    sql: simulate_rows_sql,
    recognised: None,
    checks: Some(simulate_rows_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

fn simulate_rows_parameters() -> serde_json::Value {
    let distributions: Vec<&str> = DISTRIBUTIONS.iter().map(|(name, _)| *name).collect();
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["count", "columns"],
        "properties": {
            "count": {
                "type": "integer",
                "minimum": 1,
                "maximum": i64::MAX - 1,
                "description": "How many samples to draw. Each is a row, numbered from 1 in the \
                    column `sample`.",
            },
            "seed": {
                "type": "integer",
                "minimum": 0,
                "maximum": i64::MAX,
                "default": DEFAULT_SEED,
                "description": "The same seed gives the same samples every time; change it for \
                    others. A column's samples depend on the seed and the column's name alone, so \
                    adding or moving another column leaves them as they were.",
            },
            "columns": {
                "type": "array",
                "minItems": 1,
                "description": "The columns to draw, each independent of the others. Combine them \
                    with `derive-column` and sum up the outcomes with `summarise-rows`.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["name", "distribution"],
                    "properties": {
                        "name": {
                            "type": "string",
                            "x-kind": "column",
                            "x-new": true,
                            "description": "The column's name.",
                        },
                        "distribution": {
                            "type": "string",
                            "enum": distributions,
                            "description": "What to draw from, with the parameters it takes: \
                                `uniform` (`low`, `high`), `uniform_integer` (whole numbers from \
                                `low` to `high`, both included), `normal` (`mean`, `sd`), \
                                `lognormal` (`log_mean`, `log_sd`), `exponential` (`mean`), \
                                `triangular` (`low`, `mode`, `high`), `weibull` (`shape`, \
                                `scale`), `bernoulli` (1 with `probability`, otherwise 0), \
                                `binomial` (`trials`, `probability`), `poisson` (`mean`) or \
                                `categorical` (one of `values`, by `weights`).",
                        },
                        "low": {
                            "type": "number",
                            "description": "The least value of `uniform`, `uniform_integer` or \
                                `triangular`.",
                        },
                        "high": {
                            "type": "number",
                            "description": "The greatest value of `uniform`, `uniform_integer` or \
                                `triangular`.",
                        },
                        "mode": {
                            "type": "number",
                            "description": "The most likely value of `triangular`, from `low` to \
                                `high`.",
                        },
                        "mean": {
                            "type": "number",
                            "description": "The mean of `normal`, `exponential` (above 0, such as \
                                the average wait) or `poisson` (above 0 and at most 1000000, the \
                                average count).",
                        },
                        "sd": {
                            "type": "number",
                            "minimum": 0,
                            "description": "The standard deviation of `normal`.",
                        },
                        "log_mean": {
                            "type": "number",
                            "description": "The mean of the natural logarithm of `lognormal`.",
                        },
                        "log_sd": {
                            "type": "number",
                            "minimum": 0,
                            "description": "The standard deviation of the natural logarithm of \
                                `lognormal`.",
                        },
                        "shape": {
                            "type": "number",
                            "exclusiveMinimum": 0,
                            "description": "The shape of `weibull`: below 1 failures grow rarer \
                                with age, above 1 more common.",
                        },
                        "scale": {
                            "type": "number",
                            "exclusiveMinimum": 0,
                            "description": "The scale of `weibull`, which 63.2% of samples fall \
                                below.",
                        },
                        "probability": {
                            "type": "number",
                            "minimum": 0,
                            "maximum": 1,
                            "description": "The chance of a success in `bernoulli` or in each \
                                trial of `binomial`.",
                        },
                        "trials": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": MAX_EVENTS as i64,
                            "description": "How many trials `binomial` counts the successes of.",
                        },
                        "values": {
                            "type": "array",
                            "minItems": 1,
                            "description": "What `categorical` picks from: all text, all numbers \
                                or all booleans.",
                        },
                        "weights": {
                            "type": "array",
                            "minItems": 1,
                            "items": { "type": "number", "exclusiveMinimum": 0 },
                            "description": "How likely each of `values` is, in the same order, as \
                                numbers above 0 that need not add up to 1. Left out, each is as \
                                likely as the others.",
                        },
                    },
                },
            },
        },
    })
}

fn columns(
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Vec<&serde_json::Map<String, serde_json::Value>> {
    arguments["columns"]
        .as_array()
        .expect("admitted array")
        .iter()
        .map(|column| column.as_object().expect("admitted object"))
        .collect()
}

fn text<'a>(column: &'a serde_json::Map<String, serde_json::Value>, key: &str) -> &'a str {
    column[key].as_str().expect("admitted string")
}

/// A parameter the checks have found, as a DOUBLE.
fn number(column: &serde_json::Map<String, serde_json::Value>, key: &str) -> f64 {
    column[key].as_f64().expect("admitted number")
}

/// The share of draws that fall at or below each of a `categorical`'s values.
fn running_shares(column: &serde_json::Map<String, serde_json::Value>) -> Vec<f64> {
    let values = column["values"].as_array().expect("admitted array").len();
    let weights: Vec<f64> = match column.get("weights").and_then(serde_json::Value::as_array) {
        Some(weights) => weights
            .iter()
            .filter_map(serde_json::Value::as_f64)
            .collect(),
        None => vec![1.0; values],
    };
    let total: f64 = weights.iter().sum();
    let mut so_far = 0.0;
    weights
        .iter()
        .map(|weight| {
            so_far += weight;
            so_far / total
        })
        .collect()
}

fn simulate_rows_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let columns = columns(arguments);
    let names: Vec<&str> = columns.iter().map(|column| text(column, "name")).collect();
    check_unique_names(SIMULATE_ROWS, "columns", &names)?;
    for (at, column) in columns.iter().enumerate() {
        let refuse = |why: String| {
            Err(refused(format!(
                "`columns[{at}]` of `{SIMULATE_ROWS}` {why}"
            )))
        };
        if text(column, "name").eq_ignore_ascii_case("sample") {
            return refuse("is named `sample`, the column that numbers the samples".to_string());
        }
        let distribution = text(column, "distribution");
        let needs = DISTRIBUTIONS
            .iter()
            .find(|(name, _)| *name == distribution)
            .expect("admitted distribution")
            .1;
        for key in column.keys() {
            if !["name", "distribution"].contains(&key.as_str())
                && !needs.contains(&key.as_str())
                && (distribution, key.as_str()) != OPTIONAL
            {
                return refuse(format!(
                    "sets `{key}`, which `{distribution}` does not take; it takes {}",
                    needs
                        .iter()
                        .map(|need| format!("`{need}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
        if let Some(missing) = needs.iter().find(|need| !column.contains_key(**need)) {
            return refuse(format!(
                "draws from `{distribution}`, which needs `{missing}`"
            ));
        }
        match distribution {
            "uniform" | "uniform_integer" | "triangular" => {
                let (low, high) = (number(column, "low"), number(column, "high"));
                if low >= high || !(high - low).is_finite() {
                    return refuse(format!("needs `low` below `high`, not {low} and {high}"));
                }
                if distribution == "uniform_integer"
                    && [low, high, high - low]
                        .iter()
                        .any(|n| n.fract() != 0.0 || n.abs() > MAX_WHOLE)
                {
                    return refuse(format!(
                        "needs whole numbers no more than {MAX_WHOLE} from 0 and from each other, \
                         not {low} and {high}"
                    ));
                }
                if distribution == "triangular" && !(low..=high).contains(&number(column, "mode")) {
                    return refuse(format!(
                        "needs `mode` from {low} to {high}, not {}",
                        number(column, "mode")
                    ));
                }
            }
            "weibull" if !(1.0 / number(column, "shape")).is_finite() => {
                return refuse(format!(
                    "has a `shape` too close to 0: {:?}",
                    number(column, "shape")
                ));
            }
            "exponential" if number(column, "mean") <= 0.0 => {
                return refuse("needs a `mean` above 0".to_string());
            }
            "poisson"
                if !(number(column, "mean") > 0.0 && number(column, "mean") <= MAX_EVENTS) =>
            {
                return refuse(format!("needs a `mean` above 0 and at most {MAX_EVENTS}"));
            }
            "categorical" => {
                let values = column["values"].as_array().expect("admitted array");
                let all = |is: fn(&serde_json::Value) -> bool| values.iter().all(is);
                if !(all(serde_json::Value::is_string)
                    || all(serde_json::Value::is_number)
                    || all(serde_json::Value::is_boolean))
                {
                    return refuse(
                        "needs `values` that are all text, all numbers or all booleans".to_string(),
                    );
                }
                if let Some(weights) = column.get("weights").and_then(serde_json::Value::as_array)
                    && weights.len() != values.len()
                {
                    return refuse(format!(
                        "has {} `weights` for {} `values`",
                        weights.len(),
                        values.len()
                    ));
                }
                if !running_shares(column).iter().all(|share| share.is_finite()) {
                    return refuse("has `weights` too large to add up".to_string());
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// The running probability of each count from 0 to `last`, as a query of `upto` and `n`:
/// a draw takes the first count whose `upto` is above it. `chance` is the logarithm of
/// the probability of the count `__arc_k`. The last `upto` is 1, above every draw, and
/// a count too unlikely to move the total is left out.
fn counts(last: i64, chance: &str) -> String {
    format!(
        "SELECT __arc_p / max(__arc_p) OVER () AS upto, min(__arc_k) AS n\n\
         FROM (\n\
         SELECT __arc_k, sum(exp({chance})) OVER (ORDER BY __arc_k) AS __arc_p\n\
         FROM range(0, {}) AS __arc_r(__arc_k)\n\
         )\n\
         GROUP BY __arc_p",
        last + 1
    )
}

/// The SQL step of [`SIMULATE_ROWS`]: one uniform draw from 0 up to 1 for each sample and
/// column (two for a normal), and the inverse of the distribution applied to it.
fn simulate_rows_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let count = recording.arguments["count"]
        .as_i64()
        .expect("admitted count");
    let seed = recording
        .arguments
        .get("seed")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(DEFAULT_SEED);
    let mut draws = Vec::new();
    let mut tables = String::new();
    let mut joins = String::new();
    let mut projections = Vec::new();
    for (at, column) in columns(recording.arguments).into_iter().enumerate() {
        let name = text(column, "name");
        // `{:?}` keeps the point or exponent that makes a literal a number DuckDB reads
        // back as the same DOUBLE, and never writes hundreds of digits.
        let given = |key: &str| format!("{:?}", number(column, key));
        let mut draw = |nth: usize| {
            let alias = format!("__arc_u{at}_{nth}");
            // The top 53 bits of 64, which is every bit a DOUBLE below 1 holds.
            draws.push(format!(
                "    (md5_number_lower(concat({seed}, ':', __arc_n, {})) >> 11)::DOUBLE \
                 / 9007199254740992.0 AS {alias}",
                sql_string(&format!(":{nth}:{name}"))
            ));
            alias
        };
        let u = draw(1);
        let mut counted = |query: String| {
            tables.push_str(&format!(",\n__arc_c{at} AS (\n{query}\n)"));
            joins.push_str(&format!(
                "\nASOF JOIN __arc_c{at} ON {u} < __arc_c{at}.upto"
            ));
            format!("__arc_c{at}.n")
        };
        let value = match text(column, "distribution") {
            "uniform" => {
                let (low, high) = (number(column, "low"), number(column, "high"));
                format!("{low:?} + {:?} * {u}", high - low)
            }
            "uniform_integer" => {
                let (low, high) = (number(column, "low") as i64, number(column, "high") as i64);
                // `least` holds a draw a hair below 1 that rounding would carry past `high`.
                format!(
                    "least({low} + floor({:?} * {u})::BIGINT, {high})",
                    (high - low) as f64 + 1.0
                )
            }
            shape @ ("normal" | "lognormal") => {
                let v = draw(2);
                let (mean, sd) = if shape == "normal" {
                    (given("mean"), given("sd"))
                } else {
                    (given("log_mean"), given("log_sd"))
                };
                let normal =
                    format!("{mean} + {sd} * sqrt(-2.0 * ln(1.0 - {u})) * cos(2.0 * pi() * {v})");
                if shape == "normal" {
                    normal
                } else {
                    format!("exp({normal})")
                }
            }
            "exponential" => format!("{} * -ln(1.0 - {u})", given("mean")),
            "triangular" => {
                let (low, mode, high) = (
                    number(column, "low"),
                    number(column, "mode"),
                    number(column, "high"),
                );
                format!(
                    "CASE WHEN {u} < {:?} THEN {low:?} + {:?} * sqrt({u}) \
                     ELSE {high:?} - {:?} * sqrt(1.0 - {u}) END",
                    (mode - low) / (high - low),
                    (high - low).sqrt() * (mode - low).sqrt(),
                    (high - low).sqrt() * (high - mode).sqrt(),
                )
            }
            "weibull" => format!(
                "{} * pow(-ln(1.0 - {u}), {:?})",
                given("scale"),
                1.0 / number(column, "shape")
            ),
            "bernoulli" => format!("CASE WHEN {u} < {} THEN 1 ELSE 0 END", given("probability")),
            "binomial" => {
                let trials = column["trials"].as_i64().expect("admitted trials");
                let chance = number(column, "probability");
                // The logarithm of 0 has no value, and neither case leaves a choice.
                if chance == 0.0 || chance == 1.0 {
                    format!("{}::BIGINT", if chance == 0.0 { 0 } else { trials })
                } else {
                    counted(counts(
                        trials,
                        &format!(
                            "lgamma({trials} + 1) - lgamma(__arc_k + 1) \
                             - lgamma({trials} - __arc_k + 1) + __arc_k * ln({chance:?}) \
                             + ({trials} - __arc_k) * ln(1.0 - {chance:?})"
                        ),
                    ))
                }
            }
            "poisson" => {
                let mean = number(column, "mean");
                // Beyond this a count has less than one chance in 2^53, the finest a draw is.
                let last = (mean + 10.0 * mean.sqrt() + 30.0).ceil() as i64;
                counted(counts(
                    last,
                    &format!("__arc_k * ln({mean:?}) - {mean:?} - lgamma(__arc_k + 1)"),
                ))
            }
            "categorical" => {
                let values = column["values"].as_array().expect("admitted array");
                let literals: Vec<String> = values
                    .iter()
                    .map(|value| value.as_str().map_or_else(|| value.to_string(), sql_string))
                    .collect();
                let shares = running_shares(column);
                let (last, rest) = literals.split_last().expect("admitted values");
                if rest.is_empty() {
                    last.clone()
                } else {
                    let arms: String = rest
                        .iter()
                        .zip(&shares)
                        .map(|(value, share)| format!("WHEN {u} < {share:?} THEN {value} "))
                        .collect();
                    format!("CASE {arms}ELSE {last} END")
                }
            }
            _ => unreachable!("admitted distribution enum"),
        };
        projections.push(format!("    {value} AS {}", quote_ident(name)));
    }
    format!(
        "CREATE OR REPLACE TABLE {table} AS\n\
         WITH __arc_u AS (\n\
         SELECT\n    __arc_n,\n{}\n\
         FROM range(1, {}) AS __arc_t(__arc_n)\n\
         ){tables}\n\
         SELECT\n    __arc_n AS sample,\n{}\n\
         FROM __arc_u{joins}\n\
         ORDER BY __arc_u.__arc_n;\n",
        draws.join(",\n"),
        count + 1,
        projections.join(",\n"),
    )
}
