//! `mongodb_read@1`: reads a MongoDB collection (whole, projected to named fields, or
//! through a read-only aggregation pipeline) into a table in the Protocol's DuckDB
//! database, keeping embedded documents as `STRUCT`, arrays as `LIST`, and mixed-type
//! fields as `JSON`.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value as Json, json};
use serde_yaml::Value;

use crate::asset_kind::AssetKind;
use crate::connection::ConnectionType;
use crate::contract::quote_ident;
use crate::database::DatabaseErrorCode;
use crate::database::mongodb::{connection_payload, run_script, validate_pipeline_json};
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::operator::column_transform::{quote_table_ref, split_table_ref, validate_table_ref};
use crate::operator::table_cells::failed;
use crate::operator::{ConnectionUse, OpAssets, OpContext, Operator};

const NAME: &str = "mongodb_read";

/// Default timeout for a full collection read when the step sets no `timeout_sec:`.
const DEFAULT_READ_TIMEOUT_SECS: u64 = 300;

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
        let pipeline = cfg.parsed_pipeline()?;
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

        let timeout = ctx
            .timeout
            .unwrap_or_else(|| Duration::from_secs(DEFAULT_READ_TIMEOUT_SECS));
        let timeout_ms = u64::try_from(timeout.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);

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
        if let Some(pipeline) = &pipeline {
            req["pipeline"] = pipeline.clone();
        }

        let wall = if ctx.timeout.is_some() {
            timeout
        } else {
            timeout.saturating_add(Duration::from_secs(5))
        };
        let payload =
            run_script(&req, &secrets, wall, None, None, Some(ctx.strip_env)).map_err(|e| {
                if e.code == DatabaseErrorCode::TimeLimit {
                    Error::StepTimeout {
                        step: ctx.step_name.to_string(),
                    }
                } else {
                    failed(NAME, ctx.scrubber.scrub(&e.message))
                }
            })?;

        let expected_rows = payload.get("rows").and_then(Json::as_u64).unwrap_or(0);
        let loaded = load_jsonl_into_table(
            ctx.db_path,
            &cfg.output,
            &jsonl_path,
            expected_rows,
            cfg.fields.as_deref(),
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

/// Load a JSON Lines file written by `mongodb.py` into `output` in `db_path` inside one
/// transaction. DuckDB's `read_json` keeps embedded documents as `STRUCT`, arrays as
/// `LIST`, and mixed-type fields as `JSON`.
fn load_jsonl_into_table(
    db_path: &Path,
    output: &str,
    jsonl_path: &Path,
    expected_rows: u64,
    fields: Option<&[String]>,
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
                Some(list) if !list.is_empty() => list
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
        let path_lit = format!("'{}'", jsonl_path.to_string_lossy().replace('\'', "''"));
        conn.execute_batch(&format!(
            "CREATE OR REPLACE TABLE {target} AS \
             SELECT * FROM read_json({path_lit}, format='newline_delimited', \
             auto_detect=true, sample_size=-1);"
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
}
