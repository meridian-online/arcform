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
    /// What to do with a part of the log that cannot be read. Default: `fail`.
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
    use std::borrow::Cow;
    use std::collections::HashSet;
    use std::fs::File;
    use std::io::{BufReader, Cursor, Read};
    use std::path::Path;
    use std::sync::Arc;

    use duckdb::types::{TimeUnit, Value};
    use evtx::binxml::deserializer::BinXmlDeserializer;
    use evtx::binxml::name::BinXmlName;
    use evtx::binxml::value_variant::BinXmlValue;
    use evtx::err::{SerializationError, SerializationResult};
    use evtx::model::xml::{BinXmlPI, XmlElement};
    use evtx::{
        BinXmlOutput, EvtxChunk, EvtxChunkData, EvtxRecord, EvtxRecordHeader, ParserSettings,
    };
    use serde_json::{Map, Value as Json};

    use super::super::table_load::{Column, Loader, OnError, failed, no_panic, step_output, text};
    use super::{EvtxReadConfig, NAME};
    use crate::engine::StepOutput;
    use crate::error::{Error, Result};
    use crate::operator::OpContext;

    /// A log is a header, then chunks that each hold their own events and strings.
    const HEADER_SIZE: usize = 4096;
    const CHUNK_SIZE: usize = 65_536;
    /// Where a chunk's events start, after its header.
    const EVENTS_START: usize = 512;
    /// An event's marker, size, number and time, and its size again.
    const SMALLEST_EVENT: usize = 28;

    /// Where each of a chunk's events starts, and why the rest cannot be found if damage
    /// hides them. A chunk is refused whole when its tables of names or templates loop, which
    /// the crate would follow for ever.
    fn check_chunk(chunk: &[u8]) -> std::result::Result<(Vec<usize>, Option<String>), String> {
        let word = |at: usize| {
            let bytes = chunk.get(at..at + 4)?;
            Some(u32::from_le_bytes(bytes.try_into().ok()?) as usize)
        };
        let end = word(48).unwrap_or_default();
        if !(EVENTS_START..=chunk.len()).contains(&end) {
            return Err(format!("a chunk says its events end at byte {end}"));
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
        let mut events = Vec::new();
        let mut at = EVENTS_START;
        while at < end {
            if !chunk[at..].starts_with(b"\x2a\x2a\0\0") {
                return Ok((
                    events,
                    Some(format!("there is no event at byte {at} of a chunk")),
                ));
            }
            let size = word(at + 4).unwrap_or_default();
            if size < SMALLEST_EVENT || at + size > end {
                return Ok((
                    events,
                    Some(format!("an event gives its size as {size} bytes")),
                ));
            }
            events.push(at);
            at += size;
        }
        Ok((events, None))
    }

    /// The number, time and JSON of the event that starts at byte `at` of a chunk.
    /// `check_chunk` has found it, so one that cannot be read costs none of the others.
    fn read_event(chunk: &EvtxChunk, at: usize) -> std::result::Result<(u64, i64, Json), String> {
        let mut cursor = Cursor::new(&chunk.data[at..]);
        let header = EvtxRecordHeader::from_reader(&mut cursor).map_err(|e| e.to_string())?;
        let tokens = BinXmlDeserializer::init(
            chunk.data,
            at as u64 + cursor.position(),
            Some(chunk),
            false,
            chunk.settings.get_ansi_codec(),
        )
        .iter_tokens(Some(header.record_data_size()))
        .and_then(Iterator::collect)
        .map_err(|e| format!("event {}: {e}", header.event_record_id))?;
        let record = EvtxRecord {
            chunk,
            event_record_id: header.event_record_id,
            timestamp: header.timestamp,
            tokens,
            settings: Arc::clone(&chunk.settings),
        };
        let mut json = EventJson::default();
        record.into_output(&mut json).map_err(|e| e.to_string())?;
        Ok((
            header.event_record_id,
            header.timestamp.timestamp_micros(),
            Json::Object(json.root),
        ))
    }

    /// Run `read`, giving a panic in the crate as a reason like any other.
    fn guarded<T>(
        path: &Path,
        read: impl FnOnce() -> std::result::Result<T, String>,
    ) -> std::result::Result<T, String> {
        no_panic(NAME, path, || Ok(read())).unwrap_or_else(|e| {
            Err(match e {
                Error::StepFailed { stderr, .. } => stderr.replacen("evtx_read: ", "", 1),
                other => other.to_string(),
            })
        })
    }

    /// An open element of an event.
    #[derive(Default)]
    struct Element {
        key: String,
        attributes: Map<String, Json>,
        text: String,
        /// The parts of a value that is a list, as older event sources write their data.
        list: Option<Vec<Json>>,
        children: Map<String, Json>,
    }

    impl Element {
        fn add_text(&mut self, text: &str) {
            match &mut self.list {
                Some(list) if !text.is_empty() => list.push(text.into()),
                Some(_) => {}
                None => self.text.push_str(text),
            }
        }

        /// Add the parts of a list, after any text already before it.
        fn add_list(&mut self, items: impl Iterator<Item = Json>) {
            let text = std::mem::take(&mut self.text);
            let list = self.list.get_or_insert_default();
            if !text.is_empty() {
                list.push(text.into());
            }
            list.extend(items);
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
            let text = match self.list {
                Some(list) => Json::Array(list),
                None if self.text.is_empty() => Json::Null,
                None => Json::String(self.text),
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

    /// Builds an event's JSON, keeping every element. The crate's own builder joins the
    /// text of repeated elements and keeps the attributes of the last alone.
    #[derive(Default)]
    struct EventJson {
        open: Vec<Element>,
        root: Map<String, Json>,
    }

    impl EventJson {
        fn innermost(&mut self) -> SerializationResult<&mut Element> {
            self.open
                .last_mut()
                .ok_or_else(|| malformed("text or a closing tag outside an element"))
        }
    }

    fn malformed(what: &str) -> SerializationError {
        SerializationError::JsonStructureError {
            message: what.to_string(),
        }
    }

    impl BinXmlOutput for EventJson {
        fn visit_start_of_stream(&mut self) -> SerializationResult<()> {
            Ok(())
        }

        fn visit_end_of_stream(&mut self) -> SerializationResult<()> {
            if self.open.is_empty() {
                Ok(())
            } else {
                Err(malformed("the event ends inside an element"))
            }
        }

        fn visit_open_start_element(&mut self, tag: &XmlElement) -> SerializationResult<()> {
            let name = tag.name.as_str();
            let mut element = Element::default();
            for attribute in &tag.attributes {
                let value = attribute.value.as_cow_str();
                // `<Data Name="TargetUserName">` is the field `TargetUserName`.
                if name == "Data" && attribute.name.as_str() == "Name" {
                    element.key = value.into_owned();
                } else if !value.is_empty() {
                    let key = attribute.name.as_str().to_string();
                    element.attributes.insert(key, value.into());
                }
            }
            if element.key.is_empty() {
                element.key = name.to_string();
            }
            self.open.push(element);
            Ok(())
        }

        fn visit_close_element(&mut self, _: &XmlElement) -> SerializationResult<()> {
            self.innermost()?;
            if let Some(element) = self.open.pop() {
                element.close(match self.open.last_mut() {
                    Some(parent) => &mut parent.children,
                    None => &mut self.root,
                });
            }
            Ok(())
        }

        fn visit_characters(&mut self, value: Cow<BinXmlValue>) -> SerializationResult<()> {
            let element = self.innermost()?;
            match value.as_ref() {
                // JSON has no NaN, and the crate has no JSON for a size.
                BinXmlValue::Real32ArrayType(items) => {
                    element.add_list(items.iter().map(|item| item.to_string().into()));
                }
                BinXmlValue::Real64ArrayType(items) => {
                    element.add_list(items.iter().map(|item| item.to_string().into()));
                }
                BinXmlValue::SizeTType(_) => element.add_text(&value.as_cow_str()),
                other => match Json::from(other.clone()) {
                    Json::Array(items) => {
                        element.add_list(items.into_iter().map(|item| match item {
                            Json::Null | Json::String(_) => item,
                            other => Json::String(other.to_string()),
                        }));
                    }
                    _ => element.add_text(&value.as_cow_str()),
                },
            }
            Ok(())
        }

        fn visit_entity_reference(&mut self, entity: &BinXmlName) -> SerializationResult<()> {
            let character = match entity.as_str() {
                "amp" => "&",
                "lt" => "<",
                "gt" => ">",
                "quot" => "\"",
                "apos" => "'",
                other => return Err(malformed(&format!("the entity &{other}; has no meaning"))),
            };
            self.innermost()?.add_text(character);
            Ok(())
        }

        // The crate gives none of these: it refuses the first two while reading.
        fn visit_cdata_section(&mut self) -> SerializationResult<()> {
            Err(malformed("a CDATA section"))
        }

        fn visit_character_reference(&mut self, _: Cow<'_, str>) -> SerializationResult<()> {
            Err(malformed("a character reference"))
        }

        fn visit_processing_instruction(&mut self, _: &BinXmlPI) -> SerializationResult<()> {
            Err(malformed("a processing instruction"))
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
        let declared = u16::from_le_bytes([header[42], header[43]]);
        // Windows had the log open when it was copied, so its checksums may be out of date.
        let in_use = header[120] & 1 == 1;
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
        let mut altered = 0;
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
        let settings = Arc::new(ParserSettings::default());
        let loader = Loader::open(NAME, ctx.db_path)?;
        loader.table(&cfg.output, &columns, |push| {
            for read_so_far in 0_u64.. {
                let mut chunk = Vec::with_capacity(CHUNK_SIZE);
                log.by_ref()
                    .take(CHUNK_SIZE as u64)
                    .read_to_end(&mut chunk)
                    .map_err(|e| failed(NAME, format!("read {}: {e}", path.display())))?;
                if chunk.is_empty() {
                    // A log still in use can hold more than its header says, never fewer.
                    if read_so_far < u64::from(declared) {
                        skip(format!(
                            "the file ends after {read_so_far} of its {declared} chunks of events"
                        ))?;
                    }
                    break;
                }
                // Space set aside for events not yet logged.
                if chunk.iter().all(|byte| *byte == 0) {
                    continue;
                }
                if chunk.len() < CHUNK_SIZE {
                    skip("the file is cut off inside a chunk of events".to_string())?;
                    continue;
                }
                let opened = check_chunk(&chunk).and_then(|(events, broken)| {
                    let data = EvtxChunkData::new(chunk, false).map_err(|e| e.to_string())?;
                    Ok((data, events, broken))
                });
                let (mut data, events, broken) = match opened {
                    Ok(opened) => opened,
                    Err(e) => {
                        skip(e)?;
                        continue;
                    }
                };
                if let Some(e) = broken {
                    skip(e)?;
                } else if !in_use && !data.validate_checksum() {
                    if cfg.on_error == OnError::Fail {
                        skip("a chunk of events does not match its checksum".to_string())?;
                    }
                    altered += 1;
                }
                let parsed = guarded(path, || {
                    data.parse(Arc::clone(&settings)).map_err(|e| e.to_string())
                });
                let chunk = match parsed {
                    Ok(chunk) => chunk,
                    Err(e) => {
                        skip(e)?;
                        continue;
                    }
                };
                for at in events {
                    let (id, logged_at, json) = match guarded(path, || read_event(&chunk, at)) {
                        Ok(read) => read,
                        Err(e) => {
                            skip(e)?;
                            continue;
                        }
                    };
                    let system = &json["Event"]["System"];
                    push(vec![
                        i64::try_from(id).map_or(Value::Null, Value::BigInt),
                        Value::Timestamp(TimeUnit::Microsecond, logged_at),
                        number(&system["EventID"]),
                        number(&system["Level"]),
                        text(system["Provider_attributes"]["Name"].as_str()),
                        text(system["Channel"].as_str()),
                        text(system["Computer"].as_str()),
                        Value::Text(json.to_string()),
                    ])?;
                }
            }
            Ok(())
        })?;
        loader.finish()?;
        let mut notes = String::new();
        if skipped > 0 {
            notes = format!(
                "{NAME}: left out {skipped} part(s) of {} that cannot be read\n",
                path.display()
            );
        }
        if altered > 0 {
            notes.push_str(&format!(
                "{NAME}: {altered} chunk(s) of {} do not match their checksum, so events \
                 loaded from them may be wrong\n",
                path.display()
            ));
        }
        Ok(step_output(notes))
    }

    #[cfg(test)]
    mod tests {
        use evtx::model::xml::XmlAttribute;

        use super::*;

        fn name(text: &str) -> Cow<'static, BinXmlName> {
            let units: Vec<u16> = text.encode_utf16().collect();
            let mut bytes = u16::try_from(units.len()).unwrap().to_le_bytes().to_vec();
            bytes.extend(units.iter().flat_map(|unit| unit.to_le_bytes()));
            bytes.extend([0, 0]);
            Cow::Owned(BinXmlName::from_stream(&mut Cursor::new(&bytes[..])).unwrap())
        }

        fn string(text: &str) -> BinXmlValue<'static> {
            BinXmlValue::AnsiStringType(Cow::Owned(text.to_string()))
        }

        fn tag(tag: &str, attributes: &[(&str, &str)]) -> XmlElement<'static> {
            XmlElement {
                name: name(tag),
                attributes: attributes
                    .iter()
                    .map(|(key, value)| XmlAttribute {
                        name: name(key),
                        value: Cow::Owned(string(value)),
                    })
                    .collect(),
            }
        }

        #[test]
        fn every_part_of_an_event_is_kept() {
            let list = ["10.00.", "", "Free, retail"].map(String::from).to_vec();
            let mut json = EventJson::default();
            let event = tag("Event", &[]);
            json.visit_open_start_element(&event).unwrap();
            for (tag, value) in [
                (tag("Usage", &[("oid", "A")]), None),
                (tag("Usage", &[("oid", "B")]), None),
                (tag("X", &[("n", "1")]), Some(string("a"))),
                (tag("X", &[("n", "2")]), Some(string("b"))),
                (tag("Data", &[]), Some(BinXmlValue::StringArrayType(list))),
                (tag("Data", &[]), Some(BinXmlValue::UInt32Type(7))),
                (
                    tag("Data", &[]),
                    Some(BinXmlValue::Real32ArrayType(vec![0.1, 1.0, f32::NAN])),
                ),
                (tag("Data", &[("Name", "User")]), Some(string("ada"))),
                (tag("Empty", &[]), None),
            ] {
                json.visit_open_start_element(&tag).unwrap();
                if let Some(value) = value {
                    json.visit_characters(Cow::Owned(value)).unwrap();
                }
                json.visit_close_element(&tag).unwrap();
            }
            let mixed = tag("Mixed", &[]);
            json.visit_open_start_element(&mixed).unwrap();
            for value in [
                string("Codes: "),
                BinXmlValue::UInt16ArrayType(vec![1, 2]),
                string("."),
            ] {
                json.visit_characters(Cow::Owned(value)).unwrap();
            }
            json.visit_close_element(&mixed).unwrap();
            json.visit_close_element(&event).unwrap();
            json.visit_end_of_stream().unwrap();
            assert_eq!(
                Json::Object(json.root),
                serde_json::json!({"Event": {
                    "Usage_attributes": {"oid": "A"},
                    "Usage_1_attributes": {"oid": "B"},
                    "X": "a",
                    "X_attributes": {"n": "1"},
                    "X_1": "b",
                    "X_1_attributes": {"n": "2"},
                    "Data": ["10.00.", "", "Free, retail"],
                    "Data_1": "7",
                    "Data_2": ["0.1", "1", "NaN"],
                    "Mixed": ["Codes: ", "1", "2", "."],
                    "User": "ada",
                    "Empty": null,
                }})
            );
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
