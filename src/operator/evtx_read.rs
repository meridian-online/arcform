//! `evtx_read@1`: a Windows event log (`.evtx`) as a table, a row for each event, over
//! the `evtx` crate. No DuckDB extension reads the format.

#![cfg_attr(not(feature = "file-readers"), allow(dead_code))]

use serde::Deserialize;
use serde_yaml::Value;

use super::table_load::{self, OnError};
use super::{OpAssets, OpContext, Operator};
use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};

const NAME: &str = "evtx_read";

/// Typed `with:` configuration for `evtx_read@1`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EvtxReadConfig {
    /// The `.evtx` file, relative to the manifest dir.
    pub(crate) path: String,
    /// Destination table created or replaced in the pipeline database.
    pub(crate) output: String,
    /// What to do with an event that cannot be read. Default: `fail`.
    #[serde(default)]
    pub(crate) on_error: OnError,
}

impl EvtxReadConfig {
    fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("{NAME}: invalid `with:` config: {e}"))
        })?;
        table_load::validate(NAME, &cfg.path, &cfg.output)?;
        Ok(cfg)
    }
}

pub(crate) struct EvtxRead;

impl Operator for EvtxRead {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = EvtxReadConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.path, AssetKind::File);
        assets.record_produces(cfg.output, AssetKind::Table);
        Ok(assets)
    }

    #[cfg(not(feature = "file-readers"))]
    fn missing_feature(&self) -> Option<&'static str> {
        Some("file-readers")
    }

    #[cfg(not(feature = "file-readers"))]
    fn run(&self, _with: &Value, _ctx: &OpContext) -> Result<StepOutput> {
        Err(super::transport_missing(NAME, NAME, "file-readers"))
    }

    #[cfg(feature = "file-readers")]
    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        read::run(&EvtxReadConfig::parse(with)?, ctx)
    }
}

#[cfg(feature = "file-readers")]
mod read {
    use std::path::Path;

    use duckdb::types::{TimeUnit, Value};

    use super::super::table_load::{Column, Loader, OnError, failed, no_panic, step_output, text};
    use super::{EvtxReadConfig, NAME};
    use crate::engine::StepOutput;
    use crate::error::Result;
    use crate::operator::OpContext;

    /// A field of an event's `System` section as text, whatever JSON type it has.
    fn field(value: &serde_json::Value) -> Option<String> {
        match value {
            serde_json::Value::Null => None,
            serde_json::Value::String(s) => Some(s.clone()),
            other => Some(other.to_string()),
        }
    }

    fn number(value: &serde_json::Value) -> Value {
        value
            .as_i64()
            .or_else(|| value.as_str()?.parse().ok())
            .map_or(Value::Null, Value::BigInt)
    }

    pub(super) fn run(cfg: &EvtxReadConfig, ctx: &OpContext) -> Result<StepOutput> {
        let path = ctx.dir.join(&cfg.path);
        no_panic(NAME, &path, || load(cfg, ctx, &path))
    }

    fn load(cfg: &EvtxReadConfig, ctx: &OpContext, path: &Path) -> Result<StepOutput> {
        let settings = evtx::ParserSettings::new()
            // An attribute beside its element, so a field keeps one type in every event.
            .separate_json_attributes(true);
        let mut parser = evtx::EvtxParser::from_path(path)
            .map_err(|e| failed(NAME, format!("open {}: {e}", path.display())))?
            .with_configuration(settings);
        let columns = [
            Column::new("record_id", "BIGINT"),
            Column::new("logged_at", "TIMESTAMP"),
            Column::new("event_id", "BIGINT"),
            Column::new("level", "BIGINT"),
            Column::new("provider", "VARCHAR"),
            Column::new("channel", "VARCHAR"),
            Column::new("computer", "VARCHAR"),
            Column::new("event", "JSON"),
        ];
        let mut skipped = 0;
        let loader = Loader::open(NAME, ctx.db_path)?;
        loader.table(&cfg.output, &columns, |push| {
            for record in parser.records_json() {
                // An event is read only when its JSON is, so a damaged one is one case.
                let read = record.map_err(|e| e.to_string()).and_then(|record| {
                    let json: serde_json::Value =
                        serde_json::from_str(&record.data).map_err(|e| e.to_string())?;
                    Ok((record, json))
                });
                let (record, json) = match read {
                    Ok(read) => read,
                    Err(_) if cfg.on_error == OnError::Skip => {
                        skipped += 1;
                        continue;
                    }
                    Err(e) => {
                        return Err(failed(
                            NAME,
                            format!(
                                "an event of {} cannot be read: {e}. Set `on_error: skip` to \
                                 load the others",
                                path.display()
                            ),
                        ));
                    }
                };
                let system = &json["Event"]["System"];
                push(vec![
                    i64::try_from(record.event_record_id).map_or(Value::Null, Value::BigInt),
                    Value::Timestamp(TimeUnit::Microsecond, record.timestamp.as_microsecond()),
                    number(&system["EventID"]),
                    number(&system["Level"]),
                    text(field(&system["Provider_attributes"]["Name"])),
                    text(field(&system["Channel"])),
                    text(field(&system["Computer"])),
                    Value::Text(record.data),
                ])?;
            }
            Ok(())
        })?;
        loader.finish()?;
        Ok(step_output(match skipped {
            0 => String::new(),
            n => format!(
                "{NAME}: left out {n} part(s) of {} that cannot be read\n",
                path.display()
            ),
        }))
    }
}

/// What the step does, for the described-examples test.
#[cfg(test)]
pub(crate) fn plan(with: &Value) -> Result<serde_json::Value> {
    let cfg = EvtxReadConfig::parse(with)?;
    Ok(serde_json::json!({
        "path": cfg.path,
        "output": cfg.output,
        "on_error": cfg.on_error.as_str(),
    }))
}
