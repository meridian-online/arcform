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
    use std::collections::HashSet;
    use std::fs::File;
    use std::io::{BufReader, Read};
    use std::path::Path;
    use std::sync::Arc;

    use duckdb::types::{TimeUnit, Value};
    use evtx::{EvtxChunkData, ParserSettings};
    use quick_xml::Reader;
    use quick_xml::events::{BytesStart, Event};
    use serde_json::{Map, Value as Json};

    use super::super::table_load::{Column, Loader, OnError, failed, no_panic, step_output, text};
    use super::{EvtxReadConfig, NAME};
    use crate::engine::StepOutput;
    use crate::error::Result;
    use crate::operator::OpContext;

    /// A log is a header, then chunks that each hold their own events and strings.
    const HEADER_SIZE: usize = 4096;
    const CHUNK_SIZE: usize = 65_536;
    /// Where a chunk's events start, after its header.
    const EVENTS_START: usize = 512;
    /// An event's marker, size, number and time, and its size again.
    const SMALLEST_EVENT: usize = 28;

    /// Refuse a chunk whose events or tables do not lead on, which the crate would follow
    /// for ever.
    fn check_chunk(chunk: &[u8]) -> std::result::Result<(), String> {
        let word = |at: usize| {
            let bytes = chunk.get(at..at + 4)?;
            Some(u32::from_le_bytes(bytes.try_into().ok()?) as usize)
        };
        let end = word(48).unwrap_or_default();
        if end > chunk.len() {
            return Err("a chunk's events run past its end".to_string());
        }
        let mut at = EVENTS_START;
        // The crate stops at whatever is not an event, and says so.
        while at < end && chunk[at..].starts_with(b"\x2a\x2a\0\0") {
            let size = word(at + 4).unwrap_or_default();
            if size < SMALLEST_EVENT || at + size > chunk.len() {
                return Err(format!("an event gives its size as {size} bytes"));
            }
            at += size;
        }
        // Chains of names and of templates, each entry starting with where the next is.
        for head in (128..EVENTS_START).step_by(4) {
            let mut seen = HashSet::new();
            let mut next = word(head).unwrap_or_default();
            while next != 0 {
                if !seen.insert(next) {
                    return Err("a chunk's table of names or templates loops".to_string());
                }
                next = word(next).unwrap_or_default();
            }
        }
        Ok(())
    }

    /// An open element of an event.
    #[derive(Default)]
    struct Element {
        key: String,
        attributes: Map<String, Json>,
        text: String,
        children: Map<String, Json>,
    }

    impl Element {
        fn open(tag: &BytesStart) -> std::result::Result<Self, String> {
            let name = String::from_utf8_lossy(tag.name().as_ref()).into_owned();
            let mut element = Element::default();
            for attribute in tag.attributes() {
                let attribute = attribute.map_err(|e| e.to_string())?;
                let value = attribute.unescape_value().map_err(|e| e.to_string())?;
                let key = String::from_utf8_lossy(attribute.key.as_ref()).into_owned();
                // `<Data Name="TargetUserName">` is the field `TargetUserName`.
                if name == "Data" && key == "Name" {
                    element.key = value.into_owned();
                } else {
                    element.attributes.insert(key, value.into());
                }
            }
            if element.key.is_empty() {
                element.key = name;
            }
            Ok(element)
        }

        /// Add this element, now closed, to those beside it, with its attributes under its
        /// key and `_attributes`. A key already taken is numbered: `Header`, `Header_1`.
        fn close(self, siblings: &mut Map<String, Json>) {
            let beside = |key: &str| format!("{key}_attributes");
            let mut key = self.key.clone();
            let mut n = 0;
            while siblings.contains_key(&key) || siblings.contains_key(&beside(&key)) {
                n += 1;
                key = format!("{}_{n}", self.key);
            }
            let text = if self.text.is_empty() {
                Json::Null
            } else {
                Json::String(self.text)
            };
            let content = if self.children.is_empty() {
                text
            } else {
                let mut children = self.children;
                if !text.is_null() {
                    children.insert("#text".to_string(), text);
                }
                Json::Object(children)
            };
            if self.attributes.is_empty() || !content.is_null() {
                siblings.insert(key.clone(), content);
            }
            if !self.attributes.is_empty() {
                siblings.insert(beside(&key), Json::Object(self.attributes));
            }
        }
    }

    /// An event's XML as JSON, keeping every element. The crate's own JSON joins the text
    /// of repeated elements and keeps the attributes of the last alone.
    fn event_json(xml: &str) -> std::result::Result<Json, String> {
        let mut reader = Reader::from_str(xml);
        let mut open: Vec<Element> = Vec::new();
        let mut root = Map::new();
        loop {
            match reader.read_event().map_err(|e| e.to_string())? {
                Event::Start(tag) => open.push(Element::open(&tag)?),
                Event::End(_) => {
                    let element = open.pop().ok_or("a closing tag with nothing open")?;
                    element.close(match open.last_mut() {
                        Some(parent) => &mut parent.children,
                        None => &mut root,
                    });
                }
                Event::Text(text) => {
                    let text = text.unescape().map_err(|e| e.to_string())?;
                    match open.last_mut() {
                        Some(element) => element.text.push_str(&text),
                        None if text.trim().is_empty() => {}
                        None => return Err("text outside its elements".to_string()),
                    }
                }
                Event::Eof if open.is_empty() => return Ok(Json::Object(root)),
                Event::Eof => return Err("the event ends inside an element".to_string()),
                // The crate writes a declaration and no empty tag, comment or CDATA section.
                _ => {}
            }
        }
    }

    fn number(value: &Json) -> Value {
        value
            .as_str()
            .and_then(|digits| digits.parse().ok())
            .map_or(Value::Null, Value::BigInt)
    }

    pub(super) fn run(cfg: &EvtxReadConfig, ctx: &OpContext) -> Result<StepOutput> {
        let path = ctx.dir.join(&cfg.path);
        no_panic(NAME, &path, || load(cfg, ctx, &path))
    }

    fn load(cfg: &EvtxReadConfig, ctx: &OpContext, path: &Path) -> Result<StepOutput> {
        let unopened =
            |e: &dyn std::fmt::Display| failed(NAME, format!("open {}: {e}", path.display()));
        let mut log = BufReader::new(File::open(path).map_err(|e| unopened(&e))?);
        let mut header = [0; HEADER_SIZE];
        log.read_exact(&mut header).map_err(|e| unopened(&e))?;
        if !header.starts_with(b"ElfFile\0") {
            return Err(unopened(&"it is not a Windows event log"));
        }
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
        let mut skip = |e: String| {
            if cfg.on_error == OnError::Skip {
                skipped += 1;
                return Ok(());
            }
            Err(failed(
                NAME,
                format!(
                    "part of {} cannot be read: {e}. Set `on_error: skip` to load the rest",
                    path.display()
                ),
            ))
        };
        let settings = Arc::new(ParserSettings::new().indent(false));
        let loader = Loader::open(NAME, ctx.db_path)?;
        loader.table(&cfg.output, &columns, |push| {
            loop {
                let mut chunk = Vec::with_capacity(CHUNK_SIZE);
                log.by_ref()
                    .take(CHUNK_SIZE as u64)
                    .read_to_end(&mut chunk)
                    .map_err(|e| failed(NAME, format!("read {}: {e}", path.display())))?;
                if chunk.is_empty() {
                    return Ok(());
                }
                // Space set aside for events not yet logged.
                if chunk.iter().all(|byte| *byte == 0) {
                    continue;
                }
                if chunk.len() < CHUNK_SIZE {
                    skip("the file is cut off inside a chunk of events".to_string())?;
                    continue;
                }
                let read = check_chunk(&chunk)
                    .and_then(|()| EvtxChunkData::new(chunk, false).map_err(|e| e.to_string()));
                let mut data = match read {
                    Ok(data) => data,
                    Err(e) => {
                        skip(e)?;
                        continue;
                    }
                };
                let mut events = match data.parse(Arc::clone(&settings)) {
                    Ok(events) => events,
                    Err(e) => {
                        skip(e.to_string())?;
                        continue;
                    }
                };
                for record in events.iter() {
                    let read = record
                        .and_then(|record| record.into_xml())
                        .map_err(|e| e.to_string())
                        .and_then(|record| Ok((event_json(&record.data)?, record)));
                    let (json, record) = match read {
                        Ok(read) => read,
                        Err(e) => {
                            skip(e)?;
                            continue;
                        }
                    };
                    let system = &json["Event"]["System"];
                    push(vec![
                        i64::try_from(record.event_record_id).map_or(Value::Null, Value::BigInt),
                        Value::Timestamp(
                            TimeUnit::Microsecond,
                            record.timestamp.timestamp_micros(),
                        ),
                        number(&system["EventID"]),
                        number(&system["Level"]),
                        text(system["Provider_attributes"]["Name"].as_str()),
                        text(system["Channel"].as_str()),
                        text(system["Computer"].as_str()),
                        Value::Text(json.to_string()),
                    ])?;
                }
            }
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

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn every_repeated_element_is_kept_with_its_own_attributes() {
            let json = event_json(
                r#"<?xml version="1.0" encoding="utf-8"?><Event><Usage oid="A"></Usage><Usage oid="B"></Usage><X n="1">a</X><X n="2">b</X><Data>c</Data><Data>d &amp; e</Data><Data Name="User">ada</Data><Empty></Empty></Event>"#,
            );
            assert_eq!(
                json.unwrap(),
                serde_json::json!({"Event": {
                    "Usage_attributes": {"oid": "A"},
                    "Usage_1_attributes": {"oid": "B"},
                    "X": "a",
                    "X_attributes": {"n": "1"},
                    "X_1": "b",
                    "X_1_attributes": {"n": "2"},
                    "Data": "c",
                    "Data_1": "d & e",
                    "User": "ada",
                    "Empty": null,
                }})
            );
            assert!(event_json("<Event><Data>").is_err());
        }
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
