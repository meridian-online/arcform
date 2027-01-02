//! DuckDB table operations for `for_each` blocks: reading a list from a table or file,
//! and writing the `<block>_items` table after a list runs.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde_json::Value;

use crate::block::{Item, RESERVED_ITEMS_COLUMNS, items_table, list_table_query};
use crate::error::{Error, Result};
use crate::manifest::Step;

/// What a run remembers for one item of a `for_each` block, written into `<block>_items`
/// and kept for re-runs.
#[derive(Debug, Clone)]
pub(crate) struct ItemState {
    pub(crate) key: String,
    pub(crate) values: IndexMap<String, Value>,
    pub(crate) outcome: String,
    pub(crate) failed_step: Option<String>,
    pub(crate) message: Option<String>,
    pub(crate) attempts: u32,
    pub(crate) asked_at: Option<String>,
    /// `(relative_path, content_hash)` for files/directories this item wrote.
    #[allow(dead_code)]
    pub(crate) files: Vec<(String, String)>,
}

/// Quote a single SQL identifier with double quotes, doubling any internal `"`.
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// DuckDB prelude prepended to every SQL and check step that runs for an item of a
/// `for_each` list: creates the per-item scratch schema `_arcform_item` and puts it ahead
/// of `main` on `search_path` so unqualified tables land in `_arcform_item` while earlier
/// tables in `main` remain readable.
pub(crate) fn item_prelude() -> &'static str {
    "CREATE SCHEMA IF NOT EXISTS _arcform_item;\nSET search_path='_arcform_item,main';"
}

/// Drop the `_arcform_item` scratch schema (and every table or view inside it), called
/// before each item's SQL runs and at the end of a list block so no half-finished item can
/// leak into the next item or survive after the block.
pub(crate) fn clear_item(db: &Path) -> Result<()> {
    if !db.exists() {
        return Ok(());
    }
    let conn = crate::scratch_duckdb::open(db).map_err(|e| {
        Error::StateBackend(format!(
            "could not open database {} to clear item scratch schema: {e}",
            db.display()
        ))
    })?;
    conn.execute_batch("DROP SCHEMA IF EXISTS _arcform_item CASCADE;")
        .map_err(|e| {
            Error::StateBackend(format!(
                "could not clear item scratch schema in {}: {e}",
                db.display()
            ))
        })?;
    Ok(())
}

/// Deadline and per-producer remaining step budgets for interrupting in-process
/// live-view evaluation inside [`keep_item`] when a producing step's timeout or the
/// top-level pipeline deadline expires.
#[derive(Debug, Clone)]
pub(crate) struct KeepTimeouts {
    pub(crate) pipeline_deadline: Option<Instant>,
    pub(crate) pipeline_start: Instant,
    /// Remaining `timeout_sec` budget per SQL step name, measured when that step finished
    /// so later unrelated steps of the item do not consume an earlier SQL step's budget.
    pub(crate) producer_budgets: HashMap<String, Duration>,
}

/// Run `work` on `conn`, interrupting `conn` if `deadline` elapses before `settling` is set.
fn within_deadline<T, E>(
    conn: &duckdb::Connection,
    deadline: Option<Instant>,
    settling: &Arc<AtomicBool>,
    work: impl FnOnce() -> std::result::Result<T, E>,
) -> std::result::Result<T, E> {
    let Some(deadline) = deadline else {
        return work();
    };
    let handle = conn.interrupt_handle();
    let settling = Arc::clone(settling);
    let (done, wait) = mpsc::channel::<()>();
    let mut pause = deadline.saturating_duration_since(Instant::now());
    let watcher = std::thread::spawn(move || {
        while wait.recv_timeout(pause) == Err(mpsc::RecvTimeoutError::Timeout)
            && !settling.load(Ordering::SeqCst)
        {
            handle.interrupt();
            pause = Duration::from_millis(100);
        }
    });
    let result = work();
    drop(done);
    let _ = watcher.join();
    result
}

/// Ensure the `_arcform_blocks` schema and its metadata tables exist in `conn`.
fn ensure_blocks_schema(conn: &duckdb::Connection, block_name: &str) -> Result<()> {
    conn.execute_batch(
        "CREATE SCHEMA IF NOT EXISTS _arcform_blocks;\n\
         CREATE TABLE IF NOT EXISTS _arcform_blocks._arcform_block_tables (\n\
             block VARCHAR NOT NULL,\n\
             table_key VARCHAR NOT NULL,\n\
             table_name VARCHAR NOT NULL,\n\
             shape VARCHAR NOT NULL,\n\
             storage_name VARCHAR NOT NULL,\n\
             PRIMARY KEY (block, table_key, shape)\n\
         );\n\
         CREATE TABLE IF NOT EXISTS _arcform_blocks._arcform_block_items (\n\
             block VARCHAR NOT NULL,\n\
             table_key VARCHAR NOT NULL,\n\
             item_key VARCHAR NOT NULL,\n\
             shape VARCHAR NOT NULL,\n\
             col_order VARCHAR DEFAULT '',\n\
             PRIMARY KEY (block, table_key, item_key)\n\
         );\n\
         ALTER TABLE _arcform_blocks._arcform_block_items \
             ADD COLUMN IF NOT EXISTS col_order VARCHAR DEFAULT '';",
    )
    .map_err(|e| Error::BlockFailed {
        step: block_name.to_string(),
        reason: format!("block '{block_name}': could not initialize block staging schema: {e}"),
    })
}

/// Return `(column_name, column_type)` in ordinal order for `schema.table`.
fn describe_relation(
    conn: &duckdb::Connection,
    schema: &str,
    table: &str,
    block_name: &str,
) -> Result<Vec<(String, String)>> {
    describe_relation_for(conn, schema, table, block_name, block_name)
}

/// Return `(column_name, column_type)` in ordinal order for `schema.table`, attributing
/// any `BlockFailed` error to `step_name` while naming `block_name` in the reason text.
fn describe_relation_for(
    conn: &duckdb::Connection,
    schema: &str,
    table: &str,
    block_name: &str,
    step_name: &str,
) -> Result<Vec<(String, String)>> {
    let sql = format!(
        "SELECT column_name, column_type FROM (DESCRIBE {}.{})",
        quote_ident(schema),
        quote_ident(table)
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| Error::BlockFailed {
        step: step_name.to_string(),
        reason: format!("block '{block_name}': could not describe '{schema}.{table}': {e}"),
    })?;
    let mut rows = stmt.query([]).map_err(|e| Error::BlockFailed {
        step: step_name.to_string(),
        reason: format!("block '{block_name}': could not describe '{schema}.{table}': {e}"),
    })?;
    let mut cols = Vec::new();
    while let Some(row) = rows.next().map_err(|e| Error::BlockFailed {
        step: step_name.to_string(),
        reason: format!("block '{block_name}': could not read schema of '{schema}.{table}': {e}"),
    })? {
        let name: String = row.get(0).map_err(|e| Error::BlockFailed {
            step: step_name.to_string(),
            reason: format!("block '{block_name}': could not read column name of '{table}': {e}"),
        })?;
        let ty: String = row.get(1).map_err(|e| Error::BlockFailed {
            step: step_name.to_string(),
            reason: format!("block '{block_name}': could not read column type of '{table}': {e}"),
        })?;
        cols.push((name, ty));
    }
    Ok(cols)
}

/// Short deterministic hash of a table's list key (encoded as a distinct leading entry so
/// switching `for_each.key` to another column of the same type always produces a new shape)
/// and sorted non-key column names (lowercased) and DuckDB types.
fn shape_hash(list_key: &str, non_key_cols: &[(String, String)]) -> String {
    let mut pairs: Vec<(String, String)> = Vec::with_capacity(non_key_cols.len());
    for (name, ty) in non_key_cols {
        pairs.push((name.to_lowercase(), ty.clone()));
    }
    pairs.sort();
    let mut buf = format!("key\x1f{}\n", list_key.to_lowercase());
    for (name, ty) in pairs {
        buf.push_str(&name);
        buf.push('\x1f');
        buf.push_str(&ty);
        buf.push('\n');
    }
    crate::state::content_hash(buf.as_bytes())[..16].to_string()
}

/// Return the lowercased names of persistent tables and views currently present in
/// `_arcform_item`.
pub(crate) fn item_relation_names(db: &Path, step_name: &str) -> Result<HashSet<String>> {
    if !db.exists() {
        return Ok(HashSet::new());
    }
    let conn = crate::scratch_duckdb::open(db).map_err(|e| Error::BlockFailed {
        step: step_name.to_string(),
        reason: format!(
            "step '{step_name}': could not open database {} to inspect item relations: {e}",
            db.display()
        ),
    })?;
    let mut stmt = conn
        .prepare(
            "SELECT table_name FROM duckdb_tables() \
             WHERE database_name = current_database() AND schema_name = '_arcform_item' \
               AND NOT internal AND NOT temporary \
             UNION ALL \
             SELECT view_name FROM duckdb_views() \
             WHERE database_name = current_database() AND schema_name = '_arcform_item' \
               AND NOT internal AND NOT temporary",
        )
        .map_err(|e| Error::BlockFailed {
            step: step_name.to_string(),
            reason: format!("step '{step_name}': could not list item relations: {e}"),
        })?;
    let mut rows = stmt.query([]).map_err(|e| Error::BlockFailed {
        step: step_name.to_string(),
        reason: format!("step '{step_name}': could not list item relations: {e}"),
    })?;
    let mut relations = HashSet::new();
    while let Some(row) = rows.next().map_err(|e| Error::BlockFailed {
        step: step_name.to_string(),
        reason: format!("step '{step_name}': could not read item relation name: {e}"),
    })? {
        let name: String = row.get(0).map_err(|e| Error::BlockFailed {
            step: step_name.to_string(),
            reason: format!("step '{step_name}': could not read item relation name: {e}"),
        })?;
        relations.insert(name.to_lowercase());
    }
    Ok(relations)
}

/// Copy every non-scratch table and view that `item` created in `_arcform_item` into keyed
/// shape tables under `_arcform_blocks`, replacing any rows `item` left from an earlier run
/// in one transaction.
///
/// Returns `Ok(true)` if any tables were written or cleaned up in `_arcform_blocks`, and
/// `Ok(false)` when neither `_arcform_item` nor `_arcform_blocks` held tables for `item`.
pub(crate) fn keep_item(
    db: &Path,
    block: &Step,
    item: &Item,
    table_producers: &HashMap<String, String>,
    forbidden_tables: &HashSet<String>,
    timeouts: Option<&KeepTimeouts>,
) -> Result<bool> {
    if !db.exists() {
        return Ok(false);
    }
    let conn = crate::scratch_duckdb::open(db).map_err(|e| Error::BlockFailed {
        step: block.name.clone(),
        reason: format!(
            "block '{}': could not open database {} to keep item '{}': {e}",
            block.name,
            db.display(),
            item.key
        ),
    })?;

    // Discover non-scratch tables and views currently in `_arcform_item`.
    let mut item_tables: Vec<String> = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT table_name FROM duckdb_tables() \
                 WHERE database_name = current_database() AND schema_name = '_arcform_item' \
                   AND NOT internal AND NOT temporary \
                 UNION ALL \
                 SELECT view_name FROM duckdb_views() \
                 WHERE database_name = current_database() AND schema_name = '_arcform_item' \
                   AND NOT internal AND NOT temporary \
                 ORDER BY 1",
            )
            .map_err(|e| Error::BlockFailed {
                step: block.name.clone(),
                reason: format!(
                    "block '{}': could not list item tables for '{}': {e}",
                    block.name, item.key
                ),
            })?;
        let mut rows = stmt.query([]).map_err(|e| Error::BlockFailed {
            step: block.name.clone(),
            reason: format!(
                "block '{}': could not list item tables for '{}': {e}",
                block.name, item.key
            ),
        })?;
        while let Some(row) = rows.next().map_err(|e| Error::BlockFailed {
            step: block.name.clone(),
            reason: format!(
                "block '{}': could not read item table name for '{}': {e}",
                block.name, item.key
            ),
        })? {
            let name: String = row.get(0).map_err(|e| Error::BlockFailed {
                step: block.name.clone(),
                reason: format!(
                    "block '{}': could not read item table name for '{}': {e}",
                    block.name, item.key
                ),
            })?;
            if !name
                .to_lowercase()
                .starts_with(crate::introspect::SCRATCH_PREFIX)
            {
                item_tables.push(name);
            }
        }
    }

    let has_meta: bool = conn
        .query_row(
            "SELECT count(*) > 0 FROM information_schema.tables \
             WHERE table_catalog = current_database() \
               AND table_schema = '_arcform_blocks' \
               AND table_name = '_arcform_block_items'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| Error::BlockFailed {
            step: block.name.clone(),
            reason: format!(
                "block '{}': could not check staging metadata for '{}': {e}",
                block.name, item.key
            ),
        })?;
    if item_tables.is_empty() && !has_meta {
        return Ok(false);
    }

    // Match the execution search path so views inside `_arcform_item` resolve unqualified
    // references to tables in `_arcform_item` before falling back to `main`.
    if !item_tables.is_empty() {
        conn.execute_batch("SET search_path='_arcform_item,main';")
            .map_err(|e| Error::BlockFailed {
                step: block.name.clone(),
                reason: format!(
                    "block '{}': could not set search_path to keep item '{}': {e}",
                    block.name, item.key
                ),
            })?;
    }

    let list_key = block
        .for_each
        .as_ref()
        .map(|f| f.key.as_str())
        .unwrap_or("item");

    struct PreparedTable {
        table_name: String,
        table_key: String,
        shape: String,
        non_key_cols: Vec<String>,
    }

    // Inspect and validate every table before modifying `_arcform_blocks`.
    let mut prepared: Vec<PreparedTable> = Vec::with_capacity(item_tables.len());
    let mut remaining_budgets: HashMap<String, Duration> = timeouts
        .map(|t| t.producer_budgets.clone())
        .unwrap_or_default();
    let pipeline_deadline = timeouts.and_then(|t| t.pipeline_deadline);
    let pipeline_start = timeouts.map_or_else(Instant::now, |t| t.pipeline_start);
    let settling = Arc::new(AtomicBool::new(false));
    let deadline_for =
        |producer: &str, budgets: &HashMap<String, Duration>| -> (Option<Instant>, bool) {
            let step_dl = budgets
                .get(producer)
                .and_then(|b| Instant::now().checked_add(*b));
            match (pipeline_deadline, step_dl) {
                (Some(p), Some(s)) if p <= s => (Some(p), true),
                (Some(p), None) => (Some(p), true),
                (_, Some(s)) => (Some(s), false),
                (None, None) => (None, false),
            }
        };
    let timeout_error = |producer: &str,
                         dl: Option<Instant>,
                         is_pipeline: bool,
                         e: duckdb::Error,
                         fallback_msg: String|
     -> Error {
        if let Some(limit) = dl
            && Instant::now() >= limit
        {
            if is_pipeline {
                return Error::PipelineTimeout {
                    step: producer.to_string(),
                    elapsed_sec: pipeline_start.elapsed().as_secs_f64(),
                };
            }
            return Error::StepTimeout {
                step: producer.to_string(),
            };
        }
        Error::BlockFailed {
            step: producer.to_string(),
            reason: format!("{fallback_msg}: {e}"),
        }
    };
    for tbl in &item_tables {
        let lower = tbl.to_lowercase();
        let producer = table_producers
            .get(&lower)
            .map(String::as_str)
            .unwrap_or(&block.name);
        if crate::block::is_reserved_internal_table(&lower) {
            return Err(Error::BlockFailed {
                step: producer.to_string(),
                reason: format!("step '{producer}' writes reserved internal table '{tbl}'"),
            });
        }
        if forbidden_tables.contains(&lower) {
            return Err(Error::BlockFailed {
                step: producer.to_string(),
                reason: format!(
                    "block '{}': step '{producer}' writes table '{tbl}', which collides with an \
                     outside or reserved table",
                    block.name
                ),
            });
        }
        let cols = describe_relation_for(&conn, "_arcform_item", tbl, &block.name, producer)?;
        let mut existing_key_col: Option<String> = None;
        let mut non_key_with_types: Vec<(String, String)> = Vec::with_capacity(cols.len());
        let mut non_key_cols: Vec<String> = Vec::with_capacity(cols.len());
        for (col_name, col_type) in cols {
            if col_name.eq_ignore_ascii_case(list_key) {
                existing_key_col = Some(col_name);
            } else {
                non_key_cols.push(col_name.clone());
                non_key_with_types.push((col_name, col_type));
            }
        }
        if let Some(ref key_col) = existing_key_col {
            let check_sql = format!(
                "SELECT count(*) FROM _arcform_item.{} \
                 WHERE {} IS NULL OR CAST({} AS VARCHAR) <> ?1",
                quote_ident(tbl),
                quote_ident(key_col),
                quote_ident(key_col)
            );
            let q_start = Instant::now();
            let (q_dl, q_is_pipe) = deadline_for(producer, &remaining_budgets);
            let bad: i64 = within_deadline(&conn, q_dl, &settling, || {
                conn.query_row(&check_sql, [&item.key], |r| r.get(0))
            })
            .map_err(|e| {
                timeout_error(
                    producer,
                    q_dl,
                    q_is_pipe,
                    e,
                    format!(
                        "block '{}': could not check key column '{key_col}' of '{tbl}'",
                        block.name
                    ),
                )
            })?;
            if let Some(budget) = remaining_budgets.get_mut(producer) {
                *budget = budget.saturating_sub(q_start.elapsed());
            }
            if bad > 0 {
                return Err(Error::BlockFailed {
                    step: producer.to_string(),
                    reason: format!(
                        "'{tbl}' already has a column '{key_col}' that doesn't hold the item's \
                         key: rename it in {producer}"
                    ),
                });
            }
        }
        let shape = shape_hash(list_key, &non_key_with_types);
        prepared.push(PreparedTable {
            table_name: tbl.clone(),
            table_key: lower,
            shape,
            non_key_cols,
        });
    }

    ensure_blocks_schema(&conn, &block.name)?;

    // If the item created no tables and has no prior rows in `_arcform_blocks`, nothing to do.
    let prior_item_tables: Vec<String> = {
        let mut stmt = conn
            .prepare(
                "SELECT table_key FROM _arcform_blocks._arcform_block_items \
                 WHERE block = ?1 AND item_key = ?2",
            )
            .map_err(|e| Error::BlockFailed {
                step: block.name.clone(),
                reason: format!(
                    "block '{}': could not read prior item tables for '{}': {e}",
                    block.name, item.key
                ),
            })?;
        stmt.query_map([&block.name, &item.key], |r| r.get::<_, String>(0))
            .map_err(|e| Error::BlockFailed {
                step: block.name.clone(),
                reason: format!(
                    "block '{}': could not read prior item tables for '{}': {e}",
                    block.name, item.key
                ),
            })?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| Error::BlockFailed {
                step: block.name.clone(),
                reason: format!(
                    "block '{}': could not read prior item tables for '{}': {e}",
                    block.name, item.key
                ),
            })?
    };
    if prepared.is_empty() && prior_item_tables.is_empty() {
        return Ok(false);
    }

    let map_err_step = |step: &str, action: &str, e: duckdb::Error| Error::BlockFailed {
        step: step.to_string(),
        reason: format!(
            "block '{}': failed to {action} for item '{}': {e}",
            block.name, item.key
        ),
    };
    let map_err = |action: &str, e: duckdb::Error| map_err_step(&block.name, action, e);

    conn.execute_batch("BEGIN TRANSACTION;")
        .map_err(|e| map_err("start transaction", e))?;

    let keep_res = (|| -> Result<()> {
        let list_key_q = quote_ident(list_key);

        // Load all existing storage names across blocks so we never collide on storage_name.
        let mut used_storage: HashSet<String> = HashSet::new();
        let mut block_shapes: HashMap<(String, String), String> = HashMap::new();
        let mut table_storages: HashMap<String, Vec<String>> = HashMap::new();
        {
            let mut stmt = conn
                .prepare(
                    "SELECT block, table_key, shape, storage_name \
                     FROM _arcform_blocks._arcform_block_tables",
                )
                .map_err(|e| map_err("read staging metadata", e))?;
            let mut rows = stmt
                .query([])
                .map_err(|e| map_err("read staging metadata", e))?;
            while let Some(row) = rows
                .next()
                .map_err(|e| map_err("read staging metadata", e))?
            {
                let b: String = row.get(0).map_err(|e| map_err("read block", e))?;
                let tk: String = row.get(1).map_err(|e| map_err("read table_key", e))?;
                let sh: String = row.get(2).map_err(|e| map_err("read shape", e))?;
                let st: String = row.get(3).map_err(|e| map_err("read storage_name", e))?;
                used_storage.insert(st.to_lowercase());
                if b == block.name {
                    block_shapes.insert((tk.clone(), sh), st.clone());
                    table_storages.entry(tk).or_default().push(st);
                }
            }
        }

        let current_table_keys: HashSet<&str> =
            prepared.iter().map(|p| p.table_key.as_str()).collect();

        // Remove this item from any table this block previously kept for it that it no
        // longer creates.
        for old_tk in &prior_item_tables {
            if current_table_keys.contains(old_tk.as_str()) {
                continue;
            }
            if let Some(storages) = table_storages.get(old_tk) {
                for st in storages {
                    let cols = describe_relation(&conn, "_arcform_blocks", st, &block.name)?;
                    if let Some((key_col, _)) = cols.first() {
                        conn.execute(
                            &format!(
                                "DELETE FROM _arcform_blocks.{} WHERE {} = ?1",
                                quote_ident(st),
                                quote_ident(key_col)
                            ),
                            [&item.key],
                        )
                        .map_err(|e| map_err("delete stale item rows", e))?;
                    }
                }
            }
            conn.execute(
                "DELETE FROM _arcform_blocks._arcform_block_items \
                 WHERE block = ?1 AND table_key = ?2 AND item_key = ?3",
                [&block.name, old_tk, &item.key],
            )
            .map_err(|e| map_err("delete stale item metadata", e))?;
        }

        for tbl in &prepared {
            // Delete this item's prior rows across every shape of this table.
            if let Some(storages) = table_storages.get(&tbl.table_key) {
                for st in storages {
                    let cols = describe_relation(&conn, "_arcform_blocks", st, &block.name)?;
                    if let Some((key_col, _)) = cols.first() {
                        conn.execute(
                            &format!(
                                "DELETE FROM _arcform_blocks.{} WHERE {} = ?1",
                                quote_ident(st),
                                quote_ident(key_col)
                            ),
                            [&item.key],
                        )
                        .map_err(|e| map_err("delete old item rows", e))?;
                    }
                }
            }

            let non_key_select = if tbl.non_key_cols.is_empty() {
                String::new()
            } else {
                format!(
                    ", {}",
                    tbl.non_key_cols
                        .iter()
                        .map(|c| quote_ident(c))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };

            let producer = table_producers
                .get(&tbl.table_key)
                .map(String::as_str)
                .unwrap_or(&block.name);
            let storage = if let Some(existing) =
                block_shapes.get(&(tbl.table_key.clone(), tbl.shape.clone()))
            {
                existing.clone()
            } else {
                let base = format!("{}__{}__{}", block.name, tbl.table_name, tbl.shape);
                let candidate = if !used_storage.contains(&base.to_lowercase()) {
                    base
                } else {
                    let disambig = &crate::state::content_hash(
                        format!("{}\0{}", block.name, tbl.table_key).as_bytes(),
                    )[..8];
                    format!("{base}_{disambig}")
                };
                used_storage.insert(candidate.to_lowercase());
                let create_sql = format!(
                    "CREATE TABLE _arcform_blocks.{} AS \
                     SELECT CAST('' AS VARCHAR) AS {list_key_q}{non_key_select} \
                     FROM _arcform_item.{} WHERE false",
                    quote_ident(&candidate),
                    quote_ident(&tbl.table_name),
                );
                conn.execute(&create_sql, [])
                    .map_err(|e| map_err_step(producer, "create staging shape table", e))?;
                conn.execute(
                    "INSERT INTO _arcform_blocks._arcform_block_tables \
                     (block, table_key, table_name, shape, storage_name) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    [
                        &block.name,
                        &tbl.table_key,
                        &tbl.table_name,
                        &tbl.shape,
                        &candidate,
                    ],
                )
                .map_err(|e| map_err("record staging shape metadata", e))?;
                block_shapes.insert(
                    (tbl.table_key.clone(), tbl.shape.clone()),
                    candidate.clone(),
                );
                table_storages
                    .entry(tbl.table_key.clone())
                    .or_default()
                    .push(candidate.clone());
                candidate
            };

            let insert_sql = format!(
                "INSERT INTO _arcform_blocks.{} BY NAME \
                 SELECT CAST(?1 AS VARCHAR) AS {list_key_q}{non_key_select} \
                 FROM _arcform_item.{}",
                quote_ident(&storage),
                quote_ident(&tbl.table_name),
            );
            let q_start = Instant::now();
            let (q_dl, q_is_pipe) = deadline_for(producer, &remaining_budgets);
            within_deadline(&conn, q_dl, &settling, || {
                conn.execute(&insert_sql, [&item.key])
            })
            .map_err(|e| {
                timeout_error(
                    producer,
                    q_dl,
                    q_is_pipe,
                    e,
                    format!(
                        "block '{}': failed to insert item rows into staging table for item '{}'",
                        block.name, item.key
                    ),
                )
            })?;
            if let Some(budget) = remaining_budgets.get_mut(producer) {
                *budget = budget.saturating_sub(q_start.elapsed());
            }

            let col_order_json =
                serde_json::to_string(&tbl.non_key_cols).unwrap_or_else(|_| "[]".to_string());
            conn.execute(
                "INSERT OR REPLACE INTO _arcform_blocks._arcform_block_items \
                 (block, table_key, item_key, shape, col_order) VALUES (?1, ?2, ?3, ?4, ?5)",
                [
                    &block.name,
                    &tbl.table_key,
                    &item.key,
                    &tbl.shape,
                    &col_order_json,
                ],
            )
            .map_err(|e| map_err("record item shape metadata", e))?;
        }

        Ok(())
    })();

    settling.store(true, Ordering::SeqCst);
    match keep_res {
        Ok(()) => {
            conn.execute_batch("COMMIT;")
                .map_err(|e| map_err("commit item rows", e))?;
            Ok(true)
        }
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(err)
        }
    }
}

/// Whether `_arcform_blocks._arcform_block_items` holds at least one staged table entry
/// for `(block_name, item_key)`.
pub(crate) fn item_has_staged_tables(db: &Path, block_name: &str, item_key: &str) -> Result<bool> {
    if !db.exists() {
        return Ok(false);
    }
    let conn = crate::scratch_duckdb::open(db).map_err(|e| Error::BlockFailed {
        step: block_name.to_string(),
        reason: format!(
            "block '{block_name}': could not open database {} to check staged tables: {e}",
            db.display()
        ),
    })?;
    let has_meta: bool = conn
        .query_row(
            "SELECT count(*) > 0 FROM information_schema.tables \
             WHERE table_catalog = current_database() \
               AND table_schema = '_arcform_blocks' \
               AND table_name = '_arcform_block_items'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| Error::BlockFailed {
            step: block_name.to_string(),
            reason: format!("block '{block_name}': could not check staging metadata: {e}"),
        })?;
    if !has_meta {
        return Ok(false);
    }
    conn.query_row(
        "SELECT count(*) > 0 FROM _arcform_blocks._arcform_block_items \
         WHERE block = ?1 AND item_key = ?2",
        [block_name, item_key],
        |r| r.get(0),
    )
    .map_err(|e| Error::BlockFailed {
        step: block_name.to_string(),
        reason: format!(
            "block '{block_name}': could not check staged item rows for '{item_key}': {e}"
        ),
    })
}

/// Whether every `main.<table>` expected for `block_name`'s `done` items in
/// `_arcform_blocks` currently exists in `main`.
pub(crate) fn all_published_tables_exist(
    db: &Path,
    block_name: &str,
    done: &[String],
) -> Result<bool> {
    if !db.exists() || done.is_empty() {
        return Ok(true);
    }
    let conn = crate::scratch_duckdb::open(db).map_err(|e| Error::BlockFailed {
        step: block_name.to_string(),
        reason: format!(
            "block '{block_name}': could not open database {} to verify published tables: {e}",
            db.display()
        ),
    })?;
    let has_meta: bool = conn
        .query_row(
            "SELECT count(*) > 0 FROM information_schema.tables \
             WHERE table_catalog = current_database() \
               AND table_schema = '_arcform_blocks' \
               AND table_name = '_arcform_block_items'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| Error::BlockFailed {
            step: block_name.to_string(),
            reason: format!("block '{block_name}': could not check staging metadata: {e}"),
        })?;
    if !has_meta {
        return Ok(true);
    }
    let done_set: HashSet<&str> = done.iter().map(String::as_str).collect();
    let mut expected: HashSet<String> = HashSet::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT t.table_name, i.item_key \
                 FROM _arcform_blocks._arcform_block_items i \
                 JOIN _arcform_blocks._arcform_block_tables t \
                   ON t.block = i.block AND t.table_key = i.table_key AND t.shape = i.shape \
                 WHERE i.block = ?1",
            )
            .map_err(|e| Error::BlockFailed {
                step: block_name.to_string(),
                reason: format!("block '{block_name}': could not list expected tables: {e}"),
            })?;
        let mut rows = stmt.query([block_name]).map_err(|e| Error::BlockFailed {
            step: block_name.to_string(),
            reason: format!("block '{block_name}': could not query expected tables: {e}"),
        })?;
        while let Some(row) = rows.next().map_err(|e| Error::BlockFailed {
            step: block_name.to_string(),
            reason: format!("block '{block_name}': could not read expected table row: {e}"),
        })? {
            let table_name: String = row.get(0).map_err(|e| Error::BlockFailed {
                step: block_name.to_string(),
                reason: format!("block '{block_name}': could not read expected table name: {e}"),
            })?;
            let item_key: String = row.get(1).map_err(|e| Error::BlockFailed {
                step: block_name.to_string(),
                reason: format!("block '{block_name}': could not read expected item key: {e}"),
            })?;
            if done_set.contains(item_key.as_str()) {
                expected.insert(table_name.to_lowercase());
            }
        }
    }
    if expected.is_empty() {
        return Ok(true);
    }
    let mut existing: HashSet<String> = HashSet::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT table_name FROM duckdb_tables() \
                 WHERE database_name = current_database() AND schema_name = 'main' \
                   AND NOT internal AND NOT temporary",
            )
            .map_err(|e| Error::BlockFailed {
                step: block_name.to_string(),
                reason: format!("block '{block_name}': could not list main tables: {e}"),
            })?;
        let mut rows = stmt.query([]).map_err(|e| Error::BlockFailed {
            step: block_name.to_string(),
            reason: format!("block '{block_name}': could not query main tables: {e}"),
        })?;
        while let Some(row) = rows.next().map_err(|e| Error::BlockFailed {
            step: block_name.to_string(),
            reason: format!("block '{block_name}': could not read main table name: {e}"),
        })? {
            let name: String = row.get(0).map_err(|e| Error::BlockFailed {
                step: block_name.to_string(),
                reason: format!("block '{block_name}': could not read main table name: {e}"),
            })?;
            existing.insert(name.to_lowercase());
        }
    }
    Ok(expected.iter().all(|tbl| existing.contains(tbl)))
}

/// Replace each stacked `main.<table>` for `block` from the `_arcform_blocks` shape tables
/// that hold `done` items' rows, in one transaction. Compares column types across active
/// shapes before modifying `main`, failing with a message naming the column, table, both
/// items, and the producing step on any type clash. Drops rows of items not in `done` and
/// drops any staging shape tables left empty.
///
/// Returns the names of the `main` tables published (empty when the block staged no tables).
pub(crate) fn publish_tables(
    db: &Path,
    block: &Step,
    done: &[String],
    table_producers: &HashMap<String, String>,
    forbidden_tables: &HashSet<String>,
) -> Result<Vec<String>> {
    if !db.exists() {
        return Ok(Vec::new());
    }
    let conn = crate::scratch_duckdb::open(db).map_err(|e| Error::BlockFailed {
        step: block.name.clone(),
        reason: format!(
            "block '{}': could not open database {} to publish stacked tables: {e}",
            block.name,
            db.display()
        ),
    })?;

    let has_meta: bool = conn
        .query_row(
            "SELECT count(*) > 0 FROM information_schema.tables \
             WHERE table_catalog = current_database() \
               AND table_schema = '_arcform_blocks' \
               AND table_name = '_arcform_block_tables'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| Error::BlockFailed {
            step: block.name.clone(),
            reason: format!(
                "block '{}': could not check staging metadata: {e}",
                block.name
            ),
        })?;
    if !has_meta {
        return Ok(Vec::new());
    }

    let map_err = |action: &str, e: duckdb::Error| Error::BlockFailed {
        step: block.name.clone(),
        reason: format!("block '{}': failed to {action}: {e}", block.name),
    };

    // Load all registered shape tables for this block.
    // table_key -> (display_name, shape -> storage_name)
    let mut all_tables: BTreeMap<String, (String, BTreeMap<String, String>)> = BTreeMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT table_key, table_name, shape, storage_name \
                 FROM _arcform_blocks._arcform_block_tables \
                 WHERE block = ?1",
            )
            .map_err(|e| map_err("read staging table metadata", e))?;
        let mut rows = stmt
            .query([&block.name])
            .map_err(|e| map_err("read staging table metadata", e))?;
        while let Some(row) = rows
            .next()
            .map_err(|e| map_err("read staging table metadata", e))?
        {
            let tk: String = row.get(0).map_err(|e| map_err("read table_key", e))?;
            let tn: String = row.get(1).map_err(|e| map_err("read table_name", e))?;
            let sh: String = row.get(2).map_err(|e| map_err("read shape", e))?;
            let st: String = row.get(3).map_err(|e| map_err("read storage_name", e))?;
            let entry = all_tables
                .entry(tk)
                .or_insert_with(|| (tn, BTreeMap::new()));
            entry.1.insert(sh, st);
        }
    }
    if all_tables.is_empty() {
        return Ok(Vec::new());
    }

    ensure_blocks_schema(&conn, &block.name)?;

    // Load item -> (shape, ordered non-key column names) mapping for this block.
    let mut item_shapes: HashMap<String, HashMap<String, (String, Vec<String>)>> = HashMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT table_key, item_key, shape, coalesce(col_order, '') \
                 FROM _arcform_blocks._arcform_block_items \
                 WHERE block = ?1",
            )
            .map_err(|e| map_err("read item shape metadata", e))?;
        let mut rows = stmt
            .query([&block.name])
            .map_err(|e| map_err("read item shape metadata", e))?;
        while let Some(row) = rows
            .next()
            .map_err(|e| map_err("read item shape metadata", e))?
        {
            let tk: String = row.get(0).map_err(|e| map_err("read table_key", e))?;
            let ik: String = row.get(1).map_err(|e| map_err("read item_key", e))?;
            let sh: String = row.get(2).map_err(|e| map_err("read shape", e))?;
            let co_raw: String = row.get(3).map_err(|e| map_err("read col_order", e))?;
            let col_order: Vec<String> = if co_raw.is_empty() {
                Vec::new()
            } else {
                serde_json::from_str(&co_raw).unwrap_or_default()
            };
            item_shapes
                .entry(tk)
                .or_default()
                .insert(ik, (sh, col_order));
        }
    }

    let list_key = block
        .for_each
        .as_ref()
        .map(|f| f.key.as_str())
        .unwrap_or("item");
    let list_key_lower = list_key.to_lowercase();

    struct TablePlan {
        table_name: String,
        ordered_cols: Vec<String>,
        active_storages: Vec<String>,
    }

    // Phase 1: check column types across active shapes for every table BEFORE changing `main`.
    let mut plans: Vec<TablePlan> = Vec::new();
    let mut active_shape_keys: BTreeSet<(String, String)> = BTreeSet::new();

    for (table_key, (display_name, shapes)) in &all_tables {
        let Some(by_item) = item_shapes.get(table_key) else {
            continue;
        };
        // Collect active shapes in the order of the first `done` item that uses each shape.
        let mut seen_shapes: HashSet<&str> = HashSet::new();
        let mut active: Vec<(&str, &str, &str)> = Vec::new(); // (shape, storage, first_item_key)
        for item_key in done {
            if let Some((shape, _)) = by_item.get(item_key)
                && let Some(storage) = shapes.get(shape)
                && seen_shapes.insert(shape.as_str())
            {
                active.push((shape.as_str(), storage.as_str(), item_key.as_str()));
                active_shape_keys.insert((table_key.clone(), shape.clone()));
            }
        }
        if active.is_empty() {
            continue;
        }
        // Only refuse reserved or forbidden table names when at least one current `done`
        // item will actually publish into that table; stale entries belonging only to
        // removed or `not_found` items are pruned in Phase 2 instead of blocking publish.
        if crate::block::is_reserved_internal_table(table_key) {
            return Err(Error::BlockFailed {
                step: block.name.clone(),
                reason: format!(
                    "block '{}': refuses to overwrite reserved internal table '{display_name}'",
                    block.name
                ),
            });
        }
        if forbidden_tables.contains(table_key) {
            return Err(Error::BlockFailed {
                step: block.name.clone(),
                reason: format!(
                    "block '{}': refuses to overwrite outside or reserved table '{display_name}'",
                    block.name
                ),
            });
        }

        // Compare column types across active shapes, then project columns using the
        // current `done` items' ordered `col_order` metadata (with the key column first).
        let mut col_types: IndexMap<String, (String, String, String)> = IndexMap::new();
        let mut key_display: Option<String> = None;
        for &(_, storage, item_key) in &active {
            let cols = describe_relation(&conn, "_arcform_blocks", storage, &block.name)?;
            for (col_name, col_type) in cols {
                let lower = col_name.to_lowercase();
                if lower == list_key_lower && key_display.is_none() {
                    key_display = Some(col_name.clone());
                }
                if let Some((prev_name, prev_type, prev_item)) = col_types.get(&lower) {
                    if prev_type != &col_type {
                        let producer = table_producers
                            .get(table_key)
                            .map(String::as_str)
                            .unwrap_or(&block.name);
                        return Err(Error::BlockFailed {
                            step: block.name.clone(),
                            reason: format!(
                                "block '{}': column '{prev_name}' of '{display_name}' is \
                                 {prev_type} for {prev_item} and {col_type} for {item_key}; cast \
                                 it in {producer} so each item gives one type",
                                block.name
                            ),
                        });
                    }
                } else {
                    col_types.insert(lower, (col_name, col_type, item_key.to_string()));
                }
            }
        }

        let mut ordered_cols: Vec<String> = Vec::with_capacity(col_types.len());
        let mut emitted: HashSet<String> = HashSet::with_capacity(col_types.len());
        if let Some(kd) = key_display {
            emitted.insert(list_key_lower.clone());
            ordered_cols.push(kd);
        }
        for item_key in done {
            if let Some((_, item_cols)) = by_item.get(item_key) {
                for raw_col in item_cols {
                    let lower = raw_col.to_lowercase();
                    if lower != list_key_lower
                        && let Some((canonical_name, _, _)) = col_types.get(&lower)
                        && emitted.insert(lower)
                    {
                        ordered_cols.push(canonical_name.clone());
                    }
                }
            }
        }
        for (lower, (col_name, _, _)) in col_types {
            if emitted.insert(lower) {
                ordered_cols.push(col_name);
            }
        }
        plans.push(TablePlan {
            table_name: display_name.clone(),
            ordered_cols,
            active_storages: active
                .into_iter()
                .map(|(_, st, _)| st.to_string())
                .collect(),
        });
    }

    // Phase 2: prune non-done items, replace every `main.<table>`, and drop empty staging tables
    // inside one transaction.
    conn.execute_batch("BEGIN TRANSACTION;")
        .map_err(|e| map_err("start publish transaction", e))?;

    let publish_res = (|| -> Result<Vec<String>> {
        conn.execute_batch(
            "DROP TABLE IF EXISTS temp.__arc_done_keys;\n\
             CREATE TEMP TABLE __arc_done_keys (k VARCHAR PRIMARY KEY);",
        )
        .map_err(|e| map_err("create done keys temp table", e))?;
        {
            let mut ins = conn
                .prepare("INSERT OR IGNORE INTO temp.__arc_done_keys VALUES (?1)")
                .map_err(|e| map_err("prepare done keys insert", e))?;
            for k in done {
                ins.execute([k])
                    .map_err(|e| map_err("insert done key", e))?;
            }
        }

        conn.execute(
            "DELETE FROM _arcform_blocks._arcform_block_items \
             WHERE block = ?1 AND item_key NOT IN (SELECT k FROM temp.__arc_done_keys)",
            [&block.name],
        )
        .map_err(|e| map_err("prune non-done item metadata", e))?;

        for shapes in all_tables.values().map(|(_, s)| s) {
            for storage in shapes.values() {
                let cols = describe_relation(&conn, "_arcform_blocks", storage, &block.name)?;
                if let Some((key_col, _)) = cols.first() {
                    conn.execute(
                        &format!(
                            "DELETE FROM _arcform_blocks.{} \
                             WHERE {} NOT IN (SELECT k FROM temp.__arc_done_keys)",
                            quote_ident(storage),
                            quote_ident(key_col)
                        ),
                        [],
                    )
                    .map_err(|e| map_err("prune non-done rows from staging table", e))?;
                }
            }
        }

        let mut published = Vec::with_capacity(plans.len());
        for plan in &plans {
            let select_cols = plan
                .ordered_cols
                .iter()
                .map(|c| quote_ident(c))
                .collect::<Vec<_>>()
                .join(", ");
            let union_sql = plan
                .active_storages
                .iter()
                .map(|st| format!("SELECT * FROM _arcform_blocks.{}", quote_ident(st)))
                .collect::<Vec<_>>()
                .join("\nUNION ALL BY NAME\n");
            let create_sql = format!(
                "CREATE OR REPLACE TABLE main.{} AS SELECT {select_cols} FROM (\n{union_sql}\n)",
                quote_ident(&plan.table_name)
            );
            conn.execute(&create_sql, [])
                .map_err(|e| map_err("publish stacked table", e))?;
            published.push(plan.table_name.clone());
        }

        // Drop staging tables that no `done` item uses anymore.
        for (table_key, (_, shapes)) in &all_tables {
            for (shape, storage) in shapes {
                if !active_shape_keys.contains(&(table_key.clone(), shape.clone())) {
                    conn.execute(
                        &format!(
                            "DROP TABLE IF EXISTS _arcform_blocks.{}",
                            quote_ident(storage)
                        ),
                        [],
                    )
                    .map_err(|e| map_err("drop empty staging table", e))?;
                    conn.execute(
                        "DELETE FROM _arcform_blocks._arcform_block_tables \
                         WHERE block = ?1 AND table_key = ?2 AND shape = ?3",
                        [&block.name, table_key, shape],
                    )
                    .map_err(|e| map_err("delete empty staging metadata", e))?;
                }
            }
        }

        conn.execute_batch("DROP TABLE IF EXISTS temp.__arc_done_keys;")
            .map_err(|e| map_err("drop done keys temp table", e))?;
        Ok(published)
    })();

    match publish_res {
        Ok(published) => {
            conn.execute_batch("COMMIT;")
                .map_err(|e| map_err("commit stacked tables", e))?;
            Ok(published)
        }
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(err)
        }
    }
}

/// Whether `block` has any staged tables in `_arcform_blocks` (so a run knows if stacked
/// tables exist to publish or prune even when no SQL step ran on a re-run).
pub(crate) fn block_has_staged_tables(db: &Path, block_name: &str) -> Result<bool> {
    if !db.exists() {
        return Ok(false);
    }
    let conn = crate::scratch_duckdb::open(db).map_err(|e| Error::BlockFailed {
        step: block_name.to_string(),
        reason: format!(
            "block '{block_name}': could not open database {} to check staged tables: {e}",
            db.display()
        ),
    })?;
    let has_meta: bool = conn
        .query_row(
            "SELECT count(*) > 0 FROM information_schema.tables \
             WHERE table_catalog = current_database() \
               AND table_schema = '_arcform_blocks' \
               AND table_name = '_arcform_block_tables'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| Error::BlockFailed {
            step: block_name.to_string(),
            reason: format!("block '{block_name}': could not check staging metadata: {e}"),
        })?;
    if !has_meta {
        return Ok(false);
    }
    conn.query_row(
        "SELECT count(*) > 0 FROM _arcform_blocks._arcform_block_tables WHERE block = ?1",
        [block_name],
        |r| r.get(0),
    )
    .map_err(|e| Error::BlockFailed {
        step: block_name.to_string(),
        reason: format!("block '{block_name}': could not count staged tables: {e}"),
    })
}

/// Write (or replace) `main."<block>_items"` with one row per item in `items`:
/// the list's own columns, followed by `outcome`, `failed_step`, `message`, `attempts`,
/// and `asked_at`. Written atomically inside one transaction, whether the block succeeded
/// or failed.
pub(crate) fn write_items_table(db: &Path, block: &Step, items: &[ItemState]) -> Result<()> {
    if let Some(parent) = db.parent() {
        std::fs::create_dir_all(parent).map_err(|e| Error::BlockFailed {
            step: block.name.clone(),
            reason: format!(
                "block '{}': could not create database directory {}: {e}",
                block.name,
                parent.display()
            ),
        })?;
    }
    let conn = crate::scratch_duckdb::open(db).map_err(|e| Error::BlockFailed {
        step: block.name.clone(),
        reason: format!(
            "block '{}': could not open database {} to write items table: {e}",
            block.name,
            db.display()
        ),
    })?;

    let list_key = block
        .for_each
        .as_ref()
        .map(|f| f.key.as_str())
        .unwrap_or("item");

    // Collect list column names in order of first appearance, ensuring `list_key` is
    // always present even if `items` is empty.
    let mut columns: Vec<String> = Vec::new();
    let mut seen_lower: std::collections::HashSet<String> = std::collections::HashSet::new();
    for item in items {
        for col in item.values.keys() {
            if seen_lower.insert(col.to_lowercase()) {
                columns.push(col.clone());
            }
        }
    }
    let list_key_lower = list_key.to_lowercase();
    if seen_lower.insert(list_key_lower.clone()) {
        columns.insert(0, list_key.to_string());
    }

    // Choose a DuckDB column type for each list column from the values present.
    #[derive(Clone, Copy)]
    enum ColType {
        Boolean,
        BigInt,
        UBigInt,
        Double,
        Varchar,
    }
    impl ColType {
        fn sql(self) -> &'static str {
            match self {
                ColType::Boolean => "BOOLEAN",
                ColType::BigInt => "BIGINT",
                ColType::UBigInt => "UBIGINT",
                ColType::Double => "DOUBLE",
                ColType::Varchar => "VARCHAR",
            }
        }
    }
    let col_types: Vec<ColType> = columns
        .iter()
        .map(|col| {
            let mut saw_any = false;
            let mut all_bool = true;
            let mut all_i64 = true;
            let mut all_u64 = true;
            let mut all_exact_double = true;
            for item in items {
                let Some(val) = lookup_column_ci(&item.values, col) else {
                    continue;
                };
                if val.is_null() {
                    continue;
                }
                saw_any = true;
                if !val.is_boolean() {
                    all_bool = false;
                }
                if val.as_i64().is_none() {
                    all_i64 = false;
                }
                if val.as_u64().is_none() {
                    all_u64 = false;
                }
                let exact_f64 = if let Some(u) = val.as_u64() {
                    let f = u as f64;
                    // Reject values that round up to 2^64 (such as `u64::MAX`), because
                    // Rust's saturating `as u64` cast clamps 2^64 back to `u64::MAX`.
                    f < 18_446_744_073_709_551_616.0 && (f as u64) == u
                } else if let Some(i) = val.as_i64() {
                    let f = i as f64;
                    f < 9_223_372_036_854_775_808.0 && (f as i64) == i
                } else {
                    val.as_f64().is_some_and(f64::is_finite)
                };
                if !exact_f64 {
                    all_exact_double = false;
                }
            }
            if !saw_any {
                ColType::Varchar
            } else if all_bool {
                ColType::Boolean
            } else if all_i64 {
                ColType::BigInt
            } else if all_u64 {
                ColType::UBigInt
            } else if all_exact_double {
                ColType::Double
            } else {
                ColType::Varchar
            }
        })
        .collect();

    let table_name = items_table(&block.name);
    let table_sql = format!("main.{}", quote_ident(&table_name));
    let mut col_defs: Vec<String> = columns
        .iter()
        .zip(&col_types)
        .map(|(col, ty)| format!("{} {}", quote_ident(col), ty.sql()))
        .collect();
    col_defs.push("\"outcome\" VARCHAR NOT NULL".to_string());
    col_defs.push("\"failed_step\" VARCHAR".to_string());
    col_defs.push("\"message\" VARCHAR".to_string());
    col_defs.push("\"attempts\" BIGINT NOT NULL".to_string());
    col_defs.push("\"asked_at\" VARCHAR".to_string());

    let create_sql = format!(
        "CREATE OR REPLACE TABLE {table_sql} ({})",
        col_defs.join(", ")
    );
    let placeholders: Vec<String> = (1..=col_defs.len()).map(|i| format!("?{i}")).collect();
    let insert_sql = format!(
        "INSERT INTO {table_sql} VALUES ({})",
        placeholders.join(", ")
    );

    let map_err = |action: &str, e: duckdb::Error| Error::BlockFailed {
        step: block.name.clone(),
        reason: format!(
            "block '{}': failed to {action} '{table_name}': {e}",
            block.name
        ),
    };

    conn.execute_batch("BEGIN TRANSACTION;")
        .map_err(|e| map_err("start transaction for", e))?;

    let write_res = (|| -> Result<()> {
        conn.execute(&create_sql, [])
            .map_err(|e| map_err("create items table", e))?;
        let mut stmt = conn
            .prepare(&insert_sql)
            .map_err(|e| map_err("prepare insert into", e))?;
        for item in items {
            let mut params: Vec<duckdb::types::Value> = Vec::with_capacity(col_defs.len());
            for (col, ty) in columns.iter().zip(&col_types) {
                let val = lookup_column_ci(&item.values, col);
                let cell = match (val, ty) {
                    (None, _) if col.to_lowercase() == list_key_lower => {
                        duckdb::types::Value::Text(item.key.clone())
                    }
                    (None, _) | (Some(Value::Null), _) => duckdb::types::Value::Null,
                    (Some(Value::Bool(b)), ColType::Boolean) => duckdb::types::Value::Boolean(*b),
                    (Some(v), ColType::BigInt) => v
                        .as_i64()
                        .map(duckdb::types::Value::BigInt)
                        .unwrap_or(duckdb::types::Value::Null),
                    (Some(v), ColType::UBigInt) => v
                        .as_u64()
                        .map(duckdb::types::Value::UBigInt)
                        .unwrap_or(duckdb::types::Value::Null),
                    (Some(v), ColType::Double) => v
                        .as_f64()
                        .filter(|n| n.is_finite())
                        .map(duckdb::types::Value::Double)
                        .unwrap_or(duckdb::types::Value::Null),
                    (Some(v), _) => duckdb::types::Value::Text(json_value_as_string(v)),
                };
                params.push(cell);
            }
            params.push(duckdb::types::Value::Text(item.outcome.clone()));
            params.push(
                item.failed_step
                    .clone()
                    .map_or(duckdb::types::Value::Null, duckdb::types::Value::Text),
            );
            params.push(
                item.message
                    .clone()
                    .map_or(duckdb::types::Value::Null, duckdb::types::Value::Text),
            );
            params.push(duckdb::types::Value::BigInt(i64::from(item.attempts)));
            params.push(
                item.asked_at
                    .clone()
                    .map_or(duckdb::types::Value::Null, duckdb::types::Value::Text),
            );
            stmt.execute(duckdb::params_from_iter(params))
                .map_err(|e| map_err("insert row into", e))?;
        }
        Ok(())
    })();

    match write_res {
        Ok(()) => conn
            .execute_batch("COMMIT;")
            .map_err(|e| map_err("commit items table", e)),
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(err)
        }
    }
}

/// Read rows from a local DuckDB table `table` in `db`, ordered by `key`, into [`Item`]s.
pub(crate) fn read_table_items(
    block: &Step,
    db: &Path,
    table: &str,
    key: &str,
) -> Result<Vec<Item>> {
    let query = list_table_query(table).ok_or_else(|| Error::BlockFailed {
        step: block.name.clone(),
        reason: format!("block '{}': invalid list table name '{table}'", block.name),
    })?;
    let conn = crate::scratch_duckdb::open(db).map_err(|e| Error::BlockFailed {
        step: block.name.clone(),
        reason: format!(
            "block '{}': could not open database {} to read list table '{table}': {e}",
            block.name,
            db.display()
        ),
    })?;
    read_query_items(&conn, block, &query, table, key, true)
}

/// Read rows from a `.csv` file in the order written into [`Item`]s.
pub(crate) fn read_csv_items(
    block: &Step,
    path: &Path,
    display_name: &str,
    key: &str,
) -> Result<Vec<Item>> {
    let conn = crate::scratch_duckdb::open_in_memory().map_err(|e| Error::BlockFailed {
        step: block.name.clone(),
        reason: format!(
            "block '{}': could not open DuckDB to read '{display_name}': {e}",
            block.name
        ),
    })?;
    let escaped = path.display().to_string().replace('\'', "''");
    let query = format!("SELECT * FROM read_csv('{escaped}', header = true, all_varchar = true)");
    read_query_items(&conn, block, &query, display_name, key, false)
}

/// Read rows from a `.parquet` file in the order written into [`Item`]s.
pub(crate) fn read_parquet_items(
    block: &Step,
    path: &Path,
    display_name: &str,
    key: &str,
) -> Result<Vec<Item>> {
    read_parquet_items_with_order(block, path, display_name, key, false)
}

/// Read rows from a `.parquet` file into [`Item`]s, optionally sorted by `key`'s native type.
pub(crate) fn read_parquet_items_with_order(
    block: &Step,
    path: &Path,
    display_name: &str,
    key: &str,
    order_by_key: bool,
) -> Result<Vec<Item>> {
    let conn = crate::scratch_duckdb::open_in_memory().map_err(|e| Error::BlockFailed {
        step: block.name.clone(),
        reason: format!(
            "block '{}': could not open DuckDB to read '{display_name}': {e}",
            block.name
        ),
    })?;
    let escaped = path.display().to_string().replace('\'', "''");
    let query = format!("SELECT * FROM read_parquet('{escaped}')");
    read_query_items(&conn, block, &query, display_name, key, order_by_key)
}

/// Read rows from a DuckDB query into validated [`Item`]s, optionally sorted by `key`.
fn read_query_items(
    conn: &duckdb::Connection,
    block: &Step,
    base_query: &str,
    source_name: &str,
    key: &str,
    order_by_key: bool,
) -> Result<Vec<Item>> {
    let fail = |msg: String| Error::BlockFailed {
        step: block.name.clone(),
        reason: format!("block '{}': {msg}", block.name),
    };

    // Inspect schema via DESCRIBE so we validate column names and select exotic types as
    // VARCHAR without relying on any DuckDB extension.
    let mut desc_stmt = conn
        .prepare(&format!("DESCRIBE {base_query}"))
        .map_err(|e| fail(format!("could not read list '{source_name}': {e}")))?;
    let mut desc_rows = desc_stmt
        .query([])
        .map_err(|e| fail(format!("could not read list '{source_name}': {e}")))?;
    let mut columns: Vec<(String, String)> = Vec::new();
    while let Some(row) = desc_rows
        .next()
        .map_err(|e| fail(format!("could not read list '{source_name}': {e}")))?
    {
        let name: String = row.get(0).map_err(|e| {
            fail(format!(
                "could not read column name of '{source_name}': {e}"
            ))
        })?;
        let ty: String = row.get(1).map_err(|e| {
            fail(format!(
                "could not read column type of '{source_name}': {e}"
            ))
        })?;
        columns.push((name, ty));
    }

    for (col_name, _) in &columns {
        if RESERVED_ITEMS_COLUMNS
            .iter()
            .any(|reserved| col_name.eq_ignore_ascii_case(reserved))
        {
            return Err(fail(format!(
                "list '{source_name}' has a column named '{col_name}', which is reserved for \
                 the items table (outcome, failed_step, message, attempts, asked_at)"
            )));
        }
    }

    let key_lower = key.to_lowercase();
    let key_col = columns
        .iter()
        .find(|(name, _)| name == key)
        .or_else(|| {
            columns
                .iter()
                .find(|(name, _)| name.to_lowercase() == key_lower)
        })
        .map(|(name, _)| name.clone())
        .ok_or_else(|| {
            let names: Vec<&str> = columns.iter().map(|(n, _)| n.as_str()).collect();
            fail(format!(
                "list '{source_name}' has no key column '{key}'; it has {}",
                names.join(", ")
            ))
        })?;

    let select_exprs: Vec<String> = columns
        .iter()
        .map(|(name, ty)| {
            let quoted = quote_ident(name);
            if is_native_json_duckdb_type(ty) {
                quoted
            } else {
                format!("CAST({quoted} AS VARCHAR) AS {quoted}")
            }
        })
        .collect();
    let order_clause = if order_by_key {
        // Qualify with the subquery alias so DuckDB orders by the source column's real
        // type (e.g. DECIMAL or HUGEINT) rather than the cast VARCHAR select alias.
        format!(
            " ORDER BY _arc_list.{} ASC NULLS FIRST",
            quote_ident(&key_col)
        )
    } else {
        String::new()
    };
    let select_sql = format!(
        "SELECT {} FROM ({base_query}) AS _arc_list{order_clause}",
        select_exprs.join(", ")
    );

    let mut stmt = conn
        .prepare(&select_sql)
        .map_err(|e| fail(format!("could not read list '{source_name}': {e}")))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| fail(format!("could not read list '{source_name}': {e}")))?;

    let mut raw_rows: Vec<IndexMap<String, Value>> = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|e| fail(format!("could not read list '{source_name}': {e}")))?
    {
        let mut map = IndexMap::with_capacity(columns.len());
        for (i, (col_name, _)) in columns.iter().enumerate() {
            let cell: duckdb::types::Value = row.get(i).map_err(|e| {
                fail(format!(
                    "could not read column '{col_name}' of '{source_name}': {e}"
                ))
            })?;
            map.insert(
                col_name.clone(),
                duckdb_value_to_json(cell, &block.name, source_name, col_name)?,
            );
        }
        raw_rows.push(map);
    }

    crate::block::items_from_rows(&block.name, key, raw_rows)
}

fn is_native_json_duckdb_type(ty: &str) -> bool {
    matches!(
        ty.trim().to_ascii_uppercase().as_str(),
        "BOOLEAN"
            | "TINYINT"
            | "SMALLINT"
            | "INTEGER"
            | "BIGINT"
            | "UTINYINT"
            | "USMALLINT"
            | "UINTEGER"
            | "UBIGINT"
            | "FLOAT"
            | "DOUBLE"
            | "VARCHAR"
    )
}

fn duckdb_value_to_json(
    value: duckdb::types::Value,
    block_name: &str,
    source_name: &str,
    col_name: &str,
) -> Result<Value> {
    let non_finite = |display: String| {
        Err(Error::BlockFailed {
            step: block_name.to_string(),
            reason: format!(
                "block '{block_name}': list '{source_name}' column '{col_name}' has \
                 non-finite floating-point value '{display}', which cannot be represented \
                 in a list item"
            ),
        })
    };
    match value {
        duckdb::types::Value::Null => Ok(Value::Null),
        duckdb::types::Value::Boolean(b) => Ok(Value::Bool(b)),
        duckdb::types::Value::TinyInt(v) => Ok(Value::from(v)),
        duckdb::types::Value::SmallInt(v) => Ok(Value::from(v)),
        duckdb::types::Value::Int(v) => Ok(Value::from(v)),
        duckdb::types::Value::BigInt(v) => Ok(Value::from(v)),
        duckdb::types::Value::UTinyInt(v) => Ok(Value::from(v)),
        duckdb::types::Value::USmallInt(v) => Ok(Value::from(v)),
        duckdb::types::Value::UInt(v) => Ok(Value::from(v)),
        duckdb::types::Value::UBigInt(v) => Ok(Value::from(v)),
        duckdb::types::Value::Float(v) => {
            if !v.is_finite() {
                return non_finite(v.to_string());
            }
            Ok(serde_json::Number::from_f64(f64::from(v))
                .map(Value::Number)
                .expect("finite f32 converts to JSON number"))
        }
        duckdb::types::Value::Double(v) => {
            if !v.is_finite() {
                return non_finite(v.to_string());
            }
            Ok(serde_json::Number::from_f64(v)
                .map(Value::Number)
                .expect("finite f64 converts to JSON number"))
        }
        duckdb::types::Value::Text(s) => Ok(Value::String(s)),
        duckdb::types::Value::HugeInt(v) => Ok(Value::String(v.to_string())),
        duckdb::types::Value::Decimal(d) => Ok(Value::String(d.to_string())),
        other => Ok(Value::String(format!("{other:?}"))),
    }
}

pub(crate) fn json_value_as_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Look up a column value by exact name first, falling back to a case-insensitive match
/// so rows that spell the same column in different case (`Note` vs `note`) still populate
/// the deduplicated items-table column.
fn lookup_column_ci<'a>(values: &'a IndexMap<String, Value>, col: &str) -> Option<&'a Value> {
    let col_lower = col.to_lowercase();
    values.get(col).or_else(|| {
        values
            .iter()
            .find(|(k, _)| k.to_lowercase() == col_lower)
            .map(|(_, v)| v)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_items_table_matches_mixed_case_columns() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.duckdb");
        let block = crate::manifest::Manifest::from_yaml_str(
            r#"name: p
steps:
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: s
        command: "true"
"#,
        )
        .unwrap()
        .top_level_steps()[0]
            .clone();

        let mut v1 = IndexMap::new();
        v1.insert("ticker".to_string(), Value::String("ACME".into()));
        v1.insert("Note".to_string(), Value::String("x".into()));
        v1.insert("Count".to_string(), serde_json::json!(1));
        let mut v2 = IndexMap::new();
        v2.insert("ticker".to_string(), Value::String("APEX".into()));
        v2.insert("note".to_string(), Value::String("y".into()));
        v2.insert("count".to_string(), serde_json::json!(2));

        let states = vec![
            ItemState {
                key: "ACME".into(),
                values: v1,
                outcome: "done".into(),
                failed_step: None,
                message: None,
                attempts: 1,
                asked_at: None,
                files: Vec::new(),
            },
            ItemState {
                key: "APEX".into(),
                values: v2,
                outcome: "done".into(),
                failed_step: None,
                message: None,
                attempts: 2,
                asked_at: None,
                files: Vec::new(),
            },
        ];

        write_items_table(&db, &block, &states).unwrap();

        let conn = duckdb::Connection::open(&db).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT ticker, \"Note\", \"Count\", attempts FROM items_items ORDER BY ticker",
            )
            .unwrap();
        let got: Vec<(String, String, i64, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            got,
            vec![
                ("ACME".to_string(), "x".to_string(), 1, 1),
                ("APEX".to_string(), "y".to_string(), 2, 2),
            ]
        );

        let mut desc = conn.prepare("DESCRIBE items_items").unwrap();
        let cols: Vec<String> = desc
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            cols,
            vec![
                "ticker",
                "Note",
                "Count",
                "outcome",
                "failed_step",
                "message",
                "attempts",
                "asked_at",
            ]
        );
    }

    #[test]
    fn write_items_table_preserves_large_unsigned_and_mixed_integers_losslessly() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("items.duckdb");
        let mut block = Step::new("big");
        block.for_each = Some(crate::block::ForEach {
            values: Some(vec![]),
            table: None,
            file: None,
            key: "id".into(),
            not_found: Vec::new(),
            pause_sec: None,
        });

        let a: u64 = (i64::MAX as u64) + 1; // 9223372036854775808
        let b: u64 = (i64::MAX as u64) + 2; // 9223372036854775809
        let mut v1 = IndexMap::new();
        v1.insert("id".into(), Value::from(a));
        v1.insert("mixed".into(), Value::from(-1i64));
        v1.insert("max_mixed".into(), Value::from(-1i64));
        let mut v2 = IndexMap::new();
        v2.insert("id".into(), Value::from(b));
        v2.insert("mixed".into(), Value::from(b));
        v2.insert("max_mixed".into(), Value::from(u64::MAX));

        let states = vec![
            ItemState {
                key: a.to_string(),
                values: v1,
                outcome: "done".into(),
                failed_step: None,
                message: None,
                attempts: 1,
                asked_at: None,
                files: Vec::new(),
            },
            ItemState {
                key: b.to_string(),
                values: v2,
                outcome: "done".into(),
                failed_step: None,
                message: None,
                attempts: 1,
                asked_at: None,
                files: Vec::new(),
            },
        ];

        write_items_table(&db, &block, &states).unwrap();

        let conn = duckdb::Connection::open(&db).unwrap();
        let mut stmt = conn
            .prepare("SELECT CAST(id AS VARCHAR), mixed, max_mixed FROM big_items ORDER BY id")
            .unwrap();
        let got: Vec<(String, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            got,
            vec![
                (a.to_string(), "-1".to_string(), "-1".to_string()),
                (b.to_string(), b.to_string(), u64::MAX.to_string()),
            ]
        );
    }

    #[test]
    fn write_items_table_matches_unicode_mixed_case_columns_across_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.duckdb");
        let block = crate::manifest::Manifest::from_yaml_str(
            r#"name: p
steps:
  - name: items
    for_each: { values: [A, B], key: ticker }
    steps:
      - name: s
        command: "true"
"#,
        )
        .unwrap()
        .top_level_steps()[0]
            .clone();

        let mut v1 = IndexMap::new();
        v1.insert("ticker".to_string(), Value::String("A".into()));
        v1.insert("Étiquette".to_string(), Value::String("first".into()));
        let mut v2 = IndexMap::new();
        v2.insert("ticker".to_string(), Value::String("B".into()));
        v2.insert("étiquette".to_string(), Value::String("second".into()));

        let states = vec![
            ItemState {
                key: "A".into(),
                values: v1,
                outcome: "done".into(),
                failed_step: None,
                message: None,
                attempts: 1,
                asked_at: None,
                files: Vec::new(),
            },
            ItemState {
                key: "B".into(),
                values: v2,
                outcome: "done".into(),
                failed_step: None,
                message: None,
                attempts: 1,
                asked_at: None,
                files: Vec::new(),
            },
        ];

        write_items_table(&db, &block, &states).unwrap();

        let conn = duckdb::Connection::open(&db).unwrap();
        let mut stmt = conn
            .prepare("SELECT ticker, \"Étiquette\" FROM items_items ORDER BY ticker")
            .unwrap();
        let got: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            got,
            vec![
                ("A".to_string(), "first".to_string()),
                ("B".to_string(), "second".to_string()),
            ]
        );
    }

    #[test]
    fn read_list_from_table_rejects_non_finite_floats_and_accepts_finite() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.duckdb");
        let conn = duckdb::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE good_tbl AS SELECT 'A' AS id, CAST(1.5 AS FLOAT) AS f, CAST(2.25 AS DOUBLE) AS d;
             CREATE TABLE nan_float AS SELECT 'A' AS id, CAST('nan' AS FLOAT) AS score;
             CREATE TABLE inf_float AS SELECT 'A' AS id, CAST('inf' AS FLOAT) AS score;
             CREATE TABLE ninf_double AS SELECT 'A' AS id, CAST('-inf' AS DOUBLE) AS ratio;",
        )
        .unwrap();
        drop(conn);

        let block_for = |tbl: &str| {
            crate::manifest::Manifest::from_yaml_str(&format!(
                r#"name: p
steps:
  - name: items
    for_each:
      table: {tbl}
      key: id
    steps:
      - name: s
        command: "true"
"#
            ))
            .unwrap()
            .top_level_steps()[0]
                .clone()
        };

        let ok_items = read_table_items(&block_for("good_tbl"), &db, "good_tbl", "id").unwrap();
        assert_eq!(ok_items.len(), 1);
        assert_eq!(ok_items[0].values["f"], serde_json::json!(1.5));
        assert_eq!(ok_items[0].values["d"], serde_json::json!(2.25));

        for (tbl, col) in [
            ("nan_float", "score"),
            ("inf_float", "score"),
            ("ninf_double", "ratio"),
        ] {
            let err = read_table_items(&block_for(tbl), &db, tbl, "id").unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("non-finite") && msg.contains(tbl) && msg.contains(col),
                "table {tbl} must fail naming column {col}: {msg}"
            );
        }
    }

    #[test]
    fn staged_table_helpers_fail_closed_on_unreadable_db_or_missing_storage() {
        let dir = tempfile::tempdir().unwrap();

        // Missing DB is legitimately empty.
        let absent = dir.path().join("absent.duckdb");
        assert!(!block_has_staged_tables(&absent, "items").unwrap());

        // Corrupt/unreadable DB file fails closed instead of returning false.
        let corrupt = dir.path().join("corrupt.duckdb");
        std::fs::write(&corrupt, b"not a duckdb database").unwrap();
        assert!(block_has_staged_tables(&corrupt, "items").is_err());

        // Missing registered staging storage table fails closed during publish_tables.
        let db = dir.path().join("staged.duckdb");
        let conn = duckdb::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE SCHEMA _arcform_blocks;
             CREATE TABLE _arcform_blocks._arcform_block_tables (
                 block VARCHAR, table_key VARCHAR, table_name VARCHAR,
                 shape VARCHAR, storage_name VARCHAR
             );
             CREATE TABLE _arcform_blocks._arcform_block_items (
                 block VARCHAR, table_key VARCHAR, item_key VARCHAR, shape VARCHAR
             );
             INSERT INTO _arcform_blocks._arcform_block_tables
             VALUES ('items', 'prices', 'prices', 's1', 'missing_storage');
             INSERT INTO _arcform_blocks._arcform_block_items
             VALUES ('items', 'prices', 'ACME', 's1');",
        )
        .unwrap();
        drop(conn);

        assert!(block_has_staged_tables(&db, "items").unwrap());
        let block = crate::manifest::Manifest::from_yaml_str(
            r#"name: p
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: s
        command: "true"
"#,
        )
        .unwrap()
        .top_level_steps()[0]
            .clone();
        let err = publish_tables(
            &db,
            &block,
            &["ACME".to_string()],
            &HashMap::new(),
            &HashSet::new(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("missing_storage"),
            "missing staging table must fail closed: {err}"
        );
    }

    #[test]
    fn item_relation_names_lists_scratch_relations_and_handles_missing_or_corrupt_db() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("absent.duckdb");
        assert!(item_relation_names(&absent, "s").unwrap().is_empty());

        let corrupt = dir.path().join("corrupt.duckdb");
        std::fs::write(&corrupt, b"not a duckdb database").unwrap();
        assert!(item_relation_names(&corrupt, "s").is_err());

        let db = dir.path().join("ok.duckdb");
        let conn = duckdb::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE SCHEMA _arcform_item;
             CREATE TABLE _arcform_item.\"MixedCase\" AS SELECT 1 AS x;
             CREATE VIEW _arcform_item.v_only AS SELECT 1 AS x;",
        )
        .unwrap();
        drop(conn);
        assert_eq!(
            item_relation_names(&db, "s").unwrap(),
            HashSet::from(["mixedcase".to_string(), "v_only".to_string()])
        );
    }

    #[test]
    fn staged_and_published_table_guards_and_column_order_work() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("p.duckdb");
        let block = crate::manifest::Manifest::from_yaml_str(
            r#"name: p
steps:
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: s
        command: "true"
"#,
        )
        .unwrap()
        .top_level_steps()[0]
            .clone();
        let acme = Item {
            key: "ACME".to_string(),
            values: IndexMap::from([("ticker".to_string(), serde_json::json!("ACME"))]),
        };
        let apex = Item {
            key: "APEX".to_string(),
            values: IndexMap::from([("ticker".to_string(), serde_json::json!("APEX"))]),
        };

        assert!(!item_has_staged_tables(&db, "items", "ACME").unwrap());
        assert!(all_published_tables_exist(&db, "items", &["ACME".to_string()]).unwrap());

        // Refuses reserved internal tables and forbidden outside tables in keep_item.
        let conn = duckdb::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE SCHEMA _arcform_item;
             CREATE TABLE _arcform_item._arcform_state AS SELECT 1 AS x;",
        )
        .unwrap();
        drop(conn);
        assert!(keep_item(&db, &block, &acme, &HashMap::new(), &HashSet::new(), None,).is_err());

        let conn = duckdb::Connection::open(&db).unwrap();
        conn.execute_batch(
            "DROP SCHEMA _arcform_item CASCADE;
             CREATE SCHEMA _arcform_item;
             CREATE TABLE _arcform_item.prices AS SELECT 1 AS a, 2 AS b;",
        )
        .unwrap();
        drop(conn);
        let forbidden = HashSet::from(["prices".to_string()]);
        assert!(
            keep_item(&db, &block, &acme, &HashMap::new(), &forbidden, None).is_err(),
            "forbidden table must be refused in keep_item"
        );

        // Keep ACME (`a, b`), then APEX (`b, a`), publish in `[APEX, ACME]` order, and verify
        // `all_published_tables_exist` detects dropping `main.prices`.
        assert!(keep_item(&db, &block, &acme, &HashMap::new(), &HashSet::new(), None).unwrap());
        assert!(item_has_staged_tables(&db, "items", "ACME").unwrap());
        assert!(!item_has_staged_tables(&db, "other_block", "ACME").unwrap());

        let conn = duckdb::Connection::open(&db).unwrap();
        conn.execute_batch(
            "DROP SCHEMA _arcform_item CASCADE;
             CREATE SCHEMA _arcform_item;
             CREATE TABLE _arcform_item.prices AS SELECT 20 AS b, 10 AS a;",
        )
        .unwrap();
        drop(conn);
        assert!(keep_item(&db, &block, &apex, &HashMap::new(), &HashSet::new(), None).unwrap());

        let done = vec!["APEX".to_string(), "ACME".to_string()];
        assert!(
            publish_tables(&db, &block, &done, &HashMap::new(), &forbidden).is_err(),
            "forbidden table must be refused in publish_tables"
        );
        assert!(!all_published_tables_exist(&db, "items", &done).unwrap());
        publish_tables(&db, &block, &done, &HashMap::new(), &HashSet::new()).unwrap();
        assert!(all_published_tables_exist(&db, "items", &done).unwrap());

        let conn = duckdb::Connection::open(&db).unwrap();
        let cols: Vec<String> = conn
            .prepare("SELECT column_name FROM (DESCRIBE main.prices)")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(cols, vec!["ticker", "b", "a"]);

        conn.execute_batch("DROP TABLE main.prices;").unwrap();
        drop(conn);
        assert!(!all_published_tables_exist(&db, "items", &done).unwrap());

        // Stale staging metadata belonging only to a removed/not_found item under a now-forbidden
        // table name must not block publishing active `done` items and must be pruned.
        let conn = duckdb::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE _arcform_blocks.items__old_outside__s1 (ticker VARCHAR, v BIGINT);
             INSERT INTO _arcform_blocks.items__old_outside__s1 VALUES ('DROPPED', 99);
             INSERT INTO _arcform_blocks._arcform_block_tables
             VALUES ('items', 'old_outside', 'old_outside', 's1', 'items__old_outside__s1');
             INSERT INTO _arcform_blocks._arcform_block_items
             VALUES ('items', 'old_outside', 'DROPPED', 's1', '[\"v\"]');",
        )
        .unwrap();
        drop(conn);
        let forbidden_old = HashSet::from(["old_outside".to_string()]);
        publish_tables(&db, &block, &done, &HashMap::new(), &forbidden_old).unwrap();
        let conn = duckdb::Connection::open(&db).unwrap();
        let leftover: i64 = conn
            .query_row(
                "SELECT count(*) FROM _arcform_blocks._arcform_block_items \
                 WHERE table_key = 'old_outside'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            leftover, 0,
            "stale non-done forbidden table should be pruned"
        );
    }

    #[test]
    fn keep_item_attributes_view_evaluation_and_describe_errors_to_producer_step() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("p.duckdb");
        let block = crate::manifest::Manifest::from_yaml_str(
            "name: p\nsteps:\n  - name: items\n    for_each: { values: [ACME], key: ticker }\n    steps:\n      - name: s1\n        sql: s1.sql\n",
        )
        .unwrap()
        .top_level_steps()[0]
            .clone();
        let acme = Item {
            key: "ACME".to_string(),
            values: IndexMap::from([("ticker".to_string(), serde_json::json!("ACME"))]),
        };

        // 1. View fails at evaluation time during staging INSERT -> attributed to producer `s1`.
        let conn = duckdb::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE SCHEMA _arcform_item;
             CREATE VIEW _arcform_item.bad_eval AS SELECT CAST('nope' AS INT) AS n;",
        )
        .unwrap();
        drop(conn);
        let producers = HashMap::from([("bad_eval".to_string(), "s1".to_string())]);
        let err = keep_item(&db, &block, &acme, &producers, &HashSet::new(), None)
            .expect_err("bad cast view must fail in keep_item");
        match err {
            Error::BlockFailed { step, reason } => {
                assert_eq!(step, "s1", "error must be attributed to producer step");
                assert!(reason.contains("block 'items'"), "{reason}");
            }
            other => panic!("expected BlockFailed, got {other:?}"),
        }

        // 2. View fails at DESCRIBE time (underlying table dropped) -> attributed to producer `s1`,
        //    and falls back to block name when no producer entry exists.
        let conn = duckdb::Connection::open(&db).unwrap();
        conn.execute_batch(
            "DROP SCHEMA _arcform_item CASCADE;
             CREATE SCHEMA _arcform_item;
             CREATE TABLE _arcform_item.gone AS SELECT 1 AS v;
             CREATE VIEW _arcform_item.dangling AS SELECT v FROM _arcform_item.gone;
             DROP TABLE _arcform_item.gone;",
        )
        .unwrap();
        drop(conn);
        let producers = HashMap::from([("dangling".to_string(), "s1".to_string())]);
        let err = keep_item(&db, &block, &acme, &producers, &HashSet::new(), None)
            .expect_err("dangling view must fail DESCRIBE in keep_item");
        match err {
            Error::BlockFailed { step, reason } => {
                assert_eq!(step, "s1", "describe error must be attributed to producer");
                assert!(reason.contains("block 'items'"), "{reason}");
            }
            other => panic!("expected BlockFailed, got {other:?}"),
        }
        let err_fallback = keep_item(&db, &block, &acme, &HashMap::new(), &HashSet::new(), None)
            .expect_err("dangling view without producer must still fail");
        match err_fallback {
            Error::BlockFailed { step, .. } => assert_eq!(step, "items"),
            other => panic!("expected BlockFailed, got {other:?}"),
        }

        // 3. Staging shape `CREATE TABLE` failure -> attributed to producer `s1`.
        let conn = duckdb::Connection::open(&db).unwrap();
        conn.execute_batch(
            "DROP SCHEMA _arcform_item CASCADE;
             CREATE SCHEMA _arcform_item;
             CREATE TABLE _arcform_item.dup AS SELECT 1 AS v;",
        )
        .unwrap();
        drop(conn);
        // First keep succeeds and reveals the exact staging storage table name; then
        // delete only its metadata row so a subsequent `create_sql` collides with the
        // existing `_arcform_blocks` storage table.
        assert!(keep_item(&db, &block, &acme, &HashMap::new(), &HashSet::new(), None).unwrap());
        let conn = duckdb::Connection::open(&db).unwrap();
        conn.execute_batch("DELETE FROM _arcform_blocks._arcform_block_tables;")
            .unwrap();
        drop(conn);
        let producers = HashMap::from([("dup".to_string(), "s1".to_string())]);
        let err_create = keep_item(&db, &block, &acme, &producers, &HashSet::new(), None)
            .expect_err("colliding staging table create must fail");
        match err_create {
            Error::BlockFailed { step, reason } => {
                assert_eq!(
                    step, "s1",
                    "create_sql error must be attributed to producer"
                );
                assert!(reason.contains("create staging shape table"), "{reason}");
            }
            other => panic!("expected BlockFailed, got {other:?}"),
        }

        // 4. Uppercase `__ARC_*` scratch tables and dangling `__ARC_*` views are skipped
        //    case-insensitively in `keep_item`, while non-scratch `out` is published.
        let scratch_dir = tempfile::tempdir().unwrap();
        let scratch_db = scratch_dir.path().join("p.duckdb");
        let conn = duckdb::Connection::open(&scratch_db).unwrap();
        conn.execute_batch(
            "CREATE SCHEMA _arcform_item;
             CREATE TABLE _arcform_item.raw AS SELECT 1 AS x;
             CREATE TABLE _arcform_item.\"__ARC_WORK\" AS SELECT 1 AS x;
             CREATE VIEW _arcform_item.\"__ARC_V\" AS SELECT x FROM _arcform_item.raw;
             CREATE TABLE _arcform_item.out AS SELECT x FROM _arcform_item.\"__ARC_WORK\";
             DROP TABLE _arcform_item.raw;",
        )
        .unwrap();
        drop(conn);
        assert!(
            keep_item(
                &scratch_db,
                &block,
                &acme,
                &HashMap::new(),
                &HashSet::new(),
                None
            )
            .unwrap()
        );
        publish_tables(
            &scratch_db,
            &block,
            &["ACME".to_string()],
            &HashMap::new(),
            &HashSet::new(),
        )
        .unwrap();
        let conn = duckdb::Connection::open(&scratch_db).unwrap();
        let published_names: Vec<String> = conn
            .prepare(
                "SELECT table_name FROM duckdb_tables() \
                 WHERE schema_name = 'main' ORDER BY table_name",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(published_names, vec!["out"]);
    }
}
