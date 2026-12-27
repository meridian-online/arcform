//! `database_write@1` sends a table of the Protocol to a table in a declared database
//! connection: it replaces the rows there, or adds the rows whose key is not there yet.
//!
//! The write is one transaction, so a failure part way leaves the rows that were there.
//! Before anything is written the step is refused, with the cause named, when the
//! connection is read-only, when the table exists and neither the step says
//! `existing: true` nor arc remembers this step making it, when the columns differ,
//! when other tables point at the rows a replace would delete, when the table's storage
//! cannot undo a failed write, and when the key of an `add_new` is empty or repeated.
//!
//! What is there is read first through a read-only attach ([`crate::database`]). The
//! write then runs in a DuckDB in arc's own process, where the Protocol's database is
//! attached read-only and the destination read-write. The table itself is never
//! dropped, so its indexes, permissions and views stay.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_yaml::Value;

use crate::asset_kind::AssetKind;
use crate::connection::{Connection, ConnectionType};
use crate::database::{Destination, TableRef};
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::operator::column_transform::{validate_column_name, validate_table_ref};
use crate::operator::table_cells::{failed, preview_table};
use crate::operator::{ConnectionUse, OpAssets, OpConnection, OpContext, Operator};
use crate::state::MadeTable;

const NAME: &str = "database_write";

/// The name the Protocol's own database is attached under while the step writes. A
/// connection's name starts with a letter, so it is never this.
const PROTOCOL: &str = "__arc_protocol";

/// How long reading what is at the destination may take where the step sets no
/// `timeout:`.
const DESCRIBE_SECONDS: u64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    /// The destination ends up holding exactly the step's rows.
    Replace,
    /// Rows whose key is not in the destination are added; every other row is left.
    AddNew,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DatabaseWriteConfig {
    /// Table or view in the Protocol's database.
    table: String,
    /// The declared connection to write to.
    connection: String,
    /// The destination table, as `name` or `schema.name`.
    into: String,
    mode: Mode,
    /// The columns that say whether a row is already there. `add_new` only.
    #[serde(default)]
    key: Vec<String>,
    /// The destination was there before this step, and the step's author chose it.
    #[serde(default)]
    existing: bool,
}

impl DatabaseWriteConfig {
    pub(crate) fn parse(with: &Value) -> Result<Self> {
        let refuse = |message: String| Error::ManifestValidation(format!("{NAME}: {message}"));
        let cfg: Self = serde_yaml::from_value(with.clone())
            .map_err(|e| refuse(format!("invalid `with:` config: {e}")))?;
        validate_table_ref(NAME, "table", &cfg.table)?;
        if crate::manifest::check_protocol_name(&cfg.connection).is_err() {
            return Err(refuse(
                "`connection` must be the name of a connection declared under connections:"
                    .to_string(),
            ));
        }
        cfg.destination().map_err(refuse)?;
        match cfg.mode {
            Mode::Replace if !cfg.key.is_empty() => {
                return Err(refuse(
                    "`key` is for mode: add_new; a replace writes every row, so remove it"
                        .to_string(),
                ));
            }
            Mode::AddNew if cfg.key.is_empty() => {
                return Err(refuse(
                    "mode: add_new needs `key`, the columns that say whether a row is \
                     already in the table"
                        .to_string(),
                ));
            }
            _ => {}
        }
        let mut seen = BTreeSet::new();
        for column in &cfg.key {
            validate_column_name(NAME, "key", column)?;
            if !seen.insert(column.to_lowercase()) {
                return Err(refuse(format!("`key` names {column} more than once")));
            }
        }
        Ok(cfg)
    }

    /// `into`, read as a table's name.
    fn destination(&self) -> std::result::Result<TableRef, String> {
        if self.into.bytes().any(|b| b < 0x20) {
            return Err("`into` contains invalid control characters".to_string());
        }
        self.into
            .parse::<TableRef>()
            .map_err(|why| format!("`into` must be a table as name or schema.name: {why}"))
    }
}

pub(crate) struct DatabaseWrite;

impl Operator for DatabaseWrite {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    /// What the destination holds is outside the Protocol: someone may have changed it
    /// since the last run, and no hash of the step's inputs says so.
    fn always_runs(&self) -> bool {
        true
    }

    fn publishes(&self) -> bool {
        true
    }

    fn connection<'a>(&self, with: &'a Value) -> Option<ConnectionUse<'a>> {
        Some(ConnectionUse {
            name: with.get("connection")?.as_str()?,
            writes: true,
        })
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = DatabaseWriteConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_produces(
            format!("{}.{}", cfg.connection, cfg.into),
            AssetKind::Remote,
        );
        assets.record_reads(cfg.table, AssetKind::Table);
        Ok(assets)
    }

    fn preview_sql(&self, with: &Value, _dir: &Path) -> Result<Option<String>> {
        Ok(Some(preview_table(
            &DatabaseWriteConfig::parse(with)?.table,
        )))
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = DatabaseWriteConfig::parse(with)?;
        let Some(handed) = ctx.connection.as_ref() else {
            return Err(failed(
                NAME,
                format!(
                    "connection '{}' was not handed to the step; it runs as a step of \
                     `arc run`",
                    cfg.connection
                ),
            ));
        };
        let started = Instant::now();
        let step = Write {
            cfg: &cfg,
            handed,
            ctx,
        };
        let report = step.run().map_err(|message| {
            failed(
                NAME,
                ctx.scrubber
                    .scrub(&crate::engine::scrub_secrets(&message, &handed.scrub)),
            )
        })?;
        let into = report.into.to_string();
        let mut stderr = match (cfg.mode, report.created) {
            (_, true) => format!(
                "{NAME}: created {into} in {} with {} row(s)\n",
                cfg.connection, report.inserted
            ),
            (Mode::Replace, false) => format!(
                "{NAME}: replaced the rows of {into} in {}: {} deleted, {} inserted\n",
                cfg.connection, report.deleted, report.inserted
            ),
            (Mode::AddNew, false) => format!(
                "{NAME}: added {} row(s) to {into} in {}; {} were already there\n",
                report.inserted, cfg.connection, report.already_present
            ),
        };
        if cfg.mode == Mode::Replace && report.inserted == 0 {
            stderr.push_str(&format!(
                "{NAME}: {} had no rows, so {into} is now empty\n",
                ctx.step_name
            ));
        }
        if report.created && !cfg.existing {
            stderr.push_str(&format!(
                "{NAME}: To run this on another computer, add existing: true to step '{}'\n",
                ctx.step_name
            ));
        }
        Ok(StepOutput {
            stderr,
            stdout: None,
            report: Some(serde_json::json!({
                "connection": cfg.connection,
                "into": into,
                "created": report.created,
                "deleted": report.deleted,
                "inserted": report.inserted,
                "already_present": report.already_present,
                "added_columns": report.added_columns,
                "seconds": (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
            })),
            child_run: None,
        })
    }
}

/// Where a connection's database is, as arc remembers the tables a step made there:
/// `<type>://<host>:<port>/<database>`, or the canonical path of a file on this machine.
/// Snowflake's account is its `host` and BigQuery's project is its `database`, so
/// another account or project is another address. A PostgreSQL or MySQL connection that
/// names no port has its type's own.
pub(crate) fn address(connection: &Connection, dir: &Path) -> String {
    let kind = connection.r#type;
    if let Some(path) = connection.path.as_deref() {
        if kind.is_local_file(Some(path)) {
            return canonical(&dir.join(path)).display().to_string();
        }
        return format!("{}://{path}", kind.canonical_name());
    }
    let port = connection.port.or(match kind {
        ConnectionType::Postgres => Some(5432),
        ConnectionType::Mysql => Some(3306),
        _ => None,
    });
    format!(
        "{}://{}{}/{}",
        kind.canonical_name(),
        connection
            .host
            .as_deref()
            .unwrap_or_default()
            .to_lowercase(),
        port.map(|port| format!(":{port}")).unwrap_or_default(),
        connection.database.as_deref().unwrap_or_default()
    )
}

/// `path` with its links followed. Where the file is not there yet, the part that is
/// there is followed and the rest kept as written.
fn canonical(path: &Path) -> std::path::PathBuf {
    if let Ok(whole) = path.canonicalize() {
        return whole;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
            canonical(parent).join(name)
        }
        _ => path.to_path_buf(),
    }
}

/// A quoted identifier, as DuckDB reads one.
fn ident(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

/// Names, joined for a message.
fn list<S: AsRef<str>>(names: &[S]) -> String {
    names
        .iter()
        .map(AsRef::as_ref)
        .collect::<Vec<_>>()
        .join(", ")
}

/// What one write did.
struct Report {
    into: TableRef,
    created: bool,
    deleted: usize,
    inserted: usize,
    already_present: usize,
    added_columns: Vec<String>,
}

/// What a write will do, settled before anything is written.
struct Plan {
    /// The destination, with its schema, spelt as the database spells it.
    into: TableRef,
    /// It is not there, and the step makes it.
    create: bool,
    /// The step's columns, each with its DuckDB type, in the step's order.
    source: Vec<(String, String)>,
    /// The destination's name for each of the step's columns, in the same order.
    columns: Vec<String>,
    /// The step's columns the destination lacks, which are added to it.
    add: Vec<(String, String)>,
    /// arc remembers this step making the destination, or makes it now.
    made_here: bool,
}

struct Write<'a> {
    cfg: &'a DatabaseWriteConfig,
    handed: &'a OpConnection,
    ctx: &'a OpContext<'a>,
}

impl Write<'_> {
    /// The step's own name, as a message names it.
    fn step(&self) -> &str {
        self.ctx.step_name
    }

    fn run(&self) -> std::result::Result<Report, String> {
        let connection = &self.handed.connection;
        let name = &self.handed.name;
        if connection.read_only != Some(false) {
            return Err(format!(
                "connection '{name}' is read-only. Set read_only: false on it to let this \
                 Protocol write there"
            ));
        }
        let asked = self.cfg.destination()?;
        let Some(resolved) = crate::database::resolved_name(connection, &asked) else {
            return Err(format!(
                "connection '{name}' is a {} database, which {NAME} cannot write to: it \
                 writes to postgres, mysql, sqlite and duckdb connections",
                connection.r#type.canonical_name()
            ));
        };
        let resolved = resolved.map_err(|e| e.message)?;
        let destination = self.destination(&resolved)?;

        let conn = self.session()?;
        let source = self.source_columns(&conn)?;
        let plan = self.plan(resolved, destination, source)?;
        self.check_key(&conn, &plan)?;
        self.attach(&conn)?;
        let deadline = self.ctx.timeout.map(|limit| Instant::now() + limit);
        let report = within(&conn, deadline, || self.write(&conn, &plan))?;
        if plan.made_here {
            let made = MadeTable {
                address: address(connection, self.ctx.dir),
                table: plan.into.to_string(),
                columns: plan.source.clone(),
            };
            *self
                .handed
                .made_now
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(made);
        }
        Ok(report)
    }

    /// What the database holds at `table`, read through a read-only attach that is
    /// closed again before the write opens the database.
    fn destination(&self, table: &TableRef) -> std::result::Result<Option<Destination>, String> {
        let seconds = self
            .ctx
            .timeout
            .map_or(DESCRIBE_SECONDS, |limit| limit.as_secs().max(1));
        let attached = crate::database::open_before_write(
            &self.handed.name,
            &self.handed.connection,
            &self.handed.env,
            self.ctx.dir,
            seconds,
        )
        .map_err(|e| e.message)?;
        attached.destination(table, seconds).map_err(|e| e.message)
    }

    /// A DuckDB in memory with the Protocol's own database attached read-only and made
    /// the one a bare table name is looked for in.
    fn session(&self) -> std::result::Result<duckdb::Connection, String> {
        let config = duckdb::Config::default()
            .with("autoinstall_known_extensions", "false")
            .map_err(|e| e.to_string())?;
        let conn =
            crate::scratch_duckdb::open_in_memory_with_flags(config).map_err(|e| e.to_string())?;
        let path = self.ctx.db_path.display().to_string();
        conn.execute_batch(&format!(
            "ATTACH '{}' AS {PROTOCOL} (READ_ONLY); USE {PROTOCOL};",
            path.replace('\'', "''")
        ))
        .map_err(|e| format!("open the Protocol's database {path}: {e}"))?;
        // A time with a zone is one moment, and MySQL is handed it as a time on a clock.
        // The clock is UTC whichever computer runs the step, not that computer's own.
        // Without DuckDB's `icu` extension there is no such setting, and UTC is the only
        // clock DuckDB has.
        let _ = conn.execute_batch("SET TimeZone = 'UTC';");
        Ok(conn)
    }

    /// The columns of the step's table, each with its DuckDB type.
    fn source_columns(
        &self,
        conn: &duckdb::Connection,
    ) -> std::result::Result<Vec<(String, String)>, String> {
        let table = &self.cfg.table;
        let columns = conn
            .prepare(&format!("DESCRIBE {}", preview_table(table)))
            .and_then(|mut stmt| {
                stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<duckdb::Result<Vec<_>>>()
            })
            .map_err(|e| format!("read `{table}`: {e}"))?;
        for column in &self.cfg.key {
            if !columns
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(column))
            {
                return Err(format!(
                    "`key` names {column}, which is not a column of `{table}`"
                ));
            }
        }
        Ok(columns)
    }

    /// Settle what the write does, or refuse it. Nothing has been written.
    fn plan(
        &self,
        resolved: TableRef,
        destination: Option<Destination>,
        source: Vec<(String, String)>,
    ) -> std::result::Result<Plan, String> {
        let name = &self.handed.name;
        let step = self.step();
        let Some(destination) = destination else {
            return Ok(Plan {
                into: resolved,
                create: true,
                columns: source.iter().map(|(column, _)| column.clone()).collect(),
                source,
                add: Vec::new(),
                made_here: true,
            });
        };
        let description = &destination.description;
        let into = TableRef::new(description.schema.as_deref(), &description.name);
        if destination.is_view {
            return Err(format!(
                "{into} is a view in {name}, and {NAME} writes to a table; name a table \
                 in `into`"
            ));
        }
        // What arc remembers counts only for this table at this address: a connection
        // pointed at another database holds another table, whatever it is called.
        let made = self.handed.made.as_ref().filter(|made| {
            made.address == address(&self.handed.connection, self.ctx.dir)
                && made.table == into.to_string()
        });
        if made.is_none() && !self.cfg.existing {
            return Err(format!(
                "{into} already exists in {name}, and this Protocol did not make it. If \
                 you mean to use it, add existing: true to step '{step}'"
            ));
        }
        if !description.transactional {
            return Err(format!(
                "{into} uses MySQL's {} storage, which cannot undo a failed write",
                destination.engine.as_deref().unwrap_or("non-transactional")
            ));
        }
        if self.cfg.mode == Mode::Replace {
            let this = into.to_string();
            let pointing: BTreeSet<&str> = description
                .referenced_by
                .iter()
                .map(|key| key.from.as_str())
                .filter(|from| *from != this)
                .collect();
            if !pointing.is_empty() {
                return Err(format!(
                    "{into} cannot be replaced: {} point to its rows",
                    list(&pointing.into_iter().collect::<Vec<_>>())
                ));
            }
        }

        // A column is matched whatever its case, and written under the table's spelling.
        let theirs: BTreeMap<String, &str> = description
            .columns
            .iter()
            .map(|column| (column.name.to_lowercase(), column.name.as_str()))
            .collect();
        let ours: BTreeSet<String> = source
            .iter()
            .map(|(column, _)| column.to_lowercase())
            .collect();
        let lacking: Vec<(String, String)> = source
            .iter()
            .filter(|(column, _)| !theirs.contains_key(&column.to_lowercase()))
            .cloned()
            .collect();
        let needed: Vec<&str> = description
            .columns
            .iter()
            .filter(|column| {
                column.nullable == Some(false)
                    && !destination.fills_itself.contains(&column.name)
                    && !ours.contains(&column.name.to_lowercase())
            })
            .map(|column| column.name.as_str())
            .collect();
        let mut differs = Vec::new();
        if let Some(made) = made {
            // In a table the step made, a new column is added. Any other change is the
            // author's to make: arc never drops a table to change its shape.
            let gone: Vec<&str> = made
                .columns
                .iter()
                .filter(|(column, _)| !ours.contains(&column.to_lowercase()))
                .map(|(column, _)| column.as_str())
                .collect();
            if !gone.is_empty() {
                differs.push(format!(
                    "{step} no longer has {}, which it had when it made {into}",
                    list(&gone)
                ));
            }
            for (column, was) in &made.columns {
                if let Some((_, now)) = source
                    .iter()
                    .find(|(ours, _)| ours.eq_ignore_ascii_case(column))
                    && now != was
                {
                    differs.push(format!(
                        "{column} was {was} when {step} made {into}, and is now {now}"
                    ));
                }
            }
        } else if !lacking.is_empty() {
            let names: Vec<&str> = lacking.iter().map(|(column, _)| column.as_str()).collect();
            differs.push(format!("{step} has {}, which {into} lacks", list(&names)));
        }
        if !needed.is_empty() {
            differs.push(format!(
                "{into} needs {}, which {step} lacks",
                list(&needed)
            ));
        }
        if !differs.is_empty() {
            return Err(format!(
                "{into} does not match {step}: {}",
                differs.join("; ")
            ));
        }
        let columns = source
            .iter()
            .map(|(column, _)| {
                theirs
                    .get(&column.to_lowercase())
                    .map_or_else(|| column.clone(), |spelt| spelt.to_string())
            })
            .collect();
        Ok(Plan {
            into,
            create: false,
            columns,
            source,
            add: lacking,
            made_here: made.is_some(),
        })
    }

    /// Refuse an `add_new` whose key is empty in some row, or the same in two.
    fn check_key(
        &self,
        conn: &duckdb::Connection,
        _plan: &Plan,
    ) -> std::result::Result<(), String> {
        if self.cfg.mode != Mode::AddNew {
            return Ok(());
        }
        let step = self.step();
        let from = preview_table(&self.cfg.table);
        let key = list(&self.cfg.key);
        let keys: Vec<String> = self.cfg.key.iter().map(|column| ident(column)).collect();
        let count = |sql: String| -> std::result::Result<usize, String> {
            conn.query_row(&sql, [], |row| row.get::<_, usize>(0))
                .map_err(|e| format!("read `{}`: {e}", self.cfg.table))
        };
        let empty = count(format!(
            "SELECT count(*) FROM ({from}) WHERE {}",
            keys.iter()
                .map(|column| format!("{column} IS NULL"))
                .collect::<Vec<_>>()
                .join(" OR ")
        ))?;
        if empty > 0 {
            return Err(format!("{empty} rows of {step} have no {key}"));
        }
        let repeated = count(format!(
            "SELECT count(*) FROM (SELECT 1 FROM ({from}) GROUP BY {} HAVING count(*) > 1)",
            keys.join(", ")
        ))?;
        if repeated > 0 {
            return Err(format!(
                "{repeated} values of {key} appear more than once in {step}"
            ));
        }
        Ok(())
    }

    /// Attach the destination, as the run's own prelude for this connection attaches it.
    fn attach(&self, conn: &duckdb::Connection) -> std::result::Result<(), String> {
        let prelude = &self.handed.prelude;
        let name = &self.handed.name;
        // DuckDB runs inside arc's own process here, whose environment arc does not
        // change: a credential DuckDB would read from its environment or from a file
        // has to be there already.
        if let Some(file) = prelude.temp_files.first() {
            return Err(format!(
                "connection '{name}' hands its credential to DuckDB as a file named by \
                 {}, which {NAME} cannot do; set {} in the environment to the path of \
                 the key file",
                file.env_var, file.env_var
            ));
        }
        if let Some((variable, _)) = prelude
            .env_vars
            .iter()
            .find(|(variable, value)| std::env::var(variable).ok().as_ref() != Some(*value))
        {
            return Err(format!(
                "connection '{name}' reads {variable} from DuckDB's environment, and its \
                 value comes from a dotenv: file, which {NAME} cannot hand over; name the \
                 variable under the connection's credentials: or set it in the environment"
            ));
        }
        for statement in prelude
            .install_statements
            .iter()
            .chain(&prelude.attach_statements)
        {
            conn.execute_batch(statement)
                .map_err(|e| format!("arc could not open connection '{name}': {e}"))?;
        }
        Ok(())
    }

    /// The write itself: one transaction, rolled back whole on any failure.
    fn write(&self, conn: &duckdb::Connection, plan: &Plan) -> std::result::Result<Report, String> {
        let mysql = self.handed.connection.r#type == ConnectionType::Mysql;
        let schema = plan.into.schema.as_deref().unwrap_or_default();
        let target = format!(
            "{}.{}.{}",
            ident(&self.handed.name),
            ident(schema),
            ident(&plan.into.name)
        );
        let from = preview_table(&self.cfg.table);
        let select = plan
            .source
            .iter()
            .map(|(column, _)| ident(column))
            .collect::<Vec<_>>()
            .join(", ");
        let columns = plan
            .columns
            .iter()
            .map(|column| ident(column))
            .collect::<Vec<_>>()
            .join(", ");
        let run = |sql: &str| conn.execute(sql, []).map_err(|e| e.to_string());
        let batch = |sql: &str| conn.execute_batch(sql).map_err(|e| e.to_string());
        let rows: usize = conn
            .query_row(&format!("SELECT count(*) FROM ({from})"), [], |row| {
                row.get(0)
            })
            .map_err(|e| format!("read `{}`: {e}", self.cfg.table))?;

        // The rows an add_new inserts are worked out before the transaction opens: a
        // table is not read and written through one connection at once.
        let mut insert_from = format!("SELECT {select} FROM ({from})");
        if self.cfg.mode == Mode::AddNew && !plan.create {
            let there = self
                .cfg
                .key
                .iter()
                .map(|column| {
                    let theirs = plan
                        .source
                        .iter()
                        .position(|(ours, _)| ours.eq_ignore_ascii_case(column))
                        .map_or(column.as_str(), |at| plan.columns[at].as_str());
                    format!("t.{} = s.{}", ident(theirs), ident(column))
                })
                .collect::<Vec<_>>()
                .join(" AND ");
            // A key column the step is about to add holds nothing yet, so every row is new.
            let adds_key = self.cfg.key.iter().any(|column| {
                plan.add
                    .iter()
                    .any(|(added, _)| added.eq_ignore_ascii_case(column))
            });
            let new_rows = if adds_key {
                format!("SELECT {select} FROM ({from})")
            } else {
                format!(
                    "SELECT {select} FROM ({from}) s WHERE NOT EXISTS \
                     (SELECT 1 FROM {target} t WHERE {there})"
                )
            };
            batch(&format!(
                "CREATE OR REPLACE TEMP TABLE __arc_new_rows AS {new_rows};"
            ))?;
            insert_from = "SELECT * FROM temp.main.__arc_new_rows".to_string();
        }

        let alter = |sql: &dyn Fn(&str) -> std::result::Result<usize, String>| {
            plan.add.iter().try_for_each(|(column, ty)| {
                sql(&format!(
                    "ALTER TABLE {target} ADD COLUMN {} {ty}",
                    ident(column)
                ))
                .map(|_| ())
            })
        };
        // MySQL commits a change to a table's shape by itself, so it is made before the
        // transaction: a failure after it leaves a new, empty column and the old rows.
        if mysql {
            alter(&run)?;
        }
        batch("BEGIN TRANSACTION;")?;
        let mut created = false;
        let written = (|| {
            if plan.create {
                run(&format!(
                    "CREATE TABLE {target} AS SELECT {select} FROM ({from}) LIMIT 0"
                ))?;
                created = true;
            } else if !mysql {
                alter(&run)?;
            }
            let deleted = if self.cfg.mode == Mode::Replace && !plan.create {
                // DuckDB's MySQL extension answers a delete with no count of the rows
                // it deleted, so they are counted first, in the same transaction. MySQL
                // itself does the counting.
                let held = if mysql {
                    Some(
                        conn.query_row(&format!("SELECT count(*) FROM {target}"), [], |row| {
                            row.get::<_, usize>(0)
                        })
                        .map_err(|e| e.to_string())?,
                    )
                } else {
                    None
                };
                let deleted = run(&format!("DELETE FROM {target}"))?;
                held.unwrap_or(deleted)
            } else {
                0
            };
            let inserted = run(&format!("INSERT INTO {target} ({columns}) {insert_from}"))?;
            batch("COMMIT;")?;
            Ok::<_, String>((deleted, inserted))
        })();
        let (deleted, inserted) = match written {
            Ok(counts) => counts,
            Err(message) => {
                let _ = batch("ROLLBACK;");
                // MySQL keeps a table it was told to create, whatever follows. It was
                // not there before this step, and holds nothing, so it is taken away.
                if created && mysql {
                    let _ = batch(&format!("DROP TABLE IF EXISTS {target};"));
                }
                return Err(format!(
                    "the write to {} failed and was undone, so it holds what it held \
                     before: {message}",
                    plan.into
                ));
            }
        };
        Ok(Report {
            into: plan.into.clone(),
            created: plan.create,
            deleted,
            inserted,
            already_present: rows.saturating_sub(inserted),
            added_columns: plan.add.iter().map(|(column, _)| column.clone()).collect(),
        })
    }
}

/// Run `work` on `conn`, interrupting DuckDB at `deadline`, which rolls back what the
/// work had begun.
fn within<T>(
    conn: &duckdb::Connection,
    deadline: Option<Instant>,
    work: impl FnOnce() -> std::result::Result<T, String>,
) -> std::result::Result<T, String> {
    let Some(deadline) = deadline else {
        return work();
    };
    let handle = conn.interrupt_handle();
    let (done, wait) = mpsc::channel::<()>();
    let left = deadline.saturating_duration_since(Instant::now());
    let watcher = std::thread::spawn(move || {
        let timed_out = wait.recv_timeout(left) == Err(mpsc::RecvTimeoutError::Timeout);
        if timed_out {
            handle.interrupt();
        }
        timed_out
    });
    let result = work();
    drop(done);
    let timed_out = watcher.join().unwrap_or(false);
    result.map_err(|message| {
        if timed_out {
            format!(
                "the step's timeout of {} ran out: {message}",
                humantime(left)
            )
        } else {
            message
        }
    })
}

/// A duration as a message says it.
fn humantime(duration: Duration) -> String {
    format!("{} seconds", duration.as_secs().max(1))
}

/// What a step with this `with:` acts on, for the tests that hold the schema to it.
#[cfg(test)]
pub(crate) fn plan(with: &Value) -> Result<serde_json::Value> {
    let cfg = DatabaseWriteConfig::parse(with)?;
    Ok(serde_json::json!({
        "table": cfg.table,
        "connection": cfg.connection,
        "into": cfg.destination().expect("parse checked `into`").to_string(),
        "mode": match cfg.mode { Mode::Replace => "replace", Mode::AddNew => "add_new" },
        "key": cfg.key,
        "existing": cfg.existing,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(yaml: &str) -> Result<DatabaseWriteConfig> {
        DatabaseWriteConfig::parse(&serde_yaml::from_str(yaml).unwrap())
    }

    fn connection(yaml: &str) -> Connection {
        serde_yaml::from_str(yaml).unwrap()
    }

    #[test]
    fn a_key_goes_with_add_new_and_only_with_it() {
        let base = "table: t\nconnection: app_db\ninto: public.t\n";
        assert!(parse(&format!("{base}mode: replace\n")).is_ok());
        assert!(parse(&format!("{base}mode: add_new\nkey: [id]\n")).is_ok());
        let no_key = parse(&format!("{base}mode: add_new\n")).unwrap_err();
        assert!(no_key.to_string().contains("needs `key`"), "{no_key}");
        let stray = parse(&format!("{base}mode: replace\nkey: [id]\n")).unwrap_err();
        assert!(stray.to_string().contains("mode: add_new"), "{stray}");
        let twice = parse(&format!("{base}mode: add_new\nkey: [id, ID]\n")).unwrap_err();
        assert!(twice.to_string().contains("more than once"), "{twice}");
        let append = parse(&format!("{base}mode: append\n")).unwrap_err();
        assert!(append.to_string().contains("invalid `with:`"), "{append}");
    }

    #[test]
    fn into_is_one_table_name() {
        let with = |into: &str| {
            parse(&format!(
                "table: t\nconnection: app_db\ninto: '{into}'\nmode: replace\n"
            ))
        };
        assert!(with("orders").is_ok());
        assert!(with("sales.\"Order Items\"").is_ok());
        assert!(with("a.b.c").is_err());
        assert!(with("").is_err());
        let bad_connection = parse("table: t\nconnection: App-DB\ninto: t\nmode: replace\n");
        assert!(bad_connection.is_err());
    }

    #[test]
    fn a_connection_pointed_elsewhere_has_another_address() {
        let dir = Path::new("/work/shop");
        let postgres = |host: &str, database: &str| {
            connection(&format!(
                "type: postgres\nhost: {host}\ndatabase: {database}\n"
            ))
        };
        assert_eq!(
            address(&postgres("DB.example", "app"), dir),
            "postgres://db.example:5432/app"
        );
        assert_ne!(
            address(&postgres("db.example", "app"), dir),
            address(&postgres("db.example", "staging"), dir)
        );
        assert_ne!(
            address(&postgres("db.example", "app"), dir),
            address(&postgres("other.example", "app"), dir)
        );
        // A port written out is the same address as the type's own port left out.
        assert_eq!(
            address(
                &connection("type: mysql\nhost: h\nport: 3306\ndatabase: d\n"),
                dir
            ),
            address(&connection("type: mysql\nhost: h\ndatabase: d\n"), dir)
        );
        // BigQuery's project is its database, and Snowflake's account is its host.
        let bigquery =
            |project: &str| connection(&format!("type: bigquery\ndatabase: {project}\n"));
        assert_ne!(
            address(&bigquery("sales-prod"), dir),
            address(&bigquery("sales-test"), dir)
        );
        let snowflake =
            |account: &str| connection(&format!("type: snowflake\nhost: {account}\ndatabase: d\n"));
        assert_ne!(
            address(&snowflake("ab12345"), dir),
            address(&snowflake("cd67890"), dir)
        );
    }

    #[test]
    fn a_file_is_addressed_by_its_canonical_path() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap();
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(dir.join("data/app.sqlite"), b"").unwrap();
        let named = |path: &str| connection(&format!("type: sqlite\npath: {path}\n"));
        let plain = address(&named("data/app.sqlite"), &dir);
        assert_eq!(plain, dir.join("data/app.sqlite").display().to_string());
        assert_eq!(address(&named("data/../data/app.sqlite"), &dir), plain);
        assert_ne!(address(&named("data/other.sqlite"), &dir), plain);
        // A file that is not there yet is still addressed inside its real folder.
        assert_eq!(
            address(&named("data/new.sqlite"), &dir),
            dir.join("data/new.sqlite").display().to_string()
        );
    }
}
