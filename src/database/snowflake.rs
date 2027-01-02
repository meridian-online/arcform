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

/// Ensure the pinned Snowflake ADBC driver pack is present and point
/// `SNOWFLAKE_ADBC_DRIVER_PATH` at it before DuckDB loads the `snowflake` extension
/// in-process.
///
/// Respects a pre-set `SNOWFLAKE_ADBC_DRIVER_PATH` pointing at an existing file.
pub(super) fn ensure_process_snowflake_driver(offline: bool) -> Result<(), DatabaseError> {
    let env_name = crate::local_assets::catalogue::SNOWFLAKE_DRIVER_ENV;
    if let Some(existing) = std::env::var_os(env_name)
        && !existing.is_empty()
        && Path::new(&existing).is_file()
    {
        return Ok(());
    }
    let path =
        crate::local_assets::run_plan::ensure_snowflake_driver_path(offline).map_err(|e| {
            DatabaseError::new(
                DatabaseErrorCode::Failed,
                format!("arc could not prepare the Snowflake driver: {e}"),
            )
        })?;
    // SAFETY: `arc database` opens connections on its main thread before spawning worker
    // threads (in `serve.rs`, `Session::open_with_oauth` runs before `read_loop` spawns).
    unsafe {
        std::env::set_var(env_name, &path);
    }
    Ok(())
}

struct SfRelation {
    schema: String,
    name: String,
    kind: TableKind,
    estimated_rows: Option<u64>,
}

impl Attached {
    /// The database this Snowflake connection targets, if declared.
    pub(super) fn sf_database(&self) -> Option<&str> {
        self.connection
            .database
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
    }

    fn sf_scope_clause(&self) -> String {
        match (
            self.sf_database(),
            self.connection
                .schema
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) {
            (Some(db), Some(schema)) => format!("IN SCHEMA {}.{}", sf_ident(db), sf_ident(schema)),
            (None, Some(schema)) => format!("IN SCHEMA {}", sf_ident(schema)),
            (Some(db), None) => format!("IN DATABASE {}", sf_ident(db)),
            (None, None) => String::new(),
        }
    }

    fn sf_schema_scope(&self, schema: &str) -> String {
        match self.sf_database() {
            Some(db) => format!("IN SCHEMA {}.{}", sf_ident(db), sf_ident(schema)),
            None => format!("IN SCHEMA {}", sf_ident(schema)),
        }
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
    pub(super) fn snowflake_list(
        &self,
        clock: &Clock,
    ) -> Result<(Vec<Row>, Vec<Row>), DatabaseError> {
        let scope = self.sf_scope_clause();
        let non_info = "upper(\"schema_name\") <> 'INFORMATION_SCHEMA'";
        let show_tables = format!("SHOW TABLES {scope}");
        let mut tables = self.sf_select(
            clock,
            "\"schema_name\"::VARCHAR, \"name\"::VARCHAR, 'BASE TABLE'::VARCHAR, \
             \"rows\"::VARCHAR, \"bytes\"::VARCHAR",
            show_tables.trim_end(),
            non_info,
        )?;
        let show_views = format!("SHOW VIEWS {scope}");
        let views = self.sf_select(
            clock,
            "\"schema_name\"::VARCHAR, \"name\"::VARCHAR, 'VIEW'::VARCHAR, \
             NULL::VARCHAR, NULL::VARCHAR",
            show_views.trim_end(),
            non_info,
        )?;
        tables.extend(views);

        // `SHOW COLUMNS` also runs without a warehouse; if a very large database hits
        // Snowflake's 10,000-row SHOW cap or denies column listing at database scope,
        // keep the table list intact and let `describe` fetch one table's columns.
        let show_columns = format!("SHOW COLUMNS {scope}");
        let columns = match self.sf_select(
            clock,
            "\"schema_name\"::VARCHAR, \"table_name\"::VARCHAR, \
             row_number() OVER (PARTITION BY \"schema_name\", \"table_name\")::VARCHAR, \
             \"column_name\"::VARCHAR",
            show_columns.trim_end(),
            non_info,
        ) {
            Ok(rows) => rows,
            Err(e)
                if matches!(
                    e.code,
                    DatabaseErrorCode::TimeLimit | DatabaseErrorCode::Cancelled
                ) =>
            {
                return Err(e);
            }
            Err(_) => Vec::new(),
        };
        Ok((tables, columns))
    }

    /// Resolve a requested `(schema, name)` against `SHOW TABLES` / `SHOW VIEWS` in
    /// `schema`, matching exact spelling first and falling back to a unique case-insensitive
    /// match (so `tpch_sf1.nation` finds `TPCH_SF1.NATION`).
    fn sf_find_relation(
        &self,
        clock: &Clock,
        schema: &str,
        name: &str,
    ) -> Result<SfRelation, DatabaseError> {
        let try_schema = |s: &str| -> Result<Option<SfRelation>, DatabaseError> {
            let scope = self.sf_schema_scope(s);
            let like = sf_like_exact(name);
            let table_rows = self.sf_select(
                clock,
                "\"schema_name\"::VARCHAR, \"name\"::VARCHAR, \"rows\"::VARCHAR",
                &format!("SHOW TABLES LIKE {like} {scope}"),
                "",
            );
            if let Ok(rows) = table_rows {
                if let Some(row) = pick_matching_row(&rows, name) {
                    return Ok(Some(SfRelation {
                        schema: text(row, 0),
                        name: text(row, 1),
                        kind: TableKind::Table,
                        estimated_rows: count(row, 2),
                    }));
                }
            } else if let Err(e) = table_rows
                && matches!(
                    e.code,
                    DatabaseErrorCode::TimeLimit | DatabaseErrorCode::Cancelled
                )
            {
                return Err(e);
            }

            let view_rows = self.sf_select(
                clock,
                "\"schema_name\"::VARCHAR, \"name\"::VARCHAR",
                &format!("SHOW VIEWS LIKE {like} {scope}"),
                "",
            );
            if let Ok(rows) = view_rows {
                if let Some(row) = pick_matching_row(&rows, name) {
                    return Ok(Some(SfRelation {
                        schema: text(row, 0),
                        name: text(row, 1),
                        kind: TableKind::View,
                        estimated_rows: None,
                    }));
                }
            } else if let Err(e) = view_rows
                && matches!(
                    e.code,
                    DatabaseErrorCode::TimeLimit | DatabaseErrorCode::Cancelled
                )
            {
                return Err(e);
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
        let SfRelation {
            schema: actual_schema,
            name: actual_name,
            kind,
            estimated_rows,
        } = self.sf_find_relation(clock, schema, name)?;
        let full = sf_table(self.sf_database(), &actual_schema, &actual_name);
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

        if kind == TableKind::Table {
            let ok_or_empty =
                |res: Result<Vec<Row>, DatabaseError>| -> Result<Vec<Row>, DatabaseError> {
                    match res {
                        Ok(rows) => Ok(rows),
                        Err(e)
                            if matches!(
                                e.code,
                                DatabaseErrorCode::TimeLimit | DatabaseErrorCode::Cancelled
                            ) =>
                        {
                            Err(e)
                        }
                        Err(_) => Ok(Vec::new()),
                    }
                };

            let pk_rows = ok_or_empty(self.sf_select(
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

            let uq_rows = ok_or_empty(self.sf_select(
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
            let mut fk_rows = ok_or_empty(self.sf_select(
                clock,
                fk_proj,
                &format!("SHOW IMPORTED KEYS IN TABLE {full}"),
                "",
            ))?;
            fk_rows.extend(ok_or_empty(self.sf_select(
                clock,
                fk_proj,
                &format!("SHOW EXPORTED KEYS IN TABLE {full}"),
                "",
            ))?);
            let mut seen_fk = BTreeSet::new();
            for (key, rows) in grouped(&fk_rows, &[2, 3, 0]) {
                if !seen_fk.insert(key) {
                    continue;
                }
                links.push(ForeignKey {
                    from: named(&text(rows[0], 2), &text(rows[0], 3)),
                    columns: in_order(&rows, 1, 4),
                    to: named(&text(rows[0], 5), &text(rows[0], 6)),
                    references: in_order(&rows, 1, 7),
                });
            }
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
            constraints_unverified: false,
        })
    }

    /// Columns Snowflake fills itself on insert (explicit `DEFAULT` or `AUTOINCREMENT`).
    pub(super) fn snowflake_fills_itself(
        &self,
        clock: &Clock,
        schema: &str,
        name: &str,
    ) -> Result<BTreeSet<String>, DatabaseError> {
        let full = sf_table(self.sf_database(), schema, name);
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
    /// back to `LIMIT` for views or when `SAMPLE` returns nothing on a non-empty table.
    pub(super) fn take_snowflake(
        &self,
        clock: &Clock,
        facts: &Facts,
        rows: u64,
        path: &Path,
    ) -> Result<(u64, &'static str), DatabaseError> {
        let table = sf_table(self.sf_database(), facts.schema(), &facts.description.name);
        if facts.kind == TableKind::Table {
            let taken = self.copy_remote(
                clock,
                &format!("SELECT * FROM {table} SAMPLE ({rows} ROWS)"),
                path,
            )?;
            if taken > 0 || facts.estimated_rows == Some(0) {
                return Ok((taken, "sample"));
            }
        }
        let taken =
            self.copy_remote(clock, &format!("SELECT * FROM {table} LIMIT {rows}"), path)?;
        Ok((taken, "limit"))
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
}
