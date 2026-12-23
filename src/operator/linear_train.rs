//! `linear_train@1` (model): train a softmax regression or a linear SVM on a table with
//! scikit-learn, and write the model as the table `train-linear-model` writes, so
//! `apply-model` scores it and `model_store@1` keeps it.
//!
//! It runs Python under `uv` because no DuckDB extension that trains either runs on every
//! machine arc does, and training one in DuckDB SQL is too slow. The script never opens
//! the Protocol's database: arc hands it the complete rows as a Parquet file in a private
//! temporary folder and reads the parameters back from another.

use std::path::Path;

use serde::Deserialize;
use serde_yaml::Value;

use super::column_transform::{
    quote_table_ref, split_table_ref, validate_column_name, validate_distinct_tables,
    validate_table_ref,
};
use super::{OpAssets, OpContext, Operator, OutputMode, sql_string_literal};
use crate::asset_kind::AssetKind;
use crate::contract::quote_ident;
use crate::engine::{AnswerDir, StepOutput};
use crate::error::{Error, Result};

const NAME: &str = "linear_train";
const LIBRARY: &str = "scikit-learn";

pub(super) const ALGORITHMS: [&str; 2] = ["softmax_regression", "linear_svm"];

/// The script, pinned into the binary. `@1` == these exact bytes.
const SCRIPT: &str = include_str!("../../operators/linear_train/linear_train.py");

/// The script cache directory `materialize_frozen_script` builds for this operator.
#[cfg(test)]
pub(super) const CACHE_DIR: &str = "arcform-op-linear_train-1.0.0";

pub(super) struct LinearTrain;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct LinearTrainConfig {
    /// The table learned from (a `reads` asset).
    table: String,
    target_column: String,
    features: Vec<String>,
    algorithm: String,
    #[serde(default = "default_regularisation")]
    regularisation: f64,
    /// The model table (a `produces` asset).
    model: String,
}

fn default_regularisation() -> f64 {
    1.0
}

fn failed(why: impl std::fmt::Display) -> Error {
    Error::StepFailed {
        step: String::new(),
        code: 1,
        stderr: format!("{NAME}: {why}"),
    }
}

impl LinearTrainConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        let refuse = |why: String| Err(Error::ManifestValidation(format!("{NAME}: {why}")));
        let cfg: Self = match serde_yaml::from_value(with.clone()) {
            Ok(cfg) => cfg,
            Err(e) => return refuse(format!("invalid `with:` config: {e}")),
        };
        validate_table_ref(NAME, "table", &cfg.table)?;
        validate_table_ref(NAME, "model", &cfg.model)?;
        validate_distinct_tables(NAME, &cfg.table, &cfg.model)?;
        validate_column_name(NAME, "target_column", &cfg.target_column)?;
        if cfg.features.is_empty() {
            return refuse("`features` names no column".to_string());
        }
        let mut seen = std::collections::HashSet::new();
        for feature in &cfg.features {
            validate_column_name(NAME, "features", feature)?;
            if feature.to_lowercase() == cfg.target_column.to_lowercase() {
                return refuse(format!("feature `{feature}` is the target column"));
            }
            if !seen.insert(feature.to_lowercase()) {
                return refuse(format!("feature `{feature}` is named more than once"));
            }
        }
        if !ALGORITHMS.contains(&cfg.algorithm.as_str()) {
            return refuse(format!(
                "`algorithm` is `{}`; it is one of {}",
                cfg.algorithm,
                ALGORITHMS.join(", ")
            ));
        }
        if !(cfg.regularisation.is_finite() && cfg.regularisation > 0.0) {
            return refuse(format!(
                "`regularisation` is {}; it must be a number above 0",
                cfg.regularisation
            ));
        }
        Ok(cfg)
    }

    /// Writes the rows with a target and every feature to `rows`. Each column is read
    /// through the table's alias, so a missing one is an error and never another output
    /// column of the same name.
    fn rows_sql(&self, rows: &Path) -> String {
        let column = |name: &str| format!("__arc_t.{}", quote_ident(name));
        let target = column(&self.target_column);
        let mut selected = vec![format!("CAST({target} AS VARCHAR) AS class")];
        let mut present = vec![format!("{target} IS NOT NULL")];
        for (i, feature) in self.features.iter().enumerate() {
            let feature = column(feature);
            selected.push(format!("CAST({feature} AS DOUBLE) AS x{}", i + 1));
            present.push(format!("{feature} IS NOT NULL"));
        }
        format!(
            "COPY (SELECT {} FROM {} AS __arc_t WHERE {}) TO {} (FORMAT parquet)",
            selected.join(", "),
            quote_table_ref(&self.table),
            present.join(" AND "),
            path_literal(rows),
        )
    }

    /// Writes the model table, in `train-linear-model`'s layout, from the script's
    /// parameters.
    fn model_sql(&self, params: &Path) -> String {
        let names: Vec<String> = self
            .features
            .iter()
            .map(|f| sql_string_literal(f))
            .collect();
        format!(
            "CREATE OR REPLACE TABLE {} AS\n\
             SELECT {} AS algorithm, {} AS target,\n  \
               (SELECT any_value(typeof(__arc_t.{})) FROM {} AS __arc_t) AS target_type,\n  \
               class, [{}][nullif(position, 0)] AS feature,\n  \
               CASE WHEN position = 0 THEN 'intercept' ELSE 'coefficient' END AS parameter,\n  \
               value, '{LIBRARY}' AS library, library_version\n\
             FROM read_parquet({})\n\
             ORDER BY class, position",
            quote_table_ref(&self.model),
            sql_string_literal(&self.algorithm),
            sql_string_literal(&self.target_column),
            quote_ident(&self.target_column),
            quote_table_ref(&self.table),
            names.join(", "),
            path_literal(params),
        )
    }

    /// Refuses rows no model can be trained on.
    fn check_rows(&self, conn: &duckdb::Connection, rows: &Path) -> Result<()> {
        let source = format!("read_parquet({})", path_literal(rows));
        let classes: i64 = conn
            .query_row(
                &format!("SELECT count(DISTINCT class) FROM {source}"),
                [],
                |r| r.get(0),
            )
            .map_err(failed)?;
        if classes < 2 {
            return Err(failed(format!(
                "{} needs at least two classes, and `{}` holds {classes} in the rows of `{}` with \
                 no value missing",
                self.algorithm, self.target_column, self.table
            )));
        }
        let finite: Vec<String> = (1..=self.features.len())
            .map(|i| format!("coalesce(bool_and(isfinite(x{i})), true)"))
            .collect();
        let bad: Option<i64> = conn
            .query_row(
                &format!(
                    "SELECT list_position([{}], false) FROM {source}",
                    finite.join(", ")
                ),
                [],
                |r| r.get(0),
            )
            .map_err(failed)?;
        match bad.and_then(|at| self.features.get(usize::try_from(at).ok()?.checked_sub(1)?)) {
            Some(feature) => Err(failed(format!(
                "feature `{feature}` holds a NaN or infinite value; replace it or filter it out in \
                 a SQL step first"
            ))),
            None => Ok(()),
        }
    }
}

fn path_literal(path: &Path) -> String {
    sql_string_literal(&path.display().to_string())
}

/// The argv `run` hands `uv`: the frozen script, the rows it reads and the parameters it
/// writes.
fn invocation(cfg: &LinearTrainConfig, rows: &Path, params: &Path) -> Result<Vec<String>> {
    let script = super::materialize_frozen_script(NAME, "1.0.0", SCRIPT)?;
    Ok(super::uv_run_args(
        &script.to_string_lossy(),
        &[
            "--rows".to_string(),
            rows.display().to_string(),
            "--algorithm".to_string(),
            cfg.algorithm.clone(),
            "--regularisation".to_string(),
            cfg.regularisation.to_string(),
            "--out".to_string(),
            params.display().to_string(),
        ],
    ))
}

impl Operator for LinearTrain {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = LinearTrainConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.table, AssetKind::Table);
        assets.record_produces(cfg.model, AssetKind::Table);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = LinearTrainConfig::parse(with)?;
        let private = |source| Error::StepExecution {
            step: NAME.to_string(),
            source,
        };
        let work = AnswerDir::new().ok_or_else(|| {
            private(std::io::Error::other(
                "could not create a private temporary directory",
            ))
        })?;
        // The rows are the Protocol's data: no other user of the machine reads them.
        #[cfg(unix)]
        std::fs::set_permissions(
            work.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .map_err(private)?;
        let rows = work.path().join("rows.parquet");
        let params = work.path().join("params.parquet");
        let args = invocation(&cfg, &rows, &params)?;

        let open = || {
            crate::scratch_duckdb::open(ctx.db_path)
                .map_err(|e| failed(format!("open db {}: {e}", ctx.db_path.display())))
        };
        {
            let conn = open()?;
            conn.execute_batch(&cfg.rows_sql(&rows))
                .map_err(|e| failed(format!("read `table: {}`: {e}", cfg.table)))?;
            cfg.check_rows(&conn, &rows)?;
        }
        // The database is closed while the model trains, which can take minutes.
        let output = super::run_process("uv", &args, ctx, OutputMode::Inherit, NAME)?;

        let conn = open()?;
        if let (Some(schema), _) = split_table_ref(&cfg.model) {
            conn.execute_batch(&format!(
                "CREATE SCHEMA IF NOT EXISTS {}",
                quote_ident(schema)
            ))
            .map_err(|e| failed(format!("create schema `{schema}`: {e}")))?;
        }
        conn.execute_batch(&cfg.model_sql(&params))
            .map_err(|e| failed(format!("write `model: {}`: {e}", cfg.model)))?;
        Ok(output)
    }
}

/// What a step from `with` acts on for each of its keys, for the catalogue's tests.
#[cfg(test)]
pub(super) fn plan(with: &Value) -> Result<serde_json::Value> {
    let cfg = LinearTrainConfig::parse(with)?;
    let (rows, params) = (Path::new("rows.parquet"), Path::new("params.parquet"));
    Ok(serde_json::json!({
        "rows": cfg.rows_sql(rows),
        "argv": invocation(&cfg, rows, params)?,
        "model": cfg.model_sql(params),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const WITH: &str = "table: t\ntarget_column: y\nfeatures: [a, b]\nalgorithm: linear_svm\n";

    fn parse(yaml: &str) -> Result<LinearTrainConfig> {
        LinearTrainConfig::parse(&serde_yaml::from_str(yaml).unwrap())
    }

    #[test]
    fn a_step_that_cannot_train_is_refused_at_load() {
        for (from, to, says) in [
            ("model: m", "model: main.T", "different table"),
            ("[a, b]", "[]", "names no column"),
            ("[a, b]", "[a, A]", "named more than once"),
            ("[a, b]", "[a, Y]", "is the target column"),
            ("linear_svm", "naive_bayes", "softmax_regression"),
            ("model: m", "model: m\nregularisation: 0", "above 0"),
            ("model: m", "model: m\nregularisation: .nan", "above 0"),
        ] {
            let with = format!("{WITH}model: m");
            parse(&with).unwrap();
            let err = parse(&with.replacen(from, to, 1)).unwrap_err().to_string();
            assert!(err.contains(says), "{to}: {err}");
        }
    }

    /// The model table is `train-linear-model`'s, column for column, from the parameters
    /// the script writes.
    #[test]
    fn the_parameters_become_a_model_table() {
        let dir = tempfile::tempdir().unwrap();
        let params = dir.path().join("params.parquet");
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE t AS SELECT 7::SMALLINT AS y, 1 AS a, 2 AS b;
             COPY (SELECT * FROM (VALUES ('7', 2::BIGINT, 0.5::DOUBLE, '1.0'), ('7', 0, -3, '1.0'),
                   ('7', 1, 2, '1.0')) v(class, position, value, library_version))
             TO {} (FORMAT parquet);",
            path_literal(&params)
        ))
        .unwrap();
        let cfg = parse(&format!("{WITH}model: m")).unwrap();
        conn.execute_batch(&cfg.model_sql(&params)).unwrap();
        let text = |sql: &str| -> Vec<String> {
            let mut statement = conn.prepare(sql).unwrap();
            let rows = statement.query_map([], |r| r.get(0)).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        assert_eq!(
            text("SELECT column_name || ' ' || column_type FROM (DESCRIBE m)"),
            [
                "algorithm VARCHAR",
                "target VARCHAR",
                "target_type VARCHAR",
                "class VARCHAR",
                "feature VARCHAR",
                "parameter VARCHAR",
                "value DOUBLE",
                "library VARCHAR",
                "library_version VARCHAR",
            ]
        );
        assert_eq!(
            text(
                "SELECT concat_ws(' ', algorithm, target, target_type, class, coalesce(feature, '-'), parameter, value, library, library_version) FROM m"
            ),
            [
                "linear_svm y SMALLINT 7 - intercept -3.0 scikit-learn 1.0",
                "linear_svm y SMALLINT 7 a coefficient 2.0 scikit-learn 1.0",
                "linear_svm y SMALLINT 7 b coefficient 0.5 scikit-learn 1.0",
            ]
        );
    }

    /// Each refusal comes before `uv` starts, so this needs none, and leaves an earlier
    /// model as it was.
    #[test]
    fn rows_no_model_can_learn_from_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("w.duckdb");
        let env = std::collections::HashMap::new();
        let mut ctx = crate::operator::tests::test_ctx(dir.path(), &env);
        ctx.db_path = &db;
        for (rows, says) in [
            ("('p', 1, 1), ('q', 2, NULL)", "holds 1 in the rows"),
            ("(NULL, 1, 1)", "holds 0 in the rows"),
            ("('p', 1, 1), ('q', 2, 'nan')", "feature `b` holds a NaN"),
            ("('p', '-inf', 1), ('q', 2, 1)", "feature `a` holds a NaN"),
        ] {
            crate::scratch_duckdb::open(&db)
                .unwrap()
                .execute_batch(&format!(
                    "CREATE OR REPLACE TABLE m AS SELECT 'kept' AS was;
                     CREATE OR REPLACE TABLE t (y VARCHAR, a DOUBLE, b DOUBLE);
                     INSERT INTO t VALUES {rows};"
                ))
                .unwrap();
            let with = serde_yaml::from_str(&format!("{WITH}model: m")).unwrap();
            let err = LinearTrain.run(&with, &ctx).err().unwrap().to_string();
            assert!(err.contains(says), "{rows}: {err}");
            let was: String = crate::scratch_duckdb::open(&db)
                .unwrap()
                .query_row("SELECT was FROM m", [], |r| r.get(0))
                .unwrap();
            assert_eq!(was, "kept");
        }
        // A feature the table lacks is not read from the rows file's own column names.
        let with = serde_yaml::from_str(&format!("{WITH}model: m").replace("[a, b]", "[a, x1]"));
        let err = LinearTrain
            .run(&with.unwrap(), &ctx)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("x1"), "{err}");
    }
}
