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
    use std::collections::HashSet;
    use std::fs::File;
    use std::io::{BufReader, Cursor, Read};
    use std::path::Path;
    use std::sync::Arc;

    use duckdb::types::{TimeUnit, Value};
    use evtx::binxml::deserializer::BinXmlDeserializer;
    use evtx::binxml::name::BinXmlName;
    use evtx::binxml::value_variant::BinXmlValue;
    use evtx::model::deserialized::BinXMLDeserializedTokens as Token;
    use evtx::{EvtxChunk, EvtxChunkData, EvtxRecordHeader, ParserSettings};
    use serde_json::{Map, Value as Json};

    use super::super::table_load::{
        Column, Loader, OnError, cause, failed, no_panic, step_output, text,
    };
    use super::{EvtxReadConfig, NAME};
    use crate::engine::StepOutput;
    use crate::error::Result;
    use crate::operator::OpContext;

    /// A log is a header, then chunks that each hold their own events and strings.
    const HEADER_SIZE: usize = 4096;
    const CHUNK_SIZE: usize = 65_536;
    /// How deeply an event's templates may hold others; real ones hold two or three. One that
    /// holds itself would never end.
    const DEEPEST: usize = 32;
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
        let header = EvtxRecordHeader::from_reader(&mut cursor).map_err(|e| reason(&e))?;
        let start = at + usize::try_from(cursor.position()).unwrap_or_default();
        let tokens = tokens(chunk, start, header.record_data_size())
            .map_err(|e| format!("event {}: {e}", header.event_record_id))?;
        let mut json = EventJson::default();
        json.add(chunk, &tokens, &[], 0)
            .and_then(|()| json.finish())
            .map(|event| {
                let logged_at = header.timestamp.timestamp_micros();
                (header.event_record_id, logged_at, event)
            })
            .map_err(|e| format!("event {}: {e}", header.event_record_id))
    }

    /// The `size` bytes of an event or a template that start at byte `at` of a chunk.
    fn tokens<'a>(
        chunk: &'a EvtxChunk<'a>,
        at: usize,
        size: u32,
    ) -> std::result::Result<Vec<Token<'a>>, String> {
        let codec = chunk.settings.get_ansi_codec();
        BinXmlDeserializer::init(chunk.data, at as u64, Some(chunk), false, codec)
            .iter_tokens(Some(size))
            .and_then(Iterator::collect)
            .map_err(|e| reason(&e))
    }

    /// The name stored at byte `at` of a chunk.
    fn name(chunk: &EvtxChunk, at: u32) -> std::result::Result<String, String> {
        if let Some(name) = chunk.string_cache.get_cached_string(at) {
            return Ok(name.as_str().to_string());
        }
        // The next name in the chain and a hash come before the name.
        let mut cursor = Cursor::new(chunk.data);
        cursor.set_position(u64::from(at) + 6);
        BinXmlName::from_stream(&mut cursor)
            .map(|name| name.as_str().to_string())
            .map_err(|e| reason(&e))
    }

    /// An error of the crate and what caused it, on one line: its messages leave out the
    /// cause, and some end in a dump of the bytes.
    fn reason(error: &dyn std::error::Error) -> String {
        std::iter::successors(Some(error), |e| e.source())
            .filter_map(|e| Some(e.to_string().lines().next()?.trim().to_string()))
            .collect::<Vec<_>>()
            .join(": ")
    }

    /// Run `read`, giving a panic in the crate as a reason like any other.
    fn guarded<T>(
        path: &Path,
        read: impl FnOnce() -> std::result::Result<T, String>,
    ) -> std::result::Result<T, String> {
        no_panic(NAME, path, || Ok(read())).unwrap_or_else(|e| Err(cause(NAME, e)))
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
        fn add_list(&mut self, items: Vec<Json>) {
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
        /// The element whose tag is being read, and the attribute whose value is.
        tag: Option<(String, Element)>,
        attribute: Option<(String, String)>,
        open: Vec<Element>,
        root: Map<String, Json>,
    }

    impl EventJson {
        /// Add `tokens`, taking a template's gaps from `values`.
        fn add(
            &mut self,
            chunk: &EvtxChunk,
            tokens: &[Token],
            values: &[Token],
            depth: usize,
        ) -> std::result::Result<(), String> {
            if depth > DEEPEST {
                return Err("its templates hold each other without end".to_string());
            }
            for token in tokens {
                match token {
                    Token::TemplateInstance(used) => {
                        let at = used.template_def_offset;
                        let values = &used.substitution_array;
                        if let Some(template) = chunk.template_table.get_template(at) {
                            self.add(chunk, &template.tokens, values, depth + 1)?;
                        } else {
                            // One the chunk's table leaves out, as when Windows stopped
                            // without closing the log: where the next is, its id, its size.
                            let at = at as usize;
                            let size = chunk.data.get(at + 20..at + 24);
                            let size = size.and_then(|size| size.try_into().ok());
                            let size = size.ok_or("a template is outside its chunk")?;
                            let template = self::tokens(chunk, at + 24, u32::from_le_bytes(size))?;
                            self.add(chunk, &template, values, depth + 1)?;
                        }
                    }
                    Token::Substitution(gap) => {
                        let value = values.get(usize::from(gap.substitution_index));
                        if let Some(value) = value.filter(|_| !gap.ignore) {
                            self.add(chunk, std::slice::from_ref(value), &[], depth + 1)?;
                        }
                    }
                    Token::Value(BinXmlValue::BinXmlType(tokens)) => {
                        self.add(chunk, tokens, &[], depth + 1)?;
                    }
                    Token::Value(value) => self.value(value)?,
                    Token::EntityRef(entity) => self.entity(&name(chunk, entity.name.offset)?)?,
                    Token::OpenStartElement(tag) => self.start(name(chunk, tag.name.offset)?)?,
                    Token::Attribute(attribute) => {
                        self.attribute(name(chunk, attribute.name.offset)?)?;
                    }
                    Token::CloseStartElement => self.opened()?,
                    Token::CloseEmptyElement => {
                        self.opened()?;
                        self.close()?;
                    }
                    Token::CloseElement => self.close()?,
                    Token::FragmentHeader(_)
                    | Token::AttributeList
                    | Token::StartOfStream
                    | Token::EndOfStream => {}
                    Token::CDATASection
                    | Token::CharRef
                    | Token::PITarget(_)
                    | Token::PIData(_) => {
                        return Err("it holds markup that arc does not read".to_string());
                    }
                }
            }
            Ok(())
        }

        fn start(&mut self, name: String) -> std::result::Result<(), String> {
            if self.tag.is_some() {
                return Err("an element starts inside another's tag".to_string());
            }
            self.tag = Some((name, Element::default()));
            Ok(())
        }

        /// Start an attribute of the tag being read, storing the one before it.
        fn attribute(&mut self, name: String) -> std::result::Result<(), String> {
            if self.tag.is_none() {
                return Err("it has an attribute outside a tag".to_string());
            }
            self.store_attribute();
            self.attribute = Some((name, String::new()));
            Ok(())
        }

        fn store_attribute(&mut self) {
            let Some((key, value)) = self.attribute.take() else {
                return;
            };
            let Some((name, element)) = &mut self.tag else {
                return;
            };
            // `<Data Name="TargetUserName">` is the field `TargetUserName`.
            if name == "Data" && key == "Name" {
                element.key = value;
            } else if !value.is_empty() {
                element.attributes.insert(key, value.into());
            }
        }

        /// The tag being read has ended, and what follows is inside its element.
        fn opened(&mut self) -> std::result::Result<(), String> {
            self.store_attribute();
            let (name, mut element) = self.tag.take().ok_or("a tag ends that did not start")?;
            if element.key.is_empty() {
                element.key = name;
            }
            self.open.push(element);
            Ok(())
        }

        fn close(&mut self) -> std::result::Result<(), String> {
            let element = self
                .open
                .pop()
                .ok_or("an element ends that did not start")?;
            element.close(match self.open.last_mut() {
                Some(parent) => &mut parent.children,
                None => &mut self.root,
            });
            Ok(())
        }

        fn innermost(&mut self) -> std::result::Result<&mut Element, String> {
            if self.tag.is_some() {
                return Err("it has text inside a tag".to_string());
            }
            let element = self.open.last_mut();
            element.ok_or_else(|| "it has text outside its elements".to_string())
        }

        fn text(&mut self, text: &str) -> std::result::Result<(), String> {
            if let Some((_, value)) = &mut self.attribute {
                value.push_str(text);
            } else if !text.is_empty() {
                self.innermost()?.add_text(text);
            }
            Ok(())
        }

        fn entity(&mut self, name: &str) -> std::result::Result<(), String> {
            self.text(match name {
                "amp" => "&",
                "lt" => "<",
                "gt" => ">",
                "quot" => "\"",
                "apos" => "'",
                other => return Err(format!("the entity &{other}; has no meaning")),
            })
        }

        fn value(&mut self, value: &BinXmlValue) -> std::result::Result<(), String> {
            let list: Vec<Json> = match value {
                _ if self.attribute.is_some() => return self.text(&value.as_cow_str()),
                // JSON has no NaN, and the crate has no JSON for a size.
                BinXmlValue::Real32ArrayType(items) => {
                    items.iter().map(|item| item.to_string().into()).collect()
                }
                BinXmlValue::Real64ArrayType(items) => {
                    items.iter().map(|item| item.to_string().into()).collect()
                }
                BinXmlValue::SizeTType(_) => return self.text(&value.as_cow_str()),
                other => match Json::from(other.clone()) {
                    Json::Array(items) => items
                        .into_iter()
                        .map(|item| match item {
                            Json::Null | Json::String(_) => item,
                            other => Json::String(other.to_string()),
                        })
                        .collect(),
                    _ => return self.text(&value.as_cow_str()),
                },
            };
            self.innermost()?.add_list(list);
            Ok(())
        }

        fn finish(&mut self) -> std::result::Result<Json, String> {
            if self.open.is_empty() && self.tag.is_none() {
                Ok(Json::Object(std::mem::take(&mut self.root)))
            } else {
                Err("it ends inside an element".to_string())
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
                if chunk.len() < CHUNK_SIZE {
                    skip("the file is cut off inside a chunk of events".to_string())?;
                    continue;
                }
                // Space set aside for events not yet logged.
                if chunk.iter().all(|byte| *byte == 0) {
                    continue;
                }
                let opened = check_chunk(&chunk).and_then(|(events, broken)| {
                    let data = EvtxChunkData::new(chunk, false).map_err(|e| reason(&e))?;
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
                    data.parse(Arc::clone(&settings)).map_err(|e| reason(&e))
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
        use std::borrow::Cow;

        use super::*;

        fn string(text: &str) -> BinXmlValue<'static> {
            BinXmlValue::AnsiStringType(Cow::Owned(text.to_string()))
        }

        /// Write an element with its attributes and values.
        fn element(
            json: &mut EventJson,
            name: &str,
            attributes: &[(&str, &str)],
            values: &[BinXmlValue],
        ) {
            json.start(name.to_string()).unwrap();
            for (key, value) in attributes {
                json.attribute((*key).to_string()).unwrap();
                json.value(&string(value)).unwrap();
            }
            json.opened().unwrap();
            for value in values {
                json.value(value).unwrap();
            }
            json.close().unwrap();
        }

        #[test]
        fn the_reason_an_event_cannot_be_read_names_the_cause() {
            use evtx::err::EvtxError;
            let error = EvtxError::FailedToParseRecord {
                record_id: 5,
                source: Box::new(EvtxError::FailedToCreateRecordModel("no name")),
            };
            let said = reason(&error);
            assert!(said.contains("record number 5"), "{said}");
            assert!(said.contains("no name"), "{said}");
        }

        #[test]
        fn an_event_nested_without_end_is_refused() {
            let log = include_bytes!("../../tests/fixtures/readers/new-user-security.evtx");
            let mut data = EvtxChunkData::new(log[HEADER_SIZE..].to_vec(), false).unwrap();
            let chunk = data.parse(Arc::new(ParserSettings::default())).unwrap();
            let nest = |depth| {
                let mut token = Token::StartOfStream;
                for _ in 0..depth {
                    token = Token::Value(BinXmlValue::BinXmlType(vec![token]));
                }
                EventJson::default().add(&chunk, &[token], &[], 0)
            };
            nest(DEEPEST).unwrap();
            assert!(nest(DEEPEST + 1).unwrap_err().contains("without end"));
        }

        /// `Event` open, with nothing in it yet.
        fn event() -> EventJson {
            let mut json = EventJson::default();
            json.start("Event".to_string()).unwrap();
            json.opened().unwrap();
            json
        }

        #[test]
        fn an_event_whose_parts_do_not_pair_up_is_refused() {
            let mut json = EventJson::default();
            let said = json.opened().unwrap_err();
            assert!(said.contains("a tag ends that did not start"), "{said}");
            let said = json.close().unwrap_err();
            assert!(
                said.contains("an element ends that did not start"),
                "{said}"
            );
            let said = json.value(&string("a")).unwrap_err();
            assert!(said.contains("text outside its elements"), "{said}");
            json.start("Event".to_string()).unwrap();
            let said = json.finish().unwrap_err();
            assert!(said.contains("ends inside an element"), "{said}");

            let mut json = event();
            json.start("Data".to_string()).unwrap();
            let said = json.start("Data".to_string()).unwrap_err();
            assert!(said.contains("inside another's tag"), "{said}");
            let list = BinXmlValue::UInt16ArrayType(vec![1, 2]);
            for value in [string("a"), list] {
                let said = json.value(&value).unwrap_err();
                assert!(said.contains("text inside a tag"), "{said}");
            }
        }

        #[test]
        fn text_beside_elements_and_each_entity_is_kept() {
            let mut json = event();
            for name in ["lt", "amp", "gt", "quot", "apos"] {
                json.entity(name).unwrap();
            }
            element(&mut json, "Data", &[("Name", ""), ("Type", "")], &[]);
            let floats = BinXmlValue::Real64ArrayType(vec![0.5, f64::NAN]);
            element(&mut json, "Floats", &[], &[floats]);
            element(&mut json, "Size", &[], &[BinXmlValue::SizeTType(9)]);
            json.close().unwrap();
            assert_eq!(
                json.finish().unwrap(),
                serde_json::json!({"Event": {
                    "#text": "<&>\"'",
                    "Data": null,
                    "Floats": ["0.5", "NaN"],
                    "Size": "9",
                }})
            );
        }

        #[test]
        fn every_part_of_an_event_is_kept() {
            let list = ["10.00.", "", "Free, retail"].map(String::from).to_vec();
            let mut json = EventJson::default();
            json.start("Event".to_string()).unwrap();
            json.opened().unwrap();
            element(&mut json, "Usage", &[("oid", "A")], &[]);
            element(&mut json, "Usage", &[("oid", "B")], &[]);
            element(&mut json, "X", &[("n", "1")], &[string("a")]);
            element(&mut json, "X", &[("n", "2")], &[string("b")]);
            element(
                &mut json,
                "Data",
                &[],
                &[BinXmlValue::StringArrayType(list)],
            );
            element(&mut json, "Data", &[], &[BinXmlValue::UInt32Type(7)]);
            let floats = BinXmlValue::Real32ArrayType(vec![0.1, 1.0, f32::NAN]);
            element(&mut json, "Data", &[], &[floats]);
            element(&mut json, "Data", &[("Name", "User")], &[string("ada")]);
            element(&mut json, "Empty", &[], &[]);
            let codes = BinXmlValue::UInt16ArrayType(vec![1, 2]);
            element(
                &mut json,
                "Mixed",
                &[],
                &[string("Codes: "), codes, string(".")],
            );
            json.start("Entity".to_string()).unwrap();
            json.opened().unwrap();
            json.value(&string("a ")).unwrap();
            json.entity("amp").unwrap();
            json.value(&string(" b")).unwrap();
            assert!(json.entity("x").unwrap_err().contains("&x;"));
            assert!(json.attribute("late".to_string()).is_err());
            json.close().unwrap();
            assert!(json.finish().is_err());
            json.close().unwrap();
            assert_eq!(
                json.finish().unwrap(),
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
                    "Entity": "a & b",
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
