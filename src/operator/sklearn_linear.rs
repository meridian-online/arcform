//! `sklearn_linear@1` (model): train a softmax regression or a linear SVM on a table with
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
use super::packaged_script::{materialize_frozen_script, uv_run_args};
use super::process::{OutputMode, run_process};
use super::{OpAssets, OpContext, Operator, sql_string_literal};
use crate::asset_kind::AssetKind;
use crate::contract::quote_ident;
use crate::engine::{AnswerDir, StepOutput};
use crate::error::{Error, Result};

const NAME: &str = "sklearn_linear";
const LIBRARY: &str = "scikit-learn";

pub(super) const ALGORITHMS: [&str; 2] = ["softmax_regression", "linear_svm"];

/// The script, pinned into the binary. `@1` == these exact bytes.
const SCRIPT: &str = include_str!("../../operators/sklearn_linear/sklearn_linear.py");

/// The script cache directory `materialize_frozen_script` builds for this operator.
#[cfg(test)]
pub(super) const CACHE_DIR: &str = "arcform-op-sklearn_linear-1.0.0";

pub(super) struct SklearnLinear;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct SklearnLinearConfig {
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

impl SklearnLinearConfig {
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
    /// parameters, and its schema when there is none.
    fn model_sql(&self, params: &Path) -> String {
        let schema = split_table_ref(&self.model).0.map_or(String::new(), |s| {
            format!("CREATE SCHEMA IF NOT EXISTS {};\n", quote_ident(s))
        });
        let names: Vec<String> = self
            .features
            .iter()
            .map(|f| sql_string_literal(f))
            .collect();
        format!(
            "{schema}CREATE OR REPLACE TABLE {} AS\n\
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
        let names: Vec<String> = self
            .features
            .iter()
            .map(|f| sql_string_literal(f))
            .collect();
        let bad: Option<String> = conn
            .query_row(
                &format!(
                    "SELECT [{}][list_position([{}], false)] FROM {source}",
                    names.join(", "),
                    finite.join(", ")
                ),
                [],
                |r| r.get(0),
            )
            .map_err(failed)?;
        match bad {
            Some(feature) => Err(failed(format!(
                "feature `{feature}` holds a NaN or infinite value; replace it or filter it out in \
                 a SQL step first"
            ))),
            None => Ok(()),
        }
    }

    fn write_model(&self, conn: &duckdb::Connection, params: &Path) -> Result<()> {
        conn.execute_batch(&self.model_sql(params))
            .map_err(|e| failed(format!("write `model: {}`: {e}", self.model)))
    }
}

/// A temporary folder only this user can open: the rows in it are the Protocol's data.
fn private_folder() -> Result<AnswerDir> {
    let Some(folder) = AnswerDir::new() else {
        return Err(failed("could not create a private temporary directory"));
    };
    #[cfg(unix)]
    let folder = std::fs::set_permissions(
        folder.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .map(|()| folder)
    .map_err(failed)?;
    Ok(folder)
}

fn path_literal(path: &Path) -> String {
    sql_string_literal(&path.display().to_string())
}

/// The argv `run` hands `uv`: the frozen script, the rows it reads and the parameters it
/// writes.
fn invocation(cfg: &SklearnLinearConfig, rows: &Path, params: &Path) -> Result<Vec<String>> {
    materialize_frozen_script(NAME, "1.0.0", SCRIPT).map(|script| {
        uv_run_args(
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
        )
    })
}

impl Operator for SklearnLinear {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = SklearnLinearConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.table, AssetKind::Table);
        assets.record_produces(cfg.model, AssetKind::Table);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = SklearnLinearConfig::parse(with)?;
        let work = private_folder()?;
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
        let output = run_process("uv", &args, ctx, OutputMode::Inherit, NAME)?;

        cfg.write_model(&open()?, &params).map(|()| output)
    }
}

/// What a step from `with` acts on for each of its keys, for the catalogue's tests.
#[cfg(test)]
pub(super) fn plan(with: &Value) -> Result<serde_json::Value> {
    let cfg = SklearnLinearConfig::parse(with)?;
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

    fn parse(yaml: &str) -> Result<SklearnLinearConfig> {
        SklearnLinearConfig::parse(&serde_yaml::from_str(yaml).unwrap())
    }

    #[test]
    fn a_step_that_cannot_train_is_refused_at_load() {
        for (from, to, says) in [
            ("table: t", "table: a.b.t", "`table` must be"),
            ("model: m", "model: a.b.m", "`model` must be"),
            ("model: m", "model: main.T", "different table"),
            (
                "target_column: y",
                "target_column: ''",
                "`target_column` must be",
            ),
            ("[a, b]", "[a, '']", "`features` must be"),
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
        cfg.write_model(&conn, &params).unwrap();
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
        let elsewhere = parse(&format!("{WITH}model: models.m")).unwrap();
        elsewhere.write_model(&conn, &params).unwrap();
        assert_eq!(text("SELECT DISTINCT target FROM models.m"), ["y"]);
        let err = cfg.write_model(&conn, &dir.path().join("none.parquet"));
        let err = err.unwrap_err().to_string();
        assert!(err.contains("write `model: m`"), "{err}");
    }

    /// Rows that cannot be read are an error, never a count of none or a clean bill.
    #[test]
    fn rows_that_cannot_be_read_are_not_checked_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let cfg = parse(&format!("{WITH}model: m")).unwrap();
        let rows = dir.path().join("rows.parquet");
        let err = cfg.check_rows(&conn, &rows).unwrap_err();
        assert!(matches!(err, Error::StepFailed { code: 1, .. }), "{err}");
        assert!(!err.to_string().contains("at least two classes"), "{err}");

        conn.execute_batch(&format!(
            "COPY (SELECT unnest(['p', 'q']) AS class) TO {} (FORMAT parquet)",
            path_literal(&rows)
        ))
        .unwrap();
        let err = cfg.check_rows(&conn, &rows).unwrap_err().to_string();
        assert!(err.contains("x1"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn the_rows_go_in_a_folder_no_other_user_can_open() {
        use std::os::unix::fs::PermissionsExt;
        let folder = private_folder().unwrap();
        let mode = std::fs::metadata(folder.path()).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o700);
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
            let err = SklearnLinear.run(&with, &ctx).err().unwrap().to_string();
            assert!(err.contains(says), "{rows}: {err}");
            let was: String = crate::scratch_duckdb::open(&db)
                .unwrap()
                .query_row("SELECT was FROM m", [], |r| r.get(0))
                .unwrap();
            assert_eq!(was, "kept");
        }
        // A feature the table lacks is not read from the rows file's own column names.
        let with = serde_yaml::from_str(&format!("{WITH}model: m").replace("[a, b]", "[a, x1]"));
        let err = SklearnLinear
            .run(&with.unwrap(), &ctx)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("x1"), "{err}");
    }
}
