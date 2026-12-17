//! Shared DuckDB table-column rewrite helper for local Rust column operators
//! (`convert_charset@1`, `encrypt_column@1`).
//!
//! Keeps untouched columns inside DuckDB so complex types (`STRUCT`, `LIST`, `MAP`,
//! `DECIMAL`, `TIMESTAMP`, `UUID`, `ENUM`, etc.) pass through without lossy Rust
//! conversion, preserves exact row and column order, and wraps the rewrite in a
//! single transaction so a per-row failure rolls back cleanly.

use std::path::Path;

use crate::contract::quote_ident;
use crate::error::{Error, Result};

const CHUNK_SIZE: i64 = 16_384;

/// DuckDB source column type accepted by column-transform operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceColumnType {
    Varchar,
    Blob,
}

/// DuckDB target column type written by column-transform operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetColumnType {
    Varchar,
    Blob,
}

impl TargetColumnType {
    fn sql_name(self) -> &'static str {
        match self {
            Self::Varchar => "VARCHAR",
            Self::Blob => "BLOB",
        }
    }
}

/// One cell read from the source column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SourceValue {
    Varchar(Option<String>),
    Blob(Option<Vec<u8>>),
}

/// One cell written to the output column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TargetValue {
    Varchar(Option<String>),
    Blob(Option<Vec<u8>>),
}

/// Validate a table reference (`table` or `schema.table`) at manifest load.
pub(crate) fn validate_table_ref(op: &str, field: &str, raw: &str) -> Result<()> {
    if raw.is_empty() || raw.trim() != raw {
        return Err(Error::ManifestValidation(format!(
            "{op}: `{field}` must be a non-empty table name without leading or trailing whitespace"
        )));
    }
    if raw.bytes().any(|b| b == 0 || b < 0x20) {
        return Err(Error::ManifestValidation(format!(
            "{op}: `{field}` contains invalid control characters"
        )));
    }
    let parts: Vec<&str> = raw.split('.').collect();
    if parts.len() > 2 || parts.iter().any(|p| p.is_empty() || p.trim() != *p) {
        return Err(Error::ManifestValidation(format!(
            "{op}: `{field}` must be `table` or `schema.table`, got '{raw}'"
        )));
    }
    Ok(())
}

/// Validate a column identifier at manifest load.
pub(crate) fn validate_column_name(op: &str, field: &str, raw: &str) -> Result<()> {
    if raw.is_empty() || raw.trim().is_empty() {
        return Err(Error::ManifestValidation(format!(
            "{op}: `{field}` must be a non-empty column name"
        )));
    }
    if raw.bytes().any(|b| b == 0 || b < 0x20) {
        return Err(Error::ManifestValidation(format!(
            "{op}: `{field}` contains invalid control characters"
        )));
    }
    Ok(())
}

/// Split `table` or `schema.table` into `(schema, table)`.
pub(crate) fn split_table_ref(raw: &str) -> (Option<&str>, &str) {
    match raw.split_once('.') {
        Some((schema, table)) => (Some(schema), table),
        None => (None, raw),
    }
}

/// Refuse `input` and `output` naming the same table (including `t` vs `main.t`,
/// case-insensitively) so a step never overwrites its own input.
pub(crate) fn validate_distinct_tables(op: &str, input: &str, output: &str) -> Result<()> {
    let (in_schema, in_table) = split_table_ref(input);
    let (out_schema, out_table) = split_table_ref(output);
    let in_s = in_schema.unwrap_or("main");
    let out_s = out_schema.unwrap_or("main");
    if in_s.eq_ignore_ascii_case(out_s) && in_table.eq_ignore_ascii_case(out_table) {
        return Err(Error::ManifestValidation(format!(
            "{op}: `output` ('{output}') must name a different table from `input` ('{input}')"
        )));
    }
    Ok(())
}

/// Quote a `table` or `schema.table` reference safely for DuckDB SQL.
pub(crate) fn quote_table_ref(raw: &str) -> String {
    match split_table_ref(raw) {
        (Some(schema), table) => format!("{}.{}", quote_ident(schema), quote_ident(table)),
        (None, table) => quote_ident(table),
    }
}

/// Pick a rowid column name that does not collide with any existing column in `input`.
fn choose_rowid_column(columns: &[(String, String)]) -> String {
    let collides = |candidate: &str| {
        columns
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(candidate))
    };
    if !collides("__arc_rowid") {
        return "__arc_rowid".to_string();
    }
    let mut n = 1usize;
    loop {
        let candidate = format!("__arc_rowid_{n}");
        if !collides(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

/// Rewrite one column of `input` into `output` inside a single DuckDB transaction.
///
/// `allow_source` receives `(matched_column_name, duckdb_column_type)` and returns the
/// [`SourceColumnType`] to read or a plain error message explaining why the column type
/// is unsupported. `transform` receives `(one_based_row_index, cell)` and returns the
/// converted [`TargetValue`] matching `target_type`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn rewrite_column<A, F>(
    op: &str,
    db_path: &Path,
    input: &str,
    output: &str,
    column: &str,
    as_col: Option<&str>,
    allow_source: A,
    target_type: TargetColumnType,
    transform: F,
) -> Result<usize>
where
    A: FnOnce(&str, &str) -> std::result::Result<SourceColumnType, String>,
    F: FnMut(usize, SourceValue) -> std::result::Result<TargetValue, String>,
{
    rewrite_column_with_chunk_size(
        op,
        db_path,
        input,
        output,
        column,
        as_col,
        allow_source,
        target_type,
        CHUNK_SIZE,
        transform,
    )
}

#[allow(clippy::too_many_arguments)]
fn rewrite_column_with_chunk_size<A, F>(
    op: &str,
    db_path: &Path,
    input: &str,
    output: &str,
    column: &str,
    as_col: Option<&str>,
    allow_source: A,
    target_type: TargetColumnType,
    chunk_size: i64,
    mut transform: F,
) -> Result<usize>
where
    A: FnOnce(&str, &str) -> std::result::Result<SourceColumnType, String>,
    F: FnMut(usize, SourceValue) -> std::result::Result<TargetValue, String>,
{
    debug_assert!(chunk_size > 0);
    let step_err = |msg: String| Error::StepFailed {
        step: String::new(),
        code: 1,
        stderr: format!("{op}: {msg}"),
    };

    let conn = crate::scratch_duckdb::open(db_path)
        .map_err(|e| step_err(format!("open db {}: {e}", db_path.display())))?;

    conn.execute_batch("BEGIN TRANSACTION;")
        .map_err(|e| step_err(format!("begin transaction: {e}")))?;

    let outcome = (|| -> std::result::Result<usize, String> {
        let quoted_in = quote_table_ref(input);
        let quoted_out = quote_table_ref(output);

        // 1. Inspect source relation schema (works for tables and views).
        let columns: Vec<(String, String)> = {
            let mut stmt = conn
                .prepare(&format!("DESCRIBE SELECT * FROM {quoted_in}"))
                .map_err(|e| format!("read input '{input}': {e}"))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| format!("describe input '{input}': {e}"))?;
            let mut cols = Vec::new();
            for row in rows {
                cols.push(row.map_err(|e| format!("describe input '{input}': {e}"))?);
            }
            cols
        };

        // 2. Match source column (exact match first, then case-insensitive).
        let matched_idx = columns
            .iter()
            .position(|(name, _)| name == column)
            .or_else(|| {
                columns
                    .iter()
                    .position(|(name, _)| name.eq_ignore_ascii_case(column))
            })
            .ok_or_else(|| format!("column '{column}' not found in '{input}'"))?;
        let (matched_name, matched_type) = &columns[matched_idx];
        let source_type = allow_source(matched_name, matched_type)?;

        // 3. Determine target column placement (replace in place vs append).
        let (replace_in_place, target_col_name) = match as_col {
            None => (true, matched_name.as_str()),
            Some(new_name) if new_name.eq_ignore_ascii_case(matched_name) => (true, new_name),
            Some(new_name) => {
                if columns
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case(new_name))
                {
                    return Err(format!(
                        "output column '{new_name}' already exists in '{input}'"
                    ));
                }
                (false, new_name)
            }
        };

        // 4. Materialise a numbered snapshot of the source relation.
        let rowid_col = choose_rowid_column(&columns);
        let quoted_rowid = quote_ident(&rowid_col);
        let quoted_src_col = quote_ident(matched_name);
        let src_tmp = "__arc_col_transform_src";
        let out_tmp = "__arc_col_transform_out";

        conn.execute_batch(&format!(
            "DROP TABLE IF EXISTS temp.{out_tmp};\n\
             DROP TABLE IF EXISTS temp.{src_tmp};\n\
             CREATE TEMP TABLE {src_tmp} AS SELECT row_number() OVER () AS {quoted_rowid}, * FROM {quoted_in};\n\
             CREATE TEMP TABLE {out_tmp} ({quoted_rowid} BIGINT, __arc_val {sql_type});",
            sql_type = target_type.sql_name(),
        ))
        .map_err(|e| format!("prepare staging tables for '{input}': {e}"))?;

        let total_rows: i64 = conn
            .query_row(&format!("SELECT count(*) FROM temp.{src_tmp}"), [], |r| {
                r.get(0)
            })
            .map_err(|e| format!("count rows in '{input}': {e}"))?;

        // 5. Transform the column in bounded chunks and stream into the temp output table.
        let mut start: i64 = 1;
        while start <= total_rows {
            let end = (start + chunk_size - 1).min(total_rows);
            let mut batch: Vec<(i64, TargetValue)> = Vec::with_capacity((end - start + 1) as usize);
            {
                let mut stmt = conn
                    .prepare(&format!(
                        "SELECT {quoted_rowid}, {quoted_src_col} FROM temp.{src_tmp} \
                         WHERE {quoted_rowid} BETWEEN ? AND ? ORDER BY {quoted_rowid}"
                    ))
                    .map_err(|e| format!("read column '{matched_name}' from '{input}': {e}"))?;
                let mut rows = stmt
                    .query(duckdb::params![start, end])
                    .map_err(|e| format!("read column '{matched_name}' from '{input}': {e}"))?;
                while let Some(row) = rows
                    .next()
                    .map_err(|e| format!("read column '{matched_name}' from '{input}': {e}"))?
                {
                    let rowid: i64 = row
                        .get(0)
                        .map_err(|e| format!("read row number from '{input}': {e}"))?;
                    let src_val = match source_type {
                        SourceColumnType::Varchar => {
                            SourceValue::Varchar(row.get(1).map_err(|e| {
                                format!(
                                    "read VARCHAR value at row {rowid} of '{matched_name}': {e}"
                                )
                            })?)
                        }
                        SourceColumnType::Blob => SourceValue::Blob(row.get(1).map_err(|e| {
                            format!("read BLOB value at row {rowid} of '{matched_name}': {e}")
                        })?),
                    };
                    let out_val = transform(rowid as usize, src_val)?;
                    batch.push((rowid, out_val));
                }
            }

            {
                let mut appender = conn
                    .appender_to_catalog_and_db(out_tmp, "temp", "main")
                    .map_err(|e| format!("open appender for '{output}': {e}"))?;
                for (rowid, val) in &batch {
                    match (target_type, val) {
                        (TargetColumnType::Varchar, TargetValue::Varchar(v)) => {
                            appender
                                .append_row(duckdb::params![*rowid, v.as_deref()])
                                .map_err(|e| format!("append transformed row {rowid}: {e}"))?;
                        }
                        (TargetColumnType::Blob, TargetValue::Blob(v)) => {
                            appender
                                .append_row(duckdb::params![*rowid, v.as_deref()])
                                .map_err(|e| format!("append transformed row {rowid}: {e}"))?;
                        }
                        _ => {
                            return Err(format!(
                                "internal type mismatch writing transformed row {rowid}"
                            ));
                        }
                    }
                }
                appender
                    .flush()
                    .map_err(|e| format!("flush transformed rows for '{output}': {e}"))?;
            }

            start = end + 1;
        }

        // 6. Create target schema if qualified, then replace target table atomically.
        if let (Some(schema), _) = split_table_ref(output) {
            conn.execute_batch(&format!(
                "CREATE SCHEMA IF NOT EXISTS {};",
                quote_ident(schema)
            ))
            .map_err(|e| format!("create schema '{schema}': {e}"))?;
        }

        let mut select_items: Vec<String> = Vec::with_capacity(columns.len() + 1);
        for (idx, (col_name, _)) in columns.iter().enumerate() {
            if idx == matched_idx && replace_in_place {
                select_items.push(format!("c.__arc_val AS {}", quote_ident(target_col_name)));
            } else {
                select_items.push(format!("s.{}", quote_ident(col_name)));
            }
        }
        if !replace_in_place {
            select_items.push(format!("c.__arc_val AS {}", quote_ident(target_col_name)));
        }

        conn.execute_batch(&format!(
            "CREATE OR REPLACE TABLE {quoted_out} AS \
             SELECT {projection} \
             FROM temp.{src_tmp} s \
             JOIN temp.{out_tmp} c ON s.{quoted_rowid} = c.{quoted_rowid} \
             ORDER BY s.{quoted_rowid};\n\
             DROP TABLE temp.{out_tmp};\n\
             DROP TABLE temp.{src_tmp};",
            projection = select_items.join(", "),
        ))
        .map_err(|e| format!("write output table '{output}': {e}"))?;

        Ok(total_rows.max(0) as usize)
    })();

    match outcome {
        Ok(rows) => {
            conn.execute_batch("COMMIT;")
                .map_err(|e| step_err(format!("commit output table '{output}': {e}")))?;
            Ok(rows)
        }
        Err(msg) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(step_err(msg))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_column_crosses_chunk_boundaries_without_dropping_or_duplicating_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("chunks.duckdb");
        {
            let conn = crate::scratch_duckdb::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE src (id INTEGER, label VARCHAR);
                 INSERT INTO src VALUES
                   (1, 'one'),
                   (2, 'two'),
                   (3, 'three'),
                   (4, 'four'),
                   (5, 'five');",
            )
            .unwrap();
        }

        // Odd count across 3 chunks: [1,2], [3,4], [5].
        let seen = rewrite_column_with_chunk_size(
            "test_op",
            &db,
            "src",
            "out_odd",
            "label",
            None,
            |_, _| Ok(SourceColumnType::Varchar),
            TargetColumnType::Varchar,
            2,
            |row_idx, cell| match cell {
                SourceValue::Varchar(Some(s)) => Ok(TargetValue::Varchar(Some(format!(
                    "{row_idx}:{}",
                    s.to_ascii_uppercase()
                )))),
                SourceValue::Varchar(None) => Ok(TargetValue::Varchar(None)),
                SourceValue::Blob(_) => unreachable!(),
            },
        )
        .unwrap();
        assert_eq!(seen, 5);

        // Exact multiple across 2 chunks: [1,2], [3,4].
        {
            let conn = crate::scratch_duckdb::open(&db).unwrap();
            conn.execute_batch("CREATE TABLE src4 AS SELECT * FROM src WHERE id <= 4;")
                .unwrap();
        }
        let seen4 = rewrite_column_with_chunk_size(
            "test_op",
            &db,
            "src4",
            "out_even",
            "label",
            Some("upper_label"),
            |_, _| Ok(SourceColumnType::Varchar),
            TargetColumnType::Varchar,
            2,
            |row_idx, cell| match cell {
                SourceValue::Varchar(Some(s)) => Ok(TargetValue::Varchar(Some(format!(
                    "{row_idx}:{}",
                    s.to_ascii_uppercase()
                )))),
                SourceValue::Varchar(None) => Ok(TargetValue::Varchar(None)),
                SourceValue::Blob(_) => unreachable!(),
            },
        )
        .unwrap();
        assert_eq!(seen4, 4);

        let conn = crate::scratch_duckdb::open(&db).unwrap();
        let rows_odd: Vec<(i32, String)> = conn
            .prepare("SELECT id, label FROM out_odd")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows_odd,
            vec![
                (1, "1:ONE".to_string()),
                (2, "2:TWO".to_string()),
                (3, "3:THREE".to_string()),
                (4, "4:FOUR".to_string()),
                (5, "5:FIVE".to_string()),
            ]
        );

        let rows_even: Vec<(i32, String, String)> = conn
            .prepare("SELECT id, label, upper_label FROM out_even")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows_even,
            vec![
                (1, "one".to_string(), "1:ONE".to_string()),
                (2, "two".to_string(), "2:TWO".to_string()),
                (3, "three".to_string(), "3:THREE".to_string()),
                (4, "four".to_string(), "4:FOUR".to_string()),
            ]
        );
    }
}
