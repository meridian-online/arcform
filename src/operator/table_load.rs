//! What the file-reading operators (`statistics_read@1`, `pdf_read@1`, `evtx_read@1`)
//! share: loading the rows a Rust reader gives into tables of the pipeline's database,
//! each replaced whole, and all of a step's tables in one transaction.

#![cfg_attr(not(feature = "file-readers"), allow(dead_code))]

use std::path::Path;

use duckdb::types::Value;
use serde::Deserialize;

use super::column_transform::{quote_table_ref, split_table_ref, validate_table_ref};
use crate::contract::quote_ident;
use crate::error::{Error, Result};

/// What a step does with a part of its file that cannot be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OnError {
    #[default]
    Fail,
    Skip,
}

impl OnError {
    #[cfg(test)]
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Fail => "fail",
            Self::Skip => "skip",
        }
    }
}

/// One column: its name, and the DuckDB type its values are loaded as.
pub(crate) struct Column {
    pub(crate) name: String,
    pub(crate) sql_type: &'static str,
}

impl Column {
    pub(crate) fn new(name: impl Into<String>, sql_type: &'static str) -> Self {
        Column {
            name: name.into(),
            sql_type,
        }
    }
}

/// An error of the step running operator `op`, whose name the runner fills in.
pub(crate) fn failed(op: &str, message: impl std::fmt::Display) -> Error {
    Error::StepFailed {
        step: String::new(),
        code: 1,
        stderr: format!("{op}: {message}"),
    }
}

/// Run `read` on the file at `path`, turning a panic into an error: the readers of these
/// formats panic on some damaged files, which must fail the step and not the run.
#[cfg(feature = "file-readers")]
pub(crate) fn no_panic<T>(op: &str, path: &Path, read: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)).unwrap_or_else(|panic| {
        let what = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or("the reader stopped");
        Err(failed(
            op,
            format!(
                "read {}: the file is damaged or unsupported: {what}",
                path.display()
            ),
        ))
    })
}

/// What went wrong, from an error [`failed`] or [`no_panic`] made for `op`, to say as part
/// of a longer message.
#[cfg(feature = "file-readers")]
pub(crate) fn cause(op: &str, error: Error) -> String {
    match error {
        Error::StepFailed { stderr, .. } => match stderr.strip_prefix(&format!("{op}: ")) {
            Some(cause) => cause.to_string(),
            None => stderr,
        },
        other => other.to_string(),
    }
}

/// The output of a step that has only `notes` to report.
#[cfg(feature = "file-readers")]
pub(crate) fn step_output(notes: String) -> crate::engine::StepOutput {
    crate::engine::StepOutput {
        stdout: None,
        stderr: notes,
        report: None,
        child_run: None,
    }
}

/// Check, when a manifest loads, the `path` and `output` each of the operators takes.
pub(crate) fn validate(op: &str, path: &str, output: &str) -> Result<()> {
    if path.trim().is_empty() {
        return Err(Error::ManifestValidation(format!(
            "{op}: `path` must name a file"
        )));
    }
    validate_table_ref(op, "output", output)
}

/// Give each name after the first that differs from an earlier one only in case, or not
/// at all, a number: DuckDB folds the case of a column's name, and these files need not.
/// Returns the renames as `(was, now)`.
pub(crate) fn number_repeated_names(columns: &mut [Column]) -> Vec<(String, String)> {
    let mut taken: std::collections::HashSet<String> =
        columns.iter().map(|c| c.name.to_lowercase()).collect();
    let mut seen = std::collections::HashSet::new();
    let mut renames = Vec::new();
    for column in columns {
        if seen.insert(column.name.to_lowercase()) {
            continue;
        }
        let name = (2..)
            .map(|n| format!("{}_{n}", column.name))
            .find(|name| !taken.contains(&name.to_lowercase()))
            .expect("some number is free");
        taken.insert(name.to_lowercase());
        seen.insert(name.to_lowercase());
        renames.push((std::mem::replace(&mut column.name, name.clone()), name));
    }
    renames
}

/// The tables a step loads, in a transaction that [`Loader::finish`] commits. Dropped
/// before that, it leaves the database as it was.
pub(crate) struct Loader {
    op: &'static str,
    conn: duckdb::Connection,
    next_stage: std::cell::Cell<usize>,
}

/// One staged table inside a [`Loader`] transaction, backed by its own temporary table
/// and appender so a multi-table step can stream rows into several destinations at once.
pub(crate) struct StagedTable<'a> {
    op: &'static str,
    conn: &'a duckdb::Connection,
    output: String,
    temp_name: String,
    appender: duckdb::Appender<'a>,
    rows: usize,
}

impl StagedTable<'_> {
    pub(crate) fn push(&mut self, row: Vec<Value>) -> Result<()> {
        self.rows += 1;
        self.appender
            .append_row(duckdb::appender_params_from_iter(row))
            .map_err(|e| {
                failed(
                    self.op,
                    format!("row {} of '{}': {e}", self.rows, self.output),
                )
            })
    }

    pub(crate) fn commit(mut self) -> Result<usize> {
        let err = |e: duckdb::Error| failed(self.op, format!("write table '{}': {e}", self.output));
        self.appender.flush().map_err(err)?;
        drop(self.appender);
        if let (Some(schema), _) = split_table_ref(&self.output) {
            self.conn
                .execute_batch(&format!(
                    "CREATE SCHEMA IF NOT EXISTS {};",
                    quote_ident(schema)
                ))
                .map_err(err)?;
        }
        self.conn
            .execute_batch(&format!(
                "CREATE OR REPLACE TABLE {} AS SELECT * FROM temp.{};\n\
                 DROP TABLE temp.{};",
                quote_table_ref(&self.output),
                self.temp_name,
                self.temp_name,
            ))
            .map_err(err)?;
        Ok(self.rows)
    }
}

impl Loader {
    pub(crate) fn open(op: &'static str, db_path: &Path) -> Result<Self> {
        let conn = crate::scratch_duckdb::open(db_path)
            .map_err(|e| failed(op, format!("open db {}: {e}", db_path.display())))?;
        conn.execute_batch("BEGIN TRANSACTION;")
            .map_err(|e| failed(op, format!("begin transaction: {e}")))?;
        Ok(Loader {
            op,
            conn,
            next_stage: std::cell::Cell::new(0),
        })
    }

    /// Open a temporary staging table and appender targeting `output` within this
    /// transaction. Call [`StagedTable::commit`] to replace `output` once all rows are
    /// appended.
    pub(crate) fn stage(&self, output: &str, columns: &[Column]) -> Result<StagedTable<'_>> {
        let err = |e: duckdb::Error| failed(self.op, format!("write table '{output}': {e}"));
        let stage_id = self.next_stage.get();
        self.next_stage.set(stage_id + 1);
        let temp_name = format!("__arc_load_{stage_id}");
        let definitions: Vec<String> = columns
            .iter()
            .map(|c| format!("{} {}", quote_ident(&c.name), c.sql_type))
            .collect();
        // Loaded beside the output and then copied, since an appender cannot name a
        // table by the reference a step gives.
        self.conn
            .execute_batch(&format!(
                "CREATE OR REPLACE TEMP TABLE {temp_name} ({});",
                definitions.join(", ")
            ))
            .map_err(err)?;
        let appender = self
            .conn
            .appender_to_catalog_and_db(&temp_name, "temp", "main")
            .map_err(err)?;
        Ok(StagedTable {
            op: self.op,
            conn: &self.conn,
            output: output.to_string(),
            temp_name,
            appender,
            rows: 0,
        })
    }

    /// Replace the table `output` with `columns` and the rows `fill` appends, in the
    /// order it appends them. Returns how many there are.
    pub(crate) fn table(
        &self,
        output: &str,
        columns: &[Column],
        fill: impl FnOnce(&mut dyn FnMut(Vec<Value>) -> Result<()>) -> Result<()>,
    ) -> Result<usize> {
        let mut staged = self.stage(output, columns)?;
        fill(&mut |row| staged.push(row))?;
        staged.commit()
    }

    pub(crate) fn finish(self) -> Result<()> {
        self.conn
            .execute_batch("COMMIT;")
            .map_err(|e| failed(self.op, format!("commit: {e}")))
    }
}

/// `value` as text, or NULL.
pub(crate) fn text(value: Option<impl Into<String>>) -> Value {
    value.map_or(Value::Null, |v| Value::Text(v.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_that_repeats_in_any_case_is_numbered_past_the_names_in_use() {
        let mut columns: Vec<Column> = ["Age", "age", "age_2", "AGE", "id"]
            .into_iter()
            .map(|n| Column::new(n, "DOUBLE"))
            .collect();
        let renames = number_repeated_names(&mut columns);
        let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["Age", "age_3", "age_2", "AGE_4", "id"]);
        assert_eq!(renames.len(), 2, "{renames:?}");
    }

    #[cfg(feature = "file-readers")]
    #[test]
    fn a_cause_is_the_message_without_the_operator_or_the_step() {
        assert_eq!(cause("probe", failed("probe", "no font")), "no font");
        assert_eq!(cause("probe", failed("other", "no font")), "other: no font");
        let other = Error::ManifestValidation("no path".to_string());
        assert!(cause("probe", other).contains("no path"));
    }

    #[test]
    fn a_load_that_fails_leaves_the_earlier_table() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("w.duckdb");
        let columns = [Column::new("n", "BIGINT")];
        let loader = Loader::open("probe", &db).unwrap();
        loader
            .table("s.t", &columns, |push| push(vec![Value::BigInt(1)]))
            .unwrap();
        loader.finish().unwrap();

        let loader = Loader::open("probe", &db).unwrap();
        loader
            .table("s.t", &columns, |push| {
                push(vec![Value::BigInt(2)])?;
                Err(failed("probe", "stopped"))
            })
            .unwrap_err();
        drop(loader);

        let conn = crate::scratch_duckdb::open(&db).unwrap();
        let n: i64 = conn
            .query_row("SELECT n FROM s.t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn staged_table_error_names_the_operator_and_destination_table() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("w.duckdb");
        let conn = crate::scratch_duckdb::open(&db).unwrap();
        conn.execute_batch("CREATE VIEW blocked AS SELECT 1 AS n;")
            .unwrap();
        drop(conn);

        let columns = [Column::new("n", "BIGINT")];
        let loader = Loader::open("probe", &db).unwrap();
        let mut staged = loader.stage("blocked", &columns).unwrap();
        staged.push(vec![Value::BigInt(1)]).unwrap();
        let err = staged.commit().unwrap_err().to_string();
        assert!(
            err.contains("probe: write table 'blocked'"),
            "unexpected error: {err}"
        );
    }
}
