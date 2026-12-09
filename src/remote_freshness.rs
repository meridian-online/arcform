//! Remote asset freshness checks for selective execution.
//!
//! A step reading or producing a URL (`AssetKind::Remote`) has no bytes on disk to hash.
//! Instead of forcing every such step stale unconditionally, arc records the source's
//! validator (`ETag` and/or `Last-Modified`) when the step runs and checks it before the
//! next run:
//!
//! - `http://` and `https://` (feature `http-fetch`, enabled by default via `cli`): a
//!   conditional `HEAD` request carrying `If-None-Match` and/or `If-Modified-Since`,
//!   following redirects manually up to `MAX_REDIRECTS` without forwarding credentials.
//!   A `304 Not Modified` is fresh; a `2xx` is compared against the recorded validator
//!   (`ETag` first, `Last-Modified` when no `ETag` was recorded). On a redirect (`301`,
//!   `302`, `303`, `307`, `308` with a resolvable `Location`), if the first hop itself
//!   offers `ETag`, `X-Linked-ETag` or `Last-Modified`, that validator is used directly
//!   (matching `http_fetch`) without probing the redirect target.
//! - `s3://`, `s3a://`, `s3n://` (feature `opendal`): the object's `ETag` (falling back
//!   to `Last-Modified` if absent) through OpenDAL `stat()`.
//! - Any other scheme (`file://`, `hf://`, etc.), any glob URL, any response that is not
//!   `2xx`/`304`/valid redirect, any server offering neither validator, or any transport
//!   error yields no validator and leaves the step stale (keeps rerunning).

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde::{Deserialize, Serialize};

use crate::asset::StepAssets;
use crate::asset_kind::AssetKind;

/// Maximum redirect hops followed during an HTTP(S) `HEAD` probe (matches `http_fetch`).
#[cfg(feature = "http-fetch")]
const MAX_REDIRECTS: u32 = 5;

/// Header carrying the validator of the content a redirect points at (matches `http_fetch`).
#[cfg(feature = "http-fetch")]
const LINKED_ETAG: &str = "X-Linked-ETag";

/// Connection timeout for a freshness probe — a probe failure falls back safely to stale.
#[cfg(any(feature = "http-fetch", feature = "opendal"))]
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Whole-request timeout for a freshness probe.
#[cfg(any(feature = "http-fetch", feature = "opendal"))]
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Validator observed for one remote asset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RemoteValidator {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
}

impl RemoteValidator {
    /// True when neither `ETag` nor `Last-Modified` is present.
    pub(crate) fn is_empty(&self) -> bool {
        self.etag.is_none() && self.last_modified.is_none()
    }

    /// True when `observed` confirms the remote object has not changed since `self`.
    ///
    /// `ETag` is the primary validator: if the prior run recorded an `ETag`, the server
    /// must return the exact same `ETag` (a matching `Last-Modified` does not mask a
    /// changed or vanished `ETag`). `Last-Modified` is compared only when no `ETag` was
    /// recorded.
    pub(crate) fn matches(&self, observed: &RemoteValidator) -> bool {
        if let Some(ref prior_etag) = self.etag {
            observed.etag.as_deref() == Some(prior_etag.as_str())
        } else if let Some(ref prior_lm) = self.last_modified {
            observed.last_modified.as_deref() == Some(prior_lm.as_str())
        } else {
            false
        }
    }
}

/// The remote assets a step is answerable for, split into external reads (probed before
/// execution) and produced outputs (probed after execution).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StepRemoteAssets {
    /// Step has no remote assets to track.
    None,
    /// At least one remote asset has multiple raw case spellings in `declared_case` and
    /// cannot be certified; callers treat the step as stale.
    Ambiguous,
    /// Raw, case-preserved URLs to track.
    Urls {
        /// External remote reads (not produced by any step in the manifest).
        reads: Vec<String>,
        /// Remote outputs produced by this step.
        produces: Vec<String>,
    },
}

impl StepRemoteAssets {
    /// All tracked remote URLs for this step, sorted and deduplicated.
    pub(crate) fn all_urls(&self) -> BTreeSet<String> {
        match self {
            StepRemoteAssets::None | StepRemoteAssets::Ambiguous => BTreeSet::new(),
            StepRemoteAssets::Urls { reads, produces } => {
                reads.iter().chain(produces.iter()).cloned().collect()
            }
        }
    }
}

/// Collect the remote assets `step_assets` is answerable for, using each asset's raw
/// case-preserved spelling from `declared_case`.
pub(crate) fn step_remote_assets(
    step_assets: Option<&StepAssets>,
    all_produced: &HashSet<String>,
) -> StepRemoteAssets {
    let Some(assets) = step_assets else {
        return StepRemoteAssets::None;
    };

    let resolve_raw = |name: &String| -> Option<String> {
        match assets.declared_case.get(name) {
            Some(raws) if raws.len() == 1 => raws.iter().next().cloned(),
            Some(raws) if raws.len() > 1 => None,
            _ => Some(name.clone()),
        }
    };

    let mut produces = BTreeSet::new();
    for name in &assets.produces {
        if assets.declared_kind.get(name).copied() == Some(AssetKind::Remote) {
            let Some(raw) = resolve_raw(name) else {
                return StepRemoteAssets::Ambiguous;
            };
            produces.insert(raw);
        }
    }

    let mut reads = BTreeSet::new();
    for name in &assets.reads {
        if assets.declared_kind.get(name).copied() == Some(AssetKind::Remote)
            && !all_produced.contains(name.as_str())
        {
            let Some(raw) = resolve_raw(name) else {
                return StepRemoteAssets::Ambiguous;
            };
            reads.insert(raw);
        }
    }

    if reads.is_empty() && produces.is_empty() {
        StepRemoteAssets::None
    } else {
        StepRemoteAssets::Urls {
            reads: reads.into_iter().collect(),
            produces: produces.into_iter().collect(),
        }
    }
}

/// Serialise a step's remote validators for `_arcform_state.remote_state`.
///
/// An empty map serialises as `""`, matching the default column value for steps with no
/// remote assets (and for steps whose remote assets yielded no certifiable validator).
pub(crate) fn encode_remote_state(validators: &BTreeMap<String, RemoteValidator>) -> String {
    if validators.is_empty() {
        return String::new();
    }
    serde_json::to_string(validators).unwrap_or_default()
}

/// Parse `_arcform_state.remote_state`. Returns `None` on malformed JSON or any entry
/// carrying neither `ETag` nor `Last-Modified`, failing closed toward staleness.
pub(crate) fn decode_remote_state(raw: &str) -> Option<BTreeMap<String, RemoteValidator>> {
    if raw.is_empty() {
        return Some(BTreeMap::new());
    }
    let map: BTreeMap<String, RemoteValidator> = serde_json::from_str(raw).ok()?;
    if map.values().any(RemoteValidator::is_empty) {
        return None;
    }
    Some(map)
}

/// Probe a list of remote URLs unconditionally and return a map of their validators.
///
/// Returns `None` as soon as any URL fails to produce a validator, because a step with an
/// uncheckable remote asset cannot be certified fresh on the next run.
pub(crate) fn probe_urls(urls: &[String]) -> Option<BTreeMap<String, RemoteValidator>> {
    let mut out = BTreeMap::new();
    for url in urls {
        let validator = probe_url(url)?;
        out.insert(url.clone(), validator);
    }
    Some(out)
}

/// Whether the remote assets of a step are still fresh against `prior_raw` (from
/// `_arcform_state.remote_state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteFreshness {
    /// Every remote asset matched its prior validator (or the step has none and the prior
    /// state also had none).
    Fresh,
    /// At least one remote asset changed, disappeared, was added/removed, has no prior
    /// validator, or could not be checked.
    Stale,
    /// Prior validators cover every remote asset of the step, but network probing was
    /// skipped (`allow_network == false`, i.e. read-only `would_run`).
    Undecided,
}

/// Check remote freshness for one step against its prior `remote_state`.
pub(crate) fn check_step_remote_freshness(
    remote: &StepRemoteAssets,
    prior_raw: &str,
    allow_network: bool,
) -> RemoteFreshness {
    let Some(prior) = decode_remote_state(prior_raw) else {
        return RemoteFreshness::Stale;
    };

    match remote {
        StepRemoteAssets::None => {
            if prior.is_empty() {
                RemoteFreshness::Fresh
            } else {
                // A remote asset was removed from the step's declarations.
                RemoteFreshness::Stale
            }
        }
        StepRemoteAssets::Ambiguous => RemoteFreshness::Stale,
        StepRemoteAssets::Urls { .. } => {
            let urls = remote.all_urls();
            // Exact key-set match catches both newly added and removed remote assets,
            // as well as a prior run whose remote probe yielded no validator (empty map).
            if prior.len() != urls.len() || !urls.iter().all(|u| prior.contains_key(u)) {
                return RemoteFreshness::Stale;
            }
            if !allow_network {
                return RemoteFreshness::Undecided;
            }
            for url in &urls {
                let Some(expected) = prior.get(url) else {
                    return RemoteFreshness::Stale;
                };
                if !check_url_fresh(url, expected) {
                    return RemoteFreshness::Stale;
                }
            }
            RemoteFreshness::Fresh
        }
    }
}

/// Probe one remote URL unconditionally for its validator (`ETag` and/or `Last-Modified`).
pub(crate) fn probe_url(url: &str) -> Option<RemoteValidator> {
    let (scheme, rest) = url.split_once("://")?;
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" => probe_http(url),
        "s3" | "s3a" | "s3n" => probe_s3(rest),
        _ => None,
    }
}

/// Check whether one remote URL is unchanged relative to `prior`.
pub(crate) fn check_url_fresh(url: &str, prior: &RemoteValidator) -> bool {
    if prior.is_empty() {
        return false;
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" => check_http_fresh(url, prior),
        "s3" | "s3a" | "s3n" => check_s3_fresh(rest, prior),
        _ => false,
    }
}

// ── HTTP(S) probing via ureq ────────────────────────────────────────────────

#[cfg(feature = "http-fetch")]
fn http_agent() -> ureq::Agent {
    ureq::builder()
        .redirects(0)
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
}

#[cfg(feature = "http-fetch")]
fn parse_probeable_http_url(raw: &str) -> Option<url::Url> {
    let parsed = url::Url::parse(raw).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    // A glob in the URL path matches a set of objects rather than one resource. Query
    // strings (`?a=b`) are outside `parsed.path()`, so normal query URLs are unaffected.
    if parsed.path().contains(['*', '[']) {
        return None;
    }
    Some(parsed)
}

#[cfg(feature = "http-fetch")]
fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

#[cfg(feature = "http-fetch")]
fn resolve_redirect(base: &str, location: &str) -> Option<String> {
    let base_url = url::Url::parse(base).ok()?;
    // Never follow a redirect from a URL carrying embedded credentials.
    if !base_url.username().is_empty() || base_url.password().is_some() {
        return None;
    }
    let next = base_url.join(location).ok()?;
    if !matches!(next.scheme(), "http" | "https") {
        return None;
    }
    if !next.username().is_empty() || next.password().is_some() {
        return None;
    }
    Some(next.to_string())
}

#[cfg(feature = "http-fetch")]
fn validator_from_response(resp: &ureq::Response) -> Option<RemoteValidator> {
    let etag = resp
        .header("ETag")
        .or_else(|| resp.header(LINKED_ETAG))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let last_modified = resp
        .header("Last-Modified")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if etag.is_none() && last_modified.is_none() {
        None
    } else {
        Some(RemoteValidator {
            etag,
            last_modified,
        })
    }
}

#[cfg(feature = "http-fetch")]
fn probe_http(raw: &str) -> Option<RemoteValidator> {
    let _ = parse_probeable_http_url(raw)?;
    let agent = http_agent();
    let mut current = raw.to_string();
    let mut hop = 0u32;

    loop {
        let resp = agent
            .head(&current)
            .set(
                "User-Agent",
                &crate::user_agent::naming_caller(crate::ingress_meta::DEFAULT_UA),
            )
            .call()
            .ok()?;
        let status = resp.status();
        if (200..300).contains(&status) {
            return validator_from_response(&resp);
        }
        if is_redirect_status(status) {
            let location = resp.header("Location")?;
            let next = resolve_redirect(&current, location)?;
            if hop == 0
                && let Some(v) = validator_from_response(&resp)
            {
                return Some(v);
            }
            hop += 1;
            if hop > MAX_REDIRECTS {
                return None;
            }
            current = next;
            continue;
        }
        return None;
    }
}

#[cfg(feature = "http-fetch")]
fn check_http_fresh(raw: &str, prior: &RemoteValidator) -> bool {
    if parse_probeable_http_url(raw).is_none() {
        return false;
    }
    let agent = http_agent();
    let mut current = raw.to_string();
    let mut hop = 0u32;

    loop {
        let mut req = agent.head(&current).set(
            "User-Agent",
            &crate::user_agent::naming_caller(crate::ingress_meta::DEFAULT_UA),
        );
        if let Some(ref etag) = prior.etag {
            req = req.set("If-None-Match", etag);
        }
        if let Some(ref lm) = prior.last_modified {
            req = req.set("If-Modified-Since", lm);
        }

        let resp = match req.call() {
            Ok(resp) => resp,
            Err(ureq::Error::Status(304, _)) => return true,
            Err(_) => return false,
        };
        let status = resp.status();
        if status == 304 {
            return true;
        }
        if (200..300).contains(&status) {
            return validator_from_response(&resp).is_some_and(|obs| prior.matches(&obs));
        }
        if is_redirect_status(status) {
            let Some(location) = resp.header("Location") else {
                return false;
            };
            let Some(next) = resolve_redirect(&current, location) else {
                return false;
            };
            if hop == 0
                && let Some(obs) = validator_from_response(&resp)
            {
                return prior.matches(&obs);
            }
            hop += 1;
            if hop > MAX_REDIRECTS {
                return false;
            }
            current = next;
            continue;
        }
        return false;
    }
}

#[cfg(not(feature = "http-fetch"))]
fn probe_http(_raw: &str) -> Option<RemoteValidator> {
    None
}

#[cfg(not(feature = "http-fetch"))]
fn check_http_fresh(_raw: &str, _prior: &RemoteValidator) -> bool {
    false
}

// ── S3 / object-store probing via OpenDAL ───────────────────────────────────

/// Parse `<bucket>/<key>` from the part of an `s3://` (or `s3a://`, `s3n://`) URL after
/// `://`. Rejects empty buckets, empty or directory keys, glob metacharacters, leading
/// slashes, empty segments, `.` and `..`.
#[cfg(any(feature = "opendal", test))]
fn parse_s3_url(rest: &str) -> Option<(&str, &str)> {
    let (bucket, key) = rest.split_once('/')?;
    if bucket.is_empty() || bucket.contains(['*', '?', '[', '\\']) {
        return None;
    }
    if key.is_empty() || key.starts_with('/') || key.ends_with('/') {
        return None;
    }
    if key.contains(['*', '?', '[']) {
        return None;
    }
    if key
        .split('/')
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }
    Some((bucket, key))
}

#[cfg(feature = "opendal")]
fn probe_s3_with_builder(builder: opendal::services::S3, key: &str) -> Option<RemoteValidator> {
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .ok()?;
    let transport = opendal_http_transport_reqwest::ReqwestTransport::new(client);
    let op = opendal::Operator::new(builder).ok()?.with_context(
        opendal::OperationContext::new()
            .with_http_transport(opendal::HttpTransporter::new(transport)),
    );

    let key = key.to_string();
    let run_stat = move || -> Option<opendal::Metadata> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        rt.block_on(op.stat(&key)).ok()
    };

    let meta = if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|s| s.spawn(run_stat).join().ok().flatten())?
    } else {
        run_stat()?
    };

    if !meta.is_file() {
        return None;
    }

    let etag = meta
        .etag()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let last_modified = meta.last_modified().map(|ts| ts.to_string());
    if etag.is_none() && last_modified.is_none() {
        None
    } else {
        Some(RemoteValidator {
            etag,
            last_modified,
        })
    }
}

#[cfg(feature = "opendal")]
fn probe_s3(rest: &str) -> Option<RemoteValidator> {
    let (bucket, key) = parse_s3_url(rest)?;
    let builder = opendal::services::S3::default().bucket(bucket);
    probe_s3_with_builder(builder, key)
}

#[cfg(feature = "opendal")]
fn check_s3_fresh(rest: &str, prior: &RemoteValidator) -> bool {
    probe_s3(rest).is_some_and(|obs| prior.matches(&obs))
}

#[cfg(not(feature = "opendal"))]
fn probe_s3(_rest: &str) -> Option<RemoteValidator> {
    None
}

#[cfg(not(feature = "opendal"))]
fn check_s3_fresh(_rest: &str, _prior: &RemoteValidator) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validator_matches_prefers_etag_over_last_modified() {
        let prior = RemoteValidator {
            etag: Some("\"v1\"".to_string()),
            last_modified: Some("Mon, 01 Jan 2026 00:00:00 GMT".to_string()),
        };
        let same_etag_diff_lm = RemoteValidator {
            etag: Some("\"v1\"".to_string()),
            last_modified: Some("Tue, 02 Jan 2026 00:00:00 GMT".to_string()),
        };
        let diff_etag_same_lm = RemoteValidator {
            etag: Some("\"v2\"".to_string()),
            last_modified: Some("Mon, 01 Jan 2026 00:00:00 GMT".to_string()),
        };
        let dropped_etag_same_lm = RemoteValidator {
            etag: None,
            last_modified: Some("Mon, 01 Jan 2026 00:00:00 GMT".to_string()),
        };

        assert!(prior.matches(&same_etag_diff_lm));
        assert!(
            !prior.matches(&diff_etag_same_lm),
            "a changed ETag must not be masked by an unchanged Last-Modified"
        );
        assert!(
            !prior.matches(&dropped_etag_same_lm),
            "a vanished ETag must not silently fall back to Last-Modified"
        );
    }

    #[test]
    fn validator_matches_uses_last_modified_when_no_etag_was_recorded() {
        let prior = RemoteValidator {
            etag: None,
            last_modified: Some("Mon, 01 Jan 2026 00:00:00 GMT".to_string()),
        };
        assert!(prior.matches(&RemoteValidator {
            etag: None,
            last_modified: Some("Mon, 01 Jan 2026 00:00:00 GMT".to_string()),
        }));
        assert!(!prior.matches(&RemoteValidator {
            etag: None,
            last_modified: Some("Tue, 02 Jan 2026 00:00:00 GMT".to_string()),
        }));
    }

    #[test]
    fn decode_rejects_malformed_or_empty_validator_entries() {
        assert_eq!(decode_remote_state(""), Some(BTreeMap::new()));
        assert!(decode_remote_state("not json").is_none());
        assert!(decode_remote_state(r#"{"https://x/a.csv":{}}"#).is_none());
    }

    #[test]
    fn parse_s3_url_rejects_globs_prefixes_and_traversal_segments() {
        assert_eq!(
            parse_s3_url("my-bucket/dir/data.parquet"),
            Some(("my-bucket", "dir/data.parquet"))
        );
        for bad in [
            "my-bucket",
            "my-bucket/",
            "my-bucket/dir/",
            "/dir/file.parquet",
            "my-bucket//file.parquet",
            "my-bucket/dir/../file.parquet",
            "my-bucket/./file.parquet",
            "my-bucket/dir/*.parquet",
            "my-bucket/dir/part-?.parquet",
            "my-bucket/dir/[0-9].parquet",
        ] {
            assert!(parse_s3_url(bad).is_none(), "must reject {bad}");
        }
    }

    #[test]
    fn check_step_remote_freshness_respects_offline_would_run() {
        let remote = StepRemoteAssets::Urls {
            reads: vec!["https://example.invalid/a.csv".to_string()],
            produces: vec![],
        };
        let mut prior = BTreeMap::new();
        prior.insert(
            "https://example.invalid/a.csv".to_string(),
            RemoteValidator {
                etag: Some("\"v1\"".to_string()),
                last_modified: None,
            },
        );
        let encoded = encode_remote_state(&prior);

        // Offline mode must not hit the network and must report Undecided when prior
        // validators cover the step's remote assets.
        assert_eq!(
            check_step_remote_freshness(&remote, &encoded, false),
            RemoteFreshness::Undecided
        );
        // Without a prior validator, offline mode already knows the step is stale.
        assert_eq!(
            check_step_remote_freshness(&remote, "", false),
            RemoteFreshness::Stale
        );
        // Removing a remote asset invalidates the prior remote state.
        assert_eq!(
            check_step_remote_freshness(&StepRemoteAssets::None, &encoded, false),
            RemoteFreshness::Stale
        );
    }

    #[cfg(feature = "http-fetch")]
    mod http_tests {
        use super::*;
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };

        struct ResponseSpec {
            status: u16,
            reason: &'static str,
            headers: Vec<(String, String)>,
            honour_conditionals: bool,
        }

        struct TestServer {
            addr: String,
            hits: Arc<AtomicUsize>,
            requests: Arc<Mutex<Vec<String>>>,
            routes: Arc<Mutex<BTreeMap<String, ResponseSpec>>>,
        }

        impl TestServer {
            fn start(routes: BTreeMap<String, ResponseSpec>) -> Self {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = format!("http://{}", listener.local_addr().unwrap());
                let hits = Arc::new(AtomicUsize::new(0));
                let requests = Arc::new(Mutex::new(Vec::new()));
                let routes = Arc::new(Mutex::new(routes));

                let hits_bg = Arc::clone(&hits);
                let reqs_bg = Arc::clone(&requests);
                let routes_bg = Arc::clone(&routes);
                std::thread::spawn(move || {
                    for stream in listener.incoming().flatten() {
                        let mut stream = stream;
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        if n == 0 {
                            continue;
                        }
                        let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                        hits_bg.fetch_add(1, Ordering::SeqCst);
                        reqs_bg.lock().unwrap().push(raw.clone());

                        let path = raw
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let mut if_none_match = None;
                        let mut if_modified_since = None;
                        for line in raw.lines().skip(1) {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("if-none-match") {
                                    if_none_match = Some(v.trim().to_string());
                                } else if k.eq_ignore_ascii_case("if-modified-since") {
                                    if_modified_since = Some(v.trim().to_string());
                                }
                            }
                        }

                        let reply = {
                            let map = routes_bg.lock().unwrap();
                            if let Some(spec) = map.get(path) {
                                let etag = spec
                                    .headers
                                    .iter()
                                    .find(|(k, _)| {
                                        k.eq_ignore_ascii_case("etag")
                                            || k.eq_ignore_ascii_case("x-linked-etag")
                                    })
                                    .map(|(_, v)| v.as_str());
                                let lm = spec
                                    .headers
                                    .iter()
                                    .find(|(k, _)| k.eq_ignore_ascii_case("last-modified"))
                                    .map(|(_, v)| v.as_str());
                                let not_modified = spec.honour_conditionals
                                    && (matches!((if_none_match.as_deref(), etag), (Some(a), Some(b)) if a == b)
                                        || (if_none_match.is_none()
                                            && matches!((if_modified_since.as_deref(), lm), (Some(a), Some(b)) if a == b)));
                                if not_modified {
                                    "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n"
                                        .to_string()
                                } else {
                                    let mut r =
                                        format!("HTTP/1.1 {} {}\r\n", spec.status, spec.reason);
                                    for (k, v) in &spec.headers {
                                        r.push_str(&format!("{k}: {v}\r\n"));
                                    }
                                    r.push_str("Connection: close\r\n\r\n");
                                    r
                                }
                            } else {
                                "HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n".to_string()
                            }
                        };
                        let _ = stream.write_all(reply.as_bytes());
                    }
                });

                TestServer {
                    addr,
                    hits,
                    requests,
                    routes,
                }
            }

            fn url(&self, path: &str) -> String {
                format!("{}{}", self.addr, path)
            }
        }

        #[test]
        fn http_etag_conditional_304_and_change_detection() {
            let mut routes = BTreeMap::new();
            routes.insert(
                "/data.csv".to_string(),
                ResponseSpec {
                    status: 200,
                    reason: "OK",
                    headers: vec![("ETag".into(), "\"v1\"".into())],
                    honour_conditionals: true,
                },
            );
            let server = TestServer::start(routes);
            let url = server.url("/data.csv");

            let v = probe_url(&url).expect("ETag captured");
            assert_eq!(v.etag.as_deref(), Some("\"v1\""));
            assert!(check_url_fresh(&url, &v), "304 confirms unchanged");

            // Confirm the conditional header was actually sent on HEAD.
            let last_req = server.requests.lock().unwrap().last().unwrap().clone();
            assert!(last_req.starts_with("HEAD /data.csv "));
            assert!(
                last_req
                    .to_ascii_lowercase()
                    .contains("if-none-match: \"v1\""),
                "{last_req}"
            );

            // Mutate server ETag: now stale.
            server
                .routes
                .lock()
                .unwrap()
                .get_mut("/data.csv")
                .unwrap()
                .headers = vec![("ETag".into(), "\"v2\"".into())];
            assert!(!check_url_fresh(&url, &v), "new ETag is stale");
        }

        #[test]
        fn http_last_modified_and_server_ignoring_conditionals() {
            let mut routes = BTreeMap::new();
            routes.insert(
                "/data.csv?year=2026".to_string(),
                ResponseSpec {
                    status: 200,
                    reason: "OK",
                    headers: vec![(
                        "Last-Modified".into(),
                        "Mon, 01 Jan 2026 00:00:00 GMT".into(),
                    )],
                    honour_conditionals: false,
                },
            );
            let server = TestServer::start(routes);
            let url = server.url("/data.csv?year=2026");

            let v = probe_url(&url).expect("Last-Modified captured (query string allowed)");
            assert_eq!(v.etag, None);
            assert_eq!(
                v.last_modified.as_deref(),
                Some("Mon, 01 Jan 2026 00:00:00 GMT")
            );
            assert!(
                check_url_fresh(&url, &v),
                "matching Last-Modified on 200 OK is fresh"
            );

            server
                .routes
                .lock()
                .unwrap()
                .get_mut("/data.csv?year=2026")
                .unwrap()
                .headers = vec![(
                "Last-Modified".into(),
                "Tue, 02 Jan 2026 00:00:00 GMT".into(),
            )];
            assert!(!check_url_fresh(&url, &v), "newer Last-Modified is stale");
        }

        #[test]
        fn http_without_validators_or_3xx_without_location_yields_none() {
            let mut routes = BTreeMap::new();
            routes.insert(
                "/plain.csv".to_string(),
                ResponseSpec {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    honour_conditionals: false,
                },
            );
            routes.insert(
                "/bad-redirect".to_string(),
                ResponseSpec {
                    status: 302,
                    reason: "Found",
                    headers: vec![("ETag".into(), "\"bogus\"".into())],
                    honour_conditionals: false,
                },
            );
            routes.insert(
                "/multiple".to_string(),
                ResponseSpec {
                    status: 300,
                    reason: "Multiple Choices",
                    headers: vec![("ETag".into(), "\"bogus\"".into())],
                    honour_conditionals: false,
                },
            );
            let server = TestServer::start(routes);

            assert!(probe_url(&server.url("/plain.csv")).is_none());
            assert!(
                probe_url(&server.url("/bad-redirect")).is_none(),
                "302 without Location is not a valid redirect or 2xx"
            );
            assert!(
                probe_url(&server.url("/multiple")).is_none(),
                "300 is not a 2xx"
            );
            assert!(
                probe_url(&server.url("/data/*.csv")).is_none(),
                "glob in HTTP path is never probed"
            );
        }

        #[test]
        fn http_redirect_with_linked_etag_and_plain_redirect_both_work() {
            let mut routes = BTreeMap::new();
            routes.insert(
                "/linked".to_string(),
                ResponseSpec {
                    status: 302,
                    reason: "Found",
                    headers: vec![
                        ("Location".into(), "/blob".into()),
                        ("X-Linked-ETag".into(), "\"linked-1\"".into()),
                    ],
                    honour_conditionals: true,
                },
            );
            routes.insert(
                "/plain-redir".to_string(),
                ResponseSpec {
                    status: 302,
                    reason: "Found",
                    headers: vec![("Location".into(), "/blob".into())],
                    honour_conditionals: false,
                },
            );
            routes.insert(
                "/blob".to_string(),
                ResponseSpec {
                    status: 200,
                    reason: "OK",
                    headers: vec![("ETag".into(), "\"blob-1\"".into())],
                    honour_conditionals: true,
                },
            );
            let server = TestServer::start(routes);

            // Linked redirect uses hop 0's validator without hitting /blob.
            let linked_v = probe_url(&server.url("/linked")).expect("X-Linked-ETag captured");
            assert_eq!(linked_v.etag.as_deref(), Some("\"linked-1\""));
            assert_eq!(server.hits.load(Ordering::SeqCst), 1);
            assert!(check_url_fresh(&server.url("/linked"), &linked_v));
            assert_eq!(server.hits.load(Ordering::SeqCst), 2);

            // Plain redirect follows to /blob and uses /blob's validator.
            let plain_v = probe_url(&server.url("/plain-redir")).expect("target ETag captured");
            assert_eq!(plain_v.etag.as_deref(), Some("\"blob-1\""));
            assert!(check_url_fresh(&server.url("/plain-redir"), &plain_v));
        }

        #[test]
        fn http_redirect_never_follows_credentialed_url() {
            let mut routes = BTreeMap::new();
            routes.insert(
                "/secret".to_string(),
                ResponseSpec {
                    status: 302,
                    reason: "Found",
                    headers: vec![("Location".into(), "/blob".into())],
                    honour_conditionals: false,
                },
            );
            routes.insert(
                "/blob".to_string(),
                ResponseSpec {
                    status: 200,
                    reason: "OK",
                    headers: vec![("ETag".into(), "\"blob-1\"".into())],
                    honour_conditionals: false,
                },
            );
            let server = TestServer::start(routes);
            let cred_url = server
                .url("/secret")
                .replacen("http://", "http://user:pass@", 1);
            assert!(
                probe_url(&cred_url).is_none(),
                "must not follow redirect carrying credentials"
            );
        }
    }

    #[cfg(feature = "opendal")]
    mod opendal_tests {
        use super::*;
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        fn start_mock_s3(etag: Arc<Mutex<Option<String>>>) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let mut stream = stream;
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        continue;
                    }
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    let path = raw
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let reply = if path == "/test-bucket/data/file.parquet" {
                        match etag.lock().unwrap().clone() {
                            Some(e) => format!(
                                "HTTP/1.1 200 OK\r\nETag: {e}\r\nContent-Length: 42\r\nConnection: close\r\n\r\n"
                            ),
                            None => {
                                "HTTP/1.1 200 OK\r\nContent-Length: 42\r\nConnection: close\r\n\r\n"
                                    .to_string()
                            }
                        }
                    } else {
                        "HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n".to_string()
                    };
                    let _ = stream.write_all(reply.as_bytes());
                }
            });
            endpoint
        }

        #[test]
        fn s3_stat_captures_etag_and_detects_change() {
            let etag = Arc::new(Mutex::new(Some("\"abc123\"".to_string())));
            let endpoint = start_mock_s3(Arc::clone(&etag));

            let builder = || {
                opendal::services::S3::default()
                    .bucket("test-bucket")
                    .region("us-east-1")
                    .endpoint(&endpoint)
                    .access_key_id("test")
                    .secret_access_key("test")
                    .disable_config_load()
                    .disable_ec2_metadata()
            };

            let v1 = probe_s3_with_builder(builder(), "data/file.parquet")
                .expect("OpenDAL stat returns ETag");
            assert_eq!(v1.etag.as_deref(), Some("\"abc123\""));

            let v1_again = probe_s3_with_builder(builder(), "data/file.parquet").unwrap();
            assert!(v1.matches(&v1_again), "unchanged S3 ETag matches");

            *etag.lock().unwrap() = Some("\"def456\"".to_string());
            let v2 = probe_s3_with_builder(builder(), "data/file.parquet").unwrap();
            assert!(!v1.matches(&v2), "changed S3 ETag is stale");

            // Missing object returns None.
            assert!(probe_s3_with_builder(builder(), "data/missing.parquet").is_none());

            // Object with neither ETag nor Last-Modified returns None.
            *etag.lock().unwrap() = None;
            assert!(probe_s3_with_builder(builder(), "data/file.parquet").is_none());
        }
    }
}
