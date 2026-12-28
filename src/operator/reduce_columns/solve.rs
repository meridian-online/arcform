//! What a `reduce_columns@1` step does when it runs: read the columns into a matrix,
//! reduce it, and write the input back with the new columns beside its own.
//!
//! **PCA and SVD are exact.** [`decompose`] reduces a table with more rows than columns
//! to the triangle of its QR decomposition, a block of rows at a time, and takes the
//! full SVD of what is left, both from `linfa-linalg`. linfa's own `Pca` and truncated
//! SVD search for the leading components from a random start and stop at a fixed
//! residual, whatever the size of the values, so a column of large numbers never meets
//! it and a component much smaller than the first is lost. There is nothing random
//! here, so nothing for a seed to change.
//!
//! **t-SNE runs on `bhtsne`**, the engine under `linfa-tsne`, called directly because
//! `linfa-tsne` offers no way to seed it. Three things make a run repeat: the starting
//! layout is worked out from `seed`; each row's neighbours are found here, equal
//! distances in row order, where the engine's own search starts from a random row; and
//! the engine runs on one thread, since it adds up floats in whatever order its
//! threads finish.

use std::path::Path;

use bhtsne::Neighbor;
use linfa_linalg::qr::QRInto;
use linfa_linalg::svd::{SVDInto, SvdSort};
use ndarray::{Array1, Array2, Axis, concatenate, s};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Method, NAME, ReduceColumnsConfig, USUAL_PERPLEXITY};
use crate::bound_dir::BoundDir;
use crate::contract::quote_ident;
use crate::manifest::normalize_declared_path;
use crate::operator::finetype_validate::sql_lit;
use crate::protocol_files::replace_file;

/// Why a step cannot go on, as one sentence.
type Outcome<T> = std::result::Result<T, String>;

/// The column naming the fit, or the t-SNE run, a row's components came from.
const FIT_ID: &str = "component_fit_id";
/// The input's row order, while the step holds the rows.
const ROW: &str = "__arc_row";

/// How often t-SNE moves its layout, and for how much of that it holds clusters apart:
/// the counts scikit-learn uses.
const TSNE_STEPS: usize = 1000;
const TSNE_EARLY_STEPS: usize = 250;
/// How coarsely t-SNE sums the pull of distant rows; scikit-learn's default.
const TSNE_ANGLE: f64 = 0.5;

fn component(at: usize) -> String {
    format!("component_{}", at + 1)
}

/// Whether a step writing `k` components adds a column DuckDB would read as `name`.
fn adds(name: &str, k: usize) -> bool {
    let name = name.to_ascii_lowercase();
    let numbered = name
        .strip_prefix("component_")
        .and_then(|n| n.parse::<usize>().ok())
        .is_some_and(|n| (1..=k).contains(&n) && name == component(n - 1));
    numbered || name == FIT_ID || name == ROW
}

/// Run the step, and say in one line what it did.
pub(super) fn run(cfg: &ReduceColumnsConfig, dir: &Path) -> Outcome<String> {
    let k = cfg.components as usize;
    let at = |path: &str| dir.join(normalize_declared_path(path));
    let table = Table::read(&dir.join(&cfg.input), &cfg.input, &cfg.columns, k)?;
    let rows = table.matrix.nrows();

    // The fit this run makes, to be kept once the output is ready to write.
    let mut made = None;
    let (parts, fit_id, said) = if cfg.method == Method::Tsne {
        let perplexity = perplexity_for(cfg.perplexity, rows)?;
        let parts = tsne(&table.matrix, k, perplexity, cfg.seed)?;
        let id = tsne_id(&table, k, perplexity, cfg.seed);
        let said = format!("t-SNE placed {rows} rows at perplexity {perplexity}");
        (parts, id, said)
    } else {
        let kept = cfg.fit.as_ref().map(|name| (name, at(name)));
        let earlier = match &kept {
            Some((name, path)) => Fit::read(path)
                .and_then(|fit| match fit {
                    Some(fit) => fit.describes(cfg.method, &table, k).map(|()| Some(fit)),
                    None => Ok(None),
                })
                .map_err(|why| format!("the fit {name} cannot be used: {why}"))?,
            None => None,
        };
        let (fit, from) = match earlier {
            Some(fit) => {
                let from = format!(", in the space fitted on {} rows", fit.rows);
                (fit, from)
            }
            None => {
                let fit = Fit::make(cfg.method, &table, k)?;
                made = kept.map(|(name, path)| (name, path, fit.clone()));
                (fit, String::new())
            }
        };
        let held: f64 = fit.share.iter().map(|s| s.0).sum();
        let said = format!(
            "{} placed {rows} rows{from}, keeping {:.1}% of the {} in {k} component{}",
            cfg.method.as_str(),
            held * 100.0,
            match cfg.method {
                Method::Pca => "variance",
                _ => "sum of squares",
            },
            if k == 1 { "" } else { "s" },
        );
        (fit.project(&table.matrix)?, fit.fit_id, said)
    };

    let failed = |e: String| format!("write {}: {e}", cfg.out);
    let bytes = table.parquet(&parts, &fit_id).map_err(failed)?;
    if let Some((name, path, fit)) = &made {
        fit.write(dir, path)
            .map_err(|e| format!("write the fit {name}: {e}"))?;
    }
    if let Err(e) = replace_file(dir, &at(&cfg.out), &bytes) {
        // A fit left by a run that wrote no rows would hold every later run to it.
        let left = made.map_or_else(String::new, |(name, path, _)| withdraw(dir, name, &path));
        return Err(failed(e.to_string()) + &left);
    }
    Ok(said)
}

/// Remove the fit `name`, at `path`, that this run made, and give what to add to the
/// step's error when it cannot be removed.
fn withdraw(dir: &Path, name: &str, path: &Path) -> String {
    match remove(dir, path) {
        Ok(()) => String::new(),
        Err(e) => format!("; its new fit {name} is left behind: {e}"),
    }
}

/// Remove the file at `path`, a place in the Protocol at `dir`.
fn remove(dir: &Path, path: &Path) -> Outcome<()> {
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
        return Err("it has no folder".to_string());
    };
    BoundDir::open(dir, folder, false)
        .map_err(|e| e.to_string())?
        .ok_or("its folder is outside the Protocol")?
        .remove(name)
        .map_err(|e| e.to_string())
}

// ── The table ────────────────────────────────────────────────────────────────

/// The input, held in an in-memory DuckDB, and its columns as numbers.
struct Table {
    conn: duckdb::Connection,
    /// The columns reduced, as the file spells them.
    columns: Vec<String>,
    /// How many numbers each contributes: 1, or a vector column's length.
    widths: Vec<usize>,
    /// A row for each of the file's, in the file's order.
    matrix: Array2<f64>,
}

/// Whether a DuckDB type holds one number (`Some(false)`), a list or array of them
/// (`Some(true)`), or neither.
fn numeric(duckdb_type: &str) -> Option<bool> {
    let (element, vector) = match duckdb_type.strip_suffix(']') {
        Some(open) => (open.rsplit_once('[')?.0, true),
        None => (duckdb_type, false),
    };
    let number = matches!(
        element,
        "TINYINT"
            | "SMALLINT"
            | "INTEGER"
            | "BIGINT"
            | "HUGEINT"
            | "UTINYINT"
            | "USMALLINT"
            | "UINTEGER"
            | "UBIGINT"
            | "UHUGEINT"
            | "FLOAT"
            | "DOUBLE"
    ) || element.starts_with("DECIMAL(") && element.ends_with(')');
    number.then_some(vector)
}

impl Table {
    /// Read `path`, which the step names `shown`, refusing anything the reduction could
    /// not place: a column that is missing or not numeric, a NULL, a NaN or an infinity.
    fn read(path: &Path, shown: &str, asked: &[String], k: usize) -> Outcome<Self> {
        if !path.is_file() {
            return Err(format!("the input {shown} does not exist"));
        }
        let sql = |e: duckdb::Error| format!("read {shown}: {e}");
        let conn = crate::scratch_duckdb::open_in_memory().map_err(sql)?;
        let source = format!("read_parquet('{}')", sql_lit(&path.display().to_string()));
        let held: Vec<(String, String)> = conn
            .prepare(&format!(
                "SELECT column_name, column_type FROM (DESCRIBE SELECT * FROM {source})"
            ))
            .and_then(|mut stmt| {
                stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect()
            })
            .map_err(sql)?;
        if let Some((name, _)) = held.iter().find(|(name, _)| adds(name, k)) {
            return Err(format!(
                "{shown} already has a column named {name:?}, which this step adds: rename \
                 it first"
            ));
        }
        // One thread and insertion order, so rows keep the file's order and the output's
        // bytes do not move between runs.
        conn.execute_batch(&format!(
            "SET threads TO 1;\n\
             SET preserve_insertion_order TO true;\n\
             CREATE TABLE arc_src AS SELECT row_number() OVER () AS {ROW}, * FROM {source};"
        ))
        .map_err(sql)?;

        let mut columns = Vec::new();
        let mut selected = Vec::new();
        let mut vectors = Vec::new();
        for column in asked {
            let Some((name, column_type)) =
                held.iter().find(|(n, _)| n.eq_ignore_ascii_case(column))
            else {
                let names: Vec<&str> = held.iter().map(|(n, _)| n.as_str()).collect();
                return Err(format!(
                    "{shown} has no column {column:?}. It has: {}",
                    names.join(", ")
                ));
            };
            let Some(vector) = numeric(column_type) else {
                return Err(format!(
                    "column {name:?} is {column_type}, not a number or a list of numbers"
                ));
            };
            let as_type = if vector { "DOUBLE[]" } else { "DOUBLE" };
            selected.push(format!("CAST({} AS {as_type})", quote_ident(name)));
            columns.push(name.clone());
            vectors.push(vector);
        }

        let mut values = Vec::new();
        let mut widths: Vec<Option<usize>> = vectors.iter().map(|v| (!v).then_some(1)).collect();
        let mut rows = 0usize;
        let mut unusable = vec![0usize; columns.len()];
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {} FROM arc_src ORDER BY {ROW}",
                selected.join(", ")
            ))
            .map_err(sql)?;
        let mut found = stmt.query([]).map_err(sql)?;
        while let Some(row) = found.next().map_err(sql)? {
            rows += 1;
            for (at, column) in columns.iter().enumerate() {
                use duckdb::types::Value;
                let cell: Value = row.get(at).map_err(sql)?;
                let numbers = match cell {
                    Value::Double(n) => vec![Some(n)],
                    Value::List(items) => items
                        .into_iter()
                        .map(|item| match item {
                            Value::Double(n) => Some(n),
                            _ => None,
                        })
                        .collect(),
                    _ => vec![None],
                };
                // A row counted as unusable ends the read below, so what it adds to
                // `values` is never used.
                if numbers.iter().any(|n| !n.is_some_and(f64::is_finite)) {
                    unusable[at] += 1;
                    continue;
                }
                let width = *widths[at].get_or_insert(numbers.len());
                if numbers.len() != width {
                    return Err(format!(
                        "column {column:?} holds {} numbers in row {rows} and {width} in the \
                         rows before it: every row's list must be the same length",
                        numbers.len()
                    ));
                }
                values.extend(numbers.into_iter().flatten());
            }
        }
        drop(found);
        drop(stmt);
        if let Some(at) = unusable.iter().position(|&n| n > 0) {
            return Err(format!(
                "{} of {rows} rows hold a NULL, a NaN or an infinity in {:?}: filter them \
                 out or fill them in a step before this one",
                unusable[at], columns[at]
            ));
        }
        if rows == 0 {
            return Err(format!("{shown} has no rows"));
        }
        let widths: Vec<usize> = widths.into_iter().map(|w| w.unwrap_or(0)).collect();
        if let Some(at) = widths.iter().position(|&w| w == 0) {
            return Err(format!("the lists in column {:?} are empty", columns[at]));
        }
        let matrix = Array2::from_shape_vec((rows, widths.iter().sum()), values)
            .map_err(|e| format!("read {shown}: {e}"))?;
        Ok(Self {
            conn,
            columns,
            widths,
            matrix,
        })
    }

    /// The output file's bytes: every input column, then `parts` and `fit_id`.
    fn parquet(&self, parts: &Array2<f64>, fit_id: &str) -> Outcome<Vec<u8>> {
        let shown = |e: duckdb::Error| e.to_string();
        let names: Vec<String> = (0..parts.ncols()).map(component).collect();
        self.conn
            .execute_batch(&format!(
                "CREATE TABLE arc_parts ({ROW} BIGINT, {} DOUBLE);",
                names.join(" DOUBLE, ")
            ))
            .map_err(shown)?;
        {
            use duckdb::types::Value;
            let mut appender = self.conn.appender("arc_parts").map_err(shown)?;
            for (at, row) in parts.rows().into_iter().enumerate() {
                let cells = std::iter::once(Value::BigInt(at as i64 + 1))
                    .chain(row.iter().map(|&n| Value::Double(n)));
                appender
                    .append_row(duckdb::appender_params_from_iter(cells))
                    .map_err(shown)?;
            }
            appender.flush().map_err(shown)?;
        }
        // DuckDB writes by path, so it writes to a private folder, and the bytes are put in
        // place by the writer that holds the checked folder open.
        let scratch = crate::inspect::ScratchDir::new().map_err(|e| e.to_string())?;
        let part = scratch.path().join("out.parquet");
        self.conn
            .execute_batch(&format!(
                "COPY (SELECT s.* EXCLUDE ({ROW}), p.{}, '{}' AS {FIT_ID} \
                 FROM arc_src s JOIN arc_parts p ON s.{ROW} = p.{ROW} ORDER BY s.{ROW}) \
                 TO '{}' (FORMAT parquet, COMPRESSION zstd);",
                names.join(", p."),
                sql_lit(fit_id),
                sql_lit(&part.display().to_string())
            ))
            .map_err(shown)?;
        std::fs::read(&part).map_err(|e| e.to_string())
    }
}

// ── PCA and SVD ──────────────────────────────────────────────────────────────

/// A number written to the fit as text, because `serde_json` as arc builds it can read a
/// decimal back one unit in the last place away, and a row must get the same components
/// from the fit as it did from the run that made it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Exact(f64);

impl Serialize for Exact {
    fn serialize<S: serde::Serializer>(&self, to: S) -> std::result::Result<S::Ok, S::Error> {
        to.serialize_str(&format!("{:?}", self.0))
    }
}

impl<'de> Deserialize<'de> for Exact {
    fn deserialize<D: serde::Deserializer<'de>>(from: D) -> std::result::Result<Self, D::Error> {
        let text = String::deserialize(from)?;
        match text.parse::<f64>() {
            Ok(n) if n.is_finite() => Ok(Self(n)),
            _ => Err(serde::de::Error::custom(format!(
                "{text:?} is not a number"
            ))),
        }
    }
}

/// A PCA or SVD fit: what places a row in the space it found. The `fit` file is this, as
/// JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fit {
    operator: String,
    format: u32,
    method: Method,
    columns: Vec<String>,
    /// How many numbers each column contributes.
    widths: Vec<usize>,
    /// The rows it was made from.
    rows: usize,
    /// Taken off a row before it is placed. SVD takes nothing off, so its are 0.
    mean: Vec<Exact>,
    /// A direction for each component, of one weight for each number in a row.
    directions: Vec<Vec<Exact>>,
    singular_values: Vec<Exact>,
    /// Each component's share of the variance (PCA) or of the sum of squares (SVD).
    share: Vec<Exact>,
    /// The SHA-256 of everything above.
    fit_id: String,
}

const FIT_FORMAT: u32 = 1;

fn exact(numbers: impl IntoIterator<Item = f64>) -> Vec<Exact> {
    numbers.into_iter().map(Exact).collect()
}

impl Fit {
    fn make(method: Method, table: &Table, k: usize) -> Outcome<Self> {
        let x = &table.matrix;
        let (rows, features) = x.dim();
        if rows < 2 {
            return Err("the input has one row, and a fit needs two or more".into());
        }
        if k > rows.min(features) {
            return Err(format!(
                "`components: {k}` is more than {rows} rows of {features} numbers can give: \
                 at most {}",
                rows.min(features)
            ));
        }
        let mean = match method {
            Method::Pca => means(x),
            _ => Array1::zeros(features),
        };
        let found = decompose(x - &mean, k)?;
        let mut fit = Self {
            operator: NAME.into(),
            format: FIT_FORMAT,
            method,
            columns: table.columns.clone(),
            widths: table.widths.clone(),
            rows,
            mean: exact(mean),
            directions: found
                .directions
                .rows()
                .into_iter()
                .map(|d| exact(d.iter().copied()))
                .collect(),
            singular_values: exact(found.singular_values),
            share: exact(found.share),
            fit_id: String::new(),
        };
        fit.fit_id = fit.id();
        Ok(fit)
    }

    /// The fit's fingerprint.
    fn id(&self) -> String {
        let unnamed = Self {
            fit_id: String::new(),
            ..self.clone()
        };
        let text = serde_json::to_string(&unnamed).expect("a fit is plain data");
        hex(Sha256::digest(text))
    }

    /// The fit at `path`, or `None` where there is no file yet.
    fn read(path: &Path) -> Outcome<Option<Self>> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.to_string()),
        };
        const AGAIN: &str = "delete it to fit again";
        let fit: Self = serde_json::from_str(&text)
            .map_err(|e| format!("it is not a fit this step wrote ({e}); {AGAIN}"))?;
        if fit.operator != NAME || fit.format != FIT_FORMAT {
            return Err(format!(
                "it is format {} of {}, and this step reads format {FIT_FORMAT} of {NAME}; {AGAIN}",
                fit.format, fit.operator
            ));
        }
        let features: usize = fit.widths.iter().sum();
        let whole = fit.id() == fit.fit_id
            && fit.mean.len() == features
            && fit.directions.iter().all(|d| d.len() == features);
        if !whole {
            return Err(format!(
                "its contents do not match its fingerprint, so it has changed since it was \
                 written; {AGAIN}"
            ));
        }
        Ok(Some(fit))
    }

    /// Refuse a step that asks for something other than what this fit holds.
    fn describes(&self, method: Method, table: &Table, k: usize) -> Outcome<()> {
        let differs = |what: &str, was: String, now: String| {
            Err(format!(
                "it was made with {what} {was}, and this step has {now}; put that back, or \
                 delete the fit to fit again"
            ))
        };
        if self.method != method {
            return differs(
                "method",
                self.method.as_str().into(),
                method.as_str().into(),
            );
        }
        if self.columns != table.columns {
            return differs("columns", self.columns.join(", "), table.columns.join(", "));
        }
        if self.widths != table.widths {
            let shown = |w: &[usize]| format!("{w:?}");
            return differs("list lengths", shown(&self.widths), shown(&table.widths));
        }
        if self.directions.len() != k {
            return differs(
                "components",
                self.directions.len().to_string(),
                k.to_string(),
            );
        }
        Ok(())
    }

    fn write(&self, dir: &Path, path: &Path) -> Outcome<()> {
        let mut text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        text.push('\n');
        replace_file(dir, path, text.as_bytes()).map_err(|e| e.to_string())
    }

    /// Each row's components. A row's answer depends on that row alone, added up in one
    /// order, so it is the same number whatever other rows are beside it.
    fn project(&self, x: &Array2<f64>) -> Outcome<Array2<f64>> {
        let parts: Array2<f64> =
            Array2::from_shape_fn((x.nrows(), self.directions.len()), |(row, at)| {
                x.row(row)
                    .iter()
                    .zip(&self.mean)
                    .zip(&self.directions[at])
                    .map(|((value, mean), weight)| (value - mean.0) * weight.0)
                    .sum()
            });
        if parts.iter().any(|v| !v.is_finite()) {
            return Err(TOO_LARGE.into());
        }
        Ok(parts)
    }
}

fn hex(bytes: impl AsRef<[u8]>) -> String {
    bytes.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Each column's mean, worked out twice: the second pass adds what the first lost to
/// rounding, which matters where the values are large beside their spread.
fn means(x: &Array2<f64>) -> Array1<f64> {
    let rows = x.nrows() as f64;
    // Divided before adding, so a column of very large numbers does not overflow.
    let first = x.map_axis(Axis(0), |c| c.iter().map(|v| v / rows).sum::<f64>());
    let left = (x - &first).map_axis(Axis(0), |c| c.iter().map(|v| v / rows).sum::<f64>());
    first + left
}

/// The leading `k` right singular vectors of a matrix, one to a row.
struct Decomposition {
    directions: Array2<f64>,
    singular_values: Vec<f64>,
    share: Vec<f64>,
}

const TOO_LARGE: &str = "the values are too large to work with";

/// The largest power of two no greater than the largest magnitude in `x`: dividing by it
/// loses no digits, and leaves numbers whose squares neither overflow nor vanish.
fn magnitude(x: &Array2<f64>) -> Option<f64> {
    let largest = x.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    (largest > 0.0).then(|| 2f64.powi((largest.log2().floor() as i32).clamp(-1000, 1000)))
}

fn decompose(mut x: Array2<f64>, k: usize) -> Outcome<Decomposition> {
    if x.iter().any(|v| !v.is_finite()) {
        return Err(TOO_LARGE.into());
    }
    let Some(scale) = magnitude(&x) else {
        return Err("every row holds the same values, so there is no direction to find".into());
    };
    x /= scale;
    let total: f64 = x.iter().map(|v| v * v).sum();
    let failed = |e: linfa_linalg::LinalgError| format!("the decomposition failed: {e}");

    let core = if x.nrows() > x.ncols() {
        triangle(&x).map_err(failed)?
    } else {
        x
    };
    let (values, mut directions) = if core.ncols() == 1 {
        // One number to a row: its only direction, and its length.
        let length = core.iter().map(|v| v * v).sum::<f64>().sqrt();
        (Array1::from_elem(1, length), Array2::ones((1, 1)))
    } else {
        let (_, values, vt) = core.svd_into(false, true).map_err(failed)?.sort_svd_desc();
        let vt = vt.ok_or("the decomposition gave no directions")?;
        (values, vt)
    };
    directions = directions.slice(s![..k, ..]).to_owned();
    for direction in directions.rows_mut() {
        settle_sign(direction);
    }
    let kept = values.iter().take(k);
    let singular_values: Vec<f64> = kept.clone().map(|v| v * scale).collect();
    // Only scaling back up can overflow: the work was done on numbers near 1.
    if singular_values.iter().any(|v| !v.is_finite()) {
        return Err(TOO_LARGE.into());
    }
    Ok(Decomposition {
        directions,
        share: kept.map(|v| v * v / total).collect(),
        singular_values,
    })
}

/// The triangle `R` of `x`'s QR decomposition, which has `x`'s singular values and right
/// singular vectors. Taken a block of rows at a time, so a long table's rows are worked
/// on in cache.
fn triangle(x: &Array2<f64>) -> linfa_linalg::Result<Array2<f64>> {
    let (rows, features) = x.dim();
    // More rows than columns in the first block, and in every one stacked on a triangle.
    let block = (4 * features).max(256);
    let mut held: Option<Array2<f64>> = None;
    let mut from = 0;
    while from < rows {
        let next = x.slice(s![from..(from + block).min(rows), ..]);
        let stacked = match &held {
            Some(r) => concatenate![Axis(0), r.view(), next],
            None => next.to_owned(),
        };
        held = Some(stacked.qr_into()?.into_r().to_owned());
        from += block;
    }
    Ok(held.unwrap_or_else(|| Array2::zeros((0, features))))
}

/// A direction and its opposite serve a component equally well, and which one a solver
/// gives turns on rounding. Point each so that its largest weight is positive, taking
/// the first of any that are as good as equal.
fn settle_sign(mut direction: ndarray::ArrayViewMut1<f64>) {
    let largest = direction.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    let leads = direction
        .iter()
        .copied()
        .find(|v| v.abs() >= largest * (1.0 - 1e-6));
    if leads.is_some_and(|v| v < 0.0) {
        direction.mapv_inplace(|v| -v);
    }
}

// ── t-SNE ────────────────────────────────────────────────────────────────────

/// The perplexity to run at: t-SNE looks at three times as many neighbours, and a row has
/// only so many. A value the step set is refused past that, and an unset one gives way.
fn perplexity_for(set: Option<f64>, rows: usize) -> Outcome<f64> {
    if rows < 4 {
        return Err(format!(
            "the input has {rows} rows, and t-SNE needs 4 or more"
        ));
    }
    let most = (rows - 1) as f64 / 3.0;
    match set {
        // Rounded down, so the number said is one the step takes.
        Some(asked) if asked > most => Err(format!(
            "`perplexity: {asked}` is too large for {rows} rows: it can be at most {:.1}, \
             a third of the other rows",
            (most * 10.0).floor() / 10.0
        )),
        Some(asked) => Ok(asked),
        None => Ok(USUAL_PERPLEXITY.min(most)),
    }
}

/// Lay the rows of `x` out in `k` dimensions.
fn tsne(x: &Array2<f64>, k: usize, perplexity: f64, seed: u64) -> Outcome<Array2<f64>> {
    let scale = magnitude(x).unwrap_or(1.0);
    let x = x / scale;
    let rows: Vec<Vec<f64>> = x.rows().into_iter().map(|r| r.to_vec()).collect();
    let near = ((3.0 * perplexity) as usize).clamp(1, rows.len() - 1);
    let neighbours = nearest(&rows, near);
    let start = starting_layout(rows.len() * k, seed);

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .map_err(|e| format!("start t-SNE: {e}"))?;
    let layout = pool.install(|| {
        let mut model = bhtsne::tSNE::new(&rows);
        model
            .embedding_dim(k as u8)
            .perplexity(perplexity)
            .epochs(TSNE_STEPS)
            .stop_lying_epoch(TSNE_EARLY_STEPS)
            .momentum_switch_epoch(TSNE_EARLY_STEPS)
            // The step a large table needs to spread out in this many moves (Belkina
            // and others, 2019); the engine's own 200 below that.
            .learning_rate((rows.len() as f64 / 12.0).max(200.0))
            .initial_embedding(start)
            .barnes_hut_with_neighbors(TSNE_ANGLE, &neighbours);
        model.embedding()
    });
    if layout.iter().any(|v| !v.is_finite()) {
        return Err("t-SNE did not settle on a layout".into());
    }
    Array2::from_shape_vec((rows.len(), k), layout).map_err(|e| e.to_string())
}

/// Each row's `near` nearest others, nearest first and equal distances in row order. It
/// compares every pair, on all cores: each row's answer is its own, so the threads
/// cannot change it.
fn nearest(rows: &[Vec<f64>], near: usize) -> Vec<Vec<Neighbor<f64>>> {
    let order = |a: &Neighbor<f64>, b: &Neighbor<f64>| {
        a.distance
            .total_cmp(&b.distance)
            .then(a.index.cmp(&b.index))
    };
    rows.par_iter()
        .enumerate()
        .map(|(at, row)| {
            let mut others: Vec<Neighbor<f64>> = rows
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != at)
                .map(|(index, other)| Neighbor {
                    index,
                    distance: row
                        .iter()
                        .zip(other)
                        .map(|(a, b)| (a - b) * (a - b))
                        .sum::<f64>()
                        .sqrt(),
                })
                .collect();
            others.select_nth_unstable_by(near - 1, order);
            others.truncate(near);
            others.sort_unstable_by(order);
            others
        })
        .collect()
}

/// `count` coordinates within a ten-thousandth of the origin, from `seed` alone. This is
/// SplitMix64, written out so that no library's release can change where a seed starts.
fn starting_layout(count: usize, seed: u64) -> Vec<f64> {
    let mut state = seed;
    (0..count)
        .map(|_| {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^= z >> 31;
            // The top 53 bits as a number from 0 up to 1.
            let unit = (z >> 11) as f64 / (1u64 << 53) as f64;
            (unit - 0.5) * 2e-4
        })
        .collect()
}

/// What a t-SNE layout was made from: two files with the same id can be compared row for
/// row, and any others cannot.
fn tsne_id(table: &Table, k: usize, perplexity: f64, seed: u64) -> String {
    let mut hash = Sha256::new();
    let about = serde_json::json!([NAME, "tsne", 1, table.columns, table.widths, k, seed]);
    hash.update(about.to_string());
    hash.update(perplexity.to_le_bytes());
    for value in &table.matrix {
        hash.update(value.to_le_bytes());
    }
    hex(hash.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matrix(rows: &serde_json::Value) -> Array2<f64> {
        let rows: Vec<Vec<f64>> = serde_json::from_value(rows.clone()).unwrap();
        let shape = (rows.len(), rows[0].len());
        Array2::from_shape_vec(shape, rows.concat()).unwrap()
    }

    /// A table as [`Table::read`] gives it, of one column for each number in a row.
    fn table(matrix: Array2<f64>) -> Table {
        let columns: Vec<String> = (0..matrix.ncols()).map(|n| format!("c{n}")).collect();
        Table {
            conn: crate::scratch_duckdb::open_in_memory().unwrap(),
            widths: vec![1; columns.len()],
            columns,
            matrix,
        }
    }

    /// PCA and SVD give scikit-learn's answers, up to the sign of a component, on tables
    /// with columns of very different sizes, with fewer rows than columns, and of low
    /// rank. The answers are in the fixture, which
    /// `operators/reduce_columns/make_expected.py` writes.
    #[test]
    fn pca_and_svd_match_scikit_learn_up_to_sign() {
        let cases: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/reduce_columns/expected.json"
        ))
        .unwrap();
        let cases = cases.as_array().unwrap();
        assert_eq!(cases.len(), 3);
        for case in cases {
            let k = case["components"].as_u64().unwrap() as usize;
            let given = table(matrix(&case["rows"]));
            for method in [Method::Pca, Method::Svd] {
                let expected = &case[method.as_str()];
                let what = format!("{} {}", case["name"], method.as_str());
                let fit = Fit::make(method, &given, k).unwrap();
                let ours = fit.project(&given.matrix).unwrap();
                let theirs = matrix(&expected["scores"]);
                assert_eq!(ours.dim(), theirs.dim(), "{what}");
                for at in 0..k {
                    let (a, b) = (ours.column(at), theirs.column(at));
                    let size = b.iter().fold(0.0f64, |m, v| m.max(v.abs()));
                    let sign = if a.dot(&b) < 0.0 { -1.0 } else { 1.0 };
                    let apart = a
                        .iter()
                        .zip(&b)
                        .fold(0.0f64, |m, (a, b)| m.max((a * sign - b).abs()));
                    assert!(apart <= 1e-9 * size, "{what} {at}: {apart} of {size}");
                }
                let close = |ours: &[Exact], key: &str| {
                    let theirs: Vec<f64> = serde_json::from_value(expected[key].clone()).unwrap();
                    assert_eq!(ours.len(), theirs.len(), "{what} {key}");
                    for (a, b) in ours.iter().zip(theirs) {
                        assert!((a.0 - b).abs() <= 1e-9 * b, "{what} {key}: {} {b}", a.0);
                    }
                };
                close(&fit.singular_values, "singular_values");
                if method == Method::Pca {
                    close(&fit.share, "variance_share");
                }
            }
        }
    }

    #[test]
    fn a_components_largest_weight_is_positive_and_a_tie_goes_to_the_first() {
        for (given, settled) in [
            (vec![0.1, -0.9, 0.3], vec![-0.1, 0.9, -0.3]),
            (vec![0.1, 0.9, -0.3], vec![0.1, 0.9, -0.3]),
            // Equal but for rounding: the first decides, whichever is a hair larger.
            (
                vec![-0.5, 0.5000000000000001],
                vec![0.5, -0.5000000000000001],
            ),
            (
                vec![-0.5000000000000001, 0.5],
                vec![0.5000000000000001, -0.5],
            ),
        ] {
            let mut direction = Array1::from_vec(given);
            settle_sign(direction.view_mut());
            assert_eq!(direction.to_vec(), settled);
        }
    }

    #[test]
    fn numbers_near_the_ends_of_the_range_are_reduced_and_a_flat_table_is_refused() {
        let rows = [[1.0, 2.0], [2.0, 4.1], [3.0, 5.9], [4.0, 8.2]];
        let plain = Fit::make(Method::Pca, &table(Array2::from(rows.to_vec())), 2).unwrap();
        for size in [1e-200, 1e200] {
            let sized = Array2::from(rows.to_vec()) * size;
            let fit = Fit::make(Method::Pca, &table(sized), 2).unwrap();
            for (a, b) in fit
                .directions
                .concat()
                .iter()
                .zip(plain.directions.concat())
            {
                assert!((a.0 - b.0).abs() < 1e-12, "{size}: {a:?} {b:?}");
            }
        }
        // One column has one direction, and its component is its distance from the mean.
        let one = table(Array2::from(vec![[1.0], [2.0], [6.0]]));
        let fit = Fit::make(Method::Pca, &one, 1).unwrap();
        assert_eq!(
            fit.project(&one.matrix)
                .unwrap()
                .into_raw_vec_and_offset()
                .0,
            [-2.0, -1.0, 3.0]
        );

        // A sum past the largest number is refused, by the fit and by a row added to one.
        let edge = Array2::from_shape_fn((4, 4), |(r, _)| if r < 2 { 1e308 } else { -1e308 });
        let over = Fit::make(Method::Svd, &table(edge.clone()), 1).unwrap_err();
        assert_eq!(over, TOO_LARGE);
        let small = Fit::make(Method::Svd, &table(edge.clone() / 1e308), 1).unwrap();
        assert_eq!(small.project(&edge).unwrap_err(), TOO_LARGE);

        let flat = Fit::make(Method::Pca, &table(Array2::ones((5, 2))), 1).unwrap_err();
        assert!(flat.contains("same values"), "{flat}");
        let many = Fit::make(Method::Pca, &table(Array2::from(rows.to_vec())), 3).unwrap_err();
        assert!(many.contains("at most 2"), "{many}");
    }

    /// A fit read back is the one written, number for number, and one altered since, or
    /// made for another step, is refused saying why.
    #[test]
    fn a_fit_reads_back_exactly_and_is_refused_once_it_no_longer_fits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kept/fit.json");
        let given = table(Array2::from_shape_fn((50, 3), |(r, c)| {
            ((r * 7 + c * 3) as f64).sin() / 3.0
        }));
        assert_eq!(Fit::read(&path).unwrap(), None);
        let fit = Fit::make(Method::Pca, &given, 2).unwrap();
        fit.write(dir.path(), &path).unwrap();
        assert_eq!(Fit::read(&path).unwrap().as_ref(), Some(&fit));
        fit.describes(Method::Pca, &given, 2).unwrap();

        let mut other = table(given.matrix.clone());
        other.columns[0] = "renamed".into();
        let mut wider = table(given.matrix.clone());
        wider.widths = vec![2, 1];
        for (said, why) in [
            (fit.describes(Method::Svd, &given, 2), "method pca"),
            (fit.describes(Method::Pca, &given, 3), "components 2"),
            (fit.describes(Method::Pca, &other, 2), "columns c0, c1, c2"),
            (
                fit.describes(Method::Pca, &wider, 2),
                "list lengths [1, 1, 1]",
            ),
        ] {
            let said = said.unwrap_err();
            assert!(said.contains(why), "{said}");
        }

        let text = std::fs::read_to_string(&path).unwrap();
        for (altered, why) in [
            (
                text.replacen("\"rows\": 50", "\"rows\": 51", 1),
                "changed since",
            ),
            (text[..text.len() / 2].to_string(), "not a fit"),
            (String::new(), "not a fit"),
            (text.replacen('{', "{\n  \"extra\": 1,", 1), "not a fit"),
            (
                text.replacen("\"format\": 1", "\"format\": 2", 1),
                "format 2",
            ),
            (
                text.replacen(&format!("\"{:?}\"", fit.mean[0].0), "\"inf\"", 1),
                "is not a number",
            ),
        ] {
            assert_ne!(altered, text);
            std::fs::write(&path, altered).unwrap();
            let said = Fit::read(&path).unwrap_err();
            assert!(said.contains(why) && said.contains("delete it"), "{said}");
        }
    }

    #[test]
    fn a_fit_is_withdrawn_or_said_to_be_left_behind() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("p");
        std::fs::create_dir_all(dir.join("build")).unwrap();
        let fit = dir.join("build/fit.json");
        std::fs::write(&fit, "a fit").unwrap();
        assert_eq!(withdraw(&dir, "build/fit.json", &fit), "");
        assert!(!fit.exists());

        let outside = root.path().join("fit.json");
        std::fs::write(&outside, "kept").unwrap();
        for (path, why) in [
            (fit, "os error"),
            (dir.join("missing/fit.json"), "os error"),
            (outside.clone(), "outside the Protocol"),
            (Path::new("/").to_path_buf(), "no folder"),
        ] {
            let said = withdraw(&dir, "the_fit", &path);
            assert!(
                said.starts_with("; its new fit the_fit is left behind: ") && said.contains(why),
                "{}: {said}",
                path.display()
            );
        }
        assert!(!dir.join("missing").exists(), "removing makes no folder");
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "kept");
    }

    /// DuckDB's own words reach the step's error when it cannot write the output.
    #[test]
    fn an_output_duckdb_cannot_write_is_an_error() {
        // This table was never read from a file, so there are no input columns to write.
        let given = table(Array2::ones((3, 2)));
        let said = given.parquet(&Array2::ones((3, 1)), "id").unwrap_err();
        assert!(said.contains("arc_src"), "{said}");
    }

    /// Three groups of forty rows, far apart in six dimensions.
    fn groups() -> Array2<f64> {
        let noise = starting_layout(120 * 6, 7);
        Array2::from_shape_fn((120, 6), |(r, c)| {
            let far = if c == r % 3 { 10.0 } else { 0.0 };
            far + noise[r * 6 + c] * 5e3
        })
    }

    #[test]
    fn tsne_repeats_with_one_seed_moves_with_another_and_keeps_groups_together() {
        let x = groups();
        for k in [2, 3] {
            let once = tsne(&x, k, 10.0, 1).unwrap();
            assert_eq!(once, tsne(&x, k, 10.0, 1).unwrap(), "{k} dimensions");
            assert_ne!(once, tsne(&x, k, 10.0, 2).unwrap(), "{k} dimensions");
            // Every row's nearest other in the layout is of its own group.
            let rows: Vec<Vec<f64>> = once.rows().into_iter().map(|r| r.to_vec()).collect();
            for (at, near) in nearest(&rows, 1).iter().enumerate() {
                assert_eq!(near[0].index % 3, at % 3, "{k} dimensions, row {at}");
            }
        }
    }

    #[test]
    fn tsne_repeats_where_rows_are_equal() {
        // Ten copies of each of six rows: every distance is a tie, at 0 or between copies.
        let x = Array2::from_shape_fn((60, 2), |(r, c)| ((r % 6) * (c + 1)) as f64);
        let near = nearest(
            &x.rows().into_iter().map(|r| r.to_vec()).collect::<Vec<_>>(),
            12,
        );
        let first: Vec<usize> = near[0].iter().map(|n| n.index).collect();
        assert_eq!(first, [6, 12, 18, 24, 30, 36, 42, 48, 54, 1, 7, 13]);
        assert_eq!(tsne(&x, 2, 5.0, 0).unwrap(), tsne(&x, 2, 5.0, 0).unwrap());
        // Rows with nothing to tell them apart still get a place each.
        assert!(tsne(&Array2::ones((10, 2)), 2, 3.0, 0).is_ok());
    }

    #[test]
    fn a_tsne_id_changes_with_anything_the_layout_was_made_from() {
        let x = groups();
        let id =
            |x: &Array2<f64>, k, perplexity, seed| tsne_id(&table(x.clone()), k, perplexity, seed);
        let first = id(&x, 2, 10.0, 1);
        assert_eq!(first.len(), 64);
        assert_eq!(first, id(&x, 2, 10.0, 1));
        let mut moved = x.clone();
        moved[[119, 5]] += 1e-9;
        let mut renamed = table(x.clone());
        renamed.columns[5] = "renamed".into();
        for other in [
            id(&x, 3, 10.0, 1),
            id(&x, 2, 10.5, 1),
            id(&x, 2, 10.0, 2),
            id(&moved, 2, 10.0, 1),
            tsne_id(&renamed, 2, 10.0, 1),
        ] {
            assert_ne!(other, first);
        }
    }

    #[test]
    fn perplexity_is_held_to_a_third_of_the_other_rows() {
        assert_eq!(perplexity_for(None, 1000), Ok(30.0));
        assert_eq!(perplexity_for(None, 31), Ok(10.0));
        assert_eq!(perplexity_for(Some(10.0), 31), Ok(10.0));
        let said = perplexity_for(Some(10.5), 31).unwrap_err();
        assert!(said.contains("at most 10.0"), "{said}");
        let said = perplexity_for(Some(6.7), 21).unwrap_err();
        assert!(said.contains("at most 6.6"), "{said}");
        assert!(perplexity_for(None, 3).unwrap_err().contains("4 or more"));
    }

    #[test]
    fn numeric_types_are_told_from_the_rest() {
        for one in ["DOUBLE", "INTEGER", "DECIMAL(18,3)", "UHUGEINT"] {
            assert_eq!(numeric(one), Some(false), "{one}");
        }
        for list in ["FLOAT[]", "FLOAT[384]", "DECIMAL(4,1)[]"] {
            assert_eq!(numeric(list), Some(true), "{list}");
        }
        for other in [
            "VARCHAR",
            "BOOLEAN",
            "DATE",
            "DOUBLE[][]",
            "STRUCT(a DOUBLE)",
            "STRUCT(a DOUBLE)[]",
        ] {
            assert_eq!(numeric(other), None, "{other}");
        }
    }

    #[test]
    fn a_column_the_step_would_add_is_known_by_name() {
        for name in [
            "component_1",
            "Component_2",
            "component_fit_id",
            "__ARC_ROW",
        ] {
            assert!(adds(name, 2), "{name}");
        }
        for name in [
            "component_3",
            "component_0",
            "component_01",
            "component",
            "a",
        ] {
            assert!(!adds(name, 2), "{name}");
        }
    }
}
