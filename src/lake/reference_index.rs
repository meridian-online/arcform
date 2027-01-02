//! Build, verify, and publish a lake's compact reference-dataset discovery index
//! (`ReferenceIndex` v1, gzipped JSON, usually `catalog/reference-index.json.gz`
//! beside the DuckLake catalogue).
//!
//! Each dataset's metadata comes from the DuckLake catalogue (`meta.descriptors`,
//! `meta.fields`, and snapshot publication records via [`super::descriptor`]), and
//! its row count and distinct canonical keys come from its readable Parquet copy:
//!
//! - Exact Bloom filters (`exact_bloom`, 10 bits/key, k = 7 via deterministic
//!   SHA-256 double hashing) for key domains up to `exact_bloom_max_keys`
//!   (default 150,000). Datasets sharing a key domain can share one filter built
//!   from a canonical superset table configured in a policy file.
//! - Prefix Bloom filters (`prefix_bloom`) for multi-million-row key domains:
//!   `gb_sector`, `lei_lou_mod97`, and `ndc_labeler`.
//! - Deterministic dataset ordering (ascending `id`), deterministic filter ordering
//!   (ascending `filter_id` via `BTreeMap`), deterministic `generated_at` (from the
//!   newest catalogue snapshot), and deterministic gzip framing (`mtime = 0`, OS =
//!   unknown, compression level 9).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use flate2::read::GzDecoder;
use flate2::{Compression, GzBuilder};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::descriptor::{iso_second, read_lake_from_conn};
use super::store::{
    ETag, ObjectStore, PutCondition, StoreError, cache_bust_url, fetch_public_bytes,
};
use crate::error::{Error, Result};
use crate::operator::sql_string_literal;

pub const INDEX_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_INDEX_FILENAME: &str = "reference-index.json.gz";
pub const CACHE_CONTROL: &str = "public, max-age=60";
pub const CONTENT_TYPE: &str = "application/gzip";
pub const MAX_AGE_LIMIT: u64 = 60;

pub const BLOOM_BITS_PER_KEY: usize = 10;
pub const BLOOM_HASHES: u32 = 7;
pub const MIN_BLOOM_BITS: usize = 256;
pub const DEFAULT_EXACT_BLOOM_MAX_KEYS: usize = 150_000;
pub const DEFAULT_MAX_INDEX_GZ_BYTES: usize = 1_500_000;
pub const MAX_DECOMPRESSED_INDEX_BYTES: usize = 32 * 1024 * 1024;

fn validation_err(msg: impl std::fmt::Display) -> Error {
    Error::LakeCheckDrift(format!("reference-index: validation failed: {msg}"))
}

fn verify_err(msg: impl std::fmt::Display) -> Error {
    Error::LakeCheckDrift(msg.to_string())
}

fn fault(msg: impl std::fmt::Display) -> Error {
    Error::LakeCheckFault(format!("reference-index: could not complete: {msg}"))
}

fn is_http_url(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://")
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Validate a relative object key before it becomes a store path or URL segment:
/// no leading `/`, no trailing `/`, no empty segment, no `.` or `..`, no backslash,
/// and no URL scheme.
pub(crate) fn validate_object_key(field: &str, key: &str) -> Result<()> {
    let invalid = key.is_empty()
        || key.starts_with('/')
        || key.ends_with('/')
        || key.contains('\\')
        || key.contains("://")
        || key
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..");
    if invalid {
        return Err(fault(format!(
            "`{field}` ({key:?}) must be a relative object key without leading `/`, empty segments, `.` or `..`"
        )));
    }
    Ok(())
}

/// Default index key beside a catalogue key (`catalog/open.ducklake` ->
/// `catalog/reference-index.json.gz`, `open.ducklake` -> `reference-index.json.gz`).
pub(crate) fn index_key_beside_catalog_key(catalog_key: &str) -> String {
    let trimmed = catalog_key.trim_matches('/');
    match trimmed.rsplit_once('/') {
        Some((parent, _)) if !parent.is_empty() => format!("{parent}/{DEFAULT_INDEX_FILENAME}"),
        _ => DEFAULT_INDEX_FILENAME.to_string(),
    }
}

/// Derive a default object key from a catalogue URL or local path when `--key` is omitted.
pub(crate) fn default_key_for_catalog(catalog: &str) -> Result<String> {
    let cleaned = catalog.strip_prefix("ducklake:").unwrap_or(catalog);
    if is_http_url(cleaned) {
        let parsed = url::Url::parse(cleaned)
            .map_err(|e| fault(format!("invalid catalogue URL {catalog:?}: {e}")))?;
        let path = parsed.path().trim_start_matches('/');
        if path.is_empty() || path.ends_with('/') {
            return Err(fault(format!(
                "catalogue URL {catalog:?} does not name a catalogue file"
            )));
        }
        let key = index_key_beside_catalog_key(path);
        validate_object_key("key", &key)?;
        Ok(key)
    } else {
        Ok(format!("catalog/{DEFAULT_INDEX_FILENAME}"))
    }
}

/// Canonical `catalog_url` written into the index: strips any `ducklake:` prefix and,
/// for http(s) URLs, strips query strings and fragments.
pub(crate) fn clean_catalog_url(catalog: &str) -> Result<String> {
    let cleaned = catalog.strip_prefix("ducklake:").unwrap_or(catalog);
    if is_http_url(cleaned) {
        let mut parsed = url::Url::parse(cleaned)
            .map_err(|e| fault(format!("invalid catalogue URL {catalog:?}: {e}")))?;
        parsed.set_query(None);
        parsed.set_fragment(None);
        Ok(parsed.to_string())
    } else {
        Ok(cleaned.to_string())
    }
}

// --------------------------------------------------------------------- Schema types

/// Complete ReferenceIndex v1 document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferenceIndex {
    pub version: u32,
    pub generated_at: String,
    pub catalog_url: String,
    pub filters: BTreeMap<String, KeyFilter>,
    pub datasets: Vec<ReferenceDataset>,
}

/// One joinable reference dataset in [`ReferenceIndex`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferenceDataset {
    pub id: String,
    pub table_name: String,
    pub title: String,
    pub description: String,
    pub homepage: String,
    pub url: String,
    pub sha256: String,
    pub download_bytes: u64,
    pub row_count: u64,
    pub licence_spdx: String,
    pub licence_title: String,
    pub attribution: String,
    pub keys: Vec<ReferenceKey>,
    pub enrichment_columns: Vec<EnrichmentColumn>,
    pub has_geometry: bool,
    pub bundled: bool,
}

/// One joinable key column on a [`ReferenceDataset`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferenceKey {
    pub column: String,
    pub data_type: String,
    pub finetype_labels: Vec<String>,
    pub pattern: Option<String>,
    pub normalisation: NormalisationRule,
    pub name_hints: Vec<String>,
    pub filter_id: String,
}

/// One non-key enrichment column gained by joining a [`ReferenceDataset`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrichmentColumn {
    pub name: String,
    pub data_type: String,
}

/// Canonicalisation applied to a key column's values before Bloom insertion and matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NormalisationRule {
    GbPostcode,
    UsZip5,
    AuPostcode4,
    FipsCode,
    #[serde(rename = "fixed_width_4")]
    FixedWidth4,
    UpperTrim,
    CountryNameFold,
    PlainTrim,
}

/// Prefix extraction rule for multi-million-row key domains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrefixRule {
    GbSector,
    LeiLouMod97,
    NdcLabeler,
}

/// Compact local membership filter carried inside [`ReferenceIndex`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum KeyFilter {
    ExactBloom {
        num_bits: usize,
        num_hashes: u32,
        bits_b64: String,
    },
    PrefixBloom {
        prefix_rule: PrefixRule,
        num_bits: usize,
        num_hashes: u32,
        bits_b64: String,
    },
}

// --------------------------------------------------------------------- Policy config

/// Declarative per-lake indexing policy (optional `--config` YAML or JSON file).
/// With no config file, [`ReferenceIndexPolicy::default`] indexes every table in
/// `meta.descriptors` that marks at least one key in `meta.fields` using
/// `upper_trim` and exact Bloom filters.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReferenceIndexPolicy {
    /// Default homepage prefix when a table's descriptor omits `homepage`, e.g.
    /// `https://meridian.online/datasets` -> `https://meridian.online/datasets/<id>`.
    #[serde(default)]
    pub homepage_base: Option<String>,
    /// Maximum distinct canonical keys permitted in an `exact_bloom` filter.
    #[serde(default = "default_exact_bloom_max_keys")]
    pub exact_bloom_max_keys: usize,
    /// Maximum compressed `.json.gz` size in bytes.
    #[serde(default = "default_max_index_gz_bytes")]
    pub max_index_gz_bytes: usize,
    /// Tables (`schema.table`) skipped from the index (crosswalks, masks, title indices).
    #[serde(default)]
    pub excluded_tables: BTreeSet<String>,
    /// Tables (`schema.table`) marked `bundled: true`.
    #[serde(default)]
    pub bundled_tables: BTreeSet<String>,
    /// Shared filters across tables that share a key domain (`filter_id -> config`).
    #[serde(default)]
    pub shared_filters: BTreeMap<String, SharedFilterPolicy>,
    /// Per-table key overrides and extra joinable keys (`schema.table -> config`).
    #[serde(default)]
    pub tables: BTreeMap<String, TablePolicy>,
}

fn default_exact_bloom_max_keys() -> usize {
    DEFAULT_EXACT_BLOOM_MAX_KEYS
}

fn default_max_index_gz_bytes() -> usize {
    DEFAULT_MAX_INDEX_GZ_BYTES
}

impl Default for ReferenceIndexPolicy {
    fn default() -> Self {
        Self {
            homepage_base: None,
            exact_bloom_max_keys: DEFAULT_EXACT_BLOOM_MAX_KEYS,
            max_index_gz_bytes: DEFAULT_MAX_INDEX_GZ_BYTES,
            excluded_tables: BTreeSet::new(),
            bundled_tables: BTreeSet::new(),
            shared_filters: BTreeMap::new(),
            tables: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableColumnRef {
    pub table: String,
    pub column: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedFilterPolicy {
    /// Canonical superset table/column indexed once when present in the lake.
    #[serde(default)]
    pub canonical: Option<TableColumnRef>,
    /// `(table, column)` pairs sharing this filter id.
    pub members: Vec<TableColumnRef>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TablePolicy {
    /// Per-column overrides for `is_key` columns in `meta.fields`.
    #[serde(default)]
    pub keys: BTreeMap<String, KeyOverride>,
    /// Additional joinable key columns exposed alongside `is_key` columns when present
    /// in `meta.fields` (for example `iso_a2` on country tables).
    #[serde(default)]
    pub extra_keys: Vec<ExtraKeyPolicy>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyOverride {
    #[serde(default)]
    pub normalisation: Option<NormalisationRule>,
    #[serde(default)]
    pub prefix_rule: Option<PrefixRule>,
    #[serde(default)]
    pub name_hints: Option<Vec<String>>,
    #[serde(default)]
    pub finetype_labels: Option<Vec<String>>,
    #[serde(default)]
    pub filter_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtraKeyPolicy {
    pub column: String,
    #[serde(default = "default_string_type")]
    pub data_type: String,
    #[serde(default)]
    pub finetype_labels: Vec<String>,
    #[serde(default)]
    pub pattern: Option<String>,
    /// Optional full-string regex a trimmed raw value must match to be indexed.
    #[serde(default)]
    pub value_pattern: Option<String>,
    #[serde(default)]
    pub normalisation: Option<NormalisationRule>,
    #[serde(default)]
    pub prefix_rule: Option<PrefixRule>,
    #[serde(default)]
    pub name_hints: Vec<String>,
    #[serde(default)]
    pub filter_id: Option<String>,
}

fn default_string_type() -> String {
    "string".to_string()
}

impl ReferenceIndexPolicy {
    /// Parse a YAML or JSON policy file and validate its rules.
    pub fn from_path(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .map_err(|e| fault(format!("cannot read config {}: {e}", path.display())))?;
        let policy: Self = serde_yaml::from_str(&text)
            .map_err(|e| fault(format!("invalid config {}: {e}", path.display())))?;
        policy.validate()?;
        Ok(policy)
    }

    pub fn validate(&self) -> Result<()> {
        if self.exact_bloom_max_keys == 0 {
            return Err(fault("config exact_bloom_max_keys must be positive"));
        }
        if self.max_index_gz_bytes == 0 {
            return Err(fault("config max_index_gz_bytes must be positive"));
        }
        if let Some(base) = &self.homepage_base
            && !is_http_url(base)
        {
            return Err(fault(format!(
                "config homepage_base ({base:?}) must be an http(s) URL"
            )));
        }
        let mut seen_members: BTreeMap<(&str, &str), &str> = BTreeMap::new();
        for (filter_id, sf) in &self.shared_filters {
            if filter_id.trim().is_empty() {
                return Err(fault("config shared_filters contains an empty filter_id"));
            }
            if sf.members.is_empty() {
                return Err(fault(format!(
                    "config shared_filters.{filter_id} must list at least one member"
                )));
            }
            for member in &sf.members {
                let pair = (member.table.as_str(), member.column.as_str());
                if let Some(prev) = seen_members.insert(pair, filter_id.as_str()) {
                    return Err(fault(format!(
                        "config shared_filters assigns {}.{} to both {prev:?} and {filter_id:?}",
                        member.table, member.column
                    )));
                }
            }
        }
        for (table, tp) in &self.tables {
            for ek in &tp.extra_keys {
                if ek.column.trim().is_empty() {
                    return Err(fault(format!(
                        "config tables.{table}.extra_keys contains an empty column name"
                    )));
                }
                if ek.value_pattern.is_some() && ek.prefix_rule.is_some() {
                    return Err(fault(format!(
                        "config tables.{table}.extra_keys ({}) cannot combine value_pattern with prefix_rule",
                        ek.column
                    )));
                }
                if let Some(pat) = &ek.value_pattern {
                    Regex::new(&format!("^(?:{pat})$")).map_err(|e| {
                        fault(format!(
                            "config tables.{table}.extra_keys ({}) has invalid value_pattern {pat:?}: {e}",
                            ek.column
                        ))
                    })?;
                }
            }
        }
        // Check that members sharing a filter_id do not declare conflicting explicit
        // normalisation or prefix_rule settings.
        let mut by_filter: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for (filter_id, sf) in &self.shared_filters {
            let entry = by_filter.entry(filter_id.clone()).or_default();
            if let Some(c) = &sf.canonical {
                entry.push((c.table.clone(), c.column.clone()));
            }
            for m in &sf.members {
                entry.push((m.table.clone(), m.column.clone()));
            }
        }
        for (table, tp) in &self.tables {
            for (col, ov) in &tp.keys {
                if let Some(fid) = &ov.filter_id {
                    by_filter
                        .entry(fid.clone())
                        .or_default()
                        .push((table.clone(), col.clone()));
                }
            }
            for ek in &tp.extra_keys {
                if let Some(fid) = &ek.filter_id {
                    by_filter
                        .entry(fid.clone())
                        .or_default()
                        .push((table.clone(), ek.column.clone()));
                }
            }
        }
        for (filter_id, pairs) in &by_filter {
            let mut seen_norm: Option<(NormalisationRule, &str, &str)> = None;
            let mut seen_prefix: Option<(PrefixRule, &str, &str)> = None;
            let mut seen_value_pattern: Option<(&str, &str)> = None;
            for (t, c) in pairs {
                let (norm, prefix, value_pattern) = self.column_policy(t, c);
                if let Some(n) = norm {
                    if let Some((prev, pt, pc)) = seen_norm
                        && prev != n
                    {
                        return Err(fault(format!(
                            "config filter {filter_id:?} has conflicting normalisation between {pt}.{pc} ({prev:?}) and {t}.{c} ({n:?})"
                        )));
                    }
                    seen_norm = Some((n, t.as_str(), c.as_str()));
                }
                if let Some(p) = prefix {
                    if let Some((prev, pt, pc)) = seen_prefix
                        && prev != p
                    {
                        return Err(fault(format!(
                            "config filter {filter_id:?} has conflicting prefix_rule between {pt}.{pc} ({prev:?}) and {t}.{c} ({p:?})"
                        )));
                    }
                    seen_prefix = Some((p, t.as_str(), c.as_str()));
                }
                if value_pattern.is_some() {
                    seen_value_pattern = Some((t.as_str(), c.as_str()));
                }
            }
            if let (Some((p, pt, pc)), Some((vt, vc))) = (seen_prefix, seen_value_pattern) {
                return Err(fault(format!(
                    "config filter {filter_id:?} cannot combine prefix_rule ({p:?} on {pt}.{pc}) with value_pattern (on {vt}.{vc})"
                )));
            }
        }
        Ok(())
    }

    /// Explicit `(normalisation, prefix_rule, value_pattern)` configured for `(table, column)`
    /// across both `tables.<t>.keys.<col>` and `tables.<t>.extra_keys`.
    fn column_policy(
        &self,
        table: &str,
        column: &str,
    ) -> (Option<NormalisationRule>, Option<PrefixRule>, Option<&str>) {
        let Some(tp) = self.tables.get(table) else {
            return (None, None, None);
        };
        if let Some(ov) = tp.keys.get(column) {
            return (ov.normalisation, ov.prefix_rule, None);
        }
        if let Some(ek) = tp.extra_keys.iter().find(|ek| ek.column == column) {
            return (
                ek.normalisation,
                ek.prefix_rule,
                ek.value_pattern.as_deref(),
            );
        }
        (None, None, None)
    }

    fn shared_filter_id(&self, table: &str, column: &str) -> Option<&str> {
        for (filter_id, sf) in &self.shared_filters {
            if sf
                .members
                .iter()
                .any(|m| m.table == table && m.column == column)
            {
                return Some(filter_id.as_str());
            }
        }
        None
    }

    fn shared_filter_canonical(&self, filter_id: &str) -> Option<(&str, &str)> {
        self.shared_filters
            .get(filter_id)
            .and_then(|sf| sf.canonical.as_ref())
            .map(|c| (c.table.as_str(), c.column.as_str()))
    }

    fn filter_members(&self, filter_id: &str) -> Vec<(String, String)> {
        let mut set: BTreeSet<(String, String)> = BTreeSet::new();
        if let Some(sf) = self.shared_filters.get(filter_id) {
            for m in &sf.members {
                set.insert((m.table.clone(), m.column.clone()));
            }
        }
        for (table, tp) in &self.tables {
            for (col, ov) in &tp.keys {
                if ov.filter_id.as_deref() == Some(filter_id) {
                    set.insert((table.clone(), col.clone()));
                }
            }
            for ek in &tp.extra_keys {
                if ek.filter_id.as_deref() == Some(filter_id) {
                    set.insert((table.clone(), ek.column.clone()));
                }
            }
        }
        set.into_iter().collect()
    }
}

// --------------------------------------------------------------------- Bloom & keys

/// Deterministic SHA-256 double-hashed Bloom filter (LSB-first bit layout).
///
/// Bit-for-bit identical to Brightfield's `BloomFilter::from_keys` / `contains`:
/// `h1 = u64_le(sha256[0..8])`, `h2 = u64_le(sha256[8..16]) | 1`,
/// `bit_i = (u128(h1) + i * u128(h2)) % num_bits`.
pub fn build_bloom<'a>(
    keys: impl IntoIterator<Item = &'a str>,
    bits_per_key: usize,
    num_hashes: u32,
) -> (usize, u32, String) {
    let unique: BTreeSet<&str> = keys.into_iter().collect();
    let n = unique.len().max(1);
    let num_bits = (n * bits_per_key.max(1))
        .div_ceil(8)
        .saturating_mul(8)
        .max(MIN_BLOOM_BITS);
    let hashes = num_hashes.max(1);
    let mut buf = vec![0u8; num_bits / 8];
    let modulus = num_bits as u128;
    for key in unique {
        let (h1, h2) = sha256_pair(key.as_bytes());
        for i in 0..hashes {
            let bit = (u128::from(h1) + u128::from(i) * u128::from(h2)) % modulus;
            let idx = usize::try_from(bit >> 3).expect("bit index within buffer");
            buf[idx] |= 1u8 << (bit & 7);
        }
    }
    let bits_b64 = base64::engine::general_purpose::STANDARD.encode(&buf);
    (num_bits, hashes, bits_b64)
}

/// Test membership in an encoded [`KeyFilter`] using non-wrapping `u128` math.
#[cfg(test)]
pub fn bloom_contains(filter: &KeyFilter, key: &str) -> Result<bool> {
    let (num_bits, num_hashes, bits_b64) = match filter {
        KeyFilter::ExactBloom {
            num_bits,
            num_hashes,
            bits_b64,
        }
        | KeyFilter::PrefixBloom {
            num_bits,
            num_hashes,
            bits_b64,
            ..
        } => (*num_bits, *num_hashes, bits_b64.as_str()),
    };
    if num_bits == 0 || num_hashes == 0 {
        return Err(validation_err(
            "bloom filter must have positive num_bits and num_hashes",
        ));
    }
    let buf = base64::engine::general_purpose::STANDARD
        .decode(bits_b64.as_bytes())
        .map_err(|e| validation_err(format!("invalid bloom filter base64: {e}")))?;
    if buf.len().saturating_mul(8) < num_bits {
        return Err(validation_err(format!(
            "bloom filter buffer too small: {} bytes for {num_bits} bits",
            buf.len()
        )));
    }
    let (h1, h2) = sha256_pair(key.as_bytes());
    let modulus = num_bits as u128;
    for i in 0..num_hashes {
        let bit = (u128::from(h1) + u128::from(i) * u128::from(h2)) % modulus;
        let idx = usize::try_from(bit >> 3).expect("bit index within buffer");
        if (buf[idx] & (1u8 << (bit & 7))) == 0 {
            return Ok(false);
        }
    }
    Ok(true)
}

fn sha256_pair(bytes: &[u8]) -> (u64, u64) {
    let digest = Sha256::digest(bytes);
    let h1 = u64::from_le_bytes(digest[0..8].try_into().expect("8 bytes"));
    let h2 = u64::from_le_bytes(digest[8..16].try_into().expect("8 bytes")) | 1;
    (h1, h2)
}

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Canonicalise one key value according to `rule`.
pub fn canonicalise_key(rule: NormalisationRule, raw: &str) -> String {
    let s = raw.trim();
    match rule {
        NormalisationRule::GbPostcode => {
            let compact: String = s
                .chars()
                .filter(|c| !c.is_whitespace() && *c != '-')
                .flat_map(char::to_uppercase)
                .collect();
            if (5..=7).contains(&compact.len()) && compact.is_ascii() {
                let split = compact.len() - 3;
                format!("{} {}", &compact[..split], &compact[split..])
            } else {
                s.to_uppercase()
            }
        }
        NormalisationRule::UsZip5 => {
            if let Some((left, _)) = s.split_once('-') {
                let left = left.trim();
                if is_ascii_digits(left) && left.len() <= 5 {
                    format!("{left:0>5}")
                } else {
                    left.to_string()
                }
            } else if is_ascii_digits(s) && (8..=9).contains(&s.len()) {
                let padded = format!("{s:0>9}");
                padded[..5].to_string()
            } else if is_ascii_digits(s) && s.len() <= 5 {
                format!("{s:0>5}")
            } else {
                s.to_string()
            }
        }
        NormalisationRule::AuPostcode4 | NormalisationRule::FixedWidth4 => {
            if is_ascii_digits(s) && s.len() <= 4 {
                format!("{s:0>4}")
            } else {
                s.to_string()
            }
        }
        NormalisationRule::FipsCode => {
            if is_ascii_digits(s) {
                if (3..=5).contains(&s.len()) {
                    format!("{s:0>5}")
                } else if (1..=2).contains(&s.len()) {
                    format!("{s:0>2}")
                } else {
                    s.to_string()
                }
            } else {
                s.to_string()
            }
        }
        NormalisationRule::CountryNameFold => s.to_lowercase(),
        NormalisationRule::PlainTrim => s.to_string(),
        NormalisationRule::UpperTrim => s.to_uppercase(),
    }
}

/// Extract a prefix tested against a [`KeyFilter::PrefixBloom`] from a canonical key.
#[cfg(test)]
pub fn extract_prefix(rule: PrefixRule, canonical: &str) -> Option<String> {
    match rule {
        PrefixRule::GbSector => {
            if canonical.is_ascii()
                && canonical.len() >= 6
                && canonical.as_bytes()[canonical.len() - 4] == b' '
            {
                Some(canonical[..canonical.len() - 2].to_string())
            } else {
                None
            }
        }
        PrefixRule::LeiLouMod97 => {
            if canonical.len() == 20 && canonical.bytes().all(|b| b.is_ascii_alphanumeric()) {
                Some(canonical[..4].to_string())
            } else {
                None
            }
        }
        PrefixRule::NdcLabeler => {
            if let Some((left, _)) = canonical.split_once('-') {
                (!left.is_empty()).then(|| left.to_string())
            } else if canonical.len() >= 5 && canonical.is_ascii() {
                Some(canonical[..5].to_string())
            } else {
                None
            }
        }
    }
}

// --------------------------------------------------------------------- Catalogue & Parquet reads

#[derive(Debug, Clone)]
struct FieldMeta {
    column_name: String,
    data_type: String,
    finetype_label: Option<String>,
    constraints: Option<String>,
    is_key: bool,
}

const MAX_CATALOG_DOWNLOAD_BYTES: usize = 256 * 1024 * 1024;

/// A private scratch folder for staging a downloaded catalogue, removed when dropped.
struct StagedDir(PathBuf);

impl StagedDir {
    fn new() -> Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        for _ in 0..16 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("arc-ref-index-{pid}-{nanos}-{seq}"));
            match fs::create_dir(&dir) {
                Ok(()) => return Ok(StagedDir(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(fault(format!(
                        "cannot create temporary directory {}: {e}",
                        dir.display()
                    )));
                }
            }
        }
        Err(fault("cannot create a unique temporary directory"))
    }
}

impl Drop for StagedDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn download_catalog_to_temp(url: &str, bypass_edge: bool) -> Result<(StagedDir, PathBuf)> {
    let dir = StagedDir::new()?;
    let local = dir.0.join("catalog.ducklake");
    let bytes = match fetch_public_bytes(url, bypass_edge, MAX_CATALOG_DOWNLOAD_BYTES)
        .map_err(|e| fault(format!("cannot download catalogue {url}: {e}")))?
    {
        Ok(b) => b,
        Err(at_least) => {
            return Err(fault(format!(
                "catalogue {url} exceeds maximum download size ({at_least} bytes)"
            )));
        }
    };
    fs::write(&local, &bytes)
        .map_err(|e| fault(format!("cannot stage catalogue {}: {e}", local.display())))?;
    Ok((dir, local))
}

fn parquet_read_url(url: &str, sha256: &str, bypass_edge: bool) -> String {
    if bypass_edge && is_http_url(url) {
        let tag = &sha256[..sha256.len().min(16)];
        cache_bust_url(url, tag)
    } else {
        url.to_string()
    }
}

fn open_duckdb(need_ducklake: bool, need_httpfs: bool) -> Result<duckdb::Connection> {
    let conn = crate::scratch_duckdb::open_in_memory()
        .map_err(|e| fault(format!("cannot open DuckDB: {e}")))?;
    if need_ducklake {
        conn.execute_batch("INSTALL ducklake; LOAD ducklake;")
            .map_err(|e| fault(format!("cannot load DuckDB ducklake extension: {e}")))?;
    }
    if need_httpfs {
        conn.execute_batch("INSTALL httpfs; LOAD httpfs;")
            .map_err(|e| fault(format!("cannot load DuckDB httpfs extension: {e}")))?;
    }
    Ok(conn)
}

fn read_meta_fields(
    conn: &duckdb::Connection,
    catalog: &str,
) -> Result<BTreeMap<String, Vec<FieldMeta>>> {
    let mut stmt = conn
        .prepare(
            "SELECT table_name, column_name, ordinal, type, finetype_label, \
             constraints::VARCHAR, is_key \
             FROM lake.meta.fields \
             ORDER BY table_name, ordinal",
        )
        .map_err(|e| fault(format!("cannot read meta.fields from {catalog}: {e}")))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                FieldMeta {
                    column_name: r.get::<_, String>(1)?,
                    data_type: r
                        .get::<_, Option<String>>(3)?
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "string".to_string()),
                    finetype_label: r.get::<_, Option<String>>(4)?.filter(|s| !s.is_empty()),
                    constraints: r.get::<_, Option<String>>(5)?.filter(|s| !s.is_empty()),
                    is_key: r.get::<_, Option<bool>>(6)?.unwrap_or(false),
                },
            ))
        })
        .map_err(|e| fault(format!("cannot read meta.fields from {catalog}: {e}")))?;

    let mut by_table: BTreeMap<String, Vec<FieldMeta>> = BTreeMap::new();
    for row in rows {
        let (table_name, field) =
            row.map_err(|e| fault(format!("cannot read meta.fields from {catalog}: {e}")))?;
        by_table.entry(table_name).or_default().push(field);
    }
    Ok(by_table)
}

fn read_parquet_row_count(conn: &duckdb::Connection, parquet_url: &str) -> Result<u64> {
    let lit = sql_string_literal(parquet_url);
    let count: i64 = conn
        .query_row(
            &format!("SELECT coalesce(sum(num_rows), 0)::BIGINT FROM parquet_file_metadata({lit})"),
            [],
            |r| r.get(0),
        )
        .map_err(|e| fault(format!("cannot read row count from {parquet_url}: {e}")))?;
    Ok(u64::try_from(count).unwrap_or(0))
}

fn read_distinct_keys(
    conn: &duckdb::Connection,
    parquet_url: &str,
    column: &str,
    norm: NormalisationRule,
    prefix_rule: Option<PrefixRule>,
) -> Result<BTreeSet<String>> {
    let lit = sql_string_literal(parquet_url);
    let qcol = format!("\"{}\"", column.replace('"', "\"\""));
    let trimmed = format!("trim(CAST({qcol} AS VARCHAR))");
    let expr = match prefix_rule {
        Some(PrefixRule::GbSector) => {
            let compact = format!("regexp_replace(upper({trimmed}), '[\\s-]+', '', 'g')");
            format!(
                "CASE WHEN length({compact}) BETWEEN 5 AND 7 \
                 THEN left({compact}, length({compact}) - 3) || ' ' || \
                 substr({compact}, length({compact}) - 2, 1) \
                 ELSE NULL END"
            )
        }
        Some(PrefixRule::LeiLouMod97) => {
            let upper = format!("upper({trimmed})");
            format!("CASE WHEN length({upper}) = 20 THEN left({upper}, 4) ELSE NULL END")
        }
        Some(PrefixRule::NdcLabeler) => {
            let normed = match norm {
                NormalisationRule::UpperTrim | NormalisationRule::GbPostcode => {
                    format!("upper({trimmed})")
                }
                NormalisationRule::CountryNameFold => format!("lower({trimmed})"),
                NormalisationRule::PlainTrim
                | NormalisationRule::UsZip5
                | NormalisationRule::AuPostcode4
                | NormalisationRule::FipsCode
                | NormalisationRule::FixedWidth4 => trimmed.clone(),
            };
            format!(
                "CASE WHEN strpos({normed}, '-') > 0 THEN split_part({normed}, '-', 1) \
                 WHEN length({normed}) >= 5 THEN left({normed}, 5) \
                 ELSE NULL END"
            )
        }
        None => trimmed.clone(),
    };
    let sql = format!(
        "SELECT DISTINCT {expr} AS k FROM read_parquet({lit}) \
         WHERE {qcol} IS NOT NULL AND {trimmed} <> ''"
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| {
        fault(format!(
            "cannot read column {column:?} from {parquet_url}: {e}"
        ))
    })?;
    let rows = stmt
        .query_map([], |r| r.get::<_, Option<String>>(0))
        .map_err(|e| {
            fault(format!(
                "cannot read column {column:?} from {parquet_url}: {e}"
            ))
        })?;
    let mut out = BTreeSet::new();
    for row in rows {
        if let Some(val) = row.map_err(|e| {
            fault(format!(
                "cannot read column {column:?} from {parquet_url}: {e}"
            ))
        })? && !val.is_empty()
        {
            out.insert(val);
        }
    }
    Ok(out)
}

// --------------------------------------------------------------------- Index builder

/// Options controlling [`build_index`].
#[derive(Debug, Clone)]
pub struct BuildOptions {
    /// DuckLake catalogue path or http(s) URL (with or without `ducklake:`).
    pub catalog: String,
    /// Optional local catalogue file to attach instead of fetching `catalog` over HTTP,
    /// while still writing `catalog` (canonicalised) into `ReferenceIndex.catalog_url`.
    pub local_catalog_copy: Option<PathBuf>,
    /// Indexing policy (defaults to generic indexing with no dataset-specific overrides).
    pub policy: ReferenceIndexPolicy,
    /// Append cache-busting query strings so catalogue, length, and Parquet reads bypass edge caches.
    pub bypass_edge: bool,
    /// Override `generated_at` ISO UTC timestamp (defaults to newest snapshot time).
    pub generated_at: Option<String>,
    /// Print per-table indexing progress to stderr.
    pub verbose: bool,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            catalog: String::new(),
            local_catalog_copy: None,
            policy: ReferenceIndexPolicy::default(),
            bypass_edge: false,
            generated_at: None,
            verbose: true,
        }
    }
}

struct TableInfo {
    table_name: String,
    dataset_id: String,
    desc: Value,
    url: String,
    read_url: String,
    sha256: String,
    download_bytes: u64,
    fields: Vec<FieldMeta>,
    key_fields: Vec<FieldMeta>,
}

fn now_utc_second() -> String {
    let micros = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros();
    iso_second(i64::try_from(micros).unwrap_or(0))
}

/// Build and validate a [`ReferenceIndex`] v1 from a DuckLake catalogue.
pub fn build_index(opts: &BuildOptions) -> Result<ReferenceIndex> {
    opts.policy.validate()?;
    let canonical_catalog_url = clean_catalog_url(&opts.catalog)?;
    let _staged_catalog: Option<StagedDir>;
    let attach_target = match &opts.local_catalog_copy {
        Some(local) => {
            if !local.is_file() {
                return Err(fault(format!(
                    "the catalogue {} does not exist",
                    local.display()
                )));
            }
            _staged_catalog = None;
            local.display().to_string()
        }
        None => {
            let cleaned = opts
                .catalog
                .strip_prefix("ducklake:")
                .unwrap_or(&opts.catalog);
            if is_http_url(cleaned) {
                let (dir, local) = download_catalog_to_temp(cleaned, opts.bypass_edge)?;
                let path_str = local.display().to_string();
                _staged_catalog = Some(dir);
                path_str
            } else {
                if !Path::new(cleaned).is_file() {
                    return Err(fault(format!("the catalogue {cleaned} does not exist")));
                }
                _staged_catalog = None;
                cleaned.to_string()
            }
        }
    };

    let (lake, fields_by_table, latest_snapshot_time) = {
        // Load httpfs unconditionally when attaching DuckLake so a local copy of a
        // live catalogue whose persisted data_path is https:// still reads cleanly.
        let conn = open_duckdb(true, true)?;
        conn.execute_batch(&format!(
            "ATTACH {} AS lake (READ_ONLY);",
            sql_string_literal(&format!("ducklake:{attach_target}"))
        ))
        .map_err(|e| {
            fault(format!(
                "cannot attach catalogue {canonical_catalog_url}: {e}"
            ))
        })?;
        let (lake, latest_time) =
            read_lake_from_conn(&conn, &canonical_catalog_url, opts.bypass_edge).map_err(fault)?;
        let fields = read_meta_fields(&conn, &canonical_catalog_url)?;
        (lake, fields, latest_time)
    };

    // First pass: collect eligible tables and resolve their published URLs, sizes,
    // digests, and fields so shared filters can pick their canonical superset table
    // or union across members.
    let mut eligible: BTreeMap<String, TableInfo> = BTreeMap::new();
    for (table_name, desc) in lake.stored() {
        if opts.policy.excluded_tables.contains(table_name) {
            continue;
        }
        let fields = fields_by_table.get(table_name).cloned().unwrap_or_default();
        if fields.is_empty() {
            return Err(fault(format!(
                "{table_name}: catalogue meta.fields has no rows for this table"
            )));
        }
        let key_fields: Vec<FieldMeta> = fields.iter().filter(|f| f.is_key).cloned().collect();
        let has_matching_extra_key = opts.policy.tables.get(table_name).is_some_and(|tp| {
            tp.extra_keys
                .iter()
                .any(|ek| fields.iter().any(|f| f.column_name == ek.column))
        });
        if key_fields.is_empty() && !has_matching_extra_key {
            continue;
        }
        let url = desc
            .get("resources")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|r| r.get("path"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                fault(format!(
                    "{table_name}: stored descriptor declares no resources[0].path"
                ))
            })?
            .to_string();
        let pub_info = match lake.publication(table_name, &url).map_err(fault)? {
            Ok(p) => p,
            Err(why) => return Err(fault(why)),
        };
        let dataset_id = table_name.replacen('.', "/", 1);
        let read_url = parquet_read_url(&url, &pub_info.sha256, opts.bypass_edge);
        eligible.insert(
            table_name.clone(),
            TableInfo {
                table_name: table_name.clone(),
                dataset_id,
                desc: desc.clone(),
                url,
                read_url,
                sha256: pub_info.sha256,
                download_bytes: pub_info.bytes,
                fields,
                key_fields,
            },
        );
    }

    let need_httpfs = eligible.values().any(|t| is_http_url(&t.read_url));
    let conn = open_duckdb(false, need_httpfs)?;
    let mut filters: BTreeMap<String, KeyFilter> = BTreeMap::new();
    let mut datasets: Vec<ReferenceDataset> = Vec::with_capacity(eligible.len());

    // Resolve the effective (normalisation, prefix_rule) for a filter_id across its
    // canonical source (preferred) and all configured members.
    let resolve_filter_rules = |filter_id: &str,
                                fallback_table: &str,
                                fallback_col: &str|
     -> (NormalisationRule, Option<PrefixRule>) {
        let mut norm: Option<NormalisationRule> = None;
        let mut prefix: Option<PrefixRule> = None;
        if let Some((ct, cc)) = opts.policy.shared_filter_canonical(filter_id) {
            let (cn, cp, _) = opts.policy.column_policy(ct, cc);
            norm = norm.or(cn);
            prefix = prefix.or(cp);
        }
        for (mt, mc) in opts.policy.filter_members(filter_id) {
            let (mn, mp, _) = opts.policy.column_policy(&mt, &mc);
            norm = norm.or(mn);
            prefix = prefix.or(mp);
        }
        let (fn_, fp, _) = opts.policy.column_policy(fallback_table, fallback_col);
        (
            norm.or(fn_).unwrap_or(NormalisationRule::UpperTrim),
            prefix.or(fp),
        )
    };

    let ensure_filter = |filters: &mut BTreeMap<String, KeyFilter>,
                         filter_id: &str,
                         table_info: &TableInfo,
                         column: &str|
     -> Result<NormalisationRule> {
        let (norm, prefix_rule) = resolve_filter_rules(filter_id, &table_info.table_name, column);
        if filters.contains_key(filter_id) {
            return Ok(norm);
        }

        // Pick canonical superset table if configured and present in eligible; otherwise
        // union across every eligible member sharing `filter_id` (falling back to the
        // single requesting table/column when not shared).
        let sources: Vec<(&TableInfo, String)> = match opts
            .policy
            .shared_filter_canonical(filter_id)
            .and_then(|(ct, cc)| {
                eligible
                    .get(ct)
                    .filter(|info| info.fields.iter().any(|f| f.column_name == cc))
                    .map(|info| (info, cc.to_string()))
            }) {
            Some(canon) => vec![canon],
            None => {
                let mut pairs: BTreeSet<(String, String)> = BTreeSet::new();
                for (mt, mc) in opts.policy.filter_members(filter_id) {
                    if let Some(info) = eligible.get(&mt)
                        && info.fields.iter().any(|f| f.column_name == mc)
                    {
                        pairs.insert((mt, mc));
                    }
                }
                pairs.insert((table_info.table_name.clone(), column.to_string()));
                pairs.into_iter().map(|(t, c)| (&eligible[&t], c)).collect()
            }
        };

        if let Some(rule) = prefix_rule {
            let mut keys_to_hash: BTreeSet<String> = BTreeSet::new();
            for (src_info, src_col) in &sources {
                if opts.verbose {
                    eprintln!(
                        "  indexing {}.{} -> {filter_id}...",
                        src_info.table_name, src_col
                    );
                }
                let raw_keys =
                    read_distinct_keys(&conn, &src_info.read_url, src_col, norm, Some(rule))?;
                match rule {
                    PrefixRule::LeiLouMod97 => {
                        for k in raw_keys {
                            if k.len() == 4 && k.bytes().all(|b| b.is_ascii_alphanumeric()) {
                                keys_to_hash.insert(k);
                            }
                        }
                    }
                    PrefixRule::GbSector | PrefixRule::NdcLabeler => {
                        keys_to_hash.extend(raw_keys);
                    }
                }
            }
            let (num_bits, num_hashes, bits_b64) = build_bloom(
                keys_to_hash.iter().map(String::as_str),
                BLOOM_BITS_PER_KEY,
                BLOOM_HASHES,
            );
            filters.insert(
                filter_id.to_string(),
                KeyFilter::PrefixBloom {
                    prefix_rule: rule,
                    num_bits,
                    num_hashes,
                    bits_b64,
                },
            );
        } else {
            let mut canon_keys: BTreeSet<String> = BTreeSet::new();
            for (src_info, src_col) in &sources {
                if opts.verbose {
                    eprintln!(
                        "  indexing {}.{} -> {filter_id}...",
                        src_info.table_name, src_col
                    );
                }
                let (_, _, value_pattern) =
                    opts.policy.column_policy(&src_info.table_name, src_col);
                let val_re = match value_pattern {
                    Some(pat) => Some(Regex::new(&format!("^(?:{pat})$")).map_err(|e| {
                        fault(format!(
                            "{}.{}: invalid value_pattern {pat:?}: {e}",
                            src_info.table_name, src_col
                        ))
                    })?),
                    None => None,
                };
                let raw_keys = read_distinct_keys(&conn, &src_info.read_url, src_col, norm, None)?;
                for k in raw_keys {
                    if val_re.as_ref().is_none_or(|re| re.is_match(k.trim())) {
                        let c = canonicalise_key(norm, &k);
                        if !c.is_empty() {
                            canon_keys.insert(c);
                        }
                    }
                }
            }
            if canon_keys.len() > opts.policy.exact_bloom_max_keys {
                let label = if sources.len() == 1 {
                    format!("{}.{}", sources[0].0.table_name, sources[0].1)
                } else {
                    format!("filter {filter_id}")
                };
                return Err(validation_err(format!(
                    "{label} has {} distinct keys, exceeding the ExactBloom cap of {}; \
                     configure a PrefixBloom rule before publishing",
                    canon_keys.len(),
                    opts.policy.exact_bloom_max_keys
                )));
            }
            let (num_bits, num_hashes, bits_b64) = build_bloom(
                canon_keys.iter().map(String::as_str),
                BLOOM_BITS_PER_KEY,
                BLOOM_HASHES,
            );
            filters.insert(
                filter_id.to_string(),
                KeyFilter::ExactBloom {
                    num_bits,
                    num_hashes,
                    bits_b64,
                },
            );
        }
        Ok(norm)
    };

    for (table_name, info) in &eligible {
        let desc = &info.desc;
        let table_policy = opts.policy.tables.get(table_name);
        let lic = desc
            .get("licenses")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_object);
        let licence_spdx = lic
            .and_then(|o| o.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_string();
        let licence_title = lic
            .and_then(|o| o.get("title"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| licence_spdx.clone());
        let attribution = lic
            .and_then(|o| {
                o.get("x-attribution")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| o.get("title").and_then(Value::as_str))
            })
            .unwrap_or("")
            .to_string();

        let mut ref_keys: Vec<ReferenceKey> = Vec::new();
        for kf in &info.key_fields {
            let col = &kf.column_name;
            let key_override = table_policy.and_then(|tp| tp.keys.get(col));
            let pattern = kf
                .constraints
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .and_then(|v| v.get("pattern").and_then(Value::as_str).map(str::to_string));
            let finetype_labels = match key_override.and_then(|o| o.finetype_labels.clone()) {
                Some(labels) => labels,
                None => kf.finetype_label.clone().into_iter().collect(),
            };
            let filter_id = key_override
                .and_then(|o| o.filter_id.clone())
                .or_else(|| {
                    opts.policy
                        .shared_filter_id(table_name, col)
                        .map(str::to_string)
                })
                .unwrap_or_else(|| format!("{}__{col}", table_name.replace('.', "_")));
            let name_hints = key_override
                .and_then(|o| o.name_hints.clone())
                .unwrap_or_else(|| vec![col.clone()]);

            let norm = ensure_filter(&mut filters, &filter_id, info, col)?;
            ref_keys.push(ReferenceKey {
                column: col.clone(),
                data_type: kf.data_type.clone(),
                finetype_labels,
                pattern,
                normalisation: norm,
                name_hints,
                filter_id,
            });
        }

        // Extra joinable keys configured for this table, when the column exists in meta.fields.
        if let Some(tp) = table_policy {
            for ek in &tp.extra_keys {
                if !info.fields.iter().any(|f| f.column_name == ek.column) {
                    continue;
                }
                if ref_keys.iter().any(|k| k.column == ek.column) {
                    continue;
                }
                let filter_id = ek
                    .filter_id
                    .clone()
                    .or_else(|| {
                        opts.policy
                            .shared_filter_id(table_name, &ek.column)
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| format!("{}__{}", table_name.replace('.', "_"), ek.column));
                let norm = ensure_filter(&mut filters, &filter_id, info, &ek.column)?;
                let name_hints = if ek.name_hints.is_empty() {
                    vec![ek.column.clone()]
                } else {
                    ek.name_hints.clone()
                };
                ref_keys.push(ReferenceKey {
                    column: ek.column.clone(),
                    data_type: ek.data_type.clone(),
                    finetype_labels: ek.finetype_labels.clone(),
                    pattern: ek.pattern.clone(),
                    normalisation: norm,
                    name_hints,
                    filter_id,
                });
            }
        }

        let row_count = read_parquet_row_count(&conn, &info.read_url)?;
        let key_cols: BTreeSet<&str> = ref_keys.iter().map(|k| k.column.as_str()).collect();
        let enrichment_columns: Vec<EnrichmentColumn> = info
            .fields
            .iter()
            .filter(|f| !key_cols.contains(f.column_name.as_str()))
            .map(|f| EnrichmentColumn {
                name: f.column_name.clone(),
                data_type: f.data_type.clone(),
            })
            .collect();
        let has_geometry = info.fields.iter().any(|f| {
            matches!(f.column_name.as_str(), "geom" | "geometry") || f.data_type == "geojson"
        });
        let title = desc
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| info.dataset_id.clone());
        let description = desc
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let homepage = desc
            .get("homepage")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                opts.policy
                    .homepage_base
                    .as_deref()
                    .map(|base| format!("{}/{}", base.trim_end_matches('/'), info.dataset_id))
            })
            .unwrap_or_default();

        datasets.push(ReferenceDataset {
            id: info.dataset_id.clone(),
            table_name: table_name.clone(),
            title,
            description,
            homepage,
            url: info.url.clone(),
            sha256: info.sha256.clone(),
            download_bytes: info.download_bytes,
            row_count,
            licence_spdx,
            licence_title,
            attribution,
            keys: ref_keys,
            enrichment_columns,
            has_geometry,
            bundled: opts.policy.bundled_tables.contains(table_name),
        });
    }

    datasets.sort_by(|a, b| a.id.cmp(&b.id));
    let generated_at = opts
        .generated_at
        .clone()
        .or(latest_snapshot_time)
        .unwrap_or_else(now_utc_second);

    let index = ReferenceIndex {
        version: INDEX_SCHEMA_VERSION,
        generated_at,
        catalog_url: canonical_catalog_url,
        filters,
        datasets,
    };
    validate_index(&index)?;
    Ok(index)
}

// --------------------------------------------------------------------- Validation & encoding

/// Validate an in-memory [`ReferenceIndex`] v1 structure.
pub fn validate_index(index: &ReferenceIndex) -> Result<()> {
    if index.version != INDEX_SCHEMA_VERSION {
        return Err(validation_err(format!(
            "unsupported reference index version {} (expected {INDEX_SCHEMA_VERSION})",
            index.version
        )));
    }
    if index.generated_at.trim().is_empty() {
        return Err(validation_err("reference index missing generated_at"));
    }
    if index.catalog_url.trim().is_empty() {
        return Err(validation_err("reference index missing catalog_url"));
    }
    for (fid, flt) in &index.filters {
        let (num_bits, num_hashes, bits_b64) = match flt {
            KeyFilter::ExactBloom {
                num_bits,
                num_hashes,
                bits_b64,
            }
            | KeyFilter::PrefixBloom {
                num_bits,
                num_hashes,
                bits_b64,
                ..
            } => (*num_bits, *num_hashes, bits_b64.as_str()),
        };
        if num_bits == 0 {
            return Err(validation_err(format!(
                "filter {fid:?} must have positive num_bits"
            )));
        }
        if num_hashes == 0 {
            return Err(validation_err(format!(
                "filter {fid:?} must have positive num_hashes"
            )));
        }
        if bits_b64.is_empty() {
            return Err(validation_err(format!("filter {fid:?} missing bits_b64")));
        }
        let raw = base64::engine::general_purpose::STANDARD
            .decode(bits_b64.as_bytes())
            .map_err(|e| validation_err(format!("filter {fid:?} has invalid base64: {e}")))?;
        if raw.len().saturating_mul(8) < num_bits {
            return Err(validation_err(format!(
                "filter {fid:?} buffer too small: {} bytes for {num_bits} bits",
                raw.len()
            )));
        }
    }

    if index.datasets.is_empty() {
        return Err(validation_err(
            "reference index must contain at least one dataset",
        ));
    }

    let mut seen_ids: BTreeSet<&str> = BTreeSet::new();
    let mut prev_id: Option<&str> = None;
    for ds in &index.datasets {
        if !ds.id.contains('/') {
            return Err(validation_err(format!("invalid dataset id {:?}", ds.id)));
        }
        if let Some(prev) = prev_id
            && ds.id.as_str() < prev
        {
            return Err(validation_err(
                "datasets are not in deterministic ascending id order",
            ));
        }
        prev_id = Some(ds.id.as_str());
        if !seen_ids.insert(ds.id.as_str()) {
            return Err(validation_err(format!(
                "duplicate dataset id {:?} in reference index",
                ds.id
            )));
        }
        if !is_sha256_hex(&ds.sha256) {
            return Err(validation_err(format!(
                "dataset {}: invalid sha256 {:?}",
                ds.id, ds.sha256
            )));
        }
        if ds.download_bytes == 0 {
            return Err(validation_err(format!(
                "dataset {}: invalid download_bytes 0",
                ds.id
            )));
        }
        if ds.keys.is_empty() {
            return Err(validation_err(format!(
                "dataset {}: must declare at least one key",
                ds.id
            )));
        }
        for key in &ds.keys {
            if !index.filters.contains_key(&key.filter_id) {
                return Err(validation_err(format!(
                    "dataset {} key {:?} references unknown filter {:?}",
                    ds.id, key.column, key.filter_id
                )));
            }
        }
    }

    Ok(())
}

/// Serialise `index` to deterministic compact gzipped JSON (`mtime = 0`, OS = 255,
/// compression level 9) and enforce the compressed and decompressed byte caps.
pub fn encode_index_gz(index: &ReferenceIndex, max_bytes: usize) -> Result<Vec<u8>> {
    validate_index(index)?;
    let payload = serde_json::to_vec(index)
        .map_err(|e| fault(format!("cannot serialise reference index JSON: {e}")))?;
    if payload.len() > MAX_DECOMPRESSED_INDEX_BYTES {
        return Err(validation_err(format!(
            "decompressed reference index ({} bytes) exceeds limit {MAX_DECOMPRESSED_INDEX_BYTES}",
            payload.len()
        )));
    }
    let mut encoder = GzBuilder::new()
        .mtime(0)
        .operating_system(255)
        .write(Vec::new(), Compression::best());
    encoder
        .write_all(&payload)
        .map_err(|e| fault(format!("gzip compression failed: {e}")))?;
    let compressed = encoder
        .finish()
        .map_err(|e| fault(format!("gzip compression finish failed: {e}")))?;
    if compressed.len() > max_bytes {
        return Err(validation_err(format!(
            "compressed reference index ({} bytes) exceeds budget {max_bytes} bytes",
            compressed.len()
        )));
    }
    Ok(compressed)
}

/// Decompress (with a hard decompressed-size bound), parse, and validate gzipped
/// ReferenceIndex v1 bytes.
pub fn decode_index_gz(data: &[u8]) -> Result<ReferenceIndex> {
    let decoder = GzDecoder::new(data);
    let mut raw = Vec::new();
    decoder
        .take((MAX_DECOMPRESSED_INDEX_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .map_err(|e| validation_err(format!("cannot decompress reference index: {e}")))?;
    if raw.len() > MAX_DECOMPRESSED_INDEX_BYTES {
        return Err(validation_err(format!(
            "decompressed reference index exceeds limit {MAX_DECOMPRESSED_INDEX_BYTES}"
        )));
    }
    let index: ReferenceIndex = serde_json::from_slice(&raw)
        .map_err(|e| validation_err(format!("invalid reference index JSON: {e}")))?;
    validate_index(&index)?;
    Ok(index)
}

// --------------------------------------------------------------------- Publishing

/// Whether a `Cache-Control` header allows edge handover within [`MAX_AGE_LIMIT`] seconds
/// (same rules as `arc lake edge-check`: explicit `max-age <= 60`, no `s-maxage` or
/// repeated `max-age` above `60` or malformed, accepting quoted delta-seconds).
pub(crate) fn cache_control_ok(value: Option<&str>) -> bool {
    super::edge_check::cache_control_allows_handover(value, MAX_AGE_LIMIT)
}

/// Refuse publishing a non-HTTP(S) catalogue URL into a remote bucket so a local or
/// `$HOME` path can never leak into `ReferenceIndex.catalog_url`.
fn require_http_catalog_url(catalog: &str) -> Result<String> {
    let cleaned = clean_catalog_url(catalog)?;
    if !is_http_url(&cleaned) {
        return Err(fault(
            "publishing a reference index requires an http(s) --catalog URL; \
             local files are only supported for build, verify, and publish --dry-run",
        ));
    }
    Ok(cleaned)
}

const MAX_UPLOAD_ATTEMPTS: u32 = 5;

/// Outcome of [`publish_index`] / [`publish_index_for_catalog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishOutcome {
    /// `"dry_run"`, `"unchanged"`, `"uploaded"`, or `"superseded"`.
    pub status: &'static str,
    pub key: String,
    pub datasets: usize,
    pub filters: usize,
    pub bytes: u64,
    pub sha256: String,
    pub etag: Option<String>,
}

fn write_out_file(out: Option<&Path>, bytes: &[u8]) -> Result<()> {
    let Some(path) = out else {
        return Ok(());
    };
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| fault(format!("cannot create {}: {e}", parent.display())))?;
    }
    fs::write(path, bytes).map_err(|e| fault(format!("cannot write {}: {e}", path.display())))
}

/// Extract the store object key from an HTTP(S) catalogue URL (for example
/// `https://lake.example/catalog/open.ducklake` -> `Some("catalog/open.ducklake")`).
fn catalog_key_from_url(catalog: &str) -> Option<String> {
    let cleaned = catalog.strip_prefix("ducklake:").unwrap_or(catalog);
    if !is_http_url(cleaned) {
        return None;
    }
    let parsed = url::Url::parse(cleaned).ok()?;
    let path = parsed.path().trim_start_matches('/');
    (!path.is_empty() && !path.ends_with('/') && validate_object_key("catalog", path).is_ok())
        .then(|| path.to_string())
}

/// Build, validate, optionally save locally, and upload `key` to `store` with
/// `Content-Type: application/gzip`, `Cache-Control: public, max-age=60`, and
/// signed `x-amz-meta-sha256`.
///
/// Inside each attempt, reads `HEAD(key)` first before fetching the catalogue
/// and building (so any concurrent index upload during the build causes the
/// conditional `IfMatch` / `IfAbsent` PUT to fail with `PreconditionFailed` and
/// retry cleanly). When the catalogue key resides in `store`, also re-checks
/// catalogue freshness after building. Writes `out` only from the final settled
/// build.
pub fn publish_index(
    build_opts: &BuildOptions,
    store: Option<&dyn ObjectStore>,
    key: &str,
    out: Option<&Path>,
    dry_run: bool,
    force: bool,
) -> Result<PublishOutcome> {
    if dry_run {
        let index = build_index(build_opts)?;
        let gz_bytes = encode_index_gz(&index, build_opts.policy.max_index_gz_bytes)?;
        let sha256 = sha256_hex(&gz_bytes);
        write_out_file(out, &gz_bytes)?;
        return Ok(PublishOutcome {
            status: "dry_run",
            key: key.to_string(),
            datasets: index.datasets.len(),
            filters: index.filters.len(),
            bytes: gz_bytes.len() as u64,
            sha256,
            etag: None,
        });
    }

    validate_object_key("key", key)?;
    let cleaned = require_http_catalog_url(&build_opts.catalog)?;
    let store = store.ok_or_else(|| fault("object store credentials are required to publish"))?;

    // If `--catalog` is an HTTP URL whose key exists in `store`, guard writes
    // against that store key directly (same path as `ducklake_write@1`).
    if let Some(ck) = catalog_key_from_url(&cleaned)
        && store
            .etag(&ck)
            .map_err(|e| fault(format!("read version of `{ck}`: {e}")))?
            .is_some()
    {
        return publish_index_from_store_catalog(build_opts, store, &ck, key, out, force);
    }

    // External HTTP catalogue URL not in `store`: read HEAD(key) BEFORE staging
    // and building on each attempt so a newer index uploaded during the build
    // triggers PreconditionFailed and a fresh rebuild.
    for attempt in 0..MAX_UPLOAD_ATTEMPTS {
        let existing = store
            .head(key)
            .map_err(|e| fault(format!("HEAD `{key}` failed: {e}")))?;

        let (_staged, local_copy) = download_catalog_to_temp(&cleaned, build_opts.bypass_edge)?;
        let mut opts = build_opts.clone();
        opts.local_catalog_copy = Some(local_copy);
        let index = build_index(&opts)?;
        let gz_bytes = encode_index_gz(&index, opts.policy.max_index_gz_bytes)?;
        let sha256 = sha256_hex(&gz_bytes);
        let datasets = index.datasets.len();
        let filters = index.filters.len();

        if !force
            && let Some(head) = &existing
            && head.sha256.as_deref() == Some(sha256.as_str())
            && cache_control_ok(head.cache_control.as_deref())
        {
            write_out_file(out, &gz_bytes)?;
            return Ok(PublishOutcome {
                status: "unchanged",
                key: key.to_string(),
                datasets,
                filters,
                bytes: gz_bytes.len() as u64,
                sha256,
                etag: Some(head.etag.0.clone()),
            });
        }

        let cond = match &existing {
            Some(head) => PutCondition::IfMatch(head.etag.clone()),
            None => PutCondition::IfAbsent,
        };
        match store.put_typed(
            key,
            &gz_bytes,
            cond,
            Some(CACHE_CONTROL),
            Some(CONTENT_TYPE),
        ) {
            Ok(etag) => {
                write_out_file(out, &gz_bytes)?;
                return Ok(PublishOutcome {
                    status: "uploaded",
                    key: key.to_string(),
                    datasets,
                    filters,
                    bytes: gz_bytes.len() as u64,
                    sha256,
                    etag: Some(etag.0),
                });
            }
            Err(StoreError::PreconditionFailed) if attempt + 1 < MAX_UPLOAD_ATTEMPTS => continue,
            Err(StoreError::Throttled) if attempt + 1 < MAX_UPLOAD_ATTEMPTS => {
                std::thread::sleep(std::time::Duration::from_millis(
                    50 * u64::from(attempt + 1),
                ));
                continue;
            }
            Err(e) => return Err(fault(format!("PUT `{key}` failed: {e}"))),
        }
    }

    Err(fault(format!(
        "PUT `{key}` failed after {MAX_UPLOAD_ATTEMPTS} attempts"
    )))
}

/// Build and conditionally upload `key` from `catalog_key` in `store`, guarding
/// against concurrent publishes advancing the catalogue between read and write.
///
/// Inside each attempt, reads `HEAD(key)` first before reading `catalog_key`
/// and building so any concurrent index upload during the build fails the
/// conditional `IfMatch` / `IfAbsent` PUT with `PreconditionFailed`, triggering
/// a full rebuild from fresh readable copies. Also re-checks `catalog_key`'s
/// ETag after building. If a concurrent newer publish keeps advancing the
/// catalogue past [`MAX_UPLOAD_ATTEMPTS`], returns `status: "superseded"` rather
/// than overwriting a newer snapshot's index with stale bytes.
pub fn publish_index_for_catalog(
    build_opts: &BuildOptions,
    store: &dyn ObjectStore,
    catalog_key: &str,
    key: &str,
    force: bool,
) -> Result<PublishOutcome> {
    publish_index_from_store_catalog(build_opts, store, catalog_key, key, None, force)
}

fn publish_index_from_store_catalog(
    build_opts: &BuildOptions,
    store: &dyn ObjectStore,
    catalog_key: &str,
    key: &str,
    out: Option<&Path>,
    force: bool,
) -> Result<PublishOutcome> {
    validate_object_key("key", key)?;
    require_http_catalog_url(&build_opts.catalog)?;

    struct Built {
        cat_etag: ETag,
        gz_bytes: Vec<u8>,
        sha256: String,
        datasets: usize,
        filters: usize,
    }

    let mut built: Option<Built> = None;
    let mut last_superseded = false;

    for attempt in 0..MAX_UPLOAD_ATTEMPTS {
        // Read the target index's ETag BEFORE reading the catalogue or Parquet copies
        // so any index uploaded concurrently while we build causes our conditional PUT
        // to fail with PreconditionFailed instead of overwriting the newer index.
        let existing = store
            .head(key)
            .map_err(|e| fault(format!("HEAD `{key}` failed: {e}")))?;

        let current_cat_etag = store
            .etag(catalog_key)
            .map_err(|e| fault(format!("read version of `{catalog_key}`: {e}")))?
            .ok_or_else(|| {
                fault(format!(
                    "`{catalog_key}` was not found after publish for reference index"
                ))
            })?;

        if built
            .as_ref()
            .is_none_or(|b| b.cat_etag != current_cat_etag)
        {
            let (cat_bytes, cat_etag) = store
                .get(catalog_key)
                .map_err(|e| fault(format!("read `{catalog_key}` for reference index: {e}")))?
                .ok_or_else(|| {
                    fault(format!(
                        "`{catalog_key}` was not found after publish for reference index"
                    ))
                })?;
            let staged = StagedDir::new()?;
            let local_copy = staged.0.join("reference-index-catalog.ducklake");
            fs::write(&local_copy, &cat_bytes)
                .map_err(|e| fault(format!("stage catalogue for reference index: {e}")))?;
            let mut opts = build_opts.clone();
            opts.local_catalog_copy = Some(local_copy);
            let index = build_index(&opts)?;
            let gz_bytes = encode_index_gz(&index, opts.policy.max_index_gz_bytes)?;
            let sha256 = sha256_hex(&gz_bytes);
            built = Some(Built {
                cat_etag,
                gz_bytes,
                sha256,
                datasets: index.datasets.len(),
                filters: index.filters.len(),
            });
        }
        let b = built.as_ref().expect("built above");

        // Re-check catalogue freshness after building (building reads Parquet copies over HTTP).
        let fresh_etag = store
            .etag(catalog_key)
            .map_err(|e| fault(format!("re-check version of `{catalog_key}`: {e}")))?;
        if fresh_etag.as_ref() != Some(&b.cat_etag) {
            last_superseded = true;
            continue;
        }
        last_superseded = false;

        if !force
            && let Some(head) = &existing
            && head.sha256.as_deref() == Some(b.sha256.as_str())
            && cache_control_ok(head.cache_control.as_deref())
        {
            write_out_file(out, &b.gz_bytes)?;
            return Ok(PublishOutcome {
                status: "unchanged",
                key: key.to_string(),
                datasets: b.datasets,
                filters: b.filters,
                bytes: b.gz_bytes.len() as u64,
                sha256: b.sha256.clone(),
                etag: Some(head.etag.0.clone()),
            });
        }

        let cond = match &existing {
            Some(head) => PutCondition::IfMatch(head.etag.clone()),
            None => PutCondition::IfAbsent,
        };
        match store.put_typed(
            key,
            &b.gz_bytes,
            cond,
            Some(CACHE_CONTROL),
            Some(CONTENT_TYPE),
        ) {
            Ok(etag) => {
                write_out_file(out, &b.gz_bytes)?;
                return Ok(PublishOutcome {
                    status: "uploaded",
                    key: key.to_string(),
                    datasets: b.datasets,
                    filters: b.filters,
                    bytes: b.gz_bytes.len() as u64,
                    sha256: b.sha256.clone(),
                    etag: Some(etag.0),
                });
            }
            Err(StoreError::PreconditionFailed) if attempt + 1 < MAX_UPLOAD_ATTEMPTS => {
                // Another publisher wrote `key` during our build; discard `built` so the
                // retry re-reads any readable copies that landed in the meantime.
                built = None;
                continue;
            }
            Err(StoreError::Throttled) if attempt + 1 < MAX_UPLOAD_ATTEMPTS => {
                // Discard `built` on throttle too so a retry never pairs a stale build
                // with a newer `HEAD(key)` ETag written while we backed off.
                built = None;
                std::thread::sleep(std::time::Duration::from_millis(
                    50 * u64::from(attempt + 1),
                ));
                continue;
            }
            Err(e) => return Err(fault(format!("PUT `{key}` failed: {e}"))),
        }
    }

    if last_superseded && let Some(b) = built {
        write_out_file(out, &b.gz_bytes)?;
        return Ok(PublishOutcome {
            status: "superseded",
            key: key.to_string(),
            datasets: b.datasets,
            filters: b.filters,
            bytes: b.gz_bytes.len() as u64,
            sha256: b.sha256,
            etag: None,
        });
    }
    Err(fault(format!(
        "PUT `{key}` failed after {MAX_UPLOAD_ATTEMPTS} attempts"
    )))
}

// --------------------------------------------------------------------- Verification

/// Compare a served or local [`ReferenceIndex`] against what `catalog` currently holds.
/// Returns a list of disagreement descriptions (empty means the index matches).
pub fn verify_index_against_catalogue(
    served: &ReferenceIndex,
    opts: &BuildOptions,
) -> Result<Vec<String>> {
    validate_index(served)?;
    let expected = build_index(&BuildOptions {
        generated_at: Some(served.generated_at.clone()),
        verbose: false,
        ..opts.clone()
    })?;

    let mut problems = Vec::new();
    if served.catalog_url != expected.catalog_url {
        problems.push(format!(
            "catalog_url differs: index declares {:?}, expected {:?}",
            served.catalog_url, expected.catalog_url
        ));
    }

    let got_by_id: BTreeMap<&str, &ReferenceDataset> =
        served.datasets.iter().map(|d| (d.id.as_str(), d)).collect();
    let want_by_id: BTreeMap<&str, &ReferenceDataset> = expected
        .datasets
        .iter()
        .map(|d| (d.id.as_str(), d))
        .collect();

    let missing: Vec<&str> = want_by_id
        .keys()
        .copied()
        .filter(|id| !got_by_id.contains_key(id))
        .collect();
    let extra: Vec<&str> = got_by_id
        .keys()
        .copied()
        .filter(|id| !want_by_id.contains_key(id))
        .collect();
    if !missing.is_empty() {
        problems.push(format!("missing dataset(s): {}", missing.join(", ")));
    }
    if !extra.is_empty() {
        problems.push(format!("unexpected dataset(s): {}", extra.join(", ")));
    }

    for (ds_id, want) in &want_by_id {
        let Some(got) = got_by_id.get(ds_id) else {
            continue;
        };
        let checks: &[(&str, bool)] = &[
            ("table_name", got.table_name == want.table_name),
            ("title", got.title == want.title),
            ("description", got.description == want.description),
            ("homepage", got.homepage == want.homepage),
            ("url", got.url == want.url),
            ("sha256", got.sha256 == want.sha256),
            ("download_bytes", got.download_bytes == want.download_bytes),
            ("row_count", got.row_count == want.row_count),
            ("licence_spdx", got.licence_spdx == want.licence_spdx),
            ("licence_title", got.licence_title == want.licence_title),
            ("attribution", got.attribution == want.attribution),
            ("has_geometry", got.has_geometry == want.has_geometry),
            ("bundled", got.bundled == want.bundled),
            ("keys", got.keys == want.keys),
            (
                "enrichment_columns",
                got.enrichment_columns == want.enrichment_columns,
            ),
        ];
        for (field_name, eq) in checks {
            if !eq {
                problems.push(format!("{ds_id}.{field_name} differs from the catalogue"));
            }
        }
    }

    let all_filter_ids: BTreeSet<&str> = expected
        .filters
        .keys()
        .chain(served.filters.keys())
        .map(String::as_str)
        .collect();
    for fid in all_filter_ids {
        match (served.filters.get(fid), expected.filters.get(fid)) {
            (None, Some(_)) => problems.push(format!("missing filter {fid}")),
            (Some(_), None) => problems.push(format!("unexpected filter {fid}")),
            (Some(got), Some(want)) if got != want => {
                problems.push(format!("filter {fid} differs from the catalogue"));
            }
            _ => {}
        }
    }

    Ok(problems)
}

// --------------------------------------------------------------------- CLI command handlers

pub fn run_build(
    catalog: &str,
    out: &Path,
    config: Option<&Path>,
    bypass_edge: bool,
    generated_at: Option<String>,
    quiet: bool,
    stdout: &mut impl std::io::Write,
) -> Result<()> {
    let policy = match config {
        Some(p) => ReferenceIndexPolicy::from_path(p)?,
        None => ReferenceIndexPolicy::default(),
    };
    let opts = BuildOptions {
        catalog: catalog.to_string(),
        local_catalog_copy: None,
        policy,
        bypass_edge,
        generated_at,
        verbose: !quiet,
    };
    let index = build_index(&opts)?;
    let gz_bytes = encode_index_gz(&index, opts.policy.max_index_gz_bytes)?;
    if let Some(parent) = out.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| fault(format!("cannot create {}: {e}", parent.display())))?;
    }
    fs::write(out, &gz_bytes).map_err(|e| fault(format!("cannot write {}: {e}", out.display())))?;
    let sha = sha256_hex(&gz_bytes);
    writeln!(
        stdout,
        "wrote {}: {} datasets, {} filters, {} gzip bytes, sha256:{sha}",
        out.display(),
        index.datasets.len(),
        index.filters.len(),
        gz_bytes.len()
    )?;
    Ok(())
}

fn format_publish_outcome(outcome: &PublishOutcome, target: &str) -> String {
    match outcome.status {
        "dry_run" => format!(
            "reference-index: dry-run: {} datasets, {} filters, {} gzip bytes, sha256:{}",
            outcome.datasets, outcome.filters, outcome.bytes, outcome.sha256
        ),
        "unchanged" => format!(
            "reference-index: unchanged at {target}: {} datasets, {} filters, {} gzip bytes, sha256:{} (etag {})",
            outcome.datasets,
            outcome.filters,
            outcome.bytes,
            outcome.sha256,
            outcome.etag.as_deref().unwrap_or("(none)")
        ),
        "superseded" => format!(
            "reference-index: superseded at {target}: catalogue advanced during upload ({} datasets, {} filters, {} gzip bytes, sha256:{})",
            outcome.datasets, outcome.filters, outcome.bytes, outcome.sha256
        ),
        _ => format!(
            "reference-index: uploaded {target}: {} datasets, {} filters, {} gzip bytes, sha256:{} (etag {}, cache-control: {CACHE_CONTROL})",
            outcome.datasets,
            outcome.filters,
            outcome.bytes,
            outcome.sha256,
            outcome.etag.as_deref().unwrap_or("(none)")
        ),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI publish command passes the flags parsed by clap"
)]
pub fn run_publish(
    catalog: &str,
    bucket: Option<&str>,
    key: Option<&str>,
    credential_env: Option<&str>,
    config: Option<&Path>,
    no_bypass_edge: bool,
    out: Option<&Path>,
    dry_run: bool,
    force: bool,
    generated_at: Option<String>,
    quiet: bool,
    stdout: &mut impl std::io::Write,
) -> Result<()> {
    let policy = match config {
        Some(p) => ReferenceIndexPolicy::from_path(p)?,
        None => ReferenceIndexPolicy::default(),
    };
    let resolved_key = match key {
        Some(k) => {
            validate_object_key("key", k)?;
            k.to_string()
        }
        None => default_key_for_catalog(catalog)?,
    };
    // Validate publishability and credentials up front before spending time indexing Parquet files.
    let store = if dry_run {
        None
    } else {
        require_http_catalog_url(catalog)?;
        let bucket = bucket.ok_or_else(|| fault("--bucket is required unless --dry-run is set"))?;
        let spec = credential_env
            .ok_or_else(|| fault("--credential-env is required unless --dry-run is set"))?;
        let built = super::rebase::store_from_env(bucket, spec, &|name| std::env::var(name).ok())
            .map_err(fault)?;
        Some((bucket.to_string(), built))
    };

    let opts = BuildOptions {
        catalog: catalog.to_string(),
        local_catalog_copy: None,
        policy,
        bypass_edge: !no_bypass_edge,
        generated_at,
        verbose: !quiet,
    };
    let outcome = publish_index(
        &opts,
        store.as_ref().map(|(_, s)| s as &dyn ObjectStore),
        &resolved_key,
        out,
        dry_run,
        force,
    )?;

    let target = match &store {
        Some((b, _)) => format!("{b}/{}", outcome.key),
        None => outcome.key.clone(),
    };
    writeln!(stdout, "{}", format_publish_outcome(&outcome, &target))?;
    Ok(())
}

pub fn run_verify(
    catalog: &str,
    url: Option<&str>,
    file: Option<&Path>,
    config: Option<&Path>,
    bypass_edge: bool,
    stdout: &mut impl std::io::Write,
) -> Result<()> {
    let policy = match config {
        Some(p) => ReferenceIndexPolicy::from_path(p)?,
        None => ReferenceIndexPolicy::default(),
    };
    let (source, raw_bytes) = match (file, url) {
        (Some(path), None) => {
            let bytes = fs::read(path)
                .map_err(|e| fault(format!("cannot read {}: {e}", path.display())))?;
            if bytes.len() > policy.max_index_gz_bytes {
                return Err(validation_err(format!(
                    "{}: {} gzip bytes exceeds budget {}",
                    path.display(),
                    bytes.len(),
                    policy.max_index_gz_bytes
                )));
            }
            (path.display().to_string(), bytes)
        }
        (None, Some(u)) => {
            if !is_http_url(u) {
                return Err(fault(format!("--url ({u:?}) must be an http(s) URL")));
            }
            match fetch_public_bytes(u, bypass_edge, policy.max_index_gz_bytes)
                .map_err(|e| fault(format!("GET {u} failed: {e}")))?
            {
                Ok(bytes) => (u.to_string(), bytes),
                Err(at_least) => {
                    return Err(validation_err(format!(
                        "{u}: at least {at_least} gzip bytes exceeds budget {}",
                        policy.max_index_gz_bytes
                    )));
                }
            }
        }
        _ => {
            return Err(fault("pass either --url or --file to verify"));
        }
    };

    let served = decode_index_gz(&raw_bytes)?;
    let opts = BuildOptions {
        catalog: catalog.to_string(),
        local_catalog_copy: None,
        policy,
        bypass_edge,
        generated_at: None,
        verbose: false,
    };
    let problems = verify_index_against_catalogue(&served, &opts)?;
    if !problems.is_empty() {
        let mut msg = format!(
            "verify: FAILED: {} disagreement(s) in {source}:",
            problems.len()
        );
        for p in &problems {
            msg.push_str(&format!("\n  - {p}"));
        }
        return Err(verify_err(msg));
    }
    writeln!(
        stdout,
        "verify: ok: {source} matches {catalog} ({} datasets, {} filters, {} gzip bytes)",
        served.datasets.len(),
        served.filters.len(),
        raw_bytes.len()
    )?;
    Ok(())
}

// --------------------------------------------------------------------- Tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lake::commit::{TableInput, commit};
    use crate::lake::meta::table_descriptor;
    use crate::lake::store::DirStore;
    use crate::lake::test_server::TestServer;
    use serde_json::json;
    use tempfile::TempDir;

    fn make_parquet(path: &Path, sql_select: &str) -> Vec<u8> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let lit = sql_string_literal(&path.display().to_string());
        conn.execute_batch(&format!("COPY ({sql_select}) TO {lit} (FORMAT PARQUET);"))
            .unwrap();
        fs::read(path).unwrap()
    }

    struct ScratchLake {
        _dir: TempDir,
        root: PathBuf,
        server: TestServer,
    }

    impl ScratchLake {
        fn new() -> Self {
            let dir = TempDir::new().unwrap();
            let root = dir.path().to_path_buf();
            fs::create_dir_all(root.join("catalog")).unwrap();
            fs::create_dir_all(root.join("lake")).unwrap();
            fs::create_dir_all(root.join("runs")).unwrap();
            let server = TestServer::serve(&root);
            Self {
                _dir: dir,
                root,
                server,
            }
        }

        fn catalog_path(&self) -> PathBuf {
            self.root.join("catalog/open.ducklake")
        }

        fn catalog_url(&self) -> String {
            self.server.url("catalog/open.ducklake")
        }

        fn publish_table(
            &self,
            table_name: &str,
            rel_key: &str,
            sql_select: &str,
            descriptor: Value,
            run_id: &str,
        ) -> (String, usize) {
            let parquet_path = self.root.join(rel_key);
            let bytes = make_parquet(&parquet_path, sql_select);
            let sha = sha256_hex(&bytes);
            let len = bytes.len();

            // Describe columns from parquet.
            let conn = crate::scratch_duckdb::open_in_memory().unwrap();
            let mut stmt = conn
                .prepare(&format!(
                    "DESCRIBE SELECT * FROM read_parquet({})",
                    sql_string_literal(&parquet_path.display().to_string())
                ))
                .unwrap();
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap();

            let mut desc = descriptor;
            desc["resources"][0]["path"] = Value::String(self.server.url(rel_key));
            let td = table_descriptor(table_name, &desc, &cols).unwrap();
            let key = td.key.clone();

            let run_log_key = format!("runs/{run_id}.json");
            let run_log_url = self.server.url(&run_log_key);
            let run_log = json!({
                "steps": [{
                    "report": {
                        "run_log": run_log_key,
                        "uploaded": [{
                            "key": rel_key,
                            "bytes": len as u64,
                            "sha256": sha,
                        }],
                        "unchanged": [],
                        "superseded": []
                    }
                }]
            });
            fs::write(
                self.root.join(&run_log_key),
                serde_json::to_vec(&run_log).unwrap(),
            )
            .unwrap();

            let data_path = format!("{}/lake/", self.root.display());
            let commit_info = json!({
                "tables": [{"table": table_name}],
                "run_log": run_log_url,
                "copies": [{
                    "url": self.server.url(rel_key),
                    "bytes": len as u64,
                    "sha256": sha,
                }]
            });
            commit(
                &self.catalog_path(),
                &data_path,
                &data_path,
                None,
                &[TableInput {
                    table: table_name.to_string(),
                    parquet: parquet_path,
                    key,
                    descriptor: td,
                    replace_on_schema_change: false,
                    on_descriptor_change: Default::default(),
                }],
                &commit_info,
            )
            .unwrap();
            (sha, len)
        }
    }

    fn standard_lake() -> (ScratchLake, ReferenceIndexPolicy) {
        let lake = ScratchLake::new();
        lake.publish_table(
            "census.fips",
            "census/fips.parquet",
            "SELECT * FROM (VALUES ('06001', 'Alameda'), ('06037', 'Los Angeles'), ('36061', 'New York')) t(code, name)",
            json!({
                "name": "fips",
                "title": "US FIPS Codes",
                "description": "US county FIPS codes.",
                "homepage": "https://meridian.online/datasets/census/fips",
                "licenses": [{"name": "CC0-1.0", "title": "Public Domain"}],
                "resources": [{
                    "name": "fips",
                    "format": "parquet",
                    "schema": {
                        "primaryKey": ["code"],
                        "fields": [
                            {"name": "code", "type": "string", "x-finetype-label": "representation.identifier.numeric_code", "constraints": {"pattern": "^[0-9]{5}$"}},
                            {"name": "name", "type": "string"}
                        ]
                    }
                }]
            }),
            "run-fips",
        );
        lake.publish_table(
            "ons.postcodes_gb",
            "ons/postcodes_gb.parquet",
            "SELECT * FROM (VALUES ('SW1A 1AA', 'Westminster'), ('SW1A 2AA', 'Westminster'), ('EC1A 1BB', 'City')) t(postcode, district)",
            json!({
                "name": "postcodes_gb",
                "title": "GB Postcodes",
                "description": "Great Britain postcodes.",
                "licenses": [{"name": "OGL-UK-3.0", "title": "Open Government Licence v3.0", "x-attribution": "Contains OS data"}],
                "resources": [{
                    "name": "postcodes_gb",
                    "format": "parquet",
                    "schema": {
                        "primaryKey": ["postcode"],
                        "fields": [
                            {"name": "postcode", "type": "string", "x-finetype-label": "geography.address.postal_code"},
                            {"name": "district", "type": "string"}
                        ]
                    }
                }]
            }),
            "run-gb",
        );
        lake.publish_table(
            "abs.poa_2021",
            "abs/poa_2021.parquet",
            "SELECT * FROM (VALUES ('0800', 'Darwin'), ('2000', 'Sydney'), ('3000', 'Melbourne')) t(poa_code, label)",
            json!({
                "name": "poa_2021",
                "title": "Australian Postal Areas 2021",
                "licenses": [{"name": "CC-BY-4.0", "title": "CC BY 4.0"}],
                "resources": [{
                    "name": "poa_2021",
                    "format": "parquet",
                    "schema": {
                        "primaryKey": ["poa_code"],
                        "fields": [
                            {"name": "poa_code", "type": "string", "x-finetype-label": "geography.address.postal_code"},
                            {"name": "label", "type": "string"}
                        ]
                    }
                }]
            }),
            "run-poa",
        );
        lake.publish_table(
            "abs.seifa_poa_2021",
            "abs/seifa_poa_2021.parquet",
            "SELECT * FROM (VALUES ('2000', 1050)) t(poa_code, irsd)",
            json!({
                "name": "seifa_poa_2021",
                "title": "SEIFA 2021",
                "licenses": [{"name": "CC-BY-4.0", "title": "CC BY 4.0"}],
                "resources": [{
                    "name": "seifa_poa_2021",
                    "format": "parquet",
                    "schema": {
                        "primaryKey": ["poa_code"],
                        "fields": [
                            {"name": "poa_code", "type": "string", "x-finetype-label": "geography.address.postal_code"},
                            {"name": "irsd", "type": "integer"}
                        ]
                    }
                }]
            }),
            "run-seifa",
        );
        lake.publish_table(
            "naturalearth.countries_110m",
            "naturalearth/countries_110m.parquet",
            "SELECT * FROM (VALUES ('AUS', 'AU', 'Australia', 'POINT(0 0)'), ('GBR', 'GB', 'United Kingdom', 'POINT(1 1)'), ('XXX', '-99', 'None', 'POINT(2 2)')) t(iso_a3, iso_a2, name, geometry)",
            json!({
                "name": "countries_110m",
                "title": "Countries 1:110m",
                "licenses": [{"name": "CC0-1.0", "title": "Public Domain"}],
                "resources": [{
                    "name": "countries_110m",
                    "format": "parquet",
                    "schema": {
                        "primaryKey": ["iso_a3"],
                        "fields": [
                            {"name": "iso_a3", "type": "string", "x-finetype-label": "geography.location.country_code_alpha3"},
                            {"name": "iso_a2", "type": "string"},
                            {"name": "name", "type": "string"},
                            {"name": "geometry", "type": "geojson"}
                        ]
                    }
                }]
            }),
            "run-ne",
        );
        lake.publish_table(
            "library.edgar_lei",
            "library/edgar_lei.parquet",
            "SELECT * FROM (VALUES ('0000320193', 'HWUPKR0MPOU8FGXBT394')) t(cik, lei)",
            json!({
                "name": "edgar_lei",
                "title": "EDGAR-GLEIF Crosswalk",
                "licenses": [{"name": "CC0-1.0"}],
                "resources": [{
                    "name": "edgar_lei",
                    "format": "parquet",
                    "schema": {
                        "primaryKey": ["cik"],
                        "fields": [
                            {"name": "cik", "type": "string"},
                            {"name": "lei", "type": "string"}
                        ]
                    }
                }]
            }),
            "run-xwalk",
        );

        let policy: ReferenceIndexPolicy = serde_yaml::from_str(
            r#"
homepage_base: https://meridian.online/datasets
excluded_tables:
  - library.edgar_lei
bundled_tables:
  - naturalearth.countries_110m
shared_filters:
  au_poa_2021:
    canonical: { table: abs.poa_2021, column: poa_code }
    members:
      - { table: abs.poa_2021, column: poa_code }
      - { table: abs.seifa_poa_2021, column: poa_code }
tables:
  census.fips:
    keys:
      code:
        normalisation: fips_code
        name_hints: [fips, fips_code, county_fips]
  ons.postcodes_gb:
    keys:
      postcode:
        normalisation: gb_postcode
        prefix_rule: gb_sector
        name_hints: [postcode, uk_postcode]
  abs.poa_2021:
    keys:
      poa_code:
        normalisation: au_postcode4
        name_hints: [postcode, poa_code]
  abs.seifa_poa_2021:
    keys:
      poa_code:
        normalisation: au_postcode4
        name_hints: [postcode, poa_code]
  naturalearth.countries_110m:
    keys:
      iso_a3:
        finetype_labels:
          - geography.location.country_code_alpha3
          - geography.location.country_code
    extra_keys:
      - column: iso_a2
        data_type: string
        finetype_labels: [geography.location.country_code]
        pattern: "^[A-Z]{2}$"
        value_pattern: "^[A-Za-z]{2}$"
        normalisation: upper_trim
        name_hints: [iso_a2, iso2, country_code]
"#,
        )
        .unwrap();
        (lake, policy)
    }

    #[test]
    fn bloom_filter_matches_deterministic_sha256_double_hashing() {
        let (num_bits, num_hashes, bits_b64) = build_bloom(
            ["06001", "06037", "36061"],
            BLOOM_BITS_PER_KEY,
            BLOOM_HASHES,
        );
        assert_eq!(num_bits, 256);
        assert_eq!(num_hashes, 7);
        assert_eq!(bits_b64, "BAACBAGAAEIAIAAVAAAAABAAAAAIAAAAAICAKgBACAA=");
        let flt = KeyFilter::ExactBloom {
            num_bits,
            num_hashes,
            bits_b64: bits_b64.clone(),
        };
        assert!(bloom_contains(&flt, "06001").unwrap());
        assert!(bloom_contains(&flt, "06037").unwrap());
        assert!(bloom_contains(&flt, "36061").unwrap());
        assert!(!bloom_contains(&flt, "99999").unwrap());

        // Golden vectors matching ReferenceIndex v1 SHA-256 double-hashing (u128 mod num_bits).
        assert_eq!(
            build_bloom(["SW1A 1", "EC1A 1"], BLOOM_BITS_PER_KEY, BLOOM_HASHES),
            (
                256,
                7,
                "AgAAAAAAAAAAgCAIAAEEEEAAAAAAAAAAABAEQQAggAA=".to_string()
            )
        );
        let many_keys: Vec<String> = (0..40).map(|i| format!("K{i:04}")).collect();
        assert_eq!(
            build_bloom(
                many_keys.iter().map(String::as_str),
                BLOOM_BITS_PER_KEY,
                BLOOM_HASHES
            ),
            (
                400,
                7,
                "cOOaa4k35dppfVj2VC7IIlb8d6qt0qmZpZ//x0AcqNlZrVR8jvlHCjvUurSuvAaDFxM=".to_string()
            )
        );

        // Reversed insertion order produces bit-for-bit identical filter.
        let (_, _, rev_b64) = build_bloom(
            ["36061", "06001", "06037", "06001"],
            BLOOM_BITS_PER_KEY,
            BLOOM_HASHES,
        );
        assert_eq!(bits_b64, rev_b64);
    }

    #[test]
    fn canonicalise_and_prefix_rules_match_contract() {
        assert_eq!(
            canonicalise_key(NormalisationRule::GbPostcode, "sw1a1aa"),
            "SW1A 1AA"
        );
        assert_eq!(
            canonicalise_key(NormalisationRule::GbPostcode, "sw1a-1aa"),
            "SW1A 1AA"
        );
        assert_eq!(canonicalise_key(NormalisationRule::UsZip5, "2139"), "02139");
        assert_eq!(
            canonicalise_key(NormalisationRule::UsZip5, "2139-1234"),
            "02139"
        );
        assert_eq!(
            canonicalise_key(NormalisationRule::UsZip5, "21391234"),
            "02139"
        );
        assert_eq!(
            canonicalise_key(NormalisationRule::AuPostcode4, "800"),
            "0800"
        );
        assert_eq!(
            canonicalise_key(NormalisationRule::FipsCode, "6001"),
            "06001"
        );
        assert_eq!(canonicalise_key(NormalisationRule::FipsCode, "6"), "06");
        assert_eq!(
            canonicalise_key(NormalisationRule::FixedWidth4, "111"),
            "0111"
        );
        assert_eq!(
            canonicalise_key(NormalisationRule::CountryNameFold, " France "),
            "france"
        );
        assert_eq!(
            canonicalise_key(NormalisationRule::PlainTrim, " 0002-1200 "),
            "0002-1200"
        );
        assert_eq!(
            canonicalise_key(NormalisationRule::UpperTrim, " aus "),
            "AUS"
        );

        assert_eq!(
            extract_prefix(PrefixRule::GbSector, "SW1A 1AA").as_deref(),
            Some("SW1A 1")
        );
        assert_eq!(
            extract_prefix(PrefixRule::LeiLouMod97, "HWUPKR0MPOU8FGXBT394").as_deref(),
            Some("HWUP")
        );
        assert_eq!(
            extract_prefix(PrefixRule::NdcLabeler, "0002-1200-01").as_deref(),
            Some("0002")
        );
        assert_eq!(
            extract_prefix(PrefixRule::NdcLabeler, "00021200").as_deref(),
            Some("00021")
        );
    }

    #[test]
    fn build_and_encode_produce_deterministic_v1_index() {
        let (lake, policy) = standard_lake();
        let opts = BuildOptions {
            catalog: lake.catalog_url(),
            local_catalog_copy: None,
            policy,
            bypass_edge: true,
            generated_at: Some("2027-01-02T00:00:00Z".to_string()),
            verbose: false,
        };
        let idx1 = build_index(&opts).unwrap();
        let idx2 = build_index(&opts).unwrap();
        assert_eq!(idx1, idx2);

        let gz1 = encode_index_gz(&idx1, DEFAULT_MAX_INDEX_GZ_BYTES).unwrap();
        let gz2 = encode_index_gz(&idx2, DEFAULT_MAX_INDEX_GZ_BYTES).unwrap();
        assert_eq!(gz1, gz2, "gzip output must be byte-identical across runs");
        // Verify mtime=0 in gzip header (bytes 4..8).
        assert_eq!(&gz1[4..8], &[0, 0, 0, 0]);

        let decoded = decode_index_gz(&gz1).unwrap();
        assert_eq!(decoded, idx1);

        // Excluded table is omitted; remaining 5 are sorted ascending by id.
        let ids: Vec<&str> = idx1.datasets.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "abs/poa_2021",
                "abs/seifa_poa_2021",
                "census/fips",
                "naturalearth/countries_110m",
                "ons/postcodes_gb",
            ]
        );

        // Shared filter `au_poa_2021` built from canonical superset `abs.poa_2021` contains 0800.
        let au_flt = &idx1.filters["au_poa_2021"];
        assert!(bloom_contains(au_flt, "0800").unwrap());
        assert!(bloom_contains(au_flt, "2000").unwrap());
        let seifa = idx1
            .datasets
            .iter()
            .find(|d| d.id == "abs/seifa_poa_2021")
            .unwrap();
        assert_eq!(seifa.keys[0].filter_id, "au_poa_2021");

        // Prefix filter `ons_postcodes_gb__postcode` uses gb_sector.
        let gb_flt = &idx1.filters["ons_postcodes_gb__postcode"];
        assert!(matches!(
            gb_flt,
            KeyFilter::PrefixBloom {
                prefix_rule: PrefixRule::GbSector,
                ..
            }
        ));
        assert!(bloom_contains(gb_flt, "SW1A 1").unwrap());
        assert!(bloom_contains(gb_flt, "EC1A 1").unwrap());
        assert!(!bloom_contains(gb_flt, "EH1 1").unwrap());

        // Country table has both iso_a3 and iso_a2 keys, geometry flag, bundled flag,
        // and `-99` filtered out of iso_a2 by value_pattern.
        let ne = idx1
            .datasets
            .iter()
            .find(|d| d.id == "naturalearth/countries_110m")
            .unwrap();
        assert!(ne.bundled);
        assert!(ne.has_geometry);
        assert_eq!(ne.keys.len(), 2);
        assert_eq!(ne.keys[0].column, "iso_a3");
        assert_eq!(
            ne.keys[0].finetype_labels,
            vec![
                "geography.location.country_code_alpha3",
                "geography.location.country_code"
            ]
        );
        assert_eq!(ne.keys[1].column, "iso_a2");
        let a2_flt = &idx1.filters["naturalearth_countries_110m__iso_a2"];
        assert!(bloom_contains(a2_flt, "AU").unwrap());
        assert!(bloom_contains(a2_flt, "GB").unwrap());
        assert!(!bloom_contains(a2_flt, "-99").unwrap());

        // Verify passes when index matches catalogue, and catches drift when mutated.
        assert!(
            verify_index_against_catalogue(&decoded, &opts)
                .unwrap()
                .is_empty()
        );
        let mut drifted = decoded.clone();
        drifted.datasets[0].row_count = 999;
        let problems = verify_index_against_catalogue(&drifted, &opts).unwrap();
        assert!(
            problems.iter().any(|p| p.contains("row_count")),
            "{problems:?}"
        );
    }

    #[test]
    fn publish_idempotency_and_cache_control_check() {
        assert!(cache_control_ok(Some("public, max-age=60")));
        assert!(cache_control_ok(Some("public, max-age=30")));
        assert!(cache_control_ok(Some("PUBLIC, MAX-AGE=60")));
        assert!(cache_control_ok(Some("public, max-age=\"60\"")));
        assert!(!cache_control_ok(Some("public, max-age=300")));
        assert!(!cache_control_ok(Some(
            "public, max-age=60, s-maxage=86400"
        )));
        assert!(!cache_control_ok(Some("public, max-age=60, max-age=86400")));
        assert!(!cache_control_ok(Some("no-cache")));
        assert!(!cache_control_ok(None));

        let (lake, policy) = standard_lake();
        let store_dir = TempDir::new().unwrap();
        let store = DirStore::new(store_dir.path());
        let opts = BuildOptions {
            catalog: lake.catalog_url(),
            local_catalog_copy: None,
            policy,
            bypass_edge: true,
            generated_at: Some("2027-01-02T00:00:00Z".to_string()),
            verbose: false,
        };

        let first = publish_index(
            &opts,
            Some(&store),
            "catalog/reference-index.json.gz",
            None,
            false,
            false,
        )
        .unwrap();
        assert_eq!(first.status, "uploaded");

        let second_out = store_dir.path().join("unchanged.json.gz");
        let second = publish_index(
            &opts,
            Some(&store),
            "catalog/reference-index.json.gz",
            Some(&second_out),
            false,
            false,
        )
        .unwrap();
        assert_eq!(second.status, "unchanged");
        assert_eq!(second.key, "catalog/reference-index.json.gz");
        assert_eq!(second.datasets, first.datasets);
        assert_eq!(second.filters, first.filters);
        assert_eq!(second.bytes, first.bytes);
        assert_eq!(second.sha256, first.sha256);
        assert_eq!(second.etag, first.etag);
        assert_eq!(sha256_hex(&fs::read(&second_out).unwrap()), second.sha256);

        // An unwritable `--out` path propagates an error on the unchanged branch too.
        assert!(
            publish_index(
                &opts,
                Some(&store),
                "catalog/reference-index.json.gz",
                Some(store_dir.path()),
                false,
                false,
            )
            .is_err()
        );

        // If the stored object has a stale long Cache-Control (e.g. max-age=86400),
        // publish re-uploads even when SHA-256 matches.
        let (bytes, _) = store
            .get("catalog/reference-index.json.gz")
            .unwrap()
            .unwrap();
        store
            .put(
                "catalog/reference-index.json.gz",
                &bytes,
                PutCondition::Any,
                Some("public, max-age=86400"),
            )
            .unwrap();
        let repaired = publish_index(
            &opts,
            Some(&store),
            "catalog/reference-index.json.gz",
            None,
            false,
            false,
        )
        .unwrap();
        assert_eq!(repaired.status, "uploaded");

        // --force uploads even when unchanged.
        let forced = publish_index(
            &opts,
            Some(&store),
            "catalog/reference-index.json.gz",
            None,
            false,
            true,
        )
        .unwrap();
        assert_eq!(forced.status, "uploaded");
    }

    #[test]
    fn exact_bloom_cap_and_size_budget_are_enforced() {
        let (lake, mut policy) = standard_lake();
        policy.exact_bloom_max_keys = 2;
        let opts = BuildOptions {
            catalog: lake.catalog_url(),
            local_catalog_copy: None,
            policy,
            bypass_edge: false,
            generated_at: Some("2027-01-02T00:00:00Z".to_string()),
            verbose: false,
        };
        let err = build_index(&opts).unwrap_err();
        assert_eq!(err.exit_code(), 1, "{err}");
        assert!(err.to_string().contains("ExactBloom cap"), "{err}");

        let (lake2, policy2) = standard_lake();
        let idx = build_index(&BuildOptions {
            catalog: lake2.catalog_url(),
            local_catalog_copy: None,
            policy: policy2,
            bypass_edge: false,
            generated_at: Some("2027-01-02T00:00:00Z".to_string()),
            verbose: false,
        })
        .unwrap();
        let err = encode_index_gz(&idx, 10).unwrap_err();
        assert_eq!(err.exit_code(), 1, "{err}");
        assert!(err.to_string().contains("exceeds budget"), "{err}");
    }

    #[test]
    fn object_key_validation_refuses_unsafe_keys() {
        assert!(validate_object_key("key", "catalog/reference-index.json.gz").is_ok());
        assert!(validate_object_key("key", "reference-index.json.gz").is_ok());
        for bad in [
            "",
            "/catalog/index.json.gz",
            "catalog/",
            "catalog//index.json.gz",
            "../index.json.gz",
            "catalog/./index.json.gz",
            "catalog\\index.json.gz",
            "https://example.invalid/a",
        ] {
            assert!(
                validate_object_key("key", bad).is_err(),
                "expected refusal for {bad:?}"
            );
        }
    }

    #[test]
    fn shared_filter_non_canonical_before_canonical_uses_canonical_policy() {
        let lake = ScratchLake::new();
        // `aaa.secondary` sorts alphabetically BEFORE `zzz.primary`.
        lake.publish_table(
            "aaa.secondary",
            "aaa/secondary.parquet",
            "SELECT * FROM (VALUES ('SW1A 1AA', 'AU', 1)) t(postcode, iso2, v)",
            json!({
                "name": "secondary",
                "title": "Secondary",
                "licenses": [{"name": "CC0-1.0"}],
                "resources": [{
                    "name": "secondary",
                    "format": "parquet",
                    "schema": {
                        "primaryKey": ["postcode"],
                        "fields": [
                            {"name": "postcode", "type": "string"},
                            {"name": "iso2", "type": "string"},
                            {"name": "v", "type": "integer"}
                        ]
                    }
                }]
            }),
            "run-sec",
        );
        lake.publish_table(
            "zzz.primary",
            "zzz/primary.parquet",
            "SELECT * FROM (VALUES ('SW1A 1AA', 'AU', 'A'), ('EC1A 1BB', 'GB', 'B'), ('M1 1AA', '-99', 'C')) t(postcode, iso2, label)",
            json!({
                "name": "primary",
                "title": "Primary",
                "licenses": [{"name": "CC0-1.0"}],
                "resources": [{
                    "name": "primary",
                    "format": "parquet",
                    "schema": {
                        "primaryKey": ["postcode"],
                        "fields": [
                            {"name": "postcode", "type": "string"},
                            {"name": "iso2", "type": "string"},
                            {"name": "label", "type": "string"}
                        ]
                    }
                }]
            }),
            "run-pri",
        );

        let policy: ReferenceIndexPolicy = serde_yaml::from_str(
            r#"
shared_filters:
  gb_postcodes:
    canonical: { table: zzz.primary, column: postcode }
    members:
      - { table: aaa.secondary, column: postcode }
      - { table: zzz.primary, column: postcode }
  iso2_codes:
    canonical: { table: zzz.primary, column: iso2 }
    members:
      - { table: aaa.secondary, column: iso2 }
      - { table: zzz.primary, column: iso2 }
tables:
  aaa.secondary:
    extra_keys:
      - column: iso2
  zzz.primary:
    keys:
      postcode:
        normalisation: gb_postcode
        prefix_rule: gb_sector
    extra_keys:
      - column: iso2
        value_pattern: "^[A-Za-z]{2}$"
"#,
        )
        .unwrap();

        let idx = build_index(&BuildOptions {
            catalog: lake.catalog_url(),
            local_catalog_copy: None,
            policy,
            bypass_edge: false,
            generated_at: Some("2027-01-02T00:00:00Z".to_string()),
            verbose: false,
        })
        .unwrap();

        // Prefix rule and normalisation from `zzz.primary` must win even though `aaa.secondary` was visited first.
        let gb_flt = &idx.filters["gb_postcodes"];
        assert!(matches!(
            gb_flt,
            KeyFilter::PrefixBloom {
                prefix_rule: PrefixRule::GbSector,
                ..
            }
        ));
        assert!(bloom_contains(gb_flt, "SW1A 1").unwrap());
        assert!(bloom_contains(gb_flt, "EC1A 1").unwrap());
        let sec = idx
            .datasets
            .iter()
            .find(|d| d.id == "aaa/secondary")
            .unwrap();
        assert_eq!(sec.keys[0].normalisation, NormalisationRule::GbPostcode);

        // `value_pattern` on `zzz.primary.iso2` filters out `-99`.
        let iso_flt = &idx.filters["iso2_codes"];
        assert!(bloom_contains(iso_flt, "AU").unwrap());
        assert!(bloom_contains(iso_flt, "GB").unwrap());
        assert!(!bloom_contains(iso_flt, "-99").unwrap());
    }

    #[test]
    fn shared_filter_without_canonical_unions_all_members_and_refuses_conflicts() {
        let lake = ScratchLake::new();
        lake.publish_table(
            "alpha.left",
            "alpha/left.parquet",
            "SELECT * FROM (VALUES ('06001', 'Alameda')) t(code, name)",
            json!({
                "name": "left",
                "title": "Left",
                "licenses": [{"name": "CC0-1.0"}],
                "resources": [{
                    "name": "left",
                    "format": "parquet",
                    "schema": {
                        "primaryKey": ["code"],
                        "fields": [
                            {"name": "code", "type": "string"},
                            {"name": "name", "type": "string"}
                        ]
                    }
                }]
            }),
            "run-left",
        );
        lake.publish_table(
            "beta.right",
            "beta/right.parquet",
            "SELECT * FROM (VALUES ('36061', 'New York')) t(code, name)",
            json!({
                "name": "right",
                "title": "Right",
                "licenses": [{"name": "CC0-1.0"}],
                "resources": [{
                    "name": "right",
                    "format": "parquet",
                    "schema": {
                        "primaryKey": ["code"],
                        "fields": [
                            {"name": "code", "type": "string"},
                            {"name": "name", "type": "string"}
                        ]
                    }
                }]
            }),
            "run-right",
        );

        let policy: ReferenceIndexPolicy = serde_yaml::from_str(
            r#"
shared_filters:
  shared_fips:
    members:
      - { table: alpha.left, column: code }
      - { table: beta.right, column: code }
"#,
        )
        .unwrap();

        let idx = build_index(&BuildOptions {
            catalog: lake.catalog_url(),
            local_catalog_copy: None,
            policy,
            bypass_edge: false,
            generated_at: Some("2027-01-02T00:00:00Z".to_string()),
            verbose: false,
        })
        .unwrap();

        let flt = &idx.filters["shared_fips"];
        assert!(bloom_contains(flt, "06001").unwrap());
        assert!(bloom_contains(flt, "36061").unwrap());
        assert!(!bloom_contains(flt, "99999").unwrap());

        // Conflicting normalisation across members of the same shared filter is refused.
        let bad_norm: ReferenceIndexPolicy = serde_yaml::from_str(
            r#"
shared_filters:
  shared_fips:
    members:
      - { table: alpha.left, column: code }
      - { table: beta.right, column: code }
tables:
  alpha.left:
    keys: { code: { normalisation: fips_code } }
  beta.right:
    keys: { code: { normalisation: us_zip5 } }
"#,
        )
        .unwrap();
        assert!(
            bad_norm
                .validate()
                .unwrap_err()
                .to_string()
                .contains("conflicting normalisation")
        );

        // Conflicting prefix_rule across members of the same shared filter is refused.
        let bad_prefix: ReferenceIndexPolicy = serde_yaml::from_str(
            r#"
shared_filters:
  shared_fips:
    members:
      - { table: alpha.left, column: code }
      - { table: beta.right, column: code }
tables:
  alpha.left:
    keys: { code: { prefix_rule: gb_sector } }
  beta.right:
    keys: { code: { prefix_rule: ndc_labeler } }
"#,
        )
        .unwrap();
        assert!(
            bad_prefix
                .validate()
                .unwrap_err()
                .to_string()
                .contains("conflicting prefix_rule")
        );

        // Combining prefix_rule on one shared-filter member with value_pattern on
        // another member is refused; exact-bloom shared filter with value_pattern is allowed.
        let bad_cross: ReferenceIndexPolicy = serde_yaml::from_str(
            r#"
shared_filters:
  shared_fips:
    members:
      - { table: alpha.left, column: code }
      - { table: beta.right, column: code }
tables:
  alpha.left:
    keys: { code: { prefix_rule: gb_sector } }
  beta.right:
    extra_keys:
      - { column: code, value_pattern: "^[A-Z]+$" }
"#,
        )
        .unwrap();
        assert!(
            bad_cross
                .validate()
                .unwrap_err()
                .to_string()
                .contains("cannot combine prefix_rule")
        );
        let ok_exact_vp: ReferenceIndexPolicy = serde_yaml::from_str(
            r#"
shared_filters:
  shared_fips:
    members:
      - { table: alpha.left, column: code }
      - { table: beta.right, column: code }
tables:
  beta.right:
    extra_keys:
      - { column: code, value_pattern: "^[0-9]+$" }
"#,
        )
        .unwrap();
        assert!(ok_exact_vp.validate().is_ok());
        let ok_prefix_no_vp: ReferenceIndexPolicy = serde_yaml::from_str(
            r#"
shared_filters:
  shared_fips:
    members:
      - { table: alpha.left, column: code }
      - { table: beta.right, column: code }
tables:
  alpha.left:
    keys: { code: { prefix_rule: gb_sector } }
"#,
        )
        .unwrap();
        assert!(ok_prefix_no_vp.validate().is_ok());
    }

    #[test]
    fn keyless_tables_are_skipped_by_default_and_indexed_via_extra_keys() {
        let lake = ScratchLake::new();
        lake.publish_table(
            "census.fips",
            "census/fips.parquet",
            "SELECT * FROM (VALUES ('06001', 'Alameda')) t(code, name)",
            json!({
                "name": "fips",
                "title": "FIPS",
                "licenses": [{"name": "CC0-1.0"}],
                "resources": [{
                    "name": "fips",
                    "format": "parquet",
                    "schema": {
                        "primaryKey": ["code"],
                        "fields": [
                            {"name": "code", "type": "string"},
                            {"name": "name", "type": "string"}
                        ]
                    }
                }]
            }),
            "run-fips",
        );
        lake.publish_table(
            "aux.keyless",
            "aux/keyless.parquet",
            "SELECT * FROM (VALUES ('AU', 'Australia')) t(code, label)",
            json!({
                "name": "keyless",
                "title": "Keyless Table",
                "licenses": [{"name": "CC0-1.0"}],
                "resources": [{
                    "name": "keyless",
                    "format": "parquet",
                    "schema": {
                        "fields": [
                            {"name": "code", "type": "string"},
                            {"name": "label", "type": "string"}
                        ]
                    }
                }]
            }),
            "run-keyless",
        );

        // Default config skips the keyless table cleanly and indexes `census.fips`.
        let idx_default = build_index(&BuildOptions {
            catalog: lake.catalog_url(),
            local_catalog_copy: None,
            policy: ReferenceIndexPolicy::default(),
            bypass_edge: false,
            generated_at: Some("2027-01-02T00:00:00Z".to_string()),
            verbose: false,
        })
        .unwrap();
        let ids: Vec<&str> = idx_default.datasets.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec!["census/fips"]);

        // Opting the keyless table in via `extra_keys` indexes it.
        let policy: ReferenceIndexPolicy = serde_yaml::from_str(
            r#"
tables:
  aux.keyless:
    extra_keys:
      - column: code
        normalisation: upper_trim
"#,
        )
        .unwrap();
        let idx_extra = build_index(&BuildOptions {
            catalog: lake.catalog_url(),
            local_catalog_copy: None,
            policy,
            bypass_edge: false,
            generated_at: Some("2027-01-02T00:00:00Z".to_string()),
            verbose: false,
        })
        .unwrap();
        let ids_extra: Vec<&str> = idx_extra.datasets.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids_extra, vec!["aux/keyless", "census/fips"]);
        assert!(bloom_contains(&idx_extra.filters["aux_keyless__code"], "AU").unwrap());
    }

    #[test]
    fn publish_for_catalog_retries_precondition_and_rebuilds_when_catalog_moves() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let lake = ScratchLake::new();
        lake.publish_table(
            "census.fips",
            "census/fips.parquet",
            "SELECT * FROM (VALUES ('06001', 'Alameda')) t(code, name)",
            json!({
                "name": "fips",
                "title": "FIPS",
                "licenses": [{"name": "CC0-1.0"}],
                "resources": [{
                    "name": "fips",
                    "format": "parquet",
                    "schema": {
                        "primaryKey": ["code"],
                        "fields": [
                            {"name": "code", "type": "string"},
                            {"name": "name", "type": "string"}
                        ]
                    }
                }]
            }),
            "run-1",
        );

        let store_dir = TempDir::new().unwrap();
        let inner = DirStore::new(store_dir.path());
        let cat_v1 = fs::read(lake.catalog_path()).unwrap();
        inner
            .put("catalog/open.ducklake", &cat_v1, PutCondition::Any, None)
            .unwrap();

        // Publish a second table into the scratch lake to obtain a distinct newer catalogue v2.
        lake.publish_table(
            "census.extra",
            "census/extra.parquet",
            "SELECT * FROM (VALUES ('99001', 'Extra')) t(code, name)",
            json!({
                "name": "extra",
                "title": "Extra",
                "licenses": [{"name": "CC0-1.0"}],
                "resources": [{
                    "name": "extra",
                    "format": "parquet",
                    "schema": {
                        "primaryKey": ["code"],
                        "fields": [
                            {"name": "code", "type": "string"},
                            {"name": "name", "type": "string"}
                        ]
                    }
                }]
            }),
            "run-2",
        );
        let cat_v2 = fs::read(lake.catalog_path()).unwrap();

        // Wrapper store:
        // - After the 1st `get("catalog/open.ducklake")`, swaps the catalogue in `inner` to v2,
        //   so the post-build freshness check detects that the catalogue moved and rebuilds!
        // - On the 1st `put_typed` of the reference index, simulates a racing writer (writes
        //   an older dummy object and returns PreconditionFailed), so the retry re-reads HEAD
        //   with IfMatch(new_etag) and succeeds.
        struct RacingStore {
            inner: DirStore,
            cat_v2: Vec<u8>,
            cat_gets: AtomicUsize,
            index_puts: AtomicUsize,
        }

        impl ObjectStore for RacingStore {
            fn get(&self, key: &str) -> std::result::Result<Option<(Vec<u8>, ETag)>, StoreError> {
                let res = self.inner.get(key)?;
                if key == "catalog/open.ducklake"
                    && self.cat_gets.fetch_add(1, Ordering::SeqCst) == 0
                {
                    self.inner.put(
                        "catalog/open.ducklake",
                        &self.cat_v2,
                        PutCondition::Any,
                        None,
                    )?;
                }
                Ok(res)
            }

            fn head(
                &self,
                key: &str,
            ) -> std::result::Result<Option<super::super::store::ObjectHead>, StoreError>
            {
                self.inner.head(key)
            }

            fn put(
                &self,
                key: &str,
                bytes: &[u8],
                cond: PutCondition,
                cache_control: Option<&str>,
            ) -> std::result::Result<ETag, StoreError> {
                self.inner.put(key, bytes, cond, cache_control)
            }

            fn put_typed(
                &self,
                key: &str,
                bytes: &[u8],
                cond: PutCondition,
                cache_control: Option<&str>,
                content_type: Option<&str>,
            ) -> std::result::Result<ETag, StoreError> {
                if key == "catalog/reference-index.json.gz"
                    && self.index_puts.fetch_add(1, Ordering::SeqCst) == 0
                {
                    self.inner
                        .put(key, b"stale-racer", PutCondition::Any, None)?;
                    return Err(StoreError::PreconditionFailed);
                }
                self.inner
                    .put_typed(key, bytes, cond, cache_control, content_type)
            }

            fn put_file(
                &self,
                key: &str,
                path: &Path,
                cond: PutCondition,
                cache_control: Option<&str>,
            ) -> std::result::Result<ETag, StoreError> {
                self.inner.put_file(key, path, cond, cache_control)
            }
        }

        let racing = RacingStore {
            inner,
            cat_v2,
            cat_gets: AtomicUsize::new(0),
            index_puts: AtomicUsize::new(0),
        };
        let opts = BuildOptions {
            catalog: lake.catalog_url(),
            local_catalog_copy: None,
            policy: ReferenceIndexPolicy::default(),
            bypass_edge: false,
            generated_at: Some("2027-01-02T00:00:00Z".to_string()),
            verbose: false,
        };
        let outcome = publish_index_for_catalog(
            &opts,
            &racing,
            "catalog/open.ducklake",
            "catalog/reference-index.json.gz",
            false,
        )
        .unwrap();
        assert_eq!(outcome.status, "uploaded");
        assert_eq!(
            outcome.datasets, 2,
            "must rebuild from v2 catalogue instead of uploading stale v1 index"
        );
        assert_eq!(racing.cat_gets.load(Ordering::SeqCst), 3);
        assert_eq!(racing.index_puts.load(Ordering::SeqCst), 2);

        // Same freshness + `--out` sync guarantee via `publish_index` (CLI path).
        let out_file = store_dir.path().join("settled.json.gz");
        let racing_cli = RacingStore {
            inner: DirStore::new(store_dir.path().join("cli-store")),
            cat_v2: fs::read(lake.catalog_path()).unwrap(),
            cat_gets: AtomicUsize::new(0),
            index_puts: AtomicUsize::new(0),
        };
        racing_cli
            .inner
            .put("catalog/open.ducklake", &cat_v1, PutCondition::Any, None)
            .unwrap();
        let cli_outcome = publish_index(
            &opts,
            Some(&racing_cli),
            "catalog/reference-index.json.gz",
            Some(&out_file),
            false,
            false,
        )
        .unwrap();
        assert_eq!(cli_outcome.status, "uploaded");
        assert_eq!(cli_outcome.datasets, 2);
        assert_eq!(racing_cli.cat_gets.load(Ordering::SeqCst), 3);
        assert_eq!(racing_cli.index_puts.load(Ordering::SeqCst), 2);
        let written_out = fs::read(&out_file).unwrap();
        assert_eq!(sha256_hex(&written_out), cli_outcome.sha256);

        // Live publishing refuses a local catalogue path so filesystem / $HOME paths
        // never leak into a published ReferenceIndex.catalog_url; --dry-run still works.
        let local_store = DirStore::new(store_dir.path().join("local-cat-store"));
        let local_out = store_dir.path().join("nested/dir/local.json.gz");
        let local_opts = BuildOptions {
            catalog: lake.catalog_path().display().to_string(),
            local_catalog_copy: None,
            policy: ReferenceIndexPolicy::default(),
            bypass_edge: false,
            generated_at: Some("2027-01-02T00:00:00Z".to_string()),
            verbose: false,
        };
        let err = publish_index(
            &local_opts,
            Some(&local_store),
            "catalog/reference-index.json.gz",
            Some(&local_out),
            false,
            false,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("http(s) --catalog URL"),
            "unexpected error: {err}"
        );
        assert!(
            local_store
                .head("catalog/reference-index.json.gz")
                .unwrap()
                .is_none()
        );
        assert!(
            publish_index_for_catalog(
                &local_opts,
                &local_store,
                "catalog/open.ducklake",
                "catalog/reference-index.json.gz",
                false,
            )
            .unwrap_err()
            .to_string()
            .contains("http(s) --catalog URL")
        );

        let dry_res = publish_index(
            &local_opts,
            None,
            "catalog/reference-index.json.gz",
            Some(&local_out),
            true,
            false,
        )
        .unwrap();
        assert_eq!(dry_res.status, "dry_run");
        assert_eq!(dry_res.key, "catalog/reference-index.json.gz");
        assert_eq!(dry_res.datasets, 2);
        assert_eq!(dry_res.filters, 2);
        let written_local = fs::read(&local_out).unwrap();
        assert_eq!(dry_res.bytes, written_local.len() as u64);
        assert_eq!(sha256_hex(&written_local), dry_res.sha256);
        assert_eq!(dry_res.etag, None);

        // Store-backed unchanged path also propagates `--out` write errors.
        assert!(
            publish_index(
                &opts,
                Some(&racing_cli),
                "catalog/reference-index.json.gz",
                Some(store_dir.path()),
                false,
                false,
            )
            .is_err()
        );

        // Mid-build concurrent index upload (with catalogue ETag unchanged!) must fail
        // the first conditional PUT with PreconditionFailed because HEAD(key) ran before
        // get(catalog_key), and the retry must discard `built` and rebuild.
        struct MidBuildRacer {
            inner: DirStore,
            cat_gets: AtomicUsize,
            index_puts: AtomicUsize,
        }
        impl ObjectStore for MidBuildRacer {
            fn get(&self, key: &str) -> std::result::Result<Option<(Vec<u8>, ETag)>, StoreError> {
                let res = self.inner.get(key)?;
                if key == "catalog/open.ducklake"
                    && self.cat_gets.fetch_add(1, Ordering::SeqCst) == 0
                {
                    // Another publisher uploads a competing index while we are building.
                    self.inner.put(
                        "catalog/reference-index.json.gz",
                        b"concurrent-racer",
                        PutCondition::Any,
                        Some(CACHE_CONTROL),
                    )?;
                }
                Ok(res)
            }
            fn head(
                &self,
                key: &str,
            ) -> std::result::Result<Option<super::super::store::ObjectHead>, StoreError>
            {
                self.inner.head(key)
            }
            fn put(
                &self,
                key: &str,
                bytes: &[u8],
                cond: PutCondition,
                cache_control: Option<&str>,
            ) -> std::result::Result<ETag, StoreError> {
                self.inner.put(key, bytes, cond, cache_control)
            }
            fn put_typed(
                &self,
                key: &str,
                bytes: &[u8],
                cond: PutCondition,
                cache_control: Option<&str>,
                content_type: Option<&str>,
            ) -> std::result::Result<ETag, StoreError> {
                if key == "catalog/reference-index.json.gz" {
                    self.index_puts.fetch_add(1, Ordering::SeqCst);
                }
                self.inner
                    .put_typed(key, bytes, cond, cache_control, content_type)
            }
            fn put_file(
                &self,
                key: &str,
                path: &Path,
                cond: PutCondition,
                cache_control: Option<&str>,
            ) -> std::result::Result<ETag, StoreError> {
                self.inner.put_file(key, path, cond, cache_control)
            }
        }
        let mid_racer = MidBuildRacer {
            inner: DirStore::new(store_dir.path().join("mid-racer")),
            cat_gets: AtomicUsize::new(0),
            index_puts: AtomicUsize::new(0),
        };
        mid_racer
            .inner
            .put(
                "catalog/open.ducklake",
                &fs::read(lake.catalog_path()).unwrap(),
                PutCondition::Any,
                None,
            )
            .unwrap();
        let mid_res = publish_index_for_catalog(
            &opts,
            &mid_racer,
            "catalog/open.ducklake",
            "catalog/reference-index.json.gz",
            false,
        )
        .unwrap();
        assert_eq!(mid_res.status, "uploaded");
        assert_eq!(
            mid_racer.index_puts.load(Ordering::SeqCst),
            2,
            "first PUT must be refused by pre-build HEAD ETag"
        );
        assert_eq!(
            mid_racer.cat_gets.load(Ordering::SeqCst),
            2,
            "PreconditionFailed retry must rebuild from fresh catalogue and readable copies"
        );

        // Throttled retry must also rebuild rather than pairing a stale build with a
        // newer HEAD(key) ETag written by a concurrent publisher.
        struct ThrottledRacer {
            inner: DirStore,
            cat_gets: AtomicUsize,
            index_puts: AtomicUsize,
        }
        impl ObjectStore for ThrottledRacer {
            fn get(&self, key: &str) -> std::result::Result<Option<(Vec<u8>, ETag)>, StoreError> {
                if key == "catalog/open.ducklake" {
                    self.cat_gets.fetch_add(1, Ordering::SeqCst);
                }
                self.inner.get(key)
            }
            fn head(
                &self,
                key: &str,
            ) -> std::result::Result<Option<super::super::store::ObjectHead>, StoreError>
            {
                self.inner.head(key)
            }
            fn put(
                &self,
                key: &str,
                bytes: &[u8],
                cond: PutCondition,
                cache_control: Option<&str>,
            ) -> std::result::Result<ETag, StoreError> {
                self.inner.put(key, bytes, cond, cache_control)
            }
            fn put_typed(
                &self,
                key: &str,
                bytes: &[u8],
                cond: PutCondition,
                cache_control: Option<&str>,
                content_type: Option<&str>,
            ) -> std::result::Result<ETag, StoreError> {
                if key == "catalog/reference-index.json.gz"
                    && self.index_puts.fetch_add(1, Ordering::SeqCst) == 0
                {
                    self.inner.put(
                        key,
                        b"racer-during-throttle",
                        PutCondition::Any,
                        Some(CACHE_CONTROL),
                    )?;
                    return Err(StoreError::Throttled);
                }
                self.inner
                    .put_typed(key, bytes, cond, cache_control, content_type)
            }
            fn put_file(
                &self,
                key: &str,
                path: &Path,
                cond: PutCondition,
                cache_control: Option<&str>,
            ) -> std::result::Result<ETag, StoreError> {
                self.inner.put_file(key, path, cond, cache_control)
            }
        }
        let throttled = ThrottledRacer {
            inner: DirStore::new(store_dir.path().join("throttled-racer")),
            cat_gets: AtomicUsize::new(0),
            index_puts: AtomicUsize::new(0),
        };
        throttled
            .inner
            .put(
                "catalog/open.ducklake",
                &fs::read(lake.catalog_path()).unwrap(),
                PutCondition::Any,
                None,
            )
            .unwrap();
        let thr_res = publish_index_for_catalog(
            &opts,
            &throttled,
            "catalog/open.ducklake",
            "catalog/reference-index.json.gz",
            false,
        )
        .unwrap();
        assert_eq!(thr_res.status, "uploaded");
        assert_eq!(throttled.index_puts.load(Ordering::SeqCst), 2);
        assert_eq!(
            throttled.cat_gets.load(Ordering::SeqCst),
            2,
            "Throttled retry must rebuild from fresh catalogue and readable copies"
        );
    }

    #[test]
    fn prefix_rule_rejects_value_pattern_and_ndc_labeler_applies_normalisation() {
        // Combining `value_pattern` with `prefix_rule` is rejected by validation.
        let bad: ReferenceIndexPolicy = serde_yaml::from_str(
            r#"
tables:
  fda.ndc:
    extra_keys:
      - column: code
        prefix_rule: ndc_labeler
        value_pattern: "^[0-9-]+$"
"#,
        )
        .unwrap();
        assert!(
            bad.validate()
                .unwrap_err()
                .to_string()
                .contains("cannot combine value_pattern with prefix_rule")
        );

        // NdcLabeler applies the resolved normalisation rule (`upper_trim` by default).
        let lake = ScratchLake::new();
        lake.publish_table(
            "demo.ndc",
            "demo/ndc.parquet",
            "SELECT * FROM (VALUES ('ab12-3456-01', 'Drug A')) t(code, label)",
            json!({
                "name": "ndc",
                "title": "NDC",
                "licenses": [{"name": "CC0-1.0"}],
                "resources": [{
                    "name": "ndc",
                    "format": "parquet",
                    "schema": {
                        "primaryKey": ["code"],
                        "fields": [
                            {"name": "code", "type": "string"},
                            {"name": "label", "type": "string"}
                        ]
                    }
                }]
            }),
            "run-ndc",
        );
        let policy: ReferenceIndexPolicy = serde_yaml::from_str(
            r#"
tables:
  demo.ndc:
    keys:
      code:
        normalisation: upper_trim
        prefix_rule: ndc_labeler
"#,
        )
        .unwrap();
        let idx = build_index(&BuildOptions {
            catalog: lake.catalog_url(),
            local_catalog_copy: None,
            policy,
            bypass_edge: false,
            generated_at: Some("2027-01-02T00:00:00Z".to_string()),
            verbose: false,
        })
        .unwrap();
        let flt = &idx.filters["demo_ndc__code"];
        assert!(bloom_contains(flt, "AB12").unwrap());
        assert!(!bloom_contains(flt, "ab12").unwrap());

        // CountryNameFold lowercases before NdcLabeler prefix extraction; PlainTrim preserves case.
        for (rule, expected, absent) in [
            ("country_name_fold", "ab12", "AB12"),
            ("plain_trim", "ab12", "AB12"),
        ] {
            let pol: ReferenceIndexPolicy = serde_yaml::from_str(&format!(
                "tables:\n  demo.ndc:\n    keys:\n      code:\n        normalisation: {rule}\n        prefix_rule: ndc_labeler\n"
            ))
            .unwrap();
            let built = build_index(&BuildOptions {
                catalog: lake.catalog_url(),
                local_catalog_copy: None,
                policy: pol,
                bypass_edge: false,
                generated_at: Some("2027-01-02T00:00:00Z".to_string()),
                verbose: false,
            })
            .unwrap();
            let f = &built.filters["demo_ndc__code"];
            assert!(bloom_contains(f, expected).unwrap(), "rule {rule}");
            assert!(!bloom_contains(f, absent).unwrap(), "rule {rule}");
        }
    }

    #[test]
    fn catalog_key_from_url_and_write_out_file_cover_edge_cases() {
        assert_eq!(
            catalog_key_from_url("https://lake.example/catalog/open.ducklake").as_deref(),
            Some("catalog/open.ducklake")
        );
        assert_eq!(
            catalog_key_from_url("ducklake:http://127.0.0.1:8080/a/b.ducklake?v=1").as_deref(),
            Some("a/b.ducklake")
        );
        assert_eq!(catalog_key_from_url("/tmp/open.ducklake"), None);
        assert_eq!(catalog_key_from_url("catalog/open.ducklake"), None);
        assert_eq!(catalog_key_from_url("https://lake.example/"), None);
        assert_eq!(catalog_key_from_url("https://lake.example/catalog/"), None);
        assert_eq!(catalog_key_from_url("https://[bad"), None);
        assert_eq!(
            catalog_key_from_url("https://lake.example/catalog//open.ducklake"),
            None
        );

        let dir = TempDir::new().unwrap();
        write_out_file(None, b"ignored").unwrap();
        let nested = dir.path().join("a/b/out.gz");
        write_out_file(Some(&nested), b"payload").unwrap();
        assert_eq!(fs::read(&nested).unwrap(), b"payload");
        // Cannot create a directory when a regular file sits at the parent path.
        assert!(write_out_file(Some(&nested.join("child.gz")), b"x").is_err());
    }

    #[test]
    fn publish_error_paths_and_outcome_formatting_are_pinned() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // `require_http_catalog_url` propagates `clean_catalog_url` parse errors distinctly
        // from non-HTTP path rejections, and returns the canonical URL on success.
        let parse_err = require_http_catalog_url("https://[bad").unwrap_err();
        assert!(
            parse_err.to_string().contains("invalid catalogue URL"),
            "got: {parse_err}"
        );
        let local_err = require_http_catalog_url("/tmp/open.ducklake").unwrap_err();
        assert!(
            local_err.to_string().contains("http(s) --catalog URL"),
            "got: {local_err}"
        );
        assert_eq!(
            require_http_catalog_url("ducklake:https://lake.example/catalog/open.ducklake?v=1")
                .unwrap(),
            "https://lake.example/catalog/open.ducklake"
        );

        // `run_publish` refuses a local catalogue before checking credentials when !dry_run.
        let mut buf = Vec::new();
        let cli_err = run_publish(
            "/tmp/open.ducklake",
            Some("b"),
            Some("catalog/reference-index.json.gz"),
            Some("s3:endpoint=NOPE_END,key_id=NOPE_KEY,secret=NOPE_SEC"),
            None,
            false,
            None,
            false,
            false,
            None,
            true,
            &mut buf,
        )
        .unwrap_err();
        assert!(
            cli_err.to_string().contains("http(s) --catalog URL"),
            "got: {cli_err}"
        );

        // `format_publish_outcome` covers every status arm distinctly.
        for (status, needle) in [
            ("dry_run", "dry-run:"),
            ("unchanged", "unchanged at b/k:"),
            ("superseded", "superseded at b/k:"),
            ("uploaded", "uploaded b/k:"),
        ] {
            let line = format_publish_outcome(
                &PublishOutcome {
                    status,
                    key: "k".to_string(),
                    datasets: 1,
                    filters: 1,
                    bytes: 42,
                    sha256: "abc".to_string(),
                    etag: Some("\"e\"".to_string()),
                },
                "b/k",
            );
            assert!(line.contains(needle), "status={status} line={line:?}");
        }

        let (lake, policy) = standard_lake();
        let dir = TempDir::new().unwrap();
        let store = DirStore::new(dir.path().join("store"));
        let base_opts = BuildOptions {
            catalog: lake.catalog_url(),
            local_catalog_copy: None,
            policy: policy.clone(),
            bypass_edge: false,
            generated_at: Some("2027-01-02T00:00:00Z".to_string()),
            verbose: false,
        };

        // `publish_index` dry_run error propagation: missing catalogue, tight budget, bad --out.
        let mut missing_opts = base_opts.clone();
        missing_opts.catalog = dir.path().join("nope.ducklake").display().to_string();
        assert!(
            publish_index(
                &missing_opts,
                None,
                "catalog/reference-index.json.gz",
                None,
                true,
                false
            )
            .is_err()
        );

        let mut tiny_opts = base_opts.clone();
        tiny_opts.policy.max_index_gz_bytes = 10;
        assert!(
            publish_index(
                &tiny_opts,
                None,
                "catalog/reference-index.json.gz",
                None,
                true,
                false
            )
            .unwrap_err()
            .to_string()
            .contains("exceeds budget")
        );
        assert!(
            publish_index(
                &base_opts,
                None,
                "catalog/reference-index.json.gz",
                Some(dir.path()),
                true,
                false
            )
            .is_err()
        );

        // `run_publish` propagates stdout write errors.
        struct FailingWriter;
        impl std::io::Write for FailingWriter {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "broken pipe",
                ))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        assert!(
            run_publish(
                &lake.catalog_url(),
                None,
                None,
                None,
                None,
                false,
                None,
                true,
                false,
                Some("2027-01-02T00:00:00Z".to_string()),
                true,
                &mut FailingWriter,
            )
            .is_err()
        );

        // Live `publish_index` error propagation: bad key, missing store, 404 catalog, budget,
        // failing store `etag`/`head`, and bounded `PreconditionFailed` retries.
        assert!(publish_index(&base_opts, Some(&store), "../bad", None, false, false).is_err());
        assert!(
            publish_index_for_catalog(&base_opts, &store, "catalog/open.ducklake", "../bad", false)
                .is_err()
        );
        assert!(
            publish_index(
                &base_opts,
                None,
                "catalog/reference-index.json.gz",
                None,
                false,
                false
            )
            .is_err()
        );
        assert!(
            publish_index(
                &tiny_opts,
                Some(&store),
                "catalog/reference-index.json.gz",
                None,
                false,
                false
            )
            .unwrap_err()
            .to_string()
            .contains("exceeds budget")
        );
        let mut missing_http = base_opts.clone();
        missing_http.catalog = lake.server.url("missing.ducklake");
        assert!(
            publish_index(
                &missing_http,
                Some(&store),
                "catalog/reference-index.json.gz",
                None,
                false,
                false
            )
            .is_err()
        );

        struct ErrorStore {
            fail_head: bool,
            put_attempts: AtomicUsize,
        }
        impl ObjectStore for ErrorStore {
            fn get(&self, _: &str) -> std::result::Result<Option<(Vec<u8>, ETag)>, StoreError> {
                Ok(None)
            }
            fn head(
                &self,
                _: &str,
            ) -> std::result::Result<Option<super::super::store::ObjectHead>, StoreError>
            {
                if self.fail_head {
                    Err(StoreError::Other("injected head error".to_string()))
                } else {
                    Ok(None)
                }
            }
            fn put(
                &self,
                _: &str,
                _: &[u8],
                _: PutCondition,
                _: Option<&str>,
            ) -> std::result::Result<ETag, StoreError> {
                Err(StoreError::PreconditionFailed)
            }
            fn put_typed(
                &self,
                _: &str,
                _: &[u8],
                _: PutCondition,
                _: Option<&str>,
                _: Option<&str>,
            ) -> std::result::Result<ETag, StoreError> {
                self.put_attempts.fetch_add(1, Ordering::SeqCst);
                Err(StoreError::PreconditionFailed)
            }
            fn put_file(
                &self,
                _: &str,
                _: &Path,
                _: PutCondition,
                _: Option<&str>,
            ) -> std::result::Result<ETag, StoreError> {
                Err(StoreError::PreconditionFailed)
            }
        }

        let bad_head = ErrorStore {
            fail_head: true,
            put_attempts: AtomicUsize::new(0),
        };
        assert!(
            publish_index(
                &base_opts,
                Some(&bad_head),
                "catalog/reference-index.json.gz",
                None,
                false,
                false
            )
            .is_err()
        );
        assert!(
            publish_index_for_catalog(
                &base_opts,
                &bad_head,
                "catalog/open.ducklake",
                "catalog/reference-index.json.gz",
                false,
            )
            .unwrap_err()
            .to_string()
            .contains("injected head error")
        );

        // External-URL `publish_index` reads `HEAD(key)` BEFORE downloading the catalogue:
        // when `head(catalog_key)` returns `Ok(None)` and `head(index_key)` fails, the
        // error comes from `HEAD` even if the catalogue URL is 404.
        struct HeadIndexFails;
        impl ObjectStore for HeadIndexFails {
            fn get(&self, _: &str) -> std::result::Result<Option<(Vec<u8>, ETag)>, StoreError> {
                Ok(None)
            }
            fn head(
                &self,
                key: &str,
            ) -> std::result::Result<Option<super::super::store::ObjectHead>, StoreError>
            {
                if key == "catalog/reference-index.json.gz" {
                    Err(StoreError::Other("pre-download head error".to_string()))
                } else {
                    Ok(None)
                }
            }
            fn put(
                &self,
                _: &str,
                _: &[u8],
                _: PutCondition,
                _: Option<&str>,
            ) -> std::result::Result<ETag, StoreError> {
                unreachable!()
            }
            fn put_file(
                &self,
                _: &str,
                _: &Path,
                _: PutCondition,
                _: Option<&str>,
            ) -> std::result::Result<ETag, StoreError> {
                unreachable!()
            }
        }
        let pre_err = publish_index(
            &missing_http,
            Some(&HeadIndexFails),
            "catalog/reference-index.json.gz",
            None,
            false,
            false,
        )
        .unwrap_err();
        assert!(
            pre_err.to_string().contains("pre-download head error"),
            "HEAD(key) must run before downloading catalogue; got: {pre_err}"
        );

        let always_412 = ErrorStore {
            fail_head: false,
            put_attempts: AtomicUsize::new(0),
        };
        // `publish_index_for_catalog` must fail on `HEAD(key)` specifically (even when
        // `catalog_key` itself is readable in the store) and propagate `PreconditionFailed`
        // (not the post-loop fallback) after `MAX_UPLOAD_ATTEMPTS`.
        struct CatOnlyHeadFails {
            inner: DirStore,
        }
        impl ObjectStore for CatOnlyHeadFails {
            fn get(&self, key: &str) -> std::result::Result<Option<(Vec<u8>, ETag)>, StoreError> {
                self.inner.get(key)
            }
            fn head(
                &self,
                key: &str,
            ) -> std::result::Result<Option<super::super::store::ObjectHead>, StoreError>
            {
                if key == "catalog/reference-index.json.gz" {
                    Err(StoreError::Other("index head error".to_string()))
                } else {
                    self.inner.head(key)
                }
            }
            fn put(
                &self,
                key: &str,
                bytes: &[u8],
                cond: PutCondition,
                cache_control: Option<&str>,
            ) -> std::result::Result<ETag, StoreError> {
                self.inner.put(key, bytes, cond, cache_control)
            }
            fn put_file(
                &self,
                key: &str,
                path: &Path,
                cond: PutCondition,
                cache_control: Option<&str>,
            ) -> std::result::Result<ETag, StoreError> {
                self.inner.put_file(key, path, cond, cache_control)
            }
        }
        let cat_head_store = CatOnlyHeadFails {
            inner: DirStore::new(dir.path().join("cat-head-fail")),
        };
        cat_head_store
            .inner
            .put(
                "catalog/open.ducklake",
                &fs::read(lake.catalog_path()).unwrap(),
                PutCondition::Any,
                None,
            )
            .unwrap();
        let cat_head_err = publish_index_for_catalog(
            &base_opts,
            &cat_head_store,
            "catalog/open.ducklake",
            "catalog/reference-index.json.gz",
            false,
        )
        .unwrap_err();
        assert!(
            cat_head_err
                .to_string()
                .contains("HEAD `catalog/reference-index.json.gz` failed"),
            "got: {cat_head_err}"
        );

        struct StoreAlways412 {
            inner: DirStore,
            put_attempts: AtomicUsize,
        }
        impl ObjectStore for StoreAlways412 {
            fn get(&self, key: &str) -> std::result::Result<Option<(Vec<u8>, ETag)>, StoreError> {
                self.inner.get(key)
            }
            fn head(
                &self,
                key: &str,
            ) -> std::result::Result<Option<super::super::store::ObjectHead>, StoreError>
            {
                self.inner.head(key)
            }
            fn put(
                &self,
                _: &str,
                _: &[u8],
                _: PutCondition,
                _: Option<&str>,
            ) -> std::result::Result<ETag, StoreError> {
                Err(StoreError::PreconditionFailed)
            }
            fn put_typed(
                &self,
                _: &str,
                _: &[u8],
                _: PutCondition,
                _: Option<&str>,
                _: Option<&str>,
            ) -> std::result::Result<ETag, StoreError> {
                self.put_attempts.fetch_add(1, Ordering::SeqCst);
                Err(StoreError::PreconditionFailed)
            }
            fn put_file(
                &self,
                _: &str,
                _: &Path,
                _: PutCondition,
                _: Option<&str>,
            ) -> std::result::Result<ETag, StoreError> {
                Err(StoreError::PreconditionFailed)
            }
        }
        let store_412 = StoreAlways412 {
            inner: DirStore::new(dir.path().join("store-412")),
            put_attempts: AtomicUsize::new(0),
        };
        store_412
            .inner
            .put(
                "catalog/open.ducklake",
                &fs::read(lake.catalog_path()).unwrap(),
                PutCondition::Any,
                None,
            )
            .unwrap();
        let store_err_412 = publish_index_for_catalog(
            &base_opts,
            &store_412,
            "catalog/open.ducklake",
            "catalog/reference-index.json.gz",
            false,
        )
        .unwrap_err();
        assert!(
            store_err_412.to_string().contains("precondition failed"),
            "got: {store_err_412}"
        );
        assert_eq!(
            store_412.put_attempts.load(Ordering::SeqCst),
            MAX_UPLOAD_ATTEMPTS as usize
        );

        let err_412 = publish_index(
            &base_opts,
            Some(&always_412),
            "catalog/reference-index.json.gz",
            None,
            false,
            false,
        )
        .unwrap_err();
        assert!(
            err_412.to_string().contains("precondition failed"),
            "got: {err_412}"
        );
        assert_eq!(
            always_412.put_attempts.load(Ordering::SeqCst),
            MAX_UPLOAD_ATTEMPTS as usize
        );

        // `build_index` propagates `read_distinct_keys` errors in both exact and prefix branches.
        let bad_lake = ScratchLake::new();
        bad_lake.publish_table(
            "demo.broken",
            "demo/broken.parquet",
            "SELECT * FROM (VALUES ('x')) t(missing_col)",
            json!({
                "name": "broken",
                "title": "Broken",
                "licenses": [{"name": "CC0-1.0"}],
                "resources": [{
                    "name": "broken",
                    "format": "parquet",
                    "schema": {
                        "primaryKey": ["missing_col"],
                        "fields": [
                            {"name": "missing_col", "type": "string"}
                        ]
                    }
                }]
            }),
            "run-broken",
        );
        // Corrupt the served Parquet file while preserving its byte length so
        // `lake.publication` passes and `read_distinct_keys` fails on `read_parquet`.
        let parquet_file = bad_lake.root.join("demo/broken.parquet");
        let len = fs::metadata(&parquet_file).unwrap().len() as usize;
        fs::write(&parquet_file, vec![b'X'; len]).unwrap();
        assert!(
            build_index(&BuildOptions {
                catalog: bad_lake.catalog_url(),
                local_catalog_copy: None,
                policy: ReferenceIndexPolicy::default(),
                bypass_edge: false,
                generated_at: Some("2027-01-02T00:00:00Z".to_string()),
                verbose: false,
            })
            .unwrap_err()
            .to_string()
            .contains("cannot read column")
        );
        let prefix_pol: ReferenceIndexPolicy = serde_yaml::from_str(
            "tables:\n  demo.broken:\n    keys:\n      missing_col:\n        prefix_rule: gb_sector\n",
        )
        .unwrap();
        assert!(
            build_index(&BuildOptions {
                catalog: bad_lake.catalog_url(),
                local_catalog_copy: None,
                policy: prefix_pol,
                bypass_edge: false,
                generated_at: Some("2027-01-02T00:00:00Z".to_string()),
                verbose: false,
            })
            .unwrap_err()
            .to_string()
            .contains("cannot read column")
        );
    }
}
