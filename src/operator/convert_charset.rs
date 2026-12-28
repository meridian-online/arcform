//! `convert_charset@1` — transcode a DuckDB table column between named character sets
//! using the WHATWG Encoding Standard (`encoding_rs`, plus stdlib UTF-16LE/BE encoding).
//!
//! Completes `shape.columns.binary` beyond SQL `derive-column` (`to_base64`, `from_base64`,
//! `encode`, `decode`).

use serde::Deserialize;
use serde_yaml::Value;

use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::operator::column_transform::{
    SourceColumnType, SourceValue, TableRewrite, TargetColumnType, TargetValue, rewrite_column,
    validate_column_name, validate_distinct_tables, validate_table_ref,
};
use crate::operator::{OpAssets, OpContext, Operator};

const NAME: &str = "convert_charset";

/// Canonical lowercase WHATWG Encoding Standard names accepted by `convert_charset@1`
/// and exposed in its JSON Schema enum.
pub(crate) const CANONICAL_CHARSETS: &[&str] = &[
    "utf-8",
    "windows-1252",
    "utf-16le",
    "utf-16be",
    "ibm866",
    "iso-8859-2",
    "iso-8859-3",
    "iso-8859-4",
    "iso-8859-5",
    "iso-8859-6",
    "iso-8859-7",
    "iso-8859-8",
    "iso-8859-8-i",
    "iso-8859-10",
    "iso-8859-13",
    "iso-8859-14",
    "iso-8859-15",
    "iso-8859-16",
    "koi8-r",
    "koi8-u",
    "macintosh",
    "windows-874",
    "windows-1250",
    "windows-1251",
    "windows-1253",
    "windows-1254",
    "windows-1255",
    "windows-1256",
    "windows-1257",
    "windows-1258",
    "x-mac-cyrillic",
    "gbk",
    "gb18030",
    "big5",
    "euc-jp",
    "iso-2022-jp",
    "shift_jis",
    "euc-kr",
];

/// Behaviour on malformed input bytes or characters unrepresentable in the target encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CharsetOnError {
    #[default]
    Replace,
    Fail,
}

impl CharsetOnError {
    #[cfg(test)]
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Replace => "replace",
            Self::Fail => "fail",
        }
    }
}

fn default_utf8() -> String {
    "utf-8".to_string()
}

/// Typed `with:` configuration for `convert_charset@1`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConvertCharsetConfig {
    /// Source table or view in the pipeline database.
    pub(crate) input: String,
    /// Destination table created or replaced in the pipeline database.
    pub(crate) output: String,
    /// Column of `input` to transcode.
    pub(crate) column: String,
    /// Optional output column name. Omitted, replaces `column` in place.
    #[serde(default, rename = "as")]
    pub(crate) as_col: Option<String>,
    /// Source character set label (WHATWG Encoding Standard). Default: `utf-8`.
    #[serde(default = "default_utf8")]
    pub(crate) from: String,
    /// Target character set label (WHATWG Encoding Standard). Default: `utf-8`.
    #[serde(default = "default_utf8")]
    pub(crate) to: String,
    /// Error handling for malformed bytes or unmappable characters. Default: `replace`.
    #[serde(default)]
    pub(crate) on_error: CharsetOnError,
}

/// Resolve a canonical lowercase WHATWG Encoding Standard label, refusing aliases,
/// unknown names, and the `replacement` pseudo-encoding so manifest load and
/// `operator_record` (`check_with`) enforce the exact same set.
pub(crate) fn resolve_encoding(field: &str, label: &str) -> Result<&'static encoding_rs::Encoding> {
    let trimmed = label.trim();
    let enc = encoding_rs::Encoding::for_label(trimmed.as_bytes()).ok_or_else(|| {
        Error::ManifestValidation(format!(
            "{NAME}: unknown character set '{label}' in `{field}` \
             (expected a canonical WHATWG encoding name such as 'utf-8', 'windows-1252', 'shift_jis', or 'utf-16le')"
        ))
    })?;
    if enc == encoding_rs::REPLACEMENT {
        return Err(Error::ManifestValidation(format!(
            "{NAME}: unsupported replacement-only character set '{label}' in `{field}`"
        )));
    }
    if !CANONICAL_CHARSETS.contains(&label) {
        let canonical = enc.name().to_ascii_lowercase();
        if CANONICAL_CHARSETS.contains(&canonical.as_str()) {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: `{field}` must use the canonical WHATWG name '{canonical}' instead of '{label}'"
            )));
        }
        return Err(Error::ManifestValidation(format!(
            "{NAME}: unsupported character set '{label}' in `{field}`"
        )));
    }
    Ok(enc)
}

impl ConvertCharsetConfig {
    pub(crate) fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("{NAME}: invalid `with:` config: {e}"))
        })?;
        validate_table_ref(NAME, "input", &cfg.input)?;
        validate_table_ref(NAME, "output", &cfg.output)?;
        validate_distinct_tables(NAME, &cfg.input, &cfg.output)?;
        validate_column_name(NAME, "column", &cfg.column)?;
        if let Some(ref as_col) = cfg.as_col {
            validate_column_name(NAME, "as", as_col)?;
        }
        resolve_encoding("from", &cfg.from)?;
        resolve_encoding("to", &cfg.to)?;
        Ok(cfg)
    }
}

/// Operator `convert_charset@1`.
pub(crate) struct ConvertCharset;

impl Operator for ConvertCharset {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = ConvertCharsetConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input, AssetKind::Table);
        assets.record_produces(cfg.output, AssetKind::Table);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = ConvertCharsetConfig::parse(with)?;
        let from_enc = resolve_encoding("from", &cfg.from)?;
        let to_enc = resolve_encoding("to", &cfg.to)?;
        let on_error = cfg.on_error;
        let column_name = cfg.column.clone();

        let target_type = if to_enc == encoding_rs::UTF_8 {
            TargetColumnType::Varchar
        } else {
            TargetColumnType::Blob
        };

        rewrite_column(
            TableRewrite {
                op: NAME,
                db_path: ctx.db_path,
                input: &cfg.input,
                output: &cfg.output,
            },
            &cfg.column,
            cfg.as_col.as_deref(),
            |matched_col, duck_type| {
                let upper = duck_type.to_ascii_uppercase();
                if from_enc == encoding_rs::UTF_8 {
                    match upper.as_str() {
                        "VARCHAR" => Ok(SourceColumnType::Varchar),
                        "BLOB" => Ok(SourceColumnType::Blob),
                        _ => Err(format!(
                            "column '{matched_col}' has type '{duck_type}', expected VARCHAR or BLOB for `from: {}`",
                            from_enc.name()
                        )),
                    }
                } else if upper == "BLOB" {
                    Ok(SourceColumnType::Blob)
                } else {
                    Err(format!(
                        "column '{matched_col}' has type '{duck_type}', expected BLOB when decoding from '{}' \
                         (DuckDB VARCHAR is already UTF-8)",
                        from_enc.name()
                    ))
                }
            },
            target_type,
            |row_idx, cell| transcode_cell(cell, from_enc, to_enc, on_error, row_idx, &column_name),
        )?;

        Ok(StepOutput {
            stdout: None,
            stderr: String::new(),
            report: None,
            child_run: None,
        })
    }
}

/// Decode one cell from `from_enc` and encode into `to_enc`.
fn transcode_cell(
    cell: SourceValue,
    from_enc: &'static encoding_rs::Encoding,
    to_enc: &'static encoding_rs::Encoding,
    on_error: CharsetOnError,
    row_idx: usize,
    column: &str,
) -> std::result::Result<TargetValue, String> {
    let text: Option<String> = match cell {
        SourceValue::Varchar(None) | SourceValue::Blob(None) => None,
        SourceValue::Varchar(Some(s)) => Some(s),
        SourceValue::Blob(Some(bytes)) => {
            Some(decode_bytes(&bytes, from_enc, on_error, row_idx, column)?)
        }
    };

    match (to_enc == encoding_rs::UTF_8, text) {
        (true, None) => Ok(TargetValue::Varchar(None)),
        (true, Some(s)) => Ok(TargetValue::Varchar(Some(s))),
        (false, None) => Ok(TargetValue::Blob(None)),
        (false, Some(s)) => Ok(TargetValue::Blob(Some(encode_text(
            &s, to_enc, on_error, row_idx, column,
        )?))),
    }
}

/// Decode raw bytes from `encoding` into a UTF-8 `String` without BOM sniffing.
fn decode_bytes(
    bytes: &[u8],
    encoding: &'static encoding_rs::Encoding,
    on_error: CharsetOnError,
    row_idx: usize,
    column: &str,
) -> std::result::Result<String, String> {
    match on_error {
        CharsetOnError::Replace => {
            let (decoded, _) = encoding.decode_without_bom_handling(bytes);
            Ok(decoded.into_owned())
        }
        CharsetOnError::Fail => encoding
            .decode_without_bom_handling_and_without_replacement(bytes)
            .map(|cow| cow.into_owned())
            .ok_or_else(|| {
                format!(
                    "malformed {} byte sequence at row {row_idx} of '{column}'",
                    encoding.name()
                )
            }),
    }
}

/// Encode UTF-8 text into raw bytes for `encoding`.
///
/// `encoding_rs` maps UTF-16 output encodings back to UTF-8 per WHATWG HTML form rules,
/// so UTF-16LE and UTF-16BE are encoded directly with Rust's `str::encode_utf16`.
fn encode_text(
    text: &str,
    encoding: &'static encoding_rs::Encoding,
    on_error: CharsetOnError,
    row_idx: usize,
    column: &str,
) -> std::result::Result<Vec<u8>, String> {
    if encoding == encoding_rs::UTF_16LE {
        return Ok(text
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<u8>>());
    }
    if encoding == encoding_rs::UTF_16BE {
        return Ok(text
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect::<Vec<u8>>());
    }

    let mut encoder = encoding.new_encoder();
    let mut out = Vec::with_capacity(text.len().saturating_add(16));
    let mut buf = [0u8; 256];
    let mut pos = 0usize;

    while pos < text.len() {
        let remaining = &text[pos..];
        let (result, read, written) =
            encoder.encode_from_utf8_without_replacement(remaining, &mut buf, false);
        out.extend_from_slice(&buf[..written]);
        pos += read;
        match result {
            encoding_rs::EncoderResult::InputEmpty => break,
            encoding_rs::EncoderResult::OutputFull => continue,
            encoding_rs::EncoderResult::Unmappable(ch) => match on_error {
                CharsetOnError::Fail => {
                    return Err(format!(
                        "unmappable character U+{:04X} at row {row_idx} of '{column}' for target encoding '{}'",
                        ch as u32,
                        encoding.name()
                    ));
                }
                CharsetOnError::Replace => {
                    let q = "?";
                    let mut q_pos = 0usize;
                    while q_pos < q.len() {
                        let (q_res, q_read, q_written) = encoder
                            .encode_from_utf8_without_replacement(&q[q_pos..], &mut buf, false);
                        out.extend_from_slice(&buf[..q_written]);
                        q_pos += q_read;
                        match q_res {
                            encoding_rs::EncoderResult::InputEmpty => break,
                            encoding_rs::EncoderResult::OutputFull => continue,
                            encoding_rs::EncoderResult::Unmappable(_) => {
                                out.push(b'?');
                                break;
                            }
                        }
                    }
                }
            },
        }
    }

    // Flush trailing state (e.g. ISO-2022-JP shift back to ASCII).
    loop {
        let (result, _, written) = encoder.encode_from_utf8_without_replacement("", &mut buf, true);
        out.extend_from_slice(&buf[..written]);
        match result {
            encoding_rs::EncoderResult::InputEmpty => break,
            encoding_rs::EncoderResult::OutputFull => continue,
            encoding_rs::EncoderResult::Unmappable(_) => break,
        }
    }

    Ok(out)
}

/// Deterministic plan emitted for the operator schema-agreement test suite.
#[cfg(test)]
pub(crate) fn plan(with: &Value) -> Result<serde_json::Value> {
    let cfg = ConvertCharsetConfig::parse(with)?;
    let from_enc = resolve_encoding("from", &cfg.from)?;
    let to_enc = resolve_encoding("to", &cfg.to)?;
    Ok(serde_json::json!({
        "input": cfg.input,
        "output": cfg.output,
        "column": cfg.column,
        "as": cfg.as_col,
        "from": from_enc.name(),
        "to": to_enc.name(),
        "on_error": cfg.on_error.as_str(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_canonical_charset_resolves_and_matches_its_whatwg_name() {
        for &label in CANONICAL_CHARSETS {
            let enc = resolve_encoding("from", label)
                .unwrap_or_else(|e| panic!("canonical charset '{label}' failed: {e}"));
            assert!(
                enc.name().eq_ignore_ascii_case(label),
                "charset '{label}' resolved to canonical '{}'",
                enc.name()
            );
        }
    }

    #[test]
    fn non_canonical_aliases_and_unknown_or_replacement_charsets_are_refused() {
        let err = resolve_encoding("from", "latin1").unwrap_err().to_string();
        assert!(err.contains("windows-1252"), "{err}");

        let err = resolve_encoding("from", "iso-8859-1")
            .unwrap_err()
            .to_string();
        assert!(err.contains("windows-1252"), "{err}");

        let err = resolve_encoding("from", "UTF-8").unwrap_err().to_string();
        assert!(err.contains("utf-8"), "{err}");

        let err = resolve_encoding("from", "sjis").unwrap_err().to_string();
        assert!(err.contains("shift_jis"), "{err}");

        assert!(resolve_encoding("from", "not-a-charset").is_err());
        assert!(resolve_encoding("from", "hz-gb-2312").is_err());
        assert!(resolve_encoding("from", "x-user-defined").is_err());
    }

    #[test]
    fn decode_and_encode_roundtrip_across_encodings() {
        // Windows-1252 café (€ = 0x80, é = 0xE9)
        let win1252 = b"caf\xe9 \x8010";
        let decoded = decode_bytes(
            win1252,
            encoding_rs::WINDOWS_1252,
            CharsetOnError::Fail,
            1,
            "note",
        )
        .unwrap();
        assert_eq!(decoded, "café €10");
        let reencoded = encode_text(
            &decoded,
            encoding_rs::WINDOWS_1252,
            CharsetOnError::Fail,
            1,
            "note",
        )
        .unwrap();
        assert_eq!(reencoded, win1252);

        // UTF-16LE and UTF-16BE (including surrogate pair emoji)
        let sample = "hello 東京 🚀";
        for enc in [encoding_rs::UTF_16LE, encoding_rs::UTF_16BE] {
            let bytes = encode_text(sample, enc, CharsetOnError::Fail, 1, "note").unwrap();
            let back = decode_bytes(&bytes, enc, CharsetOnError::Fail, 1, "note").unwrap();
            assert_eq!(back, sample);
        }

        // Shift_JIS Japanese text
        let jp = "東京タワー";
        let sjis =
            encode_text(jp, encoding_rs::SHIFT_JIS, CharsetOnError::Fail, 1, "note").unwrap();
        let back = decode_bytes(
            &sjis,
            encoding_rs::SHIFT_JIS,
            CharsetOnError::Fail,
            1,
            "note",
        )
        .unwrap();
        assert_eq!(back, jp);

        // ISO-2022-JP with unmappable character replaced cleanly and flushed back to ASCII
        let mixed = "東京😀abc";
        let iso = encode_text(
            mixed,
            encoding_rs::ISO_2022_JP,
            CharsetOnError::Replace,
            1,
            "note",
        )
        .unwrap();
        let back = decode_bytes(
            &iso,
            encoding_rs::ISO_2022_JP,
            CharsetOnError::Fail,
            1,
            "note",
        )
        .unwrap();
        assert_eq!(back, "東京?abc");
    }

    #[test]
    fn on_error_fail_and_replace_behave_as_specified() {
        // Invalid UTF-8 bytes
        let bad_utf8 = b"ok\xff\xfeend";
        let replaced = decode_bytes(
            bad_utf8,
            encoding_rs::UTF_8,
            CharsetOnError::Replace,
            1,
            "c",
        )
        .unwrap();
        assert!(replaced.contains('\u{FFFD}'));
        let err =
            decode_bytes(bad_utf8, encoding_rs::UTF_8, CharsetOnError::Fail, 3, "c").unwrap_err();
        assert!(err.contains("row 3"), "{err}");

        // Odd-length UTF-16LE
        let odd_u16 = b"a\x00b";
        let err =
            decode_bytes(odd_u16, encoding_rs::UTF_16LE, CharsetOnError::Fail, 2, "c").unwrap_err();
        assert!(err.contains("row 2"), "{err}");

        // Unmappable character on encode
        let err = encode_text(
            "café 🚀",
            encoding_rs::WINDOWS_1252,
            CharsetOnError::Fail,
            4,
            "c",
        )
        .unwrap_err();
        assert!(err.contains("U+1F680") && err.contains("row 4"), "{err}");

        let replaced_bytes = encode_text(
            "café 🚀",
            encoding_rs::WINDOWS_1252,
            CharsetOnError::Replace,
            4,
            "c",
        )
        .unwrap();
        assert_eq!(replaced_bytes, b"caf\xe9 ?");
    }

    #[test]
    fn config_rejects_same_input_and_output_table() {
        let same: Value = serde_yaml::from_str(
            "input: orders\noutput: main.ORDERS\ncolumn: note\nfrom: windows-1252\n",
        )
        .unwrap();
        let err = ConvertCharsetConfig::parse(&same).unwrap_err().to_string();
        assert!(err.contains("different table"), "{err}");
    }
}
