//! Shared DuckDB table-column helpers for local Rust column operators:
//! [`rewrite_column`] replaces or adds one column (`convert_charset@1`,
//! `encrypt_column@1`, `image_embed@1`), and [`derive_columns`] adds several read from others
//! (`standardise_contact@1`, `parse_international_address@1`, `reconcile@1`).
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
    /// A `FLOAT[]` holding one vector.
    FloatList,
}

impl TargetColumnType {
    /// The type a value is staged as. A list has no appender binding, so a vector is
    /// staged as the text of one, whose shortest-form numbers read back exactly.
    fn staged_as(self) -> &'static str {
        match self {
            Self::Varchar | Self::FloatList => "VARCHAR",
            Self::Blob => "BLOB",
        }
    }

    /// The staged value `c.__arc_val`, as the type the output column has.
    fn projected(self) -> &'static str {
        match self {
            Self::Varchar | Self::Blob => "c.__arc_val",
            Self::FloatList => "CAST(c.__arc_val AS FLOAT[])",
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
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TargetValue {
    Varchar(Option<String>),
    Blob(Option<Vec<u8>>),
    FloatList(Option<Vec<f32>>),
}

/// The table an operator reads and the one it writes, in the database at `db_path`.
/// `op` names the operator in an error.
#[derive(Clone, Copy)]
pub(crate) struct TableRewrite<'a> {
    pub(crate) op: &'a str,
    pub(crate) db_path: &'a Path,
    pub(crate) input: &'a str,
    pub(crate) output: &'a str,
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

/// Rewrite one column of the input table into the output inside a single DuckDB transaction.
///
/// `allow_source` receives `(matched_column_name, duckdb_column_type)` and returns the
/// [`SourceColumnType`] to read or a plain error message explaining why the column type
/// is unsupported. `transform` receives `(one_based_row_index, cell)` and returns the
/// converted [`TargetValue`] matching `target_type`.
pub(crate) fn rewrite_column<A, F>(
    tables: TableRewrite<'_>,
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
        tables,
        column,
        as_col,
        allow_source,
        target_type,
        CHUNK_SIZE,
        transform,
    )
}

fn rewrite_column_with_chunk_size<A, F>(
    tables: TableRewrite<'_>,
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
    let TableRewrite {
        op,
        db_path,
        input,
        output,
    } = tables;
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
            sql_type = target_type.staged_as(),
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
                        (TargetColumnType::FloatList, TargetValue::FloatList(v)) => {
                            let text = v.as_deref().map(|numbers| format!("{numbers:?}"));
                            appender
                                .append_row(duckdb::params![*rowid, text])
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

        let value = target_type.projected();
        let mut select_items: Vec<String> = Vec::with_capacity(columns.len() + 1);
        for (idx, (col_name, _)) in columns.iter().enumerate() {
            if idx == matched_idx && replace_in_place {
                select_items.push(format!("{value} AS {}", quote_ident(target_col_name)));
            } else {
                select_items.push(format!("s.{}", quote_ident(col_name)));
            }
        }
        if !replace_in_place {
            select_items.push(format!("{value} AS {}", quote_ident(target_col_name)));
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

/// The columns of a table or view, as (name, DuckDB type), in order.
fn describe(
    conn: &duckdb::Connection,
    input: &str,
) -> std::result::Result<Vec<(String, String)>, String> {
    let fault = |e: duckdb::Error| format!("read input '{input}': {e}");
    let mut stmt = conn
        .prepare(&format!(
            "DESCRIBE SELECT * FROM {}",
            quote_table_ref(input)
        ))
        .map_err(fault)?;
    let rows = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(fault)?;
    rows.collect::<std::result::Result<_, _>>().map_err(fault)
}

/// The name `input` gives `column`: an exact match first, then one in any case.
fn matched_column<'c>(
    columns: &'c [(String, String)],
    column: &str,
    input: &str,
) -> std::result::Result<&'c str, String> {
    let named = |same: &dyn Fn(&str) -> bool| {
        columns
            .iter()
            .map(|(name, _)| name.as_str())
            .find(|name| same(name))
    };
    named(&|name| name == column)
        .or_else(|| named(&|name| name.eq_ignore_ascii_case(column)))
        .ok_or_else(|| format!("column '{column}' not found in '{input}'"))
}

/// A column [`derive_columns`] adds: its name and its DuckDB type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NewColumn {
    pub(crate) name: String,
    pub(crate) sql_type: &'static str,
}

/// Refuse `added` when one of its names is already in `columns`, those of `input`, or is
/// given twice.
fn refuse_taken(
    columns: &[(String, String)],
    added: &[NewColumn],
    input: &str,
) -> std::result::Result<(), String> {
    for (i, new) in added.iter().enumerate() {
        let taken = columns.iter().map(|(name, _)| name);
        let earlier = added[..i].iter().map(|c| &c.name);
        if taken
            .chain(earlier)
            .any(|n| n.eq_ignore_ascii_case(&new.name))
        {
            return Err(format!(
                "output column '{}' already exists in '{input}'; choose another prefix",
                new.name
            ));
        }
    }
    Ok(())
}

/// Each distinct value of `column` in `input` once trimmed, sorted, leaving out NULL
/// and blank ones. Refuses names in `added` that `input` already has, so a step finds
/// that out before it sends the values anywhere. The connection is closed on return, so a caller can go to the
/// network without holding the database.
#[cfg_attr(not(feature = "http-fetch"), allow(dead_code))]
pub(crate) fn distinct_values(
    op: &str,
    db_path: &Path,
    input: &str,
    column: &str,
    added: &[NewColumn],
) -> Result<Vec<String>> {
    let read = || -> std::result::Result<Vec<String>, String> {
        let conn = crate::scratch_duckdb::open(db_path)
            .map_err(|e| format!("open db {}: {e}", db_path.display()))?;
        let columns = describe(&conn, input)?;
        refuse_taken(&columns, added, input)?;
        let source = quote_ident(matched_column(&columns, column, input)?);
        let fault = |e: duckdb::Error| format!("read column '{column}' from '{input}': {e}");
        let mut stmt = conn
            .prepare(&format!(
                "SELECT DISTINCT CAST({source} AS VARCHAR) FROM {} WHERE {source} IS NOT NULL",
                quote_table_ref(input)
            ))
            .map_err(fault)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(fault)?;
        // Trimmed and sorted here, not in SQL, so a value is told apart exactly as
        // the caller's own `str::trim` does it.
        let mut values = std::collections::BTreeSet::new();
        for row in rows {
            let value = row.map_err(fault)?;
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                values.insert(trimmed.to_string());
            }
        }
        Ok(values.into_iter().collect())
    };
    read().map_err(|msg| Error::StepFailed {
        step: String::new(),
        code: 1,
        stderr: format!("{op}: {msg}"),
    })
}

/// Write the input table to the output with `added` columns after its own, in one transaction.
///
/// `derive` receives the text of each of `sources` for a row, in order, and returns one
/// value for each of `added`. `also` writes whatever else the step makes in the same
/// transaction, so a step that writes two tables lands both or neither. Every column of
/// the input, and its row order, are kept.
pub(crate) fn derive_columns<D, W>(
    tables: TableRewrite<'_>,
    sources: &[&str],
    added: &[NewColumn],
    derive: D,
    also: W,
) -> Result<()>
where
    D: FnMut(&[Option<String>]) -> std::result::Result<Vec<duckdb::types::Value>, String>,
    W: FnOnce(&duckdb::Connection) -> std::result::Result<(), String>,
{
    derive_columns_in_chunks(tables, sources, added, CHUNK_SIZE, derive, also)
}

fn derive_columns_in_chunks<D, W>(
    tables: TableRewrite<'_>,
    sources: &[&str],
    added: &[NewColumn],
    chunk_size: i64,
    mut derive: D,
    also: W,
) -> Result<()>
where
    D: FnMut(&[Option<String>]) -> std::result::Result<Vec<duckdb::types::Value>, String>,
    W: FnOnce(&duckdb::Connection) -> std::result::Result<(), String>,
{
    let TableRewrite {
        op,
        db_path,
        input,
        output,
    } = tables;
    let step_err = |msg: String| Error::StepFailed {
        step: String::new(),
        code: 1,
        stderr: format!("{op}: {msg}"),
    };
    let conn = crate::scratch_duckdb::open(db_path)
        .map_err(|e| step_err(format!("open db {}: {e}", db_path.display())))?;
    conn.execute_batch("BEGIN TRANSACTION;")
        .map_err(|e| step_err(format!("begin transaction: {e}")))?;

    let outcome = (|| -> std::result::Result<(), String> {
        let columns = describe(&conn, input)?;
        refuse_taken(&columns, added, input)?;
        let texts: Vec<String> = sources
            .iter()
            .map(|source| {
                matched_column(&columns, source, input)
                    .map(|name| format!("CAST({} AS VARCHAR)", quote_ident(name)))
            })
            .collect::<std::result::Result<_, _>>()?;

        let rowid = quote_ident(&choose_rowid_column(&columns));
        let src = "__arc_derive_src";
        let out = "__arc_derive_out";
        let declared: String = added
            .iter()
            .enumerate()
            .map(|(i, c)| format!(", v{i} {}", c.sql_type))
            .collect();
        conn.execute_batch(&format!(
            "CREATE TEMP TABLE {src} AS SELECT row_number() OVER () AS {rowid}, * FROM {};\n\
             CREATE TEMP TABLE {out} (r BIGINT{declared});",
            quote_table_ref(input)
        ))
        .map_err(|e| format!("prepare staging tables for '{input}': {e}"))?;
        let total: i64 = conn
            .query_row(&format!("SELECT count(*) FROM temp.{src}"), [], |r| {
                r.get(0)
            })
            .map_err(|e| format!("count rows in '{input}': {e}"))?;

        let fault = |e: duckdb::Error| format!("read rows of '{input}': {e}");
        let mut start = 1i64;
        while start <= total {
            let end = (start + chunk_size - 1).min(total);
            let mut batch: Vec<Vec<duckdb::types::Value>> = Vec::new();
            {
                let mut stmt = conn
                    .prepare(&format!(
                        "SELECT {rowid}, {} FROM temp.{src} \
                         WHERE {rowid} BETWEEN ? AND ? ORDER BY {rowid}",
                        texts.join(", ")
                    ))
                    .map_err(fault)?;
                let mut rows = stmt.query(duckdb::params![start, end]).map_err(fault)?;
                while let Some(row) = rows.next().map_err(fault)? {
                    let id: i64 = row.get(0).map_err(fault)?;
                    let given: Vec<Option<String>> = (1..=sources.len())
                        .map(|i| row.get(i))
                        .collect::<std::result::Result<_, _>>()
                        .map_err(fault)?;
                    let values = derive(&given).map_err(|e| format!("row {id}: {e}"))?;
                    debug_assert_eq!(values.len(), added.len());
                    let mut record = Vec::with_capacity(values.len() + 1);
                    record.push(duckdb::types::Value::BigInt(id));
                    record.extend(values);
                    batch.push(record);
                }
            }
            append(&conn, out, batch)?;
            start = end + 1;
        }

        if let (Some(schema), _) = split_table_ref(output) {
            conn.execute_batch(&format!(
                "CREATE SCHEMA IF NOT EXISTS {};",
                quote_ident(schema)
            ))
            .map_err(|e| format!("create schema '{schema}': {e}"))?;
        }
        let kept = columns.iter().map(|(n, _)| format!("s.{}", quote_ident(n)));
        let new = added
            .iter()
            .enumerate()
            .map(|(i, c)| format!("c.v{i} AS {}", quote_ident(&c.name)));
        conn.execute_batch(&format!(
            "CREATE OR REPLACE TABLE {} AS SELECT {} FROM temp.{src} s \
             JOIN temp.{out} c ON s.{rowid} = c.r ORDER BY s.{rowid};\n\
             DROP TABLE temp.{out};\nDROP TABLE temp.{src};",
            quote_table_ref(output),
            kept.chain(new).collect::<Vec<_>>().join(", "),
        ))
        .map_err(|e| format!("write output table '{output}': {e}"))?;
        also(&conn)
    })();

    match outcome {
        Ok(()) => conn
            .execute_batch("COMMIT;")
            .map_err(|e| step_err(format!("commit output table '{output}': {e}"))),
        Err(msg) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(step_err(msg))
        }
    }
}

/// Append `rows` to the temporary table `table`.
pub(crate) fn append(
    conn: &duckdb::Connection,
    table: &str,
    rows: Vec<Vec<duckdb::types::Value>>,
) -> std::result::Result<(), String> {
    let fault = |e: duckdb::Error| format!("append rows to '{table}': {e}");
    let mut appender = conn
        .appender_to_catalog_and_db(table, "temp", "main")
        .map_err(fault)?;
    for row in rows {
        appender
            .append_row(duckdb::appender_params_from_iter(row))
            .map_err(fault)?;
    }
    appender.flush().map_err(fault)
}

/// A text value, or NULL.
pub(crate) fn text(value: Option<impl Into<String>>) -> duckdb::types::Value {
    value.map_or(duckdb::types::Value::Null, |v| {
        duckdb::types::Value::Text(v.into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_columns_keeps_rows_in_order_across_chunks_and_rolls_back_both_tables() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("derive.duckdb");
        {
            let conn = crate::scratch_duckdb::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE src AS SELECT i AS id, [i] AS l, \
                 CASE WHEN i = 3 THEN NULL ELSE 'v' || i END AS t FROM range(5) r(i);
                 CREATE TABLE side AS SELECT 'old' AS x;",
            )
            .unwrap();
        }
        let added = [NewColumn {
            name: "up".into(),
            sql_type: "VARCHAR",
        }];
        let upper =
            |given: &[Option<String>]| Ok(vec![text(given[0].as_ref().map(|v| v.to_uppercase()))]);
        derive_columns_in_chunks(
            TableRewrite {
                op: "t",
                db_path: &db,
                input: "src",
                output: "out",
            },
            &["T"],
            &added,
            2,
            upper,
            |_| Ok(()),
        )
        .unwrap();
        let rows = |sql: &str| -> String {
            let conn = crate::scratch_duckdb::open(&db).unwrap();
            conn.query_row(sql, [], |r| r.get(0)).unwrap()
        };
        assert_eq!(
            rows(
                "SELECT string_agg(id || ':' || coalesce(up, '-') || ':' || l::VARCHAR, ' ') FROM out"
            ),
            "0:V0:[0] 1:V1:[1] 2:V2:[2] 3:-:[3] 4:V4:[4]"
        );

        // A failure in the second table leaves the first as it was, too.
        let failed = derive_columns_in_chunks(
            TableRewrite {
                op: "t",
                db_path: &db,
                input: "src",
                output: "out",
            },
            &["t"],
            &[NewColumn {
                name: "other".into(),
                sql_type: "VARCHAR",
            }],
            2,
            upper,
            |conn| {
                conn.execute_batch("CREATE OR REPLACE TABLE side AS SELECT 'new' AS x")
                    .unwrap();
                Err("no second table".into())
            },
        );
        let failed = failed.unwrap_err();
        assert!(matches!(&failed, Error::StepFailed { code: 1, .. }));
        assert!(failed.to_string().contains("no second table"));
        assert_eq!(rows("SELECT x FROM side"), "old");
        assert_eq!(rows("SELECT max(up) FROM out"), "V4");

        // A name the input holds, in any case, is refused rather than doubled.
        let clash = derive_columns(
            TableRewrite {
                op: "t",
                db_path: &db,
                input: "src",
                output: "out",
            },
            &["t"],
            &[NewColumn {
                name: "ID".into(),
                sql_type: "VARCHAR",
            }],
            upper,
            |_| Ok(()),
        );
        assert!(
            clash
                .unwrap_err()
                .to_string()
                .contains("'ID' already exists")
        );
    }

    #[test]
    fn distinct_values_are_trimmed_sorted_and_hold_no_blank() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("distinct.duckdb");
        crate::scratch_duckdb::open(&db)
            .unwrap()
            .execute_batch(
                "CREATE TABLE src(v VARCHAR);
                 INSERT INTO src VALUES ('b'), (' a '), ('a'), (NULL), ('  '), ('b');",
            )
            .unwrap();
        assert_eq!(
            distinct_values("t", &db, "src", "V", &[]).unwrap(),
            ["a", "b"]
        );
        let missing = distinct_values("t", &db, "src", "w", &[]).unwrap_err();
        assert!(matches!(&missing, Error::StepFailed { code: 1, .. }));
        assert!(missing.to_string().contains("'w' not found in 'src'"));
    }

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
            TableRewrite {
                op: "test_op",
                db_path: &db,
                input: "src",
                output: "out_odd",
            },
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
            TableRewrite {
                op: "test_op",
                db_path: &db,
                input: "src4",
                output: "out_even",
            },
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
