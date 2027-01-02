//! `arc lake edge-check`: verify that a published lake's edge cache hands over to
//! origin's bytes and that origin sends a short `Cache-Control` `max-age` on stable
//! addresses.
//!
//! A live publish rewrites objects at stable addresses: each dataset's readable copy
//! (`<namespace>/<name>.parquet`), the catalogue (`catalog/open.ducklake`), and any
//! stable index beside it (`catalog/reference-index.json.gz`). A CDN edge serves
//! those addresses from cache while origin sends `Cache-Control: public, max-age=60`,
//! so the edge should serve origin's ETag within about a minute. When an object was
//! uploaded without a short `max-age`, the edge keeps the previous version for its
//! default TTL and DuckDB range reads straddling the change fail on an ETag mismatch.
//!
//! For each address this command sends two ranged GETs (`Range: bytes=0-1023`),
//! following no redirect:
//!
//! - **origin**: the address with a one-off `edge-check=<hex>` query parameter,
//!   bypassing the edge cache;
//! - **edge**: the address as a reader requests it.
//!
//! It polls both until every edge ETag matches origin's or `--within` seconds pass.
//! It also refuses any stable address whose origin sends no `max-age`, a `max-age`
//! above `--max-age` (default 60 s), or an `s-maxage` above `--max-age`.
//! Content-addressed objects (file stems ending in at least 16 lowercase hex digits,
//! alone or after `-`) are never overwritten in place and are exempt from the
//! `max-age` rule.
//!
//! Exits 0 when every address hands over and passes `Cache-Control`, 1
//! ([`Error::LakeCheckDrift`]) when an address stays behind or fails `Cache-Control`,
//! and 2 ([`Error::LakeCheckFault`]) on a request, redirect, catalogue or argument
//! error.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ring::rand::{SecureRandom, SystemRandom};
use serde_json::Value;
use url::Url;

use crate::error::{Error, Result};
use crate::operator::sql_string_literal;

const RANGE: &str = "bytes=0-1023";
const STABLE_CATALOGUE: &str = "catalog/open.ducklake";
const STABLE_REFERENCE_INDEX: &str = "reference-index.json.gz";
const MAX_WORKERS: usize = 8;
/// Cap how much of a response body is drained so an origin that ignores `Range` on
/// a large Parquet file cannot stall or exhaust memory while normal 1 KiB `206`
/// responses still drain cleanly for keep-alive reuse.
const MAX_DRAIN_BYTES: u64 = 64 * 1024;

static NONCE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn fault(msg: impl Into<String>) -> Error {
    Error::LakeCheckFault(format!("lake edge-check: {}", msg.into()))
}

fn failed(msg: impl Into<String>) -> Error {
    Error::LakeCheckDrift(format!("lake edge-check: {}", msg.into()))
}

/// Options for `arc lake edge-check`.
pub(crate) struct Options {
    pub addresses: Vec<String>,
    pub lake: Option<String>,
    pub catalog: Option<String>,
    pub reference_index: bool,
    pub within: f64,
    pub interval: f64,
    pub timeout: f64,
    pub max_age: u64,
}

/// Headers captured from a single ranged GET probe.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Probe {
    etag: Option<String>,
    cache_status: Option<String>,
    age: Option<String>,
    cache_control: Option<String>,
}

impl Probe {
    fn describe(&self) -> String {
        format!(
            "cf-cache-status {}, age {}, etag {}",
            self.cache_status.as_deref().unwrap_or("(none)"),
            self.age.as_deref().unwrap_or("(none)"),
            self.etag.as_deref().unwrap_or("(none)"),
        )
    }
}

fn parse_duration(value: f64, flag: &str, allow_zero: bool) -> Result<Duration> {
    if !value.is_finite() || value < 0.0 || (!allow_zero && value == 0.0) {
        let bound = if allow_zero {
            "0 or greater"
        } else {
            "greater than 0"
        };
        return Err(fault(format!("{flag} must be a finite number {bound}")));
    }
    Duration::try_from_secs_f64(value).map_err(|_| fault(format!("{flag} is out of range")))
}

fn parse_http_url(raw: &str, label: &str) -> Result<Url> {
    let url =
        Url::parse(raw).map_err(|e| fault(format!("{label} `{raw}` is not a valid URL: {e}")))?;
    if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
        return Err(fault(format!("{label} `{raw}` must be an http(s) URL")));
    }
    Ok(url)
}

fn parse_lake_base(raw: &str) -> Result<Url> {
    let mut url = parse_http_url(raw, "--lake")?;
    if url.query().is_some() || url.fragment().is_some() {
        return Err(fault(format!(
            "--lake `{raw}` must not include a query string or fragment"
        )));
    }
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    Ok(url)
}

fn parse_catalog_url(raw: &str) -> Result<Url> {
    let stripped = raw.strip_prefix("ducklake:").unwrap_or(raw);
    parse_http_url(stripped, "--catalog")
}

/// Whether `address` is a `<namespace>/<name>` dataset address matching
/// `^[a-z][a-z0-9_]*/[a-z][a-z0-9_]*$`.
fn is_dataset_address(address: &str) -> bool {
    let Some((ns, name)) = address.split_once('/') else {
        return false;
    };
    is_ident(ns) && is_ident(name)
}

fn is_ident(s: &str) -> bool {
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_lowercase()
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Whether `url`'s file name is content-addressed: its stem before the first `.` is
/// a lowercase hex hash of at least 16 characters, optionally after a `-` prefix
/// (e.g. `3dc65776711ebb9a.parquet` or `open-0c3c09e199919d7b.ducklake`).
fn is_content_addressed(url: &Url) -> bool {
    let Some(segment) = url.path_segments().and_then(|mut s| s.next_back()) else {
        return false;
    };
    let stem = segment.split('.').next().unwrap_or("");
    let hash = stem.rsplit_once('-').map_or(stem, |(_, suffix)| suffix);
    hash.len() >= 16 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Split a `Cache-Control` header value into comma-separated directives, keeping
/// commas inside double-quoted parameter values intact.
fn split_directives(header: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, ch) in header.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                let piece = header[start..i].trim();
                if !piece.is_empty() {
                    out.push(piece);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = header[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn parse_delta_seconds(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed);
    if unquoted.is_empty() || !unquoted.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    unquoted.parse().ok()
}

/// Whether `cache_control` sets an explicit `max-age` at or below `limit` and no
/// `s-maxage` (or repeated `max-age`) above `limit` or malformed.
pub(crate) fn cache_control_allows_handover(cache_control: Option<&str>, limit: u64) -> bool {
    let Some(header) = cache_control else {
        return false;
    };
    let mut saw_max_age = false;
    for directive in split_directives(header) {
        let (name, value) = match directive.split_once('=') {
            Some((n, v)) => (n.trim(), Some(v)),
            None => (directive.trim(), None),
        };
        if name.eq_ignore_ascii_case("max-age") {
            let Some(secs) = value.and_then(parse_delta_seconds) else {
                return false;
            };
            if secs > limit {
                return false;
            }
            saw_max_age = true;
        } else if name.eq_ignore_ascii_case("s-maxage") {
            let Some(secs) = value.and_then(parse_delta_seconds) else {
                return false;
            };
            if secs > limit {
                return false;
            }
        }
    }
    saw_max_age
}

/// Why origin's `Cache-Control` would hold a republish back at the edge, or `None`
/// when it is acceptable (or when `url` is content-addressed).
fn cache_control_fault(
    url: &Url,
    cache_control: Option<&str>,
    max_age_limit: u64,
) -> Option<String> {
    if is_content_addressed(url) {
        return None;
    }
    if cache_control_allows_handover(cache_control, max_age_limit) {
        return None;
    }
    Some(format!(
        "the origin sends cache-control {}; the next republish would stay behind at the edge past {max_age_limit} s",
        cache_control.unwrap_or("(none)")
    ))
}

/// Append a unique `edge-check=<hex>` query parameter to `url` to bypass edge caches.
fn bust(url: &Url) -> Url {
    let nonce = fresh_nonce();
    let mut busted = url.clone();
    busted.query_pairs_mut().append_pair("edge-check", &nonce);
    busted
}

fn fresh_nonce() -> String {
    let mut bytes = [0u8; 16];
    if SystemRandom::new().fill(&mut bytes).is_ok() {
        let mut out = String::with_capacity(32);
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(out, "{b:02x}");
        }
        return out;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = NONCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{nanos:032x}{:08x}{seq:016x}", std::process::id())
}

fn reference_index_url(catalog: &Url) -> Result<Url> {
    let mut base = catalog.clone();
    base.set_query(None);
    base.set_fragment(None);
    base.join(STABLE_REFERENCE_INDEX).map_err(|e| {
        fault(format!(
            "could not build reference-index URL from {catalog}: {e}"
        ))
    })
}

/// Scratch directory removed on drop, used to hold the origin catalogue copy while
/// DuckDB reads `meta.descriptors`.
#[derive(Debug)]
struct Scratch(PathBuf);

impl Scratch {
    fn make() -> Result<Self> {
        Self::make_in(&std::env::temp_dir())
    }

    fn make_in(parent: &Path) -> Result<Self> {
        let dir = parent.join(format!(
            "arc-edge-check-{:x}-{}",
            std::process::id(),
            fresh_nonce()
        ));
        std::fs::create_dir(&dir)
            .map_err(|e| fault(format!("a scratch folder could not be made: {e}")))?;
        Ok(Scratch(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Download origin's copy of `catalog` (via a cache-busting query parameter and
/// `agent`, honouring `--timeout`, `ARC_USER_AGENT` and no-redirect) into `dest`.
fn download_origin_catalogue(agent: &ureq::Agent, catalog: &Url, dest: &Path) -> Result<()> {
    let busted = bust(catalog);
    let resp = match agent.get(busted.as_str()).call() {
        Ok(resp) => resp,
        Err(ureq::Error::Status(code, _)) => {
            return Err(fault(format!(
                "cannot read catalogue {catalog}: HTTP {code}"
            )));
        }
        Err(ureq::Error::Transport(t)) => {
            return Err(fault(format!("cannot read catalogue {catalog}: {t}")));
        }
    };
    match resp.status() {
        200 => {}
        code @ 300..=399 => {
            return Err(fault(format!(
                "cannot read catalogue {catalog}: HTTP {code}, a redirect to {}; \
                 arc follows no redirect when checking edge handover",
                resp.header("location")
                    .unwrap_or("an address it did not give")
            )));
        }
        code => {
            return Err(fault(format!(
                "cannot read catalogue {catalog}: HTTP {code}"
            )));
        }
    }
    let mut file = std::fs::File::create(dest)
        .map_err(|e| fault(format!("cannot write scratch catalogue for {catalog}: {e}")))?;
    std::io::copy(&mut resp.into_reader(), &mut file).map_err(|e| {
        fault(format!(
            "cannot read catalogue {catalog}: download failed: {e}"
        ))
    })?;
    Ok(())
}

/// Read every table's readable-copy URL from origin's copy of the catalogue's
/// `meta.descriptors`.
fn catalogue_dataset_urls(agent: &ureq::Agent, catalog: &Url) -> Result<Vec<Url>> {
    let catalog_str = catalog.as_str();
    let scratch = Scratch::make()?;
    let local_catalog = scratch.path().join("open.ducklake");
    download_origin_catalogue(agent, catalog, &local_catalog)?;

    let db = |context: &'static str| {
        move |e: duckdb::Error| {
            fault(format!(
                "cannot read catalogue {catalog_str} ({context}): {e}"
            ))
        }
    };
    let conn = crate::scratch_duckdb::open_in_memory().map_err(db("open duckdb"))?;
    conn.execute_batch("INSTALL ducklake; LOAD ducklake; INSTALL httpfs; LOAD httpfs;")
        .map_err(db("load ducklake and httpfs"))?;
    let local_spec = format!("ducklake:{}", local_catalog.display());
    conn.execute_batch(&format!(
        "ATTACH {} AS lake (READ_ONLY);",
        sql_string_literal(&local_spec)
    ))
    .map_err(db("attach catalogue"))?;

    let mut stmt = conn
        .prepare("SELECT table_name, descriptor::VARCHAR FROM lake.meta.descriptors ORDER BY 1")
        .map_err(db("query meta.descriptors"))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(db("read meta.descriptors"))?;

    let mut urls = Vec::new();
    let mut count = 0usize;
    for row in rows {
        let (table_name, text) = row.map_err(db("read meta.descriptors"))?;
        count += 1;
        let descriptor: Value = serde_json::from_str(&text).map_err(|e| {
            fault(format!(
                "{catalog_str}: {table_name} descriptor is not JSON: {e}"
            ))
        })?;
        let resources = descriptor
            .get("resources")
            .and_then(Value::as_array)
            .filter(|r| r.len() == 1);
        let Some(resources) = resources else {
            return Err(fault(format!(
                "{catalog_str}: {table_name} descriptor does not declare one resource"
            )));
        };
        let Some(path) = resources[0].get("path").and_then(Value::as_str) else {
            return Err(fault(format!(
                "{catalog_str}: {table_name} resource path is not an http(s) URL"
            )));
        };
        let parsed = Url::parse(path)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https") && u.has_host())
            .ok_or_else(|| {
                fault(format!(
                    "{catalog_str}: {table_name} resource path `{path}` is not an http(s) URL"
                ))
            })?;
        urls.push(parsed);
    }
    if count == 0 {
        return Err(fault(format!(
            "{catalog_str}: meta.descriptors lists no tables"
        )));
    }
    Ok(dedup_urls(urls))
}

fn dedup_urls(urls: Vec<Url>) -> Vec<Url> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(urls.len());
    for url in urls {
        if seen.insert(url.as_str().to_string()) {
            out.push(url);
        }
    }
    out
}

/// Resolve CLI arguments into the ordered, deduplicated list of URLs to check.
fn resolve(opts: &Options, agent: &ureq::Agent) -> Result<Vec<Url>> {
    let lake_base = opts.lake.as_deref().map(parse_lake_base).transpose()?;
    let catalog_url = match (&opts.catalog, &lake_base) {
        (Some(cat), _) => Some(parse_catalog_url(cat)?),
        (None, Some(base)) => Some(
            base.join(STABLE_CATALOGUE)
                .map_err(|e| fault(format!("could not build catalogue URL from {base}: {e}")))?,
        ),
        (None, None) => None,
    };

    if opts.addresses.is_empty() {
        let Some(catalog) = catalog_url else {
            return Err(fault(
                "pass dataset addresses or URLs, or set --lake or --catalog",
            ));
        };
        let mut urls = vec![catalog.clone()];
        if opts.reference_index {
            urls.push(reference_index_url(&catalog)?);
        }
        urls.extend(catalogue_dataset_urls(agent, &catalog)?);
        return Ok(dedup_urls(urls));
    }

    let mut parsed_addresses = Vec::with_capacity(opts.addresses.len());
    let mut has_dataset = false;
    for address in &opts.addresses {
        if address.starts_with("http://") || address.starts_with("https://") {
            parsed_addresses.push(parse_http_url(address, "address")?);
        } else if is_dataset_address(address) {
            let Some(base) = &lake_base else {
                return Err(fault(format!(
                    "{address}: --lake is required to resolve a dataset address"
                )));
            };
            let url = base
                .join(&format!("{address}.parquet"))
                .map_err(|e| fault(format!("{address}: could not build URL: {e}")))?;
            parsed_addresses.push(url);
            has_dataset = true;
        } else {
            return Err(fault(format!(
                "{address}: expected `<namespace>/<name>` or an http(s) URL"
            )));
        }
    }

    let mut urls = Vec::new();
    if has_dataset && let Some(catalog) = &catalog_url {
        urls.push(catalog.clone());
    }
    if opts.reference_index {
        let Some(catalog) = &catalog_url else {
            return Err(fault("--reference-index requires --lake or --catalog"));
        };
        urls.push(reference_index_url(catalog)?);
    }
    urls.extend(parsed_addresses);
    Ok(dedup_urls(urls))
}

fn build_agent(timeout: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(timeout)
        .user_agent(&crate::user_agent::naming_caller(concat!(
            "arc/",
            env!("CARGO_PKG_VERSION")
        )))
        .build()
}

fn extract_probe(resp: ureq::Response) -> Probe {
    let header_non_empty = |name: &str| {
        resp.header(name)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    let cache_control = {
        let parts: Vec<&str> = resp
            .all("cache-control")
            .into_iter()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .collect();
        (!parts.is_empty()).then(|| parts.join(", "))
    };
    let probe = Probe {
        etag: header_non_empty("etag"),
        cache_status: header_non_empty("cf-cache-status"),
        age: header_non_empty("age"),
        cache_control,
    };
    let _ = std::io::copy(
        &mut resp.into_reader().take(MAX_DRAIN_BYTES),
        &mut std::io::sink(),
    );
    probe
}

fn probe(agent: &ureq::Agent, url: &Url) -> Result<Probe> {
    let url_str = url.as_str();
    let resp = match agent.get(url_str).set("Range", RANGE).call() {
        Ok(resp) => resp,
        // An empty object has no bytes for `bytes=0-1023`, so 416 with `bytes */0`
        // still returns the headers of a served empty object.
        Err(ureq::Error::Status(416, resp))
            if resp
                .header("content-range")
                .is_some_and(|r| r.trim().ends_with("/0")) =>
        {
            return Ok(extract_probe(resp));
        }
        Err(ureq::Error::Status(code, _)) => {
            return Err(fault(format!("{url_str}: HTTP {code}")));
        }
        Err(ureq::Error::Transport(t)) => {
            return Err(fault(format!("{url_str}: {t}")));
        }
    };
    match resp.status() {
        200 | 206 => Ok(extract_probe(resp)),
        code @ 300..=399 => Err(fault(format!(
            "{url_str}: HTTP {code}, a redirect to {}; arc follows no redirect when checking edge handover",
            resp.header("location")
                .unwrap_or("an address it did not give")
        ))),
        code => Err(fault(format!("{url_str}: HTTP {code}"))),
    }
}

type ProbePair = (Probe, Probe);

fn probe_pair(agent: &ureq::Agent, url: &Url) -> Result<ProbePair> {
    let origin = probe(agent, &bust(url))?;
    let edge = probe(agent, url)?;
    Ok((origin, edge))
}

fn probe_round(agent: &ureq::Agent, pending: &[Url]) -> Result<Vec<ProbePair>> {
    let n = pending.len();
    if n <= 1 {
        return pending.iter().map(|u| probe_pair(agent, u)).collect();
    }
    let workers = n.min(MAX_WORKERS);
    let next = AtomicUsize::new(0);
    let mut slots: Vec<std::sync::Mutex<Option<Result<ProbePair>>>> =
        (0..n).map(|_| std::sync::Mutex::new(None)).collect();

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let next = &next;
            let slots = &slots;
            scope.spawn(move || {
                loop {
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    if idx >= n {
                        break;
                    }
                    let res = probe_pair(agent, &pending[idx]);
                    *slots[idx].lock().expect("probe slot lock poisoned") = Some(res);
                }
            });
        }
    });

    let mut pairs = Vec::with_capacity(n);
    for slot in &mut slots {
        let res = slot
            .get_mut()
            .expect("probe slot lock poisoned")
            .take()
            .expect("every pending URL was probed");
        pairs.push(res?);
    }
    Ok(pairs)
}

/// Run `arc lake edge-check`, writing per-address progress to `out`.
pub(crate) fn run(opts: &Options, out: &mut impl Write) -> Result<()> {
    let within = parse_duration(opts.within, "--within", true)?;
    let interval = parse_duration(opts.interval, "--interval", false)?;
    let timeout = parse_duration(opts.timeout, "--timeout", false)?;

    let agent = build_agent(timeout);
    let urls = resolve(opts, &agent)?;
    let total = urls.len();

    let start = Instant::now();
    let mut pending = urls;
    let mut failed_count = 0usize;

    loop {
        let pairs = probe_round(&agent, &pending)?;
        let waited = start.elapsed();
        let mut still = Vec::new();

        for (url, (origin, edge)) in pending.into_iter().zip(pairs) {
            let matched = origin.etag.is_some() && edge.etag == origin.etag;
            if !matched {
                still.push((url, origin, edge));
                continue;
            }
            if let Some(reason) =
                cache_control_fault(&url, origin.cache_control.as_deref(), opts.max_age)
            {
                failed_count += 1;
                writeln!(out, "FAIL {url}: {reason}")?;
            } else {
                writeln!(
                    out,
                    "ok   {url}: edge matches origin after {:.0} s ({})",
                    waited.as_secs_f64(),
                    edge.describe()
                )?;
            }
        }
        out.flush()?;

        if still.is_empty() {
            break;
        }
        let elapsed = start.elapsed();
        if elapsed >= within {
            for (url, origin, edge) in still {
                failed_count += 1;
                writeln!(
                    out,
                    "FAIL {url}: edge still differs from origin after {:.0} s (edge {}; origin etag {})",
                    within.as_secs_f64(),
                    edge.describe(),
                    origin.etag.as_deref().unwrap_or("(none)")
                )?;
                if let Some(reason) =
                    cache_control_fault(&url, origin.cache_control.as_deref(), opts.max_age)
                {
                    writeln!(out, "FAIL {url}: {reason}")?;
                }
            }
            out.flush()?;
            break;
        }
        pending = still.into_iter().map(|(url, _, _)| url).collect();
        let sleep_for = interval.min(within.saturating_sub(elapsed));
        std::thread::sleep(sleep_for);
    }

    if failed_count > 0 {
        let noun = if total == 1 { "address" } else { "addresses" };
        return Err(failed(format!("{failed_count} of {total} {noun} failed")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_control_accepts_short_max_age_and_refuses_missing_or_long() {
        assert!(cache_control_allows_handover(
            Some("public, max-age=60"),
            60
        ));
        assert!(cache_control_allows_handover(Some("public, max-age=0"), 60));
        assert!(cache_control_allows_handover(
            Some("PUBLIC, Max-Age=30, stale-while-revalidate=86400"),
            60
        ));
        assert!(cache_control_allows_handover(
            Some("public, max-age=\"45\""),
            60
        ));
        assert!(cache_control_allows_handover(
            Some("public, max-age=60, s-maxage=60"),
            60
        ));

        // Refusals: missing, above limit, immutable with long max-age, overriding s-maxage,
        // repeated long max-age, malformed, or only unrelated directives.
        for bad in [
            None,
            Some(""),
            Some("public"),
            Some("no-cache"),
            Some("public, max-age=61"),
            Some("public, max-age=14400"),
            Some("public, max-age=31536000, immutable"),
            Some("public, max-age=60, s-maxage=3600"),
            Some("public, max-age=60, max-age=3600"),
            Some("public, max-age=bad"),
            Some("public, max-age=-1"),
            Some("public, max-age=60, s-maxage=bad"),
            Some("public, s-maxage=30"),
            Some("public, stale-while-revalidate=60"),
        ] {
            assert!(
                !cache_control_allows_handover(bad, 60),
                "expected refusal for {bad:?}"
            );
        }
    }

    #[test]
    fn content_addressed_detection_matches_hashed_file_stems() {
        for hashed in [
            "https://lake.example/edgar/3dc65776711ebb9a.parquet",
            "https://lake.example/catalog/open-0c3c09e199919d7b.ducklake",
            "https://lake.example/ns/prefix-0123456789abcdef0123456789abcdef.parquet",
        ] {
            let url = Url::parse(hashed).unwrap();
            assert!(is_content_addressed(&url), "{hashed}");
            assert!(cache_control_fault(&url, None, 60).is_none(), "{hashed}");
            assert!(
                cache_control_fault(&url, Some("public, max-age=31536000, immutable"), 60)
                    .is_none(),
                "{hashed}"
            );
        }

        for stable in [
            "https://lake.example/fda/ndc.parquet",
            "https://lake.example/catalog/open.ducklake",
            "https://lake.example/catalog/reference-index.json.gz",
            "https://lake.example/ns/deadbeef.parquet",
            "https://lake.example/ns/x0123456789abcdef.parquet",
            "https://lake.example/ns/3DC65776711EBB9A.parquet",
        ] {
            let url = Url::parse(stable).unwrap();
            assert!(!is_content_addressed(&url), "{stable}");
            assert!(cache_control_fault(&url, None, 60).is_some(), "{stable}");
        }
    }

    #[test]
    fn dataset_address_validation_accepts_only_lowercase_namespace_and_name() {
        for ok in ["fda/ndc", "census/naics_2022", "a/b0_1"] {
            assert!(is_dataset_address(ok), "{ok}");
        }
        for bad in [
            "not-an-address",
            "/fda/ndc",
            "fda/ndc/",
            "fda//ndc",
            "fda/ndc/extra",
            "../ndc",
            "fda/..",
            "fda/.",
            "FDA/ndc",
            "1fda/ndc",
            "fda/1ndc",
            "fda/ndc.parquet",
        ] {
            assert!(!is_dataset_address(bad), "{bad}");
        }
    }

    #[test]
    fn bust_adds_distinct_edge_check_query_parameters() {
        let plain = Url::parse("https://lake.example/fda/ndc.parquet").unwrap();
        let a = bust(&plain);
        let b = bust(&plain);
        assert_ne!(a, b);
        assert_eq!(a.path(), plain.path());
        assert!(a.query().unwrap().starts_with("edge-check="));

        let with_query = Url::parse("https://lake.example/fda/ndc.parquet?v=1#frag").unwrap();
        let c = bust(&with_query);
        assert_eq!(c.fragment(), Some("frag"));
        let pairs: Vec<(String, String)> = c
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0], ("v".into(), "1".into()));
        assert_eq!(pairs[1].0, "edge-check");
    }

    #[test]
    fn resolve_handles_named_addresses_urls_and_reference_index() {
        let opts = Options {
            addresses: vec![
                "fda/ndc".into(),
                "census/naics_2022".into(),
                "fda/ndc".into(),
            ],
            lake: Some("https://lake.example/prefix".into()),
            catalog: None,
            reference_index: true,
            within: 120.0,
            interval: 10.0,
            timeout: 30.0,
            max_age: 60,
        };
        let agent = build_agent(Duration::from_secs(5));
        let urls: Vec<String> = resolve(&opts, &agent)
            .unwrap()
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            urls,
            vec![
                "https://lake.example/prefix/catalog/open.ducklake",
                "https://lake.example/prefix/catalog/reference-index.json.gz",
                "https://lake.example/prefix/fda/ndc.parquet",
                "https://lake.example/prefix/census/naics_2022.parquet",
            ]
        );

        let url_only = Options {
            addresses: vec!["https://lake.example/fda/ndc.parquet".into()],
            lake: Some("https://lake.example/".into()),
            catalog: None,
            reference_index: false,
            within: 120.0,
            interval: 10.0,
            timeout: 30.0,
            max_age: 60,
        };
        let urls: Vec<String> = resolve(&url_only, &agent)
            .unwrap()
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(urls, vec!["https://lake.example/fda/ndc.parquet"]);
    }

    #[test]
    fn resolve_refuses_missing_lake_for_dataset_address_and_invalid_inputs() {
        let no_lake = Options {
            addresses: vec!["fda/ndc".into()],
            lake: None,
            catalog: None,
            reference_index: false,
            within: 120.0,
            interval: 10.0,
            timeout: 30.0,
            max_age: 60,
        };
        let agent = build_agent(Duration::from_secs(5));
        let err = resolve(&no_lake, &agent).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("--lake"), "{err}");

        let nothing = Options {
            addresses: vec![],
            lake: None,
            catalog: None,
            reference_index: false,
            within: 120.0,
            interval: 10.0,
            timeout: 30.0,
            max_age: 60,
        };
        assert_eq!(resolve(&nothing, &agent).unwrap_err().exit_code(), 2);

        let bad_lake_query = Options {
            addresses: vec!["fda/ndc".into()],
            lake: Some("https://lake.example/?x=1".into()),
            catalog: None,
            reference_index: false,
            within: 120.0,
            interval: 10.0,
            timeout: 30.0,
            max_age: 60,
        };
        assert_eq!(resolve(&bad_lake_query, &agent).unwrap_err().exit_code(), 2);
    }

    #[test]
    fn duration_validation_refuses_non_positive_and_non_finite_values() {
        assert_eq!(
            parse_duration(0.0, "--within", true).unwrap(),
            Duration::ZERO
        );
        assert_eq!(
            parse_duration(-1.0, "--within", true)
                .unwrap_err()
                .exit_code(),
            2
        );
        assert_eq!(
            parse_duration(f64::NAN, "--within", true)
                .unwrap_err()
                .exit_code(),
            2
        );
        assert_eq!(
            parse_duration(f64::INFINITY, "--within", true)
                .unwrap_err()
                .exit_code(),
            2
        );
        assert_eq!(
            parse_duration(0.0, "--interval", false)
                .unwrap_err()
                .exit_code(),
            2
        );
        assert_eq!(
            parse_duration(0.0, "--timeout", false)
                .unwrap_err()
                .exit_code(),
            2
        );
    }

    #[test]
    fn scratch_directory_is_created_and_removed_on_drop() {
        let parent = tempfile::tempdir().unwrap();
        let created = {
            let scratch = Scratch::make_in(parent.path()).unwrap();
            let path = scratch.path().to_path_buf();
            assert!(path.is_dir());
            std::fs::write(path.join("open.ducklake"), b"data").unwrap();
            path
        };
        assert!(
            !created.exists(),
            "scratch directory must be removed on drop"
        );

        let err = Scratch::make_in(&parent.path().join("missing")).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("scratch folder"), "{err}");
    }

    fn serve_once(raw_response: &'static [u8]) -> Url {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(raw_response);
                let _ = stream.flush();
            }
        });
        Url::parse(&format!("http://127.0.0.1:{port}/catalog/open.ducklake")).unwrap()
    }

    #[test]
    fn download_origin_catalogue_refuses_non_200_truncated_and_unreachable() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("open.ducklake");
        let agent = build_agent(Duration::from_secs(5));

        let non_200 = serve_once(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
        let err = download_origin_catalogue(&agent, &non_200, &dest).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("HTTP 204"), "{err}");

        let truncated = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nshort");
        let err = download_origin_catalogue(&agent, &truncated, &dest).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("download failed"), "{err}");

        let closed_port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let unreachable = Url::parse(&format!(
            "http://127.0.0.1:{closed_port}/catalog/open.ducklake"
        ))
        .unwrap();
        let err = download_origin_catalogue(&agent, &unreachable, &dest).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("cannot read catalogue"), "{err}");
    }
}
