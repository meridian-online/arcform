//! `mongodb_read@1`: reads a MongoDB collection (whole, projected to named fields, or
//! through a read-only aggregation pipeline) into a table in the Protocol's DuckDB
//! database, keeping embedded documents as `STRUCT`, arrays as `LIST`, and mixed-type
//! fields as `JSON`.

use std::collections::BTreeSet;
use std::path::Path;

use serde::Deserialize;
use serde_json::{Value as Json, json};
use serde_yaml::Value;

use crate::asset_kind::AssetKind;
use crate::connection::ConnectionType;
use crate::contract::quote_ident;
use crate::database::DatabaseErrorCode;
use crate::database::mongodb::{
    connection_payload, extract_column_schema, format_read_json_columns,
    read_json_max_object_size_arg, run_script, validate_pipeline_json,
};
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::operator::column_transform::{quote_table_ref, split_table_ref, validate_table_ref};
use crate::operator::table_cells::failed;
use crate::operator::{ConnectionUse, OpAssets, OpContext, Operator};

const NAME: &str = "mongodb_read";

/// Typed `with:` configuration for `mongodb_read@1`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MongodbReadConfig {
    /// Declared `type: mongodb` connection under `connections:`.
    pub(crate) connection: String,
    /// Collection (or view) name in the connection's database.
    pub(crate) collection: String,
    /// Destination table created or replaced in the pipeline database.
    pub(crate) output: String,
    /// Optional list of field names to read. Mutually exclusive with `pipeline`.
    #[serde(default)]
    pub(crate) fields: Option<Vec<String>>,
    /// Optional read-only aggregation pipeline as a JSON array of stage objects. `$out`
    /// and `$merge` are refused anywhere inside it.
    #[serde(default)]
    pub(crate) pipeline: Option<String>,
}

impl MongodbReadConfig {
    pub(crate) fn parse(with: &Value) -> Result<Self> {
        let refuse = |message: String| Error::ManifestValidation(format!("{NAME}: {message}"));
        let cfg: Self = serde_yaml::from_value(with.clone())
            .map_err(|e| refuse(format!("invalid `with:` config: {e}")))?;

        if crate::manifest::check_protocol_name(&cfg.connection).is_err() {
            return Err(refuse(
                "`connection` must be the name of a connection declared under connections:"
                    .to_string(),
            ));
        }
        if cfg.collection.trim().is_empty() || cfg.collection.bytes().any(|b| b < 0x20) {
            return Err(refuse(
                "`collection` must be a non-empty collection name without control characters"
                    .to_string(),
            ));
        }
        validate_table_ref(NAME, "output", &cfg.output)?;

        if cfg.fields.is_some() && cfg.pipeline.is_some() {
            return Err(refuse(
                "specify either `fields` or `pipeline`, not both".to_string(),
            ));
        }

        if let Some(fields) = &cfg.fields {
            if fields.is_empty() {
                return Err(refuse(
                    "`fields` must list at least one field, or be omitted to read every field"
                        .to_string(),
                ));
            }
            let mut seen = BTreeSet::new();
            for field in fields {
                if field.trim().is_empty() || field.bytes().any(|b| b < 0x20) {
                    return Err(refuse(
                        "each entry in `fields` must be a non-empty field name without control \
                         characters"
                            .to_string(),
                    ));
                }
                if !seen.insert(field.as_str()) {
                    return Err(refuse(format!("`fields` names '{field}' more than once")));
                }
            }
        }

        let _ = cfg.parsed_pipeline()?;
        Ok(cfg)
    }

    /// Parse and validate `pipeline` into a JSON array of stage objects, refusing writing
    /// stages (`$out`, `$merge`, nested included).
    pub(crate) fn parsed_pipeline(&self) -> Result<Option<Json>> {
        let Some(text) = &self.pipeline else {
            return Ok(None);
        };
        let refuse = |message: String| Error::ManifestValidation(format!("{NAME}: {message}"));
        let parsed: Json = serde_json::from_str(text)
            .map_err(|e| refuse(format!("`pipeline` is not valid JSON: {e}")))?;
        validate_pipeline_json(&parsed).map_err(refuse)?;
        Ok(Some(parsed))
    }
}

pub(crate) struct MongodbRead;

impl Operator for MongodbRead {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    /// A MongoDB collection's documents live outside the Protocol and can change between
    /// runs, so `mongodb_read@1` always runs.
    fn always_runs(&self) -> bool {
        true
    }

    fn connection<'a>(&self, with: &'a Value) -> Option<ConnectionUse<'a>> {
        Some(ConnectionUse {
            name: with.get("connection")?.as_str()?,
            writes: false,
            reads: None,
        })
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = MongodbReadConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(
            format!("{}.{}", cfg.connection, cfg.collection),
            AssetKind::Remote,
        );
        assets.record_produces(cfg.output, AssetKind::Table);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = MongodbReadConfig::parse(with)?;
        let _ = cfg.parsed_pipeline()?;
        let Some(handed) = ctx.connection.as_ref() else {
            return Err(failed(
                NAME,
                format!(
                    "connection '{}' was not handed to the step; it runs as a step of `arc run`",
                    cfg.connection
                ),
            ));
        };
        if handed.connection.r#type != ConnectionType::Mongodb {
            return Err(failed(
                NAME,
                format!(
                    "connection '{}' is {}, not mongodb",
                    cfg.connection,
                    handed.connection.r#type.canonical_name()
                ),
            ));
        }

        let (conn_payload, mut secrets) = connection_payload(&handed.connection, &handed.env)
            .map_err(|e| failed(NAME, ctx.scrubber.scrub(&e.message)))?;
        secrets.extend(handed.scrub.iter().cloned());

        let scratch = crate::inspect::ScratchDir::new()
            .map_err(|e| failed(NAME, format!("create scratch dir: {e}")))?;
        let jsonl_path = scratch.path().join("rows.jsonl");

        let timeout_ms = ctx
            .timeout
            .map(|limit| u64::try_from(limit.as_millis()).unwrap_or(u64::MAX).max(1));

        let req = build_read_request(&cfg, conn_payload, &jsonl_path, timeout_ms);

        let payload =
            run_script(&req, &secrets, ctx.timeout, None, Some(ctx.strip_env)).map_err(|e| {
                if e.code == DatabaseErrorCode::TimeLimit {
                    Error::StepTimeout {
                        step: ctx.step_name.to_string(),
                    }
                } else {
                    failed(NAME, ctx.scrubber.scrub(&e.message))
                }
            })?;

        let expected_rows = payload.get("rows").and_then(Json::as_u64).unwrap_or(0);
        let column_schema = extract_column_schema(&payload);
        let max_line_bytes = payload
            .get("max_line_bytes")
            .and_then(Json::as_u64)
            .unwrap_or(0);
        let loaded = load_jsonl_into_table(
            ctx.db_path,
            &cfg.output,
            &jsonl_path,
            expected_rows,
            cfg.fields.as_deref(),
            &column_schema,
            max_line_bytes,
        )?;

        let stderr = format!(
            "{NAME}: read {loaded} row(s) from {} in {} into {}\n",
            cfg.collection, cfg.connection, cfg.output
        );
        Ok(StepOutput {
            stderr,
            stdout: None,
            report: Some(json!({
                "connection": cfg.connection,
                "collection": cfg.collection,
                "output": cfg.output,
                "rows": loaded,
            })),
            child_run: None,
        })
    }
}

/// Build the JSON request sent to `mongodb.py`. Passes `pipeline_json` as the raw text
/// the author wrote so `serde_json`'s alphabetical key sorting never reorders `$sort` or
/// embedded-document `$match` keys.
fn build_read_request(
    cfg: &MongodbReadConfig,
    conn_payload: Json,
    jsonl_path: &Path,
    timeout_ms: Option<u64>,
) -> Json {
    let mut req = json!({
        "action": "read",
        "connection": conn_payload,
        "collection": cfg.collection,
        "out_path": jsonl_path.to_string_lossy(),
        "timeout_ms": timeout_ms,
    });
    if let Some(fields) = &cfg.fields {
        req["fields"] = json!(fields);
    }
    if let Some(pipeline_json) = &cfg.pipeline {
        req["pipeline_json"] = json!(pipeline_json);
    }
    req
}

/// Deduplicated top-level field names for a `fields:` projection (`customer.city` ->
/// `customer`), preserving first-seen order.
fn top_level_fields(fields: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for field in fields {
        let top = field.split('.').next().unwrap_or(field.as_str());
        if seen.insert(top) {
            out.push(top.to_string());
        }
    }
    out
}

/// Assign DuckDB-unique column names for requested top-level `fields:` when the
/// collection returns zero documents, giving case-variant clashes the same `_1`, `_2`
/// suffix that `mongodb.py` assigns when documents are present.
fn empty_table_field_names(fields: &[String]) -> Vec<String> {
    let mut used_lower = BTreeSet::new();
    let mut out = Vec::new();
    for name in top_level_fields(fields) {
        let lower = name.to_ascii_lowercase();
        let col = if !used_lower.contains(&lower) {
            name
        } else {
            let mut suffix = 1usize;
            loop {
                let candidate = format!("{name}_{suffix}");
                if !used_lower.contains(&candidate.to_ascii_lowercase()) {
                    break candidate;
                }
                suffix += 1;
            }
        };
        used_lower.insert(col.to_ascii_lowercase());
        out.push(col);
    }
    out
}

/// Load a JSON Lines file written by `mongodb.py` into `output` in `db_path` inside one
/// transaction using DuckDB's `read_json(..., auto_detect=false, records=true, columns=...)`
/// with the exact recursive BSON-derived `column_schema`. Strings stay verbatim `VARCHAR`
/// (top-level and nested), sparse fields always become columns, top-level BSON dates
/// within years 1 to 9999 become `TIMESTAMPTZ` (out-of-range dates arrive as
/// `DatetimeMS(<ms>)` text, making an all-out-of-range column `VARCHAR` and a mixed
/// column `JSON`), embedded documents stay `STRUCT` (falling back to `JSON` when empty,
/// past 100 keys, on case-variant keys, or past depth 8), arrays stay `LIST`, mixed-type
/// fields become `JSON`, and any top-level field requested in `fields` that appeared in
/// no returned document is included as nullable `VARCHAR`.
fn load_jsonl_into_table(
    db_path: &Path,
    output: &str,
    jsonl_path: &Path,
    expected_rows: u64,
    fields: Option<&[String]>,
    column_schema: &[(String, String)],
    max_line_bytes: u64,
) -> Result<u64> {
    let conn = crate::scratch_duckdb::open(db_path)
        .map_err(|e| failed(NAME, format!("open db {}: {e}", db_path.display())))?;
    conn.execute_batch("BEGIN TRANSACTION;")
        .map_err(|e| failed(NAME, format!("begin transaction: {e}")))?;

    let load = (|| -> Result<u64> {
        if let (Some(schema), _) = split_table_ref(output) {
            conn.execute_batch(&format!(
                "CREATE SCHEMA IF NOT EXISTS {};",
                quote_ident(schema)
            ))
            .map_err(|e| failed(NAME, format!("create schema '{schema}': {e}")))?;
        }
        let target = quote_table_ref(output);
        if expected_rows == 0 || std::fs::metadata(jsonl_path).is_ok_and(|m| m.len() == 0) {
            let cols = match fields {
                Some(list) if !list.is_empty() => empty_table_field_names(list)
                    .iter()
                    .map(|f| format!("{} VARCHAR", quote_ident(f)))
                    .collect::<Vec<_>>()
                    .join(", "),
                _ => "\"_id\" VARCHAR".to_string(),
            };
            conn.execute_batch(&format!("CREATE OR REPLACE TABLE {target} ({cols});"))
                .map_err(|e| failed(NAME, format!("create empty table '{output}': {e}")))?;
            return Ok(0);
        }

        let mut cols: Vec<(String, String)> = column_schema.to_vec();
        if let Some(list) = fields {
            for col in top_level_fields(list) {
                if !cols
                    .iter()
                    .any(|(existing, _)| existing.eq_ignore_ascii_case(&col))
                {
                    cols.push((col, "VARCHAR".to_string()));
                }
            }
        }
        if cols.is_empty() {
            cols.push(("_id".to_string(), "VARCHAR".to_string()));
        }

        let path_lit = format!("'{}'", jsonl_path.to_string_lossy().replace('\'', "''"));
        let columns_expr = format_read_json_columns(&cols);
        let max_obj_arg = read_json_max_object_size_arg(max_line_bytes);
        conn.execute_batch(&format!(
            "CREATE OR REPLACE TABLE {target} AS \
             SELECT * FROM read_json({path_lit}, format='newline_delimited', \
             auto_detect=false, records=true, columns={columns_expr}{max_obj_arg});"
        ))
        .map_err(|e| failed(NAME, format!("load rows into '{output}': {e}")))?;

        let count: i64 = conn
            .query_row(&format!("SELECT count(*) FROM {target}"), [], |r| r.get(0))
            .map_err(|e| failed(NAME, format!("count rows in '{output}': {e}")))?;
        Ok(u64::try_from(count).unwrap_or(0))
    })();

    match load {
        Ok(rows) => {
            conn.execute_batch("COMMIT;")
                .map_err(|e| failed(NAME, format!("commit '{output}': {e}")))?;
            Ok(rows)
        }
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(err)
        }
    }
}

#[cfg(test)]
pub(crate) fn plan(with: &Value) -> Result<Json> {
    let cfg = MongodbReadConfig::parse(with)?;
    let _ = cfg.parsed_pipeline()?;
    Ok(json!({
        "connection": cfg.connection,
        "collection": cfg.collection,
        "output": cfg.output,
        "fields": cfg.fields,
        "pipeline": cfg.pipeline,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_configs_parse_and_declare_assets() {
        let yaml: Value = serde_yaml::from_str(
            "connection: docs\ncollection: orders\noutput: raw_orders\nfields: [name, total]\n",
        )
        .unwrap();
        let cfg = MongodbReadConfig::parse(&yaml).unwrap();
        assert_eq!(cfg.connection, "docs");
        assert_eq!(cfg.collection, "orders");
        assert_eq!(cfg.output, "raw_orders");

        let assets = MongodbRead.assets(&yaml).unwrap();
        assert_eq!(assets.reads, vec!["docs.orders"]);
        assert_eq!(assets.produces, vec!["raw_orders"]);
        assert!(MongodbRead.always_runs());
        assert!(!MongodbRead.publishes());
    }

    #[test]
    fn writing_pipeline_stages_are_refused_at_parse() {
        let cases = [
            r#"[{"$out": "target"}]"#,
            r#"[{"$merge": {"into": "target"}}]"#,
            r#"[{"$facet": {"a": [{"$out": "target"}]}}]"#,
            r#"[{"$unionWith": {"coll": "other", "pipeline": [{"$merge": {"into": "t"}}]}}]"#,
        ];
        for pipe in cases {
            let yaml: Value = serde_yaml::from_str(&format!(
                "connection: docs\ncollection: orders\noutput: out\npipeline: '{pipe}'\n"
            ))
            .unwrap();
            let err = MongodbReadConfig::parse(&yaml).unwrap_err().to_string();
            assert!(err.contains("writes to the database"), "{pipe}: {err}");
        }
    }

    #[test]
    fn fields_and_pipeline_together_are_refused() {
        let yaml: Value = serde_yaml::from_str(
            "connection: docs\ncollection: orders\noutput: out\nfields: [a]\npipeline: '[]'\n",
        )
        .unwrap();
        let err = MongodbReadConfig::parse(&yaml).unwrap_err().to_string();
        assert!(err.contains("not both"), "{err}");
    }

    #[test]
    fn load_jsonl_into_table_adds_absent_requested_fields_and_normalizes_dotted_fields() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pipe.duckdb");
        let jsonl_path = dir.path().join("rows.jsonl");
        std::fs::write(
            &jsonl_path,
            "{\"sku\":\"A\",\"customer\":{\"city\":\"Sydney\"}}\n",
        )
        .unwrap();

        let requested = vec![
            "sku".to_string(),
            "customer.city".to_string(),
            "customer.name".to_string(),
            "missing_note".to_string(),
        ];
        let schema = vec![
            ("sku".to_string(), "VARCHAR".to_string()),
            (
                "customer".to_string(),
                "STRUCT(\"city\" VARCHAR)".to_string(),
            ),
        ];
        let rows = load_jsonl_into_table(
            &db_path,
            "orders",
            &jsonl_path,
            1,
            Some(&requested),
            &schema,
            0,
        )
        .unwrap();
        assert_eq!(rows, 1);

        let conn = crate::scratch_duckdb::open(&db_path).unwrap();
        let (sku, city, note, customer_ty): (String, String, Option<String>, String) = conn
            .query_row(
                "SELECT sku, customer.city, missing_note, typeof(customer) FROM orders",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(sku, "A");
        assert_eq!(city, "Sydney");
        assert_eq!(note, None);
        assert!(customer_ty.starts_with("STRUCT("), "{customer_ty}");
        drop(conn);

        // Empty JSONL with dotted fields produces the same deduplicated top-level columns.
        let empty_path = dir.path().join("empty.jsonl");
        std::fs::write(&empty_path, "").unwrap();
        let empty_rows = load_jsonl_into_table(
            &db_path,
            "empty_orders",
            &empty_path,
            0,
            Some(&requested),
            &[],
            0,
        )
        .unwrap();
        assert_eq!(empty_rows, 0);
        let conn = crate::scratch_duckdb::open(&db_path).unwrap();
        let cols: Vec<String> = conn
            .prepare("DESCRIBE empty_orders")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<duckdb::Result<_>>()
            .unwrap();
        assert_eq!(cols, vec!["sku", "customer", "missing_note"]);
        drop(conn);

        // Case-variant requested fields on an empty collection match the suffixed names
        // that mongodb.py emits when rows are present, skipping already-used suffixes.
        let case_fields = vec![
            "Email".to_string(),
            "email".to_string(),
            "EMAIL".to_string(),
        ];
        assert_eq!(
            load_jsonl_into_table(
                &db_path,
                "empty_case_variants",
                &empty_path,
                0,
                Some(&case_fields),
                &[],
                0,
            )
            .unwrap(),
            0
        );
        let conn = crate::scratch_duckdb::open(&db_path).unwrap();
        let case_cols: Vec<String> = conn
            .prepare("DESCRIBE empty_case_variants")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<duckdb::Result<_>>()
            .unwrap();
        assert_eq!(case_cols, vec!["Email", "email_1", "EMAIL_2"]);
    }

    #[test]
    fn load_jsonl_into_table_preserves_verbatim_strings_and_sparse_fields() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pipe.duckdb");
        let jsonl_path = dir.path().join("rows.jsonl");
        std::fs::write(
            &jsonl_path,
            concat!(
                "{\"time_str\":\"09:30\",\"none_str\":\"none\",\"offset_str\":\"2026-01-15T09:00:00+10:00\",",
                "\"upper_uuid\":\"ABCDEF01-2345-6789-ABCD-EF0123456789\",",
                "\"nested\":{\"t\":\"1:30\",\"n\":\"none\",\"u\":\"ABCDEF01-2345-6789-ABCD-EF0123456789\"},",
                "\"arr\":[\"09:30\",\"none\"],",
                "\"bson_dt\":\"2026-01-15T00:00:00+00:00\",\"mix_dt\":\"2026-01-15T00:00:00+00:00\"}\n",
                "{\"time_str\":\"1:30\",\"none_str\":\"none\",\"offset_str\":\"2026-01-16T09:00:00+10:00\",",
                "\"upper_uuid\":\"ABCDEF01-2345-6789-ABCD-EF0123456780\",",
                "\"nested\":{\"t\":\"09:30\",\"n\":\"none\",\"u\":\"ABCDEF01-2345-6789-ABCD-EF0123456780\"},",
                "\"arr\":[\"1:30\"],",
                "\"bson_dt\":\"2026-06-20T00:00:00+00:00\",\"mix_dt\":\"not-a-date\"}\n",
            ),
        )
        .unwrap();

        let schema: Vec<(String, String)> = [
            ("time_str", "VARCHAR"),
            ("none_str", "VARCHAR"),
            ("offset_str", "VARCHAR"),
            ("upper_uuid", "VARCHAR"),
            (
                "nested",
                "STRUCT(\"t\" VARCHAR, \"n\" VARCHAR, \"u\" VARCHAR)",
            ),
            ("arr", "VARCHAR[]"),
            ("bson_dt", "TIMESTAMPTZ"),
            ("mix_dt", "JSON"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

        let loaded =
            load_jsonl_into_table(&db_path, "typed", &jsonl_path, 2, None, &schema, 0).unwrap();
        assert_eq!(loaded, 2);

        let conn = crate::scratch_duckdb::open(&db_path).unwrap();
        let row: (
            String,
            String,
            String,
            String,
            String,
            String,
            String,
            String,
        ) = conn
            .query_row(
                "SELECT time_str, none_str, offset_str, upper_uuid, nested.t, nested.u, \
                 typeof(bson_dt), typeof(mix_dt) FROM typed LIMIT 1",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(row.0, "09:30");
        assert_eq!(row.1, "none");
        assert_eq!(row.2, "2026-01-15T09:00:00+10:00");
        assert_eq!(row.3, "ABCDEF01-2345-6789-ABCD-EF0123456789");
        assert_eq!(row.4, "1:30");
        assert_eq!(row.5, "ABCDEF01-2345-6789-ABCD-EF0123456789");
        assert_eq!(row.6, "TIMESTAMP WITH TIME ZONE");
        assert_eq!(row.7, "JSON");
        drop(conn);

        // Sparse field: 1 row with `discount: 5` and 19 `{}` rows (5% appearance).
        // Must load as a single `discount` column holding 5 (no `json` MAP column).
        let sparse_path = dir.path().join("sparse.jsonl");
        let mut lines = String::from("{\"discount\":5}\n");
        for _ in 0..19 {
            lines.push_str("{}\n");
        }
        std::fs::write(&sparse_path, lines).unwrap();
        let sparse_schema = vec![("discount".to_string(), "BIGINT".to_string())];
        let sparse_fields = vec!["discount".to_string()];
        let loaded_sparse = load_jsonl_into_table(
            &db_path,
            "sparse_orders",
            &sparse_path,
            20,
            Some(&sparse_fields),
            &sparse_schema,
            0,
        )
        .unwrap();
        assert_eq!(loaded_sparse, 20);

        let conn = crate::scratch_duckdb::open(&db_path).unwrap();
        let cols: Vec<String> = conn
            .prepare("DESCRIBE sparse_orders")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<duckdb::Result<_>>()
            .unwrap();
        assert_eq!(cols, vec!["discount"]);
        let (total, non_null, sum_val): (i64, i64, i64) = conn
            .query_row(
                "SELECT count(*), count(discount), sum(discount) FROM sparse_orders",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((total, non_null, sum_val), (20, 1, 5));
        drop(conn);

        // One row > 16 MiB in JSON Lines loads cleanly via `maximum_object_size`.
        let big_path = dir.path().join("big.jsonl");
        let big_len = 17_000_000usize;
        let big_line = format!("{{\"blob\":\"{}\"}}\n", "B".repeat(big_len));
        let big_bytes = big_line.len() as u64;
        std::fs::write(&big_path, &big_line).unwrap();
        let big_schema = vec![("blob".to_string(), "VARCHAR".to_string())];
        let loaded_big = load_jsonl_into_table(
            &db_path,
            "big_orders",
            &big_path,
            1,
            None,
            &big_schema,
            big_bytes,
        )
        .unwrap();
        assert_eq!(loaded_big, 1);
        let conn = crate::scratch_duckdb::open(&db_path).unwrap();
        let got_len: i64 = conn
            .query_row("SELECT length(blob) FROM big_orders", [], |r| r.get(0))
            .unwrap();
        assert_eq!(got_len as usize, big_len);
    }

    #[test]
    fn build_read_request_preserves_pipeline_key_order() {
        let yaml: Value = serde_yaml::from_str(
            "connection: docs\ncollection: orders\noutput: out\n\
             pipeline: '[{\"$sort\": {\"total\": -1, \"name\": 1}}, {\"$limit\": 10}]'\n",
        )
        .unwrap();
        let cfg = MongodbReadConfig::parse(&yaml).unwrap();
        let req = build_read_request(&cfg, json!({}), Path::new("/tmp/rows.jsonl"), None);
        let serialized = serde_json::to_string(&req).unwrap();
        let total_pos = serialized.find("total").expect("total present");
        let name_pos = serialized.find("name").expect("name present");
        assert!(
            total_pos < name_pos,
            "pipeline key order must keep `total` before `name`: {serialized}"
        );
    }
}
