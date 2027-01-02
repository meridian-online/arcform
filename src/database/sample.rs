//! A sample of one table, written to Parquet, and with it the rows of each parent table
//! that the sample's keys name.
//!
//! | Database | How the rows are chosen |
//! |---|---|
//! | PostgreSQL | `TABLESAMPLE SYSTEM`, at a percentage worked out from the table's estimated rows, and of the rows on those pages a random draw; the first rows for a view, a foreign table or a table never analysed |
//! | MySQL | rows at even intervals along a whole-number primary key; the first rows without one, or where more than 10,000 rows are asked for |
//! | SQL Server | `TABLESAMPLE (... PERCENT)` aimed at three times the rows wanted with `ORDER BY NEWID()`; the first rows for a view or when block sampling returns nothing |
//! | SQLite, DuckDB file | DuckDB's reservoir sample |
//!
//! A thousand random rows of each of two tables rarely hold a matching pair, so a join
//! between two samples comes back empty. The parents are therefore not sampled: for each
//! link from the sampled table to a parent, the parent rows whose keys appear in the
//! sample are fetched. A link the database declares is always followed. A table named in
//! `also` is followed where a column of the sampled table is named as that table's key
//! is, or as `<table>_<key>`.
//!
//! The whole request runs under one time limit. A sample or a parent that is still being
//! read when it runs out is stopped, and the answer lists the files finished before then
//! and says the limit stopped it. A parent the database says the reader may not read is
//! left out, so that a table can still be sampled by someone who may not read every
//! table it points at, and so is one a key names that is no longer there, which SQLite
//! and MySQL both allow. Any other failure to fetch a parent fails the sample: a parent
//! missing for a reason nobody was told would read as a sample with no keys for it.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::bigquery::{bq_ident, bq_parent_literal, bq_table};
use super::catalog::{Facts, my_ident, my_literal, only_schema, pg_literal};
use super::databricks::{dbx_ident, dbx_key_literal, dbx_table};
use super::mssql::{format_tsql_temporal, mssql_ident, mssql_literal};
use super::snowflake::{sf_ident, sf_key_literal, sf_table};
use super::{
    Attached, Clock, DatabaseError, DatabaseErrorCode, Kind, Limit, Limits, Sample, SampleFile,
    TableKind, TableRef, ident, literal,
};

/// The most rows a MySQL sample picks by key: each is one term of the statement.
const MOST_KEY_POINTS: u64 = 10_000;

/// How many times the rows asked for a PostgreSQL block sample aims at, since it picks
/// whole pages and so returns more or fewer than its percentage says.
const BLOCK_SAMPLE_MARGIN: f64 = 1.5;

/// Maximum distinct parent keys sent in one SQL Server `WHERE ... IN (...)` or `OR`
/// predicate, keeping each parent lookup well below SQL Server's expression-tree limits.
const MSSQL_PARENT_KEY_BATCH: usize = 500;

/// A link from the sampled table to a parent.
#[derive(Debug, PartialEq, Eq)]
struct Link {
    /// The sampled table's columns.
    columns: Vec<String>,
    parent: TableRef,
    /// The parent's columns, in matching order.
    references: Vec<String>,
}

/// One parent-table fetch driven by a child sample file, under a shared byte budget.
struct ParentFetch<'a> {
    child: &'a Path,
    file: &'a Path,
    limits: &'a Limits,
}

impl Attached {
    pub(super) fn sample_into(
        &self,
        table: &TableRef,
        also: &[TableRef],
        into: &Path,
        limits: &Limits,
    ) -> Result<Sample, DatabaseError> {
        let clock = self.clock(limits.seconds);
        let mut sample = Sample {
            files: Vec::new(),
            method: String::new(),
            stopped_by: None,
        };
        let stopped = |mut sample: Sample, limit: Limit| {
            sample.stopped_by = Some(limit);
            Ok(sample)
        };
        let mut bytes_used = 0u64;
        // The limit running out stops a sample wherever it is, even before its first
        // file. Any other failure here, a table that is not there among them, is an
        // error, and nothing has been made for it.
        let facts = match self.within(&clock).and_then(|()| self.facts(&clock, table)) {
            Ok(facts) => facts,
            Err(e) if e.code == DatabaseErrorCode::TimeLimit => {
                return stopped(sample, Limit::Time);
            }
            Err(e) if e.code == DatabaseErrorCode::ByteLimit => {
                return stopped(sample, Limit::Bytes);
            }
            Err(e) => return Err(e),
        };
        let into = prepare(into)?;
        let mut names = FileNames::default();

        // Before each statement that may run long, the server is given the time that is
        // left as its own limit: see `within`.
        let path = into.join(names.next(facts.schema(), &facts.description.name));
        match self
            .within(&clock)
            .and_then(|()| self.take(&clock, &facts, limits, &path, &mut bytes_used))
        {
            Ok((rows, method)) => {
                sample.method = method.to_string();
                sample.files.push(SampleFile {
                    table: facts.named(),
                    path: path.clone(),
                    rows,
                    parents_of: None,
                    columns: Vec::new(),
                    references: Vec::new(),
                });
            }
            Err(e) if e.code == DatabaseErrorCode::TimeLimit => {
                return stopped(sample, Limit::Time);
            }
            Err(e) if e.code == DatabaseErrorCode::ByteLimit => {
                return stopped(sample, Limit::Bytes);
            }
            Err(e) => return Err(e),
        }

        let mut links = declared_links(&facts);
        for other in also {
            let other = match self.within(&clock).and_then(|()| self.facts(&clock, other)) {
                Ok(other) => other,
                Err(e) if e.code == DatabaseErrorCode::TimeLimit => {
                    return stopped(sample, Limit::Time);
                }
                Err(e) if e.code == DatabaseErrorCode::ByteLimit => {
                    return stopped(sample, Limit::Bytes);
                }
                Err(e) => return Err(e),
            };
            if let Some(link) = candidate_link(&facts, &other)
                && !links.iter().any(|known| known.parent == link.parent)
            {
                links.push(link);
            }
        }

        for link in links {
            let parent_schema = link.parent.schema.as_deref().unwrap_or(facts.schema());
            if matches!(
                self.kind,
                Kind::Mssql | Kind::Bigquery | Kind::Databricks | Kind::Snowflake
            ) && only_schema(self.kind, self.connection.schema.as_deref(), parent_schema)
                .is_some()
            {
                continue;
            }
            let file = into.join(names.next(parent_schema, &link.parent.name));
            match self.within(&clock).and_then(|()| {
                self.take_parents(
                    &clock,
                    &facts,
                    &link,
                    &ParentFetch {
                        child: &path,
                        file: &file,
                        limits,
                    },
                    &mut bytes_used,
                )
            }) {
                Ok(Some(rows)) => sample.files.push(SampleFile {
                    table: link.parent.to_string(),
                    path: file,
                    rows,
                    parents_of: Some(facts.named()),
                    columns: link.columns.clone(),
                    references: link.references.clone(),
                }),
                // The sample holds no key for this parent.
                Ok(None) => {}
                Err(e) if e.code == DatabaseErrorCode::TimeLimit => {
                    return stopped(sample, Limit::Time);
                }
                Err(e) if e.code == DatabaseErrorCode::ByteLimit => {
                    return stopped(sample, Limit::Bytes);
                }
                // A parent the reader may not read is left out: see the module's notes.
                Err(e) => without_parent(e)?,
            }
        }
        Ok(sample)
    }

    /// Write the sample of `facts`' table to `path`: how many rows, and how they were
    /// chosen.
    fn take(
        &self,
        clock: &Clock,
        facts: &Facts,
        limits: &Limits,
        path: &Path,
        bytes_used: &mut u64,
    ) -> Result<(u64, &'static str), DatabaseError> {
        let rows = limits.rows.max(1);
        let (schema, name) = (facts.schema(), facts.description.name.as_str());
        match self.kind {
            Kind::Sqlite | Kind::Duckdb => {
                let select = format!(
                    "SELECT * FROM {} USING SAMPLE reservoir({rows} ROWS)",
                    self.local_name(schema, name)
                );
                Ok((self.copy(clock, &select, path)?, "reservoir"))
            }
            Kind::Postgres => {
                let table = format!("{}.{}", ident(schema), ident(name));
                let share = facts
                    .estimated_rows
                    .filter(|estimate| facts.block_sample && *estimate > rows)
                    .map(|estimate| rows as f64 * BLOCK_SAMPLE_MARGIN / estimate as f64 * 100.0)
                    .filter(|percent| *percent < 100.0);
                if let Some(percent) = share {
                    let percent = percent.max(0.000_001);
                    // The pages come back in the order they are stored and hold more
                    // rows than were asked for, so the rows kept are drawn from all of
                    // them: the first of them would leave the end of the table out.
                    let taken = self.copy_remote(
                        clock,
                        &format!(
                            "SELECT * FROM (SELECT * FROM {table} TABLESAMPLE SYSTEM \
                             ({percent:.6})) s ORDER BY random() LIMIT {rows}"
                        ),
                        path,
                    )?;
                    // An estimate far above the rows that are there picks no page at all.
                    if taken > 0 {
                        return Ok((taken, "tablesample system"));
                    }
                }
                let taken =
                    self.copy_remote(clock, &format!("SELECT * FROM {table} LIMIT {rows}"), path)?;
                Ok((taken, "limit"))
            }
            Kind::Mysql => self.take_mysql(clock, facts, rows, path),
            Kind::Mssql => self.take_mssql(clock, facts, rows, path),
            Kind::Databricks => self.take_databricks(clock, facts, rows, path),
            Kind::Snowflake => self.take_snowflake(clock, facts, rows, path),
            Kind::Bigquery => self.take_bigquery(clock, facts, limits, path, bytes_used),
        }
    }

    /// MySQL has no sampling clause. Where the table's primary key is one whole-number
    /// column, the sample is the row at or after each of `rows` points spread evenly
    /// between the key's two ends, each found through the key's index. Otherwise, and
    /// where more than 10,000 rows are asked for, it is the first rows the server returns.
    fn take_mysql(
        &self,
        clock: &Clock,
        facts: &Facts,
        rows: u64,
        path: &Path,
    ) -> Result<(u64, &'static str), DatabaseError> {
        let description = &facts.description;
        let table = format!(
            "{}.{}",
            my_ident(facts.schema()),
            my_ident(&description.name)
        );
        let key = match description.primary_key.as_slice() {
            [key] if facts.kind == TableKind::Table && facts.whole_numbers.contains(key) => {
                Some(my_ident(key))
            }
            _ => None,
        };
        if let Some(key) = key.filter(|_| rows <= MOST_KEY_POINTS) {
            let ends = self.remote_rows(
                clock,
                &format!("SELECT CAST(MIN({key}) AS CHAR), CAST(MAX({key}) AS CHAR) FROM {table}"),
            )?;
            let end =
                |at: usize| -> Option<i128> { ends.first()?.get(at)?.as_deref()?.parse().ok() };
            if let (Some(least), Some(most)) = (end(0), end(1))
                && most - least >= i128::from(rows)
            {
                let steps = i128::from(rows.max(2) - 1);
                let points: BTreeSet<i128> = (0..i128::from(rows))
                    .map(|i| least + (most - least) * i / steps)
                    .collect();
                let points = points
                    .iter()
                    .enumerate()
                    .map(|(i, point)| match i {
                        0 => format!("SELECT {point} AS k"),
                        _ => format!("SELECT {point}"),
                    })
                    .collect::<Vec<_>>()
                    .join(" UNION ALL ");
                let taken = self.copy_remote(
                    clock,
                    &format!(
                        "SELECT t.* FROM (SELECT DISTINCT (SELECT {key} FROM {table} \
                         WHERE {key} >= p.k ORDER BY {key} LIMIT 1) AS k FROM ({points}) p) ks \
                         JOIN {table} t ON t.{key} = ks.k"
                    ),
                    path,
                )?;
                return Ok((taken, "key intervals"));
            }
        }
        let taken =
            self.copy_remote(clock, &format!("SELECT * FROM {table} LIMIT {rows}"), path)?;
        Ok((taken, "limit"))
    }

    /// Write to `file` the rows of `link`'s parent whose keys appear in the sample at
    /// `child`. `None` when the sample holds no key for it, and nothing is written.
    fn take_parents(
        &self,
        clock: &Clock,
        facts: &Facts,
        link: &Link,
        fetch: &ParentFetch<'_>,
        bytes_used: &mut u64,
    ) -> Result<Option<u64>, DatabaseError> {
        let ParentFetch {
            child,
            file,
            limits,
        } = *fetch;
        let schema = match &link.parent.schema {
            Some(schema) => schema.as_str(),
            None => facts.schema(),
        };
        let held = link
            .columns
            .iter()
            .map(|column| format!("{} IS NOT NULL", ident(column)))
            .collect::<Vec<_>>()
            .join(" AND ");
        let from = |columns: &[String]| columns.iter().map(|c| ident(c)).collect::<Vec<_>>();
        // The sample's own keys, each once, as DuckDB compares them.
        let keys = format!(
            "SELECT DISTINCT {} FROM read_parquet({}) WHERE {held}",
            from(&link.columns).join(", "),
            literal(path_text(child)?)
        );
        let row = |parts: Vec<String>| match parts.as_slice() {
            [one] => one.clone(),
            _ => format!("({})", parts.join(", ")),
        };
        let taken = match self.kind {
            // DuckDB reads both the file and the parent, so it matches them itself.
            Kind::Sqlite | Kind::Duckdb => {
                let found: i64 = self.guarded(clock, |conn| {
                    conn.query_row(&format!("SELECT count(*) FROM ({keys})"), [], |r| r.get(0))
                })?;
                if found == 0 {
                    return Ok(None);
                }
                self.copy(
                    clock,
                    &format!(
                        "SELECT * FROM {} WHERE {} IN ({keys})",
                        self.local_name(schema, &link.parent.name),
                        row(from(&link.references))
                    ),
                    file,
                )?
            }
            // The server is sent the keys themselves, so that it reads only their rows.
            Kind::Postgres
            | Kind::Mysql
            | Kind::Mssql
            | Kind::Bigquery
            | Kind::Databricks
            | Kind::Snowflake => {
                // Which keys the sample holds as bytes. Those are read as hexadecimal,
                // since their text form is not what a server reads back; `hex` takes no
                // UUID, date or decimal, so it is written for those columns alone.
                let child_file = literal(path_text(child)?);
                let held_as = self.local_rows(
                    clock,
                    &format!(
                        "DESCRIBE SELECT {} FROM read_parquet({child_file})",
                        from(&link.columns).join(", ")
                    ),
                )?;
                let duck_types: Vec<String> = (0..link.columns.len())
                    .map(|at| {
                        held_as
                            .get(at)
                            .and_then(|row| row.get(1).cloned().flatten())
                            .unwrap_or_default()
                            .to_ascii_uppercase()
                    })
                    .collect();
                let bytes: Vec<bool> = duck_types.iter().map(|ty| ty == "BLOB").collect();
                let as_text: Vec<String> = link
                    .columns
                    .iter()
                    .zip(&bytes)
                    .map(|(column, bytes)| {
                        let column = ident(column);
                        if *bytes {
                            format!("hex({column})")
                        } else {
                            format!("{column}::VARCHAR")
                        }
                    })
                    .collect();
                let values = self.local_rows(
                    clock,
                    &format!(
                        "SELECT DISTINCT {} FROM read_parquet({child_file}) WHERE {held} \
                         LIMIT {}",
                        as_text.join(", "),
                        limits.rows.max(1)
                    ),
                )?;
                if values.is_empty() {
                    return Ok(None);
                }
                let kind = self.kind;
                let format_val = |value: &str, column: &str, duck_ty: &str| -> String {
                    let is_bytes = duck_ty == "BLOB";
                    match kind {
                        Kind::Mysql => {
                            if is_bytes {
                                format!("X'{value}'")
                            } else if facts.whole_numbers.contains(column) && whole(value) {
                                value.to_string()
                            } else {
                                my_literal(value)
                            }
                        }
                        Kind::Bigquery => {
                            let bq_type = facts
                                .description
                                .columns
                                .iter()
                                .find(|c| c.name == column)
                                .map(|c| c.r#type.as_str());
                            let is_whole = facts.whole_numbers.contains(column) && whole(value);
                            bq_parent_literal(value, bq_type, duck_ty, is_whole)
                        }
                        Kind::Databricks => {
                            let held = facts
                                .description
                                .columns
                                .iter()
                                .find(|c| c.name == column)
                                .map(|c| c.r#type.as_str());
                            dbx_key_literal(value, held, duck_ty)
                        }
                        Kind::Snowflake => {
                            let held = facts
                                .description
                                .columns
                                .iter()
                                .find(|c| c.name == column)
                                .map(|c| c.r#type.as_str());
                            let is_whole = facts.whole_numbers.contains(column) && whole(value);
                            sf_key_literal(value, held, duck_ty, is_whole)
                        }
                        Kind::Mssql => {
                            if is_bytes {
                                format!("0x{value}")
                            } else if matches!(duck_ty, "TIMESTAMPTZ" | "TIMESTAMP WITH TIME ZONE")
                            {
                                mssql_literal(&format_tsql_temporal(value, true))
                            } else if duck_ty.starts_with("TIMESTAMP") {
                                let base = facts
                                    .description
                                    .columns
                                    .iter()
                                    .find(|c| c.name == column)
                                    .map(|c| {
                                        c.r#type
                                            .split(['(', ' '])
                                            .next()
                                            .unwrap_or_default()
                                            .to_ascii_lowercase()
                                    });
                                let dt2 = format!(
                                    "CAST({} AS datetime2(7))",
                                    mssql_literal(&format_tsql_temporal(value, false))
                                );
                                match base.as_deref() {
                                    Some("datetime") => format!("CAST({dt2} AS datetime)"),
                                    Some("smalldatetime") => {
                                        format!("CAST({dt2} AS smalldatetime)")
                                    }
                                    _ => dt2,
                                }
                            } else if facts.whole_numbers.contains(column) && whole(value) {
                                value.to_string()
                            } else {
                                mssql_literal(value)
                            }
                        }
                        _ => {
                            if is_bytes {
                                format!("decode('{value}', 'hex')")
                            } else {
                                pg_literal(value)
                            }
                        }
                    }
                };
                if kind == Kind::Mssql {
                    let table =
                        format!("{}.{}", mssql_ident(schema), mssql_ident(&link.parent.name));
                    let refs: Vec<String> =
                        link.references.iter().map(|c| mssql_ident(c)).collect();
                    let formatted_rows: Vec<Vec<String>> = values
                        .iter()
                        .map(|key| {
                            key.iter()
                                .zip(&link.columns)
                                .zip(&duck_types)
                                .map(|((value, column), duck_ty)| {
                                    format_val(
                                        value.as_deref().unwrap_or_default(),
                                        column,
                                        duck_ty,
                                    )
                                })
                                .collect()
                        })
                        .collect();
                    let predicates =
                        mssql_parent_predicates(&refs, &formatted_rows, MSSQL_PARENT_KEY_BATCH);
                    if predicates.len() == 1 {
                        self.copy_remote(
                            clock,
                            &format!("SELECT * FROM {table} WHERE {}", predicates[0]),
                            file,
                        )?
                    } else {
                        let mut first = true;
                        for pred in &predicates {
                            self.refresh_statement_timeout(clock)?;
                            let query = format!("SELECT * FROM {table} WHERE {pred}");
                            let call = self.remote_call(&query);
                            let stmt = if first {
                                first = false;
                                format!(
                                    "CREATE OR REPLACE TEMP TABLE __arc_parent_rows AS \
                                     SELECT * FROM {call}"
                                )
                            } else {
                                format!(
                                    "INSERT INTO temp.main.__arc_parent_rows SELECT * FROM {call}"
                                )
                            };
                            if let Err(err) = self.guarded(clock, |conn| conn.execute_batch(&stmt))
                            {
                                let _ = self.conn.execute_batch(
                                    "DROP TABLE IF EXISTS temp.main.__arc_parent_rows;",
                                );
                                return Err(err);
                            }
                        }
                        let taken = self.copy(
                            clock,
                            "SELECT DISTINCT * FROM temp.main.__arc_parent_rows",
                            file,
                        );
                        let _ = self
                            .conn
                            .execute_batch("DROP TABLE IF EXISTS temp.main.__arc_parent_rows;");
                        taken?
                    }
                } else {
                    let mysql = kind == Kind::Mysql;
                    let bigquery = kind == Kind::Bigquery;
                    let written: Vec<String> = values
                        .iter()
                        .map(|key| {
                            row(key
                                .iter()
                                .zip(&link.columns)
                                .zip(&duck_types)
                                .map(|((value, column), duck_ty)| {
                                    format_val(
                                        value.as_deref().unwrap_or_default(),
                                        column,
                                        duck_ty,
                                    )
                                })
                                .collect())
                        })
                        .collect();
                    let (table, references) = if mysql {
                        (
                            format!("{}.{}", my_ident(schema), my_ident(&link.parent.name)),
                            link.references.iter().map(|c| my_ident(c)).collect(),
                        )
                    } else if bigquery {
                        let project = self.bq_project()?;
                        (
                            bq_table(project, schema, &link.parent.name),
                            link.references.iter().map(|c| bq_ident(c)).collect(),
                        )
                    } else if kind == Kind::Databricks {
                        (
                            dbx_table(self.dbx_catalogue(), schema, &link.parent.name),
                            link.references.iter().map(|c| dbx_ident(c)).collect(),
                        )
                    } else if kind == Kind::Snowflake {
                        let sf_db = self.sf_effective_database();
                        (
                            sf_table(sf_db.as_deref(), schema, &link.parent.name),
                            link.references.iter().map(|c| sf_ident(c)).collect(),
                        )
                    } else {
                        (
                            format!("{}.{}", ident(schema), ident(&link.parent.name)),
                            from(&link.references),
                        )
                    };
                    let sql = format!(
                        "SELECT * FROM {table} WHERE {} IN ({})",
                        row(references),
                        written.join(", ")
                    );
                    if bigquery {
                        self.bq_copy_budgeted(clock, &sql, file, limits.bytes, bytes_used)?
                    } else {
                        self.copy_remote(clock, &sql, file)?
                    }
                }
            }
        };
        Ok(Some(taken))
    }

    /// Write the rows of `sql`, run in the database, to `path`.
    pub(super) fn copy_remote(
        &self,
        clock: &Clock,
        sql: &str,
        path: &Path,
    ) -> Result<u64, DatabaseError> {
        self.refresh_statement_timeout(clock)?;
        let sql = self.stoppable(clock, sql);
        self.copy(
            clock,
            &format!("SELECT * FROM {}", self.remote_call(&sql)),
            path,
        )
    }

    /// Write the rows of the DuckDB query `select` to `path` as Parquet, and count them.
    /// A file already at `path` is replaced; a symbolic link there is removed first, so
    /// that nothing is written through it. A write that fails leaves no file.
    pub(super) fn copy(
        &self,
        clock: &Clock,
        select: &str,
        path: &Path,
    ) -> Result<u64, DatabaseError> {
        let file = literal(path_text(path)?);
        remove_symlink_if_present(path)?;
        let written = self.guarded(clock, |conn| {
            conn.execute_batch(&format!("COPY ({select}) TO {file} (FORMAT parquet)"))?;
            conn.query_row(
                &format!("SELECT count(*) FROM read_parquet({file})"),
                [],
                |r| r.get::<_, i64>(0),
            )
        });
        match written {
            Ok(rows) => Ok(u64::try_from(rows).unwrap_or(0)),
            Err(e) => {
                cleanup_failed_parquet(path);
                Err(e)
            }
        }
    }
}

/// Partition formatted SQL Server parent keys into bounded `WHERE` predicates (at most
/// `batch_size` keys per query) so large samples never hit SQL Server's expression-tree
/// limits (errors 8623/8632).
fn mssql_parent_predicates(
    refs: &[String],
    formatted_rows: &[Vec<String>],
    batch_size: usize,
) -> Vec<String> {
    let chunk_size = batch_size.max(1);
    formatted_rows
        .chunks(chunk_size)
        .map(|chunk| {
            if refs.len() == 1 {
                let vals: Vec<&str> = chunk.iter().map(|row| row[0].as_str()).collect();
                format!("{} IN ({})", refs[0], vals.join(", "))
            } else {
                chunk
                    .iter()
                    .map(|row| {
                        let terms: Vec<String> = refs
                            .iter()
                            .zip(row.iter())
                            .map(|(ref_col, val)| format!("{ref_col} = {val}"))
                            .collect();
                        format!("({})", terms.join(" AND "))
                    })
                    .collect::<Vec<_>>()
                    .join(" OR ")
            }
        })
        .collect()
}

/// Remove a symbolic link at `path` before writing so DuckDB never writes through it.
pub(super) fn remove_symlink_if_present(path: &Path) -> Result<(), DatabaseError> {
    if path.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
        std::fs::remove_file(path).map_err(|e| {
            DatabaseError::new(
                DatabaseErrorCode::Failed,
                format!("arc could not replace {}: {e}", path.display()),
            )
        })?;
    }
    Ok(())
}

/// Remove any partial Parquet output and DuckDB's `tmp_` staging file after a failed write.
pub(super) fn cleanup_failed_parquet(path: &Path) {
    let _ = std::fs::remove_file(path);
    if let (Some(dir), Some(name)) = (path.parent(), path.file_name()) {
        let _ = std::fs::remove_file(dir.join(format!("tmp_{}", name.to_string_lossy())));
    }
}

/// Whether `value` is written as a whole number.
fn whole(value: &str) -> bool {
    let digits = value.strip_prefix('-').unwrap_or(value);
    !digits.is_empty() && digits.len() <= 20 && digits.bytes().all(|b| b.is_ascii_digit())
}

/// The links the database declares from the sampled table to a parent.
fn declared_links(facts: &Facts) -> Vec<Link> {
    let mut links: Vec<Link> = Vec::new();
    for key in &facts.description.foreign_keys {
        let Ok(parent) = key.to.parse::<TableRef>() else {
            continue;
        };
        let link = Link {
            columns: key.columns.clone(),
            parent,
            references: key.references.clone(),
        };
        if !link.columns.is_empty()
            && link.columns.len() == link.references.len()
            && !links.contains(&link)
        {
            links.push(link);
        }
    }
    links
}

/// A link from `table` to `other` that no key declares, by the columns' names alone: a
/// column of `table` named as `other`'s key is, or as `<other>_<key>` with the other
/// table's name in the singular or the plural. A column that is `table`'s own whole
/// primary key is never one: two tables that both key on `id` are not thereby linked.
fn candidate_link(table: &Facts, other: &Facts) -> Option<Link> {
    let key = other.single_key()?;
    let own_key = match table.description.primary_key.as_slice() {
        [only] => Some(only.as_str()),
        _ => None,
    };
    let key_lower = key.to_lowercase();
    // The name that carries the other table's comes first: a view or a table with no
    // key of its own may hold both `id` and `customer_id`, and only the second points.
    let mut wanted: Vec<String> = forms(&other.description.name.to_lowercase())
        .into_iter()
        .map(|form| format!("{form}_{key_lower}"))
        .collect();
    wanted.push(key_lower);
    let column = wanted.iter().find_map(|name| {
        table
            .description
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .find(|column| column.to_lowercase() == *name && Some(*column) != own_key)
    })?;
    Some(Link {
        columns: vec![column.to_string()],
        parent: TableRef::new(Some(other.schema()), &other.description.name),
        references: vec![key.to_string()],
    })
}

/// A table's name as written, and in the singular and plural forms English makes of it:
/// `customers` gives `customer`, `category` gives `categories`.
fn forms(name: &str) -> Vec<String> {
    let mut forms = vec![name.to_string()];
    for (ending, instead) in [("ies", "y"), ("es", ""), ("s", "")] {
        if let Some(stem) = name.strip_suffix(ending).filter(|stem| !stem.is_empty()) {
            forms.push(format!("{stem}{instead}"));
        }
    }
    if let Some(stem) = name.strip_suffix('y').filter(|stem| !stem.is_empty()) {
        forms.push(format!("{stem}ies"));
    }
    forms.push(format!("{name}s"));
    forms.push(format!("{name}es"));
    forms
}

/// The folder a sample is written to, made if it is not there, with every link in its
/// path followed.
pub(super) fn prepare(into: &Path) -> Result<PathBuf, DatabaseError> {
    std::fs::create_dir_all(into)
        .and_then(|()| into.canonicalize())
        .map_err(|e| {
            DatabaseError::new(
                DatabaseErrorCode::Failed,
                format!("arc could not make the folder {}: {e}", into.display()),
            )
        })
}

/// What a parent that could not be fetched means for the sample: carry on without it
/// where the database says the reader may not read it, as PostgreSQL ("permission
/// denied for table"), MySQL ("SELECT command denied to user") and Databricks (by the
/// class of its error, in square brackets) do, or that it is not
/// there ("does not exist", MySQL's "doesn't exist"), and fail otherwise.
fn without_parent(error: DatabaseError) -> Result<(), DatabaseError> {
    let lower = error.message.to_lowercase();
    let says = |signs: &[&str]| signs.iter().any(|sign| lower.contains(sign));
    let forbidden = says(&[
        "permission denied",
        "command denied",
        "permission was denied",
        "access denied",
        "[insufficient_permissions]",
        "insufficient privileges",
    ]);
    let gone = says(&[
        "[table_or_view_not_found]",
        "[schema_not_found]",
        "not found: table",
        "not found: dataset",
        "invalid object name",
        "does not exist or not authorized",
    ]) || (says(&["relation \"", "table"])
        && says(&["does not exist", "doesn't exist"]));
    if forbidden || gone {
        Ok(())
    } else {
        Err(error)
    }
}

/// `path` as the text DuckDB is given it as.
pub(super) fn path_text(path: &Path) -> Result<&str, DatabaseError> {
    path.to_str().ok_or_else(|| {
        DatabaseError::new(
            DatabaseErrorCode::Refused,
            format!(
                "arc cannot hand DuckDB the path {}, which is not valid UTF-8",
                path.display()
            ),
        )
    })
}

/// The names of a sample's files: `<schema>.<table>.parquet`, each part with anything but
/// letters, digits, `_` and `-` written as `_`, so no name can leave the folder. A second
/// file that would take a name already used takes `-2`, and so on.
#[derive(Default)]
struct FileNames {
    used: BTreeSet<String>,
}

impl FileNames {
    fn next(&mut self, schema: &str, table: &str) -> String {
        let part = |text: &str| -> String {
            let part: String = text
                .chars()
                .take(60)
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            if part.is_empty() {
                "_".to_string()
            } else {
                part
            }
        };
        let stem = format!("{}.{}", part(schema), part(table));
        let mut name = format!("{stem}.parquet");
        let mut copy = 2;
        // A folder on a Mac holds `Orders` and `orders` as one name.
        while !self.used.insert(name.to_lowercase()) {
            name = format!("{stem}-{copy}.parquet");
            copy += 1;
        }
        name
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::{ColumnEntry, ForeignKey, TableDescription};
    use super::*;

    fn facts(name: &str, columns: &[&str], primary_key: &[&str]) -> Facts {
        Facts {
            description: TableDescription {
                schema: Some("main".into()),
                name: name.into(),
                columns: columns
                    .iter()
                    .map(|column| ColumnEntry {
                        name: column.to_string(),
                        r#type: "INTEGER".into(),
                        nullable: None,
                        as_text: false,
                        stats: None,
                    })
                    .collect(),
                primary_key: primary_key.iter().map(|c| c.to_string()).collect(),
                unique_keys: Vec::new(),
                foreign_keys: Vec::new(),
                referenced_by: Vec::new(),
                triggers: Vec::new(),
                transactional: true,
            },
            kind: TableKind::Table,
            estimated_rows: None,
            block_sample: false,
            whole_numbers: BTreeSet::new(),
            constraints_unverified: false,
        }
    }

    fn link(column: &str, parent: &str, key: &str) -> Link {
        Link {
            columns: vec![column.into()],
            parent: TableRef::new(Some("main"), parent),
            references: vec![key.into()],
        }
    }

    #[test]
    fn a_column_named_for_the_other_tables_key_is_a_candidate_link() {
        let orders = facts("orders", &["id", "customer_id", "Product_SKU"], &["id"]);
        assert_eq!(
            candidate_link(&orders, &facts("customers", &["id", "email"], &["id"])),
            Some(link("customer_id", "customers", "id"))
        );
        assert_eq!(
            candidate_link(
                &orders,
                &facts("customer", &["customer_id"], &["customer_id"])
            ),
            Some(link("customer_id", "customer", "customer_id"))
        );
        // The names are matched whatever their case, and kept as each table spells them.
        assert_eq!(
            candidate_link(&orders, &facts("Products", &["SKU"], &["SKU"])),
            Some(link("Product_SKU", "Products", "SKU"))
        );
    }

    #[test]
    fn only_a_parent_the_reader_may_not_read_is_left_out() {
        let failed = |message: &str| DatabaseError::new(DatabaseErrorCode::Failed, message);
        for message in [
            "the database refused: ERROR:  permission denied for table customers",
            "Failed to execute MySQL query: SELECT command denied to user 'arc'@'%' for table",
            // A key may name a table that was dropped, or was never made.
            "Catalog Error: Table with name gone does not exist!",
            "ERROR:  relation \"sales.gone\" does not exist",
            "Failed to execute MySQL query: Table 'shop.gone' doesn't exist",
            "IO Error: Databricks error BAD_REQUEST: [INSUFFICIENT_PERMISSIONS] Insufficient \
             privileges:\nPrincipal 'arc' does not have USE SCHEMA on Schema 'sales.shop'. \
             SQLSTATE: 42501 (HTTP 200)",
            "IO Error: Databricks error BAD_REQUEST: [TABLE_OR_VIEW_NOT_FOUND] The table or \
             view `shop`.`gone` cannot be found. SQLSTATE: 42P01; line 1 pos 14 (HTTP 200)",
            "IO Error: Databricks error BAD_REQUEST: [SCHEMA_NOT_FOUND] The schema `shop` \
             cannot be found. (HTTP 200)",
            "IO Error: SQL compilation error: Object 'DB.SCHEMA.NAME' does not exist or not authorized.",
            "IO Error: Insufficient privileges to operate on table 'CUSTOMERS'",
        ] {
            assert_eq!(without_parent(failed(message)), Ok(()), "{message}");
        }
        for message in [
            "IO Error: No space left on device",
            "server closed the connection unexpectedly",
            "IO Error: Cannot open file \"out/main.customers.parquet\": Is a directory",
            "ERROR:  column \"customer_id\" does not exist",
            "IO Error: Databricks error BAD_REQUEST: [UNRESOLVED_COLUMN.WITH_SUGGESTION] A \
             column with name `nope` cannot be resolved. SQLSTATE: 42703 (HTTP 200)",
            "IO Error: Databricks transport error during submit: Timeout was reached",
            "IO Error: SQL compilation error: syntax error line 1 at position 7 unexpected 'FROM'",
            "IO Error: No active warehouse selected in the current session.",
        ] {
            assert_eq!(
                without_parent(failed(message)),
                Err(failed(message)),
                "{message}"
            );
        }
    }

    #[test]
    fn a_column_named_for_the_other_table_is_chosen_before_its_bare_key() {
        // A view has no key of its own, so nothing rules its `id` out as the link.
        let recent = facts("recent_orders", &["id", "customer_id", "amount"], &[]);
        assert_eq!(
            candidate_link(&recent, &facts("customers", &["id", "email"], &["id"])),
            Some(link("customer_id", "customers", "id"))
        );
        // With no such column, the key's own name is still a link.
        let visits = facts("visits", &["sku", "at"], &[]);
        assert_eq!(
            candidate_link(&visits, &facts("products", &["sku"], &["sku"])),
            Some(link("sku", "products", "sku"))
        );
    }

    #[test]
    fn two_tables_that_both_key_on_id_are_not_linked_by_it() {
        let orders = facts("orders", &["id", "amount"], &["id"]);
        assert_eq!(
            candidate_link(&orders, &facts("customers", &["id"], &["id"])),
            None
        );
        // A table with no key of one column has nothing to be pointed at by.
        assert_eq!(
            candidate_link(&orders, &facts("lines", &["a", "b"], &["a", "b"])),
            None
        );
    }

    #[test]
    fn a_table_name_is_tried_in_the_singular_and_the_plural() {
        assert!(forms("customers").contains(&"customer".to_string()));
        assert!(forms("categories").contains(&"category".to_string()));
        assert!(forms("category").contains(&"categories".to_string()));
        assert!(forms("boxes").contains(&"box".to_string()));
        assert!(forms("box").contains(&"boxes".to_string()));
        assert!(forms("s").iter().all(|form| !form.is_empty()));
    }

    #[test]
    fn declared_links_are_read_from_the_tables_foreign_keys() {
        let mut orders = facts("orders", &["id", "customer_id"], &["id"]);
        let key = ForeignKey {
            from: "main.orders".into(),
            columns: vec!["customer_id".into()],
            to: "main.\"Our Customers\"".into(),
            references: vec!["id".into()],
        };
        orders.description.foreign_keys = vec![
            key.clone(),
            key,
            ForeignKey {
                from: "main.orders".into(),
                columns: vec!["a".into()],
                to: "main.gone".into(),
                references: Vec::new(),
            },
        ];
        assert_eq!(
            declared_links(&orders),
            vec![link("customer_id", "Our Customers", "id")]
        );
    }

    #[test]
    fn mssql_parent_predicates_batches_single_and_composite_keys() {
        let single_refs = vec!["[id]".to_string()];
        let single_rows: Vec<Vec<String>> = (1..=5).map(|i| vec![i.to_string()]).collect();
        assert_eq!(
            mssql_parent_predicates(&single_refs, &single_rows, 2),
            vec![
                "[id] IN (1, 2)".to_string(),
                "[id] IN (3, 4)".to_string(),
                "[id] IN (5)".to_string(),
            ]
        );
        assert_eq!(
            mssql_parent_predicates(&single_refs, &single_rows[..2], 2),
            vec!["[id] IN (1, 2)".to_string()]
        );

        let comp_refs = vec!["[a]".to_string(), "[b]".to_string()];
        let comp_rows = vec![
            vec!["1".to_string(), "N'x'".to_string()],
            vec!["2".to_string(), "N'y'".to_string()],
            vec!["3".to_string(), "N'z'".to_string()],
        ];
        assert_eq!(
            mssql_parent_predicates(&comp_refs, &comp_rows, 2),
            vec![
                "([a] = 1 AND [b] = N'x') OR ([a] = 2 AND [b] = N'y')".to_string(),
                "([a] = 3 AND [b] = N'z')".to_string(),
            ]
        );
    }

    #[test]
    fn a_file_name_cannot_leave_the_folder_or_repeat() {
        let mut names = FileNames::default();
        assert_eq!(names.next("main", "orders"), "main.orders.parquet");
        assert_eq!(names.next("main", "Orders"), "main.Orders-2.parquet");
        assert_eq!(names.next("main", "orders"), "main.orders-3.parquet");
        assert_eq!(
            names.next("../..", "Order Items/../x"),
            "_____.Order_Items____x.parquet"
        );
        assert_eq!(names.next("", ""), "_._.parquet");
    }

    #[test]
    fn only_a_whole_number_is_written_to_mysql_unquoted() {
        for value in ["0", "42", "-7", "18446744073709551615"] {
            assert!(whole(value), "{value}");
        }
        for value in [
            "",
            "-",
            "1.0",
            "1e3",
            "1 OR 1=1",
            "١٢",
            "123456789012345678901",
        ] {
            assert!(!whole(value), "{value}");
        }
    }
}
