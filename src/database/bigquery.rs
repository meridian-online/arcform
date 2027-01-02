//! BigQuery browsing, dry-run byte estimation, sampling, and DuckDB SQL view rewriting.
//!
//! DuckDB's `bigquery` extension reads base tables directly through BigQuery's Storage
//! Read API, but cannot read views or external tables through it. Browsing therefore
//! reads metadata from `INFORMATION_SCHEMA` and `__TABLES__` through `bigquery_query`
//! (small catalogue queries that can still incur BigQuery's minimum on-demand billing
//! and are not counted against `--bytes`), checks every data query with `dry_run := true`
//! (which bills zero bytes, though BigQuery dry runs return only a lower bound for
//! external tables and DuckDB's extension exposes no `maximum_bytes_billed` option)
//! against the caller's byte limit before running it, and samples views with `LIMIT`
//! while base tables use `TABLESAMPLE SYSTEM`.
//!
//! In a DuckDB SQL step, check, measure, `only_if` condition or SQL hook that names a
//! BigQuery view or external table directly, [`rewrite_bigquery_views`] puts
//! `bigquery_query(...)` over the whole view in its place and returns a note recording
//! that the query's filters were not applied in BigQuery.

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

/// Escape the body of a backslash-escaping SQL string literal (`\` -> `\\`, `'` -> `\'`,
/// `\n` -> `\n`, `\r` -> `\r`) for BigQuery and Databricks.
pub(crate) fn bq_escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

/// A single-quoted BigQuery Standard SQL string literal.
pub(crate) fn bq_literal(value: &str) -> String {
    format!("'{}'", bq_escape(value))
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

/// Build a BigQuery `UNION ALL` metadata query listing tables, views and columns across
/// `datasets` in `project` in one round trip.
fn bq_list_union_sql(project: &str, datasets: &[String], include_meta: bool) -> String {
    let parts: Vec<String> = datasets
        .iter()
        .map(|dataset| {
            let ds_lit = bq_literal(dataset);
            let tables_view = bq_info_schema(project, dataset, "TABLES");
            let columns_view = bq_info_schema(project, dataset, "COLUMNS");
            if include_meta {
                let meta_view = bq_tables_meta(project, dataset);
                format!(
                    "SELECT {ds_lit} AS dataset_name, t.table_name, t.table_type, \
                     m.row_count, m.size_bytes, c.ordinal_position, c.column_name \
                     FROM {tables_view} t \
                     LEFT JOIN {meta_view} m ON m.table_id = t.table_name \
                     LEFT JOIN {columns_view} c ON c.table_name = t.table_name"
                )
            } else {
                format!(
                    "SELECT {ds_lit} AS dataset_name, t.table_name, t.table_type, \
                     CAST(NULL AS INT64) AS row_count, CAST(NULL AS INT64) AS size_bytes, \
                     c.ordinal_position, c.column_name \
                     FROM {tables_view} t \
                     LEFT JOIN {columns_view} c ON c.table_name = t.table_name"
                )
            }
        })
        .collect();
    format!(
        "SELECT dataset_name, table_name, table_type, row_count, size_bytes, \
         ordinal_position, column_name \
         FROM ({}) \
         ORDER BY dataset_name, table_name, ordinal_position",
        parts.join(" UNION ALL ")
    )
}

/// Build the `TimeLimit` error for `bq_list`, noting dataset progress and suggesting
/// `schema:` when an unscoped project timed out across multiple datasets.
fn bq_list_timeout_error(listed: usize, total: usize, scoped: bool) -> DatabaseError {
    if !scoped && total > 1 {
        DatabaseError::new(
            DatabaseErrorCode::TimeLimit,
            format!(
                "the database did not answer within the time limit (read {listed} of \
                 {total} datasets; set schema: on the connection to list one dataset)"
            ),
        )
    } else {
        time_limit()
    }
}

/// Build the error for a failed per-dataset listing in `bq_list`, naming the dataset and
/// suggesting `schema:` on unscoped multi-dataset connections so no dataset is ever
/// silently omitted.
fn bq_list_dataset_error(
    dataset: &str,
    err: DatabaseError,
    scoped: bool,
    total: usize,
) -> DatabaseError {
    if !scoped && total > 1 {
        DatabaseError::new(
            err.code,
            format!(
                "could not list BigQuery dataset '{dataset}': {} \
                 (set schema: on the connection to list one dataset)",
                err.message
            ),
        )
    } else {
        err
    }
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

/// Parse BigQuery's `total_bytes_processed` from `bigquery_query(..., dry_run := true)`.
/// Fails closed if the dry run returned no row, NULL, a negative value, or non-integer text.
pub(super) fn parse_bq_dry_run_bytes(raw: Option<&str>) -> Result<u64, DatabaseError> {
    let text = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            DatabaseError::new(
                DatabaseErrorCode::Failed,
                "BigQuery dry run returned no total_bytes_processed estimate",
            )
        })?;
    text.parse::<u64>().map_err(|_| {
        DatabaseError::new(
            DatabaseErrorCode::Failed,
            format!("BigQuery dry run returned an unreadable byte estimate: {text}"),
        )
    })
}

/// Estimate the bytes `sql` would process in BigQuery using `dry_run := true`, which
/// runs no query job and bills zero bytes.
pub(super) fn bq_dry_run_on(
    conn: &duckdb::Connection,
    alias: &str,
    sql: &str,
    clock: &Clock,
    secrets: &[String],
) -> Result<u64, DatabaseError> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    if clock.is_cancelled() {
        return Err(cancelled_error());
    }
    let Some(left) = clock.left() else {
        return Err(time_limit());
    };
    let timeout_ms = u64::try_from(left.as_millis()).unwrap_or(u64::MAX).max(1);
    let call = format!(
        "SELECT total_bytes_processed::VARCHAR FROM bigquery_query({}, {}, \
         dry_run := true, timeout_ms := {timeout_ms})",
        literal(alias),
        literal(sql)
    );
    let handle = conn.interrupt_handle();
    let fired = Arc::new(AtomicBool::new(false));
    let (done, wait) = mpsc::channel::<()>();
    let watcher = {
        let fired = Arc::clone(&fired);
        std::thread::spawn(move || {
            if wait.recv_timeout(left) == Err(mpsc::RecvTimeoutError::Timeout) {
                fired.store(true, Ordering::SeqCst);
                handle.interrupt();
            }
        })
    };
    let raw = crate::sql_tree::on_deep_stack(|| {
        conn.query_row(&call, [], |row| row.get::<_, Option<String>>(0))
    });
    drop(done);
    let _ = watcher.join();
    let raw = raw.map_err(|e| {
        let msg = e.to_string();
        if clock.is_cancelled() {
            cancelled_error()
        } else if fired.load(Ordering::SeqCst) || super::says_timed_out(&msg) {
            time_limit()
        } else {
            super::failed(&msg, secrets)
        }
    })?;
    parse_bq_dry_run_bytes(raw.as_deref())
}

/// Map a DuckDB-mode dry-run error on `alias.dataset.table` to `Refused` when BigQuery
/// rejects the unfiltered table scan because the table requires a partition filter.
fn map_duckdb_dry_run_error(
    err: DatabaseError,
    alias: &str,
    dataset: &str,
    table: &str,
) -> DatabaseError {
    if err.code == DatabaseErrorCode::Failed
        && err
            .message
            .to_ascii_lowercase()
            .contains("without a filter")
    {
        return DatabaseError::new(
            DatabaseErrorCode::Refused,
            format!(
                "arc cannot estimate BigQuery bytes for '{alias}.{dataset}.{table}' in \
                 DuckDB mode because BigQuery requires a partition filter; use --in \
                 database so your query's filter is part of the dry run"
            ),
        );
    }
    err
}

/// Look up BigQuery `(exact_table_name, table_type)` pairs for `names` in `project.dataset`
/// on an already-attached DuckDB session, bounded by `clock`.
fn bq_table_types_on(
    conn: &duckdb::Connection,
    alias: &str,
    project: &str,
    dataset: &str,
    names: &[&str],
    clock: &Clock,
    secrets: &[String],
) -> Result<Vec<(String, String)>, DatabaseError> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    if names.is_empty() {
        return Ok(Vec::new());
    }
    if clock.is_cancelled() {
        return Err(cancelled_error());
    }
    let Some(left) = clock.left() else {
        return Err(time_limit());
    };
    let timeout_ms = u64::try_from(left.as_millis()).unwrap_or(u64::MAX).max(1);
    let tables_view = bq_info_schema(project, dataset, "TABLES");
    let list = names
        .iter()
        .map(|name| bq_literal(&name.to_ascii_lowercase()))
        .collect::<Vec<_>>()
        .join(", ");
    let bq_sql = format!(
        "SELECT table_name, table_type FROM {tables_view} \
         WHERE LOWER(table_name) IN ({list})"
    );
    let call = format!(
        "SELECT table_name::VARCHAR, table_type::VARCHAR FROM bigquery_query({}, {}, \
         timeout_ms := {timeout_ms})",
        literal(alias),
        literal(&bq_sql)
    );
    let handle = conn.interrupt_handle();
    let fired = Arc::new(AtomicBool::new(false));
    let (done, wait) = mpsc::channel::<()>();
    let watcher = {
        let fired = Arc::clone(&fired);
        std::thread::spawn(move || {
            if wait.recv_timeout(left) == Err(mpsc::RecvTimeoutError::Timeout) {
                fired.store(true, Ordering::SeqCst);
                handle.interrupt();
            }
        })
    };
    let fetched = crate::sql_tree::on_deep_stack(|| -> duckdb::Result<Vec<(String, String)>> {
        let mut q = conn.prepare(&call)?;
        let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect()
    });
    drop(done);
    let _ = watcher.join();
    fetched.map_err(|e| {
        let msg = e.to_string();
        if clock.is_cancelled() {
            cancelled_error()
        } else if fired.load(Ordering::SeqCst) || super::says_timed_out(&msg) {
            time_limit()
        } else {
            super::failed(&msg, secrets)
        }
    })
}

/// Append an optional view-lookup failure note to a DuckDB query error so a user who
/// hits a Storage Read API view error sees why arc could not check `INFORMATION_SCHEMA`.
/// User-initiated cancellations are returned untouched.
pub(super) fn attach_view_lookup_note(err: DatabaseError, note: Option<&str>) -> DatabaseError {
    if err.code == DatabaseErrorCode::Cancelled {
        return err;
    }
    match note {
        Some(note) => DatabaseError::new(err.code, format!("{} ({note})", err.message)),
        None => err,
    }
}

/// Enforce `bytes_limit` and rewrite any referenced BigQuery views or external tables to
/// `bigquery_query(...)` before running a DuckDB-mode `SELECT` (`stmt`) against a DuckDB
/// session that has one or more BigQuery connections attached (and optionally the
/// Protocol's database attached as `__arc_protocol`).
///
/// Fails closed:
/// - Refuses if `stmt` references a Protocol view or macro whose definition transitively
///   mentions a BigQuery connection alias (so indirect scans cannot bypass the cap).
/// - Refuses if any BigQuery reference in `stmt` cannot be resolved to a named table.
/// - Sums `dry_run := true` estimates for every occurrence (not deduplicated) of a named
///   BigQuery table and returns `DatabaseErrorCode::ByteLimit` when the total exceeds
///   `bytes_limit`.
/// - Rewrites matched views, materialised views and external tables via
///   [`rewrite_bigquery_views`] using `INFORMATION_SCHEMA.TABLES` on the already-attached
///   session, leaving base tables unchanged. If a metadata lookup fails (other than
///   timeout or cancellation), returns the original SQL alongside a scrubbed note so the
///   caller can still read base tables while surfacing the lookup failure if the query fails.
pub(super) fn prepare_duckdb_bigquery_query(
    conn: &duckdb::Connection,
    bq_conns: &BTreeMap<String, &Connection>,
    stmt: &str,
    protocol: Option<&Path>,
    clock: &Clock,
    bytes_limit: u64,
    secrets: &[String],
) -> Result<(String, Option<String>), DatabaseError> {
    if bq_conns.is_empty() {
        return Ok((stmt.to_string(), None));
    }
    if let Some(protocol_path) = protocol {
        check_protocol_objects_over_bigquery(protocol_path, stmt, bq_conns, clock)?;
    }
    let (matches, unresolved) = find_matched_refs_detailed(stmt, bq_conns);
    if let Some(alias) = unresolved.first() {
        return Err(DatabaseError::new(
            DatabaseErrorCode::Refused,
            format!(
                "arc cannot estimate BigQuery bytes for this DuckDB query over '{alias}'; \
                 name each BigQuery table directly (as {alias}.<dataset>.<table>) or use \
                 --in database"
            ),
        ));
    }
    if matches.is_empty() {
        if let Some(alias) = bq_conns
            .keys()
            .find(|alias| sql_mentions_alias(stmt, alias))
        {
            return Err(DatabaseError::new(
                DatabaseErrorCode::Refused,
                format!(
                    "arc cannot estimate BigQuery bytes for this DuckDB query over '{alias}'; \
                     name each BigQuery table directly (as {alias}.<dataset>.<table>) or use \
                     --in database"
                ),
            ));
        }
        return Ok((stmt.to_string(), None));
    }
    // Fail closed per BigQuery connection: if a query mentions a second BigQuery alias
    // that produced zero resolved table references, refuse rather than silently skipping it.
    if let Some(alias) = bq_conns.keys().find(|alias| {
        !matches.iter().any(|m| m.alias.eq_ignore_ascii_case(alias))
            && sql_mentions_alias(stmt, alias)
    }) {
        return Err(DatabaseError::new(
            DatabaseErrorCode::Refused,
            format!(
                "arc cannot estimate BigQuery bytes for this DuckDB query over '{alias}'; \
                 name each BigQuery table directly (as {alias}.<dataset>.<table>) or use \
                 --in database"
            ),
        ));
    }
    let mut total_bytes = 0u64;
    for m in &matches {
        let dry_sql = format!(
            "SELECT * FROM {}",
            bq_table(&m.project, &m.dataset, &m.table)
        );
        let estimated = bq_dry_run_on(conn, &m.alias, &dry_sql, clock, secrets)
            .map_err(|e| map_duckdb_dry_run_error(e, &m.alias, &m.dataset, &m.table))?;
        total_bytes = total_bytes.saturating_add(estimated);
        if total_bytes > bytes_limit {
            return Err(byte_limit_error(total_bytes, bytes_limit));
        }
    }
    // Rewrite any referenced BigQuery views or external tables to `bigquery_query(...)`
    // so DuckDB does not attempt to scan them through the Storage Read API.
    let mut by_dataset: BTreeMap<(&str, &str, &str), Vec<&str>> = BTreeMap::new();
    for m in &matches {
        by_dataset
            .entry((m.alias.as_str(), m.project.as_str(), m.dataset.as_str()))
            .or_default()
            .push(m.table.as_str());
    }
    let mut catalogue: BTreeMap<(String, String), Vec<(String, String)>> = BTreeMap::new();
    let mut lookup_warnings: Vec<String> = Vec::new();
    for ((alias, project, dataset), names) in by_dataset {
        match bq_table_types_on(conn, alias, project, dataset, &names, clock, secrets) {
            Ok(found) if !found.is_empty() => {
                let entry = catalogue
                    .entry((alias.to_ascii_lowercase(), dataset.to_string()))
                    .or_default();
                for pair in found {
                    if !entry.contains(&pair) {
                        entry.push(pair);
                    }
                }
            }
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.code,
                    DatabaseErrorCode::Cancelled | DatabaseErrorCode::TimeLimit
                ) =>
            {
                return Err(err);
            }
            Err(err) => {
                lookup_warnings.push(format!(
                    "could not check whether BigQuery tables in '{alias}.{dataset}' are views \
                     or external tables: {}",
                    err.message
                ));
            }
        }
    }
    let lookup_note = (!lookup_warnings.is_empty()).then(|| lookup_warnings.join("; "));
    if catalogue.is_empty() {
        return Ok((stmt.to_string(), lookup_note));
    }
    if clock.is_cancelled() {
        return Err(cancelled_error());
    }
    let Some(left) = clock.left() else {
        return Err(time_limit());
    };
    let timeout_ms = u64::try_from(left.as_millis()).unwrap_or(u64::MAX).max(1);
    let (rewritten, _) =
        rewrite_bigquery_views_with_timeout(stmt, bq_conns, &catalogue, Some(timeout_ms));
    Ok((rewritten, lookup_note))
}

/// Refuse if `stmt` references any view or macro in the Protocol's DuckDB file whose
/// definition transitively references one of `bq_conns` (or calls a `bigquery_*` function
/// such as `bigquery_query` or `bigquery_scan`).
///
/// Opens `protocol_path` read-only on a separate local-only in-memory DuckDB connection
/// (never attaching BigQuery) under `clock`'s interrupt watcher so reading
/// `duckdb_views()`/`duckdb_functions()` cannot trigger remote BigQuery catalogue calls
/// and always honours cancellation and timeouts. Fails closed if the Protocol's
/// view/macro catalogue cannot be read.
fn check_protocol_objects_over_bigquery(
    protocol_path: &Path,
    stmt: &str,
    bq_conns: &BTreeMap<String, &Connection>,
    clock: &Clock,
) -> Result<(), DatabaseError> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ObjKind {
        View,
        Macro,
    }

    if clock.is_cancelled() {
        return Err(cancelled_error());
    }
    if !protocol_path.is_file() {
        return Err(DatabaseError::new(
            DatabaseErrorCode::Unreachable,
            format!("no protocol database file at {}", protocol_path.display()),
        ));
    }
    let Some(left) = clock.left() else {
        return Err(time_limit());
    };
    let local_conn = crate::scratch_duckdb::open_in_memory().map_err(|e| {
        DatabaseError::new(
            DatabaseErrorCode::Failed,
            format!("could not read Protocol view/macro definitions for BigQuery byte cap: {e}"),
        )
    })?;
    let path_str = protocol_path.to_str().ok_or_else(|| {
        DatabaseError::new(
            DatabaseErrorCode::Failed,
            "could not read Protocol view/macro definitions for BigQuery byte cap: \
             protocol path is not valid UTF-8",
        )
    })?;
    let attach_sql = format!("ATTACH {} AS __arc_protocol (READ_ONLY)", literal(path_str));
    let handle = local_conn.interrupt_handle();
    let fired = Arc::new(AtomicBool::new(false));
    let (done, wait) = mpsc::channel::<()>();
    let watcher = {
        let fired = Arc::clone(&fired);
        std::thread::spawn(move || {
            if wait.recv_timeout(left) == Err(mpsc::RecvTimeoutError::Timeout) {
                fired.store(true, Ordering::SeqCst);
                handle.interrupt();
            }
        })
    };
    let read_result = (|| -> duckdb::Result<Vec<(ObjKind, String, String, String)>> {
        local_conn.execute_batch(&attach_sql)?;
        let mut defs = Vec::new();
        for (kind, query) in [
            (
                ObjKind::View,
                "SELECT schema_name::VARCHAR, view_name::VARCHAR, sql::VARCHAR \
                 FROM duckdb_views() \
                 WHERE database_name = '__arc_protocol' AND NOT internal AND sql IS NOT NULL",
            ),
            (
                ObjKind::Macro,
                "SELECT schema_name::VARCHAR, function_name::VARCHAR, macro_definition::VARCHAR \
                 FROM duckdb_functions() \
                 WHERE database_name = '__arc_protocol' \
                   AND function_type IN ('macro', 'table_macro') \
                   AND macro_definition IS NOT NULL",
            ),
        ] {
            let mut q = local_conn.prepare(query)?;
            let rows = q.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for row in rows {
                let (schema, name, sql) = row?;
                defs.push((kind, schema, name, sql));
            }
        }
        Ok(defs)
    })();
    drop(done);
    let _ = watcher.join();
    let defs = read_result.map_err(|e| {
        if clock.is_cancelled() {
            cancelled_error()
        } else if fired.load(Ordering::SeqCst) {
            time_limit()
        } else {
            DatabaseError::new(
                DatabaseErrorCode::Failed,
                format!(
                    "could not read Protocol view/macro definitions for BigQuery byte cap: {e}"
                ),
            )
        }
    })?;
    if defs.is_empty() {
        return Ok(());
    }
    // Fixed-point closure: mark every Protocol view/macro that directly or transitively
    // mentions any BigQuery connection alias or calls a `bigquery_*` function.
    let mut touches_bq: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut changed = true;
    while changed {
        changed = false;
        for (_, schema_name, obj_name, sql) in &defs {
            let schema_lower = schema_name.to_ascii_lowercase();
            let key = (schema_lower.clone(), obj_name.to_ascii_lowercase());
            if touches_bq.contains_key(&key) {
                continue;
            }
            if let Some(alias) = bq_conns.keys().find(|alias| sql_mentions_alias(sql, alias)) {
                touches_bq.insert(key, alias.clone());
                changed = true;
                continue;
            }
            if let Some(fn_alias) = bigquery_function_connection(sql, bq_conns) {
                touches_bq.insert(key, fn_alias);
                changed = true;
                continue;
            }
            let transitive = touches_bq
                .iter()
                .find(|((dep_schema, dep_name), _)| {
                    sql_mentions_alias(sql, dep_name)
                        && (dep_schema == "main"
                            || dep_schema == &schema_lower
                            || sql_mentions_alias(sql, dep_schema))
                })
                .map(|(_, alias)| alias.clone());
            if let Some(alias) = transitive {
                touches_bq.insert(key, alias);
                changed = true;
            }
        }
    }
    for (kind, schema_name, obj_name, _) in &defs {
        let key = (
            schema_name.to_ascii_lowercase(),
            obj_name.to_ascii_lowercase(),
        );
        let Some(alias) = touches_bq.get(&key) else {
            continue;
        };
        let used = match kind {
            ObjKind::View => sql_uses_protocol_view(stmt, schema_name, obj_name),
            ObjKind::Macro => sql_calls_protocol_macro(stmt, schema_name, obj_name),
        };
        if used {
            let qualified = if schema_name.eq_ignore_ascii_case("main") {
                obj_name.clone()
            } else {
                format!("{schema_name}.{obj_name}")
            };
            return Err(DatabaseError::new(
                DatabaseErrorCode::Refused,
                format!(
                    "arc cannot estimate BigQuery bytes through Protocol view or macro \
                     '{qualified}' (which reads BigQuery connection '{alias}'); name the \
                     BigQuery tables directly or use --in database"
                ),
            ));
        }
    }
    Ok(())
}

/// If `sql` calls any `bigquery_*` function (such as `bigquery_query('bq', ...)` or
/// `bigquery_scan(...)`), return the matching BigQuery alias (or `"bigquery"` when no
/// alias literal is identified).
fn bigquery_function_connection(
    sql: &str,
    bq_conns: &BTreeMap<String, &Connection>,
) -> Option<String> {
    let (batches, _) = cli_batches_and_commands(sql.as_bytes());
    for batch in batches {
        let Ok(batch_str) = std::str::from_utf8(&batch.text) else {
            continue;
        };
        let tokens = scan_sql_tokens(batch_str);
        for (i, tok) in tokens.iter().enumerate() {
            let Some(name) = tok.unquoted.as_deref() else {
                continue;
            };
            if name.to_ascii_lowercase().starts_with("bigquery_")
                && tokens.get(i + 1).is_some_and(|next| next.raw == "(")
            {
                if let Some(arg) = tokens.get(i + 2)
                    && arg.raw.starts_with('\'')
                    && arg.raw.ends_with('\'')
                    && arg.raw.len() >= 2
                {
                    let inner = arg.raw[1..arg.raw.len() - 1].replace("''", "'");
                    if let Some(found) = bq_conns.keys().find(|k| k.eq_ignore_ascii_case(&inner)) {
                        return Some(found.clone());
                    }
                }
                return Some(
                    bq_conns
                        .keys()
                        .next()
                        .cloned()
                        .unwrap_or_else(|| "bigquery".to_string()),
                );
            }
        }
    }
    None
}

/// Whether token `i` immediately follows a DuckDB statement-style table opener
/// (`SUMMARIZE`, `SUMMARIZE TABLE`, `PIVOT`, `UNPIVOT`, `PIVOT_WIDER`, `PIVOT_LONGER`)
/// whose target cannot be rewritten in place but still reads the named relation.
fn opens_duckdb_table_statement(tokens: &[SpanToken<'_>], i: usize) -> bool {
    let Some(prev) = i.checked_sub(1).and_then(|k| tokens.get(k)) else {
        return false;
    };
    if is_keyword(
        prev,
        &[
            "SUMMARIZE",
            "PIVOT",
            "UNPIVOT",
            "PIVOT_WIDER",
            "PIVOT_LONGER",
        ],
    ) {
        return true;
    }
    is_keyword(prev, &["TABLE"])
        && i.checked_sub(2)
            .and_then(|k| tokens.get(k))
            .is_some_and(|prev2| is_keyword(prev2, &["SUMMARIZE"]))
}

/// Whether `stmt` references local Protocol view `schema_name.view_name` in
/// table-reference position (accepting unqualified and `__arc_protocol.<view>` only for
/// `main`, and `<schema>.<view>` / `__arc_protocol.<schema>.<view>` for any schema),
/// ignoring qualified references on other catalogues such as `bq.sales.<view_name>` as
/// well as column names, aliases, and derived-table `SELECT` lists.
fn sql_uses_protocol_view(stmt: &str, schema_name: &str, view_name: &str) -> bool {
    let is_main = schema_name.eq_ignore_ascii_case("main");
    let (batches, _) = cli_batches_and_commands(stmt.as_bytes());
    for batch in batches {
        let Ok(batch_str) = std::str::from_utf8(&batch.text) else {
            continue;
        };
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
            if (opener != RefOpener::None || opens_duckdb_table_statement(&tokens, i))
                && tokens[i].is_ident
                && !is_keyword(&tokens[i], ENDS_FROM_CLAUSE)
            {
                let mut parts: Vec<&str> = Vec::new();
                let mut j = i;
                while j < tokens.len() && tokens[j].is_ident {
                    if let Some(name) = tokens[j].unquoted.as_deref() {
                        parts.push(name);
                    }
                    if tokens.get(j + 1).is_some_and(|t| t.raw == ".")
                        && tokens.get(j + 2).is_some_and(|t| t.is_ident)
                    {
                        j += 2;
                    } else {
                        break;
                    }
                }
                let followed_by_call = tokens.get(j + 1).is_some_and(|t| t.raw == "(");
                if !followed_by_call {
                    let is_protocol_view = match parts.as_slice() {
                        [v] => is_main && v.eq_ignore_ascii_case(view_name),
                        [s, v] => {
                            (s.eq_ignore_ascii_case(schema_name)
                                || (is_main && s.eq_ignore_ascii_case("__arc_protocol")))
                                && v.eq_ignore_ascii_case(view_name)
                        }
                        [c, s, v] => {
                            c.eq_ignore_ascii_case("__arc_protocol")
                                && s.eq_ignore_ascii_case(schema_name)
                                && v.eq_ignore_ascii_case(view_name)
                        }
                        _ => false,
                    };
                    if is_protocol_view {
                        return true;
                    }
                }
                i = j + 1;
                continue;
            }
            update_from_stack(&mut from_stack, &tokens, i);
            i += 1;
        }
    }
    false
}

/// Whether `stmt` invokes local Protocol macro `schema_name.macro_name` as a function or
/// table-function call (`macro_name(...)` / `__arc_protocol.macro_name(...)` for `main`,
/// and `<schema>.macro_name(...)` / `__arc_protocol.<schema>.macro_name(...)` for any
/// schema).
fn sql_calls_protocol_macro(stmt: &str, schema_name: &str, macro_name: &str) -> bool {
    let is_main = schema_name.eq_ignore_ascii_case("main");
    let (batches, _) = cli_batches_and_commands(stmt.as_bytes());
    for batch in batches {
        let Ok(batch_str) = std::str::from_utf8(&batch.text) else {
            continue;
        };
        let tokens = scan_sql_tokens(batch_str);
        for (i, tok) in tokens.iter().enumerate() {
            if !tok
                .unquoted
                .as_deref()
                .is_some_and(|w| w.eq_ignore_ascii_case(macro_name))
            {
                continue;
            }
            if tokens.get(i + 1).is_none_or(|next| next.raw != "(") {
                continue;
            }
            let valid_qual = if i >= 2 && tokens[i - 1].raw == "." {
                let prev = tokens[i - 2].unquoted.as_deref().unwrap_or_default();
                if i >= 4 && tokens[i - 3].raw == "." {
                    let prev2 = tokens[i - 4].unquoted.as_deref().unwrap_or_default();
                    prev2.eq_ignore_ascii_case("__arc_protocol")
                        && prev.eq_ignore_ascii_case(schema_name)
                } else {
                    prev.eq_ignore_ascii_case(schema_name)
                        || (is_main && prev.eq_ignore_ascii_case("__arc_protocol"))
                }
            } else {
                is_main
            };
            if valid_qual {
                return true;
            }
        }
    }
    false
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
        let raw = rows.first().and_then(|row| opt(row, 0));
        parse_bq_dry_run_bytes(raw.as_deref())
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
    /// Combines all visible datasets into one `UNION ALL` metadata query so multi-dataset
    /// projects finish in a single BigQuery round trip, falling back to per-dataset
    /// queries when datasets span locations or a dataset lacks `__TABLES__` access.
    pub(super) fn bq_list(&self, clock: &Clock) -> Result<(Vec<Row>, Vec<Row>), DatabaseError> {
        let project = self.bq_project()?.to_string();
        let scoped = self.connection.schema.is_some();
        let datasets = self.bq_datasets(clock)?;
        if datasets.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }

        let mut all_tables = Vec::new();
        let mut all_columns = Vec::new();
        let mut append_rows = |rows: Vec<Row>| {
            let mut seen_tables = BTreeSet::new();
            for row in rows {
                let dataset_name = text(&row, 0);
                let table_name = text(&row, 1);
                let table_type = text(&row, 2);
                if seen_tables.insert((dataset_name.clone(), table_name.clone())) {
                    let is_view = matches!(
                        table_type.to_ascii_uppercase().as_str(),
                        "VIEW" | "MATERIALIZED VIEW"
                    );
                    let kind_word = if is_view { "VIEW" } else { "BASE TABLE" };
                    let (rows_est, bytes_est) = if is_view {
                        (None, None)
                    } else {
                        (opt(&row, 3), opt(&row, 4))
                    };
                    all_tables.push(vec![
                        Some(dataset_name.clone()),
                        Some(table_name.clone()),
                        Some(kind_word.to_string()),
                        rows_est,
                        bytes_est,
                    ]);
                }
                if let Some(col_name) = opt(&row, 6) {
                    all_columns.push(vec![
                        Some(dataset_name),
                        Some(table_name),
                        opt(&row, 5),
                        Some(col_name),
                    ]);
                }
            }
        };

        // Fast path for multi-dataset projects: list all datasets in one combined BigQuery job.
        if datasets.len() > 1 {
            let union_with_meta = bq_list_union_sql(&project, &datasets, true);
            match self.bq_rows(clock, &union_with_meta) {
                Ok(rows) => {
                    append_rows(rows);
                    return Ok((all_tables, all_columns));
                }
                Err(e) if e.code == DatabaseErrorCode::Cancelled => return Err(e),
                Err(e) if e.code == DatabaseErrorCode::TimeLimit => {
                    return Err(bq_list_timeout_error(0, datasets.len(), scoped));
                }
                Err(_) => {}
            }
        }

        // Single-dataset path and multi-dataset fallback (handles multi-location projects
        // or datasets without `__TABLES__`, failing closed if any dataset cannot be listed).
        let total_datasets = datasets.len();
        let mut listed_datasets = 0usize;
        for dataset in &datasets {
            if clock.is_cancelled() {
                return Err(cancelled_error());
            }
            if clock.left().is_none() {
                return Err(bq_list_timeout_error(
                    listed_datasets,
                    total_datasets,
                    scoped,
                ));
            }
            let one_with_meta = bq_list_union_sql(&project, std::slice::from_ref(dataset), true);
            let rows = match self.bq_rows(clock, &one_with_meta) {
                Ok(rows) => Ok(rows),
                Err(e) if e.code == DatabaseErrorCode::Cancelled => return Err(e),
                Err(e) if e.code == DatabaseErrorCode::TimeLimit => {
                    return Err(bq_list_timeout_error(
                        listed_datasets,
                        total_datasets,
                        scoped,
                    ));
                }
                Err(_) => {
                    let one_no_meta =
                        bq_list_union_sql(&project, std::slice::from_ref(dataset), false);
                    match self.bq_rows(clock, &one_no_meta) {
                        Ok(rows) => Ok(rows),
                        Err(e) if e.code == DatabaseErrorCode::Cancelled => return Err(e),
                        Err(e) if e.code == DatabaseErrorCode::TimeLimit => {
                            return Err(bq_list_timeout_error(
                                listed_datasets,
                                total_datasets,
                                scoped,
                            ));
                        }
                        Err(e) => Err(e),
                    }
                }
            };
            match rows {
                Ok(rows) => {
                    listed_datasets += 1;
                    append_rows(rows);
                }
                Err(e) => return Err(bq_list_dataset_error(dataset, e, scoped, total_datasets)),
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

/// Keywords that end a `FROM` clause at the same parenthesis level. `ON` and `USING`
/// stay inside the `FROM` clause so a comma join after `ON a.id = b.id, bq.ds.t` is
/// still recognised; parentheses immediately after `ON` or `USING` push `false` onto
/// `from_stack`, so commas inside `USING (a, b)` or `ON (a, b)` are ignored.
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
    if prev.raw == "," || prev.raw == "(" {
        return if in_from {
            RefOpener::FromOrJoin
        } else {
            RefOpener::None
        };
    }
    if is_keyword(prev, &["FROM", "JOIN"]) {
        return RefOpener::FromOrJoin;
    }
    // `MERGE INTO ... USING <bq.ds.view>` and `DELETE FROM ... USING <bq.ds.view>` name
    // a table source right after `USING`, whereas `JOIN ... USING (cols)` is followed by
    // `(` and DuckDB's `USING SAMPLE 10%` is not followed by `.`.
    if is_keyword(prev, &["USING"]) && tokens.get(prev_idx + 2).is_some_and(|t| t.raw == ".") {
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

/// Advance the per-parenthesis `FROM`-clause stack for `tokens[idx]`.
fn update_from_stack(from_stack: &mut Vec<bool>, tokens: &[SpanToken<'_>], idx: usize) {
    let tok = &tokens[idx];
    if tok.raw == "(" {
        // Parenthesised joins such as `FROM (a JOIN b ON ...)` inherit `in_from` when
        // opened right after FROM, JOIN, `,`, or `(`; subqueries reset it on `SELECT`.
        let inherit = *from_stack.last().unwrap_or(&false)
            && idx > 0
            && (tokens[idx - 1].raw == ","
                || tokens[idx - 1].raw == "("
                || is_keyword(&tokens[idx - 1], &["FROM", "JOIN"]));
        from_stack.push(inherit);
    } else if tok.raw == ")" {
        if from_stack.len() > 1 {
            from_stack.pop();
        }
    } else if tok.raw == ";" {
        if let Some(top) = from_stack.last_mut() {
            *top = false;
        }
    } else if is_keyword(tok, &["FROM", "JOIN"]) {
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
    find_matched_refs_detailed(sql, connections).0
}

fn find_matched_refs_detailed(
    sql: &str,
    connections: &BTreeMap<String, &Connection>,
) -> (Vec<MatchedRef>, Vec<String>) {
    let bq_conns: BTreeMap<String, (&str, &Connection)> = connections
        .iter()
        .filter(|(_, c)| c.r#type == ConnectionType::Bigquery && c.database.is_some())
        .map(|(name, c)| (name.to_ascii_lowercase(), (name.as_str(), *c)))
        .collect();
    if bq_conns.is_empty() {
        return (Vec::new(), Vec::new());
    }

    // Respect DuckDB CLI dot commands and `#` lines by scanning only SQL batch ranges,
    // mapping token offsets back through `batch.origin` so CRLF files stay byte-exact.
    let (batches, _) = cli_batches_and_commands(sql.as_bytes());
    let mut matches = Vec::new();
    let mut unresolved = Vec::new();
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
                if opens_duckdb_table_statement(&tokens, i)
                    && let Some(first_name) = tokens[i].unquoted.as_deref()
                    && let Some(&(orig_alias, _)) = bq_conns.get(&first_name.to_ascii_lowercase())
                    && !unresolved
                        .iter()
                        .any(|u: &String| u.eq_ignore_ascii_case(orig_alias))
                {
                    unresolved.push(orig_alias.to_string());
                }
                update_from_stack(&mut from_stack, &tokens, i);
                i += 1;
                continue;
            }
            let from_table_keyword = opener == RefOpener::StandaloneTable;
            let span_start_token = if from_table_keyword { i - 1 } else { i };
            let Some(first_name) = tokens[i].unquoted.as_deref() else {
                update_from_stack(&mut from_stack, &tokens, i);
                i += 1;
                continue;
            };
            let Some(&(orig_alias, conn)) = bq_conns.get(&first_name.to_ascii_lowercase()) else {
                update_from_stack(&mut from_stack, &tokens, i);
                i += 1;
                continue;
            };
            let Some(project) = conn.database.as_deref() else {
                update_from_stack(&mut from_stack, &tokens, i);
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
            // A BigQuery alias appeared in table-factor position without resolving to a
            // named table (e.g. missing dataset on an unscoped connection, or a table
            // function call): record it so callers can fail closed.
            unresolved.push(orig_alias.to_string());
            update_from_stack(&mut from_stack, &tokens, i);
            i += 1;
        }
    }
    (matches, unresolved)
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
/// `catalogue` maps `(alias_lower, exact_dataset)` to deduplicated
/// `(exact_table_name, table_type)` pairs returned by BigQuery's `INFORMATION_SCHEMA.TABLES`.
pub(crate) fn rewrite_bigquery_views(
    sql: &str,
    connections: &BTreeMap<String, &Connection>,
    catalogue: &BTreeMap<(String, String), Vec<(String, String)>>,
) -> (String, Vec<String>) {
    rewrite_bigquery_views_with_timeout(sql, connections, catalogue, None)
}

/// Like [`rewrite_bigquery_views`], appending `, timeout_ms := <ms>` to each emitted
/// `bigquery_query(...)` call when `timeout_ms` is `Some` (used by `arc database`
/// browsing so server-side query timeouts apply to rewritten views as well).
fn rewrite_bigquery_views_with_timeout(
    sql: &str,
    connections: &BTreeMap<String, &Connection>,
    catalogue: &BTreeMap<(String, String), Vec<(String, String)>>,
    timeout_ms: Option<u64>,
) -> (String, Vec<String>) {
    if catalogue.is_empty() {
        return (sql.to_string(), Vec::new());
    }
    let matched = find_matched_refs(sql, connections);
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut notes = Vec::new();
    let mut noted = BTreeSet::new();

    for m in matched {
        let ds_key = (m.alias.to_ascii_lowercase(), m.dataset.clone());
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
        let timeout_arg = match timeout_ms {
            Some(ms) => format!(", timeout_ms := {ms}"),
            None => String::new(),
        };
        let mut replacement = format!(
            "{prefix}bigquery_query({}, {}{timeout_arg})",
            literal(&m.alias),
            literal(&remote_sql)
        );
        if !m.has_alias {
            replacement.push_str(&format!(" AS {}", super::ident(&m.table)));
        }
        replacements.push((m.start, m.end, replacement));
        let note_key = (
            m.alias.to_ascii_lowercase(),
            m.dataset.clone(),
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

        // MERGE INTO ... USING and DELETE FROM ... USING rewrite BigQuery view sources,
        // while JOIN ... USING (cols) and USING SAMPLE leave their arguments untouched.
        let merge_sql = "MERGE INTO local_orders t \
                         USING bq.sales.active_orders s ON t.id = s.id \
                         WHEN NOT MATCHED THEN INSERT VALUES (s.id);";
        let (rewritten_merge, merge_notes) =
            rewrite_bigquery_views(merge_sql, &connections, &non_tables);
        assert_eq!(
            rewritten_merge,
            "MERGE INTO local_orders t \
             USING bigquery_query('bq', 'SELECT * FROM `my-proj`.`sales`.`active_orders`') s ON t.id = s.id \
             WHEN NOT MATCHED THEN INSERT VALUES (s.id);"
        );
        assert_eq!(merge_notes.len(), 1);

        let delete_sql = "DELETE FROM local_orders USING bq.sales.active_orders WHERE local_orders.id = active_orders.id;";
        let (rewritten_delete, delete_notes) =
            rewrite_bigquery_views(delete_sql, &connections, &non_tables);
        assert_eq!(
            rewritten_delete,
            "DELETE FROM local_orders USING bigquery_query('bq', 'SELECT * FROM `my-proj`.`sales`.`active_orders`') AS \"active_orders\" WHERE local_orders.id = active_orders.id;"
        );
        assert_eq!(delete_notes.len(), 1);

        let join_using = "SELECT * FROM local_a JOIN local_b USING (id);";
        let (rewritten_ju, notes_ju) =
            rewrite_bigquery_views(join_using, &connections, &non_tables);
        assert_eq!(rewritten_ju, join_using);
        assert!(notes_ju.is_empty());

        // Even if a connection alias is named `sample`, `USING SAMPLE 10%` is not a table ref.
        let sample_conns = BTreeMap::from([("sample".to_string(), &conn)]);
        let (sample_matches, sample_unresolved) =
            find_matched_refs_detailed("SELECT * FROM local_t USING SAMPLE 10%;", &sample_conns);
        assert!(sample_matches.is_empty());
        assert!(sample_unresolved.is_empty());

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

        // Parenthesised joins find and rewrite both sides, and self-joins keep both
        // occurrences for per-scan byte estimation.
        let sql =
            "SELECT * FROM (bq.sales.active_orders a JOIN bq.sales.ext_events b ON a.id = b.id);";
        let (matched, unresolved) = find_matched_refs_detailed(sql, &connections);
        assert_eq!(matched.len(), 2);
        assert!(unresolved.is_empty());
        let (rewritten, notes) = rewrite_bigquery_views(sql, &connections, &non_tables);
        assert_eq!(
            rewritten,
            "SELECT * FROM (bigquery_query('bq', 'SELECT * FROM `my-proj`.`sales`.`active_orders`') a JOIN bigquery_query('bq', 'SELECT * FROM `my-proj`.`sales`.`ext_events`') b ON a.id = b.id);"
        );
        assert_eq!(notes.len(), 2);

        let self_join =
            "SELECT * FROM bq.sales.active_orders a JOIN bq.sales.active_orders b ON a.id = b.id;";
        let (matched, unresolved) = find_matched_refs_detailed(self_join, &connections);
        assert_eq!(matched.len(), 2);
        assert!(unresolved.is_empty());

        // Comma join after a JOIN's ON/USING clause is still matched and rewritten.
        let after_on = "SELECT * FROM bq.sales.active_orders x JOIN local_t y ON x.id = y.id, bq.sales.ext_events z;";
        let (matched, unresolved) = find_matched_refs_detailed(after_on, &connections);
        assert_eq!(matched.len(), 2);
        assert!(unresolved.is_empty());
        let (rewritten, notes) = rewrite_bigquery_views(after_on, &connections, &non_tables);
        assert!(rewritten.contains("active_orders") && rewritten.contains("ext_events"));
        assert_eq!(notes.len(), 2);

        // Dataset casing is preserved so `Sales.orders` (base table) and `sales.orders` (view)
        // stay distinct.
        let mut cased = non_tables.clone();
        cased.insert(
            ("bq".into(), "Sales".into()),
            vec![("orders".into(), "BASE TABLE".into())],
        );
        let sql = "SELECT * FROM bq.Sales.orders JOIN bq.sales.orders ON true;";
        let (rewritten, notes) = rewrite_bigquery_views(sql, &connections, &cased);
        assert_eq!(
            rewritten,
            "SELECT * FROM bq.Sales.orders JOIN bigquery_query('bq', 'SELECT * FROM `my-proj`.`sales`.`orders`') AS \"orders\" ON true;"
        );
        assert_eq!(notes.len(), 1);

        // An unscoped connection seeing a 2-part ref marks it unresolved so byte-cap
        // enforcement fails closed rather than silently skipping it.
        let unscoped = bq_conn("my-proj", None);
        let unscoped_conns = BTreeMap::from([("bq".to_string(), &unscoped)]);
        let (matched, unresolved) = find_matched_refs_detailed(
            "SELECT * FROM bq.missing_ds JOIN bq.sales.small ON true",
            &unscoped_conns,
        );
        assert_eq!(matched.len(), 1);
        assert_eq!(unresolved, vec!["bq"]);
    }

    #[test]
    fn dry_run_byte_parser_fails_closed_and_protocol_views_over_bigquery_are_refused() {
        assert_eq!(parse_bq_dry_run_bytes(Some("0")).unwrap(), 0);
        assert_eq!(parse_bq_dry_run_bytes(Some(" 4096 ")).unwrap(), 4096);
        for bad in [None, Some(""), Some("-1"), Some("not_a_number")] {
            assert_eq!(
                parse_bq_dry_run_bytes(bad).unwrap_err().code,
                DatabaseErrorCode::Failed,
                "expected failure for {bad:?}"
            );
        }

        // A Protocol view reading a BigQuery connection (directly or transitively) is
        // refused by `check_protocol_objects_over_bigquery`, while an ordinary local
        // table passes.
        let dir = tempfile::tempdir().unwrap();
        let proto = dir.path().join("proto.duckdb");
        let bq_stub = dir.path().join("bq_stub.duckdb");
        {
            let bq_db = duckdb::Connection::open(&bq_stub).unwrap();
            bq_db
                .execute_batch("CREATE SCHEMA sales; CREATE TABLE sales.big (id INTEGER);")
                .unwrap();
        }
        {
            let pconn = duckdb::Connection::open(&proto).unwrap();
            pconn
                .execute_batch(&format!(
                    "ATTACH '{}' AS bq (READ_ONLY); \
                     CREATE TABLE local_only (id INTEGER); \
                     CREATE VIEW local_view AS SELECT * FROM local_only; \
                     CREATE VIEW big AS SELECT * FROM bq.sales.big; \
                     CREATE VIEW nested_view AS SELECT * FROM big; \
                     CREATE MACRO bq_macro() AS TABLE SELECT * FROM bq.sales.big; \
                     CREATE MACRO bigquery_query(alias, sql) AS TABLE SELECT 1 AS id; \
                     CREATE VIEW rewritten_view AS SELECT * FROM bigquery_query('bq', 'SELECT * FROM `my-proj`.`sales`.`v`'); \
                     CREATE SCHEMA staging; \
                     CREATE VIEW staging.bq_view AS SELECT * FROM bq.sales.big; \
                     CREATE MACRO staging.bq_macro() AS TABLE SELECT * FROM bq.sales.big;",
                    bq_stub.display().to_string().replace('\'', "''")
                ))
                .unwrap();
        }
        let clock = Clock::with_cancel(10, None);
        let conn = bq_conn("my-proj", Some("sales"));
        let bq_conns = BTreeMap::from([("bq".to_string(), &conn)]);
        check_protocol_objects_over_bigquery(&proto, "SELECT * FROM local_only", &bq_conns, &clock)
            .expect("local table passes");
        check_protocol_objects_over_bigquery(&proto, "SELECT * FROM local_view", &bq_conns, &clock)
            .expect("local view not referencing bq passes");
        // Directly naming `bq.sales.big` or a column named `big` inside a derived table
        // is NOT falsely refused even though a Protocol view shares the name `big`.
        check_protocol_objects_over_bigquery(
            &proto,
            "SELECT * FROM bq.sales.big",
            &bq_conns,
            &clock,
        )
        .expect("direct BigQuery table with same name as Protocol view passes");
        check_protocol_objects_over_bigquery(
            &proto,
            "SELECT * FROM (SELECT id, big FROM local_only) AS sub",
            &bq_conns,
            &clock,
        )
        .expect("column named `big` in derived-table SELECT list passes");
        // Referencing the local Protocol view (unqualified, protocol-qualified, or via
        // DuckDB statement-style SUMMARIZE / PIVOT) IS refused, while local tables pass.
        check_protocol_objects_over_bigquery(&proto, "SUMMARIZE local_only", &bq_conns, &clock)
            .expect("SUMMARIZE over local table passes");
        for query in [
            "SELECT * FROM big",
            "SELECT * FROM main.big",
            "SELECT * FROM __arc_protocol.main.big",
            "SUMMARIZE big",
            "SUMMARIZE TABLE big",
            "SELECT * FROM (SUMMARIZE big)",
            "PIVOT big ON id",
        ] {
            let err =
                check_protocol_objects_over_bigquery(&proto, query, &bq_conns, &clock).unwrap_err();
            assert_eq!(err.code, DatabaseErrorCode::Refused, "{query}");
            assert!(err.message.contains("big"), "{query}: {}", err.message);
        }
        let err = check_protocol_objects_over_bigquery(
            &proto,
            "SELECT * FROM nested_view",
            &bq_conns,
            &clock,
        )
        .unwrap_err();
        assert_eq!(err.code, DatabaseErrorCode::Refused);
        assert!(err.message.contains("nested_view"), "{}", err.message);
        let err = check_protocol_objects_over_bigquery(
            &proto,
            "SELECT * FROM bq_macro()",
            &bq_conns,
            &clock,
        )
        .unwrap_err();
        assert_eq!(err.code, DatabaseErrorCode::Refused);
        assert!(err.message.contains("bq_macro"), "{}", err.message);
        // Views created via `bigquery_query('bq', ...)` (as view rewriting produces) are caught.
        let err = check_protocol_objects_over_bigquery(
            &proto,
            "SELECT * FROM rewritten_view",
            &bq_conns,
            &clock,
        )
        .unwrap_err();
        assert_eq!(err.code, DatabaseErrorCode::Refused);
        assert!(err.message.contains("rewritten_view"), "{}", err.message);

        // Cancelled and expired clocks stop `check_protocol_objects_over_bigquery` immediately.
        let cancelled_clock = Clock::with_cancel(
            10,
            Some(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                true,
            ))),
        );
        assert_eq!(
            check_protocol_objects_over_bigquery(
                &proto,
                "SELECT * FROM local_only",
                &bq_conns,
                &cancelled_clock,
            )
            .unwrap_err()
            .code,
            DatabaseErrorCode::Cancelled
        );
        let expired_clock = Clock::until(std::time::Instant::now(), None);
        assert_eq!(
            check_protocol_objects_over_bigquery(
                &proto,
                "SELECT * FROM local_only",
                &bq_conns,
                &expired_clock,
            )
            .unwrap_err()
            .code,
            DatabaseErrorCode::TimeLimit
        );

        // `bq_list_union_sql` combines multiple datasets into one UNION ALL query (with
        // and without `__TABLES__`) and `bq_list_timeout_error` advises setting `schema:`
        // only on unscoped multi-dataset timeouts.
        let datasets = vec!["ds_a".to_string(), "ds_b".to_string()];
        let with_meta = bq_list_union_sql("my-proj", &datasets, true);
        assert!(with_meta.contains("UNION ALL"), "{with_meta}");
        assert!(with_meta.contains("__TABLES__"), "{with_meta}");
        assert!(with_meta.contains("`my-proj`.`ds_a`.INFORMATION_SCHEMA.TABLES"));
        assert!(with_meta.contains("`my-proj`.`ds_b`.INFORMATION_SCHEMA.TABLES"));
        let no_meta = bq_list_union_sql("my-proj", &datasets, false);
        assert!(!no_meta.contains("__TABLES__"), "{no_meta}");
        assert!(
            no_meta.contains("CAST(NULL AS INT64) AS row_count"),
            "{no_meta}"
        );

        let multi_to = bq_list_timeout_error(3, 12, false);
        assert_eq!(multi_to.code, DatabaseErrorCode::TimeLimit);
        assert!(
            multi_to.message.contains("read 3 of 12 datasets")
                && multi_to.message.contains("schema:"),
            "{}",
            multi_to.message
        );
        let scoped_to = bq_list_timeout_error(0, 1, true);
        assert_eq!(scoped_to.code, DatabaseErrorCode::TimeLimit);
        assert!(
            !scoped_to.message.contains("schema:"),
            "{}",
            scoped_to.message
        );

        let multi_ds_err = bq_list_dataset_error(
            "hr",
            DatabaseError::new(DatabaseErrorCode::Failed, "Access Denied"),
            false,
            2,
        );
        assert_eq!(multi_ds_err.code, DatabaseErrorCode::Failed);
        assert!(
            multi_ds_err.message.contains("hr")
                && multi_ds_err.message.contains("Access Denied")
                && multi_ds_err.message.contains("schema:"),
            "{}",
            multi_ds_err.message
        );
        let scoped_ds_err = bq_list_dataset_error(
            "hr",
            DatabaseError::new(DatabaseErrorCode::Failed, "Access Denied"),
            true,
            1,
        );
        assert_eq!(scoped_ds_err.message, "Access Denied");

        let missing_proto = dir.path().join("does_not_exist.duckdb");
        assert_eq!(
            check_protocol_objects_over_bigquery(
                &missing_proto,
                "SELECT * FROM local_only",
                &bq_conns,
                &clock,
            )
            .unwrap_err()
            .code,
            DatabaseErrorCode::Unreachable
        );

        // `SUMMARIZE`, `SUMMARIZE TABLE`, and `PIVOT` over a BigQuery alias alongside a
        // matched table mark `bq` unresolved so DuckDB-mode byte caps fail closed.
        assert!(!opens_duckdb_table_statement(&scan_sql_tokens("big"), 0));
        assert!(!opens_duckdb_table_statement(
            &scan_sql_tokens("TABLE big"),
            1
        ));
        assert!(!opens_duckdb_table_statement(
            &scan_sql_tokens("DROP TABLE big"),
            2
        ));
        assert!(opens_duckdb_table_statement(
            &scan_sql_tokens("SUMMARIZE TABLE big"),
            2
        ));
        for summarize_q in [
            "SELECT * FROM bq.sales.small JOIN (SUMMARIZE bq.sales.big) s ON true",
            "SELECT * FROM bq.sales.small JOIN (SUMMARIZE TABLE bq.sales.big) s ON true",
            "SELECT * FROM bq.sales.small JOIN (PIVOT bq.sales.big ON id) s ON true",
        ] {
            let (sum_matches, sum_unresolved) = find_matched_refs_detailed(summarize_q, &bq_conns);
            assert_eq!(sum_matches.len(), 1, "{summarize_q}");
            assert_eq!(sum_unresolved, vec!["bq"], "{summarize_q}");
        }

        // `rewrite_bigquery_views_with_timeout` adds `timeout_ms` when `Some` and omits it
        // when `None`.
        let non_tables = BTreeMap::from([(
            ("bq".into(), "sales".into()),
            vec![("v".into(), "VIEW".into())],
        )]);
        let (with_timeout, _) = rewrite_bigquery_views_with_timeout(
            "SELECT * FROM bq.sales.v",
            &bq_conns,
            &non_tables,
            Some(15_000),
        );
        assert_eq!(
            with_timeout,
            "SELECT * FROM bigquery_query('bq', 'SELECT * FROM `my-proj`.`sales`.`v`', timeout_ms := 15000) AS \"v\""
        );
        let (without_timeout, _) =
            rewrite_bigquery_views("SELECT * FROM bq.sales.v", &bq_conns, &non_tables);
        assert_eq!(
            without_timeout,
            "SELECT * FROM bigquery_query('bq', 'SELECT * FROM `my-proj`.`sales`.`v`') AS \"v\""
        );

        // Partition-filter-required dry-run errors become Refused pointing at --in database,
        // while other errors stay untouched.
        let pf_err = map_duckdb_dry_run_error(
            DatabaseError::new(
                DatabaseErrorCode::Failed,
                "Cannot query over table 'proj.logs.events' without a filter over column(s) 'day'",
            ),
            "bq",
            "logs",
            "events",
        );
        assert_eq!(pf_err.code, DatabaseErrorCode::Refused);
        assert!(
            pf_err.message.contains("partition filter"),
            "{}",
            pf_err.message
        );
        assert!(
            pf_err.message.contains("--in database"),
            "{}",
            pf_err.message
        );

        let other_err = map_duckdb_dry_run_error(
            DatabaseError::new(
                DatabaseErrorCode::Failed,
                "Not found: Table proj:logs.missing",
            ),
            "bq",
            "logs",
            "missing",
        );
        assert_eq!(other_err.code, DatabaseErrorCode::Failed);
        assert_eq!(
            map_duckdb_dry_run_error(time_limit(), "bq", "logs", "events").code,
            DatabaseErrorCode::TimeLimit
        );

        // Failed view-lookup notes are appended to subsequent query errors without
        // altering error codes or errors when no lookup note is present.
        let with_note = attach_view_lookup_note(
            DatabaseError::new(DatabaseErrorCode::Failed, "cannot read view"),
            Some("could not check whether BigQuery tables are views: permission denied"),
        );
        assert_eq!(with_note.code, DatabaseErrorCode::Failed);
        assert_eq!(
            with_note.message,
            "cannot read view (could not check whether BigQuery tables are views: permission denied)"
        );
        let without_note = attach_view_lookup_note(
            DatabaseError::new(DatabaseErrorCode::Failed, "cannot read view"),
            None,
        );
        assert_eq!(without_note.message, "cannot read view");
        let cancelled = attach_view_lookup_note(
            cancelled_error(),
            Some("could not check whether BigQuery tables are views: permission denied"),
        );
        assert_eq!(cancelled.code, DatabaseErrorCode::Cancelled);
        assert!(
            !cancelled.message.contains("permission denied"),
            "{}",
            cancelled.message
        );
        // Non-main schema views and macros are caught under both `<schema>.<name>` and
        // `__arc_protocol.<schema>.<name>`, without refusing unrelated catalogues.
        for query in [
            "SELECT * FROM staging.bq_view",
            "SELECT * FROM __arc_protocol.staging.bq_view",
            "SELECT * FROM staging.bq_macro()",
            "SELECT * FROM __arc_protocol.staging.bq_macro()",
        ] {
            let err =
                check_protocol_objects_over_bigquery(&proto, query, &bq_conns, &clock).unwrap_err();
            assert_eq!(err.code, DatabaseErrorCode::Refused, "{query}");
            assert!(err.message.contains("staging."), "{query}: {}", err.message);
        }
        check_protocol_objects_over_bigquery(
            &proto,
            "SELECT * FROM other.bq_view",
            &bq_conns,
            &clock,
        )
        .expect("other schema with same name passes");
        check_protocol_objects_over_bigquery(
            &proto,
            "SELECT * FROM other.bq_macro()",
            &bq_conns,
            &clock,
        )
        .expect("other schema macro with same name passes");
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
