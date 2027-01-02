//! Snowflake specifics for `arc database`: catalogue reads over `SHOW` commands (so
//! listing and describing tables never start a Snowflake warehouse), `SAMPLE (N ROWS)`
//! sampling, and Snowflake SQL quoting.

use std::collections::BTreeSet;
use std::path::Path;

use super::catalog::{Facts, both_ways, count, grouped, in_order, named, sorted_names, text};
use super::types::{ColumnEntry, ForeignKey};
use super::{Attached, Clock, DatabaseError, DatabaseErrorCode, Row, TableDescription, TableKind};

/// A Snowflake identifier: double-quoted, with each `"` inside doubled.
pub(crate) fn sf_ident(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

/// A Snowflake string literal: single-quoted, escaping `\` and `'`.
pub(crate) fn sf_literal(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
}

/// Escape `%` and `_` for a Snowflake `LIKE` pattern matching `value` literally.
fn sf_like_exact(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    sf_literal(&escaped)
}

/// `database.schema.table` (or `schema.table` when no database is set), each part quoted.
pub(crate) fn sf_table(database: Option<&str>, schema: &str, table: &str) -> String {
    match database.map(str::trim).filter(|d| !d.is_empty()) {
        Some(db) => format!("{}.{}.{}", sf_ident(db), sf_ident(schema), sf_ident(table)),
        None => format!("{}.{}", sf_ident(schema), sf_ident(table)),
    }
}

/// Parse Snowflake's JSON `data_type` column from `SHOW COLUMNS` into a readable SQL type
/// string, whether values are whole numbers, and whether DuckDB receives them as text.
pub(super) fn parse_sf_data_type(raw: &str) -> (String, bool, bool) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        let trimmed = raw.trim().to_string();
        return (trimmed.clone(), false, sf_lands_as_text(&trimmed));
    };
    let kind = val
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_ascii_uppercase();
    let (formatted, whole) = match kind.as_str() {
        "FIXED" => {
            let p = val.get("precision").and_then(|v| v.as_u64());
            let s = val.get("scale").and_then(|v| v.as_u64());
            match (p, s) {
                (Some(p), Some(s)) => (format!("NUMBER({p},{s})"), s == 0),
                (Some(p), None) => (format!("NUMBER({p},0)"), true),
                _ => ("NUMBER".to_string(), false),
            }
        }
        "TEXT" => {
            let len = val.get("length").and_then(|v| v.as_u64());
            let fixed = val.get("fixed").and_then(|v| v.as_bool()).unwrap_or(false);
            match (fixed, len) {
                (true, Some(l)) => (format!("CHAR({l})"), false),
                (false, Some(l)) if l < 16_777_216 => (format!("VARCHAR({l})"), false),
                _ => ("VARCHAR".to_string(), false),
            }
        }
        "REAL" => ("FLOAT".to_string(), false),
        "TIME" | "TIMESTAMP_TZ" | "TIMESTAMP_LTZ" | "TIMESTAMP_NTZ" => {
            match val.get("scale").and_then(|v| v.as_u64()) {
                Some(s) => (format!("{kind}({s})"), false),
                None => (kind.clone(), false),
            }
        }
        other if !other.is_empty() => (other.to_string(), false),
        _ => (raw.trim().to_string(), false),
    };
    let as_text = sf_lands_as_text(&formatted);
    (formatted, whole, as_text)
}

/// Whether a Snowflake type lands in DuckDB as text rather than a native DuckDB type.
fn sf_lands_as_text(ty: &str) -> bool {
    let base = ty
        .split(['(', '<', ' '])
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    matches!(
        base.as_str(),
        "VARIANT" | "OBJECT" | "ARRAY" | "GEOGRAPHY" | "GEOMETRY" | "VECTOR"
    )
}

fn sf_is_text(ty: &str) -> bool {
    let base = ty
        .split(['(', '<', ' '])
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    matches!(base.as_str(), "VARCHAR" | "CHAR" | "STRING" | "TEXT")
}

/// Format a sampled key value (from DuckDB Parquet) as a Snowflake SQL literal for parent
/// lookup `IN (...)` predicates.
pub(super) fn sf_key_literal(
    value: &str,
    sf_type: Option<&str>,
    duck_ty: &str,
    is_whole: bool,
) -> String {
    if duck_ty == "BLOB" {
        return format!("TO_BINARY({}, 'HEX')", sf_literal(value));
    }
    if is_whole && value.parse::<i64>().is_ok() {
        return value.to_string();
    }
    match sf_type {
        Some(ty) if !sf_is_text(ty) && !sf_lands_as_text(ty) => {
            format!("CAST({} AS {ty})", sf_literal(value))
        }
        _ => sf_literal(value),
    }
}

/// Snowflake caps each `SHOW` command at 10,000 rows unless paged with `LIMIT n FROM`.
const SNOWFLAKE_SHOW_PAGE_SIZE: usize = 10_000;

/// Ensure the pinned Snowflake ADBC driver pack is present and point
/// `SNOWFLAKE_ADBC_DRIVER_PATH` at it before DuckDB loads the `snowflake` extension
/// in-process.
///
/// Respects a pre-set `SNOWFLAKE_ADBC_DRIVER_PATH` pointing at an existing file.
///
/// # Precondition
/// Must be called ONLY while the process is single-threaded, before any DuckDB instance
/// or helper thread has been created (CLI `dispatch_database`, `Session::open_with_oauth`
/// before opening the first connection).
pub(crate) fn ensure_process_snowflake_driver_single_threaded(
    offline: bool,
) -> Result<(), DatabaseError> {
    let env_name = crate::local_assets::catalogue::SNOWFLAKE_DRIVER_ENV;
    if has_valid_process_snowflake_driver() {
        return Ok(());
    }
    let path =
        crate::local_assets::run_plan::ensure_snowflake_driver_path(offline).map_err(|e| {
            DatabaseError::new(
                DatabaseErrorCode::Failed,
                format!("arc could not prepare the Snowflake driver: {e}"),
            )
        })?;
    // SAFETY: Caller guarantees the process is single-threaded and no DuckDB instance or
    // worker thread has started yet.
    unsafe {
        std::env::set_var(env_name, &path);
    }
    Ok(())
}

/// Whether `SNOWFLAKE_ADBC_DRIVER_PATH` is already set in this process to an existing file.
pub(crate) fn has_valid_process_snowflake_driver() -> bool {
    let env_name = crate::local_assets::catalogue::SNOWFLAKE_DRIVER_ENV;
    std::env::var_os(env_name)
        .is_some_and(|existing| !existing.is_empty() && Path::new(&existing).is_file())
}

/// Best-effort startup hook for long-lived single-threaded entry points (such as `arc mcp`
/// before its first tool call): if `SNOWFLAKE_ADBC_DRIVER_PATH` is unset and the pinned
/// Snowflake driver pack is already installed on disk, point the environment variable at it
/// while the process is still single-threaded. Downloads nothing.
#[cfg(feature = "mcp")]
pub(crate) fn set_installed_snowflake_driver_at_startup() {
    if has_valid_process_snowflake_driver() {
        return;
    }
    if let Some(path) = crate::local_assets::run_plan::installed_snowflake_driver_path() {
        // SAFETY: Called at `arc mcp` startup on the main thread before any tool runs or
        // any DuckDB / worker thread is spawned.
        unsafe {
            std::env::set_var(crate::local_assets::catalogue::SNOWFLAKE_DRIVER_ENV, &path);
        }
    }
}

/// Whether a Snowflake metadata error specifically means the target schema/object is absent
/// or the role lacks privileges on it, as opposed to a network drop, lapsed sign-in,
/// timeout, cancellation or unexpected server failure.
fn is_sf_missing_or_denied(error: &DatabaseError) -> bool {
    if error.code == DatabaseErrorCode::NotFound {
        return true;
    }
    if matches!(
        error.code,
        DatabaseErrorCode::TimeLimit
            | DatabaseErrorCode::Cancelled
            | DatabaseErrorCode::SignIn
            | DatabaseErrorCode::Unreachable
    ) {
        return false;
    }
    let lower = error.message.to_ascii_lowercase();
    lower.contains("does not exist or not authorized")
        || lower.contains("object does not exist, or operation cannot be performed")
        || lower.contains("002043")
        || lower.contains("insufficient privileges")
}

/// Whether a failed `SAMPLE (N ROWS)` query should retry with `LIMIT N` rather than fail
/// immediately. Transient, auth, timeout, cancellation and missing-table errors fail fast;
/// Snowflake rejections of `SAMPLE` (unsupported table type, row-count limit, etc.) fall
/// back to `LIMIT`.
fn should_fallback_from_sample(error: &DatabaseError) -> bool {
    !matches!(
        error.code,
        DatabaseErrorCode::TimeLimit
            | DatabaseErrorCode::Cancelled
            | DatabaseErrorCode::SignIn
            | DatabaseErrorCode::Unreachable
            | DatabaseErrorCode::NotFound
            | DatabaseErrorCode::Refused
    )
}

/// Page a Snowflake `SHOW ... LIMIT {page_size} [FROM '<cursor>']` command until a page
/// returns fewer than `page_size` rows. `cursor_col` is the column index holding the object
/// name that `FROM` advances past.
fn page_show_rows<F>(
    page_size: usize,
    cursor_col: usize,
    mut fetch: F,
) -> Result<Vec<Row>, DatabaseError>
where
    F: FnMut(Option<&str>) -> Result<Vec<Row>, DatabaseError>,
{
    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = fetch(cursor.as_deref())?;
        let count = page.len();
        let next_cursor = page.last().map(|r| text(r, cursor_col));
        all.extend(page);
        if count < page_size {
            break;
        }
        match next_cursor {
            Some(next) if !next.is_empty() && cursor.as_deref() != Some(next.as_str()) => {
                cursor = Some(next);
            }
            _ => break,
        }
    }
    Ok(all)
}

/// Deduplicate combined `SHOW IMPORTED KEYS` and `SHOW EXPORTED KEYS` rows before grouping,
/// so a self-referencing foreign key (which Snowflake returns from both commands) keeps its
/// real columns instead of doubling every column.
fn snowflake_foreign_keys(imported: &[Row], exported: &[Row]) -> Vec<ForeignKey> {
    let mut deduped: Vec<Row> = Vec::with_capacity(imported.len() + exported.len());
    let mut seen_rows: BTreeSet<(String, String, String, String)> = BTreeSet::new();
    for row in imported.iter().chain(exported.iter()) {
        let key = (
            text(row, 2), // fk_schema_name
            text(row, 3), // fk_table_name
            text(row, 0), // fk_name
            text(row, 1), // key_sequence
        );
        if seen_rows.insert(key) {
            deduped.push(row.clone());
        }
    }
    let mut links = Vec::new();
    for (_, rows) in grouped(&deduped, &[2, 3, 0]) {
        links.push(ForeignKey {
            from: named(&text(rows[0], 2), &text(rows[0], 3)),
            columns: in_order(&rows, 1, 4),
            to: named(&text(rows[0], 5), &text(rows[0], 6)),
            references: in_order(&rows, 1, 7),
        });
    }
    links
}

/// Resolve a configured Snowflake identifier (`database:` or `schema:`): if it is already
/// all-uppercase return it directly without probing; otherwise try the exact spelling
/// first (preserving genuinely lowercase/mixed-case quoted identifiers) and fall back to
/// `to_ascii_uppercase()` only when Snowflake reports `is_sf_missing_or_denied`.
fn resolve_sf_casing<F>(raw: &str, mut probe: F) -> Result<String, DatabaseError>
where
    F: FnMut(&str) -> Result<(), DatabaseError>,
{
    let upper = raw.to_ascii_uppercase();
    if upper == raw {
        return Ok(raw.to_string());
    }
    match probe(raw) {
        Ok(()) => Ok(raw.to_string()),
        Err(first_err) if is_sf_missing_or_denied(&first_err) => match probe(&upper) {
            Ok(()) => Ok(upper),
            Err(second_err) if is_sf_missing_or_denied(&second_err) => Err(first_err),
            Err(second_err) => Err(second_err),
        },
        Err(first_err) => Err(first_err),
    }
}

struct SfRelation {
    schema: String,
    name: String,
    kind: TableKind,
    estimated_rows: Option<u64>,
}

impl Attached {
    /// The raw database configured on this Snowflake connection, if declared.
    fn sf_database_raw(&self) -> Option<&str> {
        self.connection
            .database
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
    }

    /// The raw schema configured on this Snowflake connection, if declared.
    fn sf_schema_raw(&self) -> Option<&str> {
        self.connection
            .schema
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// The effective Snowflake database name: the resolved casing when already resolved
    /// during this session, otherwise the declared database.
    pub(super) fn sf_effective_database(&self) -> Option<String> {
        if let Some(ref cached) = *self.sf_resolved_db.borrow() {
            return cached.clone();
        }
        self.sf_database_raw().map(str::to_string)
    }

    /// Resolve the configured Snowflake `database:` casing once (exact spelling first,
    /// falling back to `to_ascii_uppercase()` when Snowflake reports missing/denied).
    fn sf_resolve_database(&self, clock: &Clock) -> Result<Option<String>, DatabaseError> {
        if let Some(ref cached) = *self.sf_resolved_db.borrow() {
            return Ok(cached.clone());
        }
        let Some(raw) = self.sf_database_raw() else {
            *self.sf_resolved_db.borrow_mut() = Some(None);
            return Ok(None);
        };
        let resolved = resolve_sf_casing(raw, |candidate| {
            self.sf_select(
                clock,
                "\"name\"::VARCHAR",
                &format!("SHOW SCHEMAS IN DATABASE {} LIMIT 1", sf_ident(candidate)),
                "",
            )
            .map(|_| ())
        })?;
        *self.sf_resolved_db.borrow_mut() = Some(Some(resolved.clone()));
        Ok(Some(resolved))
    }

    /// Resolve the configured Snowflake `schema:` casing once (exact spelling first,
    /// falling back to `to_ascii_uppercase()` when Snowflake reports missing/denied).
    fn sf_resolve_schema(
        &self,
        clock: &Clock,
        db: Option<&str>,
    ) -> Result<Option<String>, DatabaseError> {
        if let Some(ref cached) = *self.sf_resolved_schema.borrow() {
            return Ok(cached.clone());
        }
        let Some(raw) = self.sf_schema_raw() else {
            *self.sf_resolved_schema.borrow_mut() = Some(None);
            return Ok(None);
        };
        let resolved = resolve_sf_casing(raw, |candidate| {
            let scope = sf_schema_scope_for(db, candidate);
            self.sf_select(
                clock,
                "\"name\"::VARCHAR",
                &format!("SHOW TABLES {scope} LIMIT 1"),
                "",
            )
            .map(|_| ())
        })?;
        *self.sf_resolved_schema.borrow_mut() = Some(Some(resolved.clone()));
        Ok(Some(resolved))
    }

    fn sf_scope_clause_resolved(&self, clock: &Clock) -> Result<String, DatabaseError> {
        let db = self.sf_resolve_database(clock)?;
        let schema = self.sf_resolve_schema(clock, db.as_deref())?;
        Ok(sf_scope_for(db.as_deref(), schema.as_deref()))
    }

    /// Run a `SHOW` or `SELECT` command in Snowflake via `snowflake_query` and project
    /// the requested DuckDB expressions as text rows.
    fn sf_select(
        &self,
        clock: &Clock,
        projection: &str,
        remote_sql: &str,
        filter: &str,
    ) -> Result<Vec<Row>, DatabaseError> {
        self.refresh_statement_timeout(clock)?;
        let query = if filter.is_empty() {
            format!("SELECT {projection} FROM {}", self.remote_call(remote_sql))
        } else {
            format!(
                "SELECT {projection} FROM {} WHERE {filter}",
                self.remote_call(remote_sql)
            )
        };
        self.local_rows(clock, &query)
    }

    /// List tables, views, and columns using `SHOW` commands alone so no warehouse starts.
    fn sf_is_schema_scoped(&self) -> bool {
        self.connection
            .schema
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    }

    fn sf_list_schemas(
        &self,
        clock: &Clock,
        db: Option<&str>,
        page_size: usize,
    ) -> Result<Vec<String>, DatabaseError> {
        let scope = match db {
            Some(db) => format!("IN DATABASE {}", sf_ident(db)),
            None => String::new(),
        };
        let rows = page_show_rows(page_size, 0, |after| {
            let mut sql = format!("SHOW SCHEMAS {scope}");
            let trimmed = sql.trim_end().to_string();
            sql = match after {
                Some(cursor) => format!("{trimmed} LIMIT {page_size} FROM {}", sf_literal(cursor)),
                None => format!("{trimmed} LIMIT {page_size}"),
            };
            self.sf_select(clock, "\"name\"::VARCHAR", &sql, "")
        })?;
        Ok(rows
            .into_iter()
            .map(|r| text(&r, 0))
            .filter(|s| !s.eq_ignore_ascii_case("INFORMATION_SCHEMA"))
            .collect())
    }

    fn sf_list_kind(
        &self,
        clock: &Clock,
        db: Option<&str>,
        scope: &str,
        show_verb: &str,
        projection: &str,
        page_size: usize,
    ) -> Result<Vec<Row>, DatabaseError> {
        let non_info = "upper(\"schema_name\") <> 'INFORMATION_SCHEMA'";
        let first_cmd = format!(
            "{} LIMIT {page_size}",
            format!("{show_verb} {scope}").trim_end()
        );
        // Fetch unfiltered first page count by projecting all rows, filtering
        // INFORMATION_SCHEMA afterwards so the cap detection sees the true SHOW row count.
        let first_raw = self.sf_select(clock, projection, &first_cmd, "")?;
        let hit_cap = first_raw.len() >= page_size;
        if !hit_cap {
            return Ok(first_raw
                .into_iter()
                .filter(|r| !text(r, 0).eq_ignore_ascii_case("INFORMATION_SCHEMA"))
                .collect());
        }
        // Hit Snowflake's SHOW page cap: page deterministically within each schema using
        // `LIMIT n FROM '<last_name>'` so no object is silently truncated.
        if self.sf_is_schema_scoped() {
            return page_show_rows(page_size, 1, |after| {
                let base = format!("{show_verb} {scope}");
                let base = base.trim_end();
                let sql = match after {
                    Some(cursor) => format!("{base} LIMIT {page_size} FROM {}", sf_literal(cursor)),
                    None => format!("{base} LIMIT {page_size}"),
                };
                self.sf_select(clock, projection, &sql, non_info)
            });
        }
        let schemas = self.sf_list_schemas(clock, db, page_size)?;
        let mut all = Vec::new();
        for schema in schemas {
            let schema_scope = sf_schema_scope_for(db, &schema);
            let rows = page_show_rows(page_size, 1, |after| {
                let sql = match after {
                    Some(cursor) => format!(
                        "{show_verb} {schema_scope} LIMIT {page_size} FROM {}",
                        sf_literal(cursor)
                    ),
                    None => format!("{show_verb} {schema_scope} LIMIT {page_size}"),
                };
                self.sf_select(clock, projection, &sql, non_info)
            })?;
            all.extend(rows);
        }
        Ok(all)
    }

    pub(super) fn snowflake_list(
        &self,
        clock: &Clock,
    ) -> Result<(Vec<Row>, Vec<Row>), DatabaseError> {
        let page_size = SNOWFLAKE_SHOW_PAGE_SIZE;
        let db = self.sf_resolve_database(clock)?;
        let scope = self.sf_scope_clause_resolved(clock)?;
        let mut tables = self.sf_list_kind(
            clock,
            db.as_deref(),
            &scope,
            "SHOW TABLES",
            "\"schema_name\"::VARCHAR, \"name\"::VARCHAR, 'BASE TABLE'::VARCHAR, \
             \"rows\"::VARCHAR, \"bytes\"::VARCHAR",
            page_size,
        )?;
        let views = self.sf_list_kind(
            clock,
            db.as_deref(),
            &scope,
            "SHOW VIEWS",
            "\"schema_name\"::VARCHAR, \"name\"::VARCHAR, 'VIEW'::VARCHAR, \
             NULL::VARCHAR, NULL::VARCHAR",
            page_size,
        )?;
        tables.extend(views);

        // `SHOW COLUMNS` runs without a warehouse, but Snowflake caps it at 10,000 rows
        // (and its `FROM` cursor paginates by column name, not table name). If the
        // listing hits the cap or the role is denied database-wide `SHOW COLUMNS`, drop
        // the partial column list rather than returning truncated columns per table;
        // `describe` still reads every column of one table via `SHOW COLUMNS IN TABLE`.
        // Network, auth, timeout and cancellation errors propagate (fail closed).
        let show_columns = format!(
            "{} LIMIT {page_size}",
            format!("SHOW COLUMNS {scope}").trim_end()
        );
        let columns = match self.sf_select(
            clock,
            "\"schema_name\"::VARCHAR, \"table_name\"::VARCHAR, \
             row_number() OVER (PARTITION BY \"schema_name\", \"table_name\")::VARCHAR, \
             \"column_name\"::VARCHAR",
            &show_columns,
            "",
        ) {
            Ok(rows) if rows.len() >= page_size => Vec::new(),
            Ok(rows) => rows
                .into_iter()
                .filter(|r| !text(r, 0).eq_ignore_ascii_case("INFORMATION_SCHEMA"))
                .collect(),
            Err(e) if is_sf_missing_or_denied(&e) => Vec::new(),
            Err(e) => return Err(e),
        };
        Ok((tables, columns))
    }

    /// Resolve a requested `(schema, name)` against `SHOW TABLES` / `SHOW VIEWS` in
    /// `schema`, matching exact spelling first and falling back to a unique case-insensitive
    /// match (so `tpch_sf1.nation` finds `TPCH_SF1.NATION`).
    fn sf_find_relation(
        &self,
        clock: &Clock,
        db: Option<&str>,
        schema: &str,
        name: &str,
    ) -> Result<SfRelation, DatabaseError> {
        let try_schema = |s: &str| -> Result<Option<SfRelation>, DatabaseError> {
            let scope = sf_schema_scope_for(db, s);
            let like = sf_like_exact(name);
            let table_rows = self.sf_select(
                clock,
                "\"schema_name\"::VARCHAR, \"name\"::VARCHAR, \"rows\"::VARCHAR",
                &format!("SHOW TABLES LIKE {like} {scope}"),
                "",
            );
            match table_rows {
                Ok(rows) => {
                    if let Some(row) = pick_matching_row(&rows, name) {
                        return Ok(Some(SfRelation {
                            schema: text(row, 0),
                            name: text(row, 1),
                            kind: TableKind::Table,
                            estimated_rows: count(row, 2),
                        }));
                    }
                }
                Err(e) if is_sf_missing_or_denied(&e) => {}
                Err(e) => return Err(e),
            }

            let view_rows = self.sf_select(
                clock,
                "\"schema_name\"::VARCHAR, \"name\"::VARCHAR",
                &format!("SHOW VIEWS LIKE {like} {scope}"),
                "",
            );
            match view_rows {
                Ok(rows) => {
                    if let Some(row) = pick_matching_row(&rows, name) {
                        return Ok(Some(SfRelation {
                            schema: text(row, 0),
                            name: text(row, 1),
                            kind: TableKind::View,
                            estimated_rows: None,
                        }));
                    }
                }
                Err(e) if is_sf_missing_or_denied(&e) => {}
                Err(e) => return Err(e),
            }
            Ok(None)
        };

        if let Some(found) = try_schema(schema)? {
            return Ok(found);
        }
        let upper = schema.to_ascii_uppercase();
        if upper != schema
            && let Some(found) = try_schema(&upper)?
        {
            return Ok(found);
        }
        Err(self.not_found(schema, name))
    }

    pub(super) fn snowflake_facts(
        &self,
        clock: &Clock,
        schema: &str,
        name: &str,
    ) -> Result<Facts, DatabaseError> {
        let db = self.sf_resolve_database(clock)?;
        let SfRelation {
            schema: actual_schema,
            name: actual_name,
            kind,
            estimated_rows,
        } = self.sf_find_relation(clock, db.as_deref(), schema, name)?;
        let full = sf_table(db.as_deref(), &actual_schema, &actual_name);
        let obj_kind = if kind == TableKind::View {
            "VIEW"
        } else {
            "TABLE"
        };

        let col_rows = self.sf_select(
            clock,
            "\"column_name\"::VARCHAR, \"data_type\"::VARCHAR, \"null?\"::VARCHAR",
            &format!("SHOW COLUMNS IN {obj_kind} {full}"),
            "",
        )?;

        let mut whole_numbers = BTreeSet::new();
        let mut columns = Vec::with_capacity(col_rows.len());
        for row in &col_rows {
            let col_name = text(row, 0);
            let raw_ty = text(row, 1);
            let null_flag = text(row, 2);
            let (ty, is_whole, as_text) = parse_sf_data_type(&raw_ty);
            if is_whole {
                whole_numbers.insert(col_name.clone());
            }
            let nullable = if kind == TableKind::Table {
                Some(
                    !null_flag.eq_ignore_ascii_case("NOT_NULL")
                        && !null_flag.eq_ignore_ascii_case("false"),
                )
            } else {
                None
            };
            columns.push(ColumnEntry {
                name: col_name,
                r#type: ty,
                nullable,
                as_text,
                stats: None,
            });
        }

        let mut primary_key = Vec::new();
        let mut unique_keys = Vec::new();
        let mut links: Vec<ForeignKey> = Vec::new();
        let mut constraints_unverified = false;

        if kind == TableKind::Table {
            let mut ok_or_unverified =
                |res: Result<Vec<Row>, DatabaseError>| -> Result<Vec<Row>, DatabaseError> {
                    match res {
                        Ok(rows) => Ok(rows),
                        Err(e) if is_sf_missing_or_denied(&e) => {
                            constraints_unverified = true;
                            Ok(Vec::new())
                        }
                        Err(e) => Err(e),
                    }
                };

            let pk_rows = ok_or_unverified(self.sf_select(
                clock,
                "\"constraint_name\"::VARCHAR, \"key_sequence\"::VARCHAR, \"column_name\"::VARCHAR",
                &format!("SHOW PRIMARY KEYS IN TABLE {full}"),
                "",
            ))?;
            if !pk_rows.is_empty()
                && let Some((_, rows)) = grouped(&pk_rows, &[0]).into_iter().next()
            {
                primary_key = in_order(&rows, 1, 2);
            }

            let uq_rows = ok_or_unverified(self.sf_select(
                clock,
                "\"constraint_name\"::VARCHAR, \"key_sequence\"::VARCHAR, \"column_name\"::VARCHAR",
                &format!("SHOW UNIQUE KEYS IN TABLE {full}"),
                "",
            ))?;
            for (_, rows) in grouped(&uq_rows, &[0]) {
                unique_keys.push(in_order(&rows, 1, 2));
            }
            unique_keys.sort();

            let fk_proj = "\"fk_name\"::VARCHAR, \"key_sequence\"::VARCHAR, \
                           \"fk_schema_name\"::VARCHAR, \"fk_table_name\"::VARCHAR, \"fk_column_name\"::VARCHAR, \
                           \"pk_schema_name\"::VARCHAR, \"pk_table_name\"::VARCHAR, \"pk_column_name\"::VARCHAR";
            let imported = ok_or_unverified(self.sf_select(
                clock,
                fk_proj,
                &format!("SHOW IMPORTED KEYS IN TABLE {full}"),
                "",
            ))?;
            let exported = ok_or_unverified(self.sf_select(
                clock,
                fk_proj,
                &format!("SHOW EXPORTED KEYS IN TABLE {full}"),
                "",
            ))?;
            links = snowflake_foreign_keys(&imported, &exported);
        }

        let (foreign_keys, referenced_by) = both_ways(links, &named(&actual_schema, &actual_name));

        Ok(Facts {
            description: TableDescription {
                schema: Some(actual_schema),
                name: actual_name,
                columns,
                primary_key,
                unique_keys,
                foreign_keys,
                referenced_by,
                triggers: sorted_names(&[]),
                transactional: true,
            },
            kind,
            estimated_rows,
            block_sample: kind == TableKind::Table,
            whole_numbers,
            constraints_unverified,
        })
    }

    /// Columns Snowflake fills itself on insert (explicit `DEFAULT` or `AUTOINCREMENT`).
    pub(super) fn snowflake_fills_itself(
        &self,
        clock: &Clock,
        schema: &str,
        name: &str,
    ) -> Result<BTreeSet<String>, DatabaseError> {
        let db = self.sf_resolve_database(clock)?;
        let full = sf_table(db.as_deref(), schema, name);
        let rows = self.sf_select(
            clock,
            "\"column_name\"::VARCHAR, \"default\"::VARCHAR, \"autoincrement\"::VARCHAR",
            &format!("SHOW COLUMNS IN TABLE {full}"),
            "",
        )?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let col = text(&row, 0);
                let def = text(&row, 1);
                let auto = text(&row, 2);
                (!def.trim().is_empty() || !auto.trim().is_empty()).then_some(col)
            })
            .collect())
    }

    /// Sample up to `rows` rows from a Snowflake table using `SAMPLE (N ROWS)`, falling
    /// back to `LIMIT` for views, tables where Snowflake rejects `SAMPLE`, or when `SAMPLE`
    /// returns nothing on a non-empty table.
    pub(super) fn take_snowflake(
        &self,
        clock: &Clock,
        facts: &Facts,
        rows: u64,
        path: &Path,
    ) -> Result<(u64, &'static str), DatabaseError> {
        let db = self.sf_resolve_database(clock)?;
        let table = sf_table(db.as_deref(), facts.schema(), &facts.description.name);
        if facts.kind == TableKind::Table {
            match self.copy_remote(
                clock,
                &format!("SELECT * FROM {table} SAMPLE ({rows} ROWS)"),
                path,
            ) {
                Ok(taken) if taken > 0 || facts.estimated_rows == Some(0) => {
                    return Ok((taken, "sample"));
                }
                Ok(_) => {}
                Err(e) if should_fallback_from_sample(&e) => {}
                Err(e) => return Err(e),
            }
        }
        let taken =
            self.copy_remote(clock, &format!("SELECT * FROM {table} LIMIT {rows}"), path)?;
        Ok((taken, "limit"))
    }
}

fn sf_scope_for(db: Option<&str>, schema: Option<&str>) -> String {
    match (db, schema) {
        (Some(db), Some(schema)) => format!("IN SCHEMA {}.{}", sf_ident(db), sf_ident(schema)),
        (None, Some(schema)) => format!("IN SCHEMA {}", sf_ident(schema)),
        (Some(db), None) => format!("IN DATABASE {}", sf_ident(db)),
        (None, None) => String::new(),
    }
}

fn sf_schema_scope_for(db: Option<&str>, schema: &str) -> String {
    match db {
        Some(db) => format!("IN SCHEMA {}.{}", sf_ident(db), sf_ident(schema)),
        None => format!("IN SCHEMA {}", sf_ident(schema)),
    }
}

fn pick_matching_row<'a>(rows: &'a [Row], wanted: &str) -> Option<&'a Row> {
    if let Some(exact) = rows.iter().find(|r| text(r, 1) == wanted) {
        return Some(exact);
    }
    let ci: Vec<&Row> = rows
        .iter()
        .filter(|r| text(r, 1).eq_ignore_ascii_case(wanted))
        .collect();
    if ci.len() == 1 { Some(ci[0]) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snowflake_quoting_and_types_parse_cleanly() {
        assert_eq!(
            sf_table(Some("ANALYTICS"), "PUBLIC", "Order \"Items\""),
            "\"ANALYTICS\".\"PUBLIC\".\"Order \"\"Items\"\"\""
        );
        assert_eq!(sf_literal(r"it's \ ok"), r"'it''s \\ ok'");
        assert_eq!(
            parse_sf_data_type(r#"{"type":"FIXED","precision":38,"scale":0,"nullable":false}"#),
            ("NUMBER(38,0)".to_string(), true, false)
        );
        assert_eq!(
            parse_sf_data_type(r#"{"type":"FIXED","precision":18,"scale":4,"nullable":true}"#),
            ("NUMBER(18,4)".to_string(), false, false)
        );
        assert_eq!(
            parse_sf_data_type(r#"{"type":"TEXT","length":25,"byteLength":100,"fixed":false}"#),
            ("VARCHAR(25)".to_string(), false, false)
        );
        assert_eq!(
            parse_sf_data_type(r#"{"type":"TIMESTAMP_TZ","scale":6,"nullable":true}"#),
            ("TIMESTAMP_TZ(6)".to_string(), false, false)
        );
        assert_eq!(
            parse_sf_data_type(r#"{"type":"VARIANT","nullable":true}"#),
            ("VARIANT".to_string(), false, true)
        );
    }

    fn row(vals: &[&str]) -> Row {
        vals.iter().map(|v| Some((*v).to_string())).collect()
    }

    #[test]
    fn self_referencing_foreign_key_is_not_doubled_and_composite_keys_keep_order() {
        // Snowflake returns a self-referencing FK from BOTH SHOW IMPORTED KEYS and
        // SHOW EXPORTED KEYS.
        let self_fk = row(&[
            "FK_EMP_MGR",
            "1",
            "HR",
            "EMPLOYEE",
            "MANAGER_ID",
            "HR",
            "EMPLOYEE",
            "ID",
        ]);
        // A real 2-column composite FK on another constraint.
        let comp_2 = row(&[
            "FK_ORDER_ITEM",
            "2",
            "SALES",
            "ORDER_LINE",
            "LINE_NO",
            "SALES",
            "ORDER_HDR",
            "LINE_NO",
        ]);
        let comp_1 = row(&[
            "FK_ORDER_ITEM",
            "1",
            "SALES",
            "ORDER_LINE",
            "ORDER_ID",
            "SALES",
            "ORDER_HDR",
            "ID",
        ]);
        let links = snowflake_foreign_keys(&[self_fk.clone(), comp_2, comp_1], &[self_fk]);
        let (foreign_keys, referenced_by) = both_ways(links.clone(), &named("HR", "EMPLOYEE"));
        assert_eq!(
            foreign_keys.len(),
            1,
            "expected 1 self FK: {foreign_keys:?}"
        );
        assert_eq!(foreign_keys[0].columns, vec!["MANAGER_ID"]);
        assert_eq!(foreign_keys[0].references, vec!["ID"]);
        assert_eq!(
            referenced_by.len(),
            1,
            "expected 1 self referenced_by: {referenced_by:?}"
        );
        assert_eq!(referenced_by[0].columns, vec!["MANAGER_ID"]);
        assert_eq!(referenced_by[0].references, vec!["ID"]);

        let (order_fks, _) = both_ways(links, &named("SALES", "ORDER_LINE"));
        assert_eq!(order_fks.len(), 1);
        assert_eq!(order_fks[0].columns, vec!["ORDER_ID", "LINE_NO"]);
        assert_eq!(order_fks[0].references, vec!["ID", "LINE_NO"]);
    }

    #[test]
    fn metadata_error_classification_fails_closed_on_network_and_auth_errors() {
        assert!(is_sf_missing_or_denied(&DatabaseError::new(
            DatabaseErrorCode::Failed,
            "SQL compilation error: Schema 'DB.missing' does not exist or not authorized."
        )));
        assert!(is_sf_missing_or_denied(&DatabaseError::new(
            DatabaseErrorCode::Failed,
            "IO Error: [snowflake] 002043 (02000): SQL compilation error: Object does not exist, or operation cannot be performed."
        )));
        assert!(is_sf_missing_or_denied(&DatabaseError::new(
            DatabaseErrorCode::Failed,
            "Insufficient privileges to operate on table 'ORDERS'"
        )));
        assert!(is_sf_missing_or_denied(&DatabaseError::new(
            DatabaseErrorCode::NotFound,
            "not found"
        )));
        for code in [
            DatabaseErrorCode::Unreachable,
            DatabaseErrorCode::SignIn,
            DatabaseErrorCode::TimeLimit,
            DatabaseErrorCode::Cancelled,
        ] {
            assert!(
                !is_sf_missing_or_denied(&DatabaseError::new(
                    code,
                    "connection dropped or does not exist or not authorized"
                )),
                "{code:?} must never be swallowed as missing/denied"
            );
        }
        assert!(!is_sf_missing_or_denied(&DatabaseError::new(
            DatabaseErrorCode::Failed,
            "IO Error: unexpected EOF while reading from Snowflake"
        )));
    }

    #[test]
    fn sample_fallback_retries_rejection_but_fails_fast_on_transient_or_auth_errors() {
        assert!(should_fallback_from_sample(&DatabaseError::new(
            DatabaseErrorCode::Failed,
            "SQL compilation error: SAMPLE clause is not supported on this table type"
        )));
        for code in [
            DatabaseErrorCode::TimeLimit,
            DatabaseErrorCode::Cancelled,
            DatabaseErrorCode::SignIn,
            DatabaseErrorCode::Unreachable,
            DatabaseErrorCode::NotFound,
            DatabaseErrorCode::Refused,
        ] {
            assert!(
                !should_fallback_from_sample(&DatabaseError::new(code, "boom")),
                "{code:?} must not fall back to LIMIT"
            );
        }
    }

    #[test]
    fn page_show_rows_crosses_page_boundary_and_stops_on_short_page_or_stuck_cursor() {
        let all_rows = [
            row(&["PUBLIC", "ALPHA"]),
            row(&["PUBLIC", "BETA"]),
            row(&["PUBLIC", "GAMMA"]),
            row(&["PUBLIC", "DELTA"]),
            row(&["PUBLIC", "EPSILON"]),
        ];
        let mut seen_cursors: Vec<Option<String>> = Vec::new();
        let fetched = page_show_rows(2, 1, |after| {
            seen_cursors.push(after.map(str::to_string));
            let start = match after {
                None => 0,
                Some(cur) => all_rows
                    .iter()
                    .position(|r| text(r, 1) == cur)
                    .map(|i| i + 1)
                    .unwrap_or(all_rows.len()),
            };
            let end = (start + 2).min(all_rows.len());
            Ok(all_rows[start..end].to_vec())
        })
        .unwrap();
        let names: Vec<String> = fetched.iter().map(|r| text(r, 1)).collect();
        assert_eq!(names, vec!["ALPHA", "BETA", "GAMMA", "DELTA", "EPSILON"]);
        assert_eq!(
            seen_cursors,
            vec![None, Some("BETA".to_string()), Some("DELTA".to_string())]
        );

        // Stuck cursor guard prevents infinite loops if a server repeats the same tail.
        let mut calls = 0usize;
        let stuck = page_show_rows(2, 1, |_after| {
            calls += 1;
            Ok(vec![row(&["PUBLIC", "A"]), row(&["PUBLIC", "B"])])
        })
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(stuck.len(), 4);
    }

    #[test]
    fn resolve_sf_casing_tries_exact_first_falls_back_to_uppercase_and_fails_closed() {
        // Already uppercase skips probing completely.
        let mut calls = Vec::new();
        let got = resolve_sf_casing("TPCH_SF1", |c| {
            calls.push(c.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(got, "TPCH_SF1");
        assert!(calls.is_empty());

        // Exact lowercase/mixed-case match wins without probing uppercase.
        let mut calls = Vec::new();
        let got = resolve_sf_casing("MyMixedDb", |c| {
            calls.push(c.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(got, "MyMixedDb");
        assert_eq!(calls, vec!["MyMixedDb"]);

        // Missing exact lowercase falls back to uppercase on Snowflake SHOW 002043 error.
        let mut calls = Vec::new();
        let got = resolve_sf_casing("tpch_sf1", |c| {
            calls.push(c.to_string());
            if c == "TPCH_SF1" {
                Ok(())
            } else {
                Err(DatabaseError::new(
                    DatabaseErrorCode::Failed,
                    "IO Error: [snowflake] 002043 (02000): SQL compilation error: Object does not exist, or operation cannot be performed.",
                ))
            }
        })
        .unwrap();
        assert_eq!(got, "TPCH_SF1");
        assert_eq!(calls, vec!["tpch_sf1", "TPCH_SF1"]);

        // Network/auth errors fail closed immediately without falling back.
        let mut calls = Vec::new();
        let err = resolve_sf_casing("analytics", |c| {
            calls.push(c.to_string());
            Err(DatabaseError::new(
                DatabaseErrorCode::Unreachable,
                "connection dropped",
            ))
        })
        .unwrap_err();
        assert_eq!(err.code, DatabaseErrorCode::Unreachable);
        assert_eq!(calls, vec!["analytics"]);
    }
}
