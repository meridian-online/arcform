//! Checks and measures: SQL a Protocol asks of its own data. A `check:` or `measure:` step
//! names one file, read here as Protocol SQL: through the same reader as any other step, and
//! refused before a run starts unless it holds exactly one query.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::time::Duration;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::asset::AssetGraph;
use crate::asset_kind::AssetKind;
use crate::contract::{self, CheckSection, Contract, ParamEntry};
use crate::engine::{AnswerDir, Engine, LoadedExtensions, ProtocolSql};
use crate::error::{Error, Result};
use crate::manifest::{HistoryWindow, Manifest, MeasureHistory, Step};

/// How many of a failing check's rows the record keeps.
const SAMPLE_ROWS: usize = 20;

/// How many characters of a sample cell the record keeps; a longer cell is cut and ends `…`.
const SAMPLE_CELL_CHARS: usize = 200;

/// One earlier run's measure, as a check reads it from `measure_history`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct HistoryRow {
    pub(crate) run_id: String,
    pub(crate) run_at: String,
    pub(crate) name: String,
    pub(crate) value: Option<f64>,
}

/// Seconds since the Unix epoch for an ISO timestamp as a run log holds it
/// (`2026-10-01T22:54:17Z`); `None` for any other shape.
fn iso_to_epoch_secs(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    if b.len() != 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
        || b[19] != b'Z'
    {
        return None;
    }
    let num = |from: usize, to: usize| text.get(from..to)?.parse::<i64>().ok();
    let (y, m, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (hh, mm, ss) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    // Howard Hinnant's days-from-civil, the inverse of the one the run log's clock uses.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3_600 + mm * 60 + ss)
}

/// Whether two runs resolved the same parameters: the same keys, each with the same value,
/// in any order and whatever supplied them. A value redacted on either side (a secret-looking
/// key, or a dotenv value in a record restored from the published copy) matches any value,
/// since the record no longer says what it was. A key in `ignore` is left out on both sides,
/// so runs that differ only in it, or in whether they had it at all, match.
fn same_params(a: &[ParamEntry], b: &[ParamEntry], ignore: &[String]) -> bool {
    let redacted = contract::is_redaction_marker;
    let sorted = |p: &[ParamEntry]| {
        let mut v: Vec<(String, String)> = p
            .iter()
            .filter(|e| !ignore.contains(&e.key))
            .map(|e| (e.key.clone(), e.value.clone()))
            .collect();
        v.sort();
        v
    };
    let (a, b) = (sorted(a), sorted(b));
    a.len() == b.len()
        && a.iter()
            .zip(&b)
            .all(|((ka, va), (kb, vb))| ka == kb && (va == vb || redacted(va) || redacted(vb)))
}

/// Earlier runs' measures, for `measure_history`: every record in `runs_dir` that reads as
/// a contract, is not `current_run_id`, succeeded, has a `started_at` and ran with
/// `current_params` (apart from the parameters `history.ignore_params` names) on no target.
/// Each step's `measure` section becomes rows stamped with the run's
/// `started_at`. `Runs(n)` keeps the `n` newest runs that measured anything, `Since(d)` those
/// started at or after `now - d`. Oldest run first, steps in record order. A record that is
/// unreadable or written before measures existed contributes nothing and is not an error.
#[cfg(test)]
pub(crate) fn load_history(
    runs_dir: &Path,
    current_run_id: &str,
    current_params: &[ParamEntry],
    history: &MeasureHistory,
    now: std::time::SystemTime,
) -> Vec<HistoryRow> {
    load_target_history(runs_dir, current_run_id, current_params, None, history, now)
}

/// [`load_history`] for a run on `current_target`: only runs on the same target count, so
/// a staging run's measures never become a production check's history.
pub(crate) fn load_target_history(
    runs_dir: &Path,
    current_run_id: &str,
    current_params: &[ParamEntry],
    current_target: Option<&str>,
    history: &MeasureHistory,
    now: std::time::SystemTime,
) -> Vec<HistoryRow> {
    let mut runs: Vec<(String, String, Vec<HistoryRow>)> = Vec::new();
    for path in contract::contracts_by_age(runs_dir) {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(record) = serde_json::from_str::<Contract>(&text) else {
            continue;
        };
        let run = &record.run;
        let Some(started_at) = run.started_at.clone() else {
            continue;
        };
        if run.run_id == current_run_id
            || run.outcome != "success"
            || run.target.as_deref() != current_target
            || !same_params(&run.params, current_params, &history.ignore_params)
        {
            continue;
        }
        let rows: Vec<HistoryRow> = record
            .steps
            .iter()
            .filter_map(|step| step.measure.as_ref())
            .flat_map(|section| section.values.iter())
            .map(|(name, value)| HistoryRow {
                run_id: run.run_id.clone(),
                run_at: started_at.clone(),
                name: name.clone(),
                value: *value,
            })
            .collect();
        if !rows.is_empty() {
            runs.push((started_at, run.run_id.clone(), rows));
        }
    }
    runs.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    match history.window {
        HistoryWindow::Runs(n) => {
            let drop = runs.len().saturating_sub(n as usize);
            runs.drain(..drop);
        }
        HistoryWindow::Since(span) => {
            let now = now
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            let cutoff = now - span.as_secs() as i64;
            runs.retain(|(started, _, _)| iso_to_epoch_secs(started).is_some_and(|t| t >= cutoff));
        }
    }
    runs.into_iter().flat_map(|(_, _, rows)| rows).collect()
}

/// The variable `arc test` sets to a CSV of earlier runs' measures. When it is set, a run
/// reads `measure_history` from that file in place of its run logs. It is `arc test`'s
/// own, so a test can show a comparison check failing without earlier runs.
pub(crate) const MEASURE_HISTORY_ENV: &str = "ARC_TEST_MEASURE_HISTORY";

/// The variable `arc test` sets to a file in its copy of the Protocol. When it is set, a
/// failing `arc` writes its error's text there as well as after `error: ` on standard
/// error, so `arc test` reads arc's own error whole, not a line of a step's output that
/// happens to start the same way. It is `arc test`'s own, as [`MEASURE_HISTORY_ENV`] is.
pub(crate) const ERROR_FILE_ENV: &str = "ARC_TEST_ERROR_FILE";

/// JSON map of assets created by steps removed from conditional blocks in an `arc test` or
/// `arc lake check` copy (replaced by fixtures or served files), so
/// [`refuse_conditional_check_reads_outer`] still counts those placed assets as made by the
/// block after validating the original Protocol.
pub(crate) const BLOCK_ASSETS_FILE_ENV: &str = "ARC_TEST_BLOCK_ASSETS_FILE";

/// Earlier runs' measures from a CSV with the header `run_id,run_at,name,value`, read with
/// the linked library, every row taken as given and in file order: no window and no
/// parameter filter. An empty `value` is SQL `NULL`.
pub(crate) fn history_from_csv(path: &Path) -> Result<Vec<HistoryRow>> {
    let refuse = |reason: String| Error::MeasureHistoryFile {
        var: MEASURE_HISTORY_ENV,
        path: path.to_path_buf(),
        reason,
    };
    let conn = crate::scratch_duckdb::open_in_memory().map_err(|e| refuse(e.to_string()))?;
    let literal = path.to_string_lossy().replace('\'', "''");
    let sql = format!(
        "SELECT run_id, run_at, name, value FROM read_csv('{literal}', columns = \
         {{run_id: 'VARCHAR', run_at: 'VARCHAR', name: 'VARCHAR', value: 'DOUBLE'}}, \
         header = true)"
    );
    let mut statement = conn.prepare(&sql).map_err(|e| refuse(e.to_string()))?;
    let rows = statement
        .query_map([], |r| {
            Ok(HistoryRow {
                run_id: r.get(0)?,
                run_at: r.get(1)?,
                name: r.get(2)?,
                value: r.get(3)?,
            })
        })
        .map_err(|e| refuse(e.to_string()))?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| refuse(e.to_string()))
}

/// What a check's query runs with: the step's DuckDB, database, parameters and timeout, and
/// the measures it may compare.
pub(crate) struct QueryContext<'a> {
    pub(crate) engine: &'a dyn Engine,
    pub(crate) db_path: &'a Path,
    pub(crate) env: &'a HashMap<String, String>,
    pub(crate) timeout: Option<Duration>,
    pub(crate) source: &'a ProtocolSql,
    pub(crate) loaded: &'a mut LoadedExtensions,
    /// This run's measures so far, one per name, as `measures` holds them.
    pub(crate) measures: &'a IndexMap<String, Option<f64>>,
    /// Earlier runs' measures, as `measure_history` holds them.
    pub(crate) history: &'a [HistoryRow],
    /// The connection prelude the query's DuckDB process runs first, and what it needs.
    pub(crate) extra: crate::engine::SqlExecutionExtra<'a>,
}

/// A check or measure step's one query, as written, and how many lines of its file come
/// before the line it starts on.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StepQuery {
    pub(crate) sql: String,
    pub(crate) lines_before: usize,
}

/// What the wrapper writes to `answer.json` for a check.
#[derive(Deserialize)]
struct Answer {
    rows_returned: u64,
    columns: Vec<String>,
    sample: Vec<Vec<Option<String>>>,
}

/// `path` as a SQL string literal.
fn sql_path(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "''"))
}

/// A check or measure step's query as it runs: the query, and for one on a connection the
/// SQL run just before and just after the statement that keeps its rows.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CheckQuery {
    pub(crate) query: StepQuery,
    /// Empty, or `USE "<connection>";` for a connection DuckDB runs itself.
    pub(crate) before: String,
    /// Empty, or `USE "<the Protocol's database>";` to give the session its default back.
    pub(crate) after: String,
}

/// The SQL that runs `query`: `measures` and `measure_history` stood up as temporary
/// tables, the query's rows kept in a third, `__arc_rows`, and `answer`, a `SELECT` over
/// that third, written to `answer.json` in `dir`. A query on no connection, as the tests
/// write one.
#[cfg(test)]
fn wrapper(dir: &Path, query: &StepQuery, answer: &str) -> String {
    wrapper_around(dir, query, "", "", answer, true)
}

/// [`wrapper`], with `before` run just before the statement that keeps the query's rows and
/// `after` just after it. A failing query stops the process there, so nothing else runs in
/// a session `after` has not restored. When `include_reserved` is false (a condition in a
/// Protocol with no checks or measures), arc's temporary `measures` and `measure_history`
/// tables are omitted so they never shadow a Protocol's own table of that name.
fn wrapper_around(
    dir: &Path,
    query: &StepQuery,
    before: &str,
    after: &str,
    answer: &str,
    include_reserved: bool,
) -> String {
    let answer_file = sql_path(&dir.join("answer.json"));
    // DuckDB's `LINE n` counts from the start of the statement, so the query sits as many
    // lines below the `CREATE` as it sits below the top of its file, and `LINE n` is the
    // file's own line n. The `;` stays on a line of its own after any trailing `--` comment.
    let lines_before = "\n".repeat(query.lines_before);
    let sql = &query.sql;
    let reserved = if include_reserved {
        let measures = sql_path(&dir.join("measures.json"));
        let history = sql_path(&dir.join("history.json"));
        format!(
            "CREATE TEMP TABLE measures AS\n  \
             SELECT * FROM read_json({measures}, columns = {{name: 'VARCHAR', value: 'DOUBLE'}});\n\
             CREATE TEMP TABLE measure_history AS\n  \
             SELECT * FROM read_json({history},\n    \
             columns = {{run_id: 'VARCHAR', run_at: 'TIMESTAMP', name: 'VARCHAR', value: 'DOUBLE'}});\n"
        )
    } else {
        String::new()
    };
    format!(
        "{reserved}{before}CREATE TEMP TABLE __arc_rows AS {lines_before}{sql}\n\
         ;\n\
         {after}COPY ({answer}) TO {answer_file} (FORMAT json);\n",
        before = line(before),
        after = line(after),
    )
}

/// `sql` on a line of its own, or nothing when it is empty.
fn line(sql: &str) -> String {
    if sql.is_empty() {
        String::new()
    } else {
        format!("{sql}\n")
    }
}

/// A check's answer: the count, the column names and the first rows, each cell as text.
fn check_answer() -> String {
    // One character past the cap, so arc can tell a cell it must mark as cut.
    let cut = SAMPLE_CELL_CHARS + 1;
    // `[*COLUMNS(*)]` packs a row into a list only once every column is one type, so the
    // inner query casts them first; DuckDB 2.0 expands `[COLUMNS(*)::VARCHAR]` into one
    // single-element list per column instead. Cells are cut in SQL, so a huge value is never
    // written out whole.
    format!(
        "SELECT\n  \
         (SELECT count(*) FROM __arc_rows) AS rows_returned,\n  \
         (SELECT list(column_name) FROM (DESCRIBE __arc_rows)) AS columns,\n  \
         (SELECT coalesce(list(r), []) FROM (SELECT [*COLUMNS(*)] AS r FROM \
         (SELECT left(COLUMNS(*)::VARCHAR, {cut}) FROM __arc_rows LIMIT {SAMPLE_ROWS}))) AS sample\n"
    )
}

/// A measure's answer: the count, each column's name and type, and the first row's values
/// cast to `DOUBLE` and written as text, so an infinity or a NaN reaches arc to be refused
/// rather than breaking the JSON. A column that is not a number casts to `NULL`; arc refuses
/// it by its type.
const MEASURE_ANSWER: &str = "SELECT\n  \
     (SELECT count(*) FROM __arc_rows) AS rows_returned,\n  \
     (SELECT list({'name': column_name, 'type': column_type}) FROM (DESCRIBE __arc_rows)) AS columns,\n  \
     (SELECT coalesce(list(r), []) FROM (SELECT [*COLUMNS(*)] AS r FROM \
     (SELECT TRY_CAST(COLUMNS(*) AS DOUBLE)::VARCHAR FROM __arc_rows LIMIT 1))) AS first\n";

/// What the wrapper writes to `answer.json` for a measure.
#[derive(Deserialize)]
struct MeasureAnswer {
    rows_returned: u64,
    columns: Vec<MeasureColumn>,
    first: Vec<Vec<Option<String>>>,
}

#[derive(Deserialize)]
struct MeasureColumn {
    name: String,
    #[serde(rename = "type")]
    kind: String,
}

/// True for a DuckDB column type a measure may return: an integer of any width, signed or
/// not, a `FLOAT`, a `DOUBLE` or a `DECIMAL`.
fn is_numeric_type(kind: &str) -> bool {
    const NUMERIC: [&str; 12] = [
        "TINYINT",
        "SMALLINT",
        "INTEGER",
        "BIGINT",
        "HUGEINT",
        "UTINYINT",
        "USMALLINT",
        "UINTEGER",
        "UBIGINT",
        "UHUGEINT",
        "FLOAT",
        "DOUBLE",
    ];
    NUMERIC.contains(&kind) || (kind.starts_with("DECIMAL(") && kind.ends_with(')'))
}

/// `cell` cut to [`SAMPLE_CELL_CHARS`] characters, ending `…` when it was longer.
fn truncate_cell(cell: String) -> String {
    match cell.char_indices().nth(SAMPLE_CELL_CHARS) {
        Some((at, _)) => format!("{}…", &cell[..at]),
        None => cell,
    }
}

/// The error that fails `step` for `why`, named as the step, not arc's wrapper.
fn step_failed(step: &Step, why: impl Into<String>) -> Error {
    Error::StepExecution {
        step: step.name.clone(),
        source: std::io::Error::other(why.into()),
    }
}

/// Run `query` for `step` inside the wrapper, with `answer` as its final `SELECT`, and give
/// back the text of `answer.json`.
fn run_wrapped(
    step: &Step,
    query: &CheckQuery,
    ctx: &mut QueryContext,
    answer: &str,
    include_reserved: bool,
) -> Result<String> {
    let failed = |source: std::io::Error| Error::StepExecution {
        step: step.name.clone(),
        source,
    };
    let answer_dir = AnswerDir::new().ok_or_else(|| {
        step_failed(
            step,
            format!(
                "arc could not make a temporary directory for {}'s answer",
                what_step(step)
            ),
        )
    })?;
    let dir = answer_dir.path();
    let write = |file: &str, text: String| std::fs::write(dir.join(file), text).map_err(failed);
    if include_reserved {
        let measures: Vec<serde_json::Value> = ctx
            .measures
            .iter()
            .map(|(name, value)| serde_json::json!({ "name": name, "value": value }))
            .collect();
        write(
            "measures.json",
            serde_json::Value::from(measures).to_string(),
        )?;
        write(
            "history.json",
            serde_json::to_string(ctx.history).map_err(|e| failed(std::io::Error::other(e)))?,
        )?;
    }
    write(
        "wrapper.sql",
        wrapper_around(
            dir,
            &query.query,
            &query.before,
            &query.after,
            answer,
            include_reserved,
        ),
    )?;
    let mut answer = None;
    let result = ctx
        .engine
        .execute_sql(
            ctx.db_path,
            &dir.join("wrapper.sql"),
            ctx.env,
            ctx.timeout,
            &mut answer,
            ctx.extra,
        )
        .map_err(|e| match e {
            // The engine names the file it ran, which is arc's wrapper, not the check.
            Error::StepFailed { code, stderr, .. } => Error::StepFailed {
                step: step.name.clone(),
                code,
                stderr,
            },
            Error::StepTimeout { .. } => Error::StepTimeout {
                step: step.name.clone(),
            },
            Error::StepExecution { source, .. } => failed(source),
            other => other,
        });
    ctx.loaded.record_result(ctx.source, &result, answer);
    result?;
    std::fs::read_to_string(dir.join("answer.json")).map_err(failed)
}

/// Run the check `step`, whose one query is `query`, and say what it found. An error is a
/// query that did not run; a query that returned rows is a section with `success` false.
pub(crate) fn run_check(
    step: &Step,
    query: &CheckQuery,
    ctx: &mut QueryContext,
) -> Result<CheckSection> {
    let text = run_wrapped(step, query, ctx, &check_answer(), true)?;
    let answer: Answer = serde_json::from_str(text.trim())
        .map_err(|e| step_failed(step, format!("arc could not read the check's answer: {e}")))?;
    Ok(CheckSection {
        name: step.name.clone(),
        risk: step.risk.clone().unwrap_or_default(),
        severity: step.severity_or_default().as_str().to_string(),
        success: answer.rows_returned == 0,
        rows_returned: answer.rows_returned,
        sample: answer
            .sample
            .into_iter()
            .map(|row| row.into_iter().map(|c| c.map(truncate_cell)).collect())
            .collect(),
        sample_columns: answer.columns,
        error: None,
        item: None,
    })
}

/// What a block's condition answer reads from `answer.json`: row count, columns and the
/// first row's values as text (cut just past [`SAMPLE_CELL_CHARS`] so a large value never
/// blows up an error message).
const CONDITION_ANSWER: &str = "SELECT\n  \
     (SELECT count(*) FROM __arc_rows) AS rows_returned,\n  \
     (SELECT list({'name': column_name, 'type': column_type}) FROM (DESCRIBE __arc_rows)) AS columns,\n  \
     (SELECT coalesce(list(r), []) FROM (SELECT [*COLUMNS(*)] AS r FROM \
     (SELECT left(COLUMNS(*)::VARCHAR, 201) FROM __arc_rows LIMIT 1))) AS first\n";

/// The text of the yes-or-no question `step` asks, a block's `only_if` or a wait's `query`,
/// when it asks one.
pub(crate) fn question(step: &Step) -> Option<&str> {
    let wait = step.wait.as_ref().and_then(|w| w.r#for.query.as_deref());
    step.only_if.as_deref().or(wait)
}

/// Who asks `step`'s question, and the setting that holds it, as a refusal names them.
fn asker(step: &Step) -> (String, &'static str) {
    if step.wait.is_some() {
        (format!("step '{}'", step.name), "wait's query")
    } else {
        (format!("block '{}'", step.name), "only_if")
    }
}

/// Run the question `block` asks, its `only_if` condition or a wait's `query`, whose one
/// query is `query`, and return its boolean answer. An answer other than one row of one
/// non-null BOOLEAN fails the block or wait with [`Error::BlockFailed`] (exit 1), never
/// taken as yes or no.
pub(crate) fn run_condition(
    block: &Step,
    query: &CheckQuery,
    ctx: &mut QueryContext,
    include_reserved: bool,
) -> Result<bool> {
    let text = run_wrapped(block, query, ctx, CONDITION_ANSWER, include_reserved)?;
    let answer: MeasureAnswer = serde_json::from_str(text.trim()).map_err(|e| {
        step_failed(
            block,
            format!("arc could not read {}'s answer: {e}", what_step(block)),
        )
    })?;
    condition_value(block, answer)
}

/// Interpret a condition's answer as a single boolean, or fail with a clear refusal naming
/// the block and what the query gave.
fn condition_value(block: &Step, answer: MeasureAnswer) -> Result<bool> {
    let refuse = |why: String| {
        let (who, setting) = asker(block);
        Err(Error::BlockFailed {
            step: block.name.clone(),
            reason: format!("{who}: {setting} must answer yes or no in one row; {why}"),
        })
    };
    if answer.rows_returned == 0 {
        return refuse("it gave no row".to_string());
    }
    if answer.rows_returned > 1 {
        return refuse(format!("it gave {} rows", answer.rows_returned));
    }
    if answer.columns.len() != 1 {
        return refuse(format!("it gave {} columns", answer.columns.len()));
    }
    let cell = answer
        .first
        .into_iter()
        .next()
        .and_then(|row| row.into_iter().next())
        .flatten();
    let Some(raw) = cell else {
        return refuse("it gave an empty value".to_string());
    };
    if answer.columns[0].kind == "BOOLEAN" {
        match raw.as_str() {
            "true" => return Ok(true),
            "false" => return Ok(false),
            _ => {}
        }
    }
    refuse(format!("it gave {}", truncate_cell(raw)))
}

/// Read and validate the question `block` asks, its `only_if` or a wait's `query`, as one
/// read-only SQL query.
pub(crate) fn condition_query(manifest: &Manifest, block: &Step) -> Result<CheckQuery> {
    let sql = question(block).unwrap_or_default();
    let catalog = crate::connection::connection_catalog(manifest);
    let read = if crate::connection::engine_is_runnable(&manifest.engine) {
        crate::introspect::read_sql_with_connections(sql, "duckdb", None, &catalog)
    } else {
        crate::introspect::read_sql_for_engine(sql, &manifest.engine)
    };
    let (start, end) = check_condition_shape(block, &read)?;
    Ok(CheckQuery {
        query: query_at(sql, start, end),
        before: String::new(),
        after: String::new(),
    })
}

fn check_condition_shape(
    block: &Step,
    read: &crate::introspect::StepSql,
) -> Result<(usize, usize)> {
    let refuse = |why: String| {
        let (who, setting) = asker(block);
        Err(Error::ManifestValidation(format!(
            "{who}: {setting} {why}; {setting} holds exactly one query"
        )))
    };
    let count = read.statements.len();
    if count != 1 {
        return refuse(format!("holds {count} statements"));
    }
    if !read.is_query[0] {
        return refuse("holds a statement that is not a query".to_string());
    }
    let Some((start, end)) = read.byte_ranges[0] else {
        return refuse("holds a statement arc cannot place in the query".to_string());
    };
    Ok((start, end))
}

/// Run the measure `step`, whose one query is `query`, and give its values, each named
/// `<step>.<column>`, in the query's column order. Refused, failing the step, unless the
/// query returns exactly one row whose every column is a number with a name free of `.`.
pub(crate) fn run_measure(
    step: &Step,
    query: &CheckQuery,
    ctx: &mut QueryContext,
) -> Result<IndexMap<String, Option<f64>>> {
    let text = run_wrapped(step, query, ctx, MEASURE_ANSWER, true)?;
    let answer: MeasureAnswer = serde_json::from_str(text.trim()).map_err(|e| {
        step_failed(
            step,
            format!("arc could not read the measure's answer: {e}"),
        )
    })?;
    measure_values(step, answer)
}

/// The values of a measure's answer, or the refusal that fails `step`.
fn measure_values(step: &Step, answer: MeasureAnswer) -> Result<IndexMap<String, Option<f64>>> {
    let refuse = |why: String| Err(step_failed(step, why));
    if answer.rows_returned != 1 {
        return refuse(format!(
            "the measure returned {} rows; a measure query returns exactly one row",
            answer.rows_returned
        ));
    }
    let row = answer.first.into_iter().next().unwrap_or_default();
    let mut values = IndexMap::new();
    for (at, column) in answer.columns.iter().enumerate() {
        let name = &column.name;
        if name.contains('.') {
            return refuse(format!(
                "measure column '{name}' has a '.' in its name; rename it, as each measure is \
                 named <step>.<column>"
            ));
        }
        if !is_numeric_type(&column.kind) {
            return refuse(format!(
                "measure column '{name}' is {}; every column of a measure query is numeric \
                 (an integer, FLOAT, DOUBLE or DECIMAL), so cast it or leave it out",
                column.kind
            ));
        }
        let value = match row.get(at).cloned().flatten() {
            None => None,
            Some(cell) => match cell.parse::<f64>() {
                Ok(v) if v.is_finite() => Some(v),
                _ => {
                    return refuse(format!(
                        "measure column '{name}' is {cell}, which is not a finite number; \
                         a measure is a finite number or NULL"
                    ));
                }
            },
        };
        values.insert(format!("{}.{name}", step.name), value);
    }
    Ok(values)
}

/// `table:<t>.row_count` and `table:<t>.bytes` for each of `tables`, read from the database
/// at `db_path` with the linked library, read-only, once the step that made them has exited.
/// A table arc cannot measure (not a simple identifier, a view, gone) is left out, as is
/// every table when the database cannot be opened.
pub(crate) fn measure_tables(db_path: &Path, tables: &[String]) -> IndexMap<String, Option<f64>> {
    let mut values = IndexMap::new();
    if tables.is_empty() || !db_path.is_file() {
        return values;
    }
    let Ok(config) = duckdb::Config::default()
        .access_mode(duckdb::AccessMode::ReadOnly)
        .and_then(|c| c.with("autoinstall_known_extensions", "false"))
    else {
        return values;
    };
    let Ok(conn) = crate::scratch_duckdb::open_with_flags(db_path, config) else {
        return values;
    };
    for table in tables {
        if !crate::contract::is_simple_ident(table) {
            continue;
        }
        // `pragma_storage_info` refuses a view, so a view is left out. The name is quoted,
        // so a table called `order` or `group` is read as a table, not a keyword.
        let ident = crate::contract::quote_ident(table);
        let sql = format!(
            "SELECT (SELECT count(*) FROM {ident}),\n  {}",
            crate::contract::table_bytes_sql(&ident)
        );
        let Ok((rows, bytes)) = conn.query_row(&sql, [], |r| {
            Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?))
        }) else {
            continue;
        };
        values.insert(format!("table:{table}.row_count"), rows.map(|n| n as f64));
        values.insert(format!("table:{table}.bytes"), bytes.map(|n| n as f64));
    }
    values
}

/// The tables `step` produces, as the asset graph has them, in name order.
pub(crate) fn produced_tables(graph: &AssetGraph, step: &Step) -> Vec<String> {
    graph
        .steps
        .get(&step.name)
        .map(|assets| {
            assets
                .produces
                .iter()
                .filter(|t| assets.declared_kind.get(*t) == Some(&AssetKind::Table))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// The section of a check step whose query did not run: failed, with no rows and `why`.
pub(crate) fn not_run(step: &Step, why: &Error) -> CheckSection {
    CheckSection {
        name: step.name.clone(),
        risk: step.risk.clone().unwrap_or_default(),
        severity: step.severity_or_default().as_str().to_string(),
        success: false,
        rows_returned: 0,
        sample: Vec::new(),
        sample_columns: Vec::new(),
        error: Some(why.to_string()),
        item: None,
    }
}

/// The tables arc keeps for a run's checks and measures. A step may read them and none may
/// make them, so a check on them has nothing in the asset graph to depend on.
const RESERVED_TABLES: [&str; 2] = ["measures", "measure_history"];

/// True when `name` is one of arc's own check and measure tables, in any case.
pub(crate) fn is_reserved_table(name: &str) -> bool {
    RESERVED_TABLES
        .iter()
        .any(|reserved| name.eq_ignore_ascii_case(reserved))
}

/// Whether `text`, lowercased SQL, names a measure `step` takes, at the start of a SQL
/// string literal: `'<step>.<column>'` for a measure step, or arc's own `'table:<table>.`
/// of a table `step` produces.
pub(crate) fn names_a_measure(step: &Step, graph: &AssetGraph, text: &str) -> bool {
    if step.is_measure() {
        return text.contains(&format!("'{}.", step.name.to_lowercase()));
    }
    graph.steps.get(&step.name).is_some_and(|assets| {
        let mut made = assets.produces.iter();
        made.any(|table| text.contains(&format!("'table:{table}.")))
    })
}

/// What a step's file is called in a refusal.
fn what(step: &Step) -> &'static str {
    if step.is_measure() {
        "a measure file"
    } else {
        "a check file"
    }
}

/// What a step is called in a message about its query.
fn what_step(step: &Step) -> &'static str {
    if step.is_block() {
        "the condition"
    } else if step.wait.is_some() {
        "the wait"
    } else if step.is_measure() {
        "the measure"
    } else {
        "the check"
    }
}

/// Refuse a Protocol whose check or measure files are not one query each, and one in which a
/// step produces a table arc keeps for itself. Nothing has run when this answers.
#[cfg(test)]
pub(crate) fn refuse_check_shapes(
    manifest: &Manifest,
    dir: &Path,
    graph: &AssetGraph,
) -> Result<()> {
    refuse_check_shapes_with_sql(manifest, dir, graph, None, None)
}

/// [`refuse_check_shapes`], reusing pre-parsed `StepSql` readings when already built.
pub(crate) fn refuse_check_shapes_with_sql(
    manifest: &Manifest,
    dir: &Path,
    graph: &AssetGraph,
    sql_steps: Option<&BTreeMap<String, crate::introspect::StepSql>>,
    condition_sqls: Option<&BTreeMap<String, crate::introspect::StepSql>>,
) -> Result<()> {
    // A Protocol with no check or measure may keep any table it likes, `measures` included.
    let has_checks = manifest
        .leaves()
        .into_iter()
        .any(|s| s.is_check() || s.is_measure());
    for step in manifest.leaves() {
        if has_checks
            && let Some(assets) = graph.steps.get(&step.name)
            && let Some(reserved) = assets.produces.iter().find(|t| is_reserved_table(t))
        {
            return Err(Error::ManifestValidation(format!(
                "step '{}' produces '{reserved}', which arc reserves for checks and measures; \
                 name the table something else",
                step.name
            )));
        }
        if !(step.is_check() || step.is_measure()) {
            continue;
        }
        let Some(file) = step.sql_file() else {
            continue;
        };
        if let Some(read) = sql_steps.and_then(|steps| steps.get(&step.name)) {
            check_sql_shape(step, file, read)?;
        } else if dir.join(file).exists() {
            // A file that is not there is the run's own refusal, as for any SQL step.
            read_check_query(dir, manifest, step)?;
        }
    }
    for block in manifest.blocks() {
        if block.only_if.is_some() {
            if let Some(read) = condition_sqls.and_then(|map| map.get(&block.name)) {
                check_condition_shape(block, read)?;
            } else {
                condition_query(manifest, block)?;
            }
        }
    }
    for step in manifest.leaves() {
        // A query that holds a `{{column}}` isn't SQL yet; `refuse_unbuilt` says what to write.
        if step.wait.as_ref().is_some_and(|w| w.r#for.query.is_some())
            && crate::block::column_in_wait_query(manifest, step).is_none()
        {
            condition_query(manifest, step)?;
        }
    }
    Ok(())
}

/// Placed conditional-block assets passed via [`BLOCK_ASSETS_FILE_ENV`].
#[derive(Default)]
pub(crate) struct PlacedBlockAssets {
    pub(crate) blocks: std::collections::BTreeMap<String, crate::asset::StepAssets>,
    pub(crate) drive_skips: bool,
}

/// Read placed block assets written by `arc test` or `arc lake check` from
/// [`BLOCK_ASSETS_FILE_ENV`], returning an empty map for an ordinary `arc run`.
pub(crate) fn placed_block_assets_from_env() -> Result<PlacedBlockAssets> {
    #[derive(Deserialize)]
    struct WirePlacedBlockEntry {
        #[serde(default)]
        creates: Vec<(String, String)>,
        #[serde(default)]
        through_creates: Vec<String>,
    }

    #[derive(Deserialize)]
    struct WirePlacedBlockAssets {
        blocks: std::collections::BTreeMap<String, WirePlacedBlockEntry>,
        #[serde(default)]
        drive_skips: bool,
    }

    let Some(path) = std::env::var_os(BLOCK_ASSETS_FILE_ENV) else {
        return Ok(PlacedBlockAssets::default());
    };
    if path.is_empty() {
        return Ok(PlacedBlockAssets::default());
    }
    let path = std::path::PathBuf::from(path);
    let text = std::fs::read_to_string(&path).map_err(|e| {
        Error::ManifestValidation(format!(
            "could not read {BLOCK_ASSETS_FILE_ENV} ({}): {e}",
            path.display()
        ))
    })?;
    let wire: WirePlacedBlockAssets = serde_json::from_str(&text).map_err(|e| {
        Error::ManifestValidation(format!(
            "could not parse {BLOCK_ASSETS_FILE_ENV} ({}): {e}",
            path.display()
        ))
    })?;
    let mut blocks = std::collections::BTreeMap::new();
    for (block, entry) in wire.blocks {
        let mut sa = crate::asset::StepAssets::default();
        for (name, kind_str) in entry.creates {
            let kind = match kind_str.as_str() {
                "file" => AssetKind::File,
                "directory" => AssetKind::Directory,
                "pattern" => AssetKind::Pattern,
                "remote" => AssetKind::Remote,
                _ => AssetKind::Table,
            };
            sa.record_created(&name, kind);
        }
        sa.through_creates.extend(entry.through_creates);
        blocks.insert(block, sa);
    }
    Ok(PlacedBlockAssets {
        blocks,
        drive_skips: wire.drive_skips,
    })
}

/// Refuse a `check:` step inside a conditional block when it reads an asset or measure that
/// the block itself does not create or take before the check: otherwise the block's
/// condition would decide whether an outside table, file or measure is tested.
pub(crate) fn refuse_conditional_check_reads_outer(
    manifest: &Manifest,
    dir: &Path,
    graph: &AssetGraph,
) -> Result<()> {
    let placed = placed_block_assets_from_env()?;
    let connections = crate::connection::connection_catalog(manifest);
    let leaves = manifest.leaves();
    let all_measures: Vec<&Step> = leaves.iter().copied().filter(|s| s.is_measure()).collect();
    for block in manifest.blocks() {
        if block.only_if.is_none() {
            continue;
        }
        let inner = block.steps.as_deref().unwrap_or_default();
        let mut earlier_steps: Vec<&crate::asset::StepAssets> = Vec::new();
        let mut earlier_non_sql_steps: Vec<&crate::asset::StepAssets> = Vec::new();
        let mut earlier_sql_steps: Vec<&Step> = Vec::new();
        let mut earlier_measures: BTreeSet<&str> = BTreeSet::new();
        if let Some(sa) = placed.blocks.get(&block.name) {
            earlier_steps.push(sa);
            earlier_non_sql_steps.push(sa);
        }
        for step in inner {
            if step.is_check() {
                let check_assets = graph.steps.get(&step.name);
                if let Some(check_assets) = check_assets {
                    // Read the check's SQL once with schema qualifiers kept so we can
                    // match an operator's `schema.table` (both inside this block and
                    // outside it) only when the SQL actually names it.
                    let whole_table_reads: Option<BTreeSet<String>> = check_assets
                        .reads
                        .iter()
                        .any(|asset| {
                            check_assets
                                .declared_kind
                                .get(asset)
                                .copied()
                                .unwrap_or(AssetKind::Table)
                                == AssetKind::Table
                        })
                        .then(|| {
                            step.sql_file()
                                .and_then(|f| std::fs::read_to_string(dir.join(f)).ok())
                                .map(|sql| {
                                    crate::introspect::read_sql_whole_table_reads(
                                        &sql,
                                        &connections,
                                    )
                                })
                        })
                        .flatten();
                    for asset in &check_assets.reads {
                        let read_kind = check_assets
                            .declared_kind
                            .get(asset)
                            .copied()
                            .unwrap_or(AssetKind::Table);
                        if let Some(conn_tables) = check_assets.through_reads.get(asset) {
                            let file_made = earlier_steps
                                .iter()
                                .any(|sa| sa.creates_or_contains(asset, read_kind));
                            if !file_made {
                                for table in conn_tables {
                                    let table_made = earlier_steps
                                        .iter()
                                        .any(|sa| sa.through_creates.contains(table));
                                    if !table_made {
                                        return Err(Error::ManifestValidation(format!(
                                            "check '{}' reads '{table}', which block '{}' doesn't make, \
                                             so the block's condition would decide whether it is tested: \
                                             move the check after the block",
                                            step.name, block.name
                                        )));
                                    }
                                }
                            }
                            continue;
                        }
                        let exact_made_in_block = earlier_steps
                            .iter()
                            .any(|sa| sa.creates_or_contains(asset, read_kind));
                        let matching_whole: Vec<&str> = if read_kind == AssetKind::Table {
                            whole_table_reads
                                .as_ref()
                                .map(|whole| {
                                    whole
                                        .iter()
                                        .filter(|name| {
                                            *name == asset
                                                || name
                                                    .split_once('.')
                                                    .is_some_and(|(_, bare)| bare == asset.as_str())
                                        })
                                        .map(String::as_str)
                                        .collect()
                                })
                                .unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        let qualified_names: Vec<&str> = matching_whole
                            .iter()
                            .copied()
                            .filter(|name| *name != asset.as_str())
                            .collect();
                        let earlier_whole_creates: BTreeSet<String> = if qualified_names.is_empty()
                        {
                            BTreeSet::new()
                        } else {
                            earlier_sql_steps
                                .iter()
                                .filter_map(|prior| prior.sql_file())
                                .filter_map(|f| std::fs::read_to_string(dir.join(f)).ok())
                                .flat_map(|sql| {
                                    crate::introspect::read_sql_whole_table_creates(
                                        &sql,
                                        &connections,
                                    )
                                })
                                .collect()
                        };
                        let name_made_in_block = |name: &str| {
                            let is_main_default =
                                name.strip_prefix("main.") == Some(asset.as_str());
                            earlier_steps
                                .iter()
                                .any(|sa| sa.creates_or_contains(name, AssetKind::Table))
                                || earlier_whole_creates.contains(name)
                                || (is_main_default
                                    && (earlier_whole_creates.contains(asset.as_str())
                                        || earlier_non_sql_steps.iter().any(|sa| {
                                            sa.creates_or_contains(asset, AssetKind::Table)
                                        })))
                        };
                        let all_qualified_made_in_block =
                            qualified_names.iter().all(|name| name_made_in_block(name));
                        let reads_bare = matching_whole.contains(&asset.as_str());
                        let bare_made_in_block = !reads_bare
                            || earlier_non_sql_steps
                                .iter()
                                .any(|sa| sa.creates_or_contains(asset, AssetKind::Table))
                            || earlier_whole_creates.contains(asset.as_str())
                            || earlier_whole_creates.contains(&format!("main.{asset}"));
                        let made_in_block = if qualified_names.is_empty() {
                            exact_made_in_block
                        } else {
                            all_qualified_made_in_block && bare_made_in_block
                        };
                        let partial_in_block = !made_in_block
                            && matches!(read_kind, AssetKind::Pattern | AssetKind::Directory)
                            && earlier_steps
                                .iter()
                                .any(|sa| !sa.creates_covered_by(asset, read_kind).is_empty());
                        // Even when the block's own glob or folder covers the check's read,
                        // refuse if an unconditional outer step or declared input also makes
                        // a file the check reads: otherwise the block's condition would decide
                        // whether that outer file is tested. For partial matches (block writes
                        // only one file inside a glob/folder check), refuse if ANY step outside
                        // this block also makes a covered file. Also check any qualified local
                        // table names the check's SQL explicitly wrote so an outer
                        // `raw.region_summary` is refused even when the block makes bare
                        // `region_summary`.
                        let outer_overlaps = outer_creates_overlapping(
                            manifest,
                            graph,
                            &block.name,
                            asset,
                            read_kind,
                            made_in_block,
                        ) || qualified_names.iter().any(|name| {
                            outer_creates_overlapping(
                                manifest,
                                graph,
                                &block.name,
                                name,
                                AssetKind::Table,
                                name_made_in_block(name),
                            )
                        });
                        let allowed = (made_in_block || partial_in_block) && !outer_overlaps;
                        if !allowed {
                            return Err(Error::ManifestValidation(format!(
                                "check '{}' reads '{asset}', which block '{}' doesn't make, so the \
                                 block's condition would decide whether it is tested: move the check \
                                 after the block",
                                step.name, block.name
                            )));
                        }
                    }
                }
                if check_assets.is_some_and(|sa| sa.reads_measures)
                    && let Some(sql_lower) = step
                        .sql_file()
                        .and_then(|f| std::fs::read_to_string(dir.join(f)).ok())
                        .map(|s| s.to_lowercase())
                {
                    let mut named_any = false;
                    for measure in &all_measures {
                        if names_a_measure(measure, graph, &sql_lower) {
                            named_any = true;
                            if !earlier_measures.contains(measure.name.as_str()) {
                                return Err(Error::ManifestValidation(format!(
                                    "check '{}' reads measure '{}', which block '{}' doesn't take, so \
                                     the block's condition would decide whether it is tested: move the \
                                     check after the block",
                                    step.name, measure.name, block.name
                                )));
                            }
                        }
                    }
                    let (table_measures, has_wildcard_table_measure) =
                        named_table_measures(&sql_lower);
                    for table in table_measures {
                        named_any = true;
                        let made_in_block = earlier_steps
                            .iter()
                            .any(|sa| sa.creates_or_contains(table, AssetKind::Table));
                        if !made_in_block {
                            return Err(Error::ManifestValidation(format!(
                                "check '{}' reads 'table:{table}.*' in measures, which block '{}' \
                                 doesn't make, so the block's condition would decide whether it is \
                                 tested: move the check after the block",
                                step.name, block.name
                            )));
                        }
                    }
                    if !named_any || has_wildcard_table_measure {
                        let has_outer_measured_before = leaves
                            .iter()
                            .take_while(|other| other.name != step.name)
                            .any(|other| {
                                let in_this_block = manifest
                                    .block_of(&other.name)
                                    .is_some_and(|b| b.name == block.name);
                                if in_this_block {
                                    return false;
                                }
                                other.is_measure()
                                    || graph.steps.get(&other.name).is_some_and(|sa| {
                                        sa.produces.iter().any(|t| {
                                            sa.declared_kind.get(t) == Some(&AssetKind::Table)
                                        })
                                    })
                            });
                        if has_outer_measured_before {
                            return Err(Error::ManifestValidation(format!(
                                "check '{}' reads measures without naming one from block '{}', so \
                                 the block's condition would decide whether outside measures are \
                                 tested: move the check after the block",
                                step.name, block.name
                            )));
                        }
                    }
                }
            }
            if step.is_measure() {
                earlier_measures.insert(step.name.as_str());
            }
            let is_local_sql = step.sql.is_some()
                && crate::connection::resolved_step_connection(manifest, step).is_none();
            if is_local_sql {
                earlier_sql_steps.push(step);
            } else if let Some(sa) = graph.steps.get(&step.name) {
                earlier_non_sql_steps.push(sa);
            }
            if let Some(sa) = graph.steps.get(&step.name) {
                earlier_steps.push(sa);
            }
        }
    }
    Ok(())
}

/// Table names referenced as built-in table measures (`'table:<table>.<metric>'`) inside a
/// single SQL string literal in lowercased SQL, plus whether any `'table:...` literal used
/// a wildcard (`%`, `*`, `?`) in the table name (treated as an unfiltered measures read).
fn named_table_measures(sql_lower: &str) -> (Vec<&str>, bool) {
    let mut out = Vec::new();
    let mut has_wildcard = false;
    let mut rest = sql_lower;
    while let Some(pos) = rest.find("'table:") {
        let after = &rest[pos + "'table:".len()..];
        let Some(quote) = after.find('\'') else {
            break;
        };
        let literal = &after[..quote];
        let table = literal.split('.').next().unwrap_or("");
        if table.contains(['%', '*', '?']) {
            has_wildcard = true;
        } else if literal.contains('.') && !table.is_empty() && !out.contains(&table) {
            out.push(table);
        }
        rest = &after[quote + 1..];
    }
    (out, has_wildcard)
}

/// Whether any outer step (or declared `inputs:` slot) creates an asset that overlaps
/// `read_asset`. When `unconditional_only` is `true`, only steps outside any `only_if:`
/// block (and declared inputs) are checked so opposite conditional blocks making the same
/// asset remain allowed.
fn outer_creates_overlapping(
    manifest: &Manifest,
    graph: &AssetGraph,
    block_name: &str,
    read_asset: &str,
    read_kind: AssetKind,
    unconditional_only: bool,
) -> bool {
    let read_norm = crate::manifest::normalize_declared_path(read_asset).to_lowercase();
    let pat_parts: Vec<&str> = read_norm.split('/').collect();
    for spec in manifest.inputs.values() {
        let input_norm = crate::manifest::normalize_declared_path(&spec.path).to_lowercase();
        let covered = match read_kind {
            AssetKind::File => {
                input_norm == read_norm
                    || (spec.kind == crate::manifest::InputKind::Directory
                        && read_norm.starts_with(&format!("{input_norm}/")))
            }
            AssetKind::Directory => {
                input_norm == read_norm
                    || input_norm.starts_with(&format!("{read_norm}/"))
                    || (spec.kind == crate::manifest::InputKind::Directory
                        && read_norm.starts_with(&format!("{input_norm}/")))
            }
            AssetKind::Pattern => {
                let path_parts: Vec<&str> = input_norm.split('/').collect();
                crate::runner::pattern_matches(&pat_parts, &path_parts)
                    || (spec.kind == crate::manifest::InputKind::Directory
                        && (read_norm.starts_with(&format!("{input_norm}/"))
                            || crate::contract::pattern_can_match_under(&read_norm, &input_norm)))
            }
            _ => false,
        };
        if covered {
            return true;
        }
    }
    for step in manifest.leaves() {
        let enclosing = manifest.block_of(&step.name);
        if enclosing.map(|b| b.name.as_str()) == Some(block_name) {
            continue;
        }
        if unconditional_only && enclosing.is_some_and(|b| b.only_if.is_some()) {
            continue;
        }
        let Some(sa) = graph.steps.get(&step.name) else {
            continue;
        };
        if sa.creates_or_contains(read_asset, read_kind)
            || !sa.creates_covered_by(read_asset, read_kind).is_empty()
        {
            return true;
        }
    }
    false
}

fn check_sql_shape(
    step: &Step,
    file: &str,
    read: &crate::introspect::StepSql,
) -> Result<(usize, usize)> {
    let refuse = |why: String| {
        Err(Error::ManifestValidation(format!(
            "step '{}': {file} {why}; {} holds exactly one query",
            step.name,
            what(step)
        )))
    };
    let count = read.statements.len();
    if count != 1 {
        return refuse(format!("holds {count} statements"));
    }
    if !read.is_query[0] {
        return refuse("holds a statement that is not a query".to_string());
    }
    let Some((start, end)) = read.byte_ranges[0] else {
        return refuse("holds a statement arc cannot place in the file".to_string());
    };
    Ok((start, end))
}

/// [`read_check_query`] over already-loaded SQL text `text` (used for list-item checks
/// whose `{{column}}` placeholders have already been filled).
pub(crate) fn read_check_query_from_text(
    manifest: &Manifest,
    step: &Step,
    text: &str,
) -> Result<StepQuery> {
    let file = step.sql_file().unwrap_or_default();
    let read = crate::asset::read_step_sql(
        manifest,
        step,
        text,
        None,
        &crate::connection::connection_catalog(manifest),
    )?;
    let (start, end) = check_sql_shape(step, file, &read)?;
    Ok(query_at(text, start, end))
}

/// The one query of a check or measure step's file, as written, without its trailing `;`,
/// and how many lines of the file come before it. The file is read as the step runs
/// ([`crate::asset::read_step_sql`]): DuckDB SQL on a Protocol arc runs, unless the step
/// names a `connection:`, whose own dialect it is then read in.
pub(crate) fn read_check_query(dir: &Path, manifest: &Manifest, step: &Step) -> Result<StepQuery> {
    let file = step.sql_file().unwrap_or_default();
    let path = dir.join(file);
    let text = std::fs::read_to_string(&path).map_err(|source| Error::FileRead {
        path: path.clone(),
        source,
    })?;
    read_check_query_from_text(manifest, step, &text)
}

/// [`read_check_query`], as the step runs: a query on a connection is sent there, through
/// the connection's extension, and its rows kept locally. `local_catalog` is the Protocol's
/// own database, which a connection DuckDB runs itself hands the session back to.
pub(crate) fn check_query(
    dir: &Path,
    manifest: &Manifest,
    step: &Step,
    local_catalog: &str,
) -> Result<CheckQuery> {
    let query = read_check_query(dir, manifest, step)?;
    wrap_check_query(manifest, step, query, local_catalog)
}

/// Like [`check_query`], starting from already-filled SQL text `text`.
pub(crate) fn check_query_from_text(
    manifest: &Manifest,
    step: &Step,
    text: &str,
    local_catalog: &str,
) -> Result<CheckQuery> {
    let query = read_check_query_from_text(manifest, step, text)?;
    wrap_check_query(manifest, step, query, local_catalog)
}

fn wrap_check_query(
    manifest: &Manifest,
    step: &Step,
    query: StepQuery,
    local_catalog: &str,
) -> Result<CheckQuery> {
    let Some((alias, kind)) = step
        .connection
        .as_ref()
        .and_then(|_| crate::connection::resolved_step_connection(manifest, step))
    else {
        return Ok(CheckQuery {
            query,
            before: String::new(),
            after: String::new(),
        });
    };
    // Cut as a step's query on a connection is: its own tokens alone, so a trailing `--`
    // comment does not reach the extension, which wraps the query in SQL of its own.
    let remote =
        crate::connection::extract_passthrough_query(&query.sql, &step.name, kind)?.remote_sql;
    let through = crate::connection::render_check_passthrough_expr(
        alias,
        kind,
        &remote,
        Some(local_catalog),
    )?;
    Ok(CheckQuery {
        query: StepQuery {
            sql: format!("SELECT * FROM {}", through.expr),
            lines_before: 0,
        },
        before: through.before,
        after: through.after,
    })
}

/// The query in `text` between `start` and `end`, trimmed, and the lines before it.
fn query_at(text: &str, start: usize, end: usize) -> StepQuery {
    let range = text.get(start..end).unwrap_or_default();
    let query = range.trim_start();
    let begins = start + (range.len() - query.len());
    StepQuery {
        sql: query
            .trim_end()
            .trim_end_matches(';')
            .trim_end()
            .to_string(),
        lines_before: text[..begins].matches('\n').count(),
    }
}

/// Local table names in `assets.creates` that match a SQL check's bare table read `bare`:
/// either `bare` itself, or a schema-qualified local table (`schema.bare`) whose last
/// segment equals `bare`.
fn step_creates_local_table_named<'a>(
    assets: &'a crate::asset::StepAssets,
    bare: &'a str,
) -> impl Iterator<Item = &'a str> {
    assets.creates.iter().filter_map(move |created| {
        if assets.declared_kind.get(created) != Some(&AssetKind::Table) {
            return None;
        }
        let matches = created == bare
            || created
                .split_once('.')
                .is_some_and(|(_, table)| table == bare);
        matches.then_some(created.as_str())
    })
}

/// True when a SQL step creates at least one remote URL output (such as `s3://`,
/// `r2://`, `gs://`, or `azblob://`), excluding local `file://` URLs and remote
/// connection tables.
pub(crate) fn creates_remote_url(assets: &crate::asset::StepAssets) -> bool {
    assets.creates.iter().any(|name| {
        assets.declared_kind.get(name) == Some(&AssetKind::Remote)
            && crate::asset_kind::is_remote(name)
            && !name.starts_with("file://")
    })
}

/// Refuse a Protocol in which an `error` check comes after a step that publishes data the
/// check reads, directly or through the tables and files it was built from: a failing
/// check would come too late to stop the publish.
///
/// A step counts as publishing when it runs an operator whose `publishes()` is true, or
/// when it is a SQL step creating a remote URL output (`s3://`, `r2://`, `gs://`,
/// `azblob://`, etc.). Local file and directory SQL sinks stay unguarded.
///
/// The steps inside a block are read in run order with the rest. A check inside a block
/// with a condition isn't late for a publish outside that block of what the block itself
/// makes: two blocks with opposite conditions may make one table, and the check in one
/// says nothing of the other's. It is still late for a table made outside its block.
pub(crate) fn refuse_publish_before_error_check(
    manifest: &Manifest,
    graph: &AssetGraph,
) -> Result<()> {
    let steps = manifest.leaves();
    let conditional_block = |step: &Step| {
        manifest
            .block_of(&step.name)
            .filter(|block| block.only_if.is_some())
            .map(|block| block.name.as_str())
    };
    for (at, publish) in steps.iter().enumerate() {
        let step_assets = graph.steps.get(&publish.name);
        let publishes_op = publish
            .op
            .as_deref()
            .and_then(|op| crate::operator::resolve(op).ok())
            .is_some_and(|op| op.publishes());
        let publishes_remote_sql =
            publish.sql.is_some() && step_assets.is_some_and(creates_remote_url);
        let Some(published) = step_assets.filter(|_| publishes_op || publishes_remote_sql) else {
            continue;
        };
        let mut guarded: BTreeSet<String> =
            graph.upstream_assets_before(&publish.name, &published.reads);
        // Operators record local tables as `schema.table` when written with a schema,
        // while SQL steps and error checks record local tables by their bare last part
        // (`Naming::table` drops the schema). Expand any schema-qualified local table in
        // `guarded` to its bare name and follow producers running before `publish` until
        // fixed point, so an in-place SQL change to an operator's `schema.table` (and its
        // upstream inputs) is guarded without creating a false ordering dependency on
        // `reads` or pulling in an unrelated later SQL table sharing the bare name.
        let mut expanded = true;
        while expanded {
            expanded = false;
            let bare_local_tables: Vec<String> = guarded
                .iter()
                .filter_map(|asset| {
                    let (_, bare) = asset.split_once('.')?;
                    let is_local_table = graph.steps.values().any(|s| {
                        s.declared_kind.get(asset) == Some(&crate::asset_kind::AssetKind::Table)
                    });
                    is_local_table.then(|| bare.to_string())
                })
                .collect();
            for bare in bare_local_tables {
                expanded |= guarded.insert(bare);
            }
            for step in &steps[..at] {
                let Some(step_assets) = graph.steps.get(&step.name) else {
                    continue;
                };
                if step_assets.produces.iter().any(|a| guarded.contains(a)) {
                    for read in &step_assets.reads {
                        expanded |= guarded.insert(read.clone());
                    }
                }
            }
        }
        for check in steps[at + 1..]
            .iter()
            .filter(|s| s.is_check() && s.severity_or_default() == crate::manifest::Severity::Error)
        {
            let Some(reads) = graph.steps.get(&check.name).map(|a| &a.reads) else {
                continue;
            };
            // A check inside another block with a condition isn't late for what that
            // block itself makes: two blocks with opposite conditions may make one
            // table, and the check in one says nothing of the other's. It is still late
            // for a table made outside its block.
            let own_block =
                conditional_block(check).filter(|block| conditional_block(publish) != Some(*block));
            // Made means created by a step of the block that runs before the check: a
            // step that adds rows to an outer table, or rebuilds it after the check, leaves
            // the check testing what was published. Match schema-qualified local tables
            // created by an operator against the bare name a SQL check records.
            let made_in_own_block = |asset: &String| {
                own_block.is_some_and(|block| {
                    let outer_creates_bare = steps[..at].iter().any(|s| {
                        conditional_block(s) != Some(block)
                            && graph
                                .steps
                                .get(&s.name)
                                .is_some_and(|sa| sa.creates.contains(asset))
                    });
                    steps
                        .iter()
                        .take_while(|s| s.name != check.name)
                        .filter(|s| conditional_block(s) == Some(block))
                        .filter_map(|s| graph.steps.get(&s.name))
                        .any(|made| {
                            made.creates.contains(asset)
                                || step_creates_local_table_named(made, asset).any(|created| {
                                    guarded.contains(created)
                                        || (!outer_creates_bare
                                            && steps[..at].iter().any(|s| {
                                                conditional_block(s) != Some(block)
                                                    && graph.steps.get(&s.name).is_some_and(|sa| {
                                                        sa.creates.contains(created)
                                                    })
                                            }))
                                })
                        })
                })
            };
            if let Some(asset) = reads
                .iter()
                .find(|a| guarded.contains(*a) && !made_in_own_block(a))
            {
                return Err(Error::ManifestValidation(format!(
                    "step '{}' publishes before the error check '{}' that reads {asset}, so a \
                     failing check would come too late: move the check before it, or make it \
                     severity: warn",
                    publish.name, check.name
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // A check of a Protocol whose engine arc cannot run is read in that engine's dialect, as
    // written: DuckDB is not asked, and a line its command line would drop stays in the query.
    #[test]
    fn a_non_duckdb_protocols_check_is_read_in_its_dialect_without_duckdb() {
        let dir = tempfile::tempdir().unwrap();
        let sql = "-- none missing\nSELECT DISTINCT ON (k) k, data\n#>> '{a}' AS a FROM events;\n";
        std::fs::write(dir.path().join("c.sql"), sql).unwrap();
        let manifest = crate::manifest::Manifest::from_yaml_str(
            "name: t\nengine: custom\nsteps:\n  - name: c\n    check: c.sql\n    risk: rows go missing\n",
        )
        .unwrap();
        let query = crate::introspect::test_reading::with(
            |_| panic!("a step of another engine must not be read by DuckDB"),
            || {
                check_query(
                    dir.path(),
                    &manifest,
                    &manifest.top_level_steps()[0],
                    "local",
                )
            },
        )
        .unwrap();
        assert_eq!(
            query.query.sql,
            "SELECT DISTINCT ON (k) k, data\n#>> '{a}' AS a FROM events"
        );
        assert_eq!(query.query.lines_before, 1);
        assert_eq!((query.before.as_str(), query.after.as_str()), ("", ""));

        std::fs::write(dir.path().join("c.sql"), "SELECT 1; SELECT 2;").unwrap();
        let err = check_query(
            dir.path(),
            &manifest,
            &manifest.top_level_steps()[0],
            "local",
        )
        .unwrap_err();
        assert!(err.to_string().contains("holds 2 statements"), "{err}");
    }

    /// A Postgres Protocol with the connection `app_db` and a check `c` reading `c.sql`,
    /// on `app_db` when `on_connection`.
    fn postgres_check(on_connection: bool) -> Manifest {
        Manifest::from_yaml_str(&format!(
            "name: t\nengine: postgres\nconnections:\n  app_db:\n    type: postgres\n    \
             host: db.internal\nsteps:\n  - name: c\n    check: c.sql\n    risk: rows go missing\n{}",
            if on_connection { "    connection: app_db\n" } else { "" }
        ))
        .unwrap()
    }

    // A check on a runnable Protocol's connection is read in that connection's dialect, as
    // the check of an unrunnable Postgres Protocol was: the same query, cut the same way,
    // with DuckDB not asked.
    #[test]
    fn a_check_on_a_postgres_connection_is_read_in_postgres_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let sql = "-- none missing\nSELECT DISTINCT ON (k) k, data\n#>> '{a}' AS a FROM events;\n";
        std::fs::write(dir.path().join("c.sql"), sql).unwrap();
        let manifest = postgres_check(true);
        let query = crate::introspect::test_reading::with(
            |_| panic!("a query on a connection must not be read by DuckDB"),
            || read_check_query(dir.path(), &manifest, &manifest.top_level_steps()[0]),
        )
        .unwrap();
        assert_eq!(
            query.sql,
            "SELECT DISTINCT ON (k) k, data\n#>> '{a}' AS a FROM events"
        );
        assert_eq!(query.lines_before, 1);
    }

    // A check sent to a Postgres connection leaves a trailing `--` comment behind, as a
    // step's query does: the extension wraps the query, and the comment would swallow
    // what follows it.
    #[test]
    fn a_check_on_a_postgres_connection_sends_no_trailing_comment() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("c.sql"),
            "SELECT * FROM events\nWHERE k IS NULL  -- none expected",
        )
        .unwrap();
        let manifest = postgres_check(true);
        let q = check_query(dir.path(), &manifest, &manifest.top_level_steps()[0], "t").unwrap();
        assert_eq!(
            q.query.sql,
            "SELECT * FROM postgres_query('app_db', 'SELECT * FROM events\nWHERE k IS NULL')"
        );
        assert!(!q.query.sql.contains("--"), "{}", q.query.sql);
    }

    // A check on a MySQL connection whose query opens or ends in a version hint, with or
    // without a leading UTF-8 BOM, passes shape validation and reaches mysql_query whole.
    #[test]
    fn a_check_on_a_mysql_connection_keeps_version_hints_and_handles_bom() {
        let manifest = Manifest::from_yaml_str(
            "name: t\nconnections:\n  shop:\n    type: mysql\n    host: db.internal\n\
             steps:\n  - name: c\n    check: c.sql\n    connection: shop\n    risk: bad rows\n",
        )
        .unwrap();
        let step = &manifest.top_level_steps()[0];
        for (sql, expected) in [
            (
                "/*!50000 SELECT id FROM orders */",
                "/*!50000 SELECT id FROM orders */",
            ),
            (
                "/*! SELECT */ id FROM orders",
                "/*! SELECT */ id FROM orders",
            ),
            (
                "SELECT id FROM orders /*! LIMIT 10 */",
                "SELECT id FROM orders /*! LIMIT 10 */",
            ),
            (
                "\u{feff}/*!50000 SELECT id FROM orders */",
                "/*!50000 SELECT id FROM orders */",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("c.sql"), sql).unwrap();
            let graph = AssetGraph::build(&manifest, dir.path());
            assert!(
                graph.passthrough_refusals.is_empty(),
                "{sql:?}: {:?}",
                graph.passthrough_refusals
            );
            refuse_check_shapes(&manifest, dir.path(), &graph).unwrap_or_else(|e| {
                panic!("{sql:?} should pass refuse_check_shapes: {e}");
            });
            let q = check_query(dir.path(), &manifest, step, "t").unwrap_or_else(|e| {
                panic!("{sql:?} should build check_query: {e}");
            });
            assert_eq!(
                q.query.sql,
                format!("SELECT * FROM mysql_query('shop', '{expected}')"),
                "{sql:?}"
            );
        }
    }

    // A check runs on the Protocol's own DuckDB database unless it names a connection,
    // whatever the engine: read as DuckDB SQL and kept as written by default, and on a
    // connection read in its dialect and sent there, its rows kept in `__arc_rows`.
    #[test]
    fn check_step_runs_duckdb_by_default_and_passthrough_when_connection_set() {
        let dir = tempfile::tempdir().unwrap();
        // A DuckDB struct literal, kept as written.
        std::fs::write(
            dir.path().join("c.sql"),
            "SELECT {'n': n} AS s FROM t WHERE n < 0;\n",
        )
        .unwrap();
        let local = check_query(
            dir.path(),
            &postgres_check(false),
            &postgres_check(false).top_level_steps()[0],
            "local",
        )
        .unwrap();
        assert_eq!(local.query.sql, "SELECT {'n': n} AS s FROM t WHERE n < 0");
        assert_eq!((local.before.as_str(), local.after.as_str()), ("", ""));
        // DuckDB is what reads it.
        let manifest = postgres_check(false);
        let asked = std::panic::catch_unwind(|| {
            crate::introspect::test_reading::with(
                |_| panic!("DuckDB was asked"),
                || {
                    check_query(
                        dir.path(),
                        &manifest,
                        &manifest.top_level_steps()[0],
                        "local",
                    )
                },
            )
        });
        assert!(
            asked.is_err(),
            "a check with no connection is read by DuckDB"
        );

        std::fs::write(
            dir.path().join("c.sql"),
            "SELECT id FROM orders WHERE total < 0;\n",
        )
        .unwrap();
        let manifest = postgres_check(true);
        let remote = check_query(
            dir.path(),
            &manifest,
            &manifest.top_level_steps()[0],
            "local",
        )
        .unwrap();
        assert_eq!(
            remote.query.sql,
            "SELECT * FROM postgres_query('app_db', 'SELECT id FROM orders WHERE total < 0')"
        );
        let sql = wrapper_around(
            Path::new("/tmp/a"),
            &remote.query,
            &remote.before,
            &remote.after,
            "SELECT 1",
            true,
        );
        assert!(
            sql.contains(
                "CREATE TEMP TABLE __arc_rows AS SELECT * FROM postgres_query('app_db', \
                 'SELECT id FROM orders WHERE total < 0')\n;\nCOPY"
            ),
            "{sql}"
        );
    }

    // A check on a connection DuckDB runs itself selects with that connection as the
    // session's default, and gives the session back its own database before the answer.
    #[test]
    fn a_check_on_a_sqlite_connection_runs_between_use_statements() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("c.sql"),
            "SELECT * FROM customers WHERE id < 0",
        )
        .unwrap();
        let manifest = Manifest::from_yaml_str(
            "name: t\nconnections:\n  crm:\n    type: sqlite\n    path: crm.sqlite\nsteps:\n  \
             - name: c\n    check: c.sql\n    risk: rows go missing\n    connection: crm\n",
        )
        .unwrap();
        let q = check_query(
            dir.path(),
            &manifest,
            &manifest.top_level_steps()[0],
            "my db",
        )
        .unwrap();
        let sql = wrapper_around(
            Path::new("/tmp/a"),
            &q.query,
            &q.before,
            &q.after,
            "SELECT 1",
            true,
        );
        assert!(
            sql.contains(
                "USE \"crm\";\nCREATE TEMP TABLE __arc_rows AS SELECT * FROM (SELECT * FROM \
                 customers WHERE id < 0\n)\n;\nUSE \"my db\";\nCOPY"
            ),
            "{sql}"
        );
    }

    // A check whose query ends in a `--` comment, with no `;`, still closes its
    // parenthesis: the comment is left behind, as a step's is, and the `)` goes on a line
    // of its own besides.
    #[test]
    fn a_check_on_a_sqlite_connection_ending_in_a_comment_keeps_its_parenthesis() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("c.sql"),
            "SELECT * FROM customers\nWHERE id < 0  -- none expected",
        )
        .unwrap();
        let manifest = Manifest::from_yaml_str(
            "name: t\nconnections:\n  crm:\n    type: sqlite\n    path: crm.sqlite\nsteps:\n  \
             - name: c\n    check: c.sql\n    risk: rows go missing\n    connection: crm\n",
        )
        .unwrap();
        let q = check_query(dir.path(), &manifest, &manifest.top_level_steps()[0], "t").unwrap();
        let sql = wrapper_around(
            Path::new("/tmp/a"),
            &q.query,
            &q.before,
            &q.after,
            "SELECT 1",
            true,
        );
        assert!(!sql.contains("-- none expected"), "{sql}");
        assert!(
            sql.contains("(SELECT * FROM customers\nWHERE id < 0\n)\n;\nUSE \"t\";"),
            "{sql}"
        );
    }

    #[test]
    fn history_from_a_csv_is_every_row_as_given() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("it's history.csv");
        std::fs::write(
            &path,
            "run_id,run_at,name,value\nr2,2026-02-01T00:00:00Z,size.codes,12.5\nr1,later,size.codes,\n",
        )
        .unwrap();
        let rows = history_from_csv(&path).unwrap();
        assert_eq!(
            rows,
            [
                HistoryRow {
                    run_id: "r2".into(),
                    run_at: "2026-02-01T00:00:00Z".into(),
                    name: "size.codes".into(),
                    value: Some(12.5),
                },
                HistoryRow {
                    run_id: "r1".into(),
                    run_at: "later".into(),
                    name: "size.codes".into(),
                    value: None,
                },
            ]
        );
    }

    #[test]
    fn a_history_csv_that_cannot_be_read_names_the_variable() {
        let dir = tempfile::tempdir().unwrap();
        let err = history_from_csv(&dir.path().join("missing.csv")).unwrap_err();
        let said = err.to_string();
        assert!(said.contains("missing.csv"), "{said}");
        assert!(said.contains(MEASURE_HISTORY_ENV), "{said}");
    }

    /// A run log for the history tests: `measures` are `(name, value)` in one step.
    fn record(
        run_id: &str,
        started_at: Option<&str>,
        outcome: &str,
        release: &str,
        measures: &[(&str, f64)],
    ) -> String {
        let values: serde_json::Map<String, serde_json::Value> = measures
            .iter()
            .map(|(n, v)| (n.to_string(), serde_json::json!(v)))
            .collect();
        serde_json::json!({
            "contract_version": "b5/1",
            "run": {"run_id": run_id, "attempt_id": run_id,
                "protocol": {"name": "t", "manifest_sha256": null, "dir": "."},
                "engine": {"arc": "0", "duckdb": null, "duckdb_cli": null,
                           "platform": null, "extensions": null},
                "params": [{"key": "release", "value": release, "source": "cli"}],
                "started_at": started_at, "finished_at": null, "outcome": outcome},
            "assets": [],
            "steps": [{"name": "m", "kind": "measure", "op_ref": null, "resolved_with": null,
                "sql": null, "status": {"state": "success", "skip_reason": null},
                "attempts": 1, "duration_sec": null, "retry": null, "timeout_sec": null,
                "io": {"stdout_path": null, "stderr_path": null}, "ingress_meta": null,
                "report": null, "narrative": {"label": null, "stage": null, "doc": null},
                "measure": {"values": values}}]
        })
        .to_string()
    }

    fn release(value: &str) -> Vec<ParamEntry> {
        vec![ParamEntry {
            key: "release".into(),
            value: value.into(),
            source: "cli".into(),
        }]
    }

    fn runs(n: u32) -> MeasureHistory {
        MeasureHistory {
            window: HistoryWindow::Runs(n),
            ignore_params: Vec::new(),
        }
    }

    fn since(span: Duration) -> MeasureHistory {
        MeasureHistory {
            window: HistoryWindow::Since(span),
            ignore_params: Vec::new(),
        }
    }

    fn at(secs: u64) -> std::time::SystemTime {
        std::time::UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn write_runs(files: &[(&str, String)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        dir
    }

    fn ids(rows: &[HistoryRow]) -> Vec<&str> {
        rows.iter().map(|r| r.run_id.as_str()).collect()
    }

    /// [`record`], run on `target`.
    fn targeted(run_id: &str, started_at: &str, target: &str) -> String {
        let mut value: serde_json::Value = serde_json::from_str(&record(
            run_id,
            Some(started_at),
            "success",
            "2018",
            &[("m.a", 1.0)],
        ))
        .unwrap();
        value["run"]["target"] = serde_json::json!(target);
        value.to_string()
    }

    // A run on a target reads only that target's runs as its history, and a run on no
    // target only the runs on none, so staging never feeds a production check.
    #[test]
    fn history_keeps_to_the_runs_target() {
        let dir = write_runs(&[
            (
                "a.json",
                targeted("staging-run", "2026-10-01T00:00:00Z", "staging"),
            ),
            (
                "b.json",
                targeted("prod-run", "2026-10-02T00:00:00Z", "prod"),
            ),
            (
                "c.json",
                record(
                    "plain-run",
                    Some("2026-10-03T00:00:00Z"),
                    "success",
                    "2018",
                    &[("m.a", 1.0)],
                ),
            ),
        ]);
        let window = runs(30);
        let for_target = |target| {
            load_target_history(dir.path(), "now", &release("2018"), target, &window, at(0))
        };
        assert_eq!(ids(&for_target(Some("prod"))), ["prod-run"]);
        assert_eq!(ids(&for_target(Some("staging"))), ["staging-run"]);
        assert_eq!(ids(&for_target(None)), ["plain-run"]);
    }

    #[test]
    fn history_keeps_the_newest_n_successful_runs_oldest_first() {
        // File order is deliberately not start order.
        let dir = write_runs(&[
            (
                "c.json",
                record(
                    "c",
                    Some("2026-10-03T00:00:00Z"),
                    "success",
                    "2018",
                    &[("m.a", 3.0), ("m.b", 30.0)],
                ),
            ),
            (
                "a.json",
                record(
                    "a",
                    Some("2026-10-01T00:00:00Z"),
                    "success",
                    "2018",
                    &[("m.a", 1.0)],
                ),
            ),
            (
                "b.json",
                record(
                    "b",
                    Some("2026-10-02T00:00:00Z"),
                    "success",
                    "2018",
                    &[("m.a", 2.0)],
                ),
            ),
        ]);
        let rows = load_history(dir.path(), "now", &release("2018"), &runs(2), at(0));
        assert_eq!(ids(&rows), ["b", "c", "c"]);
        assert_eq!(rows[1].name, "m.a");
        assert_eq!(rows[2].name, "m.b");
        assert_eq!(rows[2].value, Some(30.0));
        assert_eq!(rows[0].run_at, "2026-10-02T00:00:00Z");
    }

    #[test]
    fn history_since_keeps_runs_inside_the_window() {
        let dir = write_runs(&[
            (
                "a.json",
                record(
                    "a",
                    Some("2026-10-01T00:00:00Z"),
                    "success",
                    "2018",
                    &[("m.a", 1.0)],
                ),
            ),
            (
                "b.json",
                record(
                    "b",
                    Some("2026-10-09T00:00:00Z"),
                    "success",
                    "2018",
                    &[("m.a", 2.0)],
                ),
            ),
            (
                "c.json",
                record(
                    "c",
                    Some("2026-10-10T00:00:00Z"),
                    "success",
                    "2018",
                    &[("m.a", 3.0)],
                ),
            ),
        ]);
        // 2026-10-10T12:00:00Z, with a window of two days: the cut is 2026-10-08T12:00:00Z.
        let now = iso_to_epoch_secs("2026-10-10T12:00:00Z").unwrap() as u64;
        let window = since(Duration::from_secs(2 * 86_400));
        let rows = load_history(dir.path(), "now", &release("2018"), &window, at(now));
        assert_eq!(ids(&rows), ["b", "c"]);
        // A start exactly at the cut stays in.
        let exact = since(Duration::from_secs(86_400 + 12 * 3_600));
        let rows = load_history(dir.path(), "now", &release("2018"), &exact, at(now));
        assert_eq!(ids(&rows), ["b", "c"]);
    }

    #[test]
    fn history_keeps_only_runs_with_the_same_params() {
        let dir = write_runs(&[
            (
                "a.json",
                record(
                    "a",
                    Some("2026-10-01T00:00:00Z"),
                    "success",
                    "2018",
                    &[("m.a", 1.0)],
                ),
            ),
            (
                "b.json",
                record(
                    "b",
                    Some("2026-10-02T00:00:00Z"),
                    "success",
                    "2010",
                    &[("m.a", 2.0)],
                ),
            ),
        ]);
        let rows = load_history(dir.path(), "now", &release("2018"), &runs(30), at(0));
        assert_eq!(ids(&rows), ["a"]);
    }

    fn params(pairs: &[(&str, &str)]) -> Vec<ParamEntry> {
        pairs
            .iter()
            .map(|(k, v)| ParamEntry {
                key: k.to_string(),
                value: v.to_string(),
                source: "cli".into(),
            })
            .collect()
    }

    #[test]
    fn same_params_ignores_the_order_params_are_declared_in() {
        let a = params(&[("release", "2018"), ("region", "eu")]);
        let b = params(&[("region", "eu"), ("release", "2018")]);
        assert!(same_params(&a, &b, &[]));
    }

    /// A record restored from the published copy holds `[redacted]` for a dotenv value, and
    /// a secret-looking key is redacted in the local record too: either matches any value.
    #[test]
    fn same_params_matches_a_redacted_value_to_any_value() {
        let current = params(&[("release", "2018")]);
        assert!(same_params(
            &params(&[("release", "[redacted]")]),
            &current,
            &[]
        ));
        assert!(same_params(
            &current,
            &params(&[("release", "[redacted]")]),
            &[]
        ));
        assert!(same_params(
            &params(&[("release", "***REDACTED***")]),
            &current,
            &[]
        ));
    }

    #[test]
    fn same_params_still_tells_plain_values_and_keys_apart() {
        let current = params(&[("release", "2018")]);
        assert!(!same_params(&params(&[("release", "2010")]), &current, &[]));
        assert!(!same_params(&params(&[("year", "2018")]), &current, &[]));
        assert!(!same_params(
            &params(&[("release", "2018"), ("region", "eu")]),
            &current,
            &[]
        ));
    }

    #[test]
    fn same_params_leaves_out_the_keys_it_is_told_to_ignore() {
        let ignore = ["as_of".to_string()];
        let current = params(&[("as_of", "2026-12-10"), ("release", "2018")]);
        // A new value of an ignored key, or no such key at all, still matches.
        assert!(same_params(
            &params(&[("as_of", "2026-12-09"), ("release", "2018")]),
            &current,
            &ignore
        ));
        assert!(same_params(
            &params(&[("release", "2018")]),
            &current,
            &ignore
        ));
        // A key not ignored keeps runs apart as before.
        assert!(!same_params(
            &params(&[("as_of", "2026-12-09"), ("release", "2010")]),
            &current,
            &ignore
        ));
        assert!(!same_params(
            &params(&[("as_of", "2026-12-09"), ("release", "2018")]),
            &current,
            &[]
        ));
    }

    /// [`record`] with `params` in place of its one `release`.
    fn with_params(run_id: &str, started_at: &str, pairs: &[(&str, &str)]) -> String {
        let mut value: serde_json::Value = serde_json::from_str(&record(
            run_id,
            Some(started_at),
            "success",
            "unused",
            &[("m.a", 1.0)],
        ))
        .unwrap();
        value["run"]["params"] = serde_json::json!(
            pairs
                .iter()
                .map(|(k, v)| serde_json::json!({"key": k, "value": v, "source": "cli"}))
                .collect::<Vec<_>>()
        );
        value.to_string()
    }

    // A Protocol taking a new `as_of` on every run reads the earlier runs under any `as_of`
    // once it ignores it, and still only those of its own `release`.
    #[test]
    fn history_reads_runs_under_another_value_of_an_ignored_param() {
        let dir = write_runs(&[
            (
                "a.json",
                with_params(
                    "a",
                    "2026-12-08T00:00:00Z",
                    &[("as_of", "2026-12-08"), ("release", "2018")],
                ),
            ),
            (
                "b.json",
                with_params(
                    "b",
                    "2026-12-09T00:00:00Z",
                    &[("as_of", "2026-12-09"), ("release", "2010")],
                ),
            ),
        ]);
        let current = params(&[("as_of", "2026-12-10"), ("release", "2018")]);
        assert!(load_history(dir.path(), "now", &current, &runs(30), at(0)).is_empty());
        let ignoring = MeasureHistory {
            window: HistoryWindow::Runs(30),
            ignore_params: vec!["as_of".into()],
        };
        let rows = load_history(dir.path(), "now", &current, &ignoring, at(0));
        assert_eq!(ids(&rows), ["a"]);
    }

    #[test]
    fn history_runs_window_counts_only_runs_that_measured() {
        let dir = write_runs(&[
            (
                "a.json",
                record(
                    "a",
                    Some("2026-10-01T00:00:00Z"),
                    "success",
                    "2018",
                    &[("m.a", 1.0)],
                ),
            ),
            (
                "b.json",
                record("b", Some("2026-10-02T00:00:00Z"), "success", "2018", &[]),
            ),
        ]);
        let rows = load_history(dir.path(), "now", &release("2018"), &runs(1), at(0));
        assert_eq!(ids(&rows), ["a"]);
    }

    #[test]
    fn history_compares_params_by_key_and_value_whatever_their_source() {
        let with_source = |id: &str, started: &str, value: &str, source: &str| {
            let mut v: serde_json::Value = serde_json::from_str(&record(
                id,
                Some(started),
                "success",
                value,
                &[("m.a", 1.0)],
            ))
            .unwrap();
            v["run"]["params"][0]["source"] = source.into();
            v.to_string()
        };
        let dir = write_runs(&[
            (
                "a.json",
                with_source("a", "2026-10-01T00:00:00Z", "2018", "default"),
            ),
            (
                "b.json",
                with_source("b", "2026-10-02T00:00:00Z", "2018", "env"),
            ),
            (
                "c.json",
                with_source("c", "2026-10-03T00:00:00Z", "2010", "cli"),
            ),
        ]);
        let rows = load_history(dir.path(), "now", &release("2018"), &runs(30), at(0));
        assert_eq!(ids(&rows), ["a", "b"]);
    }

    #[test]
    fn history_skips_unreadable_old_failed_and_current_records() {
        let mut old: serde_json::Value = serde_json::from_str(&record(
            "old",
            Some("2026-10-01T00:00:00Z"),
            "success",
            "2018",
            &[],
        ))
        .unwrap();
        old["contract_version"] = "b4/1".into();
        old["steps"][0].as_object_mut().unwrap().remove("measure");
        let dir = write_runs(&[
            ("truncated.json", "{\"run\": {".to_string()),
            ("old.json", old.to_string()),
            (
                "partial.json",
                record(
                    "partial",
                    Some("2026-10-02T00:00:00Z"),
                    "partial",
                    "2018",
                    &[("m.a", 1.0)],
                ),
            ),
            (
                "current.json",
                record(
                    "now",
                    Some("2026-10-03T00:00:00Z"),
                    "success",
                    "2018",
                    &[("m.a", 2.0)],
                ),
            ),
            (
                "unstarted.json",
                record("unstarted", None, "success", "2018", &[("m.a", 3.0)]),
            ),
            (
                "good.json",
                record(
                    "good",
                    Some("2026-10-04T00:00:00Z"),
                    "success",
                    "2018",
                    &[("m.a", 4.0)],
                ),
            ),
        ]);
        let rows = load_history(dir.path(), "now", &release("2018"), &runs(30), at(0));
        assert_eq!(ids(&rows), ["good"]);
        // A folder that is not there is an empty history.
        let none = load_history(&dir.path().join("nope"), "now", &[], &runs(30), at(0));
        assert!(none.is_empty());
    }

    const PUBLISH: &str = "  - name: publish\n    op: ducklake_publish@1\n    with:\n      file: build/soc.parquet\n      catalog: build/lake/test.ducklake\n      table: demo.soc\n";

    /// `load`, `export`, then `publish` and `check` in the order given.
    fn refusal(check_extra: &str, check_reads: &str, check_first: bool) -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, sql: &str| {
            let full = dir.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, sql).unwrap();
        };
        write("load.sql", "CREATE TABLE soc AS SELECT 1 AS n;");
        write("other.sql", "CREATE TABLE other AS SELECT 1 AS n;");
        write(
            "export.sql",
            "COPY soc TO 'build/soc.parquet' (FORMAT parquet);",
        );
        write(
            "check.sql",
            &format!("SELECT * FROM {check_reads} WHERE n < 0;"),
        );
        let check = format!(
            "  - name: check\n    check: check.sql\n    risk: a wrong table\n{check_extra}"
        );
        let tail = if check_first {
            format!("{check}{PUBLISH}")
        } else {
            format!("{PUBLISH}{check}")
        };
        let yaml = format!(
            "name: t\nsteps:\n  - name: load\n    sql: load.sql\n  - name: other\n    sql: other.sql\n  - name: export\n    sql: export.sql\n{tail}"
        );
        let manifest = Manifest::from_yaml_str(&yaml).unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        refuse_publish_before_error_check(&manifest, &graph)
    }

    #[test]
    fn a_cell_is_cut_at_200_characters_not_bytes() {
        let short = "é".repeat(200);
        assert_eq!(truncate_cell(short.clone()), short);
        let cut = truncate_cell("é".repeat(300));
        assert_eq!(cut.chars().count(), 201);
        assert_eq!(cut, format!("{}…", "é".repeat(200)));
    }

    #[test]
    fn a_query_knows_the_lines_above_it() {
        let text = "-- a header\n-- of two lines\n\n  SELECT 1\nFROM t;\n";
        let start = text.find("--").unwrap();
        let query = query_at(text, start, text.len());
        // The reader's range can start at a comment; the lines are counted to the query.
        assert_eq!(query.lines_before, 0);
        let start = text.find("SELECT").unwrap() - 2;
        let query = query_at(text, start, text.len());
        assert_eq!(query.sql, "SELECT 1\nFROM t");
        assert_eq!(query.lines_before, 3);
        let query = query_at("SELECT 1;", 0, 9);
        assert_eq!((query.sql.as_str(), query.lines_before), ("SELECT 1", 0));
    }

    #[test]
    fn a_wrapper_puts_the_query_on_its_files_line() {
        let query = StepQuery {
            sql: "SELECT 1".into(),
            lines_before: 2,
        };
        let sql = wrapper(Path::new("/tmp/a"), &query, "SELECT 1");
        assert!(
            sql.contains("CREATE TEMP TABLE __arc_rows AS \n\nSELECT 1\n;\n"),
            "{sql}"
        );
        let first = StepQuery {
            lines_before: 0,
            ..query
        };
        let sql = wrapper(Path::new("/tmp/a"), &first, "SELECT 1");
        assert!(
            sql.contains("CREATE TEMP TABLE __arc_rows AS SELECT 1\n;\n"),
            "{sql}"
        );
    }

    #[test]
    fn numeric_types_are_the_integers_floats_and_decimals() {
        for kind in [
            "TINYINT",
            "UHUGEINT",
            "HUGEINT",
            "UBIGINT",
            "FLOAT",
            "DOUBLE",
            "DECIMAL(18,3)",
        ] {
            assert!(is_numeric_type(kind), "{kind}");
        }
        for kind in [
            "VARCHAR",
            "BOOLEAN",
            "DATE",
            "INTEGER[]",
            "DECIMAL",
            "BIGNUM",
        ] {
            assert!(!is_numeric_type(kind), "{kind}");
        }
    }

    fn measure_step() -> Step {
        let yaml = "name: t\nsteps:\n  - name: m\n    measure: m.sql\n";
        Manifest::from_yaml_str(yaml)
            .unwrap()
            .top_level_steps_mut()
            .remove(0)
    }

    fn answer(rows: u64, columns: &[(&str, &str)], first: &[Option<&str>]) -> MeasureAnswer {
        MeasureAnswer {
            rows_returned: rows,
            columns: columns
                .iter()
                .map(|(name, kind)| MeasureColumn {
                    name: name.to_string(),
                    kind: kind.to_string(),
                })
                .collect(),
            first: vec![first.iter().map(|c| c.map(String::from)).collect()],
        }
    }

    #[test]
    fn a_measure_keeps_its_column_order_and_nulls() {
        let values = measure_values(
            &measure_step(),
            answer(
                1,
                &[("z", "INTEGER"), ("a", "DECIMAL(2,1)"), ("n", "BIGINT")],
                &[None, Some("0.5"), Some("3.0")],
            ),
        )
        .unwrap();
        assert_eq!(
            values.into_iter().collect::<Vec<_>>(),
            [
                ("m.z".to_string(), None),
                ("m.a".to_string(), Some(0.5)),
                ("m.n".to_string(), Some(3.0))
            ]
        );
    }

    #[test]
    fn a_measure_is_refused_unless_one_finite_numeric_row() {
        let step = measure_step();
        let refused = |a: MeasureAnswer| measure_values(&step, a).unwrap_err().to_string();
        let two = refused(answer(2, &[("n", "BIGINT")], &[Some("1.0")]));
        assert!(
            two.contains("step 'm'") && two.contains("exactly one row"),
            "{two}"
        );
        let none = refused(MeasureAnswer {
            rows_returned: 0,
            columns: Vec::new(),
            first: Vec::new(),
        });
        assert!(none.contains("returned 0 rows"), "{none}");
        let text = refused(answer(1, &[("s", "VARCHAR")], &[None]));
        assert!(
            text.contains("'s' is VARCHAR") && text.contains("numeric"),
            "{text}"
        );
        let dot = refused(answer(1, &[("a.b", "INTEGER")], &[Some("1.0")]));
        assert!(dot.contains("'a.b'"), "{dot}");
        let inf = refused(answer(1, &[("x", "DOUBLE")], &[Some("inf")]));
        assert!(inf.contains("not a finite number"), "{inf}");
    }

    #[test]
    fn a_table_is_measured_and_a_view_or_odd_name_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("m.duckdb");
        {
            let conn = crate::scratch_duckdb::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE t AS SELECT * FROM range(3) r(n); CREATE VIEW v AS SELECT 1 AS n;",
            )
            .unwrap();
        }
        let tables = ["t", "v", "gone", "build/x.parquet"].map(String::from);
        let values = measure_tables(&db, &tables);
        assert_eq!(
            values.keys().collect::<Vec<_>>(),
            ["table:t.row_count", "table:t.bytes"]
        );
        assert_eq!(values["table:t.row_count"], Some(3.0));
        assert!(
            values["table:t.bytes"].is_some_and(|b| b > 0.0),
            "{values:?}"
        );
        assert!(measure_tables(&dir.path().join("none.duckdb"), &tables).is_empty());
    }

    #[test]
    fn a_table_named_as_a_keyword_is_measured() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("m.duckdb");
        {
            let conn = crate::scratch_duckdb::open(&db).unwrap();
            conn.execute_batch("CREATE TABLE \"order\" AS SELECT * FROM range(2) r(n);")
                .unwrap();
        }
        let values = measure_tables(&db, &["order".to_string()]);
        assert_eq!(
            values.get("table:order.row_count"),
            Some(&Some(2.0)),
            "{values:?}"
        );
        assert!(
            values["table:order.bytes"].is_some_and(|b| b > 0.0),
            "{values:?}"
        );
    }

    #[test]
    fn a_path_with_a_quote_is_one_sql_literal() {
        assert_eq!(
            sql_path(Path::new("/tmp/o'brien/answer.json")),
            "'/tmp/o''brien/answer.json'"
        );
    }

    #[test]
    fn an_error_check_after_a_publish_of_its_table_is_refused() {
        let err = refusal("", "soc", false).unwrap_err().to_string();
        assert!(err.contains("step 'publish'"), "{err}");
        assert!(err.contains("error check 'check'"), "{err}");
        assert!(err.contains("reads soc"), "{err}");
    }

    #[test]
    fn a_warn_check_after_the_publish_is_allowed() {
        refusal("    severity: warn\n", "soc", false).unwrap();
    }

    #[test]
    fn an_error_check_before_the_publish_is_allowed() {
        refusal("", "soc", true).unwrap();
    }

    #[test]
    fn an_error_check_on_an_unrelated_table_after_the_publish_is_allowed() {
        refusal("", "other", false).unwrap();
    }

    /// `load` -> `derived`, `other`, then a SQL `export` step and `check` in the order given.
    fn sql_sink_refusal(
        export_sql: &str,
        check_extra: &str,
        check_reads: &str,
        check_first: bool,
    ) -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, sql: &str| {
            let full = dir.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, sql).unwrap();
        };
        write(
            "load.sql",
            "CREATE TABLE raw AS SELECT 1 AS n, 'a' AS region;",
        );
        write("derived.sql", "CREATE TABLE soc AS SELECT * FROM raw;");
        write("other.sql", "CREATE TABLE other AS SELECT 1 AS n;");
        write("export.sql", export_sql);
        write(
            "check.sql",
            &format!("SELECT * FROM {check_reads} WHERE n < 0;"),
        );
        let export = "  - name: export\n    sql: export.sql\n";
        let check = format!(
            "  - name: check\n    check: check.sql\n    risk: a wrong table\n{check_extra}"
        );
        let tail = if check_first {
            format!("{check}{export}")
        } else {
            format!("{export}{check}")
        };
        let yaml = format!(
            "name: t\nsteps:\n  - name: load\n    sql: load.sql\n  - name: derived\n    sql: derived.sql\n  - name: other\n    sql: other.sql\n{tail}"
        );
        let manifest = Manifest::from_yaml_str(&yaml).unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        refuse_publish_before_error_check(&manifest, &graph)
    }

    #[test]
    fn local_sql_sinks_before_an_error_check_are_allowed() {
        for export_sql in [
            "COPY soc TO 'exports/out.csv' (HEADER);",
            "COPY (SELECT * FROM soc) TO 'exports/out.parquet' (FORMAT parquet);",
            "COPY soc TO 'exports/by_region' (FORMAT parquet, PARTITION_BY (region));",
            "COPY soc TO 'file:///tmp/out.csv' (HEADER);",
        ] {
            sql_sink_refusal(export_sql, "", "soc", false)
                .unwrap_or_else(|e| panic!("expected local sink to pass for {export_sql}: {e}"));
        }
    }

    #[test]
    fn remote_url_sql_sinks_before_an_error_check_are_refused() {
        for export_sql in [
            "COPY soc TO 's3://bucket/out.parquet' (FORMAT parquet);",
            "LOAD httpfs;\nCOPY soc TO 'r2://bucket/out.parquet' (FORMAT parquet);",
            "COPY (SELECT * FROM soc) TO 'gs://bucket/out.csv' (HEADER);",
            "COPY soc TO 'azblob://container/out.parquet' (FORMAT parquet);",
        ] {
            let err = sql_sink_refusal(export_sql, "", "soc", false)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("step 'export'")
                    && err.contains("error check 'check'")
                    && err.contains("reads soc"),
                "{export_sql}: {err}"
            );
        }

        // Upstream table of the published table is guarded too.
        let upstream = sql_sink_refusal(
            "COPY soc TO 's3://bucket/out.parquet' (FORMAT parquet);",
            "",
            "raw",
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(upstream.contains("reads raw"), "{upstream}");

        // Check before the remote sink, warn-severity check after, and unrelated table after all pass.
        sql_sink_refusal(
            "COPY soc TO 's3://bucket/out.parquet' (FORMAT parquet);",
            "",
            "soc",
            true,
        )
        .unwrap();
        sql_sink_refusal(
            "COPY soc TO 's3://bucket/out.parquet' (FORMAT parquet);",
            "    severity: warn\n",
            "soc",
            false,
        )
        .unwrap();
        sql_sink_refusal(
            "COPY soc TO 's3://bucket/out.parquet' (FORMAT parquet);",
            "",
            "other",
            false,
        )
        .unwrap();
    }

    #[test]
    fn refuse_conditional_check_reads_outer_guards_table_and_step_measures() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::create_dir_all(p.join("models")).unwrap();
        std::fs::write(
            p.join("models/make_orders.sql"),
            "CREATE OR REPLACE TABLE orders AS SELECT 1 AS id;\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/make_inner.sql"),
            "CREATE OR REPLACE TABLE inner_t AS SELECT 1 AS id;\n",
        )
        .unwrap();
        std::fs::write(p.join("models/m_outer.sql"), "SELECT 1 AS n;\n").unwrap();
        std::fs::write(p.join("models/m_inner.sql"), "SELECT 1 AS n;\n").unwrap();
        std::fs::write(
            p.join("models/chk_outer_table_measure.sql"),
            "SELECT * FROM measures WHERE name = 'table:orders.row_count' AND value < 100;\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/chk_outer_step_measure.sql"),
            "SELECT * FROM measures WHERE name = 'm_outer.n' AND value < 100;\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/chk_inner_measures.sql"),
            "SELECT * FROM measures WHERE name IN ('table:inner_t.row_count', 'm_inner.n') AND value < 0;\n",
        )
        .unwrap();

        // Check in conditional block reading outer table's built-in measure: refused.
        let bad_table = Manifest::from_yaml_str(
            "name: bad_t\nengine: duckdb\nsteps:\n  - name: make_orders\n    sql: models/make_orders.sql\n  - name: b\n    only_if: \"SELECT false\"\n    steps:\n      - name: chk\n        check: models/chk_outer_table_measure.sql\n        risk: low orders\n",
        )
        .unwrap();
        let bad_table_graph = AssetGraph::build(&bad_table, p);
        let err = refuse_conditional_check_reads_outer(&bad_table, p, &bad_table_graph)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("table:orders") && err.contains("move the check after the block"),
            "{err}"
        );

        // Check in conditional block reading outer measure step: refused.
        let bad_measure = Manifest::from_yaml_str(
            "name: bad_m\nengine: duckdb\nsteps:\n  - name: m_outer\n    measure: models/m_outer.sql\n  - name: b\n    only_if: \"SELECT false\"\n    steps:\n      - name: chk\n        check: models/chk_outer_step_measure.sql\n        risk: low m_outer\n",
        )
        .unwrap();
        let bad_measure_graph = AssetGraph::build(&bad_measure, p);
        let err = refuse_conditional_check_reads_outer(&bad_measure, p, &bad_measure_graph)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("m_outer") && err.contains("move the check after the block"),
            "{err}"
        );

        // Check in conditional block reading its own block's table measure and measure step: allowed.
        let ok = Manifest::from_yaml_str(
            "name: ok_m\nengine: duckdb\nsteps:\n  - name: b\n    only_if: \"SELECT true\"\n    steps:\n      - name: make_inner\n        sql: models/make_inner.sql\n      - name: m_inner\n        measure: models/m_inner.sql\n      - name: chk\n        check: models/chk_inner_measures.sql\n        risk: bad inner\n",
        )
        .unwrap();
        let ok_graph = AssetGraph::build(&ok, p);
        refuse_conditional_check_reads_outer(&ok, p, &ok_graph).unwrap();

        // Non-measures check quoting `'m_outer.csv'` or `'table:' || 'inner_t' || '.row_count'`
        // must not trigger the measure guard.
        std::fs::write(
            p.join("models/chk_plain_literal.sql"),
            "SELECT * FROM inner_t WHERE id = 0 AND 'm_outer.csv' <> '' AND 'table:' || 'inner_t' || '.row_count' <> '';\n",
        )
        .unwrap();
        let plain = Manifest::from_yaml_str(
            "name: plain_lit\nengine: duckdb\nsteps:\n  - name: m_outer\n    measure: models/m_outer.sql\n  - name: b\n    only_if: \"SELECT true\"\n    steps:\n      - name: make_inner\n        sql: models/make_inner.sql\n      - name: chk\n        check: models/chk_plain_literal.sql\n        risk: bad inner\n",
        )
        .unwrap();
        let plain_graph = AssetGraph::build(&plain, p);
        refuse_conditional_check_reads_outer(&plain, p, &plain_graph).unwrap();

        // Unfiltered `measures` read is refused when an outer table or measure precedes it,
        // and allowed when nothing outside the block has been measured before it.
        std::fs::write(
            p.join("models/chk_unfiltered.sql"),
            "SELECT * FROM measures WHERE name LIKE '%.row_count' AND value = 0;\n",
        )
        .unwrap();
        let bad_unfiltered = Manifest::from_yaml_str(
            "name: bad_u\nengine: duckdb\nsteps:\n  - name: make_orders\n    sql: models/make_orders.sql\n  - name: b\n    only_if: \"SELECT false\"\n    steps:\n      - name: chk\n        check: models/chk_unfiltered.sql\n        risk: empty table\n",
        )
        .unwrap();
        let bad_unfiltered_graph = AssetGraph::build(&bad_unfiltered, p);
        let err = refuse_conditional_check_reads_outer(&bad_unfiltered, p, &bad_unfiltered_graph)
            .unwrap_err()
            .to_string();
        assert!(err.contains("move the check after the block"), "{err}");

        let ok_unfiltered = Manifest::from_yaml_str(
            "name: ok_u\nengine: duckdb\nsteps:\n  - name: b\n    only_if: \"SELECT true\"\n    steps:\n      - name: make_inner\n        sql: models/make_inner.sql\n      - name: chk\n        check: models/chk_unfiltered.sql\n        risk: empty inner\n",
        )
        .unwrap();
        let ok_unfiltered_graph = AssetGraph::build(&ok_unfiltered, p);
        refuse_conditional_check_reads_outer(&ok_unfiltered, p, &ok_unfiltered_graph).unwrap();

        // Wildcard after `'table:` (`LIKE 'table:%.row_count'`) is treated as unfiltered:
        // refused when an outer table precedes the block, allowed when nothing outside has
        // been measured before it.
        std::fs::write(
            p.join("models/chk_wildcard_table.sql"),
            "SELECT * FROM measures WHERE name LIKE 'table:%.row_count' AND value = 0;\n",
        )
        .unwrap();
        let bad_wildcard = Manifest::from_yaml_str(
            "name: bad_w\nengine: duckdb\nsteps:\n  - name: make_orders\n    sql: models/make_orders.sql\n  - name: b\n    only_if: \"SELECT false\"\n    steps:\n      - name: chk\n        check: models/chk_wildcard_table.sql\n        risk: empty table\n",
        )
        .unwrap();
        let bad_wildcard_graph = AssetGraph::build(&bad_wildcard, p);
        let err = refuse_conditional_check_reads_outer(&bad_wildcard, p, &bad_wildcard_graph)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("reads measures without naming one")
                && err.contains("move the check after the block"),
            "{err}"
        );

        let ok_wildcard = Manifest::from_yaml_str(
            "name: ok_w\nengine: duckdb\nsteps:\n  - name: b\n    only_if: \"SELECT true\"\n    steps:\n      - name: make_inner\n        sql: models/make_inner.sql\n      - name: chk\n        check: models/chk_wildcard_table.sql\n        risk: empty inner\n",
        )
        .unwrap();
        let ok_wildcard_graph = AssetGraph::build(&ok_wildcard, p);
        refuse_conditional_check_reads_outer(&ok_wildcard, p, &ok_wildcard_graph).unwrap();

        // A check combining an in-block table measure with a dotless wildcard (`LIKE 'table:%'`)
        // is still refused when an outer table precedes the block.
        std::fs::write(
            p.join("models/chk_mixed_wildcard.sql"),
            "SELECT * FROM measures WHERE name LIKE 'table:%' AND name <> 'table:inner_t.row_count' AND value = 0;\n",
        )
        .unwrap();
        let bad_mixed_wildcard = Manifest::from_yaml_str(
            "name: bad_mw\nengine: duckdb\nsteps:\n  - name: make_orders\n    sql: models/make_orders.sql\n  - name: b\n    only_if: \"SELECT false\"\n    steps:\n      - name: make_inner\n        sql: models/make_inner.sql\n      - name: chk\n        check: models/chk_mixed_wildcard.sql\n        risk: empty table\n",
        )
        .unwrap();
        let bad_mixed_wildcard_graph = AssetGraph::build(&bad_mixed_wildcard, p);
        let err =
            refuse_conditional_check_reads_outer(&bad_mixed_wildcard, p, &bad_mixed_wildcard_graph)
                .unwrap_err()
                .to_string();
        assert!(
            err.contains("reads measures without naming one")
                && err.contains("move the check after the block"),
            "{err}"
        );

        // `named_table_measures` stops at the closing quote, ignores literals without `.`,
        // and flags wildcard table patterns (with or without `.`) while allowing a wildcard
        // only in the metric part (`'table:inner_t.%'`).
        assert_eq!(
            named_table_measures("where name = 'table:' || 'inner_t' || '.row_count'"),
            (Vec::<&str>::new(), false)
        );
        assert_eq!(
            named_table_measures("where name = 'table:orders.row_count'"),
            (vec!["orders"], false)
        );
        assert_eq!(
            named_table_measures("where name like 'table:%.row_count'"),
            (Vec::<&str>::new(), true)
        );
        assert_eq!(
            named_table_measures("where name like 'table:%'"),
            (Vec::<&str>::new(), true)
        );
        assert_eq!(
            named_table_measures("where name like 'table:inner_t.%'"),
            (vec!["inner_t"], false)
        );
    }

    #[test]
    fn publish_guard_follows_upstream_of_bare_sql_mutation_and_keeps_block_exemption() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::create_dir_all(p.join("models")).unwrap();
        std::fs::create_dir_all(p.join("checks")).unwrap();
        std::fs::write(
            p.join("models/raw_extra.sql"),
            "CREATE OR REPLACE TABLE raw_extra AS SELECT 'north' AS region, 10 AS amount;\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/summary.sql"),
            "CREATE OR REPLACE TABLE region_summary AS SELECT 'south' AS region, 20 AS amount;\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/append_extra.sql"),
            "INSERT INTO staging.clean_regions SELECT * FROM raw_extra;\n",
        )
        .unwrap();
        std::fs::write(
            p.join("checks/late_extra.sql"),
            "SELECT region FROM raw_extra WHERE amount < 0;\n",
        )
        .unwrap();
        std::fs::write(
            p.join("checks/clean_check.sql"),
            "SELECT region FROM staging.clean_regions WHERE amount < 0;\n",
        )
        .unwrap();

        // A SQL step changing `staging.clean_regions` in place records bare
        // `clean_regions`: the publish guard follows its upstream `raw_extra` so a late
        // check on `raw_extra` is refused.
        let yaml = "name: shop\nengine: duckdb\n\
            connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
            read_only: false\n\
            steps:\n  - name: raw\n    sql: models/raw_extra.sql\n  \
            - name: summary\n    sql: models/summary.sql\n  \
            - name: make_clean\n    op: encrypt_column@1\n    with:\n      \
            input: region_summary\n      output: staging.clean_regions\n      \
            column: region\n      key_env: ARC_ENC_KEY\n  \
            - name: append_extra\n    sql: models/append_extra.sql\n  \
            - name: send\n    op: database_write@1\n    with:\n      \
            table: staging.clean_regions\n      connection: app_db\n      \
            into: region_summary\n      mode: replace\n  \
            - name: late_extra\n    check: checks/late_extra.sql\n    risk: bad extra rows\n";
        let manifest = Manifest::from_yaml_str(yaml).unwrap();
        let graph = AssetGraph::build(&manifest, p);
        let err = refuse_publish_before_error_check(&manifest, &graph)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("step 'send' publishes before the error check 'late_extra'"),
            "{err}"
        );

        // Two conditional blocks each creating `staging.clean_regions` with an operator:
        // a check in the second block is exempt for what its own block creates, even
        // though the check records bare `clean_regions`.
        let blocks_yaml = "name: shop\nengine: duckdb\n\
            connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
            read_only: false\n\
            steps:\n  - name: summary\n    sql: models/summary.sql\n  \
            - name: first_branch\n    only_if: \"SELECT true\"\n    steps:\n      \
            - name: make_first\n        op: encrypt_column@1\n        with:\n          \
            input: region_summary\n          output: staging.clean_regions\n          \
            column: region\n          key_env: ARC_ENC_KEY\n      \
            - name: send_first\n        op: database_write@1\n        with:\n          \
            table: staging.clean_regions\n          connection: app_db\n          \
            into: region_summary\n          mode: replace\n  \
            - name: second_branch\n    only_if: \"SELECT false\"\n    steps:\n      \
            - name: make_second\n        op: encrypt_column@1\n        with:\n          \
            input: region_summary\n          output: staging.clean_regions\n          \
            column: region\n          key_env: ARC_ENC_KEY\n      \
            - name: check_second\n        check: checks/clean_check.sql\n        \
            risk: bad rows\n";
        let blocks_manifest = Manifest::from_yaml_str(blocks_yaml).unwrap();
        let blocks_graph = AssetGraph::build(&blocks_manifest, p);
        refuse_publish_before_error_check(&blocks_manifest, &blocks_graph)
            .expect("sibling block creating staging.clean_regions must keep its exemption");
        refuse_conditional_check_reads_outer(&blocks_manifest, p, &blocks_graph)
            .expect("conditional check reading its own block's staging.clean_regions must pass");

        // Same sibling-block exemption when the first branch publishes via SQL COPY
        // (which records bare `clean_regions` in `guarded` rather than `staging.clean_regions`).
        std::fs::write(
            p.join("models/copy_clean.sql"),
            "COPY staging.clean_regions TO 's3://bucket/clean.parquet' (FORMAT PARQUET);\n",
        )
        .unwrap();
        let copy_blocks_yaml = "name: shop\nengine: duckdb\n\
            steps:\n  - name: summary\n    sql: models/summary.sql\n  \
            - name: first_branch\n    only_if: \"SELECT true\"\n    steps:\n      \
            - name: make_first\n        op: encrypt_column@1\n        with:\n          \
            input: region_summary\n          output: staging.clean_regions\n          \
            column: region\n          key_env: ARC_ENC_KEY\n      \
            - name: copy_first\n        sql: models/copy_clean.sql\n  \
            - name: second_branch\n    only_if: \"SELECT false\"\n    steps:\n      \
            - name: make_second\n        op: encrypt_column@1\n        with:\n          \
            input: region_summary\n          output: staging.clean_regions\n          \
            column: region\n          key_env: ARC_ENC_KEY\n      \
            - name: check_second\n        check: checks/clean_check.sql\n        \
            risk: bad rows\n";
        let copy_blocks_manifest = Manifest::from_yaml_str(copy_blocks_yaml).unwrap();
        let copy_blocks_graph = AssetGraph::build(&copy_blocks_manifest, p);
        refuse_publish_before_error_check(&copy_blocks_manifest, &copy_blocks_graph)
            .expect("SQL COPY sibling branch must also preserve the own-block exemption");
        refuse_conditional_check_reads_outer(&copy_blocks_manifest, p, &copy_blocks_graph)
            .expect("conditional check on sibling branch's staging.clean_regions must pass");

        // An operator creating `audit.region_summary` inside a conditional block must not
        // exempt a late check on the outer `region_summary` that was published earlier,
        // and the conditional check guard must refuse it as well.
        std::fs::write(
            p.join("checks/outer_summary.sql"),
            "SELECT region FROM region_summary WHERE amount < 0;\n",
        )
        .unwrap();
        let outer_yaml = "name: shop\nengine: duckdb\n\
            connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
            read_only: false\n\
            steps:\n  - name: summary\n    sql: models/summary.sql\n  \
            - name: send\n    op: database_write@1\n    with:\n      \
            table: region_summary\n      connection: app_db\n      \
            into: region_summary\n      mode: replace\n  \
            - name: audit_block\n    only_if: \"SELECT true\"\n    steps:\n      \
            - name: make_audit\n        op: encrypt_column@1\n        with:\n          \
            input: region_summary\n          output: audit.region_summary\n          \
            column: region\n          key_env: ARC_ENC_KEY\n      \
            - name: late_outer\n        check: checks/outer_summary.sql\n        \
            risk: bad outer rows\n";
        let outer_manifest = Manifest::from_yaml_str(outer_yaml).unwrap();
        let outer_graph = AssetGraph::build(&outer_manifest, p);
        let err = refuse_publish_before_error_check(&outer_manifest, &outer_graph)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("step 'send' publishes before the error check 'late_outer'"),
            "{err}"
        );
        let outer_err = refuse_conditional_check_reads_outer(&outer_manifest, p, &outer_graph)
            .unwrap_err()
            .to_string();
        assert!(
            outer_err.contains("check 'late_outer' reads 'region_summary'"),
            "{outer_err}"
        );

        // Even when no unconditional outer step creates bare `region_summary` (either
        // another conditional block makes it, or no step makes it), an operator creating
        // `audit.region_summary` in the block must not satisfy a check reading bare
        // `region_summary`.
        let bare_only_yaml = "name: shop\nengine: duckdb\n\
            steps:\n  - name: first_branch\n    only_if: \"SELECT true\"\n    steps:\n      \
            - name: make_plain\n        sql: models/summary.sql\n  \
            - name: audit_block\n    only_if: \"SELECT false\"\n    steps:\n      \
            - name: make_audit\n        op: encrypt_column@1\n        with:\n          \
            input: region_summary\n          output: audit.region_summary\n          \
            column: region\n          key_env: ARC_ENC_KEY\n      \
            - name: late_outer\n        check: checks/outer_summary.sql\n        \
            risk: bad outer rows\n";
        let bare_only_manifest = Manifest::from_yaml_str(bare_only_yaml).unwrap();
        let bare_only_graph = AssetGraph::build(&bare_only_manifest, p);
        let bare_err =
            refuse_conditional_check_reads_outer(&bare_only_manifest, p, &bare_only_graph)
                .unwrap_err()
                .to_string();
        assert!(
            bare_err.contains("check 'late_outer' reads 'region_summary'"),
            "{bare_err}"
        );

        // Conversely, an unconditional outer operator creating `raw.region_summary` must
        // not block a conditional block whose own SQL creates bare `region_summary` and
        // checks `region_summary`.
        let raw_outer_yaml = "name: shop\nengine: duckdb\n\
            steps:\n  - name: seed\n    sql: models/raw_extra.sql\n  \
            - name: make_raw\n    op: encrypt_column@1\n    with:\n      \
            input: raw_extra\n      output: raw.region_summary\n      \
            column: region\n      key_env: ARC_ENC_KEY\n  \
            - name: inner_branch\n    only_if: \"SELECT true\"\n    steps:\n      \
            - name: make_inner\n        sql: models/summary.sql\n      \
            - name: check_inner\n        check: checks/outer_summary.sql\n        \
            risk: bad inner rows\n";
        let raw_outer_manifest = Manifest::from_yaml_str(raw_outer_yaml).unwrap();
        let raw_outer_graph = AssetGraph::build(&raw_outer_manifest, p);
        refuse_conditional_check_reads_outer(&raw_outer_manifest, p, &raw_outer_graph)
            .expect("outer raw.region_summary must not clash with inner bare region_summary");

        // Changing only that check's SQL to read the outer `raw.region_summary` explicitly
        // must be refused even though the block creates bare `region_summary`.
        std::fs::write(
            p.join("checks/raw_outer_check.sql"),
            "SELECT region FROM raw.region_summary WHERE amount < 0;\n",
        )
        .unwrap();
        let raw_outer_read_yaml =
            raw_outer_yaml.replace("checks/outer_summary.sql", "checks/raw_outer_check.sql");
        let raw_outer_read_manifest = Manifest::from_yaml_str(&raw_outer_read_yaml).unwrap();
        let raw_outer_read_graph = AssetGraph::build(&raw_outer_read_manifest, p);
        let raw_err = refuse_conditional_check_reads_outer(
            &raw_outer_read_manifest,
            p,
            &raw_outer_read_graph,
        )
        .unwrap_err()
        .to_string();
        assert!(
            raw_err.contains("check 'check_inner' reads 'region_summary'"),
            "{raw_err}"
        );

        // Opposite conditional blocks where one creates `staging.clean_regions` with an
        // operator and the other creates `staging.clean_regions` with SQL (recorded under
        // bare `clean_regions`) and checks it must pass `refuse_conditional_check_reads_outer`.
        std::fs::write(
            p.join("models/make_staging_sql.sql"),
            "CREATE OR REPLACE TABLE staging.clean_regions AS SELECT 'north' AS region, 10 AS amount;\n",
        )
        .unwrap();
        let mixed_sibling_yaml = "name: shop\nengine: duckdb\n\
            steps:\n  - name: summary\n    sql: models/summary.sql\n  \
            - name: first_branch\n    only_if: \"SELECT true\"\n    steps:\n      \
            - name: make_first\n        op: encrypt_column@1\n        with:\n          \
            input: region_summary\n          output: staging.clean_regions\n          \
            column: region\n          key_env: ARC_ENC_KEY\n  \
            - name: second_branch\n    only_if: \"SELECT false\"\n    steps:\n      \
            - name: make_second_sql\n        sql: models/make_staging_sql.sql\n      \
            - name: check_second\n        check: checks/clean_check.sql\n        \
            risk: bad rows\n";
        let mixed_sibling_manifest = Manifest::from_yaml_str(mixed_sibling_yaml).unwrap();
        let mixed_sibling_graph = AssetGraph::build(&mixed_sibling_manifest, p);
        refuse_conditional_check_reads_outer(&mixed_sibling_manifest, p, &mixed_sibling_graph)
            .expect(
                "sibling conditional SQL and operator branches for staging.clean_regions must pass",
            );

        // A conditional block creating bare `region_summary` via SQL and checking
        // `raw.region_summary` produced by ANOTHER conditional block (whether via an
        // operator or via SQL) must still be refused, even if the block mutates
        // `raw.region_summary` in place with INSERT.
        std::fs::write(
            p.join("models/make_raw_sql.sql"),
            "CREATE OR REPLACE TABLE raw.region_summary AS SELECT 'north' AS region, 10 AS amount;\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/insert_raw_sql.sql"),
            "INSERT INTO raw.region_summary VALUES ('south', 5);\n",
        )
        .unwrap();
        let cross_schema_sibling_yaml = "name: shop\nengine: duckdb\n\
            steps:\n  - name: seed\n    sql: models/raw_extra.sql\n  \
            - name: raw_branch\n    only_if: \"SELECT true\"\n    steps:\n      \
            - name: make_raw\n        op: encrypt_column@1\n        with:\n          \
            input: raw_extra\n          output: raw.region_summary\n          \
            column: region\n          key_env: ARC_ENC_KEY\n  \
            - name: inner_branch\n    only_if: \"SELECT false\"\n    steps:\n      \
            - name: make_bare\n        sql: models/summary.sql\n      \
            - name: check_inner\n        check: checks/raw_outer_check.sql\n        \
            risk: bad rows\n";
        let cross_schema_manifest = Manifest::from_yaml_str(cross_schema_sibling_yaml).unwrap();
        let cross_schema_graph = AssetGraph::build(&cross_schema_manifest, p);
        let cross_err = refuse_conditional_check_reads_outer(
            &cross_schema_manifest,
            p,
            &cross_schema_graph,
        )
        .expect_err("conditional check reading another conditional block's raw.region_summary must be refused")
        .to_string();
        assert!(
            cross_err.contains("check 'check_inner' reads 'region_summary'"),
            "{cross_err}"
        );

        let mutate_raw_sibling_yaml = "name: shop\nengine: duckdb\n\
            steps:\n  - name: seed\n    sql: models/raw_extra.sql\n  \
            - name: raw_branch\n    only_if: \"SELECT true\"\n    steps:\n      \
            - name: make_raw\n        op: encrypt_column@1\n        with:\n          \
            input: raw_extra\n          output: raw.region_summary\n          \
            column: region\n          key_env: ARC_ENC_KEY\n  \
            - name: inner_branch\n    only_if: \"SELECT false\"\n    steps:\n      \
            - name: make_bare\n        sql: models/summary.sql\n      \
            - name: mutate_raw\n        sql: models/insert_raw_sql.sql\n      \
            - name: check_inner\n        check: checks/raw_outer_check.sql\n        \
            risk: bad rows\n";
        let mutate_raw_manifest = Manifest::from_yaml_str(mutate_raw_sibling_yaml).unwrap();
        let mutate_raw_graph = AssetGraph::build(&mutate_raw_manifest, p);
        let mutate_err = refuse_conditional_check_reads_outer(
            &mutate_raw_manifest,
            p,
            &mutate_raw_graph,
        )
        .expect_err(
            "in-place INSERT into outer raw.region_summary must not satisfy conditional check",
        )
        .to_string();
        assert!(
            mutate_err.contains("check 'check_inner' reads 'region_summary'"),
            "{mutate_err}"
        );

        let sql_sibling_yaml = "name: shop\nengine: duckdb\n\
            steps:\n  - name: seed\n    sql: models/raw_extra.sql\n  \
            - name: raw_branch\n    only_if: \"SELECT true\"\n    steps:\n      \
            - name: make_raw_sql\n        sql: models/make_raw_sql.sql\n  \
            - name: inner_branch\n    only_if: \"SELECT false\"\n    steps:\n      \
            - name: make_bare\n        sql: models/summary.sql\n      \
            - name: check_inner\n        check: checks/raw_outer_check.sql\n        \
            risk: bad rows\n";
        let sql_sibling_manifest = Manifest::from_yaml_str(sql_sibling_yaml).unwrap();
        let sql_sibling_graph = AssetGraph::build(&sql_sibling_manifest, p);
        let sql_sibling_err = refuse_conditional_check_reads_outer(
            &sql_sibling_manifest,
            p,
            &sql_sibling_graph,
        )
        .expect_err("conditional check reading another conditional SQL block's raw.region_summary must be refused")
        .to_string();
        assert!(
            sql_sibling_err.contains("check 'check_inner' reads 'region_summary'"),
            "{sql_sibling_err}"
        );

        // Passthrough SQL steps always land in local `main.<target_table>`, so:
        // (a) a bare SELECT passthrough step checked as `main.<step>` inside the same
        // conditional block must pass; and
        // (b) a passthrough `CREATE TABLE raw.region_summary AS SELECT ...` step (which
        // lands as `main.region_summary`, not `raw.region_summary`) must NOT satisfy a
        // check reading another conditional block's `raw.region_summary`.
        std::fs::write(
            p.join("models/passthrough_select.sql"),
            "SELECT region, amount FROM remote_orders;\n",
        )
        .unwrap();
        std::fs::write(
            p.join("checks/main_passthrough_check.sql"),
            "SELECT region FROM main.pull_orders WHERE amount < 0;\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/passthrough_create_raw.sql"),
            "CREATE TABLE raw.region_summary AS SELECT region, amount FROM remote_orders;\n",
        )
        .unwrap();
        let passthrough_main_yaml = "name: shop\nengine: duckdb\n\
            connections:\n  warehouse:\n    type: postgres\n    host: db.example\n    \
            database: app\n\
            steps:\n  - name: pull_branch\n    only_if: \"SELECT true\"\n    steps:\n      \
            - name: pull_orders\n        connection: warehouse\n        \
            sql: models/passthrough_select.sql\n      \
            - name: check_pull\n        check: checks/main_passthrough_check.sql\n        \
            risk: bad rows\n";
        let passthrough_main_manifest = Manifest::from_yaml_str(passthrough_main_yaml).unwrap();
        let passthrough_main_graph = AssetGraph::build(&passthrough_main_manifest, p);
        refuse_conditional_check_reads_outer(
            &passthrough_main_manifest,
            p,
            &passthrough_main_graph,
        )
        .expect("check reading main.<step> after bare SELECT passthrough step must pass");

        let passthrough_raw_yaml = "name: shop\nengine: duckdb\n\
            connections:\n  warehouse:\n    type: postgres\n    host: db.example\n    \
            database: app\n\
            steps:\n  - name: seed\n    sql: models/raw_extra.sql\n  \
            - name: raw_branch\n    only_if: \"SELECT true\"\n    steps:\n      \
            - name: make_raw\n        op: encrypt_column@1\n        with:\n          \
            input: raw_extra\n          output: raw.region_summary\n          \
            column: region\n          key_env: ARC_ENC_KEY\n  \
            - name: inner_branch\n    only_if: \"SELECT false\"\n    steps:\n      \
            - name: pull_raw\n        connection: warehouse\n        \
            sql: models/passthrough_create_raw.sql\n      \
            - name: check_inner\n        check: checks/raw_outer_check.sql\n        \
            risk: bad rows\n";
        let passthrough_raw_manifest = Manifest::from_yaml_str(passthrough_raw_yaml).unwrap();
        let passthrough_raw_graph = AssetGraph::build(&passthrough_raw_manifest, p);
        let passthrough_raw_err = refuse_conditional_check_reads_outer(
            &passthrough_raw_manifest,
            p,
            &passthrough_raw_graph,
        )
        .expect_err("passthrough CREATE TABLE raw.region_summary lands in main, not raw")
        .to_string();
        assert!(
            passthrough_raw_err.contains("check 'check_inner' reads 'region_summary'"),
            "{passthrough_raw_err}"
        );

        // Checks that read both bare `region_summary` and `staging.region_summary` require
        // BOTH to be created in the conditional block: creating bare `region_summary` (via
        // bare SQL, `main.region_summary` SQL, or a passthrough step) plus
        // `staging.region_summary` must pass, while creating only `staging.region_summary`
        // must be refused. Also a check reading `main.region_summary` after bare SQL
        // creation must pass.
        std::fs::write(
            p.join("models/make_staging_region.sql"),
            "CREATE OR REPLACE TABLE staging.region_summary AS SELECT 'north' AS region, 10 AS amount;\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/make_main_region.sql"),
            "CREATE OR REPLACE TABLE main.region_summary AS SELECT 'north' AS region, 10 AS amount;\n",
        )
        .unwrap();
        std::fs::write(
            p.join("checks/join_bare_and_staging.sql"),
            "SELECT a.region FROM region_summary a JOIN staging.region_summary b \
             ON a.region = b.region WHERE a.amount < 0;\n",
        )
        .unwrap();
        std::fs::write(
            p.join("checks/main_region_check.sql"),
            "SELECT region FROM main.region_summary WHERE amount < 0;\n",
        )
        .unwrap();

        let join_bare_sql_yaml = "name: shop\nengine: duckdb\n\
            steps:\n  - name: b\n    only_if: \"SELECT true\"\n    steps:\n      \
            - name: make_bare\n        sql: models/summary.sql\n      \
            - name: make_staging\n        sql: models/make_staging_region.sql\n      \
            - name: check_join\n        check: checks/join_bare_and_staging.sql\n        \
            risk: bad rows\n";
        let m = Manifest::from_yaml_str(join_bare_sql_yaml).unwrap();
        let g = AssetGraph::build(&m, p);
        refuse_conditional_check_reads_outer(&m, p, &g)
            .expect("block creating bare and staging.region_summary via SQL must pass join check");

        let join_main_sql_yaml =
            join_bare_sql_yaml.replace("models/summary.sql", "models/make_main_region.sql");
        let m = Manifest::from_yaml_str(&join_main_sql_yaml).unwrap();
        let g = AssetGraph::build(&m, p);
        refuse_conditional_check_reads_outer(&m, p, &g).expect(
            "block creating main.region_summary and staging.region_summary must pass join check",
        );

        let join_passthrough_yaml = "name: shop\nengine: duckdb\n\
            connections:\n  warehouse:\n    type: postgres\n    host: db.example\n    \
            database: app\n\
            steps:\n  - name: b\n    only_if: \"SELECT true\"\n    steps:\n      \
            - name: region_summary\n        connection: warehouse\n        \
            sql: models/passthrough_select.sql\n      \
            - name: make_staging\n        sql: models/make_staging_region.sql\n      \
            - name: check_join\n        check: checks/join_bare_and_staging.sql\n        \
            risk: bad rows\n";
        let m = Manifest::from_yaml_str(join_passthrough_yaml).unwrap();
        let g = AssetGraph::build(&m, p);
        refuse_conditional_check_reads_outer(&m, p, &g)
            .expect("block creating region_summary via passthrough and staging.region_summary must pass join check");

        let join_missing_bare_yaml = "name: shop\nengine: duckdb\n\
            steps:\n  - name: b\n    only_if: \"SELECT true\"\n    steps:\n      \
            - name: make_staging\n        sql: models/make_staging_region.sql\n      \
            - name: check_join\n        check: checks/join_bare_and_staging.sql\n        \
            risk: bad rows\n";
        let m = Manifest::from_yaml_str(join_missing_bare_yaml).unwrap();
        let g = AssetGraph::build(&m, p);
        let missing_bare_err = refuse_conditional_check_reads_outer(&m, p, &g)
            .expect_err("block creating only staging.region_summary must refuse join reading bare region_summary")
            .to_string();
        assert!(
            missing_bare_err.contains("check 'check_join' reads 'region_summary'"),
            "{missing_bare_err}"
        );

        let main_from_bare_sql_yaml = "name: shop\nengine: duckdb\n\
            steps:\n  - name: b\n    only_if: \"SELECT true\"\n    steps:\n      \
            - name: make_bare\n        sql: models/summary.sql\n      \
            - name: check_main\n        check: checks/main_region_check.sql\n        \
            risk: bad rows\n";
        let m = Manifest::from_yaml_str(main_from_bare_sql_yaml).unwrap();
        let g = AssetGraph::build(&m, p);
        refuse_conditional_check_reads_outer(&m, p, &g).expect(
            "block creating bare region_summary via SQL must pass check on main.region_summary",
        );
    }
}
