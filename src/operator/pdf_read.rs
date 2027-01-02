//! `pdf_read@1`: the text of a PDF as a table, a row for each page with the document's
//! metadata beside it, plus optional positioned-word (`words`) and printed-line (`lines`)
//! tables, over the `pdf-extract` crate and the `lopdf` it re-exports.
//!
//! Tier 2 (Rust): no permissively licensed DuckDB extension reads PDFs, and `pdf-extract`
//! with `lopdf` already ships behind `file-readers`, giving deterministic layout extraction
//! in a single binary without a managed Python runtime.

#![cfg_attr(not(feature = "file-readers"), allow(dead_code))]

use serde::Deserialize;
use serde_yaml::Value;

use super::column_transform::{validate_distinct_tables, validate_table_ref};
use super::table_load::{self, OnError};
use super::{OpAssets, OpContext, Operator};
use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};

const NAME: &str = "pdf_read";
const DEFAULT_LINE_TOLERANCE: f64 = 2.0;

fn default_line_tolerance() -> f64 {
    DEFAULT_LINE_TOLERANCE
}

/// Typed `with:` configuration for `pdf_read@1`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PdfReadConfig {
    /// The PDF, relative to the manifest dir.
    pub(crate) path: String,
    /// Destination table created or replaced in the pipeline database.
    pub(crate) output: String,
    /// Optional table of positioned words: one row per word, ordered by page, line and word.
    #[serde(default)]
    pub(crate) words: Option<String>,
    /// Optional table of printed lines: one row per line, ordered by page and line.
    #[serde(default)]
    pub(crate) lines: Option<String>,
    /// Vertical tolerance in points for grouping words onto one printed line. Default: `2.0`.
    #[serde(default = "default_line_tolerance")]
    pub(crate) line_tolerance: f64,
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
        if !cfg.line_tolerance.is_finite() || cfg.line_tolerance < 0.0 {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: `line_tolerance` must be a non-negative finite number"
            )));
        }
        if let Some(words) = &cfg.words {
            validate_table_ref(NAME, "words", words)?;
            if validate_distinct_tables(NAME, &cfg.output, words).is_err() {
                return Err(Error::ManifestValidation(format!(
                    "{NAME}: `words` and `output` must name different tables, and both name \
                     '{words}'"
                )));
            }
        }
        if let Some(lines) = &cfg.lines {
            validate_table_ref(NAME, "lines", lines)?;
            if validate_distinct_tables(NAME, &cfg.output, lines).is_err() {
                return Err(Error::ManifestValidation(format!(
                    "{NAME}: `lines` and `output` must name different tables, and both name \
                     '{lines}'"
                )));
            }
            if let Some(words) = &cfg.words
                && validate_distinct_tables(NAME, words, lines).is_err()
            {
                return Err(Error::ManifestValidation(format!(
                    "{NAME}: `lines` and `words` must name different tables, and both name \
                     '{lines}'"
                )));
            }
        }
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
        if let Some(words) = cfg.words {
            assets.record_produces(words, AssetKind::Table);
        }
        if let Some(lines) = cfg.lines {
            assets.record_produces(lines, AssetKind::Table);
        }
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
    use std::collections::HashSet;
    use std::path::Path;
    use std::time::UNIX_EPOCH;

    use duckdb::types::{TimeUnit, Value};
    use pdf_extract::{
        Document, MediaBox, ObjectId, OutputDev, OutputError, PlainTextOutput, Transform,
        decode_text_string, output_doc_page,
    };

    use super::super::table_load::{
        Column, Loader, OnError, cause, failed, no_panic, step_output, text,
    };
    use super::{NAME, PdfReadConfig};
    use crate::engine::StepOutput;
    use crate::error::Result;
    use crate::operator::OpContext;

    /// One positioned word extracted from a PDF page, in top-down visual page coordinates.
    #[derive(Debug, Clone)]
    pub(super) struct PositionedWord {
        pub(super) page: i32,
        pub(super) line: i32,
        pub(super) word: i32,
        pub(super) text: String,
        pub(super) x0: f64,
        pub(super) x1: f64,
        pub(super) top: f64,
        pub(super) bottom: f64,
        pub(super) font_size: f64,
        pub(super) page_width: f64,
        pub(super) page_height: f64,
    }

    /// One printed line assembled from positioned words on a page.
    #[derive(Debug, Clone)]
    pub(super) struct PrintedLine {
        pub(super) page: i32,
        pub(super) line: i32,
        pub(super) text: String,
        pub(super) x0: f64,
        pub(super) x1: f64,
        pub(super) top: f64,
        pub(super) bottom: f64,
        pub(super) word_count: i32,
        pub(super) page_width: f64,
        pub(super) page_height: f64,
    }

    #[derive(Debug, Clone)]
    struct RawWord {
        text: String,
        x0: f64,
        x1: f64,
        top: f64,
        bottom: f64,
        /// Visual baseline origin of the last glyph appended to this word.
        last_origin: (f64, f64),
        /// Visual baseline point where the next glyph is expected to start
        /// (after the last glyph's advance and `Tc` character spacing).
        expected_next: (f64, f64),
        /// Unit vector along this word's visual baseline direction.
        dir: (f64, f64),
        font_size: f64,
        stream_order: usize,
    }

    #[derive(Debug, Clone, Copy)]
    struct GlyphGeom {
        x0: f64,
        x1: f64,
        top: f64,
        bottom: f64,
        origin: (f64, f64),
        expected_next: (f64, f64),
        dir: (f64, f64),
        font_size: f64,
    }

    /// Output device that collects positioned words for one page in visual top-down
    /// coordinates (points from the page's top-left corner after applying `/Rotate` and
    /// `/UserUnit`).
    struct LayoutCollector {
        rotation: i32,
        user_unit: f64,
        line_tolerance: f64,
        media_box: MediaBox,
        page_width: f64,
        page_height: f64,
        current: Option<RawWord>,
        words: Vec<RawWord>,
        next_order: usize,
    }

    impl LayoutCollector {
        fn new(rotation: i32, user_unit: f64, line_tolerance: f64) -> Self {
            Self {
                rotation,
                user_unit,
                line_tolerance,
                media_box: MediaBox {
                    llx: 0.0,
                    lly: 0.0,
                    urx: 0.0,
                    ury: 0.0,
                },
                page_width: 0.0,
                page_height: 0.0,
                current: None,
                words: Vec::new(),
                next_order: 0,
            }
        }

        fn flush(&mut self) {
            if let Some(word) = self.current.take() {
                self.words.push(word);
            }
        }

        /// Map a point `(px, py)` in PDF user space (bottom-left origin) to visual page
        /// coordinates `(vx, vy)` in points (top-left origin) after `/Rotate` and `/UserUnit`.
        fn to_visual(&self, px: f64, py: f64) -> (f64, f64) {
            let mb = self.media_box;
            let (vx, vy) = match self.rotation {
                90 => (py - mb.lly, px - mb.llx),
                180 => (mb.urx - px, py - mb.lly),
                270 => (mb.ury - py, mb.urx - px),
                _ => (px - mb.llx, mb.ury - py),
            };
            (vx * self.user_unit, vy * self.user_unit)
        }

        /// Map a displacement vector `(dx, dy)` in PDF user space into visual page space.
        fn to_visual_vec(&self, dx: f64, dy: f64) -> (f64, f64) {
            let (vx, vy) = match self.rotation {
                90 => (dy, dx),
                180 => (-dx, dy),
                270 => (-dy, -dx),
                _ => (dx, -dy),
            };
            (vx * self.user_unit, vy * self.user_unit)
        }

        fn push_piece(&mut self, piece: &str, g: GlyphGeom) {
            let can_join = if let Some(cur) = &self.current {
                let base_size = cur.font_size.max(g.font_size);
                let (perp_tol, max_gap, min_gap) = if base_size > 0.0 {
                    (
                        (base_size * 0.5).min(self.line_tolerance.max(0.5)),
                        (base_size * 0.15).max(0.5),
                        -(base_size * 0.5).max(0.5),
                    )
                } else {
                    (self.line_tolerance.max(0.5), 1.0, -1.0)
                };
                let dot_dir = cur.dir.0 * g.dir.0 + cur.dir.1 * g.dir.1;
                let (ux, uy) = cur.dir;
                let (px, py) = (-uy, ux);
                let dx_next = g.origin.0 - cur.expected_next.0;
                let dy_next = g.origin.1 - cur.expected_next.1;
                let along_gap = dx_next * ux + dy_next * uy;
                let perp_diff = (dx_next * px + dy_next * py).abs();
                let dx_last = g.origin.0 - cur.last_origin.0;
                let dy_last = g.origin.1 - cur.last_origin.1;
                let along_from_last = dx_last * ux + dy_last * uy;
                dot_dir > 0.95
                    && perp_diff <= perp_tol
                    && along_gap <= max_gap
                    && along_gap >= min_gap
                    && along_from_last >= -0.5
            } else {
                false
            };

            if can_join {
                let cur = self.current.as_mut().expect("checked Some");
                cur.text.push_str(piece);
                cur.x0 = cur.x0.min(g.x0);
                cur.x1 = cur.x1.max(g.x1);
                cur.top = cur.top.min(g.top);
                cur.bottom = cur.bottom.max(g.bottom);
                cur.last_origin = g.origin;
                cur.expected_next = g.expected_next;
                cur.font_size = cur.font_size.max(g.font_size);
            } else {
                self.flush();
                let order = self.next_order;
                self.next_order += 1;
                self.current = Some(RawWord {
                    text: piece.to_string(),
                    x0: g.x0,
                    x1: g.x1,
                    top: g.top,
                    bottom: g.bottom,
                    last_origin: g.origin,
                    expected_next: g.expected_next,
                    dir: g.dir,
                    font_size: g.font_size,
                    stream_order: order,
                });
            }
        }

        fn finish(mut self, page: i32) -> (Vec<PositionedWord>, Vec<PrintedLine>) {
            self.flush();
            self.words.sort_by(|a, b| {
                a.top
                    .total_cmp(&b.top)
                    .then_with(|| a.x0.total_cmp(&b.x0))
                    .then_with(|| a.stream_order.cmp(&b.stream_order))
            });

            // Group words into printed lines: a word joins the open line when its `top`
            // sits within `line_tolerance` points of the line's topmost word.
            let mut grouped: Vec<(f64, Vec<RawWord>)> = Vec::new();
            for word in self.words {
                if let Some((line_top, line_words)) = grouped.last_mut()
                    && (word.top - *line_top) <= self.line_tolerance
                {
                    line_words.push(word);
                } else {
                    grouped.push((word.top, vec![word]));
                }
            }

            let mut out_words = Vec::new();
            let mut out_lines = Vec::with_capacity(grouped.len());
            for (line_idx, (_, mut line_words)) in grouped.into_iter().enumerate() {
                line_words.sort_by(|a, b| {
                    a.x0.total_cmp(&b.x0)
                        .then_with(|| a.top.total_cmp(&b.top))
                        .then_with(|| a.stream_order.cmp(&b.stream_order))
                });
                let line_num = i32::try_from(line_idx + 1).unwrap_or(i32::MAX);
                let mut line_text = String::new();
                let mut line_x0 = f64::INFINITY;
                let mut line_x1 = f64::NEG_INFINITY;
                let mut line_top = f64::INFINITY;
                let mut line_bottom = f64::NEG_INFINITY;
                let word_count = i32::try_from(line_words.len()).unwrap_or(i32::MAX);

                for (word_idx, w) in line_words.into_iter().enumerate() {
                    if !line_text.is_empty() {
                        line_text.push(' ');
                    }
                    line_text.push_str(&w.text);
                    line_x0 = line_x0.min(w.x0);
                    line_x1 = line_x1.max(w.x1);
                    line_top = line_top.min(w.top);
                    line_bottom = line_bottom.max(w.bottom);
                    out_words.push(PositionedWord {
                        page,
                        line: line_num,
                        word: i32::try_from(word_idx + 1).unwrap_or(i32::MAX),
                        text: w.text,
                        x0: w.x0,
                        x1: w.x1,
                        top: w.top,
                        bottom: w.bottom,
                        font_size: w.font_size,
                        page_width: self.page_width,
                        page_height: self.page_height,
                    });
                }

                out_lines.push(PrintedLine {
                    page,
                    line: line_num,
                    text: line_text,
                    x0: line_x0,
                    x1: line_x1,
                    top: line_top,
                    bottom: line_bottom,
                    word_count,
                    page_width: self.page_width,
                    page_height: self.page_height,
                });
            }

            (out_words, out_lines)
        }
    }

    impl OutputDev for LayoutCollector {
        fn begin_page(
            &mut self,
            _page_num: u32,
            media_box: &MediaBox,
            _art_box: Option<(f64, f64, f64, f64)>,
        ) -> std::result::Result<(), OutputError> {
            self.media_box = MediaBox {
                llx: media_box.llx.min(media_box.urx),
                lly: media_box.lly.min(media_box.ury),
                urx: media_box.llx.max(media_box.urx),
                ury: media_box.lly.max(media_box.ury),
            };
            let raw_w = (self.media_box.urx - self.media_box.llx) * self.user_unit;
            let raw_h = (self.media_box.ury - self.media_box.lly) * self.user_unit;
            (self.page_width, self.page_height) = match self.rotation {
                90 | 270 => (raw_h, raw_w),
                _ => (raw_w, raw_h),
            };
            Ok(())
        }

        fn end_page(&mut self) -> std::result::Result<(), OutputError> {
            self.flush();
            Ok(())
        }

        fn output_character(
            &mut self,
            trm: &Transform,
            width: f64,
            spacing: f64,
            font_size: f64,
            ch: &str,
        ) -> std::result::Result<(), OutputError> {
            if ch.is_empty() || ch.chars().all(char::is_whitespace) {
                self.flush();
                return Ok(());
            }
            let adv = width * font_size;
            let corners = [(0.0, 0.0), (adv, 0.0), (0.0, font_size), (adv, font_size)];
            let mut x0 = f64::INFINITY;
            let mut x1 = f64::NEG_INFINITY;
            let mut top = f64::INFINITY;
            let mut bottom = f64::NEG_INFINITY;
            for (cx, cy) in corners {
                let px = trm.m11 * cx + trm.m21 * cy + trm.m31;
                let py = trm.m12 * cx + trm.m22 * cy + trm.m32;
                let (vx, vy) = self.to_visual(px, py);
                x0 = x0.min(vx);
                x1 = x1.max(vx);
                top = top.min(vy);
                bottom = bottom.max(vy);
            }
            let origin = self.to_visual(trm.m31, trm.m32);
            let next_local = adv + spacing;
            let expected_next = self.to_visual(
                trm.m11 * next_local + trm.m31,
                trm.m12 * next_local + trm.m32,
            );
            let (dvx, dvy) = self.to_visual_vec(trm.m11, trm.m12);
            let dlen = dvx.hypot(dvy);
            let dir = if dlen.is_finite() && dlen > 0.0 {
                (dvx / dlen, dvy / dlen)
            } else {
                (1.0, 0.0)
            };
            let eff_font_size = (trm.m21 * font_size).hypot(trm.m22 * font_size) * self.user_unit;
            if ![
                font_size,
                width,
                spacing,
                trm.m11,
                trm.m12,
                trm.m21,
                trm.m22,
                trm.m31,
                trm.m32,
                x0,
                x1,
                top,
                bottom,
                origin.0,
                origin.1,
                expected_next.0,
                expected_next.1,
                eff_font_size,
            ]
            .into_iter()
            .all(f64::is_finite)
            {
                return Ok(());
            }
            let geom = GlyphGeom {
                x0,
                x1,
                top,
                bottom,
                origin,
                expected_next,
                dir,
                font_size: eff_font_size,
            };

            if ch.chars().any(char::is_whitespace) {
                let starts_ws = ch.chars().next().is_some_and(char::is_whitespace);
                let ends_ws = ch.chars().last().is_some_and(char::is_whitespace);
                if starts_ws {
                    self.flush();
                }
                for (i, part) in ch.split_whitespace().enumerate() {
                    if i > 0 {
                        self.flush();
                    }
                    self.push_piece(part, geom);
                }
                if ends_ws {
                    self.flush();
                }
            } else {
                self.push_piece(ch, geom);
            }
            Ok(())
        }

        fn begin_word(&mut self) -> std::result::Result<(), OutputError> {
            Ok(())
        }

        fn end_word(&mut self) -> std::result::Result<(), OutputError> {
            Ok(())
        }

        fn end_line(&mut self) -> std::result::Result<(), OutputError> {
            Ok(())
        }
    }

    /// Runs `PlainTextOutput` and an optional `LayoutCollector` in a single pass over one page.
    struct PageOutput<'a> {
        plain: PlainTextOutput<&'a mut String>,
        layout: Option<LayoutCollector>,
    }

    impl OutputDev for PageOutput<'_> {
        fn begin_page(
            &mut self,
            page_num: u32,
            media_box: &MediaBox,
            art_box: Option<(f64, f64, f64, f64)>,
        ) -> std::result::Result<(), OutputError> {
            self.plain.begin_page(page_num, media_box, art_box)?;
            if let Some(layout) = &mut self.layout {
                layout.begin_page(page_num, media_box, art_box)?;
            }
            Ok(())
        }

        fn end_page(&mut self) -> std::result::Result<(), OutputError> {
            self.plain.end_page()?;
            if let Some(layout) = &mut self.layout {
                layout.end_page()?;
            }
            Ok(())
        }

        fn output_character(
            &mut self,
            trm: &Transform,
            width: f64,
            spacing: f64,
            font_size: f64,
            ch: &str,
        ) -> std::result::Result<(), OutputError> {
            self.plain
                .output_character(trm, width, spacing, font_size, ch)?;
            if let Some(layout) = &mut self.layout {
                layout.output_character(trm, width, spacing, font_size, ch)?;
            }
            Ok(())
        }

        fn begin_word(&mut self) -> std::result::Result<(), OutputError> {
            self.plain.begin_word()?;
            if let Some(layout) = &mut self.layout {
                layout.begin_word()?;
            }
            Ok(())
        }

        fn end_word(&mut self) -> std::result::Result<(), OutputError> {
            self.plain.end_word()?;
            if let Some(layout) = &mut self.layout {
                layout.end_word()?;
            }
            Ok(())
        }

        fn end_line(&mut self) -> std::result::Result<(), OutputError> {
            self.plain.end_line()?;
            if let Some(layout) = &mut self.layout {
                layout.end_line()?;
            }
            Ok(())
        }
    }

    /// Read a page's inherited `/Rotate` attribute (normalised to 0, 90, 180 or 270).
    fn page_rotation(document: &Document, object_id: ObjectId) -> i32 {
        let mut seen = HashSet::new();
        let mut current = object_id;
        while seen.insert(current) && seen.len() <= 64 {
            let Ok(dict) = document.get_dictionary(current) else {
                break;
            };
            if let Ok(rot) = dict.get(b"Rotate")
                && let Ok((_, obj)) = document.dereference(rot)
                && let Ok(deg) = obj.as_i64()
            {
                return match deg.rem_euclid(360) {
                    90 => 90,
                    180 => 180,
                    270 => 270,
                    _ => 0,
                };
            }
            let Ok(parent) = dict.get(b"Parent").and_then(|p| p.as_reference()) else {
                break;
            };
            current = parent;
        }
        0
    }

    /// Read a page's `/UserUnit` scaling factor (PDF 1.6+, default `1.0`).
    fn page_user_unit(document: &Document, object_id: ObjectId) -> f64 {
        let Ok(dict) = document.get_dictionary(object_id) else {
            return 1.0;
        };
        let Ok(raw) = dict.get(b"UserUnit") else {
            return 1.0;
        };
        let Ok((_, obj)) = document.dereference(raw) else {
            return 1.0;
        };
        let unit = match obj {
            pdf_extract::Object::Real(f) => f64::from(*f),
            pdf_extract::Object::Integer(i) => *i as f64,
            _ => return 1.0,
        };
        if unit.is_finite() && unit > 0.0 {
            unit
        } else {
            1.0
        }
    }

    /// Extract the positioned words and printed lines of one page. Used directly by tests.
    #[cfg(test)]
    pub(super) fn extract_page_layout(
        document: &Document,
        page: u32,
        object_id: ObjectId,
        line_tolerance: f64,
    ) -> std::result::Result<(Vec<PositionedWord>, Vec<PrintedLine>), OutputError> {
        let mut collector = LayoutCollector::new(
            page_rotation(document, object_id),
            page_user_unit(document, object_id),
            line_tolerance,
        );
        output_doc_page(document, &mut collector, page)?;
        let page_i32 = i32::try_from(page).unwrap_or(i32::MAX);
        Ok(collector.finish(page_i32))
    }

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
        let page_columns = [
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

        let word_columns = [
            Column::new("page", "INTEGER"),
            Column::new("line", "INTEGER"),
            Column::new("word", "INTEGER"),
            Column::new("text", "VARCHAR"),
            Column::new("x0", "DOUBLE"),
            Column::new("x1", "DOUBLE"),
            Column::new("top", "DOUBLE"),
            Column::new("bottom", "DOUBLE"),
            Column::new("font_size", "DOUBLE"),
            Column::new("page_width", "DOUBLE"),
            Column::new("page_height", "DOUBLE"),
        ];
        let line_columns = [
            Column::new("page", "INTEGER"),
            Column::new("line", "INTEGER"),
            Column::new("text", "VARCHAR"),
            Column::new("x0", "DOUBLE"),
            Column::new("x1", "DOUBLE"),
            Column::new("top", "DOUBLE"),
            Column::new("bottom", "DOUBLE"),
            Column::new("word_count", "INTEGER"),
            Column::new("page_width", "DOUBLE"),
            Column::new("page_height", "DOUBLE"),
        ];

        let want_layout = cfg.words.is_some() || cfg.lines.is_some();
        let mut unread = Vec::new();

        let loader = Loader::open(NAME, ctx.db_path)?;
        {
            let mut pages_stage = loader.stage(&cfg.output, &page_columns)?;
            let mut words_stage = match cfg.words.as_deref() {
                Some(table) => Some(loader.stage(table, &word_columns)?),
                None => None,
            };
            let mut lines_stage = match cfg.lines.as_deref() {
                Some(table) => Some(loader.stage(table, &line_columns)?),
                None => None,
            };

            // Page by page: reading them together stops, with no error, at the first
            // page that fails; streaming each page's rows keeps memory bounded to one page.
            for (page, object_id) in pages {
                let page_i32 = i32::try_from(page).unwrap_or(i32::MAX);
                let read = no_panic(NAME, path, || {
                    let mut content = String::new();
                    let layout = want_layout.then(|| {
                        LayoutCollector::new(
                            page_rotation(&document, object_id),
                            page_user_unit(&document, object_id),
                            cfg.line_tolerance,
                        )
                    });
                    let mut out = PageOutput {
                        plain: PlainTextOutput::new(&mut content),
                        layout,
                    };
                    output_doc_page(&document, &mut out, page).map_err(|e| failed(NAME, e))?;
                    let extracted = out.layout.map(|collector| collector.finish(page_i32));
                    Ok((content.trim().to_string(), extracted))
                });
                let content = match read {
                    Ok((content, extracted)) => {
                        if let Some((words, lines)) = extracted {
                            if let Some(stage) = words_stage.as_mut() {
                                for w in words {
                                    stage.push(vec![
                                        Value::Int(w.page),
                                        Value::Int(w.line),
                                        Value::Int(w.word),
                                        Value::Text(w.text),
                                        Value::Double(w.x0),
                                        Value::Double(w.x1),
                                        Value::Double(w.top),
                                        Value::Double(w.bottom),
                                        Value::Double(w.font_size),
                                        Value::Double(w.page_width),
                                        Value::Double(w.page_height),
                                    ])?;
                                }
                            }
                            if let Some(stage) = lines_stage.as_mut() {
                                for l in lines {
                                    stage.push(vec![
                                        Value::Int(l.page),
                                        Value::Int(l.line),
                                        Value::Text(l.text),
                                        Value::Double(l.x0),
                                        Value::Double(l.x1),
                                        Value::Double(l.top),
                                        Value::Double(l.bottom),
                                        Value::Int(l.word_count),
                                        Value::Double(l.page_width),
                                        Value::Double(l.page_height),
                                    ])?;
                                }
                            }
                        }
                        Some(content)
                    }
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
                pages_stage.push(row)?;
            }

            pages_stage.commit()?;
            if let Some(stage) = words_stage {
                stage.commit()?;
            }
            if let Some(stage) = lines_stage {
                stage.commit()?;
            }
        }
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
        use pdf_extract::{Dictionary, Object, Stream, dictionary};

        /// Build a single-page PDF document in memory for layout unit tests.
        fn synthetic_pdf(
            media_box: [f64; 4],
            page_rotate: Option<i64>,
            parent_rotate: Option<i64>,
            user_unit: Option<f32>,
            stream: &[u8],
        ) -> Document {
            let mut doc = Document::with_version("1.4");
            let pages_id = doc.new_object_id();
            let font_id = doc.add_object(dictionary! {
                "Type" => "Font",
                "Subtype" => "Type1",
                "BaseFont" => "Helvetica",
            });
            let resources_id = doc.add_object(dictionary! {
                "Font" => dictionary! {
                    "F1" => font_id,
                },
            });
            let content_id = doc.add_object(Stream::new(Dictionary::new(), stream.to_vec()));
            let mut page_dict = dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "MediaBox" => vec![
                    Object::Real(media_box[0] as f32),
                    Object::Real(media_box[1] as f32),
                    Object::Real(media_box[2] as f32),
                    Object::Real(media_box[3] as f32),
                ],
                "Resources" => resources_id,
                "Contents" => content_id,
            };
            if let Some(rot) = page_rotate {
                page_dict.set("Rotate", rot);
            }
            if let Some(unit) = user_unit {
                page_dict.set("UserUnit", Object::Real(unit));
            }
            let page_id = doc.add_object(page_dict);
            let mut pages_dict = dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            };
            if let Some(rot) = parent_rotate {
                pages_dict.set("Rotate", rot);
            }
            doc.objects.insert(pages_id, Object::Dictionary(pages_dict));
            let catalog_id = doc.add_object(dictionary! {
                "Type" => "Catalog",
                "Pages" => pages_id,
            });
            doc.trailer.set("Root", catalog_id);
            doc
        }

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

        #[test]
        fn layout_groups_out_of_order_columns_and_respects_line_tolerance() {
            // Right column drawn before left column, kerning inside "Hello",
            // and a 1.5pt baseline offset between the two columns on row 1.
            let stream = b"\
BT
/F1 10 Tf
1 0 0 1 200 701.5 Tm
(RIGHT) Tj
1 0 0 1 50 700 Tm
[(H)10 (e)-5 (llo)] TJ
1 0 0 1 50 680 Tm
(SECOND LINE) Tj
ET
";
            let doc = synthetic_pdf([0.0, 0.0, 612.0, 792.0], None, None, None, stream);
            let (&page, &oid) = doc.get_pages().iter().next().unwrap();

            let (words, lines) = extract_page_layout(&doc, page, oid, 2.0).unwrap();
            assert_eq!(lines.len(), 2);
            assert_eq!(lines[0].text, "Hello RIGHT");
            assert_eq!(lines[0].word_count, 2);
            assert_eq!(lines[1].text, "SECOND LINE");
            assert_eq!(lines[1].word_count, 2);
            assert_eq!(words[0].text, "Hello");
            assert_eq!(words[1].text, "RIGHT");
            assert!(words[0].x0 < words[1].x0);
            assert!(words[0].x0 < words[0].x1);
            assert!((words[0].font_size - 10.0).abs() < 1e-6);

            // Narrowing line_tolerance below 1.5pt splits the offset word onto its own line.
            let (_, split_lines) = extract_page_layout(&doc, page, oid, 0.5).unwrap();
            assert_eq!(split_lines.len(), 3);
            assert_eq!(split_lines[0].text, "RIGHT");
            assert_eq!(split_lines[1].text, "Hello");
            assert_eq!(split_lines[2].text, "SECOND LINE");
        }

        #[test]
        fn layout_normalises_nonzero_mediabox_and_rotations() {
            // Non-zero MediaBox [-20, 10, 580, 410] => 600 x 400 raw page.
            let stream = b"\
BT
/F1 12 Tf
1 0 0 1 30 350 Tm
(ALPHA) Tj
1 0 0 1 180 350 Tm
(BETA) Tj
ET
";
            let doc = synthetic_pdf([-20.0, 10.0, 580.0, 410.0], None, None, None, stream);
            let (&page, &oid) = doc.get_pages().iter().next().unwrap();
            let (words, lines) = extract_page_layout(&doc, page, oid, 2.0).unwrap();
            assert_eq!(lines.len(), 1);
            assert_eq!(lines[0].text, "ALPHA BETA");
            assert!((words[0].page_width - 600.0).abs() < 1e-6);
            assert!((words[0].page_height - 400.0).abs() < 1e-6);
            // x0 = 30 - (-20) = 50; baseline y = 410 - 350 = 60, top = 60 - 12 = 48.
            assert!((words[0].x0 - 50.0).abs() < 1e-6);
            assert!((words[0].top - 48.0).abs() < 1e-6);
            assert!((words[0].bottom - 60.0).abs() < 1e-6);

            // Inherited /Rotate 90 with compensated text matrix (0 1 -1 0 Tm).
            let compensated = b"\
BT
/F1 12 Tf
0 1 -1 0 100 50 Tm
(ALPHA) Tj
0 1 -1 0 100 200 Tm
(BETA) Tj
ET
";
            let rotated = synthetic_pdf(
                [-20.0, 10.0, 580.0, 410.0],
                None,
                Some(90),
                None,
                compensated,
            );
            let (&rpage, &roid) = rotated.get_pages().iter().next().unwrap();
            let (rwords, rlines) = extract_page_layout(&rotated, rpage, roid, 2.0).unwrap();
            assert_eq!(rwords.len(), 2);
            assert_eq!(rlines.len(), 1);
            assert_eq!(rlines[0].text, "ALPHA BETA");
            assert!((rwords[0].page_width - 400.0).abs() < 1e-6);
            assert!((rwords[0].page_height - 600.0).abs() < 1e-6);
            assert!(rwords[0].x0 < rwords[1].x0);
            for w in &rwords {
                assert!(w.x0 >= 0.0 && w.x1 <= w.page_width, "{w:?}");
                assert!(w.top >= 0.0 && w.bottom <= w.page_height, "{w:?}");
            }

            // Ordinary horizontal text matrix on /Rotate 90: letters advance downwards
            // along the transformed baseline and still assemble into whole words.
            let rot90_horiz =
                synthetic_pdf([-20.0, 10.0, 580.0, 410.0], Some(90), None, None, stream);
            let (&p90, &o90) = rot90_horiz.get_pages().iter().next().unwrap();
            let (w90, _) = extract_page_layout(&rot90_horiz, p90, o90, 2.0).unwrap();
            let texts90: Vec<&str> = w90.iter().map(|w| w.text.as_str()).collect();
            assert_eq!(texts90, ["ALPHA", "BETA"]);
            assert!(w90[0].top < w90[1].top);

            // Ordinary horizontal text matrix on /Rotate 180: letters keep character order
            // ("ALPHA", "BETA") rather than splitting or reversing.
            let rot180_horiz =
                synthetic_pdf([-20.0, 10.0, 580.0, 410.0], Some(180), None, None, stream);
            let (&p180, &o180) = rot180_horiz.get_pages().iter().next().unwrap();
            let (w180, l180) = extract_page_layout(&rot180_horiz, p180, o180, 2.0).unwrap();
            assert_eq!(l180.len(), 1);
            let texts180: Vec<&str> = w180.iter().map(|w| w.text.as_str()).collect();
            assert_eq!(texts180, ["BETA", "ALPHA"]);

            // Ordinary horizontal text matrix on /Rotate 270: letters advance upwards along
            // the transformed baseline, preserving whole words with swapped page dimensions.
            let rot270_horiz =
                synthetic_pdf([-20.0, 10.0, 580.0, 410.0], Some(270), None, None, stream);
            let (&p270, &o270) = rot270_horiz.get_pages().iter().next().unwrap();
            let (w270, _) = extract_page_layout(&rot270_horiz, p270, o270, 2.0).unwrap();
            let texts270: Vec<&str> = w270.iter().map(|w| w.text.as_str()).collect();
            assert_eq!(texts270, ["BETA", "ALPHA"]);
            assert!((w270[0].page_width - 400.0).abs() < 1e-6);
            assert!((w270[0].page_height - 600.0).abs() < 1e-6);
        }

        #[test]
        fn layout_preserves_tracked_words_while_splitting_spaces_and_columns() {
            // 2pt character spacing (`2 Tc`) on a 10pt font exceeds 15% of font size,
            // yet `(TOTAL AMOUNT)` must remain two words and the positioned `VALUE` a third.
            let stream = b"\
BT
/F1 10 Tf
2 Tc
1 0 0 1 40 700 Tm
(TOTAL AMOUNT) Tj
1 0 0 1 250 700 Tm
(VALUE) Tj
ET
";
            let doc = synthetic_pdf([0.0, 0.0, 612.0, 792.0], None, None, None, stream);
            let (&page, &oid) = doc.get_pages().iter().next().unwrap();
            let (words, lines) = extract_page_layout(&doc, page, oid, 2.0).unwrap();
            let texts: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
            assert_eq!(texts, ["TOTAL", "AMOUNT", "VALUE"]);
            assert_eq!(lines.len(), 1);
            assert_eq!(lines[0].text, "TOTAL AMOUNT VALUE");
        }

        #[test]
        fn layout_scales_coordinates_font_size_and_line_tolerance_by_user_unit() {
            // MediaBox [0, 0, 300, 200] with /UserUnit 2 => 600 x 400 points.
            // Two words separated by 1.5 user units are 3.0 points apart, so they sit
            // on separate lines under the default 2.0pt tolerance.
            let stream = b"\
BT
/F1 10 Tf
1 0 0 1 25 150 Tm
(FIRST) Tj
1 0 0 1 25 148.5 Tm
(SECOND) Tj
ET
";
            let doc = synthetic_pdf([0.0, 0.0, 300.0, 200.0], None, None, Some(2.0), stream);
            let (&page, &oid) = doc.get_pages().iter().next().unwrap();
            let (words, lines) = extract_page_layout(&doc, page, oid, 2.0).unwrap();
            assert_eq!(lines.len(), 2);
            assert_eq!(lines[0].text, "FIRST");
            assert_eq!(lines[1].text, "SECOND");
            assert!((words[0].page_width - 600.0).abs() < 1e-6);
            assert!((words[0].page_height - 400.0).abs() < 1e-6);
            assert!((words[0].x0 - 50.0).abs() < 1e-6);
            assert!((words[0].font_size - 20.0).abs() < 1e-6);
            // top diff = 1.5 * 2.0 = 3.0pt.
            assert!(((words[1].top - words[0].top) - 3.0).abs() < 1e-6);

            // Integer /UserUnit scales identically, while non-positive /UserUnit falls back to 1.0.
            let mut int_doc = synthetic_pdf([0.0, 0.0, 300.0, 200.0], None, None, None, stream);
            let (&ipage, &ioid) = int_doc.get_pages().iter().next().unwrap();
            int_doc
                .get_dictionary_mut(ioid)
                .unwrap()
                .set("UserUnit", Object::Integer(2));
            let (iwords, _) = extract_page_layout(&int_doc, ipage, ioid, 2.0).unwrap();
            assert!((iwords[0].page_width - 600.0).abs() < 1e-6);
            assert!((iwords[0].font_size - 20.0).abs() < 1e-6);

            let zero_doc = synthetic_pdf([0.0, 0.0, 300.0, 200.0], None, None, Some(0.0), stream);
            let (&zpage, &zoid) = zero_doc.get_pages().iter().next().unwrap();
            let (zwords, zlines) = extract_page_layout(&zero_doc, zpage, zoid, 2.0).unwrap();
            assert!((zwords[0].page_width - 300.0).abs() < 1e-6);
            assert!((zwords[0].font_size - 10.0).abs() < 1e-6);
            assert_eq!(zlines.len(), 1);
        }

        #[test]
        fn layout_collector_guards_degenerate_transforms_zero_font_and_embedded_spaces() {
            let mut collector = LayoutCollector::new(0, 10.0, 2.0);
            let mb = MediaBox {
                llx: 0.0,
                lly: 0.0,
                urx: 100.0,
                ury: 100.0,
            };
            collector.begin_page(1, &mb, None).unwrap();

            // Non-finite inputs and overflowing projected coordinates are skipped cleanly.
            let ident = Transform::row_major(1.0, 0.0, 0.0, 1.0, 10.0, 80.0);
            collector
                .output_character(&ident, 0.5, f64::NAN, 10.0, "BAD")
                .unwrap();
            let huge = Transform::row_major(1.0, 0.0, 0.0, 1.0, 1e308, 80.0);
            collector
                .output_character(&huge, 0.5, 0.0, 10.0, "INF")
                .unwrap();

            // Degenerate zero-scale baseline (dlen == 0) falls back to (1, 0) instead of NaN
            // and joins consecutive glyphs at the same origin.
            let zero_x = Transform::row_major(0.0, 0.0, 0.0, 1.0, 10.0, 80.0);
            collector
                .output_character(&zero_x, 0.5, 0.0, 10.0, "A")
                .unwrap();
            collector
                .output_character(&zero_x, 0.5, 0.0, 10.0, "B")
                .unwrap();

            // Zero font size uses fallback tolerances (max_gap = 1.0pt, perp_tol = line_tolerance).
            let z0 = Transform::row_major(1.0, 0.0, 0.0, 1.0, 20.0, 60.0);
            let z1 = Transform::row_major(1.0, 0.0, 0.0, 1.0, 20.075, 59.975); // +0.75pt x, +0.25pt y after *10
            collector.output_character(&z0, 0.0, 0.0, 0.0, "Z").unwrap();
            collector.output_character(&z1, 0.0, 0.0, 0.0, "0").unwrap();

            // Embedded whitespace splits a multi-character glyph into distinct words.
            let ws = Transform::row_major(1.0, 0.0, 0.0, 1.0, 10.0, 40.0);
            collector
                .output_character(&ws, 0.5, 0.0, 10.0, " foo bar ")
                .unwrap();
            collector.end_page().unwrap();

            let (words, _) = collector.finish(1);
            let texts: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
            assert_eq!(texts, ["AB", "Z0", "foo", "bar"]);
        }

        #[test]
        fn layout_collector_pins_word_join_boundaries_and_stream_order() {
            let run_pair = |second_trm: Transform, first_adv: f64| -> Vec<String> {
                let mut collector = LayoutCollector::new(0, 1.0, 2.0);
                let mb = MediaBox {
                    llx: 0.0,
                    lly: 0.0,
                    urx: 200.0,
                    ury: 200.0,
                };
                collector.begin_page(1, &mb, None).unwrap();
                let first_trm = Transform::row_major(1.0, 0.0, 0.0, 1.0, 50.0, 100.0);
                collector
                    .output_character(&first_trm, first_adv, 0.0, 10.0, "A")
                    .unwrap();
                collector
                    .output_character(&second_trm, 0.5, 0.0, 10.0, "B")
                    .unwrap();
                collector.end_page().unwrap();
                collector.finish(1).0.into_iter().map(|w| w.text).collect()
            };

            // Exact dot_dir == 0.95 must NOT join (`dot_dir > 0.95`).
            let sin = (1.0_f64 - 0.95_f64 * 0.95_f64).sqrt();
            assert_eq!(
                run_pair(
                    Transform::row_major(0.95, sin, -sin, 0.95, 55.0, 100.0),
                    0.5
                ),
                ["A", "B"]
            );
            // Exact perp_diff == perp_tol (2.0pt) MUST join (`perp_diff <= perp_tol`).
            assert_eq!(
                run_pair(Transform::row_major(1.0, 0.0, 0.0, 1.0, 55.0, 98.0), 0.5),
                ["AB"]
            );
            // Exact along_gap == max_gap (1.5pt for 10pt font) MUST join (`along_gap <= max_gap`).
            assert_eq!(
                run_pair(Transform::row_major(1.0, 0.0, 0.0, 1.0, 56.5, 100.0), 0.5),
                ["AB"]
            );
            // Exact along_gap == min_gap (-5.0pt for 10pt font) MUST join (`along_gap >= min_gap`).
            assert_eq!(
                run_pair(Transform::row_major(1.0, 0.0, 0.0, 1.0, 55.0, 100.0), 1.0),
                ["AB"]
            );
            // Exact along_from_last == -0.5pt MUST join (`along_from_last >= -0.5`).
            assert_eq!(
                run_pair(Transform::row_major(1.0, 0.0, 0.0, 1.0, 49.5, 100.0), 0.0),
                ["AB"]
            );

            // Two separate words at identical (x0, top) preserve their stream order.
            let mut collector = LayoutCollector::new(0, 1.0, 2.0);
            let mb = MediaBox {
                llx: 0.0,
                lly: 0.0,
                urx: 200.0,
                ury: 200.0,
            };
            collector.begin_page(1, &mb, None).unwrap();
            let same = Transform::row_major(1.0, 0.0, 0.0, 1.0, 50.0, 100.0);
            collector
                .output_character(&same, 0.5, 0.0, 10.0, "SECOND")
                .unwrap();
            collector
                .output_character(&same, 0.5, 0.0, 10.0, " ")
                .unwrap();
            collector
                .output_character(&same, 0.5, 0.0, 10.0, "FIRST")
                .unwrap();
            collector.end_page().unwrap();
            let texts: Vec<String> = collector.finish(1).0.into_iter().map(|w| w.text).collect();
            assert_eq!(texts, ["SECOND", "FIRST"]);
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
        "words": cfg.words,
        "lines": cfg.lines,
        "line_tolerance": cfg.line_tolerance,
        "on_error": cfg.on_error.as_str(),
    }))
}

#[cfg(test)]
mod config_tests {
    use super::*;

    fn yaml(s: &str) -> Value {
        serde_yaml::from_str(s).unwrap()
    }

    #[test]
    fn config_rejects_duplicate_table_names_and_bad_line_tolerance() {
        for bad in [
            "path: a.pdf\noutput: pages\nwords: pages",
            "path: a.pdf\noutput: main.pages\nwords: PAGES",
            "path: a.pdf\noutput: pages\nlines: pages",
            "path: a.pdf\noutput: pages\nwords: toks\nlines: main.toks",
            "path: a.pdf\noutput: pages\nline_tolerance: -0.5",
            "path: a.pdf\noutput: pages\nline_tolerance: .nan",
            "path: a.pdf\noutput: pages\nline_tolerance: .inf",
        ] {
            assert!(
                PdfReadConfig::parse(&yaml(bad)).is_err(),
                "expected refusal for:\n{bad}"
            );
        }
        assert!(
            PdfReadConfig::parse(&yaml("path: a.pdf\noutput: pages\nline_tolerance: 0.0")).is_ok(),
            "line_tolerance: 0.0 must be accepted"
        );
    }

    #[test]
    fn assets_declare_optional_words_and_lines_tables() {
        let op = PdfRead;
        let assets = op
            .assets(&yaml(
                "path: raw/doc.pdf\noutput: pages\nwords: doc_words\nlines: doc_lines\n",
            ))
            .unwrap();
        let produced: Vec<&str> = assets.produces.iter().map(String::as_str).collect();
        assert_eq!(produced, ["pages", "doc_words", "doc_lines"]);
    }
}
