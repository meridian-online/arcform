//! SQL Server (MSSQL) specifics for `arc database`: catalogue reads over `sys.*`,
//! `TABLESAMPLE` sampling, and T-SQL quoting.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::catalog::{Facts, both_ways, count, grouped, in_order, named, opt, sorted_names, text};
use super::types::{ColumnEntry, ForeignKey};
use super::{Attached, Clock, DatabaseError, TableDescription, TableKind};

/// Column metadata read from SQL Server's `sys.columns` for `database_write@1` key
/// matching: the formatted SQL Server type, its collation name (for character columns),
/// and whether it holds a whole number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MssqlColumnInfo {
    pub(crate) sql_type: String,
    pub(crate) collation: Option<String>,
    pub(crate) whole_number: bool,
}

/// How many times the rows asked for a SQL Server block sample aims at. SQL Server's
/// `TABLESAMPLE` picks whole 8 KiB pages (hundreds of rows on a narrow table), so a
/// wider margin keeps small samples from under-filling or landing on a single page.
const BLOCK_SAMPLE_MARGIN: f64 = 3.0;

/// A T-SQL identifier: wrapped in `[...]`, each `]` inside doubled.
pub(crate) fn mssql_ident(value: &str) -> String {
    format!("[{}]", value.replace(']', "]]"))
}

/// A T-SQL Unicode string literal: `N'...'` with `'` doubled. T-SQL treats `\` literally,
/// so no backslash escaping is needed.
pub(crate) fn mssql_literal(value: &str) -> String {
    format!("N'{}'", value.replace('\'', "''"))
}

/// Normalise a DuckDB `TIMESTAMP` or `TIMESTAMPTZ` text form into an ISO-8601 string
/// T-SQL's `datetime2(7)` or `datetimeoffset` accepts: replaces the date/time space with
/// `T`, caps fractional digits at 7, and when `with_offset` is true ensures an explicit
/// `[+-]HH:MM` suffix (`+00` -> `+00:00`, `Z` -> `+00:00`, bare -> `+00:00`).
pub(crate) fn format_tsql_temporal(val: &str, with_offset: bool) -> String {
    let normalised = val.trim().replacen(' ', "T", 1);
    let trimmed = normalised.as_str();
    let time_start = trimmed.find('T').map_or(0, |i| i + 1);
    let rest = &trimmed[time_start..];
    let (body, raw_tz) = if let Some(stripped) = trimmed.strip_suffix(['Z', 'z']) {
        (stripped, "Z")
    } else if let Some(rel) = rest.rfind(['+', '-']) {
        let idx = time_start + rel;
        (&trimmed[..idx], &trimmed[idx..])
    } else {
        (trimmed, "")
    };
    let capped_body = if let Some((whole, frac)) = body.split_once('.') {
        if frac.len() > 7 {
            format!("{whole}.{}", &frac[..7])
        } else {
            body.to_string()
        }
    } else {
        body.to_string()
    };
    if !with_offset {
        return capped_body;
    }
    let tz = match raw_tz {
        "" | "Z" | "z" => "+00:00".to_string(),
        s if s.len() == 3 && matches!(s.as_bytes()[0], b'+' | b'-') => format!("{s}:00"),
        s if s.len() == 5 && matches!(s.as_bytes()[0], b'+' | b'-') && !s.contains(':') => {
            format!("{}:{}", &s[..3], &s[3..])
        }
        s => s.to_string(),
    };
    format!("{capped_body}{tz}")
}

/// Format a SQL Server column type from `sys.types.name` and `sys.columns` metadata.
pub(super) fn format_mssql_type(
    type_name: &str,
    max_length: Option<i64>,
    precision: Option<u64>,
    scale: Option<u64>,
) -> String {
    let lower = type_name.to_ascii_lowercase();
    match lower.as_str() {
        "nvarchar" | "nchar" => match max_length {
            Some(-1) => format!("{lower}(max)"),
            Some(n) if n > 0 => format!("{lower}({})", n / 2),
            _ => lower,
        },
        "varchar" | "char" | "varbinary" | "binary" => match max_length {
            Some(-1) => format!("{lower}(max)"),
            Some(n) if n > 0 => format!("{lower}({n})"),
            _ => lower,
        },
        "decimal" | "numeric" => match (precision, scale) {
            (Some(p), Some(s)) => format!("{lower}({p},{s})"),
            _ => lower,
        },
        "datetime2" | "datetimeoffset" | "time" => match scale {
            Some(s) => format!("{lower}({s})"),
            None => lower,
        },
        _ => lower,
    }
}

/// Whether SQL Server itself holds `ty` as a text type (so DuckDB reading it as
/// `VARCHAR` is not a type loss).
pub(super) fn mssql_is_text_type(ty: &str) -> bool {
    let base = ty
        .trim()
        .to_ascii_lowercase()
        .split(['(', ' '])
        .next()
        .unwrap_or_default()
        .to_string();
    matches!(
        base.as_str(),
        "char" | "varchar" | "nchar" | "nvarchar" | "text" | "ntext" | "sysname"
    )
}

/// Compute the `TABLESAMPLE (... PERCENT)` share for a SQL Server table, or `None` when
/// block sampling does not apply (views, unknown row count, small tables where the
/// oversampled percentage would reach 100%).
fn mssql_block_sample_percent(
    estimated_rows: Option<u64>,
    block_sample: bool,
    rows: u64,
) -> Option<f64> {
    estimated_rows
        .filter(|_| block_sample)
        .map(|estimate| rows as f64 * BLOCK_SAMPLE_MARGIN / estimate as f64 * 100.0)
        .filter(|percent| *percent < 100.0)
        .map(|percent| percent.max(0.000_001))
}

/// Whether a SQL Server type name holds a whole number (written unquoted in `IN (...)`).
fn is_whole_number(type_name: &str) -> bool {
    matches!(
        type_name.to_ascii_lowercase().as_str(),
        "tinyint" | "smallint" | "int" | "bigint"
    )
}

impl Attached {
    /// `AND s.name COLLATE Latin1_General_BIN2 = N'<schema>' COLLATE Latin1_General_BIN2`
    /// for a connection that sets `schema:`, matching `SCHEMA_FILTER` and `only_schema`'s
    /// exact case-sensitive schema check consistently.
    fn mssql_schema_filter(&self) -> String {
        self.connection
            .schema
            .as_deref()
            .map(|schema| {
                format!(
                    " AND s.name COLLATE Latin1_General_BIN2 = {} COLLATE Latin1_General_BIN2",
                    mssql_literal(schema)
                )
            })
            .unwrap_or_default()
    }

    pub(super) fn mssql_list(
        &self,
        clock: &Clock,
    ) -> Result<(Vec<super::Row>, Vec<super::Row>), DatabaseError> {
        let filter = self.mssql_schema_filter();
        let tables = self.remote_rows(
            clock,
            &format!(
                "SELECT s.name AS schema_name, o.name AS table_name, RTRIM(o.type) AS kind, \
                 CASE WHEN o.type = 'U' THEN p.row_cnt ELSE NULL END AS est_rows, \
                 CASE WHEN o.type = 'U' THEN a.total_bytes ELSE NULL END AS est_bytes \
                 FROM sys.objects o \
                 JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 OUTER APPLY (\
                     SELECT SUM(CAST(p.rows AS BIGINT)) AS row_cnt \
                     FROM sys.partitions p \
                     WHERE p.object_id = o.object_id AND p.index_id IN (0, 1)\
                 ) p \
                 OUTER APPLY (\
                     SELECT SUM(CAST(au.total_pages AS BIGINT)) * CAST(8192 AS BIGINT) AS total_bytes \
                     FROM sys.partitions p2 \
                     JOIN sys.allocation_units au \
                       ON (au.type IN (1, 3) AND au.container_id = p2.hobt_id) \
                       OR (au.type = 2 AND au.container_id = p2.partition_id) \
                     WHERE p2.object_id = o.object_id\
                 ) a \
                 WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0 \
                 AND s.name NOT IN ('sys', 'INFORMATION_SCHEMA'){filter}"
            ),
        )?;
        let columns = self.remote_rows(
            clock,
            &format!(
                "SELECT s.name AS schema_name, o.name AS table_name, \
                 c.column_id AS pos, c.name AS col_name \
                 FROM sys.columns c \
                 JOIN sys.objects o ON o.object_id = c.object_id \
                 JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0 \
                 AND s.name NOT IN ('sys', 'INFORMATION_SCHEMA'){filter}"
            ),
        )?;
        Ok((tables, columns))
    }

    pub(super) fn mssql_facts(
        &self,
        clock: &Clock,
        schema: &str,
        name: &str,
    ) -> Result<Facts, DatabaseError> {
        let schema_match = if self.connection.schema.is_some() {
            format!(
                "s.name COLLATE Latin1_General_BIN2 = {} COLLATE Latin1_General_BIN2",
                mssql_literal(schema)
            )
        } else {
            format!("s.name = {}", mssql_literal(schema))
        };
        let obj = self.remote_rows(
            clock,
            &format!(
                "SELECT o.object_id AS obj_id, s.name AS schema_name, o.name AS table_name, \
                 RTRIM(o.type) AS kind, \
                 CASE WHEN o.type = 'U' THEN (\
                     SELECT SUM(CAST(p.rows AS BIGINT)) FROM sys.partitions p \
                     WHERE p.object_id = o.object_id AND p.index_id IN (0, 1)\
                 ) ELSE NULL END AS est_rows \
                 FROM sys.objects o \
                 JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 WHERE {schema_match} AND o.name = {} \
                 AND o.type IN ('U', 'V') AND o.is_ms_shipped = 0",
                mssql_literal(name)
            ),
        )?;
        let Some(first) = obj.first() else {
            return Err(self.not_found(schema, name));
        };
        let obj_id: i64 = text(first, 0).parse().map_err(|_| {
            DatabaseError::new(
                super::DatabaseErrorCode::Failed,
                format!("unexpected SQL Server object_id for {schema}.{name}"),
            )
        })?;
        let schema = text(first, 1);
        let name = text(first, 2);
        let obj_type = text(first, 3);
        let kind = match obj_type.as_str() {
            "V" => TableKind::View,
            _ => TableKind::Table,
        };
        let estimated_rows = count(first, 4).filter(|_| kind == TableKind::Table);

        let col_rows = self.remote_rows(
            clock,
            &format!(
                "SELECT c.column_id AS pos, c.name AS col_name, \
                 COALESCE(st.name, t.name) AS type_name, \
                 CAST(c.max_length AS BIGINT) AS max_len, \
                 CAST(c.precision AS INT) AS prec, \
                 CAST(c.scale AS INT) AS scl, \
                 CAST(c.is_nullable AS INT) AS is_nullable \
                 FROM sys.columns c \
                 JOIN sys.types t ON t.user_type_id = c.user_type_id \
                 LEFT JOIN sys.types st ON st.user_type_id = c.system_type_id \
                 WHERE c.object_id = {obj_id}"
            ),
        )?;
        let says_nullable = kind == TableKind::Table;
        let mut whole_numbers = BTreeSet::new();
        let mut ordered: Vec<(u64, ColumnEntry)> = col_rows
            .iter()
            .map(|row| {
                let col_name = text(row, 1);
                let raw_type = text(row, 2);
                if is_whole_number(&raw_type) {
                    whole_numbers.insert(col_name.clone());
                }
                let max_len = opt(row, 3).and_then(|v| v.parse::<i64>().ok());
                let prec = count(row, 4);
                let scl = count(row, 5);
                let formatted = format_mssql_type(&raw_type, max_len, prec, scl);
                (
                    count(row, 0).unwrap_or(0),
                    ColumnEntry {
                        name: col_name,
                        r#type: formatted,
                        nullable: says_nullable.then(|| text(row, 6) != "0"),
                        as_text: false,
                        stats: None,
                    },
                )
            })
            .collect();
        ordered.sort_by_key(|(pos, _)| *pos);
        let columns: Vec<ColumnEntry> = ordered.into_iter().map(|(_, c)| c).collect();

        let key_rows = self.remote_rows(
            clock,
            &format!(
                "SELECT CAST(i.index_id AS VARCHAR(20)) AS idx_id, \
                 CAST(i.is_primary_key AS INT) AS is_pk, \
                 ic.key_ordinal AS ord, c.name AS col_name \
                 FROM sys.indexes i \
                 JOIN sys.index_columns ic \
                 ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
                 JOIN sys.columns c \
                 ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
                 WHERE i.object_id = {obj_id} \
                 AND (i.is_primary_key = 1 OR i.is_unique = 1) \
                 AND i.is_disabled = 0 AND i.is_hypothetical = 0 \
                 AND i.has_filter = 0 AND ic.is_included_column = 0 AND ic.key_ordinal > 0"
            ),
        )?;
        let mut primary_key = Vec::new();
        let mut unique_keys = Vec::new();
        for (_, rows) in grouped(&key_rows, &[0]) {
            let key = in_order(&rows, 2, 3);
            if text(rows[0], 1) == "1" {
                primary_key = key;
            } else {
                unique_keys.push(key);
            }
        }
        unique_keys.sort();
        unique_keys.dedup();

        let link_rows = self.remote_rows(
            clock,
            &format!(
                "SELECT CAST(fk.object_id AS VARCHAR(20)) AS fk_id, \
                 fkc.constraint_column_id AS ord, \
                 fs.name AS from_schema, fo.name AS from_table, fc.name AS from_column, \
                 ts.name AS to_schema, to_obj.name AS to_table, tc.name AS to_column \
                 FROM sys.foreign_keys fk \
                 JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id \
                 JOIN sys.objects fo ON fo.object_id = fk.parent_object_id \
                 JOIN sys.schemas fs ON fs.schema_id = fo.schema_id \
                 JOIN sys.columns fc \
                 ON fc.object_id = fkc.parent_object_id AND fc.column_id = fkc.parent_column_id \
                 JOIN sys.objects to_obj ON to_obj.object_id = fk.referenced_object_id \
                 JOIN sys.schemas ts ON ts.schema_id = to_obj.schema_id \
                 JOIN sys.columns tc \
                 ON tc.object_id = fkc.referenced_object_id AND tc.column_id = fkc.referenced_column_id \
                 WHERE fk.parent_object_id = {obj_id} OR fk.referenced_object_id = {obj_id}"
            ),
        )?;
        let links: Vec<ForeignKey> = grouped(&link_rows, &[0])
            .into_values()
            .map(|rows| ForeignKey {
                from: named(&text(rows[0], 2), &text(rows[0], 3)),
                columns: in_order(&rows, 1, 4),
                to: named(&text(rows[0], 5), &text(rows[0], 6)),
                references: in_order(&rows, 1, 7),
            })
            .collect();
        let (foreign_keys, referenced_by) = both_ways(links, &named(&schema, &name));

        let triggers = self.remote_rows(
            clock,
            &format!(
                "SELECT tr.name AS trigger_name FROM sys.triggers tr \
                 WHERE tr.parent_id = {obj_id} AND tr.is_ms_shipped = 0"
            ),
        )?;

        Ok(Facts {
            description: TableDescription {
                schema: Some(schema),
                name,
                columns,
                primary_key,
                unique_keys,
                foreign_keys,
                referenced_by,
                triggers: sorted_names(&triggers),
                transactional: true,
            },
            kind,
            estimated_rows,
            block_sample: kind == TableKind::Table,
            whole_numbers,
            constraints_unverified: false,
        })
    }

    pub(super) fn mssql_fills_itself(
        &self,
        clock: &Clock,
        schema: &str,
        name: &str,
    ) -> Result<BTreeSet<String>, DatabaseError> {
        let rows = self.remote_rows(
            clock,
            &format!(
                "SELECT c.name AS col_name \
                 FROM sys.columns c \
                 JOIN sys.objects o ON o.object_id = c.object_id \
                 JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 JOIN sys.types t ON t.user_type_id = c.user_type_id \
                 LEFT JOIN sys.types st ON st.user_type_id = c.system_type_id \
                 WHERE s.name = {} AND o.name = {} \
                 AND (c.default_object_id <> 0 OR c.is_identity = 1 OR c.is_computed = 1 \
                 OR c.generated_always_type <> 0 \
                 OR COALESCE(st.name, t.name) IN ('timestamp', 'rowversion'))",
                mssql_literal(schema),
                mssql_literal(name)
            ),
        )?;
        Ok(rows.iter().map(|row| text(row, 0)).collect())
    }

    /// Whether the current SQL Server login can reliably see every foreign key referencing
    /// a table in the database: `sysadmin`, the `dbo` user (`DATABASE_PRINCIPAL_ID() = 1`),
    /// or `db_owner` / database-level `VIEW DEFINITION` with no explicit `DENY VIEW
    /// DEFINITION` (`VW`) or `DENY CONTROL` (`CL`) applying to the caller, `public`, any
    /// role the caller belongs to, or an unresolvable principal.
    pub(super) fn mssql_can_see_all_references(
        &self,
        clock: &Clock,
    ) -> Result<bool, DatabaseError> {
        let rows = self.remote_rows(
            clock,
            "SELECT CASE \
               WHEN IS_SRVROLEMEMBER('sysadmin') = 1 \
                 OR DATABASE_PRINCIPAL_ID() = 1 \
                 OR ( \
                   ( \
                     IS_ROLEMEMBER('db_owner') = 1 \
                     OR HAS_PERMS_BY_NAME(QUOTENAME(DB_NAME()), 'DATABASE', 'VIEW DEFINITION') = 1 \
                   ) \
                   AND NOT EXISTS ( \
                     SELECT 1 \
                     FROM sys.database_permissions p \
                     LEFT JOIN sys.database_principals pr \
                       ON pr.principal_id = p.grantee_principal_id \
                     WHERE p.state = 'D' AND p.type IN ('VW', 'CL') \
                       AND ( \
                         p.grantee_principal_id = DATABASE_PRINCIPAL_ID() \
                         OR p.grantee_principal_id = 0 \
                         OR pr.principal_id IS NULL \
                         OR (pr.type = 'R' AND ISNULL(IS_ROLEMEMBER(pr.name), 1) = 1) \
                       ) \
                   ) \
                 ) \
               THEN 1 ELSE 0 \
             END AS ok",
        )?;
        Ok(rows.first().is_some_and(|row| text(row, 0) == "1"))
    }

    /// Exact SQL Server column types and collations for every column of `schema.name`,
    /// keyed by lowercased column name, so `database_write@1` `add_new` can evaluate
    /// character-key deduplication and `NOT EXISTS` using the destination's collation.
    pub(super) fn mssql_column_info(
        &self,
        clock: &Clock,
        schema: &str,
        name: &str,
    ) -> Result<BTreeMap<String, MssqlColumnInfo>, DatabaseError> {
        let rows = self.remote_rows(
            clock,
            &format!(
                "SELECT c.name AS col_name, COALESCE(st.name, t.name) AS type_name, \
                 CAST(c.max_length AS BIGINT) AS max_len, \
                 CAST(c.precision AS INT) AS prec, \
                 CAST(c.scale AS INT) AS scl, \
                 c.collation_name AS coll \
                 FROM sys.columns c \
                 JOIN sys.objects o ON o.object_id = c.object_id \
                 JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 JOIN sys.types t ON t.user_type_id = c.user_type_id \
                 LEFT JOIN sys.types st ON st.user_type_id = c.system_type_id \
                 WHERE s.name = {} AND o.name = {}",
                mssql_literal(schema),
                mssql_literal(name)
            ),
        )?;
        let mut out = BTreeMap::new();
        for row in &rows {
            let col_name = text(row, 0);
            let raw_type = text(row, 1);
            let max_len = opt(row, 2).and_then(|v| v.parse::<i64>().ok());
            let prec = count(row, 3);
            let scl = count(row, 4);
            let collation = opt(row, 5).filter(|v| !v.is_empty());
            out.insert(
                col_name.to_lowercase(),
                MssqlColumnInfo {
                    sql_type: format_mssql_type(&raw_type, max_len, prec, scl),
                    collation,
                    whole_number: is_whole_number(&raw_type),
                },
            );
        }
        Ok(out)
    }

    pub(super) fn take_mssql(
        &self,
        clock: &Clock,
        facts: &Facts,
        rows: u64,
        path: &Path,
    ) -> Result<(u64, &'static str), DatabaseError> {
        let table = format!(
            "{}.{}",
            mssql_ident(facts.schema()),
            mssql_ident(&facts.description.name)
        );
        let share = mssql_block_sample_percent(facts.estimated_rows, facts.block_sample, rows);
        if let Some(percent) = share {
            let taken = self.copy_remote(
                clock,
                &format!(
                    "SELECT TOP ({rows}) * FROM \
                     (SELECT * FROM {table} TABLESAMPLE ({percent:.6} PERCENT)) AS s \
                     ORDER BY NEWID()"
                ),
                path,
            )?;
            if taken > 0 {
                return Ok((taken, "tablesample system"));
            }
        }
        let taken =
            self.copy_remote(clock, &format!("SELECT TOP ({rows}) * FROM {table}"), path)?;
        Ok((taken, "limit"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mssql_quoting_doubles_brackets_and_quotes() {
        assert_eq!(mssql_ident("Order Items"), "[Order Items]");
        assert_eq!(mssql_ident("a]b"), "[a]]b]");
        assert_eq!(mssql_literal("O'Brien"), "N'O''Brien'");
        assert_eq!(mssql_literal(r#"it's\test"#), r#"N'it''s\test'"#);
    }

    #[test]
    fn mssql_type_formatting_handles_lengths_precision_and_max() {
        assert_eq!(
            format_mssql_type("nvarchar", Some(-1), None, None),
            "nvarchar(max)"
        );
        assert_eq!(
            format_mssql_type("nvarchar", Some(100), None, None),
            "nvarchar(50)"
        );
        assert_eq!(
            format_mssql_type("varchar", Some(80), None, None),
            "varchar(80)"
        );
        assert_eq!(
            format_mssql_type("decimal", None, Some(18), Some(4)),
            "decimal(18,4)"
        );
        assert_eq!(
            format_mssql_type("datetimeoffset", None, None, Some(7)),
            "datetimeoffset(7)"
        );
        assert_eq!(
            format_mssql_type("uniqueidentifier", Some(16), None, None),
            "uniqueidentifier"
        );
    }

    #[test]
    fn mssql_text_type_classification() {
        for ty in [
            "varchar(50)",
            "nvarchar(max)",
            "char(10)",
            "nchar(5)",
            "text",
            "ntext",
            "sysname",
        ] {
            assert!(mssql_is_text_type(ty), "{ty}");
        }
        for ty in [
            "xml",
            "uniqueidentifier",
            "int",
            "decimal(18,4)",
            "varbinary(max)",
        ] {
            assert!(!mssql_is_text_type(ty), "{ty}");
        }
    }

    #[test]
    fn tsql_temporal_normalises_offsets_spaces_and_fractional_seconds() {
        assert_eq!(
            format_tsql_temporal("2026-03-01 12:30:00+00", true),
            "2026-03-01T12:30:00+00:00"
        );
        assert_eq!(
            format_tsql_temporal("2026-03-01T12:30:00.123456+10", true),
            "2026-03-01T12:30:00.123456+10:00"
        );
        assert_eq!(
            format_tsql_temporal("2026-03-01T12:30:00Z", true),
            "2026-03-01T12:30:00+00:00"
        );
        assert_eq!(
            format_tsql_temporal("2026-03-01T12:30:00.123456789+05:30", true),
            "2026-03-01T12:30:00.1234567+05:30"
        );
        assert_eq!(
            format_tsql_temporal("2026-03-01 12:30:00.123456789", false),
            "2026-03-01T12:30:00.1234567"
        );
        assert_eq!(
            format_tsql_temporal("2026-03-01T12:30:00.123456+00", false),
            "2026-03-01T12:30:00.123456"
        );
    }

    #[test]
    fn mssql_block_sample_percent_selects_or_falls_back() {
        // Views, missing estimates, zero rows, and tables where 3x rows >= 100% fall back.
        assert_eq!(mssql_block_sample_percent(Some(20_000), false, 1_000), None);
        assert_eq!(mssql_block_sample_percent(None, true, 1_000), None);
        assert_eq!(mssql_block_sample_percent(Some(0), true, 1_000), None);
        assert_eq!(mssql_block_sample_percent(Some(1_000), true, 1_000), None);
        assert_eq!(mssql_block_sample_percent(Some(3_000), true, 1_000), None);
        // Large table picks a bounded percentage below 100%.
        let pct = mssql_block_sample_percent(Some(20_000), true, 1_000).unwrap();
        assert!((pct - 15.0).abs() < 1e-9, "{pct}");
        // Huge table clamps to a positive floor rather than 0%.
        let tiny = mssql_block_sample_percent(Some(u64::MAX), true, 1).unwrap();
        assert_eq!(tiny, 0.000_001);
    }
}
