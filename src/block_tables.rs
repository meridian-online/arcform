//! DuckDB table operations for `for_each` blocks: reading a list from a table or file,
//! and writing the `<block>_items` table after a list runs.

use std::path::Path;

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
}
