//! html_link_discover (ingress) — the "list what's there" primitive: GET an index
//! page, regex-pluck the hrefs matching `pattern`, absolutise them against the page
//! URL, de-dup preserving document order, and emit a newline-delimited URL list as
//! a first-class produced asset.
//!
//! This is the discovery half of the SEC N-CEN pull (scripts/fetch_ncen.sh): the
//! SEC "Form N-CEN Data Sets" page lists each quarter's zip as a root-relative href
//! (`/files/dera/data/…ncen_2024q1.zip`); this op turns that page into the list of
//! absolute zip URLs a downstream fetch fans out over. Same default UA as http_fetch
//! (SEC 403s a missing UA); a Protocol `User-Agent` in `headers` overrides it.
//!
//! NOTE (byte-equivalence): this + archive_extract are unit-verified building blocks;
//! they do NOT by themselves retire fetch_ncen.sh end-to-end, because the engine has
//! no fan-out step that maps over the discovered-quarters URL list yet. That fan-out
//! is separate work; here we produce the complete list.

use std::collections::BTreeMap;
#[cfg(feature = "http-fetch")]
use std::path::PathBuf;

use serde::Deserialize;
use serde_yaml::Value;

use crate::engine::StepOutput;
use crate::error::{Error, Result};

#[cfg(feature = "http-fetch")]
use super::fetch_failed;
#[cfg(feature = "http-fetch")]
use super::headers_env::resolve_headers_env;
use super::headers_env::{HeaderSecret, headers_env_requirements, validate_headers_and_env};
#[cfg(feature = "http-fetch")]
use super::http_fetch::{MAX_REDIRECTS, join_location, request_headers};
#[cfg(not(feature = "http-fetch"))]
use super::transport_missing;
use super::{OpAssets, OpContext, Operator};

// Gated with `http_fetch` (both are ureq-backed ingress ops); see the reachability
// note in `http_fetch.rs`. The pure URL helpers below (`url_origin`,
// `absolutise`, `discover_links`, …) are ungated — they carry no ureq and their
// unit tests run in every build.
pub(super) struct HtmlLinkDiscover;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct HtmlLinkDiscoverConfig {
    /// Index page to fetch (http/https).
    url: String,
    /// Regex tested (unanchored) against each raw `href` value; matches are kept.
    pattern: String,
    /// Destination URL-list path (newline-delimited), relative to the manifest dir.
    out: String,
    /// Extra non-secret request headers. A default `User-Agent` is set unless overridden here.
    #[serde(default)]
    pub(super) headers: BTreeMap<String, String>,
    /// Secret-backed request headers resolved at run time from declared environment variables.
    #[serde(default)]
    pub(super) headers_env: BTreeMap<String, HeaderSecret>,
}

impl HtmlLinkDiscoverConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("html_link_discover: invalid `with:` config: {}", e))
        })?;
        validate_headers_and_env("html_link_discover", &cfg.headers, &cfg.headers_env)?;
        super::table_cells::check_fetch_dest("html_link_discover", "out", &cfg.out)?;
        Ok(cfg)
    }

    /// Compile `pattern`, mapping a bad regex to a load-time validation error.
    pub(super) fn compiled_pattern(&self) -> Result<regex::Regex> {
        regex::Regex::new(&self.pattern).map_err(|e| {
            Error::ManifestValidation(format!(
                "html_link_discover: invalid `pattern` regex '{}': {}",
                self.pattern, e
            ))
        })
    }
}

/// The origin (`scheme://authority`) of an absolute URL, or `None` if `url` isn't one.
fn url_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme.is_empty() {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return None;
    }
    Some(format!("{}://{}", scheme, authority))
}

/// The RFC-3986 directory base of a page URL — the URL up to and including the last
/// `/` of its path (query/fragment stripped) — that a bare relative href resolves
/// against. Falls back to `origin/` when the path has no slash.
fn url_dir_base(page_url: &str) -> Option<String> {
    let origin = url_origin(page_url)?;
    let rest = &page_url[origin.len()..];
    let path = rest.split(['?', '#']).next().unwrap_or("");
    match path.rfind('/') {
        Some(i) => Some(format!("{}{}", origin, &path[..=i])),
        None => Some(format!("{}/", origin)),
    }
}

/// Whether `s` begins with a URL scheme (`http:`, `mailto:`, …) per RFC-3986.
fn href_has_scheme(s: &str) -> bool {
    match s.find(':') {
        None | Some(0) => false,
        Some(i) => {
            let scheme = &s[..i];
            scheme
                .chars()
                .next()
                .map(|c| c.is_ascii_alphabetic())
                .unwrap_or(false)
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        }
    }
}

/// Absolutise an `href` against the page URL. Handles absolute URLs (kept verbatim),
/// protocol-relative (`//host/…`), root-relative (`/path` → page origin), and
/// path-relative (resolved against the page's directory base). Returns `None` for
/// empty or fragment-only hrefs.
pub(super) fn absolutise(page_url: &str, href: &str) -> Option<String> {
    let h = href.trim();
    if h.is_empty() || h.starts_with('#') {
        return None;
    }
    if href_has_scheme(h) {
        return Some(h.to_string());
    }
    if let Some(rest) = h.strip_prefix("//") {
        let scheme = page_url.split("://").next()?;
        if scheme.is_empty() || scheme == page_url {
            return None;
        }
        return Some(format!("{}://{}", scheme, rest));
    }
    if h.starts_with('/') {
        return Some(format!("{}{}", url_origin(page_url)?, h));
    }
    Some(format!("{}{}", url_dir_base(page_url)?, h))
}

/// Extract every `href` in `html` whose value matches `pattern`, absolutise it
/// against `page_url`, and return the list de-duplicated in document order. `limit`
/// caps the number of distinct URLs returned (the `head -n N` of fetch_ncen.sh).
pub(super) fn discover_links(
    html: &str,
    page_url: &str,
    pattern: &regex::Regex,
    limit: Option<usize>,
) -> Vec<String> {
    // Quoted href forms only (`href="…"` / `href='…'`) — unquoted attributes are
    // rare in the gov index pages this targets.
    let href_re = regex::Regex::new(r#"(?i)href\s*=\s*["']([^"']*)["']"#)
        .expect("static href regex is valid");
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for cap in href_re.captures_iter(html) {
        let href = &cap[1];
        if !pattern.is_match(href) {
            continue;
        }
        let Some(abs) = absolutise(page_url, href) else {
            continue;
        };
        if seen.insert(abs.clone()) {
            out.push(abs);
            if let Some(l) = limit
                && out.len() >= l
            {
                break;
            }
        }
    }
    out
}

impl Operator for HtmlLinkDiscover {
    fn name(&self) -> &'static str {
        "html_link_discover"
    }

    fn ingress(&self) -> bool {
        true
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = HtmlLinkDiscoverConfig::parse(with)?;
        cfg.compiled_pattern()?; // fail fast on a bad regex at manifest load
        // The network source is not a graph node; only the local URL list is.
        let mut assets = OpAssets::default();
        assets.record_produces(cfg.out.clone(), crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn required_secrets(&self, with: &Value) -> Result<Vec<crate::secrets::SecretRequirement>> {
        let cfg = HtmlLinkDiscoverConfig::parse(with)?;
        Ok(headers_env_requirements(&cfg.headers_env))
    }

    #[cfg(not(feature = "http-fetch"))]
    fn missing_feature(&self) -> Option<&'static str> {
        Some("http-fetch")
    }

    #[cfg(not(feature = "http-fetch"))]
    fn run(&self, _with: &Value, _ctx: &OpContext) -> Result<StepOutput> {
        Err(transport_missing(
            "html_link_discover",
            "html_link_discover",
            "http-fetch",
        ))
    }

    #[cfg(feature = "http-fetch")]
    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = HtmlLinkDiscoverConfig::parse(with)?;
        let pattern = cfg.compiled_pattern()?;
        super::packaged_script::refuse_protected_writes(
            "html_link_discover",
            &[("out", &cfg.out)],
            ctx.dir,
        )?;
        let secret_headers = resolve_headers_env(&cfg.headers_env, ctx)?;
        let out = ctx.dir.join(&cfg.out);
        if let Some(parent) = out.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        // Follow redirects manually so every secret-backed header is dropped on hop > 0.
        let agent = ureq::builder().redirects(0).build();
        let mut url = cfg.url.clone();
        let mut hop = 0u32;
        let resp = loop {
            let mut req = agent.get(&url);
            for (k, v) in request_headers(&cfg.headers, &secret_headers, hop == 0) {
                req = req.set(&k, &v);
            }
            let resp = req
                .call()
                .map_err(|e| fetch_failed(format!("html_link_discover: GET {}: {}", cfg.url, e)))?;
            let location = resp.header("Location").map(str::to_string);
            match location {
                Some(loc) if (300..400).contains(&resp.status()) => {
                    hop += 1;
                    if hop > MAX_REDIRECTS {
                        return Err(fetch_failed(format!(
                            "html_link_discover: GET {}: more than {} redirects",
                            cfg.url, MAX_REDIRECTS
                        )));
                    }
                    url = join_location(&url, &loc).ok_or_else(|| {
                        fetch_failed(format!(
                            "html_link_discover: GET {}: unresolvable redirect to {}",
                            cfg.url, loc
                        ))
                    })?;
                }
                _ => break resp,
            }
        };
        if !(200..300).contains(&resp.status()) {
            return Err(fetch_failed(format!(
                "html_link_discover: GET {}: unexpected status {} (missing Location on redirect)",
                cfg.url,
                resp.status()
            )));
        }
        let body = resp
            .into_string()
            .map_err(|e| fetch_failed(format!("html_link_discover: read {}: {}", cfg.url, e)))?;

        let links = discover_links(&body, &url, &pattern, None);
        let mut payload = String::new();
        for l in &links {
            payload.push_str(l);
            payload.push('\n');
        }

        // Atomic write: sibling `.part`, then rename — a killed run never leaves a
        // half-written list that looks complete.
        let mut tmp_os = out.clone().into_os_string();
        tmp_os.push(".part");
        let tmp = PathBuf::from(tmp_os);
        crate::new_file::create_new_file(&tmp)
            .and_then(|mut file| std::io::Write::write_all(&mut file, payload.as_bytes()))
            .map_err(|e| {
                fetch_failed(format!(
                    "html_link_discover: write {}: {}",
                    tmp.display(),
                    e
                ))
            })?;
        std::fs::rename(&tmp, &out).map_err(|e| {
            fetch_failed(format!(
                "html_link_discover: rename {}: {}",
                out.display(),
                e
            ))
        })?;

        Ok(StepOutput {
            stderr: String::new(),
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}
