//! BigQuery browsing, dry-run byte estimation, sampling, and DuckDB SQL view rewriting.
//!
//! DuckDB's `bigquery` extension reads base tables directly through BigQuery's Storage
//! Read API, but cannot read views or external tables through it. Browsing therefore
//! reads metadata from `INFORMATION_SCHEMA` and `__TABLES__` through `bigquery_query`
//! (which bills zero bytes), checks every data query with `dry_run := true` against the
//! caller's byte limit before running it, and samples views with `LIMIT` while base
//! tables use `TABLESAMPLE SYSTEM`.
//!
//! In a DuckDB SQL step that names a BigQuery view or external table directly,
//! [`rewrite_bigquery_views`] puts `bigquery_query(...)` over the whole view in its
//! place and returns a note recording that the step's filters were not applied in
//! BigQuery.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::catalog::{Facts, both_ways, count, grouped, in_order, named, opt, text};
use super::types::{ColumnEntry, ForeignKey};
use super::{
    Attached, Clock, DatabaseError, DatabaseErrorCode, Limits, Row, TableDescription, TableKind,
    cancelled_error, literal, time_limit,
};
use crate::connection::{Connection, ConnectionType};
use crate::engine::cli_batches_and_commands;
use crate::introspect::next_piece;

/// How many times the requested rows a BigQuery block sample aims for.
const BLOCK_SAMPLE_MARGIN: f64 = 1.5;

/// A backtick-quoted BigQuery Standard SQL identifier.
pub(crate) fn bq_ident(value: &str) -> String {
    format!("`{}`", value.replace('\\', "\\\\").replace('`', "\\`"))
}

/// A fully qualified BigQuery table or view reference: `` `project`.`dataset`.`table` ``.
pub(crate) fn bq_table(project: &str, dataset: &str, table: &str) -> String {
    format!(
        "{}.{}.{}",
        bq_ident(project),
        bq_ident(dataset),
        bq_ident(table)
    )
}

/// A single-quoted BigQuery Standard SQL string literal.
pub(crate) fn bq_literal(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace('\n', "\\n")
        .replace('\r', "\\r");
    format!("'{escaped}'")
}

/// Format a parent-lookup key literal for a BigQuery `WHERE ... IN (...)` predicate
/// according to the column's BigQuery `data_type` (with parameters stripped) or its
/// DuckDB Parquet type so BigQuery Standard SQL matches both scalar and `STRUCT` tuple
/// comparisons without implicit string-coercion errors.
pub(super) fn bq_parent_literal(
    value: &str,
    bq_type: Option<&str>,
    duck_ty: &str,
    is_whole_number: bool,
) -> String {
    if duck_ty == "BLOB" {
        return format!("FROM_HEX({})", bq_literal(value));
    }
    let normalized = bq_type
        .and_then(|t| t.split(['(', ' ']).next())
        .filter(|t| !t.is_empty())
        .map(str::to_ascii_uppercase);
    let kind = normalized.as_deref().or_else(|| bq_type_from_duck(duck_ty));
    match kind {
        Some("BYTES") => format!("CAST({} AS BYTES)", bq_literal(value)),
        Some("BOOL" | "BOOLEAN") => format_bq_bool(value),
        Some("NUMERIC" | "DECIMAL") => format!("NUMERIC {}", bq_literal(value)),
        Some("BIGNUMERIC" | "BIGDECIMAL") => format!("BIGNUMERIC {}", bq_literal(value)),
        Some("FLOAT64" | "FLOAT") => format!("CAST({} AS FLOAT64)", bq_literal(value)),
        Some("DATE") => format!("DATE {}", bq_literal(value)),
        Some("DATETIME") => format!("DATETIME {}", bq_literal(value)),
        Some("TIME") => format!("TIME {}", bq_literal(value)),
        Some("TIMESTAMP") => format!("TIMESTAMP {}", bq_literal(value)),
        Some("STRING") => bq_literal(value),
        _ if is_whole_number => value.to_string(),
        _ => bq_literal(value),
    }
}

fn bq_type_from_duck(duck_ty: &str) -> Option<&'static str> {
    match duck_ty {
        "BOOLEAN" => Some("BOOL"),
        "DOUBLE" | "FLOAT" => Some("FLOAT64"),
        "DATE" => Some("DATE"),
        "TIME" => Some("TIME"),
        "TIMESTAMPTZ" | "TIMESTAMP WITH TIME ZONE" => Some("TIMESTAMP"),
        _ if duck_ty.starts_with("DECIMAL") => Some("NUMERIC"),
        _ if duck_ty.starts_with("TIMESTAMP") => Some("DATETIME"),
        _ => None,
    }
}

fn format_bq_bool(value: &str) -> String {
    if value.eq_ignore_ascii_case("true") || value == "1" {
        "TRUE".to_string()
    } else if value.eq_ignore_ascii_case("false") || value == "0" {
        "FALSE".to_string()
    } else {
        format!("CAST({} AS BOOL)", bq_literal(value))
    }
}

/// An `INFORMATION_SCHEMA.<view>` reference in `project.dataset`.
fn bq_info_schema(project: &str, dataset: &str, view: &str) -> String {
    format!(
        "{}.{}.INFORMATION_SCHEMA.{view}",
        bq_ident(project),
        bq_ident(dataset)
    )
}

/// A `__TABLES__` metadata view reference in `project.dataset`.
fn bq_tables_meta(project: &str, dataset: &str) -> String {
    format!("{}.{}.__TABLES__", bq_ident(project), bq_ident(dataset))
}

/// Whether `table_type` from BigQuery's `INFORMATION_SCHEMA.TABLES` is an entity that
/// DuckDB's BigQuery Storage Read API cannot scan directly.
pub(crate) fn is_non_storage_table(table_type: &str) -> bool {
    matches!(
        table_type.trim().to_ascii_uppercase().as_str(),
        "VIEW" | "MATERIALIZED VIEW" | "EXTERNAL"
    )
}

/// Build a [`DatabaseErrorCode::ByteLimit`] error naming the estimated bytes and cap.
pub(super) fn byte_limit_error(estimated: u64, limit: u64) -> DatabaseError {
    DatabaseError::new(
        DatabaseErrorCode::ByteLimit,
        format!(
            "BigQuery estimated this query would read {estimated} bytes, over the limit of \
             {limit} bytes"
        ),
    )
}

/// Whether `data_type` from BigQuery's `INFORMATION_SCHEMA.COLUMNS` is a whole number.
fn is_bq_whole_number(data_type: &str) -> bool {
    matches!(
        data_type.trim().to_ascii_uppercase().as_str(),
        "INT64" | "INTEGER" | "INT" | "SMALLINT" | "BIGINT" | "TINYINT" | "BYTEINT"
    )
}

impl Attached {
    /// The Google Cloud project of a BigQuery connection.
    pub(super) fn bq_project(&self) -> Result<&str, DatabaseError> {
        self.connection.database.as_deref().ok_or_else(|| {
            DatabaseError::new(
                DatabaseErrorCode::Refused,
                "a bigquery connection needs database: the Google Cloud project",
            )
        })
    }

    /// Remaining clock time in milliseconds for BigQuery's `timeout_ms` argument.
    fn bq_timeout_ms(&self, clock: &Clock) -> Result<u64, DatabaseError> {
        if clock.is_cancelled() {
            return Err(cancelled_error());
        }
        let Some(left) = clock.left() else {
            return Err(time_limit());
        };
        Ok(u64::try_from(left.as_millis()).unwrap_or(u64::MAX).max(1))
    }

    /// Table function call `bigquery_query('<alias>', '<sql>', timeout_ms := <ms>)`.
    pub(super) fn bq_query_call(&self, clock: &Clock, sql: &str) -> Result<String, DatabaseError> {
        let timeout_ms = self.bq_timeout_ms(clock)?;
        Ok(format!(
            "bigquery_query({}, {}, timeout_ms := {timeout_ms})",
            literal(&self.alias),
            literal(sql)
        ))
    }

    /// Run a BigQuery metadata or small query and return rows as text.
    pub(super) fn bq_rows(&self, clock: &Clock, sql: &str) -> Result<Vec<Row>, DatabaseError> {
        let call = self.bq_query_call(clock, sql)?;
        self.local_rows(clock, &format!("SELECT * FROM {call}"))
    }

    /// Estimate the bytes `sql` would process in BigQuery using `dry_run := true`, which
    /// runs no query job and bills zero bytes.
    pub(super) fn bq_dry_run(&self, clock: &Clock, sql: &str) -> Result<u64, DatabaseError> {
        let timeout_ms = self.bq_timeout_ms(clock)?;
        let rows = self.local_rows(
            clock,
            &format!(
                "SELECT total_bytes_processed FROM bigquery_query({}, {}, dry_run := true, \
                 timeout_ms := {timeout_ms})",
                literal(&self.alias),
                literal(sql)
            ),
        )?;
        let bytes = rows
            .first()
            .and_then(|row| opt(row, 0))
            .and_then(|raw| raw.parse::<i64>().ok())
            .unwrap_or(0);
        Ok(u64::try_from(bytes.max(0)).unwrap_or(0))
    }

    /// Check `sql` against the remaining byte budget (`limits.bytes - *bytes_used`) via
    /// `dry_run := true`, run it to Parquet via `bigquery_query`, and charge its estimated
    /// bytes to `*bytes_used`.
    pub(super) fn bq_copy_budgeted(
        &self,
        clock: &Clock,
        sql: &str,
        path: &Path,
        bytes_limit: u64,
        bytes_used: &mut u64,
    ) -> Result<u64, DatabaseError> {
        let estimated = self.bq_dry_run(clock, sql)?;
        let projected = bytes_used.saturating_add(estimated);
        if projected > bytes_limit {
            return Err(byte_limit_error(projected, bytes_limit));
        }
        let call = self.bq_query_call(clock, sql)?;
        let rows = self.copy(clock, &format!("SELECT * FROM {call}"), path)?;
        *bytes_used = projected;
        Ok(rows)
    }

    /// Datasets visible to this BigQuery connection: its configured `schema:` if set,
    /// otherwise every dataset exposed by `duckdb_schemas()`.
    fn bq_datasets(&self, clock: &Clock) -> Result<Vec<String>, DatabaseError> {
        if let Some(dataset) = self.connection.schema.as_deref() {
            return Ok(vec![dataset.to_string()]);
        }
        let rows = self.local_rows(
            clock,
            &format!(
                "SELECT schema_name FROM duckdb_schemas() WHERE database_name = {} ORDER BY 1",
                literal(&self.alias)
            ),
        )?;
        Ok(rows
            .iter()
            .map(|row| text(row, 0))
            .filter(|name| !name.is_empty())
            .collect())
    }

    /// List tables, views and columns across the connection's visible BigQuery datasets.
    /// Uses one combined `INFORMATION_SCHEMA` + `__TABLES__` query per dataset so listing
    /// completes in a single BigQuery round trip, falling back to `TABLES` + `COLUMNS` if
    /// `__TABLES__` is unavailable.
    pub(super) fn bq_list(&self, clock: &Clock) -> Result<(Vec<Row>, Vec<Row>), DatabaseError> {
        let project = self.bq_project()?.to_string();
        let datasets = self.bq_datasets(clock)?;
        let mut all_tables = Vec::new();
        let mut all_columns = Vec::new();

        for dataset in datasets {
            if clock.is_cancelled() {
                return Err(cancelled_error());
            }
            if clock.left().is_none() {
                return Err(time_limit());
            }
            let tables_view = bq_info_schema(&project, &dataset, "TABLES");
            let columns_view = bq_info_schema(&project, &dataset, "COLUMNS");
            let meta_view = bq_tables_meta(&project, &dataset);
            let combined = format!(
                "SELECT t.table_name, t.table_type, m.row_count, m.size_bytes, \
                 c.ordinal_position, c.column_name \
                 FROM {tables_view} t \
                 LEFT JOIN {meta_view} m ON m.table_id = t.table_name \
                 LEFT JOIN {columns_view} c ON c.table_name = t.table_name \
                 ORDER BY t.table_name, c.ordinal_position"
            );
            let rows = match self.bq_rows(clock, &combined) {
                Ok(rows) => rows,
                Err(e)
                    if matches!(
                        e.code,
                        DatabaseErrorCode::TimeLimit | DatabaseErrorCode::Cancelled
                    ) =>
                {
                    return Err(e);
                }
                Err(_) => self.bq_rows(
                    clock,
                    &format!(
                        "SELECT t.table_name, t.table_type, CAST(NULL AS INT64), \
                         CAST(NULL AS INT64), c.ordinal_position, c.column_name \
                         FROM {tables_view} t \
                         LEFT JOIN {columns_view} c ON c.table_name = t.table_name \
                         ORDER BY t.table_name, c.ordinal_position"
                    ),
                )?,
            };

            let mut seen_tables = BTreeSet::new();
            for row in rows {
                let table_name = text(&row, 0);
                let table_type = text(&row, 1);
                if seen_tables.insert(table_name.clone()) {
                    let is_view = matches!(
                        table_type.to_ascii_uppercase().as_str(),
                        "VIEW" | "MATERIALIZED VIEW"
                    );
                    let kind_word = if is_view { "VIEW" } else { "BASE TABLE" };
                    let (rows_est, bytes_est) = if is_view {
                        (None, None)
                    } else {
                        (opt(&row, 2), opt(&row, 3))
                    };
                    all_tables.push(vec![
                        Some(dataset.clone()),
                        Some(table_name.clone()),
                        Some(kind_word.to_string()),
                        rows_est,
                        bytes_est,
                    ]);
                }
                if let Some(col_name) = opt(&row, 5) {
                    all_columns.push(vec![
                        Some(dataset.clone()),
                        Some(table_name),
                        opt(&row, 4),
                        Some(col_name),
                    ]);
                }
            }
        }
        Ok((all_tables, all_columns))
    }

    /// Read one BigQuery table or view's columns, keys and metadata in a single BigQuery
    /// round trip. If `__TABLES__` is unavailable, retries without row counts while
    /// keeping `INFORMATION_SCHEMA` constraint views; only if constraint views also fail
    /// does it fall back to `TABLES` + `COLUMNS` with `constraints_unverified = true`.
    pub(super) fn bq_facts(
        &self,
        clock: &Clock,
        dataset: &str,
        name: &str,
    ) -> Result<Facts, DatabaseError> {
        let project = self.bq_project()?.to_string();
        let tables_view = bq_info_schema(&project, dataset, "TABLES");
        let columns_view = bq_info_schema(&project, dataset, "COLUMNS");
        let meta_view = bq_tables_meta(&project, dataset);
        let tc = bq_info_schema(&project, dataset, "TABLE_CONSTRAINTS");
        let kcu = bq_info_schema(&project, dataset, "KEY_COLUMN_USAGE");
        let ccu = bq_info_schema(&project, dataset, "CONSTRAINT_COLUMN_USAGE");
        let lit_name = bq_literal(name);

        let constraints_union = format!(
            "UNION ALL \
             SELECT 'P' AS rec, c.constraint_name, CAST(k.ordinal_position AS STRING), \
             k.column_name, CAST(NULL AS STRING), CAST(NULL AS STRING), \
             CAST(NULL AS STRING), CAST(NULL AS STRING), CAST(NULL AS STRING) \
             FROM {tc} c \
             JOIN {kcu} k ON c.constraint_name = k.constraint_name \
               AND c.table_name = k.table_name \
             WHERE c.table_name = {lit_name} AND c.constraint_type = 'PRIMARY KEY' \
             UNION ALL \
             SELECT 'F' AS rec, c.constraint_name, CAST(k.ordinal_position AS STRING), \
             k.table_schema, k.table_name, k.column_name, \
             COALESCE(pk.table_schema, ref.table_schema), \
             COALESCE(pk.table_name, ref.table_name), \
             COALESCE(\
               pk.column_name, \
               ccu_single.column_name, \
               CONCAT('__arc_pos:', CAST(k.position_in_unique_constraint AS STRING))\
             ) \
             FROM {tc} c \
             JOIN {kcu} k ON c.constraint_name = k.constraint_name \
               AND c.table_name = k.table_name \
             JOIN ( \
               SELECT DISTINCT constraint_name, table_schema, table_name \
               FROM {ccu} \
             ) ref ON c.constraint_name = ref.constraint_name \
             LEFT JOIN {tc} ptc ON ptc.table_schema = ref.table_schema \
               AND ptc.table_name = ref.table_name \
               AND ptc.constraint_type = 'PRIMARY KEY' \
             LEFT JOIN {kcu} pk ON pk.constraint_name = ptc.constraint_name \
               AND pk.table_name = ptc.table_name \
               AND pk.ordinal_position = k.position_in_unique_constraint \
             LEFT JOIN ( \
               SELECT constraint_name, ANY_VALUE(column_name) AS column_name \
               FROM {ccu} \
               GROUP BY constraint_name \
               HAVING COUNT(*) = 1 \
             ) ccu_single ON ccu_single.constraint_name = c.constraint_name \
             WHERE c.constraint_type = 'FOREIGN KEY' \
               AND (k.table_name = {lit_name} OR ref.table_name = {lit_name})"
        );
        let columns_without_meta = format!(
            "SELECT 'C' AS rec, t.table_name AS a, t.table_type AS b, \
             CAST(NULL AS STRING) AS c, CAST(col.ordinal_position AS STRING) AS d, \
             col.column_name AS e, col.data_type AS f, col.is_nullable AS g, \
             CAST(NULL AS STRING) AS h \
             FROM {tables_view} t \
             LEFT JOIN {columns_view} col ON col.table_name = t.table_name \
             WHERE t.table_name = {lit_name}"
        );
        let full_query = format!(
            "SELECT 'C' AS rec, t.table_name AS a, t.table_type AS b, \
             CAST(m.row_count AS STRING) AS c, CAST(col.ordinal_position AS STRING) AS d, \
             col.column_name AS e, col.data_type AS f, col.is_nullable AS g, \
             CAST(NULL AS STRING) AS h \
             FROM {tables_view} t \
             LEFT JOIN {meta_view} m ON m.table_id = t.table_name \
             LEFT JOIN {columns_view} col ON col.table_name = t.table_name \
             WHERE t.table_name = {lit_name} \
             {constraints_union}"
        );
        let mut constraints_unverified = false;
        let mut rows = match self.bq_rows(clock, &full_query) {
            Ok(rows) => rows,
            Err(e)
                if matches!(
                    e.code,
                    DatabaseErrorCode::TimeLimit | DatabaseErrorCode::Cancelled
                ) =>
            {
                return Err(e);
            }
            Err(_) => {
                // Retry without `__TABLES__` first so missing row-count access never
                // drops primary/foreign key constraints.
                let without_meta_query = format!("{columns_without_meta} {constraints_union}");
                match self.bq_rows(clock, &without_meta_query) {
                    Ok(rows) => rows,
                    Err(e)
                        if matches!(
                            e.code,
                            DatabaseErrorCode::TimeLimit | DatabaseErrorCode::Cancelled
                        ) =>
                    {
                        return Err(e);
                    }
                    Err(_) => {
                        constraints_unverified = true;
                        self.bq_rows(clock, &columns_without_meta)?
                    }
                }
            }
        };

        // Resolve parent columns for cross-dataset composite foreign keys without adding
        // an extra round trip for same-dataset or single-column foreign keys.
        let mut cross_parents: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for row in &rows {
            if text(row, 0) == "F" && text(row, 8).starts_with(CROSS_DATASET_FK_POS_PREFIX) {
                let parent_ds = text(row, 6);
                let parent_tbl = text(row, 7);
                if !parent_ds.is_empty() && !parent_tbl.is_empty() {
                    cross_parents
                        .entry(parent_ds)
                        .or_default()
                        .insert(parent_tbl);
                }
            }
        }
        if !cross_parents.is_empty() {
            let mut parent_pks: BTreeMap<(String, String, u64), String> = BTreeMap::new();
            for (parent_ds, tables) in &cross_parents {
                let ref_tc = bq_info_schema(&project, parent_ds, "TABLE_CONSTRAINTS");
                let ref_kcu = bq_info_schema(&project, parent_ds, "KEY_COLUMN_USAGE");
                let in_list = tables
                    .iter()
                    .map(|t| bq_literal(t))
                    .collect::<Vec<_>>()
                    .join(", ");
                let pk_sql = format!(
                    "SELECT tc.table_name, CAST(k.ordinal_position AS STRING), k.column_name \
                     FROM {ref_tc} tc \
                     JOIN {ref_kcu} k ON tc.constraint_name = k.constraint_name \
                       AND tc.table_name = k.table_name \
                     WHERE tc.constraint_type = 'PRIMARY KEY' \
                       AND tc.table_name IN ({in_list})"
                );
                match self.bq_rows(clock, &pk_sql) {
                    Ok(pk_rows) => {
                        for r in pk_rows {
                            if let Some(pos) = count(&r, 1) {
                                parent_pks
                                    .insert((parent_ds.clone(), text(&r, 0), pos), text(&r, 2));
                            }
                        }
                    }
                    Err(e)
                        if matches!(
                            e.code,
                            DatabaseErrorCode::TimeLimit | DatabaseErrorCode::Cancelled
                        ) =>
                    {
                        return Err(e);
                    }
                    Err(_) => {}
                }
            }
            resolve_cross_dataset_fk_rows(&mut rows, &parent_pks);
        }

        let mut facts =
            parse_bq_facts_rows(dataset, rows).ok_or_else(|| self.not_found(dataset, name))?;
        facts.constraints_unverified = constraints_unverified;
        Ok(facts)
    }

    /// Columns BigQuery fills automatically (default expression or generated column).
    pub(super) fn bq_fills_itself(
        &self,
        clock: &Clock,
        dataset: &str,
        name: &str,
    ) -> Result<BTreeSet<String>, DatabaseError> {
        let project = self.bq_project()?.to_string();
        let columns_view = bq_info_schema(&project, dataset, "COLUMNS");
        let rows = self.bq_rows(
            clock,
            &format!(
                "SELECT column_name FROM {columns_view} \
                 WHERE table_name = {} \
                   AND ((column_default IS NOT NULL AND UPPER(column_default) <> 'NULL') \
                        OR (is_generated IS NOT NULL AND UPPER(is_generated) <> 'NEVER'))",
                bq_literal(name)
            ),
        )?;
        Ok(rows.iter().map(|row| text(row, 0)).collect())
    }

    /// Look up BigQuery `(exact_table_name, table_type)` pairs for a set of table names in
    /// `dataset`, preserving BigQuery's case-sensitive catalogue spelling.
    pub(crate) fn bq_table_types(
        &self,
        dataset: &str,
        names: &[&str],
        seconds: u64,
    ) -> Result<Vec<(String, String)>, DatabaseError> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let clock = self.clock(seconds);
        let project = self.bq_project()?.to_string();
        let tables_view = bq_info_schema(&project, dataset, "TABLES");
        let list = names
            .iter()
            .map(|name| bq_literal(&name.to_ascii_lowercase()))
            .collect::<Vec<_>>()
            .join(", ");
        let rows = self.bq_rows(
            &clock,
            &format!(
                "SELECT table_name, table_type FROM {tables_view} \
                 WHERE LOWER(table_name) IN ({list})"
            ),
        )?;
        Ok(rows
            .iter()
            .map(|row| (text(row, 0), text(row, 1)))
            .collect())
    }

    /// Sample a BigQuery table or view under the shared byte budget in `bytes_used`.
    pub(super) fn take_bigquery(
        &self,
        clock: &Clock,
        facts: &Facts,
        limits: &Limits,
        path: &Path,
        bytes_used: &mut u64,
    ) -> Result<(u64, &'static str), DatabaseError> {
        let project = self.bq_project()?.to_string();
        let rows = limits.rows.max(1);
        let table = bq_table(&project, facts.schema(), &facts.description.name);
        let share = facts
            .estimated_rows
            .filter(|estimate| facts.block_sample && *estimate > rows)
            .map(|estimate| rows as f64 * BLOCK_SAMPLE_MARGIN / estimate as f64 * 100.0)
            .filter(|percent| *percent < 100.0);
        if let Some(percent) = share {
            let percent = percent.max(0.000_001);
            let sql = format!(
                "SELECT * FROM {table} TABLESAMPLE SYSTEM ({percent:.6} PERCENT) LIMIT {rows}"
            );
            let taken = self.bq_copy_budgeted(clock, &sql, path, limits.bytes, bytes_used)?;
            if taken > 0 {
                return Ok((taken, "tablesample system"));
            }
        }
        let sql = format!("SELECT * FROM {table} LIMIT {rows}");
        let taken = self.bq_copy_budgeted(clock, &sql, path, limits.bytes, bytes_used)?;
        Ok((taken, "limit"))
    }
}

// ---------------------------------------------------------------------------
// DuckDB SQL view & external table rewriting
// ---------------------------------------------------------------------------

/// A reference in DuckDB SQL to a BigQuery table or view under a declared connection.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct BqTableRef {
    pub(crate) alias: String,
    pub(crate) dataset: String,
    pub(crate) table: String,
}

#[derive(Debug, Clone)]
struct SpanToken<'a> {
    start: usize,
    end: usize,
    raw: &'a str,
    is_ident: bool,
    unquoted: Option<String>,
}

fn unquote_duckdb_ident(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    match bytes[0] {
        b'"' if bytes.len() >= 2 && bytes[bytes.len() - 1] == b'"' => {
            Some(raw[1..raw.len() - 1].replace("\"\"", "\""))
        }
        b'`' if bytes.len() >= 2 && bytes[bytes.len() - 1] == b'`' => {
            Some(raw[1..raw.len() - 1].replace("``", "`"))
        }
        b'\'' | b'$' => None,
        b if crate::engine::is_tag_byte(b, true) => {
            // Exclude `E'...'` escape string literals.
            if raw.len() >= 2 && bytes[0].eq_ignore_ascii_case(&b'e') && bytes[1] == b'\'' {
                None
            } else {
                Some(raw.to_string())
            }
        }
        _ => None,
    }
}

fn scan_sql_tokens(sql: &str) -> Vec<SpanToken<'_>> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let (end, is_comment) = next_piece(bytes, i);
        if !is_comment {
            let raw = &sql[i..end];
            let unquoted = unquote_duckdb_ident(raw);
            tokens.push(SpanToken {
                start: i,
                end,
                raw,
                is_ident: unquoted.is_some(),
                unquoted,
            });
        }
        i = end.max(i + 1);
    }
    tokens
}

/// Whether `tok` is an unquoted SQL keyword matching one of `words` (ASCII uppercase).
fn is_keyword(tok: &SpanToken<'_>, words: &[&str]) -> bool {
    !matches!(tok.raw.as_bytes().first(), Some(b'"' | b'`'))
        && tok
            .unquoted
            .as_deref()
            .is_some_and(|w| words.iter().any(|kw| w.eq_ignore_ascii_case(kw)))
}

/// Marker placed in the parent-column slot of `bq_facts` `F` rows when a composite
/// foreign key references a table in another dataset so its parent primary-key columns
/// can be resolved by `position_in_unique_constraint`.
const CROSS_DATASET_FK_POS_PREFIX: &str = "__arc_pos:";

/// Replace `__arc_pos:<n>` placeholders in cross-dataset composite FK rows using the
/// referenced tables' primary-key column positions.
fn resolve_cross_dataset_fk_rows(
    rows: &mut [Row],
    parent_pks: &BTreeMap<(String, String, u64), String>,
) {
    for row in rows.iter_mut() {
        if text(row, 0) != "F" {
            continue;
        }
        let col = text(row, 8);
        let Some(pos) = col
            .strip_prefix(CROSS_DATASET_FK_POS_PREFIX)
            .and_then(|raw| raw.parse::<u64>().ok())
        else {
            continue;
        };
        let key = (text(row, 6), text(row, 7), pos);
        if let Some(resolved) = parent_pks.get(&key)
            && let Some(slot) = row.get_mut(8)
        {
            *slot = Some(resolved.clone());
        }
    }
}

/// Keywords after which `TABLE` names a DDL/utility target rather than a `TABLE <rel>` query.
const DDL_BEFORE_TABLE: &[&str] = &[
    "CREATE",
    "REPLACE",
    "DROP",
    "ALTER",
    "TRUNCATE",
    "DESCRIBE",
    "DESC",
    "EXISTS",
    "TEMP",
    "TEMPORARY",
    "EXTERNAL",
    "OR",
    "IF",
    "NOT",
    "ON",
    "SHOW",
    "SUMMARIZE",
    "EXPORT",
    "IMPORT",
    "COPY",
    "ATTACH",
    "DETACH",
    "USE",
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "INTO",
];

/// Keywords that end a `FROM` clause at the same parenthesis level.
const ENDS_FROM_CLAUSE: &[&str] = &[
    "SELECT",
    "WHERE",
    "GROUP",
    "HAVING",
    "ORDER",
    "QUALIFY",
    "WINDOW",
    "LIMIT",
    "OFFSET",
    "FETCH",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "SET",
    "VALUES",
    "INTO",
    "RETURNING",
];

/// How token `prev_idx` opens a table-reading reference given the current `FROM`-clause
/// state `in_from` and preceding tokens.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RefOpener {
    None,
    FromOrJoin,
    StandaloneTable,
}

fn opens_table_ref(tokens: &[SpanToken<'_>], prev_idx: usize, in_from: bool) -> RefOpener {
    let prev = &tokens[prev_idx];
    if prev.raw == "," {
        return if in_from {
            RefOpener::FromOrJoin
        } else {
            RefOpener::None
        };
    }
    if is_keyword(prev, &["FROM", "JOIN"]) {
        return RefOpener::FromOrJoin;
    }
    if is_keyword(prev, &["TABLE"]) {
        let preceded_by_ddl = prev_idx > 0 && is_keyword(&tokens[prev_idx - 1], DDL_BEFORE_TABLE);
        return if preceded_by_ddl {
            RefOpener::None
        } else {
            RefOpener::StandaloneTable
        };
    }
    RefOpener::None
}

/// Advance the per-parenthesis `FROM`-clause stack for `tok`.
fn update_from_stack(from_stack: &mut Vec<bool>, tok: &SpanToken<'_>) {
    if tok.raw == "(" {
        from_stack.push(false);
    } else if tok.raw == ")" {
        if from_stack.len() > 1 {
            from_stack.pop();
        }
    } else if tok.raw == ";" {
        if let Some(top) = from_stack.last_mut() {
            *top = false;
        }
    } else if is_keyword(tok, &["FROM"]) {
        if let Some(top) = from_stack.last_mut() {
            *top = true;
        }
    } else if is_keyword(tok, ENDS_FROM_CLAUSE)
        && let Some(top) = from_stack.last_mut()
    {
        *top = false;
    }
}

/// Parse the tagged rows (`C` columns, `P` primary key, `F` foreign key) returned by
/// `Attached::bq_facts` into [`Facts`].
fn parse_bq_facts_rows(dataset: &str, rows: Vec<Row>) -> Option<Facts> {
    let col_rows: Vec<&Row> = rows.iter().filter(|r| text(r, 0) == "C").collect();
    let first = col_rows.first()?;
    let exact_name = text(first, 1);
    let table_type = text(first, 2);
    let is_view = matches!(
        table_type.to_ascii_uppercase().as_str(),
        "VIEW" | "MATERIALIZED VIEW"
    );
    let kind = if is_view {
        TableKind::View
    } else {
        TableKind::Table
    };
    let block_sample = table_type.eq_ignore_ascii_case("BASE TABLE");
    let estimated_rows = if block_sample { count(first, 3) } else { None };

    let says_nullable = kind == TableKind::Table;
    let mut ordered: Vec<(u64, ColumnEntry)> = Vec::new();
    let mut whole_numbers = BTreeSet::new();
    for row in &col_rows {
        let Some(col_name) = opt(row, 5) else {
            continue;
        };
        let data_type = text(row, 6);
        if is_bq_whole_number(&data_type) {
            whole_numbers.insert(col_name.clone());
        }
        ordered.push((
            count(row, 4).unwrap_or(0),
            ColumnEntry {
                name: col_name,
                r#type: data_type,
                nullable: says_nullable.then(|| !text(row, 7).eq_ignore_ascii_case("NO")),
                as_text: false,
                stats: None,
            },
        ));
    }
    ordered.sort_by_key(|(pos, _)| *pos);
    let columns: Vec<ColumnEntry> = ordered.into_iter().map(|(_, c)| c).collect();

    let mut pk_ordered: Vec<(u64, String)> = rows
        .iter()
        .filter(|r| text(r, 0) == "P")
        .map(|r| (count(r, 2).unwrap_or(0), text(r, 3)))
        .collect();
    pk_ordered.sort();
    let primary_key: Vec<String> = pk_ordered.into_iter().map(|(_, c)| c).collect();

    let fk_rows: Vec<Row> = rows.into_iter().filter(|r| text(r, 0) == "F").collect();
    let links: Vec<ForeignKey> = grouped(&fk_rows, &[3, 4, 1])
        .into_values()
        .filter(|group| {
            group.iter().all(|row| {
                let ref_col = text(row, 8);
                !ref_col.is_empty() && !ref_col.starts_with(CROSS_DATASET_FK_POS_PREFIX)
            })
        })
        .map(|group| ForeignKey {
            from: named(&text(group[0], 3), &text(group[0], 4)),
            columns: in_order(&group, 2, 5),
            to: named(&text(group[0], 6), &text(group[0], 7)),
            references: in_order(&group, 2, 8),
        })
        .collect();
    let (foreign_keys, referenced_by) = both_ways(links, &named(dataset, &exact_name));

    Some(Facts {
        description: TableDescription {
            schema: Some(dataset.to_string()),
            name: exact_name,
            columns,
            primary_key,
            unique_keys: Vec::new(),
            foreign_keys,
            referenced_by,
            triggers: Vec::new(),
            transactional: true,
        },
        kind,
        estimated_rows,
        block_sample,
        whole_numbers,
        constraints_unverified: false,
    })
}

/// Whether `tok` starts a SQL clause rather than an implicit table alias.
fn is_clause_keyword(tok: &SpanToken<'_>) -> bool {
    if !tok.is_ident {
        return true;
    }
    if matches!(tok.raw.as_bytes().first(), Some(b'"' | b'`')) {
        return false;
    }
    let Some(word) = tok.unquoted.as_deref() else {
        return true;
    };
    matches!(
        word.to_ascii_uppercase().as_str(),
        "WHERE"
            | "JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "CROSS"
            | "NATURAL"
            | "OUTER"
            | "SEMI"
            | "ANTI"
            | "POSITIONAL"
            | "ASOF"
            | "ON"
            | "USING"
            | "GROUP"
            | "ORDER"
            | "HAVING"
            | "QUALIFY"
            | "WINDOW"
            | "LIMIT"
            | "OFFSET"
            | "FETCH"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
            | "SET"
            | "INTO"
            | "VALUES"
            | "RETURNING"
            | "PIVOT"
            | "UNPIVOT"
            | "TABLESAMPLE"
            | "SAMPLE"
            | "LATERAL"
            | "WITH"
            | "SELECT"
            | "FROM"
            | "WHEN"
            | "THEN"
            | "END"
    )
}

/// Whether the token at `next_idx` already provides an alias (explicit `AS <alias>` or
/// implicit `<alias>` identifier) for the preceding table factor.
fn has_following_alias(tokens: &[SpanToken<'_>], next_idx: usize) -> bool {
    let Some(next) = tokens.get(next_idx) else {
        return false;
    };
    if let Some(word) = next.unquoted.as_deref()
        && !matches!(next.raw.as_bytes().first(), Some(b'"' | b'`'))
        && word.eq_ignore_ascii_case("AS")
    {
        return true;
    }
    !is_clause_keyword(next)
}

struct MatchedRef {
    start: usize,
    end: usize,
    alias: String,
    project: String,
    dataset: String,
    table: String,
    has_alias: bool,
    from_table_keyword: bool,
}

fn find_matched_refs(sql: &str, connections: &BTreeMap<String, &Connection>) -> Vec<MatchedRef> {
    let bq_conns: BTreeMap<String, (&str, &Connection)> = connections
        .iter()
        .filter(|(_, c)| c.r#type == ConnectionType::Bigquery && c.database.is_some())
        .map(|(name, c)| (name.to_ascii_lowercase(), (name.as_str(), *c)))
        .collect();
    if bq_conns.is_empty() {
        return Vec::new();
    }

    // Respect DuckDB CLI dot commands and `#` lines by scanning only SQL batch ranges,
    // mapping token offsets back through `batch.origin` so CRLF files stay byte-exact.
    let (batches, _) = cli_batches_and_commands(sql.as_bytes());
    let mut matches = Vec::new();
    for batch in batches {
        let Ok(batch_str) = std::str::from_utf8(&batch.text) else {
            continue;
        };
        if batch_str.is_empty() {
            continue;
        }
        let tokens = scan_sql_tokens(batch_str);
        let mut from_stack = vec![false];
        let mut i = 0;
        while i < tokens.len() {
            let in_from = *from_stack.last().unwrap_or(&false);
            let opener = if i > 0 {
                opens_table_ref(&tokens, i - 1, in_from)
            } else {
                RefOpener::None
            };
            if opener == RefOpener::None {
                update_from_stack(&mut from_stack, &tokens[i]);
                i += 1;
                continue;
            }
            let from_table_keyword = opener == RefOpener::StandaloneTable;
            let span_start_token = if from_table_keyword { i - 1 } else { i };
            let Some(first_name) = tokens[i].unquoted.as_deref() else {
                update_from_stack(&mut from_stack, &tokens[i]);
                i += 1;
                continue;
            };
            let Some(&(orig_alias, conn)) = bq_conns.get(&first_name.to_ascii_lowercase()) else {
                update_from_stack(&mut from_stack, &tokens[i]);
                i += 1;
                continue;
            };
            let Some(project) = conn.database.as_deref() else {
                update_from_stack(&mut from_stack, &tokens[i]);
                i += 1;
                continue;
            };
            // Try 3-part: <alias>.<dataset>.<table>
            if i + 4 < tokens.len()
                && tokens[i + 1].raw == "."
                && tokens[i + 2].is_ident
                && tokens[i + 3].raw == "."
                && tokens[i + 4].is_ident
            {
                let after = tokens.get(i + 5).map(|t| t.raw);
                if after != Some(".")
                    && after != Some("(")
                    && let (Some(start), Some(last_byte)) = (
                        batch.origin.at(tokens[span_start_token].start),
                        tokens[i + 4]
                            .end
                            .checked_sub(1)
                            .and_then(|pos| batch.origin.at(pos)),
                    )
                {
                    let dataset = tokens[i + 2].unquoted.clone().unwrap_or_default();
                    let table = tokens[i + 4].unquoted.clone().unwrap_or_default();
                    matches.push(MatchedRef {
                        start,
                        end: last_byte + 1,
                        alias: orig_alias.to_string(),
                        project: project.to_string(),
                        dataset,
                        table,
                        has_alias: !from_table_keyword && has_following_alias(&tokens, i + 5),
                        from_table_keyword,
                    });
                    i += 5;
                    continue;
                }
            }
            // Try 2-part: <alias>.<table> when the connection sets a default dataset (`schema:`).
            if let Some(default_dataset) = conn.schema.as_deref()
                && i + 2 < tokens.len()
                && tokens[i + 1].raw == "."
                && tokens[i + 2].is_ident
            {
                let after = tokens.get(i + 3).map(|t| t.raw);
                if after != Some(".")
                    && after != Some("(")
                    && let (Some(start), Some(last_byte)) = (
                        batch.origin.at(tokens[span_start_token].start),
                        tokens[i + 2]
                            .end
                            .checked_sub(1)
                            .and_then(|pos| batch.origin.at(pos)),
                    )
                {
                    let table = tokens[i + 2].unquoted.clone().unwrap_or_default();
                    matches.push(MatchedRef {
                        start,
                        end: last_byte + 1,
                        alias: orig_alias.to_string(),
                        project: project.to_string(),
                        dataset: default_dataset.to_string(),
                        table,
                        has_alias: !from_table_keyword && has_following_alias(&tokens, i + 3),
                        from_table_keyword,
                    });
                    i += 3;
                    continue;
                }
            }
            update_from_stack(&mut from_stack, &tokens[i]);
            i += 1;
        }
    }
    matches
}

/// Find every unique BigQuery table or view reference named in `sql` for `connections`.
pub(crate) fn find_bigquery_refs(
    sql: &str,
    connections: &BTreeMap<String, &Connection>,
) -> Vec<BqTableRef> {
    let mut unique = BTreeSet::new();
    for m in find_matched_refs(sql, connections) {
        unique.insert(BqTableRef {
            alias: m.alias,
            dataset: m.dataset,
            table: m.table,
        });
    }
    unique.into_iter().collect()
}

/// Whether `sql` mentions identifier `alias` anywhere outside comments and string literals.
pub(super) fn sql_mentions_alias(sql: &str, alias: &str) -> bool {
    let (batches, _) = cli_batches_and_commands(sql.as_bytes());
    for batch in batches {
        let Ok(batch_str) = std::str::from_utf8(&batch.text) else {
            continue;
        };
        for tok in scan_sql_tokens(batch_str) {
            if tok
                .unquoted
                .as_deref()
                .is_some_and(|w| w.eq_ignore_ascii_case(alias))
            {
                return true;
            }
        }
    }
    false
}

/// Resolve a BigQuery table reference against the `(exact_table_name, table_type)` entries
/// fetched from `INFORMATION_SCHEMA.TABLES`: prefer an exact-case match, falling back to a
/// unique case-insensitive match only when unambiguous.
fn resolve_catalogue_entry<'a>(
    entries: &'a [(String, String)],
    asked: &str,
) -> Option<(&'a str, &'a str)> {
    if let Some((exact, ty)) = entries.iter().find(|(name, _)| name == asked) {
        return Some((exact.as_str(), ty.as_str()));
    }
    let mut ci = entries
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case(asked));
    let first = ci.next()?;
    if ci.next().is_some() {
        return None;
    }
    Some((first.0.as_str(), first.1.as_str()))
}

/// Replace every BigQuery view or external table named in `sql` with `bigquery_query(...)`
/// over the whole view/table, returning the rewritten SQL and deduplicated run-log notes.
///
/// `catalogue` maps `(alias_lower, dataset_lower)` to `(exact_table_name, table_type)`
/// pairs returned by BigQuery's `INFORMATION_SCHEMA.TABLES`.
pub(crate) fn rewrite_bigquery_views(
    sql: &str,
    connections: &BTreeMap<String, &Connection>,
    catalogue: &BTreeMap<(String, String), Vec<(String, String)>>,
) -> (String, Vec<String>) {
    if catalogue.is_empty() {
        return (sql.to_string(), Vec::new());
    }
    let matched = find_matched_refs(sql, connections);
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut notes = Vec::new();
    let mut noted = BTreeSet::new();

    for m in matched {
        let ds_key = (m.alias.to_ascii_lowercase(), m.dataset.to_ascii_lowercase());
        let Some(entries) = catalogue.get(&ds_key) else {
            continue;
        };
        let Some((exact_table, table_type)) = resolve_catalogue_entry(entries, &m.table) else {
            continue;
        };
        if !is_non_storage_table(table_type) {
            continue;
        }
        let remote_sql = format!(
            "SELECT * FROM {}",
            bq_table(&m.project, &m.dataset, exact_table)
        );
        let prefix = if m.from_table_keyword {
            "SELECT * FROM "
        } else {
            ""
        };
        let mut replacement = format!(
            "{prefix}bigquery_query({}, {})",
            literal(&m.alias),
            literal(&remote_sql)
        );
        if !m.has_alias {
            replacement.push_str(&format!(" AS {}", super::ident(&m.table)));
        }
        replacements.push((m.start, m.end, replacement));
        let note_key = (
            m.alias.to_ascii_lowercase(),
            m.dataset.to_ascii_lowercase(),
            exact_table.to_string(),
        );
        if noted.insert(note_key) {
            let kind_label = if table_type.eq_ignore_ascii_case("EXTERNAL") {
                "external table"
            } else {
                "view"
            };
            notes.push(format!(
                "BigQuery {kind_label} '{}.{}.{}' was read whole through bigquery_query(); \
                 filters in this step were not applied in BigQuery",
                m.alias, m.dataset, exact_table
            ));
        }
    }

    if replacements.is_empty() {
        return (sql.to_string(), Vec::new());
    }
    let mut out = String::with_capacity(sql.len() + replacements.len() * 64);
    let mut cursor = 0usize;
    for (start, end, replacement) in replacements {
        out.push_str(&sql[cursor..start]);
        out.push_str(&replacement);
        cursor = end;
    }
    out.push_str(&sql[cursor..]);
    (out, notes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bq_conn(project: &str, dataset: Option<&str>) -> Connection {
        Connection {
            r#type: ConnectionType::Bigquery,
            host: None,
            port: None,
            database: Some(project.to_string()),
            schema: dataset.map(str::to_string),
            path: None,
            read_only: Some(true),
            options: BTreeMap::new(),
            credentials: BTreeMap::new(),
        }
    }

    #[test]
    fn a_bigquery_view_named_in_sql_is_sent_as_a_query() {
        let conn = bq_conn("my-proj", Some("sales"));
        let connections = BTreeMap::from([("bq".to_string(), &conn)]);
        let non_tables = BTreeMap::from([(
            ("bq".into(), "sales".into()),
            vec![
                ("active_orders".into(), "VIEW".into()),
                ("ext_events".into(), "EXTERNAL".into()),
                ("Orders".into(), "BASE TABLE".into()),
                ("orders".into(), "VIEW".into()),
            ],
        )]);

        // Unaliased 3-part view reference gets AS "active_orders" so table-qualified columns bind.
        let sql = "CREATE OR REPLACE TABLE out AS\n\
                   SELECT active_orders.id\n\
                   FROM bq.sales.active_orders\n\
                   WHERE active_orders.total > 100;";
        let (rewritten, notes) = rewrite_bigquery_views(sql, &connections, &non_tables);
        assert_eq!(
            rewritten,
            "CREATE OR REPLACE TABLE out AS\n\
             SELECT active_orders.id\n\
             FROM bigquery_query('bq', 'SELECT * FROM `my-proj`.`sales`.`active_orders`') AS \"active_orders\"\n\
             WHERE active_orders.total > 100;"
        );
        assert_eq!(notes.len(), 1);
        assert!(
            notes[0].contains("bq.sales.active_orders")
                && notes[0].contains("not applied in BigQuery"),
            "{notes:?}"
        );

        // Explicit alias and implicit alias are preserved without adding a duplicate AS.
        let sql = "SELECT o.id, e.kind \
                   FROM bq.sales.active_orders AS o \
                   JOIN bq.sales.ext_events e ON o.id = e.order_id;";
        let (rewritten, notes) = rewrite_bigquery_views(sql, &connections, &non_tables);
        assert_eq!(
            rewritten,
            "SELECT o.id, e.kind \
             FROM bigquery_query('bq', 'SELECT * FROM `my-proj`.`sales`.`active_orders`') AS o \
             JOIN bigquery_query('bq', 'SELECT * FROM `my-proj`.`sales`.`ext_events`') e ON o.id = e.order_id;"
        );
        assert_eq!(notes.len(), 2);
        assert!(
            notes
                .iter()
                .any(|n| n.contains("external table 'bq.sales.ext_events'"))
        );

        // 2-part reference uses the connection's configured dataset (`schema:`).
        let sql = "SELECT * FROM bq.active_orders LIMIT 5;";
        let (rewritten, notes) = rewrite_bigquery_views(sql, &connections, &non_tables);
        assert_eq!(
            rewritten,
            "SELECT * FROM bigquery_query('bq', 'SELECT * FROM `my-proj`.`sales`.`active_orders`') AS \"active_orders\" LIMIT 5;"
        );
        assert_eq!(notes.len(), 1);

        // Base tables, comments and string literals are never rewritten.
        let sql = "-- FROM bq.sales.active_orders\n\
                   SELECT 'bq.sales.active_orders' AS label, t.id \
                   FROM bq.sales.base_orders t;";
        let (rewritten, notes) = rewrite_bigquery_views(sql, &connections, &non_tables);
        assert_eq!(rewritten, sql);
        assert!(notes.is_empty());

        // DDL/utility statements naming TABLE and comma-separated SELECT expressions are untouched.
        for untouched in [
            "DROP TABLE bq.sales.ext_events;",
            "CREATE OR REPLACE TABLE bq.sales.ext_events AS SELECT 1;",
            "DESCRIBE TABLE bq.sales.active_orders;",
            "COMMENT ON TABLE bq.sales.active_orders IS 'note';",
            "SELECT a, bq.active_orders FROM local_tbl AS bq;",
            "SELECT f(a, bq.active_orders) FROM local_tbl AS bq;",
        ] {
            let (rewritten, notes) = rewrite_bigquery_views(untouched, &connections, &non_tables);
            assert_eq!(rewritten, untouched, "should not rewrite: {untouched}");
            assert!(
                notes.is_empty(),
                "unexpected notes for {untouched}: {notes:?}"
            );
        }

        // Comma-joins inside FROM and standalone TABLE queries ARE rewritten.
        let sql = "SELECT * FROM local_t, bq.sales.active_orders WHERE id > 1;";
        let (rewritten, notes) = rewrite_bigquery_views(sql, &connections, &non_tables);
        assert_eq!(
            rewritten,
            "SELECT * FROM local_t, bigquery_query('bq', 'SELECT * FROM `my-proj`.`sales`.`active_orders`') AS \"active_orders\" WHERE id > 1;"
        );
        assert_eq!(notes.len(), 1);

        let sql = "TABLE bq.sales.active_orders;";
        let (rewritten, notes) = rewrite_bigquery_views(sql, &connections, &non_tables);
        assert_eq!(
            rewritten,
            "SELECT * FROM bigquery_query('bq', 'SELECT * FROM `my-proj`.`sales`.`active_orders`') AS \"active_orders\";"
        );
        assert_eq!(notes.len(), 1);

        // Verify the rewritten TABLE statement parses cleanly in DuckDB itself.
        let duck = crate::scratch_duckdb::open_in_memory().unwrap();
        let parsed: String = duck
            .query_row("SELECT json_serialize_sql(?)::VARCHAR", [&rewritten], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(
            parsed.contains("\"error\":false"),
            "rewritten TABLE query failed DuckDB parse: {parsed}"
        );

        // Case-insensitive unique match uses the catalogue's exact spelling in BigQuery
        // while keeping the caller's spelling for the DuckDB AS alias.
        let sql = "SELECT Active_Orders.id FROM bq.sales.Active_Orders;";
        let (rewritten, notes) = rewrite_bigquery_views(sql, &connections, &non_tables);
        assert_eq!(
            rewritten,
            "SELECT Active_Orders.id FROM bigquery_query('bq', 'SELECT * FROM `my-proj`.`sales`.`active_orders`') AS \"Active_Orders\";"
        );
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("bq.sales.active_orders"), "{notes:?}");

        // Exact-case match separates a base table `Orders` from a view `orders`.
        let sql = "SELECT * FROM bq.sales.Orders;";
        let (rewritten, notes) = rewrite_bigquery_views(sql, &connections, &non_tables);
        assert_eq!(rewritten, sql);
        assert!(notes.is_empty());

        let sql = "SELECT * FROM bq.sales.orders;";
        let (rewritten, notes) = rewrite_bigquery_views(sql, &connections, &non_tables);
        assert_eq!(
            rewritten,
            "SELECT * FROM bigquery_query('bq', 'SELECT * FROM `my-proj`.`sales`.`orders`') AS \"orders\";"
        );
        assert_eq!(notes.len(), 1);

        // Ambiguous case-only spelling (`ORDERS` matching both `Orders` and `orders`) is left alone.
        let sql = "SELECT * FROM bq.sales.ORDERS;";
        let (rewritten, notes) = rewrite_bigquery_views(sql, &connections, &non_tables);
        assert_eq!(rewritten, sql);
        assert!(notes.is_empty());

        // `sql_mentions_alias` detects bare aliases in SQL and ignores comments and strings.
        assert!(sql_mentions_alias("SELECT * FROM bq.sales.t", "bq"));
        assert!(!sql_mentions_alias("-- bq\nSELECT 'bq' FROM local_t", "bq"));
    }

    #[test]
    fn cross_dataset_foreign_keys_are_preserved_and_composite_ones_resolved() {
        let row = |cells: &[&str]| -> Row {
            cells
                .iter()
                .map(|c| (!c.is_empty()).then(|| c.to_string()))
                .collect()
        };
        let mut rows = vec![
            row(&[
                "C",
                "child",
                "BASE TABLE",
                "10",
                "1",
                "id",
                "INT64",
                "NO",
                "",
            ]),
            row(&[
                "C",
                "child",
                "BASE TABLE",
                "10",
                "2",
                "org_id",
                "INT64",
                "YES",
                "",
            ]),
            row(&[
                "C",
                "child",
                "BASE TABLE",
                "10",
                "3",
                "pa",
                "INT64",
                "YES",
                "",
            ]),
            row(&[
                "C",
                "child",
                "BASE TABLE",
                "10",
                "4",
                "pb",
                "STRING",
                "YES",
                "",
            ]),
            // Cross-dataset single-column FK already resolved via `ccu_single`.
            row(&[
                "F",
                "child.fk_org",
                "1",
                "sales",
                "child",
                "org_id",
                "shared",
                "orgs",
                "id",
            ]),
            // Cross-dataset composite FK using `__arc_pos:` placeholders.
            row(&[
                "F",
                "child.fk_comp",
                "1",
                "sales",
                "child",
                "pa",
                "shared",
                "parent_comp",
                "__arc_pos:2",
            ]),
            row(&[
                "F",
                "child.fk_comp",
                "2",
                "sales",
                "child",
                "pb",
                "shared",
                "parent_comp",
                "__arc_pos:1",
            ]),
        ];
        let mut parent_pks = BTreeMap::new();
        parent_pks.insert(
            ("shared".to_string(), "parent_comp".to_string(), 1),
            "pk_first".to_string(),
        );
        parent_pks.insert(
            ("shared".to_string(), "parent_comp".to_string(), 2),
            "pk_second".to_string(),
        );
        resolve_cross_dataset_fk_rows(&mut rows, &parent_pks);

        let facts = parse_bq_facts_rows("sales", rows).expect("facts");
        assert_eq!(facts.description.foreign_keys.len(), 2);
        let single = facts
            .description
            .foreign_keys
            .iter()
            .find(|fk| fk.to == "shared.orgs")
            .expect("single-column cross-dataset FK");
        assert_eq!(single.columns, vec!["org_id"]);
        assert_eq!(single.references, vec!["id"]);

        let comp = facts
            .description
            .foreign_keys
            .iter()
            .find(|fk| fk.to == "shared.parent_comp")
            .expect("composite cross-dataset FK");
        assert_eq!(comp.columns, vec!["pa", "pb"]);
        assert_eq!(comp.references, vec!["pk_second", "pk_first"]);
    }

    #[test]
    fn composite_foreign_key_rows_preserve_one_to_one_column_order() {
        let row = |cells: &[&str]| -> Row {
            cells
                .iter()
                .map(|c| (!c.is_empty()).then(|| c.to_string()))
                .collect()
        };
        let rows = vec![
            row(&[
                "C",
                "child",
                "BASE TABLE",
                "10",
                "1",
                "id",
                "INT64",
                "NO",
                "",
            ]),
            row(&[
                "C",
                "child",
                "BASE TABLE",
                "10",
                "2",
                "pa",
                "INT64",
                "YES",
                "",
            ]),
            row(&[
                "C",
                "child",
                "BASE TABLE",
                "10",
                "3",
                "pb",
                "STRING",
                "YES",
                "",
            ]),
            row(&[
                "F",
                "child.fk$1",
                "2",
                "sales",
                "child",
                "pb",
                "sales",
                "parent",
                "b",
            ]),
            row(&[
                "F",
                "child.fk$1",
                "1",
                "sales",
                "child",
                "pa",
                "sales",
                "parent",
                "a",
            ]),
        ];
        let facts = parse_bq_facts_rows("sales", rows).expect("parsed");
        assert_eq!(
            facts.description.foreign_keys,
            vec![ForeignKey {
                from: "sales.child".into(),
                columns: vec!["pa".into(), "pb".into()],
                to: "sales.parent".into(),
                references: vec!["a".into(), "b".into()],
            }]
        );
    }

    #[test]
    fn bigquery_quoting_escapes_backticks_quotes_and_backslashes() {
        assert_eq!(bq_ident("my-proj"), "`my-proj`");
        assert_eq!(bq_ident("a`b\\c"), "`a\\`b\\\\c`");
        assert_eq!(bq_table("my-proj", "ds", "tbl"), "`my-proj`.`ds`.`tbl`");
        assert_eq!(bq_literal("it's\\here\nnext"), "'it\\'s\\\\here\\nnext'");
    }

    #[test]
    fn bigquery_parent_literals_preserve_types_for_scalar_and_composite_keys() {
        // BigQuery column types win over DuckDB Parquet types (tested against VARCHAR
        // so each BigQuery match arm is exercised independently of DuckDB fallbacks).
        assert_eq!(
            bq_parent_literal("42", Some("STRING(64)"), "VARCHAR", true),
            "'42'"
        );
        assert_eq!(bq_parent_literal("42", Some("INT64"), "BIGINT", true), "42");
        assert_eq!(
            bq_parent_literal("DEADBEEF", Some("BYTES"), "BLOB", false),
            "FROM_HEX('DEADBEEF')"
        );
        assert_eq!(
            bq_parent_literal("a'b\\c", Some("BYTES"), "VARCHAR", false),
            "CAST('a\\'b\\\\c' AS BYTES)"
        );
        assert_eq!(
            bq_parent_literal("true", Some("BOOL"), "VARCHAR", false),
            "TRUE"
        );
        assert_eq!(
            bq_parent_literal("1", Some("BOOLEAN"), "VARCHAR", false),
            "TRUE"
        );
        assert_eq!(
            bq_parent_literal("false", Some("BOOL"), "VARCHAR", false),
            "FALSE"
        );
        assert_eq!(
            bq_parent_literal("0", Some("BOOL"), "VARCHAR", false),
            "FALSE"
        );
        assert_eq!(
            bq_parent_literal("maybe", Some("BOOL"), "VARCHAR", false),
            "CAST('maybe' AS BOOL)"
        );
        assert_eq!(
            bq_parent_literal("12.34", Some("NUMERIC(10, 2)"), "VARCHAR", false),
            "NUMERIC '12.34'"
        );
        assert_eq!(
            bq_parent_literal("56.78", Some("DECIMAL"), "VARCHAR", false),
            "NUMERIC '56.78'"
        );
        assert_eq!(
            bq_parent_literal(
                "999999999999.123456789",
                Some("BIGNUMERIC"),
                "VARCHAR",
                false
            ),
            "BIGNUMERIC '999999999999.123456789'"
        );
        assert_eq!(
            bq_parent_literal("1.23", Some("BIGDECIMAL"), "VARCHAR", false),
            "BIGNUMERIC '1.23'"
        );
        assert_eq!(
            bq_parent_literal("3.14", Some("FLOAT64"), "VARCHAR", false),
            "CAST('3.14' AS FLOAT64)"
        );
        assert_eq!(
            bq_parent_literal("2.71", Some("FLOAT"), "VARCHAR", false),
            "CAST('2.71' AS FLOAT64)"
        );
        assert_eq!(
            bq_parent_literal("2026-01-15", Some("DATE"), "VARCHAR", false),
            "DATE '2026-01-15'"
        );
        assert_eq!(
            bq_parent_literal("2026-01-15 08:30:00", Some("DATETIME"), "VARCHAR", false),
            "DATETIME '2026-01-15 08:30:00'"
        );
        assert_eq!(
            bq_parent_literal("08:30:00", Some("TIME"), "VARCHAR", false),
            "TIME '08:30:00'"
        );
        assert_eq!(
            bq_parent_literal(
                "2026-01-15 08:30:00+00",
                Some("TIMESTAMP"),
                "VARCHAR",
                false
            ),
            "TIMESTAMP '2026-01-15 08:30:00+00'"
        );
        // Composite tuple predicate combines typed literals cleanly.
        let tuple = format!(
            "({}, {})",
            bq_parent_literal("7", Some("INT64"), "BIGINT", true),
            bq_parent_literal("2026-01-15", Some("DATE"), "DATE", false),
        );
        assert_eq!(tuple, "(7, DATE '2026-01-15')");
        // DuckDB-type fallbacks when BigQuery column metadata is absent or empty.
        assert_eq!(
            bq_parent_literal("true", Some(""), "BOOLEAN", false),
            "TRUE"
        );
        assert_eq!(
            bq_parent_literal("12.34", None, "DECIMAL(10,2)", false),
            "NUMERIC '12.34'"
        );
        assert_eq!(
            bq_parent_literal("3.14", None, "DOUBLE", false),
            "CAST('3.14' AS FLOAT64)"
        );
        assert_eq!(
            bq_parent_literal("2.5", None, "FLOAT", false),
            "CAST('2.5' AS FLOAT64)"
        );
        assert_eq!(
            bq_parent_literal("2026-01-15", None, "DATE", false),
            "DATE '2026-01-15'"
        );
        assert_eq!(
            bq_parent_literal("08:30:00", None, "TIME", false),
            "TIME '08:30:00'"
        );
        assert_eq!(
            bq_parent_literal("2026-01-15 08:30:00+00", None, "TIMESTAMPTZ", false),
            "TIMESTAMP '2026-01-15 08:30:00+00'"
        );
        assert_eq!(
            bq_parent_literal(
                "2026-01-15 08:30:00+00",
                None,
                "TIMESTAMP WITH TIME ZONE",
                false
            ),
            "TIMESTAMP '2026-01-15 08:30:00+00'"
        );
        assert_eq!(
            bq_parent_literal("2026-01-15 08:30:00", None, "TIMESTAMP", false),
            "DATETIME '2026-01-15 08:30:00'"
        );
        assert_eq!(
            bq_parent_literal("plain", None, "VARCHAR", false),
            "'plain'"
        );
    }
}
