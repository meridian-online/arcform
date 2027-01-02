//! What each kind of database says about itself without a row of a table being read:
//! its tables and views, and one table's columns, keys, triggers and kept statistics.
//!
//! | | Rows and size | Keys | Statistics |
//! |---|---|---|---|
//! | PostgreSQL | `pg_class.reltuples` and `pg_total_relation_size` | `pg_index`, `pg_constraint` | `pg_stats` |
//! | MySQL | `information_schema.TABLES` | `KEY_COLUMN_USAGE` | `COLUMN_STATISTICS`, where present |
//! | SQL Server | `sys.partitions` and `sys.allocation_units` | `sys.indexes`, `sys.foreign_keys` | none |
//! | SQLite | `count(*)` | its pragmas | none |
//! | DuckDB file | `count(*)` | `duckdb_constraints()` | none |
//!
//! PostgreSQL, MySQL, SQL Server and SQLite are asked in their own SQL, through the query
//! function of the extension that attached them. A DuckDB file is asked through DuckDB's
//! catalogue functions. Every name that goes into a statement goes in as a quoted literal
//! or identifier, in the quoting of the database that reads it.

use std::collections::{BTreeMap, BTreeSet};

use base64::Engine as _;

use super::types::{ColumnEntry, ColumnStats, ForeignKey};
use super::{
    Attached, Clock, DatabaseError, DatabaseErrorCode, Kind, Row, TableDescription, TableEntry,
    TableKind, TableRef, cancelled_error, literal,
};

/// How many of a column's most common values are kept.
const COMMON_VALUES: usize = 10;

/// What arc knows of one table before it samples it.
pub(super) struct Facts {
    pub(super) description: TableDescription,
    pub(super) kind: TableKind,
    /// The database's own estimate of the table's rows, where it keeps one.
    pub(super) estimated_rows: Option<u64>,
    /// PostgreSQL: the relation is one `TABLESAMPLE` reads (not a view or a foreign table).
    pub(super) block_sample: bool,
    /// The columns that hold whole numbers, whose values MySQL is given unquoted.
    pub(super) whole_numbers: BTreeSet<String>,
    /// True when the database's foreign-key constraint views could not be read, so
    /// `description.referenced_by` cannot be treated as known empty.
    pub(super) constraints_unverified: bool,
}

impl Facts {
    /// The table's schema, as the database names it.
    pub(super) fn schema(&self) -> &str {
        self.description.schema.as_deref().unwrap_or_default()
    }

    /// `schema.table`, as a foreign key and a sample file name it.
    pub(super) fn named(&self) -> String {
        named(self.schema(), &self.description.name)
    }

    /// The column that is the table's whole primary key, or failing that its first
    /// unique key of one column: what another table's column could point at.
    pub(super) fn single_key(&self) -> Option<&str> {
        let description = &self.description;
        std::iter::once(&description.primary_key)
            .chain(&description.unique_keys)
            .find(|key| key.len() == 1)
            .map(|key| key[0].as_str())
    }
}

/// What a step that writes to a table needs to know of it before it writes.
pub(crate) struct Destination {
    pub(crate) description: TableDescription,
    /// It is a view, which arc does not write to.
    pub(crate) is_view: bool,
    /// The columns the database fills when a row names none: one with a default, a
    /// serial or identity column, a generated one.
    pub(crate) fills_itself: BTreeSet<String>,
    /// MySQL's storage engine for the table, or the format Databricks stores it in, where
    /// it has one.
    pub(crate) engine: Option<String>,
    /// It is one partition of a PostgreSQL table. A foreign key to the whole table
    /// reaches its rows, and is not among the keys read for the partition itself.
    pub(crate) is_partition: bool,
    /// A table that refers by foreign key to one of this PostgreSQL table's own
    /// partitions or children, whose rows a delete from this table reaches. Such a key
    /// is not among those read for the table itself.
    pub(crate) partition_referenced_by: Option<String>,
    /// True on SQL Server when the login lacks database-level `VIEW DEFINITION`, so
    /// `sys.foreign_keys` cannot guarantee no unseen child table references this table.
    pub(crate) unverified_references: bool,
    /// SQL Server column types and collations (keyed by lowercased column name) for
    /// collation-accurate `add_new` key comparisons. Empty for other databases.
    pub(crate) mssql_columns: BTreeMap<String, super::mssql::MssqlColumnInfo>,
}

/// The schema and name `table` stands for on `connection`, where its type is one arc
/// attaches: what [`Attached::destination`] would look for. `None` for another type.
pub(crate) fn resolved_name(
    connection: &crate::connection::Connection,
    table: &TableRef,
) -> Option<Result<TableRef, DatabaseError>> {
    use crate::connection::ConnectionType;
    let kind = match connection.r#type {
        ConnectionType::Postgres => Kind::Postgres,
        ConnectionType::Mysql => Kind::Mysql,
        ConnectionType::Mssql => Kind::Mssql,
        ConnectionType::Sqlite => Kind::Sqlite,
        ConnectionType::Duckdb => Kind::Duckdb,
        ConnectionType::Bigquery => Kind::Bigquery,
        ConnectionType::Databricks => Kind::Databricks,
        _ => return None,
    };
    Some(resolve(kind, connection, table).map(|(schema, name)| TableRef::new(Some(&schema), &name)))
}

/// `schema.table`, written as a [`TableRef`] writes itself.
pub(super) fn named(schema: &str, table: &str) -> String {
    TableRef::new(Some(schema), table).to_string()
}

pub(super) fn text(row: &Row, at: usize) -> String {
    row.get(at).cloned().flatten().unwrap_or_default()
}

pub(super) fn opt(row: &Row, at: usize) -> Option<String> {
    row.get(at).cloned().flatten()
}

pub(super) fn count(row: &Row, at: usize) -> Option<u64> {
    opt(row, at)?.parse().ok()
}

/// A PostgreSQL string literal. One holding a backslash is written as an `E''` string,
/// which reads `\\` as one backslash whatever `standard_conforming_strings` is set to.
pub(super) fn pg_literal(value: &str) -> String {
    if value.contains('\\') {
        format!("E'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
    } else {
        literal(value)
    }
}

/// Escape the body of a string literal for dialects where `\` escapes and `''` escapes `'`
/// (MySQL, Snowflake, Redshift): `\` and `'` are each doubled so `\\''` stays inside the
/// string in both default mode and MySQL's `NO_BACKSLASH_ESCAPES` mode.
pub(crate) fn my_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "''")
}

/// A MySQL string literal: `\` and `'` each doubled, which reads the same with
/// `NO_BACKSLASH_ESCAPES` off, its default.
pub(crate) fn my_literal(value: &str) -> String {
    format!("'{}'", my_escape(value))
}

/// A MySQL identifier: in backticks, each one inside doubled.
pub(super) fn my_ident(value: &str) -> String {
    format!("`{}`", value.replace('`', "``"))
}

/// The kind a database's own word for a relation stands for, or `None` for one arc does
/// not list (a MySQL `SYSTEM VIEW`).
fn kind_of(word: &str) -> Option<TableKind> {
    match word {
        "r" | "p" | "f" | "BASE TABLE" | "table" | "U" => Some(TableKind::Table),
        "v" | "m" | "VIEW" | "view" | "V" => Some(TableKind::View),
        _ => None,
    }
}

/// The schema and name `table` stands for on `connection`. A name with no schema means
/// the connection's own: `main` in a file, `schema:` or `public` in PostgreSQL, and
/// `database:` in MySQL, which is refused where the connection sets none.
fn resolve(
    kind: Kind,
    connection: &crate::connection::Connection,
    table: &TableRef,
) -> Result<(String, String), DatabaseError> {
    let schema = match (&table.schema, kind) {
        // SQLite has one schema, always spelt `main`; accept any case here so
        // `into: MAIN.orders` resolves to the catalogue's spelling.
        (Some(schema), Kind::Sqlite) if schema.eq_ignore_ascii_case("main") => "main".to_string(),
        // Unity Catalog keeps every name in lower case, and matches one in any.
        (Some(schema), Kind::Databricks) => schema.to_lowercase(),
        (None, Kind::Databricks) => connection
            .schema
            .as_deref()
            .unwrap_or("default")
            .to_lowercase(),
        (Some(schema), _) => schema.clone(),
        (None, Kind::Sqlite | Kind::Duckdb) => "main".to_string(),
        (None, Kind::Postgres) => connection
            .schema
            .clone()
            .unwrap_or_else(|| "public".to_string()),
        (None, Kind::Mssql) => connection
            .schema
            .clone()
            .unwrap_or_else(|| "dbo".to_string()),
        (None, Kind::Snowflake) => connection
            .schema
            .clone()
            .unwrap_or_else(|| "PUBLIC".to_string()),
        (None, Kind::Mysql) => connection.database.clone().ok_or_else(|| {
            DatabaseError::new(
                DatabaseErrorCode::Refused,
                format!(
                    "this connection sets no database, so name the table with its \
                     database: database.{table}"
                ),
            )
        })?,
        (None, Kind::Bigquery) => connection.schema.clone().ok_or_else(|| {
            DatabaseError::new(
                DatabaseErrorCode::Refused,
                format!(
                    "this connection sets no dataset (schema:), so name the table with its \
                     dataset: dataset.{table}"
                ),
            )
        })?,
    };
    if let Some(only) = only_schema(kind, connection.schema.as_deref(), &schema) {
        return Err(DatabaseError::new(
            DatabaseErrorCode::NotFound,
            format!(
                "this connection is set to the schema {only}, so it cannot see {}",
                named(&schema, &table.name)
            ),
        ));
    }
    let name = match kind {
        Kind::Databricks => table.name.to_lowercase(),
        _ => table.name.clone(),
    };
    Ok((schema, name))
}

/// The one schema a connection can see, when `asked` is another: a PostgreSQL, SQL
/// Server, BigQuery or Databricks connection that sets `schema:` is attached to that schema or
/// dataset alone. `None` when `asked` can be seen.
pub(super) fn only_schema<'a>(kind: Kind, set: Option<&'a str>, asked: &str) -> Option<&'a str> {
    set.filter(|only| match kind {
        Kind::Postgres | Kind::Mssql | Kind::Bigquery => *only != asked,
        Kind::Databricks | Kind::Snowflake => only.to_lowercase() != asked.to_lowercase(),
        _ => false,
    })
}

/// The PostgreSQL schemas arc does not list: the server's own.
const PG_OWN_SCHEMAS: &str =
    "n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname !~ '^pg_(toast|temp)'";

/// The MySQL schemas arc does not list: the server's own.
const MY_OWN_SCHEMAS: &str = "('mysql', 'information_schema', 'performance_schema', 'sys')";

impl Attached {
    /// The schema and name `table` stands for on this connection.
    fn resolve(&self, table: &TableRef) -> Result<(String, String), DatabaseError> {
        resolve(self.kind, &self.connection, table)
    }

    pub(super) fn not_found(&self, schema: &str, name: &str) -> DatabaseError {
        DatabaseError::new(
            DatabaseErrorCode::NotFound,
            format!(
                "no table or view {} in this database; `arc database tables` lists them",
                named(schema, name)
            ),
        )
    }

    /// Every table and view, sorted by schema and name.
    pub(super) fn list(&self, clock: &Clock) -> Result<Vec<TableEntry>, DatabaseError> {
        // Tables come back as [schema, name, kind, rows, bytes], and columns as
        // [schema, table, position, column].
        let (tables, columns) = match self.kind {
            Kind::Postgres => self.pg_list(clock)?,
            Kind::Mysql => self.my_list(clock)?,
            Kind::Mssql => self.mssql_list(clock)?,
            Kind::Sqlite => self.sqlite_list(clock)?,
            Kind::Duckdb => self.duckdb_list(clock)?,
            Kind::Bigquery => self.bq_list(clock)?,
            Kind::Databricks => self.databricks_list(clock)?,
            Kind::Snowflake => self.snowflake_list(clock)?,
        };
        let mut by_table: BTreeMap<(String, String), Vec<(u64, String)>> = BTreeMap::new();
        for row in &columns {
            by_table
                .entry((text(row, 0), text(row, 1)))
                .or_default()
                .push((count(row, 2).unwrap_or(0), text(row, 3)));
        }
        let mut entries: Vec<TableEntry> = tables
            .iter()
            .filter_map(|row| {
                let (schema, name) = (text(row, 0), text(row, 1));
                let mut columns = by_table
                    .remove(&(schema.clone(), name.clone()))
                    .unwrap_or_default();
                columns.sort();
                Some(TableEntry {
                    kind: kind_of(&text(row, 2))?,
                    schema: Some(schema),
                    name,
                    columns: columns.into_iter().map(|(_, column)| column).collect(),
                    estimated_rows: count(row, 3),
                    estimated_bytes: count(row, 4),
                })
            })
            .collect();
        entries.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
        if matches!(self.kind, Kind::Sqlite | Kind::Duckdb) {
            self.count_rows(clock, &mut entries)?;
        }
        Ok(entries)
    }

    /// Count each table of a file, which keeps no estimate, until `clock` runs out. A
    /// table that is not counted in time, or cannot be counted, keeps no count; a caller
    /// cancellation propagates as `cancelled`.
    fn count_rows(&self, clock: &Clock, entries: &mut [TableEntry]) -> Result<(), DatabaseError> {
        let res = self.guarded(clock, |conn| {
            for entry in entries.iter_mut().filter(|e| e.kind == TableKind::Table) {
                if clock.is_cancelled() || clock.left().is_none() {
                    break;
                }
                let schema = entry.schema.as_deref().unwrap_or("main");
                // Counted by DuckDB's own scan, for a SQLite file too: SQLite would
                // count faster from an index, but in one call that cannot be stopped.
                let sql = format!(
                    "SELECT count(*) FROM {}",
                    self.local_name(schema, &entry.name)
                );
                match conn.query_row(&sql, [], |row| row.get::<_, i64>(0)) {
                    Ok(n) => entry.estimated_rows = u64::try_from(n).ok(),
                    Err(_) if clock.is_cancelled() => break,
                    Err(_) => entry.estimated_rows = None,
                }
            }
            Ok(())
        });
        if clock.is_cancelled() {
            return Err(cancelled_error());
        }
        match res {
            Ok(()) => Ok(()),
            Err(e) if e.code == DatabaseErrorCode::Cancelled => Err(e),
            Err(_) => Ok(()),
        }
    }

    /// One table's description, and what sampling it needs to know. A table that is not
    /// there is [`DatabaseErrorCode::NotFound`].
    pub(super) fn facts(&self, clock: &Clock, table: &TableRef) -> Result<Facts, DatabaseError> {
        let (schema, name) = self.resolve(table)?;
        let mut facts = match self.kind {
            Kind::Postgres => self.pg_facts(clock, &schema, &name)?,
            Kind::Mysql => self.my_facts(clock, &schema, &name)?,
            Kind::Mssql => self.mssql_facts(clock, &schema, &name)?,
            Kind::Sqlite => self.sqlite_facts(clock, &schema, &name)?,
            Kind::Duckdb => self.duckdb_facts(clock, &schema, &name)?,
            Kind::Bigquery => self.bq_facts(clock, &schema, &name)?,
            Kind::Databricks => self.databricks_facts(clock, &schema, &name)?,
            Kind::Snowflake => self.snowflake_facts(clock, &schema, &name)?,
        };
        // Databricks' and Snowflake's types say which of them land as text, without reading
        // the schema through DuckDB, which would load every table in it.
        if !matches!(self.kind, Kind::Duckdb | Kind::Databricks | Kind::Snowflake)
            && (self.kind != Kind::Bigquery || facts.block_sample)
        {
            self.mark_as_text(clock, &mut facts)?;
        }
        Ok(facts)
    }

    /// What a write to `table` needs to know of it, within `seconds`, or `None` where
    /// the database holds no such table or view. Nothing is written, and no row is read.
    pub(crate) fn destination(
        &self,
        table: &TableRef,
        seconds: u64,
    ) -> Result<Option<Destination>, DatabaseError> {
        let clock = self.clock(seconds);
        self.within(&clock)?;
        let facts = match self.facts(&clock, table) {
            Ok(facts) => facts,
            Err(e) if e.code == DatabaseErrorCode::NotFound => {
                // A schema this connection cannot see is not a table that is absent.
                let (schema, _) = self.resolve(table)?;
                if only_schema(self.kind, self.connection.schema.as_deref(), &schema).is_some() {
                    return Err(e);
                }
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let (schema, name) = (facts.schema().to_string(), facts.description.name.clone());
        let one =
            |rows: Vec<Row>| -> BTreeSet<String> { rows.iter().map(|row| text(row, 0)).collect() };
        let mut engine = None;
        let is_partition = self.kind == Kind::Postgres
            && !self
                .remote_rows(
                    &clock,
                    &format!(
                        "SELECT c.relname FROM pg_catalog.pg_class c \
                         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                         WHERE n.nspname = {} AND c.relname = {} AND c.relispartition",
                        pg_literal(&schema),
                        pg_literal(&name)
                    ),
                )?
                .is_empty();
        let partition_referenced_by = if self.kind == Kind::Postgres {
            self.remote_rows(
                &clock,
                &format!(
                    "WITH RECURSIVE kids(oid) AS (\
                     SELECT i.inhrelid FROM pg_catalog.pg_inherits i \
                     JOIN pg_catalog.pg_class c ON c.oid = i.inhparent \
                     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                     WHERE n.nspname = {} AND c.relname = {} \
                     UNION SELECT i.inhrelid FROM pg_catalog.pg_inherits i \
                     JOIN kids k ON i.inhparent = k.oid) \
                     SELECT fn.nspname || '.' || fc.relname \
                     FROM pg_catalog.pg_constraint con \
                     JOIN pg_catalog.pg_class fc ON fc.oid = con.conrelid \
                     JOIN pg_catalog.pg_namespace fn ON fn.oid = fc.relnamespace \
                     WHERE con.contype = 'f' AND con.conparentid = 0 \
                     AND con.confrelid IN (SELECT oid FROM kids) \
                     AND con.conrelid NOT IN (SELECT oid FROM kids) \
                     ORDER BY 1 LIMIT 1",
                    pg_literal(&schema),
                    pg_literal(&name)
                ),
            )?
            .first()
            .and_then(|row| opt(row, 0))
        } else {
            None
        };
        let fills_itself = match self.kind {
            Kind::Postgres => one(self.remote_rows(
                &clock,
                &format!(
                    "SELECT a.attname FROM pg_catalog.pg_attribute a \
                     JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
                     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                     WHERE n.nspname = {} AND c.relname = {} AND a.attnum > 0 \
                     AND NOT a.attisdropped AND (a.atthasdef OR a.attidentity <> '')",
                    pg_literal(&schema),
                    pg_literal(&name)
                ),
            )?),
            Kind::Mysql => {
                let (s, t) = (my_literal(&schema), my_literal(&name));
                engine = self
                    .remote_rows(
                        &clock,
                        &format!(
                            "SELECT CAST(ENGINE AS CHAR) FROM information_schema.TABLES \
                             WHERE TABLE_SCHEMA = {s} AND TABLE_NAME = {t}"
                        ),
                    )?
                    .first()
                    .and_then(|row| opt(row, 0));
                one(self.remote_rows(
                    &clock,
                    &format!(
                        "SELECT CAST(COLUMN_NAME AS CHAR) FROM information_schema.COLUMNS \
                         WHERE TABLE_SCHEMA = {s} AND TABLE_NAME = {t} \
                         AND (COLUMN_DEFAULT IS NOT NULL OR EXTRA LIKE '%auto_increment%' \
                         OR EXTRA LIKE '%GENERATED%')"
                    ),
                )?)
            }
            Kind::Mssql => self.mssql_fills_itself(&clock, &schema, &name)?,
            Kind::Sqlite => {
                let rows = self.remote_rows(
                    &clock,
                    &format!(
                        "SELECT name, type, pk, dflt_value FROM pragma_table_info({})",
                        literal(&name)
                    ),
                )?;
                let keyed = rows
                    .iter()
                    .filter(|row| count(row, 2).is_some_and(|position| position > 0))
                    .count();
                rows.iter()
                    .filter(|row| {
                        // A lone INTEGER PRIMARY KEY is the row's own number, which
                        // SQLite gives a row that names none.
                        let numbered = keyed == 1
                            && count(row, 2) == Some(1)
                            && text(row, 1).eq_ignore_ascii_case("INTEGER");
                        opt(row, 3).is_some() || numbered
                    })
                    .map(|row| text(row, 0))
                    .collect()
            }
            Kind::Duckdb => one(self.local_rows(
                &clock,
                &format!(
                    "SELECT column_name FROM duckdb_columns() \
                     WHERE database_name = {} AND schema_name = {} AND table_name = {} \
                     AND column_default IS NOT NULL",
                    literal(&self.alias),
                    literal(&schema),
                    literal(&name)
                ),
            )?),
            Kind::Bigquery => self.bq_fills_itself(&clock, &schema, &name)?,
            Kind::Databricks if facts.kind == TableKind::Table => {
                let columns: Vec<String> = facts
                    .description
                    .columns
                    .iter()
                    .map(|column| column.name.clone())
                    .collect();
                let (format, filled) = self.databricks_storage(&clock, &schema, &name, &columns)?;
                engine = format;
                filled
            }
            Kind::Databricks => BTreeSet::new(),
            Kind::Snowflake if facts.kind == TableKind::Table => {
                self.snowflake_fills_itself(&clock, facts.schema(), &facts.description.name)?
            }
            Kind::Snowflake => BTreeSet::new(),
        };
        let unverified_references = (self.kind == Kind::Mssql
            && !self.mssql_can_see_all_references(&clock)?)
            || facts.constraints_unverified;
        let mssql_columns = if self.kind == Kind::Mssql {
            self.mssql_column_info(&clock, &schema, &name)?
        } else {
            BTreeMap::new()
        };
        Ok(Some(Destination {
            is_view: facts.kind == TableKind::View,
            description: facts.description,
            fills_itself,
            engine,
            is_partition,
            partition_referenced_by,
            unverified_references,
            mssql_columns,
        }))
    }

    /// Mark each column DuckDB reads as text though the database does not hold it as
    /// text: a type DuckDB lacks. DuckDB is asked what it would read each column as,
    /// which reads the table's definition and none of its rows.
    fn mark_as_text(&self, clock: &Clock, facts: &mut Facts) -> Result<(), DatabaseError> {
        self.refresh_statement_timeout(clock)?;
        let landing = match self.local_rows(
            clock,
            &format!(
                "DESCRIBE SELECT * FROM {}",
                self.local_name(facts.schema(), &facts.description.name)
            ),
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
            // A view DuckDB cannot bind still has its columns described.
            Err(_) => return Ok(()),
        };
        let landing: BTreeMap<String, String> = landing
            .iter()
            .map(|row| (text(row, 0), text(row, 1)))
            .collect();
        for column in &mut facts.description.columns {
            let lands_as = landing.get(&column.name).map(String::as_str);
            if self.kind == Kind::Sqlite && column.r#type.is_empty() {
                // A SQLite column may declare no type: name the one DuckDB reads it as.
                column.r#type = lands_as.unwrap_or_default().to_string();
                continue;
            }
            column.as_text = lands_as == Some("VARCHAR") && !self.is_text_type(&column.r#type);
        }
        Ok(())
    }

    /// Whether the database itself holds `ty` as text.
    fn is_text_type(&self, ty: &str) -> bool {
        let ty = ty.to_lowercase();
        match self.kind {
            Kind::Postgres => [
                "character varying",
                "character",
                "text",
                "name",
                "citext",
                "bpchar",
                "\"char\"",
            ]
            .iter()
            .any(|text| ty == *text || ty.starts_with(&format!("{text}("))),
            Kind::Mysql => {
                let base = ty.split(['(', ' ']).next().unwrap_or_default();
                [
                    "char",
                    "varchar",
                    "tinytext",
                    "text",
                    "mediumtext",
                    "longtext",
                    "enum",
                    "set",
                ]
                .contains(&base)
            }
            Kind::Mssql => super::mssql::mssql_is_text_type(&ty),
            // SQLite's rule for text affinity.
            Kind::Sqlite => ["char", "clob", "text"]
                .iter()
                .any(|word| ty.contains(word)),
            Kind::Bigquery => ty == "string" || ty.starts_with("string("),
            Kind::Duckdb | Kind::Databricks | Kind::Snowflake => true,
        }
    }

    // ------------------------------------------------------------------ PostgreSQL

    /// `AND n.nspname = '<schema>'` for a connection that sets `schema:`.
    fn pg_schema_filter(&self) -> String {
        self.connection
            .schema
            .as_deref()
            .map(|schema| format!(" AND n.nspname = {}", pg_literal(schema)))
            .unwrap_or_default()
    }

    fn pg_list(&self, clock: &Clock) -> Result<(Vec<Row>, Vec<Row>), DatabaseError> {
        let relations = format!(
            "FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND NOT c.relispartition \
             AND {PG_OWN_SCHEMAS}{}",
            self.pg_schema_filter()
        );
        // A view has no rows of its own, and -1 says a table was never analysed. A
        // partitioned table's size is its partitions', which this does not add up.
        let tables = self.remote_rows(
            clock,
            &format!(
                "SELECT n.nspname, c.relname, c.relkind::text, \
                 CASE WHEN c.relkind = 'v' OR c.reltuples < 0 THEN NULL \
                 ELSE c.reltuples::bigint END, \
                 CASE WHEN c.relkind IN ('r', 'm') THEN pg_catalog.pg_total_relation_size(c.oid) END \
                 {relations}"
            ),
        )?;
        let columns = self.remote_rows(
            clock,
            &format!(
                "SELECT n.nspname, c.relname, a.attnum::int, a.attname \
                 FROM pg_catalog.pg_attribute a \
                 JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE a.attnum > 0 AND NOT a.attisdropped \
                 AND c.relkind IN ('r', 'p', 'v', 'm', 'f') AND NOT c.relispartition \
                 AND {PG_OWN_SCHEMAS}{}",
                self.pg_schema_filter()
            ),
        )?;
        Ok((tables, columns))
    }

    fn pg_facts(&self, clock: &Clock, schema: &str, name: &str) -> Result<Facts, DatabaseError> {
        let this = format!(
            "n.nspname = {} AND c.relname = {}",
            pg_literal(schema),
            pg_literal(name)
        );
        let oid = format!(
            "(SELECT c.oid FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE {this})"
        );
        let columns = self.remote_rows(
            clock,
            &format!(
                "SELECT a.attnum::int, a.attname, \
                 pg_catalog.format_type(a.atttypid, a.atttypmod), a.attnotnull::text, \
                 c.relkind::text, \
                 CASE WHEN c.reltuples < 0 THEN NULL ELSE c.reltuples::bigint END \
                 FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 LEFT JOIN pg_catalog.pg_attribute a \
                 ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
                 WHERE {this} AND c.relkind IN ('r', 'p', 'v', 'm', 'f')"
            ),
        )?;
        let Some(first) = columns.first() else {
            return Err(self.not_found(schema, name));
        };
        let relkind = text(first, 4);
        let kind = kind_of(&relkind).unwrap_or(TableKind::Table);
        let estimated_rows = count(first, 5).filter(|_| relkind != "v");
        // Only a table says which of its columns must hold a value.
        let says_nullable = kind == TableKind::Table;
        let mut ordered: Vec<(u64, ColumnEntry)> = columns
            .iter()
            .filter(|row| opt(row, 1).is_some())
            .map(|row| {
                (
                    count(row, 0).unwrap_or(0),
                    ColumnEntry {
                        name: text(row, 1),
                        r#type: text(row, 2),
                        nullable: says_nullable.then(|| text(row, 3) != "true"),
                        as_text: false,
                        stats: None,
                    },
                )
            })
            .collect();
        ordered.sort_by_key(|(position, _)| *position);
        let mut columns: Vec<ColumnEntry> = ordered.into_iter().map(|(_, c)| c).collect();

        // Each unique index over plain columns, the primary key's among them.
        let keys = self.remote_rows(
            clock,
            &format!(
                "SELECT i.indexrelid::text, i.indisprimary::text, k.ord::int, a.attname \
                 FROM pg_catalog.pg_index i \
                 CROSS JOIN LATERAL unnest(i.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord) \
                 JOIN pg_catalog.pg_attribute a \
                 ON a.attrelid = i.indrelid AND a.attnum = k.attnum \
                 WHERE i.indrelid = {oid} AND i.indisunique AND i.indisvalid \
                 AND i.indpred IS NULL AND i.indexprs IS NULL AND k.ord <= i.indnkeyatts"
            ),
        )?;
        let mut primary_key = Vec::new();
        let mut unique_keys = Vec::new();
        for (_, rows) in grouped(&keys, &[0]) {
            let key = in_order(&rows, 2, 3);
            if text(rows[0], 1) == "true" {
                primary_key = key;
            } else {
                unique_keys.push(key);
            }
        }
        unique_keys.sort();
        unique_keys.dedup();

        // Each foreign key that starts or ends at this table. A partition's copy of its
        // parent's key is left out, unless the partition is the table asked about, and so
        // are the rows PostgreSQL keeps for each partition a key points at. Each column is named apart: DuckDB selects a
        // passthrough query's columns by name, and two of one name are ambiguous.
        let links = self.remote_rows(
            clock,
            &format!(
                "SELECT con.oid::text AS id, k.ord::int AS ord, fn.nspname AS from_schema, \
                 fc.relname AS from_table, fa.attname AS from_column, \
                 tn.nspname AS to_schema, tc.relname AS to_table, ta.attname AS to_column \
                 FROM pg_catalog.pg_constraint con \
                 JOIN pg_catalog.pg_class fc ON fc.oid = con.conrelid \
                 JOIN pg_catalog.pg_namespace fn ON fn.oid = fc.relnamespace \
                 JOIN pg_catalog.pg_class tc ON tc.oid = con.confrelid \
                 JOIN pg_catalog.pg_namespace tn ON tn.oid = tc.relnamespace \
                 CROSS JOIN LATERAL unnest(con.conkey, con.confkey) \
                 WITH ORDINALITY AS k(child, parent, ord) \
                 JOIN pg_catalog.pg_attribute fa \
                 ON fa.attrelid = con.conrelid AND fa.attnum = k.child \
                 JOIN pg_catalog.pg_attribute ta \
                 ON ta.attrelid = con.confrelid AND ta.attnum = k.parent \
                 WHERE con.contype = 'f' AND (con.conparentid = 0 OR (con.conrelid = {oid} \
                 AND con.conrelid <> (SELECT p.conrelid FROM pg_catalog.pg_constraint p \
                 WHERE p.oid = con.conparentid))) \
                 AND (con.conrelid = {oid} OR con.confrelid = {oid})"
            ),
        )?;
        let links: Vec<ForeignKey> = grouped(&links, &[0])
            .into_values()
            .map(|rows| ForeignKey {
                from: named(&text(rows[0], 2), &text(rows[0], 3)),
                columns: in_order(&rows, 1, 4),
                to: named(&text(rows[0], 5), &text(rows[0], 6)),
                references: in_order(&rows, 1, 7),
            })
            .collect();
        let (foreign_keys, referenced_by) = both_ways(links, &named(schema, name));

        let triggers = self.remote_rows(
            clock,
            &format!(
                "SELECT t.tgname FROM pg_catalog.pg_trigger t \
                 WHERE t.tgrelid = {oid} AND NOT t.tgisinternal"
            ),
        )?;

        // pg_stats shows a reader only the columns they may read. The rows for a table
        // with its children come last, and so win.
        let stats = self.remote_rows(
            clock,
            &format!(
                "SELECT s.attname, s.null_frac::text, s.n_distinct::text, \
                 s.most_common_vals::text, s.most_common_freqs::text, \
                 s.histogram_bounds::text, s.inherited::text \
                 FROM pg_catalog.pg_stats s \
                 WHERE s.schemaname = {} AND s.tablename = {}",
                pg_literal(schema),
                pg_literal(name)
            ),
        )?;
        let mut stats: Vec<&Row> = stats.iter().collect();
        stats.sort_by_key(|row| text(row, 6) == "true");
        for row in stats {
            if let Some(column) = columns.iter_mut().find(|c| c.name == text(row, 0)) {
                column.stats = Some(pg_stats(row, estimated_rows));
            }
        }

        Ok(Facts {
            description: TableDescription {
                schema: Some(schema.to_string()),
                name: name.to_string(),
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
            block_sample: matches!(relkind.as_str(), "r" | "p" | "m"),
            whole_numbers: BTreeSet::new(),
            constraints_unverified: false,
        })
    }

    // ----------------------------------------------------------------------- MySQL

    fn my_list(&self, clock: &Clock) -> Result<(Vec<Row>, Vec<Row>), DatabaseError> {
        // A connection to one database lists that database; one to none lists them all
        // but the server's own.
        let schemas = match self.connection.database.as_deref() {
            Some(database) => format!("TABLE_SCHEMA = {}", my_literal(database)),
            None => format!("TABLE_SCHEMA NOT IN {MY_OWN_SCHEMAS}"),
        };
        // information_schema hands back some names as bytes, so each is cast to text.
        let tables = self.remote_rows(
            clock,
            &format!(
                "SELECT CAST(TABLE_SCHEMA AS CHAR), CAST(TABLE_NAME AS CHAR), \
                 CAST(TABLE_TYPE AS CHAR), \
                 CASE WHEN TABLE_TYPE = 'BASE TABLE' THEN TABLE_ROWS END, \
                 CASE WHEN TABLE_TYPE = 'BASE TABLE' THEN DATA_LENGTH + INDEX_LENGTH END \
                 FROM information_schema.TABLES WHERE {schemas}"
            ),
        )?;
        let columns = self.remote_rows(
            clock,
            &format!(
                "SELECT CAST(TABLE_SCHEMA AS CHAR), CAST(TABLE_NAME AS CHAR), \
                 ORDINAL_POSITION, CAST(COLUMN_NAME AS CHAR) \
                 FROM information_schema.COLUMNS WHERE {schemas}"
            ),
        )?;
        Ok((tables, columns))
    }

    fn my_facts(&self, clock: &Clock, schema: &str, name: &str) -> Result<Facts, DatabaseError> {
        let (s, t) = (my_literal(schema), my_literal(name));
        let table = self.remote_rows(
            clock,
            &format!(
                "SELECT CAST(TABLE_SCHEMA AS CHAR), CAST(TABLE_NAME AS CHAR), \
                 CAST(TABLE_TYPE AS CHAR), TABLE_ROWS, CAST(ENGINE AS CHAR) \
                 FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = {s} AND TABLE_NAME = {t}"
            ),
        )?;
        let Some(table) = table.first() else {
            return Err(self.not_found(schema, name));
        };
        // The names as the server spells them, which may differ in case from the asking.
        let (schema, name) = (text(table, 0), text(table, 1));
        let (s, t) = (my_literal(&schema), my_literal(&name));
        let kind = kind_of(&text(table, 2)).unwrap_or(TableKind::Table);
        let estimated_rows = count(table, 3).filter(|_| kind == TableKind::Table);
        let engine = opt(table, 4);

        let rows = self.remote_rows(
            clock,
            &format!(
                "SELECT ORDINAL_POSITION, CAST(COLUMN_NAME AS CHAR), \
                 CAST(COLUMN_TYPE AS CHAR), CAST(IS_NULLABLE AS CHAR), \
                 CAST(DATA_TYPE AS CHAR) \
                 FROM information_schema.COLUMNS \
                 WHERE TABLE_SCHEMA = {s} AND TABLE_NAME = {t}"
            ),
        )?;
        let mut ordered: Vec<&Row> = rows.iter().collect();
        ordered.sort_by_key(|row| count(row, 0).unwrap_or(0));
        let whole_numbers = ordered
            .iter()
            .filter(|row| {
                [
                    "tinyint",
                    "smallint",
                    "mediumint",
                    "int",
                    "integer",
                    "bigint",
                ]
                .contains(&text(row, 4).to_lowercase().as_str())
            })
            .map(|row| text(row, 1))
            .collect();
        let mut columns: Vec<ColumnEntry> = ordered
            .iter()
            .map(|row| ColumnEntry {
                name: text(row, 1),
                r#type: text(row, 2),
                nullable: Some(text(row, 3).eq_ignore_ascii_case("YES")),
                as_text: false,
                stats: None,
            })
            .collect();

        // Every key that sits on this table, and every foreign key that points at it.
        let keys = self.remote_rows(
            clock,
            &format!(
                "SELECT CAST(tc.CONSTRAINT_TYPE AS CHAR), CAST(k.TABLE_SCHEMA AS CHAR), \
                 CAST(k.TABLE_NAME AS CHAR), CAST(k.CONSTRAINT_NAME AS CHAR), \
                 k.ORDINAL_POSITION, CAST(k.COLUMN_NAME AS CHAR), \
                 CAST(k.REFERENCED_TABLE_SCHEMA AS CHAR), \
                 CAST(k.REFERENCED_TABLE_NAME AS CHAR), \
                 CAST(k.REFERENCED_COLUMN_NAME AS CHAR) \
                 FROM information_schema.KEY_COLUMN_USAGE k \
                 JOIN information_schema.TABLE_CONSTRAINTS tc \
                 ON tc.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA \
                 AND tc.CONSTRAINT_NAME = k.CONSTRAINT_NAME \
                 AND tc.TABLE_SCHEMA = k.TABLE_SCHEMA AND tc.TABLE_NAME = k.TABLE_NAME \
                 AND (tc.CONSTRAINT_TYPE = 'FOREIGN KEY') \
                 = (k.REFERENCED_TABLE_NAME IS NOT NULL) \
                 WHERE (k.TABLE_SCHEMA = {s} AND k.TABLE_NAME = {t}) \
                 OR (k.REFERENCED_TABLE_SCHEMA = {s} AND k.REFERENCED_TABLE_NAME = {t})"
            ),
        )?;
        let this = named(&schema, &name);
        let mut primary_key = Vec::new();
        let mut unique_keys = Vec::new();
        let mut links = Vec::new();
        // A unique key and a foreign key on one table may share a name, so the kind of
        // constraint is part of what tells two apart.
        for (_, rows) in grouped(&keys, &[0, 1, 2, 3]) {
            let on = named(&text(rows[0], 1), &text(rows[0], 2));
            let key = in_order(&rows, 4, 5);
            match text(rows[0], 0).as_str() {
                "PRIMARY KEY" if on == this => primary_key = key,
                "UNIQUE" if on == this => unique_keys.push(key),
                "FOREIGN KEY" => links.push(ForeignKey {
                    from: on,
                    columns: key,
                    to: named(&text(rows[0], 6), &text(rows[0], 7)),
                    references: in_order(&rows, 4, 8),
                }),
                _ => {}
            }
        }
        unique_keys.sort();
        let (foreign_keys, referenced_by) = both_ways(links, &this);

        let triggers = self.remote_rows(
            clock,
            &format!(
                "SELECT CAST(TRIGGER_NAME AS CHAR) FROM information_schema.TRIGGERS \
                 WHERE EVENT_OBJECT_SCHEMA = {s} AND EVENT_OBJECT_TABLE = {t}"
            ),
        )?;

        // A histogram is there only where someone made one, and the view that lists them
        // only on MySQL 8 and later: a server without it has no statistics to give.
        let histograms = match self.remote_rows(
            clock,
            &format!(
                "SELECT CAST(COLUMN_NAME AS CHAR), CAST(HISTOGRAM AS CHAR) \
                 FROM information_schema.COLUMN_STATISTICS \
                 WHERE SCHEMA_NAME = {s} AND TABLE_NAME = {t}"
            ),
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
        for row in &histograms {
            if let Some(column) = columns.iter_mut().find(|c| c.name == text(row, 0)) {
                column.stats = my_stats(&text(row, 1));
            }
        }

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
                // A view has no engine, and writes through to a table that has.
                transactional: engine.is_none_or(|e| e.eq_ignore_ascii_case("InnoDB")),
            },
            kind,
            estimated_rows,
            block_sample: false,
            whole_numbers,
            constraints_unverified: false,
        })
    }

    // ---------------------------------------------------------------------- SQLite

    /// SQLite's `WHERE` for the tables and views a person made.
    const SQLITE_OWN: &'static str =
        "m.type IN ('table', 'view') AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\'";

    fn sqlite_list(&self, clock: &Clock) -> Result<(Vec<Row>, Vec<Row>), DatabaseError> {
        let own = Self::SQLITE_OWN;
        let tables = self.remote_rows(
            clock,
            &format!(
                "SELECT 'main' AS s, m.name AS t, m.type AS kind, NULL AS row_count, NULL AS bytes \
                 FROM sqlite_master m WHERE {own}"
            ),
        )?;
        let columns_where = |which: &str| {
            format!(
                "SELECT 'main' AS s, m.name AS t, p.cid AS position, p.name AS c \
                 FROM sqlite_master m, pragma_table_info(m.name) p WHERE {own} AND {which}"
            )
        };
        // One query reads every column. But a view over a table that has gone, or a virtual
        // table whose module is not here, makes it fail for the whole file, so each table
        // and view is then asked for by itself and one that cannot be read is listed with
        // no columns. Where none can be read the failure is the file's own, and is returned.
        let whole = match self.remote_rows(clock, &columns_where("1 = 1")) {
            Ok(rows) => return Ok((tables, rows)),
            Err(e)
                if matches!(
                    e.code,
                    DatabaseErrorCode::TimeLimit | DatabaseErrorCode::Cancelled
                ) =>
            {
                return Err(e);
            }
            Err(e) => e,
        };
        let mut columns = Vec::new();
        let mut read = 0;
        for entry in &tables {
            let named = format!("m.name = {}", literal(&text(entry, 1)));
            match self.remote_rows(clock, &columns_where(&named)) {
                Ok(rows) => {
                    read += 1;
                    columns.extend(rows);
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
        if read == 0 {
            return Err(whole);
        }
        Ok((tables, columns))
    }

    /// The columns that make up `table`'s primary key in SQLite, in key order.
    fn sqlite_primary_key(&self, clock: &Clock, table: &str) -> Result<Vec<String>, DatabaseError> {
        let rows = self.remote_rows(
            clock,
            &format!(
                "SELECT pk, name FROM pragma_table_info({}) WHERE pk > 0",
                literal(table)
            ),
        )?;
        Ok(in_order(&rows.iter().collect::<Vec<_>>(), 0, 1))
    }

    fn sqlite_facts(
        &self,
        clock: &Clock,
        schema: &str,
        name: &str,
    ) -> Result<Facts, DatabaseError> {
        if !schema.eq_ignore_ascii_case("main") {
            return Err(self.not_found(schema, name));
        }
        // SQLite matches a name whatever its case; the answer spells it as the file does.
        let found = self.remote_rows(
            clock,
            &format!(
                "SELECT m.name, m.type FROM sqlite_master m \
                 WHERE {} AND lower(m.name) = lower({})",
                Self::SQLITE_OWN,
                literal(name)
            ),
        )?;
        let Some(found) = found.first() else {
            return Err(self.not_found("main", name));
        };
        let name = text(found, 0);
        let kind = kind_of(&text(found, 1)).unwrap_or(TableKind::Table);
        let t = literal(&name);

        let rows = self.remote_rows(
            clock,
            &format!("SELECT cid, name, type, \"notnull\", pk FROM pragma_table_info({t})"),
        )?;
        let mut ordered: Vec<&Row> = rows.iter().collect();
        ordered.sort_by_key(|row| count(row, 0).unwrap_or(0));
        let columns: Vec<ColumnEntry> = ordered
            .iter()
            .map(|row| ColumnEntry {
                name: text(row, 1),
                r#type: text(row, 2),
                nullable: (kind == TableKind::Table).then(|| text(row, 3) == "0"),
                as_text: false,
                stats: None,
            })
            .collect();
        let keyed: Vec<&Row> = rows
            .iter()
            .filter(|row| count(row, 4).is_some_and(|position| position > 0))
            .collect();
        let primary_key = in_order(&keyed, 4, 1);

        // Each unique index over plain columns: a UNIQUE constraint's, or one made by
        // CREATE UNIQUE INDEX. An index over an expression names no column, and is left out.
        let indexes = self.remote_rows(
            clock,
            &format!(
                "SELECT i.name AS i, c.seqno AS position, c.name AS c \
                 FROM pragma_index_list({t}) i, \
                 pragma_index_info(i.name) c \
                 WHERE i.\"unique\" = 1 AND i.origin <> 'pk' AND i.partial = 0"
            ),
        )?;
        let mut unique_keys: Vec<Vec<String>> = grouped(&indexes, &[0])
            .into_values()
            .filter(|rows| rows.iter().all(|row| opt(row, 2).is_some()))
            .map(|rows| in_order(&rows, 1, 2))
            .collect();
        unique_keys.sort();
        unique_keys.dedup();

        let this = named("main", &name);
        let out = self.remote_rows(
            clock,
            &format!(
                "SELECT id, seq, \"table\", \"from\", \"to\" FROM pragma_foreign_key_list({t})"
            ),
        )?;
        let mut foreign_keys = Vec::new();
        for (_, rows) in grouped(&out, &[0]) {
            let written = text(rows[0], 2);
            // The parent as its file spells it, where it is there.
            let parent = self
                .remote_rows(
                    clock,
                    &format!(
                        "SELECT m.name FROM sqlite_master m \
                         WHERE m.type = 'table' AND lower(m.name) = lower({})",
                        literal(&written)
                    ),
                )?
                .first()
                .map_or(written, |row| text(row, 0));
            // A key that names no parent column points at the parent's primary key.
            let references = if rows.iter().all(|row| opt(row, 4).is_some()) {
                in_order(&rows, 1, 4)
            } else {
                self.sqlite_primary_key(clock, &parent)?
            };
            foreign_keys.push(ForeignKey {
                from: this.clone(),
                columns: in_order(&rows, 1, 3),
                to: named("main", &parent),
                references,
            });
        }
        let incoming = self.remote_rows(
            clock,
            &format!(
                "SELECT m.name, f.id, f.seq, f.\"from\", f.\"to\" \
                 FROM sqlite_master m, pragma_foreign_key_list(m.name) f \
                 WHERE m.type = 'table' AND lower(f.\"table\") = lower({t})"
            ),
        )?;
        let referenced_by = grouped(&incoming, &[0, 1])
            .into_values()
            .map(|rows| ForeignKey {
                from: named("main", &text(rows[0], 0)),
                columns: in_order(&rows, 2, 3),
                to: this.clone(),
                references: if rows.iter().all(|row| opt(row, 4).is_some()) {
                    in_order(&rows, 2, 4)
                } else {
                    primary_key.clone()
                },
            })
            .collect();

        let triggers = self.remote_rows(
            clock,
            &format!(
                "SELECT m.name FROM sqlite_master m \
                 WHERE m.type = 'trigger' AND lower(m.tbl_name) = lower({t})"
            ),
        )?;

        Ok(Facts {
            description: TableDescription {
                schema: Some("main".to_string()),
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
            estimated_rows: None,
            block_sample: false,
            whole_numbers: BTreeSet::new(),
            constraints_unverified: false,
        })
    }

    // ----------------------------------------------------------------- DuckDB file

    fn duckdb_list(&self, clock: &Clock) -> Result<(Vec<Row>, Vec<Row>), DatabaseError> {
        let alias = literal(&self.alias);
        let tables = self.local_rows(
            clock,
            &format!(
                "SELECT schema_name AS s, table_name AS t, 'table' AS kind, \
                 NULL AS row_count, NULL AS bytes FROM duckdb_tables() \
                 WHERE database_name = {alias} AND NOT internal AND NOT temporary \
                 AND NOT starts_with(schema_name, '_arcform_') \
                 UNION ALL \
                 SELECT schema_name, view_name, 'view', NULL, NULL FROM duckdb_views() \
                 WHERE database_name = {alias} AND NOT internal AND NOT temporary \
                 AND NOT starts_with(schema_name, '_arcform_')"
            ),
        )?;
        let columns = self.local_rows(
            clock,
            &format!(
                "SELECT schema_name, table_name, column_index, column_name \
                 FROM duckdb_columns() WHERE database_name = {alias} AND NOT internal \
                 AND NOT starts_with(schema_name, '_arcform_')"
            ),
        )?;
        Ok((tables, columns))
    }

    fn duckdb_facts(
        &self,
        clock: &Clock,
        schema: &str,
        name: &str,
    ) -> Result<Facts, DatabaseError> {
        let alias = literal(&self.alias);
        // DuckDB matches a name whatever its case; the answer spells it as the file does.
        let found = self.local_rows(
            clock,
            &format!(
                "SELECT schema_name, name, kind FROM ( \
                 SELECT schema_name, table_name AS name, 'table' AS kind, database_name, \
                 internal FROM duckdb_tables() \
                 UNION ALL \
                 SELECT schema_name, view_name, 'view', database_name, internal \
                 FROM duckdb_views()) \
                 WHERE database_name = {alias} AND NOT internal \
                 AND lower(schema_name) = lower({}) AND lower(name) = lower({})",
                literal(schema),
                literal(name)
            ),
        )?;
        let Some(found) = found.first() else {
            return Err(self.not_found(schema, name));
        };
        let (schema, name) = (text(found, 0), text(found, 1));
        let kind = kind_of(&text(found, 2)).unwrap_or(TableKind::Table);
        let (s, t) = (literal(&schema), literal(&name));

        let rows = self.local_rows(
            clock,
            &format!(
                "SELECT column_index, column_name, data_type, is_nullable \
                 FROM duckdb_columns() \
                 WHERE database_name = {alias} AND schema_name = {s} AND table_name = {t}"
            ),
        )?;
        let mut ordered: Vec<&Row> = rows.iter().collect();
        ordered.sort_by_key(|row| count(row, 0).unwrap_or(0));
        let columns = ordered
            .iter()
            .map(|row| ColumnEntry {
                name: text(row, 1),
                r#type: text(row, 2),
                nullable: (kind == TableKind::Table).then(|| text(row, 3) == "true"),
                as_text: false,
                stats: None,
            })
            .collect();

        // A file in a storage format older than DuckDB 2.0's holds no trigger, and none
        // is listed for one.
        let triggers = self.local_rows(
            clock,
            &format!(
                "SELECT trigger_name FROM duckdb_triggers() \
                 WHERE database_name = {alias} AND schema_name = {s} AND table_name = {t}"
            ),
        )?;

        // Each key on this table, and each foreign key in the same schema that points at
        // it. The column lists come back as JSON arrays.
        let constraints = self.local_rows(
            clock,
            &format!(
                "SELECT DISTINCT constraint_type, table_name, \
                 to_json(constraint_column_names), referenced_table, \
                 to_json(referenced_column_names) \
                 FROM duckdb_constraints() \
                 WHERE database_name = {alias} AND schema_name = {s} \
                 AND constraint_type IN ('PRIMARY KEY', 'UNIQUE', 'FOREIGN KEY') \
                 AND (table_name = {t} OR referenced_table = {t})"
            ),
        )?;
        let this = named(&schema, &name);
        let mut primary_key = Vec::new();
        let mut unique_keys = Vec::new();
        let mut links = Vec::new();
        for row in &constraints {
            let on = named(&schema, &text(row, 1));
            let key = json_names(&text(row, 2));
            match text(row, 0).as_str() {
                "PRIMARY KEY" if on == this => primary_key = key,
                "UNIQUE" if on == this => unique_keys.push(key),
                "FOREIGN KEY" => links.push(ForeignKey {
                    from: on,
                    columns: key,
                    to: named(&schema, &text(row, 3)),
                    references: json_names(&text(row, 4)),
                }),
                _ => {}
            }
        }
        unique_keys.sort();
        unique_keys.dedup();
        links.sort_by(|a, b| (&a.from, &a.columns).cmp(&(&b.from, &b.columns)));
        links.dedup();
        let (foreign_keys, referenced_by) = both_ways(links, &this);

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
            estimated_rows: None,
            block_sample: false,
            whole_numbers: BTreeSet::new(),
            constraints_unverified: false,
        })
    }
}

/// `rows` gathered by the values at `by`, in the order of those values.
pub(super) fn grouped<'a>(rows: &'a [Row], by: &[usize]) -> BTreeMap<Vec<String>, Vec<&'a Row>> {
    let mut groups: BTreeMap<Vec<String>, Vec<&Row>> = BTreeMap::new();
    for row in rows {
        groups
            .entry(by.iter().map(|at| text(row, *at)).collect())
            .or_default()
            .push(row);
    }
    groups
}

/// The values at `value`, ordered by the whole number at `position`.
pub(super) fn in_order(rows: &[&Row], position: usize, value: usize) -> Vec<String> {
    let mut ordered: Vec<(u64, String)> = rows
        .iter()
        .map(|row| (count(row, position).unwrap_or(0), text(row, value)))
        .collect();
    ordered.sort();
    ordered.into_iter().map(|(_, value)| value).collect()
}

/// `links` as the keys that start at `this` and the keys that end at it. A table that
/// points at itself is in both.
pub(super) fn both_ways(
    mut links: Vec<ForeignKey>,
    this: &str,
) -> (Vec<ForeignKey>, Vec<ForeignKey>) {
    links.sort_by(|a, b| (&a.from, &a.columns, &a.to).cmp(&(&b.from, &b.columns, &b.to)));
    let outgoing = links.iter().filter(|l| l.from == this).cloned().collect();
    let incoming = links.into_iter().filter(|l| l.to == this).collect();
    (outgoing, incoming)
}

/// The first value of each row, sorted.
pub(super) fn sorted_names(rows: &[Row]) -> Vec<String> {
    let mut names: Vec<String> = rows.iter().map(|row| text(row, 0)).collect();
    names.sort();
    names
}

/// The strings of a JSON array, or nothing for text that is not one.
fn json_names(json: &str) -> Vec<String> {
    serde_json::from_str(json).unwrap_or_default()
}

/// The smallest and largest of `values`: as numbers where every one is a number, and as
/// text otherwise, which orders dates and times written year first as they fall. A
/// `NaN`, which PostgreSQL keeps in a number column, is neither.
fn range(values: &[String]) -> (Option<String>, Option<String>) {
    let numbers: Option<Vec<f64>> = values.iter().map(|v| v.parse::<f64>().ok()).collect();
    let ends = |least: Option<&String>, most: Option<&String>| (least.cloned(), most.cloned());
    match numbers {
        Some(numbers) if !numbers.is_empty() => {
            let at = |pick: fn(f64, f64) -> bool| {
                (0..values.len())
                    .filter(|i| !numbers[*i].is_nan())
                    .reduce(|best, i| {
                        if pick(numbers[i], numbers[best]) {
                            i
                        } else {
                            best
                        }
                    })
                    .map(|i| &values[i])
            };
            ends(at(|a, b| a < b), at(|a, b| a > b))
        }
        _ => ends(values.iter().min(), values.iter().max()),
    }
}

/// A column's statistics from one row of `pg_stats`: [column, null_frac, n_distinct,
/// most_common_vals, most_common_freqs, histogram_bounds]. `rows` is the table's
/// estimated row count, which a distinct count given as a share of the rows needs.
fn pg_stats(row: &Row, rows: Option<u64>) -> ColumnStats {
    let number = |at: usize| opt(row, at).and_then(|v| v.parse::<f64>().ok());
    // Above zero it is a count; below, the share of rows that are distinct, negated.
    let distinct = match number(2) {
        Some(n) if n > 0.0 => Some(n),
        Some(n) if n < 0.0 => rows.map(|rows| (-n * rows as f64).round()),
        _ => None,
    };
    let values = pg_array(&text(row, 3));
    let shares = pg_array(&text(row, 4));
    let common: Vec<(String, f64)> = values
        .iter()
        .zip(&shares)
        .filter_map(|(value, share)| Some((value.clone()?, share.as_deref()?.parse().ok()?)))
        .take(COMMON_VALUES)
        .collect();
    // The histogram leaves the common values out, so the range is read from both.
    let seen: Vec<String> = pg_array(&text(row, 5))
        .into_iter()
        .chain(values)
        .flatten()
        .collect();
    let (min, max) = range(&seen);
    ColumnStats {
        empty_share: number(1),
        distinct,
        common,
        min,
        max,
    }
}

/// The elements of a PostgreSQL array written as text: `{a,"b c",NULL}`. An element in
/// `"` may hold a comma or a brace, with `\` before a `"` or a `\` inside it. An unquoted
/// `NULL` is `None`. Text that is not an array gives nothing.
fn pg_array(text: &str) -> Vec<Option<String>> {
    let Some(inner) = text
        .trim()
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut chars = inner.chars().peekable();
    while chars.peek().is_some() {
        let mut element = String::new();
        let quoted = chars.next_if_eq(&'"').is_some();
        if quoted {
            while let Some(c) = chars.next() {
                match c {
                    '\\' => element.extend(chars.next()),
                    '"' => break,
                    c => element.push(c),
                }
            }
        } else {
            // An array inside an array is kept whole, braces and all.
            let mut depth = 0usize;
            while let Some(c) = chars.next_if(|c| depth > 0 || *c != ',') {
                match c {
                    '{' => depth += 1,
                    '}' => depth = depth.saturating_sub(1),
                    _ => {}
                }
                element.push(c);
            }
        }
        out.push((quoted || element != "NULL").then_some(element));
        chars.next_if_eq(&',');
    }
    out
}

/// A column's statistics from a MySQL histogram, as `COLUMN_STATISTICS` holds it in
/// JSON, or `None` for text arc cannot read as one.
///
/// A `singleton` histogram lists each value with the share of rows at or below it; an
/// `equi-height` one lists ranges, each with its two ends, the share at or below it and
/// how many different values it holds. A string value is written in base64.
fn my_stats(json: &str) -> Option<ColumnStats> {
    let histogram: serde_json::Value = serde_json::from_str(json).ok()?;
    let buckets = histogram.get("buckets")?.as_array()?;
    let value = |v: &serde_json::Value| -> Option<String> {
        match v {
            serde_json::Value::String(s) => Some(match s.strip_prefix("base64:") {
                // `base64:type254:<bytes>`: the type code, then the bytes.
                Some(rest) => {
                    let encoded = rest.split_once(':').map_or(rest, |(_, bytes)| bytes);
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .ok()?;
                    String::from_utf8_lossy(&bytes).into_owned()
                }
                None => s.clone(),
            }),
            serde_json::Value::Null => None,
            other => Some(other.to_string()),
        }
    };
    let part = |bucket: &serde_json::Value, at: usize| bucket.as_array()?.get(at).cloned();
    let singleton = histogram.get("histogram-type")?.as_str()? == "singleton";
    let mut common = Vec::new();
    let mut distinct = 0.0;
    let mut below = 0.0;
    for bucket in buckets {
        if singleton {
            let upto = part(bucket, 1)?.as_f64()?;
            if let Some(value) = value(&part(bucket, 0)?) {
                common.push((value, upto - below));
            }
            below = upto;
            distinct += 1.0;
        } else {
            distinct += part(bucket, 3)?.as_f64()?;
        }
    }
    // A bucket's value sits first, and for a range its upper end second.
    let (min, max) = match (buckets.first(), buckets.last()) {
        (Some(first), Some(last)) => (
            value(&part(first, 0)?),
            value(&part(last, if singleton { 0 } else { 1 })?),
        ),
        _ => (None, None),
    };
    common.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    common.truncate(COMMON_VALUES);
    Some(ColumnStats {
        empty_share: histogram.get("null-values").and_then(|v| v.as_f64()),
        distinct: Some(distinct),
        common,
        min,
        max,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_of_numbers_leaves_out_what_is_not_one() {
        let of = |values: &[&str]| {
            let values: Vec<String> = values.iter().map(|v| v.to_string()).collect();
            range(&values)
        };
        let ends = |least: &str, most: &str| (Some(least.to_string()), Some(most.to_string()));
        assert_eq!(of(&["10", "9", "100"]), ends("9", "100"));
        assert_eq!(of(&["NaN", "2.5", "1.0"]), ends("1.0", "2.5"));
        assert_eq!(of(&["2.5", "NaN", "1.0"]), ends("1.0", "2.5"));
        assert_eq!(of(&["NaN"]), (None, None));
        // Values that are not all numbers are ordered as text.
        assert_eq!(
            of(&["2024-02-01", "2023-12-31"]),
            ends("2023-12-31", "2024-02-01")
        );
        assert_eq!(of(&[]), (None, None));
    }

    #[test]
    fn a_postgres_connection_set_to_a_schema_sees_no_other() {
        assert_eq!(
            only_schema(Kind::Postgres, Some("sales"), "public"),
            Some("sales")
        );
        assert_eq!(only_schema(Kind::Postgres, Some("sales"), "sales"), None);
        assert_eq!(only_schema(Kind::Postgres, None, "public"), None);
        // Only PostgreSQL is attached to one schema at a time.
        assert_eq!(only_schema(Kind::Mysql, Some("sales"), "public"), None);
    }

    #[test]
    fn a_name_with_no_schema_means_the_connections_own() {
        let connection =
            |json: &str| -> crate::connection::Connection { serde_json::from_str(json).unwrap() };
        let orders = TableRef::new(None, "orders");
        let named = |schema: &str| Ok((schema.to_string(), "orders".to_string()));
        let file = connection(r#"{"type": "sqlite", "path": "a.db"}"#);
        assert_eq!(resolve(Kind::Sqlite, &file, &orders), named("main"));
        assert_eq!(resolve(Kind::Duckdb, &file, &orders), named("main"));
        let postgres = connection(r#"{"type": "postgres", "host": "db"}"#);
        assert_eq!(resolve(Kind::Postgres, &postgres, &orders), named("public"));
        assert_eq!(
            resolve(
                Kind::Postgres,
                &postgres,
                &TableRef::new(Some("sales"), "orders")
            ),
            named("sales")
        );
        let scoped = connection(r#"{"type": "postgres", "host": "db", "schema": "sales"}"#);
        assert_eq!(resolve(Kind::Postgres, &scoped, &orders), named("sales"));
        let other = resolve(
            Kind::Postgres,
            &scoped,
            &TableRef::new(Some("public"), "orders"),
        )
        .unwrap_err();
        assert_eq!(other.code, DatabaseErrorCode::NotFound);
        assert!(
            other.message.contains("sales") && other.message.contains("public.orders"),
            "{}",
            other.message
        );
        let mysql = connection(r#"{"type": "mysql", "host": "db", "database": "shop"}"#);
        assert_eq!(resolve(Kind::Mysql, &mysql, &orders), named("shop"));
        let unset = connection(r#"{"type": "mysql", "host": "db"}"#);
        let refused = resolve(Kind::Mysql, &unset, &orders).unwrap_err();
        assert_eq!(refused.code, DatabaseErrorCode::Refused);
        assert!(
            refused.message.contains("database.orders"),
            "{}",
            refused.message
        );
    }

    fn some(values: &[&str]) -> Vec<Option<String>> {
        values.iter().map(|v| Some(v.to_string())).collect()
    }

    #[test]
    fn a_postgres_array_is_read_element_by_element() {
        assert_eq!(pg_array("{north,south}"), some(&["north", "south"]));
        assert_eq!(pg_array("{0.6,0.3}"), some(&["0.6", "0.3"]));
        assert_eq!(
            pg_array(r#"{"a, b","say \"hi\"","back\\slash",plain}"#),
            some(&["a, b", "say \"hi\"", "back\\slash", "plain"])
        );
        assert_eq!(
            pg_array(r#"{NULL,"NULL",""}"#),
            vec![None, Some("NULL".to_string()), Some(String::new())]
        );
        assert_eq!(pg_array("{{1,2},{3}}"), some(&["{1,2}", "{3}"]));
        assert_eq!(pg_array("{}"), Vec::<Option<String>>::new());
        assert_eq!(pg_array("not an array"), Vec::<Option<String>>::new());
        assert_eq!(pg_array(""), Vec::<Option<String>>::new());
    }

    #[test]
    fn a_range_is_numeric_where_every_value_is_a_number() {
        let of = |values: &[&str]| range(&values.iter().map(|v| v.to_string()).collect::<Vec<_>>());
        assert_eq!(of(&["9", "10", "2"]), (Some("2".into()), Some("10".into())));
        assert_eq!(
            of(&["2024-01-09", "2023-12-31"]),
            (Some("2023-12-31".into()), Some("2024-01-09".into()))
        );
        assert_eq!(of(&["b", "10", "a"]), (Some("10".into()), Some("b".into())));
        assert_eq!(of(&[]), (None, None));
    }

    #[test]
    fn postgres_statistics_are_read_from_a_pg_stats_row() {
        let row: Row = ["region", "0.1", "2", "{north,south}", "{0.6,0.3}", ""]
            .iter()
            .map(|v| (!v.is_empty()).then(|| v.to_string()))
            .collect();
        assert_eq!(
            pg_stats(&row, Some(5_000)),
            ColumnStats {
                empty_share: Some(0.1),
                distinct: Some(2.0),
                common: vec![("north".into(), 0.6), ("south".into(), 0.3)],
                min: Some("north".into()),
                max: Some("south".into()),
            }
        );
        // A distinct count below zero is a share of the rows.
        let row: Row = ["id", "0", "-1", "", "", "{1,50,5000}"]
            .iter()
            .map(|v| (!v.is_empty()).then(|| v.to_string()))
            .collect();
        let stats = pg_stats(&row, Some(5_000));
        assert_eq!(stats.distinct, Some(5_000.0));
        assert_eq!(
            (stats.min, stats.max),
            (Some("1".into()), Some("5000".into()))
        );
        assert_eq!(pg_stats(&row, None).distinct, None);
    }

    #[test]
    fn a_mysql_singleton_histogram_gives_each_values_share() {
        let stats = my_stats(
            r#"{"buckets": [["base64:type254:bm9ydGg=", 0.6], ["base64:type254:c291dGg=", 0.9]],
                "data-type": "string", "null-values": 0.1, "histogram-type": "singleton"}"#,
        )
        .unwrap();
        assert_eq!(stats.empty_share, Some(0.1));
        assert_eq!(stats.distinct, Some(2.0));
        assert_eq!(stats.common[0].0, "north");
        assert!((stats.common[0].1 - 0.6).abs() < 1e-9);
        assert_eq!(stats.common[1].0, "south");
        assert!((stats.common[1].1 - 0.3).abs() < 1e-9);
        assert_eq!(
            (stats.min, stats.max),
            (Some("north".into()), Some("south".into()))
        );
    }

    #[test]
    fn a_mysql_equi_height_histogram_gives_a_range_and_a_distinct_count() {
        let stats = my_stats(
            r#"{"buckets": [[1, 313, 0.0626, 313], [314, 626, 0.1252, 313]],
                "data-type": "int", "null-values": 0.0, "histogram-type": "equi-height"}"#,
        )
        .unwrap();
        assert_eq!(stats.distinct, Some(626.0));
        assert!(stats.common.is_empty());
        assert_eq!(
            (stats.min, stats.max),
            (Some("1".into()), Some("626".into()))
        );
        assert_eq!(my_stats("not json"), None);
        assert_eq!(my_stats("{}"), None);
    }

    #[test]
    fn each_database_reads_a_literal_as_the_text_it_was() {
        assert_eq!(pg_literal("it's"), "'it''s'");
        assert_eq!(pg_literal(r"a\b'c"), r"E'a\\b''c'");
        assert_eq!(my_literal(r"a\b'c"), r"'a\\b''c'");
        assert_eq!(my_ident("odd`name"), "`odd``name`");
    }

    #[test]
    fn keys_are_split_into_the_ones_leaving_and_the_ones_arriving() {
        let link = |from: &str, to: &str| ForeignKey {
            from: from.into(),
            columns: vec!["a".into()],
            to: to.into(),
            references: vec!["id".into()],
        };
        let (out, back) = both_ways(
            vec![link("s.t", "s.p"), link("s.c", "s.t"), link("s.t", "s.t")],
            "s.t",
        );
        assert_eq!(out, vec![link("s.t", "s.p"), link("s.t", "s.t")]);
        assert_eq!(back, vec![link("s.c", "s.t"), link("s.t", "s.t")]);
    }

    #[test]
    fn count_rows_propagates_cancellation() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("shop.duckdb");
        crate::scratch_duckdb::open(&db)
            .unwrap()
            .execute_batch("CREATE TABLE t(id INT); INSERT INTO t VALUES (1);")
            .unwrap();
        let connection: crate::connection::Connection =
            serde_json::from_str(r#"{"type": "duckdb", "path": "shop.duckdb"}"#).unwrap();
        let secrets = crate::secrets::SecretResolver::new(None, std::collections::HashMap::new());
        let attached =
            super::super::open_attached("shop", &connection, &secrets, dir.path(), 10, None)
                .unwrap();
        let flag = Arc::new(AtomicBool::new(true));
        attached.set_cancel(Some(flag));
        let clock = attached.clock(10);
        let mut entries = vec![TableEntry {
            schema: Some("main".into()),
            name: "t".into(),
            kind: TableKind::Table,
            columns: vec!["id".into()],
            estimated_rows: None,
            estimated_bytes: None,
        }];
        let err = attached.count_rows(&clock, &mut entries).unwrap_err();
        assert_eq!(err.code, DatabaseErrorCode::Cancelled);
    }
}
