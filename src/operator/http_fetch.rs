//! http_fetch (ingress) — the curl/wget of the catalog: an authenticated GET
//! streamed atomically to `out`, with a **content-freshness contract**.
//!
//! Built on **ureq** — already an arcform dependency, blocking, ~0 transitive
//! weight, http/https only. Resilience (retry + backoff) comes from the ENGINE's
//! step-retry loop, which already wraps every op run via `defaults.retry`. A
//! default User-Agent is always set (gov registries — SEC — 403 a missing UA) and
//! any `headers` the Protocol supplies are layered on top.
//!
//! The one thing `command: curl` can't give cleanly, and the reason this operator
//! is worth owning: the **freshness contract** ([`crate::ingress_meta`]). Every
//! fetch records the remote identity (ETag / Last-Modified / sha256) in a sidecar
//! `<out>.arcmeta`; the next run replays it as an `If-None-Match` conditional
//! request, so an unchanged 127 MB remote answers `304` and is not re-downloaded.
//! The validator recorded is the first hop's where that hop offers one, and the
//! last hop's otherwise — see the redirect loop in `run`.
//! Paired with the `fresh` precondition (which HEAD-probes the same sidecar), a
//! step re-runs — and propagates downstream — only when the remote actually
//! changed: content-addressed ingress, not the clock-based mtime `modified_after`.
//! This is the workhorse that retires `fetch_edgar`/`fetch_gleif` and the SEC fetch.
//!
//! REACHABILITY (2026-07-24). This operator, `html_link_discover`, and the `fresh`
//! precondition are the crate's only ureq users, and ureq is the only runtime-linked
//! consumer of the rustls/ring TLS stack. None of them is reachable through the
//! published library surface — `arcform::spec` exports the spec loader alone (src/lib.rs);
//! the engine, the operator catalog, and this operator are all private. A pipeline is
//! only ever run through the `arc` CLI. So a crate linking arc with
//! `default-features = false` — brightfield's desktop shell, which wants only the spec
//! loader — cannot call this path, yet before this gating still compiled ureq (and
//! rustls + ring) into its binary as dead weight. The path is therefore gated behind
//! `http-fetch` (Cargo.toml), which `cli` pulls in; a no-CLI consumer drops ureq and
//! its whole TLS stack from the build. (DuckDB still links in via the private engine,
//! which is a separate, larger surface — out of scope here.)

use std::collections::BTreeMap;
#[cfg(feature = "http-fetch")]
use std::path::{Path, PathBuf};
#[cfg(feature = "http-fetch")]
use std::time::Duration;

use serde::Deserialize;
use serde_yaml::Value;

use crate::engine::StepOutput;
#[cfg(feature = "http-fetch")]
use crate::error::Answer;
use crate::error::{Error, Result};

#[cfg(any(feature = "http-fetch", test))]
use super::fetch_failed;
#[cfg(feature = "http-fetch")]
use super::headers_env::resolve_headers_env;
use super::headers_env::{HeaderSecret, headers_env_requirements, validate_headers_and_env};
#[cfg(not(feature = "http-fetch"))]
use super::transport_missing;
use super::{OpAssets, OpContext, Operator, table_cells};
#[cfg(feature = "http-fetch")]
use super::{now_unix, source_answered};

pub(super) struct HttpFetch;

/// The request `http_fetch` makes. `GET` downloads a file under the freshness contract;
/// every other method sends a body to be answered, and its reply is kept as it comes.
#[derive(Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
#[serde(rename_all = "UPPERCASE")]
pub(super) enum HttpMethod {
    #[default]
    Get,
    Post,
    Put,
    Patch,
}

impl HttpMethod {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            HttpMethod::Get => "GET",
            HttpMethod::Post => "POST",
            HttpMethod::Put => "PUT",
            HttpMethod::Patch => "PATCH",
        }
    }
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct HttpFetchConfig {
    /// Source URL (http/https).
    pub(super) url: String,
    /// Destination path, relative to the manifest directory. Written atomically.
    pub(super) out: String,
    /// Extra non-secret request headers. A default `User-Agent` is set unless overridden here.
    #[serde(default)]
    pub(super) headers: BTreeMap<String, String>,
    /// Secret-backed request headers resolved at run time from declared environment variables.
    #[serde(default)]
    pub(super) headers_env: BTreeMap<String, HeaderSecret>,
    /// The artifact's SHA-256, pinned by the Protocol. Naming the bytes is the one
    /// thing that lets the fetch skip revalidation: a run cannot disagree with an
    /// origin it never asks, and the manifest has said which bytes it wants.
    #[serde(default)]
    pub(super) sha256: Option<String>,
    /// The request method.
    #[serde(default)]
    pub(super) method: HttpMethod,
    /// The request body, sent as written.
    #[serde(default)]
    pub(super) body: Option<String>,
    /// A file whose bytes are the request body, relative to the manifest directory.
    #[serde(default)]
    pub(super) body_file: Option<String>,
}

impl HttpFetchConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("http_fetch: invalid `with:` config: {}", e))
        })?;
        validate_headers_and_env("http_fetch", &cfg.headers, &cfg.headers_env)?;
        let refused = |why: &str| Err(Error::ManifestValidation(format!("http_fetch: {why}")));
        if cfg.body.is_some() && cfg.body_file.is_some() {
            return refused("give the request `body` or `body_file`, not both");
        }
        if cfg.method == HttpMethod::Get && (cfg.body.is_some() || cfg.body_file.is_some()) {
            return refused("a GET request carries no body; set `method: POST` to send one");
        }
        table_cells::check_fetch_dest("http_fetch", "out", &cfg.out)?;
        if let Some(file) = &cfg.body_file {
            table_cells::check_relative_path("http_fetch", "body_file", file)?;
        }
        Ok(cfg)
    }

    /// The bytes sent as the request body, read from `body_file` when it names them.
    #[cfg(any(feature = "http-fetch", test))]
    fn body_bytes(&self, ctx: &OpContext) -> Result<Vec<u8>> {
        match (&self.body, &self.body_file) {
            (Some(text), _) => Ok(text.clone().into_bytes()),
            (None, Some(file)) => {
                let from = table_cells::ready_source("http_fetch", "body_file", ctx, file)?;
                std::fs::read(from)
                    .map_err(|e| fetch_failed(format!("http_fetch: read `body_file` {file}: {e}")))
            }
            (None, None) => Ok(Vec::new()),
        }
    }

    /// The pinned digest, normalised, or a manifest error naming the bad value — a
    /// pin that cannot match anything is a typo, and a typo that reads as "always
    /// re-download" would be the worst of both.
    pub(super) fn pinned_digest(&self) -> Result<Option<String>> {
        match self.sha256.as_deref() {
            None => Ok(None),
            Some(raw) => crate::fetch_cache::parse_digest(raw)
                .map(Some)
                .ok_or_else(|| {
                    Error::ManifestValidation(format!(
                        "http_fetch: `sha256: {raw}` is not a SHA-256 (expected 64 hex characters)"
                    ))
                }),
        }
    }

    /// Whether the request carries a credential. The shared cache is keyed by URL, so
    /// it cannot tell one credential's bytes from another's — a credentialed fetch
    /// therefore neither reads from it nor writes to it. Literal `Authorization` and
    /// `Cookie` headers are refused at parse time, so any `headers_env` entry marks
    /// the fetch credentialed.
    fn is_credentialed(&self) -> bool {
        !self.headers_env.is_empty()
    }
}

/// The headers a request from `http_fetch` or `html_link_discover` carries, in the
/// order they are set: arc's User-Agent first, then the Protocol's literal `headers`,
/// then (when `credentials` is true) every secret-backed `headers_env` header. With
/// `credentials` false — on any HTTP redirect hop — every secret-backed header (as well
/// as `Authorization` and `Cookie` defensively) is left out so credentials never leak
/// across a redirect.
#[cfg(any(feature = "http-fetch", test))]
pub(super) fn request_headers(
    headers: &BTreeMap<String, String>,
    secret_headers: &[(String, String)],
    credentials: bool,
) -> Vec<(String, String)> {
    let user_agent = crate::user_agent::naming_caller(crate::ingress_meta::DEFAULT_UA);
    let mut out = vec![("User-Agent".to_string(), user_agent)];
    for (k, v) in headers {
        let credential =
            k.eq_ignore_ascii_case("authorization") || k.eq_ignore_ascii_case("cookie");
        if credential && !credentials {
            continue;
        }
        out.push((k.clone(), v.clone()));
    }
    if credentials {
        for (k, v) in secret_headers {
            out.push((k.clone(), v.clone()));
        }
    }
    out
}

/// Header carrying the validator of the content a redirect points at, as opposed to
/// the validator of the redirect response itself.
#[cfg(feature = "http-fetch")]
const LINKED_ETAG: &str = "X-Linked-ETag";

/// Redirect hops followed before the fetch gives up. Matches ureq's own default.
#[cfg(feature = "http-fetch")]
pub(super) const MAX_REDIRECTS: u32 = 5;

/// What a hop of the redirect chain said about the artifact. The fetch keeps the
/// first hop's where that hop offers a validator, because that is the hop `url`
/// addresses; where it offers none, the last hop's, and the conditional request is
/// forwarded down the chain to reach it.
#[cfg(feature = "http-fetch")]
#[derive(Default)]
struct RemoteIdentity {
    etag: Option<String>,
    last_modified: Option<String>,
    content_sha256: Option<String>,
}

#[cfg(feature = "http-fetch")]
impl RemoteIdentity {
    /// True when the hop offered nothing a conditional request could be built from.
    fn offers_nothing(&self) -> bool {
        self.etag.is_none() && self.last_modified.is_none() && self.content_sha256.is_none()
    }

    fn read(resp: &ureq::Response) -> Self {
        let linked = resp.header(LINKED_ETAG).map(str::to_string);
        Self {
            content_sha256: linked.as_deref().and_then(sha256_validator),
            // `ETag` is the response's own validator and is preferred where the
            // origin sends one; a redirect that sends only `LINKED_ETAG` has that
            // header as its sole offered validator.
            etag: resp
                .header("ETag")
                .map(str::to_string)
                .or_else(|| linked.clone()),
            last_modified: resp.header("Last-Modified").map(str::to_string),
        }
    }
}

/// The digest inside a validator that is a bare 64-character hex string, unquoted
/// and lowercased. `None` for any other shape.
#[cfg(feature = "http-fetch")]
pub(super) fn sha256_validator(validator: &str) -> Option<String> {
    let v = validator.trim().trim_start_matches("W/").trim_matches('"');
    (v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit())).then(|| v.to_ascii_lowercase())
}

/// Resolve a `Location` against the URL that issued it, so a relative redirect
/// target is followed the way ureq would have followed it.
#[cfg(feature = "http-fetch")]
pub(super) fn join_location(base: &str, location: &str) -> Option<String> {
    Some(url::Url::parse(base).ok()?.join(location).ok()?.to_string())
}

/// The remote is unchanged: the artifact and its sidecar stay as they are.
#[cfg(feature = "http-fetch")]
fn unchanged() -> StepOutput {
    StepOutput {
        stderr: String::new(),
        stdout: None,
        report: None,
        child_run: None,
    }
}

/// The failure of a `GET`, `POST` or other request that ureq would not call a success:
/// `said` is the message, and `e` whether the source answered or nothing came back.
#[cfg(feature = "http-fetch")]
pub(super) fn request_failed(e: &ureq::Error, said: String) -> Error {
    match e {
        ureq::Error::Status(code, resp) => source_answered(
            Answer::Status {
                code: *code,
                retry_after: retry_after(resp),
            },
            said,
        ),
        ureq::Error::Transport(_) => fetch_failed(said),
    }
}

/// How long `resp` asks for before the next request, in its `Retry-After` header.
#[cfg(feature = "http-fetch")]
pub(super) fn retry_after(resp: &ureq::Response) -> Option<Duration> {
    resp.header("Retry-After")
        .and_then(|asked| parse_retry_after(asked, std::time::SystemTime::now()))
}

/// What a `Retry-After` header asks for: a number of seconds, or a date to wait until,
/// as in `Wed, 21 Oct 2026 07:28:00 GMT`. `None` for anything else.
#[cfg(feature = "http-fetch")]
pub(super) fn parse_retry_after(value: &str, now: std::time::SystemTime) -> Option<Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let parts: Vec<&str> = value.split_whitespace().collect();
    let [_, day, month, year, time, "GMT"] = parts[..] else {
        return None;
    };
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month = MONTHS.iter().position(|m| *m == month)? + 1;
    let until = humantime::parse_rfc3339(&format!("{year}-{month:02}-{day:0>2}T{time}Z")).ok()?;
    Some(until.duration_since(now).unwrap_or_default())
}

/// How long a request may take to connect with `left` until its deadline: 30 seconds, or
/// what is left when that is less.
#[cfg(feature = "http-fetch")]
pub(super) fn connect_limit(left: Option<Duration>) -> Duration {
    const MOST: Duration = Duration::from_secs(30);
    left.map_or(MOST, |left| left.min(MOST))
}

/// When a fetch has to be finished by, from its step's `timeout_sec`. Every request of the
/// fetch and the reading of the body share the one limit.
#[cfg(feature = "http-fetch")]
#[derive(Clone, Copy)]
pub(super) struct Deadline(Option<std::time::Instant>);

#[cfg(feature = "http-fetch")]
impl Deadline {
    pub(super) fn after(limit: Option<Duration>) -> Self {
        Deadline(limit.and_then(|limit| std::time::Instant::now().checked_add(limit)))
    }

    /// A `verb` request to `url`, stopped at the deadline whether it is connecting, waiting
    /// or reading, and following no redirect. Each request has its own agent, since ureq
    /// takes the limit on connecting from the agent and not from the request.
    pub(super) fn request(self, verb: &str, url: &str) -> ureq::Request {
        let left = self
            .0
            .map(|at| at.saturating_duration_since(std::time::Instant::now()));
        let req = ureq::builder()
            .redirects(0)
            .timeout_connect(connect_limit(left))
            .build()
            .request(verb, url);
        match left {
            Some(left) => req.timeout(left),
            None => req,
        }
    }

    /// `e`, or a timeout when the deadline has come: a request stopped by it fails as a
    /// broken connection does. A socket's timer may end a moment early.
    pub(super) fn explain(self, e: Error) -> Error {
        let early = Duration::from_millis(50);
        let now = std::time::Instant::now() + early;
        if self
            .0
            .is_some_and(|at| at.checked_duration_since(now).is_none())
            && matches!(e, Error::StepFailed { .. })
        {
            return Error::StepTimeout {
                step: String::new(), // runner overwrites with the step name
            };
        }
        e
    }
}

/// A record pairing **this step's** addressing (its `url` and request headers) with
/// `entry`'s content identity, which is the half the shared cache verified against bytes.
///
/// It is the sidecar this Protocol writes for bytes the shared cache supplied, and the
/// equality is the whole of local≡cached parity: the record a cached run leaves behind is
/// the record the transfer would have left, field for field, down to `fetched_unix`,
/// which is a clock and differs between any two runs.
#[cfg(feature = "http-fetch")]
fn adopt(
    cfg: &HttpFetchConfig,
    entry: &crate::ingress_meta::FetchMeta,
) -> crate::ingress_meta::FetchMeta {
    crate::ingress_meta::FetchMeta {
        url: cfg.url.clone(),
        request_headers: cfg.headers.clone(),
        etag: entry.etag.clone(),
        last_modified: entry.last_modified.clone(),
        sha256: entry.sha256.clone(),
        content_sha256: entry.content_sha256.clone(),
        fetched_unix: now_unix(),
        asked_unix: None,
    }
}

/// The sidecar for a **pinned** artifact the fetch did not transfer. Where the shared
/// entry is the pinned bytes it also carries the validators, so a later run of the
/// same Protocol *without* the pin still has something to revalidate with; where it
/// is not, the digest is all that is known and the sidecar says so.
#[cfg(feature = "http-fetch")]
fn pinned_meta(
    cfg: &HttpFetchConfig,
    digest: &str,
    entry: Option<&crate::ingress_meta::FetchMeta>,
) -> crate::ingress_meta::FetchMeta {
    match entry.filter(|e| e.sha256.eq_ignore_ascii_case(digest)) {
        Some(e) => adopt(cfg, e),
        None => crate::ingress_meta::FetchMeta {
            url: cfg.url.clone(),
            request_headers: cfg.headers.clone(),
            sha256: digest.to_string(),
            fetched_unix: now_unix(),
            ..Default::default()
        },
    }
}

/// Copy a cache entry into the Protocol and leave the sidecar an uncached fetch would
/// have left. The one line of output is the point of the feature being visible: a run
/// that says nothing is indistinguishable from one that downloaded 127 MB again.
#[cfg(feature = "http-fetch")]
fn serve_from_cache(
    cache: &crate::fetch_cache::FetchCache,
    cfg: &HttpFetchConfig,
    meta: &crate::ingress_meta::FetchMeta,
    out: &Path,
) -> Result<StepOutput> {
    cache.materialise(meta, out).map_err(|e| {
        fetch_failed(format!(
            "http_fetch: {} from the shared cache: {}",
            cfg.url, e
        ))
    })?;
    let _ = crate::ingress_meta::write(out, meta);
    {
        let style = crate::terminal::Style::stderr();
        eprintln!(
            "{} {} from the shared fetch cache — no transfer",
            style.dimmed("cached:"),
            cfg.out
        );
    }
    Ok(unchanged())
}

/// Stream a response to a `.part` file beside `out`, hashing as it goes. The caller
/// renames it, so a killed run never leaves a truncated artifact that looks complete. A
/// transfer that breaks off or runs out of time takes its `.part` with it.
#[cfg(feature = "http-fetch")]
fn stream_to_part(
    resp: ureq::Response,
    url: &str,
    out: &Path,
    deadline: Deadline,
) -> Result<(PathBuf, String)> {
    let tmp = crate::new_file::part_beside(out);
    match stream_to(resp, url, &tmp) {
        Ok(digest) => Ok((tmp, digest)),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(deadline.explain(e))
        }
    }
}

/// Write a response's body to a new file at `tmp`, and return the body's SHA-256.
#[cfg(feature = "http-fetch")]
fn stream_to(resp: ureq::Response, url: &str, tmp: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};

    let mut reader = resp.into_reader();
    let mut file = crate::new_file::create_new_file(tmp)
        .map_err(|e| fetch_failed(format!("http_fetch: create {}: {}", tmp.display(), e)))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| fetch_failed(format!("http_fetch: read body {url}: {e}")))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])
            .map_err(|e| fetch_failed(format!("http_fetch: write {}: {}", tmp.display(), e)))?;
        hasher.update(&buf[..n]);
    }
    let _ = file.sync_all();
    Ok(format!("{:x}", hasher.finalize()))
}

/// How much of a refusal's body an error quotes: a SOAP fault or a JSON API's message
/// arrives with the 4xx or 5xx, and says what the status alone does not.
#[cfg(feature = "http-fetch")]
const ERROR_BODY_BYTES: u64 = 2048;

/// Make a request that sends a body, and keep its reply in `out`.
///
/// None of a GET's shortcuts apply, because the reply answers the body and not the URL
/// alone: the shared cache is neither read nor written, no validator is sent, and any
/// sidecar an earlier GET left beside `out` goes, so no later run revalidates this reply
/// against that address. A redirect is refused rather than followed: it would send the
/// body, and whatever it holds, to a host the Protocol does not name.
#[cfg(feature = "http-fetch")]
fn send_request(
    cfg: &HttpFetchConfig,
    secret_headers: &[(String, String)],
    pin: Option<&str>,
    ctx: &OpContext,
    out: &Path,
    deadline: Deadline,
) -> Result<StepOutput> {
    use std::io::Read;

    let verb = cfg.method.as_str();
    let body = cfg.body_bytes(ctx)?;
    let mut req = deadline.request(verb, &cfg.url);
    for (k, v) in request_headers(&cfg.headers, secret_headers, true) {
        req = req.set(&k, &v);
    }
    let resp = match req.send_bytes(&body) {
        Ok(resp) => resp,
        Err(ureq::Error::Status(code, resp)) => {
            let retry_after = retry_after(&resp);
            let mut said = Vec::new();
            let _ = resp
                .into_reader()
                .take(ERROR_BODY_BYTES)
                .read_to_end(&mut said);
            let said = String::from_utf8_lossy(&said);
            return Err(source_answered(
                Answer::Status { code, retry_after },
                format!(
                    "http_fetch: {verb} {}: status code {code}: {}",
                    cfg.url,
                    said.trim()
                ),
            ));
        }
        Err(e) => {
            return Err(
                deadline.explain(fetch_failed(format!("http_fetch: {verb} {}: {e}", cfg.url)))
            );
        }
    };
    if (300..400).contains(&resp.status()) {
        return Err(Error::StepExecution {
            step: "http_fetch".to_string(),
            source: std::io::Error::other(format!(
                "{verb} {} was redirected ({}) to {}, and a request with a body is not sent on; \
                 set `url` to the address that answers it",
                cfg.url,
                resp.status(),
                resp.header("Location")
                    .unwrap_or("an address it does not name"),
            )),
        });
    }
    let (tmp, digest) = stream_to_part(resp, &cfg.url, out, deadline)?;
    if let Some(want) = pin
        && !digest.eq_ignore_ascii_case(want)
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(pin_mismatch(&cfg.url, &digest, want));
    }
    crate::ingress_meta::remove(out)
        .and_then(|()| std::fs::rename(&tmp, out))
        .map_err(|e| fetch_failed(format!("http_fetch: rename {}: {}", out.display(), e)))?;
    Ok(unchanged())
}

/// Non-retryable refusal when the bytes a fetch would land, keep or materialise
/// do not match the Protocol's `sha256:` pin.
#[cfg(feature = "http-fetch")]
fn pin_mismatch(url: &str, got: &str, want: &str) -> Error {
    Error::StepExecution {
        step: "http_fetch".to_string(),
        source: std::io::Error::other(format!(
            "{url} served bytes hashing to {got}, but the Protocol pinned {want}"
        )),
    }
}

/// The remote, asked at `asked`, is unchanged. Either the Protocol already holds the bytes
/// (so `shared` is `None`, its artifact stays as it is, and its sidecar changes only to say
/// when the remote was asked; the shared cache is seeded only from a transfer the run made,
/// never from files already in a Protocol directory), or the cache holds them and the
/// Protocol does not, in which case they are copied in.
///
/// When `pin` is set, the kept or cached bytes must match the pin; otherwise the fetch
/// fails naming both digests without writing `out`. For an unpinned fetch, a `304` with
/// neither is a remote answering "unchanged" about bytes nobody has: nothing was
/// downloaded, so nothing changes here either. A pinned fetch cannot succeed with no
/// bytes at all.
#[cfg(feature = "http-fetch")]
pub(super) fn keep_or_materialise(
    cfg: &HttpFetchConfig,
    out: &Path,
    pin: Option<&str>,
    prior: Option<&crate::ingress_meta::FetchMeta>,
    shared: Option<&crate::ingress_meta::FetchMeta>,
    cache: Option<&crate::fetch_cache::FetchCache>,
    asked: Option<u64>,
) -> Result<StepOutput> {
    if let Some(want) = pin {
        if let Some(held) = prior.or(shared) {
            let got = held.sha256.trim().to_ascii_lowercase();
            if !got.eq_ignore_ascii_case(want) {
                return Err(pin_mismatch(&cfg.url, &got, want));
            }
        } else {
            return Err(Error::StepExecution {
                step: "http_fetch".to_string(),
                source: std::io::Error::other(format!(
                    "{} answered 304 Not Modified with no local or cached bytes to satisfy pin {want}",
                    cfg.url
                )),
            });
        }
    }
    match (cache, shared) {
        (Some(c), Some(entry)) => {
            let mut meta = adopt(cfg, entry);
            meta.asked_unix = asked;
            serve_from_cache(c, cfg, &meta, out)
        }
        _ => {
            if let Some(held) = prior {
                let mut meta = held.clone();
                meta.asked_unix = asked;
                let _ = crate::ingress_meta::write(out, &meta);
            }
            Ok(unchanged())
        }
    }
}

impl Operator for HttpFetch {
    fn name(&self) -> &'static str {
        "http_fetch"
    }

    fn ingress(&self) -> bool {
        true
    }

    fn asks_source(&self, with: &Value) -> bool {
        !HttpFetchConfig::parse(with)
            .and_then(|cfg| cfg.pinned_digest())
            .is_ok_and(|pin| pin.is_some())
    }

    fn reports_answer(&self) -> bool {
        true
    }

    fn writes_sidecar(&self) -> bool {
        true
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = HttpFetchConfig::parse(with)?;
        // A pin that cannot be a digest is a manifest error, and this is the
        // load-time gate — refusing it here means a run never starts on a pin that
        // could not have matched.
        cfg.pinned_digest()?;
        // The network source is not a graph node; only the local artifact is.
        let mut assets = OpAssets::default();
        if let Some(ref file) = cfg.body_file {
            assets.record_reads(file.clone(), crate::asset_kind::AssetKind::File);
        }
        assets.record_produces(cfg.out.clone(), crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn required_secrets(&self, with: &Value) -> Result<Vec<crate::secrets::SecretRequirement>> {
        let cfg = HttpFetchConfig::parse(with)?;
        Ok(headers_env_requirements(&cfg.headers_env))
    }

    #[cfg(not(feature = "http-fetch"))]
    fn missing_feature(&self) -> Option<&'static str> {
        Some("http-fetch")
    }

    #[cfg(not(feature = "http-fetch"))]
    fn run(&self, _with: &Value, _ctx: &OpContext) -> Result<StepOutput> {
        Err(transport_missing("http_fetch", "http_fetch", "http-fetch"))
    }

    #[cfg(not(feature = "http-fetch"))]
    fn run_tracking_contact(&self, _with: &Value, _ctx: &OpContext) -> Result<(StepOutput, bool)> {
        Err(transport_missing("http_fetch", "http_fetch", "http-fetch"))
    }

    #[cfg(feature = "http-fetch")]
    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        self.run_tracking_contact(with, ctx).map(|(out, _)| out)
    }

    #[cfg(feature = "http-fetch")]
    fn run_tracking_contact(&self, with: &Value, ctx: &OpContext) -> Result<(StepOutput, bool)> {
        use crate::ingress_meta::{self, FetchMeta};

        // The step's time counts from here: hashing what is held already is part of it.
        let deadline = Deadline::after(ctx.timeout);
        let cfg = HttpFetchConfig::parse(with)?;
        let pin = cfg.pinned_digest()?;
        let sidecar = format!("{}.arcmeta", cfg.out);
        super::packaged_script::refuse_protected_writes(
            "http_fetch",
            &[("out", &cfg.out), ("out", &sidecar)],
            ctx.dir,
        )?;
        let secret_headers = resolve_headers_env(&cfg.headers_env, ctx)?;
        let out = ctx.dir.join(&cfg.out);
        if let Some(parent) = out.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        if cfg.method != HttpMethod::Get {
            return send_request(&cfg, &secret_headers, pin.as_deref(), ctx, &out, deadline)
                .map(|o| (o, true));
        }

        // The shared cache, unless this fetch carries a credential — see
        // `is_credentialed`. Every use below is `Option`-guarded, so a run without one
        // takes exactly the path this operator took before the cache existed.
        let cache = ctx.cache.filter(|_| !cfg.is_credentialed());

        // A record of another address or other headers says nothing about what this request
        // would get, so its validators are not sent. The record holds no `headers_env`, so a
        // change to those is not seen here.
        let asks_the_same =
            |held: &FetchMeta| held.url == cfg.url && held.request_headers == cfg.headers;
        let prior = ingress_meta::read(&out).filter(|held| out.exists() && asks_the_same(held));
        let on_disk_hash = (pin.is_some() || prior.is_some())
            .then(|| crate::fetch_cache::hash_file(&out).ok())
            .flatten();

        // ── Pinned ───────────────────────────────────────────────────────────────
        // A pinned digest names the bytes, and bytes that are already named have
        // nothing to revalidate: the origin cannot tell this Protocol anything it did
        // not already say it wanted. This is the ONLY route that skips the origin, and
        // it is the reason the default route can afford not to.
        if let Some(ref want) = pin {
            if on_disk_hash.as_deref() == Some(want.as_str()) {
                return Ok((unchanged(), false));
            }
            if let Some(c) = cache {
                // The URL first, then the digest on its own: an object filed by
                // another URL is still the artifact this manifest asked for, because
                // the manifest asked for it by hash.
                let entry = c.lookup(&cfg.url).filter(asks_the_same);
                let hit = entry
                    .as_ref()
                    .is_some_and(|e| e.sha256.eq_ignore_ascii_case(want))
                    || c.pinned_object(want).is_some();
                if hit {
                    let meta = pinned_meta(&cfg, want, entry.as_ref());
                    return serve_from_cache(c, &cfg, &meta, &out).map(|o| (o, false));
                }
            }
        }

        // ── Revalidated ──────────────────────────────────────────────────────────
        // What is known about these bytes already: the Protocol's own sidecar, which
        // describes the copy in `out`, or — when it has none — the shared cache's
        // entry for the same URL, verified on the way out of the store. Either way the
        // request below carries a validator, so an unchanged remote answers `304` and
        // the payload is not transferred a second time.
        //
        // When the bytes on disk no longer hash to the sidecar's `sha256`, the sidecar's
        // validators do not describe the file on disk. Dropping `prior` avoids sending
        // validators for bytes we no longer hold, so the origin sends its file again
        // instead of answering `304` forever.
        let prior = prior.filter(|p| {
            on_disk_hash
                .as_deref()
                .is_some_and(|h| h.eq_ignore_ascii_case(p.sha256.trim()))
        });
        let shared = match (&prior, cache) {
            (None, Some(c)) => c.lookup(&cfg.url).filter(asks_the_same),
            _ => None,
        };
        let known = prior.as_ref().or(shared.as_ref());

        // Redirects are followed here rather than by ureq. ureq follows them itself by
        // default, and by the time it returns, the only headers left on the `Response`
        // are the last hop's — for a resolve URL that redirects to a signed, expiring
        // storage URL, that is the storage object's validator, which the origin does
        // not accept in a later `If-None-Match`.
        let mut url = cfg.url.clone();
        let mut hop = 0u32;
        let mut identity = RemoteIdentity::default();
        let asked = now_unix();

        let resp = loop {
            // Drop every secret-backed header (and `Authorization`/`Cookie`) on redirect
            // hops so a Protocol's credential never reaches whichever host the origin
            // points at.
            let mut req = deadline.request("GET", &url);
            for (k, v) in request_headers(&cfg.headers, &secret_headers, hop == 0) {
                req = req.set(&k, &v);
            }
            // The freshness contract: where this artifact has been fetched before —
            // by this Protocol, or by any Protocol, into the shared cache — replay the
            // stored ETag / Last-Modified as a conditional request. Sent on every hop,
            // because the stored validator belongs to whichever hop offered one — for
            // a redirect that carries no validator of its own that is the redirect
            // target, which is only asked if the header travels with the fetch. An
            // unchanged remote answers `304` and we keep the bytes.
            if let Some(p) = known {
                if let Some(ref etag) = p.etag {
                    req = req.set("If-None-Match", etag);
                }
                if let Some(ref lm) = p.last_modified {
                    req = req.set("If-Modified-Since", lm);
                }
            }

            let resp = match req.call() {
                Ok(resp) => resp,
                // 304 Not Modified — the remote is byte-unchanged. The Protocol's own
                // copy stays as it is, so its content identity —
                // hence downstream staleness — is stable; a Protocol with no copy of
                // its own takes the confirmed bytes from the shared cache.
                Err(ureq::Error::Status(304, _)) => {
                    return keep_or_materialise(
                        &cfg,
                        &out,
                        pin.as_deref(),
                        prior.as_ref(),
                        shared.as_ref(),
                        cache,
                        asked,
                    )
                    .map(|o| (o, true));
                }
                Err(e) => {
                    let said = format!("http_fetch: GET {}: {}", cfg.url, e);
                    return Err(deadline.explain(request_failed(&e, said)));
                }
            };
            if resp.status() == 304 {
                return keep_or_materialise(
                    &cfg,
                    &out,
                    pin.as_deref(),
                    prior.as_ref(),
                    shared.as_ref(),
                    cache,
                    asked,
                )
                .map(|o| (o, true));
            }

            if hop == 0 {
                identity = RemoteIdentity::read(&resp);
                // The origin declared the artifact's content hash in the response head.
                // Where it is the hash of bytes we already hold — in this Protocol or
                // in the shared cache — the body is not read at all, and the
                // declaration is recorded even if the sidecar predates the field, which
                // costs no transfer.
                //
                // The comparison is against `sha256` and nothing else, because `sha256`
                // is the one field of a record that has been hashed against the bytes
                // it describes: `FetchCache::store` refuses bytes that do not match it
                // and `FetchCache::lookup` re-hashes the object before returning it.
                // `content_sha256` is the origin's word carried verbatim from a response
                // head into the record, so a declaration matched against *it* is a
                // record confirming itself — and the case it would decide is the one
                // where the verified hash says these are other bytes.
                if let Some(declared) = identity.content_sha256.as_deref()
                    && let Some(p) = known
                    && p.sha256 == declared
                {
                    let step_out = keep_or_materialise(
                        &cfg,
                        &out,
                        pin.as_deref(),
                        prior.as_ref(),
                        shared.as_ref(),
                        cache,
                        asked,
                    )?;
                    if prior.is_some() && p.content_sha256.as_deref() != Some(declared) {
                        let mut refreshed = p.clone();
                        refreshed.content_sha256 = Some(declared.to_string());
                        refreshed.asked_unix = asked;
                        let _ = ingress_meta::write(&out, &refreshed);
                    }
                    return Ok((step_out, true));
                }
            }

            let location = resp.header("Location").map(str::to_string);
            match location {
                Some(loc) if (300..400).contains(&resp.status()) => {
                    hop += 1;
                    if hop > MAX_REDIRECTS {
                        return Err(fetch_failed(format!(
                            "http_fetch: GET {}: more than {} redirects",
                            cfg.url, MAX_REDIRECTS
                        )));
                    }
                    url = join_location(&url, &loc).ok_or_else(|| {
                        fetch_failed(format!(
                            "http_fetch: GET {}: unresolvable redirect to {}",
                            cfg.url, loc
                        ))
                    })?;
                }
                _ => break resp,
            }
        };

        // ureq calls every status below 400 a success, and a redirect that names no address
        // has not sent the file.
        if !(200..300).contains(&resp.status()) {
            return Err(fetch_failed(format!(
                "http_fetch: GET {}: unexpected status {} (missing Location on redirect)",
                cfg.url,
                resp.status()
            )));
        }

        // An origin whose 3xx carries no `ETag`, `Last-Modified` or `X-Linked-ETag` —
        // the shape of an http→https upgrade or a release redirect — leaves nothing to
        // record, and a sidecar with no validator forfeits the next `304`. Take the
        // final hop's instead; the conditional above is sent to every hop, so it
        // reaches the hop that issued it.
        if identity.offers_nothing() {
            identity = RemoteIdentity::read(&resp);
        }

        let (tmp, digest) = stream_to_part(resp, &cfg.url, &out, deadline)?;

        // A pin the transfer does not satisfy is refused before the bytes land: the
        // manifest said which artifact it wanted and this is not it. Non-retryable —
        // the same URL will serve the same bytes on the next attempt — and the partial
        // file goes, so nothing downstream can read what was rejected.
        if let Some(ref want) = pin
            && !digest.eq_ignore_ascii_case(want)
        {
            let _ = std::fs::remove_file(&tmp);
            return Err(pin_mismatch(&cfg.url, &digest, want));
        }

        std::fs::rename(&tmp, &out)
            .map_err(|e| fetch_failed(format!("http_fetch: rename {}: {}", out.display(), e)))?;

        // Persist the content identity for next run's conditional request + the
        // `fresh` precondition's HEAD probe. Best-effort: a failed sidecar write
        // doesn't fail the fetch (it just forfeits the next conditional/skip).
        let meta = FetchMeta {
            url: cfg.url.clone(),
            request_headers: cfg.headers.clone(),
            etag: identity.etag,
            last_modified: identity.last_modified,
            sha256: digest,
            content_sha256: identity.content_sha256,
            fetched_unix: now_unix(),
            asked_unix: asked,
        };
        let _ = ingress_meta::write(&out, &meta);
        // And file the bytes so the next Protocol to name this URL revalidates rather
        // than transfers. Best-effort for the same reason: a cache that will not take
        // a write costs a future transfer, not this one.
        if let Some(c) = cache {
            let _ = c.store(&meta, &out);
        }

        Ok((
            StepOutput {
                stderr: String::new(),
                stdout: None,
                report: None,
                child_run: None,
            },
            true,
        ))
    }
}
