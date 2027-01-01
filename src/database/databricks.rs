//! Databricks specifics for `arc database`: catalogue reads over Unity Catalog's
//! `information_schema`, `TABLESAMPLE` sampling, and Databricks SQL quoting.
//!
//! DuckDB's `databricks` extension runs a `databricks_query` statement while the DuckDB
//! query around it is planned, and runs it again each time a prepared query is executed.
//! So a statement here is always sent by [`duckdb::Connection::execute_batch`], which
//! plans it once: see [`Attached::databricks_rows`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::catalog::{Facts, both_ways, count, grouped, in_order, named, opt, sorted_names, text};
use super::types::{ColumnEntry, ForeignKey};
use super::{Attached, Clock, DatabaseError, Row, TableDescription, TableKind};

/// How many times the rows asked for a sample aims at: `TABLESAMPLE` keeps each row by
/// chance, so a share aimed at exactly the rows wanted would often return fewer.
const SAMPLE_MARGIN: f64 = 1.5;

/// A Databricks identifier: in backticks, each one inside doubled.
pub(crate) fn dbx_ident(value: &str) -> String {
    format!("`{}`", value.replace('`', "``"))
}

/// A Databricks string literal. A backslash escapes inside one, so both it and `'` are
/// escaped with one.
pub(crate) fn dbx_literal(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// `catalogue.schema.table`, each part quoted.
pub(crate) fn dbx_table(catalogue: &str, schema: &str, table: &str) -> String {
    format!(
        "{}.{}.{}",
        dbx_ident(catalogue),
        dbx_ident(schema),
        dbx_ident(table)
    )
}

/// The first word of a Databricks type: `decimal` of `decimal(18,4)`.
fn base_type(ty: &str) -> String {
    ty.split(['(', '<', ' '])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// Whether a value of `ty` lands as text though Databricks does not hold it as text: a
/// type DuckDB's extension has no DuckDB type for, such as `geography`.
fn lands_as_text(ty: &str) -> bool {
    !matches!(
        base_type(ty).as_str(),
        "string"
            | "varchar"
            | "char"
            | "array"
            | "map"
            | "struct"
            | "decimal"
            | "interval"
            | "boolean"
            | "tinyint"
            | "smallint"
            | "int"
            | "bigint"
            | "float"
            | "double"
            | "date"
            | "timestamp"
            | "timestamp_ntz"
            | "binary"
            | "variant"
            | "void"
    )
}

/// Whether `ty` holds a whole number, which is written unquoted in `IN (...)`.
fn is_whole_number(ty: &str) -> bool {
    matches!(
        base_type(ty).as_str(),
        "tinyint" | "smallint" | "int" | "bigint"
    )
}

/// Whether `ty` is a type whose values compare as a quoted string does.
fn is_text(ty: &str) -> bool {
    matches!(base_type(ty).as_str(), "string" | "varchar" | "char")
}

/// `value`, a key DuckDB wrote as text (or as hexadecimal for a `BLOB`), as Databricks
/// reads it in a comparison with a column of `ty`.
pub(super) fn dbx_key_literal(value: &str, ty: Option<&str>, duck_ty: &str) -> String {
    if duck_ty == "BLOB" {
        return format!("X'{value}'");
    }
    let value = match duck_ty {
        "TIMESTAMPTZ" | "TIMESTAMP WITH TIME ZONE" => super::format_tsql_temporal(value, true),
        _ => value.to_string(),
    };
    match ty {
        Some(ty) if is_whole_number(ty) && value.parse::<i64>().is_ok() => value,
        Some(ty) if !is_text(ty) && !lands_as_text(ty) => {
            format!("CAST({} AS {ty})", dbx_literal(&value))
        }
        _ => dbx_literal(&value),
    }
}

/// Whether a write that fails leaves `kind` as it was. Delta and Iceberg tables keep the
/// version before it; a table over files of another `format` does not. A view holds no
/// rows to lose.
fn undoes_a_failed_write(kind: TableKind, format: &str) -> bool {
    kind == TableKind::View
        || ["DELTA", "ICEBERG"]
            .iter()
            .any(|kept| format.eq_ignore_ascii_case(kept))
}

/// The columns Databricks fills when a row names none (a default, an identity or a
/// generated column), read from a table's `SHOW CREATE TABLE` text. Its
/// `information_schema` holds none of the three. `columns` are the table's own, in
/// order, which is how the start of one is told from a field of a struct before it.
fn filled_columns(ddl: &str, columns: &[String]) -> BTreeSet<String> {
    let mut filled = BTreeSet::new();
    let mut waiting = columns.iter().peekable();
    let mut current: Option<&String> = None;
    for piece in column_pieces(ddl) {
        if let Some(next) = waiting.peek()
            && piece.name.as_deref() == Some(next.as_str())
        {
            current = waiting.next();
        }
        if let Some(column) = current
            && piece
                .words
                .iter()
                .any(|word| word == "DEFAULT" || word == "GENERATED")
        {
            filled.insert(column.clone());
        }
    }
    filled
}

/// What stands between two commas of a `CREATE TABLE` statement's column list.
struct Piece {
    /// The name it opens with, unquoted, where whitespace follows it: a struct's field
    /// is followed by `:`.
    name: Option<String>,
    /// Its words outside quotes and brackets.
    words: Vec<String>,
}

/// Cut the column list of a `CREATE TABLE` statement at its own commas, reading quoted
/// names and strings whole.
fn column_pieces(ddl: &str) -> Vec<Piece> {
    let mut pieces = Vec::new();
    let mut depth = 0usize;
    let mut bare = String::new();
    let mut name: Option<String> = None;
    let mut chars = ddl.chars().peekable();
    let finish = |bare: &mut String, name: &mut Option<String>, pieces: &mut Vec<Piece>| {
        let text = std::mem::take(bare);
        let quoted = name.take();
        let words: Vec<String> = text.split_whitespace().map(str::to_string).collect();
        pieces.push(Piece {
            name: quoted.or_else(|| words.first().cloned()),
            words,
        });
    };
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' => {
                while let Some(inside) = chars.next() {
                    match inside {
                        '\\' => {
                            chars.next();
                        }
                        _ if inside == c => break,
                        _ => {}
                    }
                }
                bare.push(' ');
            }
            '`' => {
                let mut value = String::new();
                while let Some(inside) = chars.next() {
                    if inside == '`' {
                        if chars.peek() != Some(&'`') {
                            break;
                        }
                        chars.next();
                    }
                    value.push(inside);
                }
                if depth == 1 && bare.trim().is_empty() && chars.peek() != Some(&':') {
                    name = Some(value);
                }
                bare.push(' ');
            }
            '(' => {
                depth += 1;
                if depth == 1 {
                    bare.clear();
                    name = None;
                } else {
                    bare.push(' ');
                }
            }
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    finish(&mut bare, &mut name, &mut pieces);
                    return pieces;
                }
                bare.push(' ');
            }
            ',' if depth == 1 => finish(&mut bare, &mut name, &mut pieces),
            _ if depth <= 1 => bare.push(c),
            _ => {}
        }
    }
    pieces
}

impl Attached {
    /// The catalogue this connection is attached to.
    pub(super) fn dbx_catalogue(&self) -> &str {
        self.connection
            .database
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
    }

    /// `name` of this catalogue's `information_schema`.
    fn dbx_info(&self, name: &str) -> String {
        dbx_table(self.dbx_catalogue(), "information_schema", name)
    }

    /// The rows of the Databricks statement `sql`, each value as text. It is landed in a
    /// temporary table first, so that it runs once: a prepared query that holds one runs
    /// it again when it is executed.
    pub(super) fn databricks_rows(
        &self,
        clock: &Clock,
        sql: &str,
    ) -> Result<Vec<Row>, DatabaseError> {
        self.refresh_statement_timeout(clock)?;
        self.guarded(clock, |conn| {
            conn.execute_batch(&format!(
                "CREATE OR REPLACE TEMP TABLE __arc_remote_rows AS \
                 SELECT COLUMNS(*)::VARCHAR FROM databricks_query({}, {});",
                super::literal(&self.alias),
                super::literal(sql)
            ))
        })?;
        self.local_rows(clock, "SELECT * FROM temp.main.__arc_remote_rows")
    }

    pub(super) fn databricks_list(
        &self,
        clock: &Clock,
    ) -> Result<(Vec<Row>, Vec<Row>), DatabaseError> {
        let filter = match self.connection.schema.as_deref() {
            Some(schema) => format!("table_schema = {}", dbx_literal(&schema.to_lowercase())),
            None => "table_schema <> 'information_schema'".to_string(),
        };
        // Databricks keeps no row count or size it lists for every table.
        let tables = self.databricks_rows(
            clock,
            &format!(
                "SELECT table_schema, table_name, \
                 CASE WHEN table_type LIKE '%VIEW' THEN 'VIEW' ELSE 'BASE TABLE' END AS kind, \
                 CAST(NULL AS BIGINT) AS row_count, CAST(NULL AS BIGINT) AS size \
                 FROM {} WHERE {filter}",
                self.dbx_info("tables")
            ),
        )?;
        let columns = self.databricks_rows(
            clock,
            &format!(
                "SELECT table_schema, table_name, ordinal_position, column_name \
                 FROM {} WHERE {filter}",
                self.dbx_info("columns")
            ),
        )?;
        Ok((tables, columns))
    }

    pub(super) fn databricks_facts(
        &self,
        clock: &Clock,
        schema: &str,
        name: &str,
    ) -> Result<Facts, DatabaseError> {
        let (s, t) = (dbx_literal(schema), dbx_literal(name));
        // One statement for all of it, since each is a round trip of its own. The first
        // column says which part a row belongs to.
        let rows = self.databricks_rows(
            clock,
            &format!(
                "SELECT 'table' AS part, table_type AS a, data_source_format AS b, \
                 '' AS c, '' AS d, '' AS e, '' AS f, '' AS g, '' AS h \
                 FROM {tables} WHERE table_schema = {s} AND table_name = {t} \
                 UNION ALL SELECT 'column', CAST(ordinal_position AS STRING), column_name, \
                 full_data_type, is_nullable, '', '', '', '' \
                 FROM {columns} WHERE table_schema = {s} AND table_name = {t} \
                 UNION ALL SELECT 'key', c.constraint_name, c.constraint_type, \
                 CAST(k.ordinal_position AS STRING), k.column_name, '', '', '', '' \
                 FROM {constraints} c JOIN {usage} k \
                 ON k.constraint_schema = c.constraint_schema \
                 AND k.constraint_name = c.constraint_name \
                 AND k.table_schema = c.table_schema AND k.table_name = c.table_name \
                 WHERE c.table_schema = {s} AND c.table_name = {t} \
                 AND c.constraint_type IN ('PRIMARY KEY', 'UNIQUE') \
                 UNION ALL SELECT 'link', CONCAT(f.constraint_schema, '.', f.constraint_name), \
                 CAST(f.ordinal_position AS STRING), f.table_schema, f.table_name, f.column_name, \
                 u.table_schema, u.table_name, u.column_name \
                 FROM {links} r JOIN {usage} f \
                 ON f.constraint_schema = r.constraint_schema \
                 AND f.constraint_name = r.constraint_name \
                 JOIN {usage} u ON u.constraint_catalog = r.unique_constraint_catalog \
                 AND u.constraint_schema = r.unique_constraint_schema \
                 AND u.constraint_name = r.unique_constraint_name \
                 AND u.ordinal_position = f.position_in_unique_constraint \
                 WHERE (f.table_schema = {s} AND f.table_name = {t}) \
                 OR (u.table_schema = {s} AND u.table_name = {t})",
                tables = self.dbx_info("tables"),
                columns = self.dbx_info("columns"),
                constraints = self.dbx_info("table_constraints"),
                usage = self.dbx_info("key_column_usage"),
                links = self.dbx_info("referential_constraints"),
            ),
        )?;
        let mut parts: BTreeMap<String, Vec<Row>> = BTreeMap::new();
        for mut row in rows {
            let part = row.remove(0).unwrap_or_default();
            parts.entry(part).or_default().push(row);
        }
        let mut part = |name: &str| parts.remove(name).unwrap_or_default();

        let table = part("table");
        let Some(table) = table.first() else {
            return Err(self.not_found(schema, name));
        };
        let kind = if text(table, 0).ends_with("VIEW") {
            TableKind::View
        } else {
            TableKind::Table
        };
        let format = opt(table, 1).unwrap_or_default();

        let mut whole_numbers = BTreeSet::new();
        let mut columns: Vec<(u64, ColumnEntry)> = part("column")
            .iter()
            .map(|row| {
                let (name, ty) = (text(row, 1), text(row, 2));
                if is_whole_number(&ty) {
                    whole_numbers.insert(name.clone());
                }
                (
                    count(row, 0).unwrap_or(0),
                    ColumnEntry {
                        name,
                        as_text: lands_as_text(&ty),
                        r#type: ty,
                        nullable: (kind == TableKind::Table).then(|| text(row, 3) != "NO"),
                        stats: None,
                    },
                )
            })
            .collect();
        columns.sort_by_key(|(position, _)| *position);

        let mut primary_key = Vec::new();
        let mut unique_keys = Vec::new();
        for (_, rows) in grouped(&part("key"), &[0]) {
            let key = in_order(&rows, 2, 3);
            if text(rows[0], 1) == "PRIMARY KEY" {
                primary_key = key;
            } else {
                unique_keys.push(key);
            }
        }
        unique_keys.sort();

        let links: Vec<ForeignKey> = grouped(&part("link"), &[0])
            .into_values()
            .map(|rows| ForeignKey {
                from: named(&text(rows[0], 2), &text(rows[0], 3)),
                columns: in_order(&rows, 1, 4),
                to: named(&text(rows[0], 5), &text(rows[0], 6)),
                references: in_order(&rows, 1, 7),
            })
            .collect();
        let (foreign_keys, referenced_by) = both_ways(links, &named(schema, name));

        let estimated_rows = if kind == TableKind::Table {
            self.databricks_row_count(clock, schema, name)?
        } else {
            None
        };
        Ok(Facts {
            description: TableDescription {
                schema: Some(schema.to_string()),
                name: name.to_string(),
                columns: columns.into_iter().map(|(_, column)| column).collect(),
                primary_key,
                unique_keys,
                foreign_keys,
                referenced_by,
                triggers: sorted_names(&[]),
                transactional: undoes_a_failed_write(kind, &format),
            },
            kind,
            estimated_rows,
            block_sample: kind == TableKind::Table,
            whole_numbers,
            constraints_unverified: false,
        })
    }

    /// The row count Databricks keeps with a table, where it keeps one. A table it will
    /// not describe has none, and only the time limit or a cancellation is a failure.
    fn databricks_row_count(
        &self,
        clock: &Clock,
        schema: &str,
        name: &str,
    ) -> Result<Option<u64>, DatabaseError> {
        use super::DatabaseErrorCode::{Cancelled, TimeLimit};
        let described = self.databricks_rows(
            clock,
            &format!(
                "DESCRIBE TABLE EXTENDED {} AS JSON",
                dbx_table(self.dbx_catalogue(), schema, name)
            ),
        );
        match described {
            Ok(rows) => Ok(rows.first().and_then(|row| kept_row_count(&text(row, 0)))),
            Err(e) if matches!(e.code, TimeLimit | Cancelled) => Err(e),
            Err(_) => Ok(None),
        }
    }

    /// The storage format of a table (`DELTA`, `CSV`), and the columns Databricks fills
    /// itself.
    pub(super) fn databricks_storage(
        &self,
        clock: &Clock,
        schema: &str,
        name: &str,
        columns: &[String],
    ) -> Result<(Option<String>, BTreeSet<String>), DatabaseError> {
        let format = self
            .databricks_rows(
                clock,
                &format!(
                    "SELECT data_source_format FROM {} WHERE table_schema = {} \
                     AND table_name = {}",
                    self.dbx_info("tables"),
                    dbx_literal(schema),
                    dbx_literal(name)
                ),
            )?
            .first()
            .and_then(|row| opt(row, 0));
        let ddl = self.databricks_rows(
            clock,
            &format!(
                "SHOW CREATE TABLE {}",
                dbx_table(self.dbx_catalogue(), schema, name)
            ),
        )?;
        let filled = ddl
            .first()
            .map(|row| filled_columns(&text(row, 0), columns))
            .unwrap_or_default();
        Ok((format, filled))
    }

    /// Write a sample of a table to `path`. Where Databricks keeps a row count above the
    /// rows wanted, it is a random draw over the whole table; otherwise it is the first
    /// rows the warehouse returns.
    pub(super) fn take_databricks(
        &self,
        clock: &Clock,
        facts: &Facts,
        rows: u64,
        path: &Path,
    ) -> Result<(u64, &'static str), DatabaseError> {
        let table = dbx_table(
            self.dbx_catalogue(),
            facts.schema(),
            &facts.description.name,
        );
        if let Some(percent) = facts
            .estimated_rows
            .filter(|_| facts.block_sample)
            .and_then(|estimate| sample_percent(estimate, rows))
        {
            let taken = self.copy_remote(
                clock,
                &format!(
                    "SELECT * FROM (SELECT * FROM {table} TABLESAMPLE ({percent:.6} PERCENT)) \
                     ORDER BY rand() LIMIT {rows}"
                ),
                path,
            )?;
            if taken > 0 {
                return Ok((taken, "tablesample"));
            }
        }
        let taken =
            self.copy_remote(clock, &format!("SELECT * FROM {table} LIMIT {rows}"), path)?;
        Ok((taken, "limit"))
    }
}

/// The share of a table of `estimate` rows to sample for `rows` of them, in percent, or
/// `None` where that is all of it.
fn sample_percent(estimate: u64, rows: u64) -> Option<f64> {
    (estimate > 0)
        .then(|| rows as f64 * SAMPLE_MARGIN / estimate as f64 * 100.0)
        .filter(|percent| *percent < 100.0)
        .map(|percent| percent.max(0.000_001))
}

/// `statistics.num_rows` of a `DESCRIBE TABLE EXTENDED ... AS JSON` answer.
fn kept_row_count(described: &str) -> Option<u64> {
    serde_json::from_str::<serde_json::Value>(described)
        .ok()?
        .get("statistics")?
        .get("num_rows")?
        .as_u64()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_strings_are_quoted_as_databricks_reads_them() {
        assert_eq!(dbx_table("c", "s", "we`ird"), "`c`.`s`.`we``ird`");
        // A lone backslash would otherwise escape the closing quote.
        assert_eq!(dbx_literal(r"it's \"), r"'it\'s \\'");
    }

    #[test]
    fn only_delta_and_iceberg_tables_undo_a_failed_write() {
        for (kind, format, undone) in [
            (TableKind::Table, "DELTA", true),
            (TableKind::Table, "iceberg", true),
            (TableKind::Table, "PARQUET", false),
            (TableKind::View, "", true),
        ] {
            assert_eq!(undoes_a_failed_write(kind, format), undone, "{format}");
        }
    }

    #[test]
    fn a_key_is_written_as_its_columns_type() {
        for (value, ty, duck, written) in [
            ("42", "bigint", "BIGINT", "42"),
            ("42", "string", "VARCHAR", "'42'"),
            ("a'b", "string", "VARCHAR", r"'a\'b'"),
            ("a", "string collate UTF8_LCASE", "VARCHAR", "'a'"),
            (
                "1.50",
                "decimal(18,2)",
                "DECIMAL(18,2)",
                "CAST('1.50' AS decimal(18,2))",
            ),
            ("00FF", "binary", "BLOB", "X'00FF'"),
            (
                "2026-01-01 10:00:00+10",
                "timestamp",
                "TIMESTAMP WITH TIME ZONE",
                "CAST('2026-01-01T10:00:00+10:00' AS timestamp)",
            ),
        ] {
            assert_eq!(dbx_key_literal(value, Some(ty), duck), written, "{ty}");
        }
    }

    #[test]
    fn a_type_duckdb_lacks_lands_as_text() {
        for ty in ["geography(4326)", "geometry(ANY)", "object"] {
            assert!(lands_as_text(ty), "{ty}");
        }
        for ty in [
            "string",
            "char(3)",
            "array<int>",
            "struct<a:int>",
            "timestamp_ntz",
            "variant",
            "interval day to second",
        ] {
            assert!(!lands_as_text(ty), "{ty}");
        }
    }

    #[test]
    fn filled_columns_are_read_from_the_tables_own_statement() {
        // What a real workspace answered, with the identity's comment holding every
        // character that could be taken for the end of it.
        let ddl = r"CREATE TABLE c.s.gen (
  id BIGINT NOT NULL GENERATED ALWAYS AS IDENTITY (START WITH 1 INCREMENT BY 1) COMMENT 'a, b) DEFAULT it\'s',
  plain STRING COMMENT 'GENERATED, DEFAULT',
  d STRING COLLATE UTF8_BINARY NOT NULL DEFAULT 'x,y',
  s STRUCT<a: INT, d: STRING COLLATE UTF8_BINARY, DEFAULT: INT> NOT NULL,
  `we``ird-c` INT COMMENT 'line
2',
  total BIGINT GENERATED ALWAYS AS ( id+1 ),
  last INT,
  CONSTRAINT `pk` PRIMARY KEY (`id`))
USING delta
TBLPROPERTIES ('DEFAULT' = 'x')";
        let columns = ["id", "plain", "d", "s", "we`ird-c", "total", "last"].map(String::from);
        let filled: Vec<String> = filled_columns(ddl, &columns).into_iter().collect();
        assert_eq!(filled, ["d", "id", "total"]);
    }

    #[test]
    fn the_kept_row_count_sets_the_share_sampled() {
        assert_eq!(
            kept_row_count(r#"{"statistics":{"size_in_bytes":9,"num_rows":20000}}"#),
            Some(20_000)
        );
        assert_eq!(
            kept_row_count(r#"{"statistics":{"size_in_bytes":9}}"#),
            None
        );
        assert_eq!(kept_row_count("not json"), None);
        assert_eq!(sample_percent(0, 1_000), None);
        assert_eq!(sample_percent(1_500, 1_000), None);
        assert_eq!(sample_percent(20_000, 1_000), Some(7.5));
        assert_eq!(sample_percent(u64::MAX, 1), Some(0.000_001));
    }
}
