//! `pdf_read@1`: the text of a PDF as a table, a row for each page with the document's
//! metadata beside it, over the `pdf-extract` crate and the `lopdf` it re-exports.

#![cfg_attr(not(feature = "file-readers"), allow(dead_code))]

use serde::Deserialize;
use serde_yaml::Value;

use super::table_load::{self, OnError};
use super::{OpAssets, OpContext, Operator};
use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};

const NAME: &str = "pdf_read";

/// Typed `with:` configuration for `pdf_read@1`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PdfReadConfig {
    /// The PDF, relative to the manifest dir.
    pub(crate) path: String,
    /// Destination table created or replaced in the pipeline database.
    pub(crate) output: String,
    /// What to do with a page whose text cannot be read. Default: `fail`.
    #[serde(default)]
    pub(crate) on_error: OnError,
}

impl PdfReadConfig {
    fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("{NAME}: invalid `with:` config: {e}"))
        })?;
        table_load::validate(NAME, &cfg.path, &cfg.output)?;
        Ok(cfg)
    }
}

pub(crate) struct PdfRead;

impl Operator for PdfRead {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = PdfReadConfig::parse(with)?;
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
        read::run(&PdfReadConfig::parse(with)?, ctx)
    }
}

#[cfg(feature = "file-readers")]
mod read {
    use std::path::Path;
    use std::time::UNIX_EPOCH;

    use duckdb::types::{TimeUnit, Value};
    use pdf_extract::{Document, PlainTextOutput, decode_text_string, output_doc_page};

    use super::super::table_load::{
        Column, Loader, OnError, cause, failed, no_panic, step_output, text,
    };
    use super::{NAME, PdfReadConfig};
    use crate::engine::StepOutput;
    use crate::error::Result;
    use crate::operator::OpContext;

    /// A PDF date, `D:YYYYMMDDHHmmSS` and an offset such as `+10'00'`, as microseconds
    /// since the Unix epoch. Everything after the year may be left out; a time with no
    /// offset is read as UTC.
    fn pdf_date(date: &str) -> Option<i64> {
        let date = date.trim();
        let rest = date.strip_prefix("D:").unwrap_or(date);
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count().min(14);
        let (stamp, zone) = rest.split_at(digits);
        if digits < 4 || digits % 2 == 1 {
            return None;
        }
        let stamp = format!("{stamp}{}", &"00000101000000"[digits..]);
        let rfc3339 = format!(
            "{}-{}-{}T{}:{}:{}Z",
            &stamp[..4],
            &stamp[4..6],
            &stamp[6..8],
            &stamp[8..10],
            &stamp[10..12],
            &stamp[12..]
        );
        let at = humantime::parse_rfc3339(&rfc3339).ok()?;
        let seconds = i64::try_from(at.duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()?;
        let sign = match zone.as_bytes().first() {
            None | Some(b'Z') => 0,
            Some(b'+') => 1,
            Some(b'-') => -1,
            Some(_) => return None,
        };
        // `+10'00'`, and the forms other writers leave: `+9'00'`, `+10'00`, `+1000`, `+10`.
        let zone = zone.get(1..).unwrap_or_default();
        let (hours, minutes) = match zone.split_once('\'') {
            Some((hours, minutes)) => (hours, minutes.trim_end_matches('\'')),
            None if zone.is_ascii() && zone.len() == 4 => zone.split_at(2),
            None if matches!(zone.len(), 0 | 2) => (zone, ""),
            None => return None,
        };
        let number = |digits: &str| {
            if digits.bytes().all(|b| b.is_ascii_digit()) {
                format!("0{digits}").parse::<i64>().ok()
            } else {
                None
            }
        };
        let offset = number(hours)?.checked_mul(3600)? + number(minutes)?.checked_mul(60)?;
        (seconds - sign * offset).checked_mul(1_000_000)
    }

    pub(super) fn run(cfg: &PdfReadConfig, ctx: &OpContext) -> Result<StepOutput> {
        let path = ctx.dir.join(&cfg.path);
        no_panic(NAME, &path, || load(cfg, ctx, &path))
    }

    fn load(cfg: &PdfReadConfig, ctx: &OpContext, path: &Path) -> Result<StepOutput> {
        let document = {
            let mut document = Document::load(path)
                .map_err(|e| failed(NAME, format!("read {}: {e}", path.display())))?;
            // A PDF that only restricts printing or copying opens with an empty password.
            if document.is_encrypted() {
                document.decrypt("").map_err(|e| {
                    failed(
                        NAME,
                        format!("{} needs a password to open: {e}", path.display()),
                    )
                })?;
            }
            document
        };
        let info = document
            .trailer
            .get(b"Info")
            .and_then(|info| document.dereference(info))
            .and_then(|(_, info)| info.as_dict())
            .ok();
        let field = |key: &str| {
            let (_, value) = document.dereference(info?.get(key.as_bytes()).ok()?).ok()?;
            decode_text_string(value)
                .ok()
                .map(|v| v.trim_matches(['\0', ' ']).to_string())
                .filter(|v| !v.is_empty())
        };
        let date = |key: &str| {
            field(key)
                .and_then(|date| pdf_date(&date))
                .map_or(Value::Null, |at| {
                    Value::Timestamp(TimeUnit::Microsecond, at)
                })
        };
        let pages = document.get_pages();
        if pages.is_empty() {
            return Err(failed(NAME, format!("{} has no pages", path.display())));
        }
        let page_count = i32::try_from(pages.len()).unwrap_or(i32::MAX);
        let described = [
            text(field("Title")),
            text(field("Author")),
            text(field("Subject")),
            text(field("Keywords")),
            text(field("Creator")),
            text(field("Producer")),
            date("CreationDate"),
            date("ModDate"),
        ];
        let columns = [
            Column::new("page", "INTEGER"),
            Column::new("text", "VARCHAR"),
            Column::new("page_count", "INTEGER"),
            Column::new("title", "VARCHAR"),
            Column::new("author", "VARCHAR"),
            Column::new("subject", "VARCHAR"),
            Column::new("keywords", "VARCHAR"),
            Column::new("creator", "VARCHAR"),
            Column::new("producer", "VARCHAR"),
            Column::new("created_at", "TIMESTAMP"),
            Column::new("modified_at", "TIMESTAMP"),
        ];

        let mut unread = Vec::new();
        let loader = Loader::open(NAME, ctx.db_path)?;
        loader.table(&cfg.output, &columns, |push| {
            // Page by page: reading them together stops, with no error, at the first
            // page that fails.
            for page in pages.into_keys() {
                let read = no_panic(NAME, path, || {
                    let mut content = String::new();
                    output_doc_page(&document, &mut PlainTextOutput::new(&mut content), page)
                        .map_err(|e| failed(NAME, e))?;
                    Ok(content.trim().to_string())
                });
                let content = match read {
                    Ok(content) => Some(content),
                    Err(_) if cfg.on_error == OnError::Skip => {
                        unread.push(page.to_string());
                        None
                    }
                    Err(e) => {
                        return Err(failed(
                            NAME,
                            format!(
                                "page {page} of {} cannot be read: {}. Set `on_error: skip` to \
                                 load the others",
                                path.display(),
                                cause(NAME, e)
                            ),
                        ));
                    }
                };
                let mut row = vec![
                    i32::try_from(page).map_or(Value::Null, Value::Int),
                    text(content),
                    Value::Int(page_count),
                ];
                row.extend(described.iter().cloned());
                push(row)?;
            }
            Ok(())
        })?;
        loader.finish()?;
        Ok(step_output(if unread.is_empty() {
            String::new()
        } else {
            format!(
                "{NAME}: the text of page(s) {} of {} cannot be read and is NULL\n",
                unread.join(", "),
                path.display()
            )
        }))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_pdf_date_is_read_in_utc_with_its_missing_parts_filled() {
            for (date, want) in [
                ("D:20260102030405+10'00'", Some("2026-01-01T17:04:05Z")),
                ("D:20260102030405-0330", Some("2026-01-02T06:34:05Z")),
                ("D:20260102030405+9'00'", Some("2026-01-01T18:04:05Z")),
                ("D:20260102030405+10", Some("2026-01-01T17:04:05Z")),
                ("D:20260102030405+330", None),
                ("D:20260102030405+AEST", None),
                ("D:20260102030405-03'30", Some("2026-01-02T06:34:05Z")),
                ("D:20260102030405Z00'00'", Some("2026-01-02T03:04:05Z")),
                ("D:2026", Some("2026-01-01T00:00:00Z")),
                ("202602", Some("2026-02-01T00:00:00Z")),
                ("D:20261301", None),
                ("yesterday", None),
                ("", None),
            ] {
                let want = want.map(|at| {
                    let at = humantime::parse_rfc3339(at).unwrap();
                    at.duration_since(UNIX_EPOCH).unwrap().as_micros() as i64
                });
                assert_eq!(pdf_date(date), want, "{date}");
            }
        }
    }
}

/// What the step does, for the described-examples test.
#[cfg(test)]
pub(crate) fn plan(with: &Value) -> Result<serde_json::Value> {
    let cfg = PdfReadConfig::parse(with)?;
    Ok(serde_json::json!({
        "path": cfg.path,
        "output": cfg.output,
        "on_error": cfg.on_error.as_str(),
    }))
}
