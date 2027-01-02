//! The object-store seam: a small blocking interface over "get an object and its
//! ETag" and "put an object, optionally only if it is unchanged (or absent)".
//!
//! `DirStore` is the local implementation (tests, local runs); `S3Store` signs
//! requests for an S3-compatible endpoint with `rusty-s3` and sends them with `ureq`;
//! `PublicHttpStore` reads over plain https with no credentials.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusty_s3::actions::{GetObject, HeadObject, PutObject, S3Action};
use rusty_s3::{Bucket, Credentials, Method, UrlStyle};
use sha2::{Digest, Sha256};

/// An object's version tag, opaque and compared exactly as the store gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ETag(pub String);

/// What a HEAD request tells about an object, without its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectHead {
    pub etag: ETag,
    /// The SHA-256 of the object's content, hex, when the store knows it: a
    /// directory store hashes the file, and an S3 store returns the
    /// `x-amz-meta-sha256` this client sets on every upload. `None` for an object
    /// uploaded without it.
    pub sha256: Option<String>,
    /// The `Cache-Control` header returned on HEAD, when present.
    pub cache_control: Option<String>,
}

/// The user metadata an S3 upload carries its content's SHA-256 in, returned on HEAD.
const SHA256_META: &str = "x-amz-meta-sha256";

/// The condition a write must meet to take effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PutCondition {
    Any,
    IfMatch(ETag),
    IfAbsent,
}

/// Why a store operation failed. `Display` never includes credentials or signed URLs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    PreconditionFailed,
    Throttled,
    NotFound,
    Other(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::PreconditionFailed => write!(f, "the object changed (precondition failed)"),
            StoreError::Throttled => write!(f, "the store is throttling requests"),
            StoreError::NotFound => write!(f, "object not found"),
            StoreError::Other(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for StoreError {}

pub trait ObjectStore: Send + Sync {
    /// The object's bytes and ETag, or `None` when the key does not exist.
    fn get(&self, key: &str) -> Result<Option<(Vec<u8>, ETag)>, StoreError>;

    /// The object's ETag and content hash without its bytes, or `None` when the key
    /// does not exist.
    fn head(&self, key: &str) -> Result<Option<ObjectHead>, StoreError>;

    /// The object's ETag without its bytes, or `None` when the key does not exist.
    fn etag(&self, key: &str) -> Result<Option<ETag>, StoreError> {
        Ok(self.head(key)?.map(|h| h.etag))
    }

    fn put(
        &self,
        key: &str,
        bytes: &[u8],
        cond: PutCondition,
        cache_control: Option<&str>,
    ) -> Result<ETag, StoreError>;

    /// Like [`Self::put`], additionally setting `Content-Type` when given.
    fn put_typed(
        &self,
        key: &str,
        bytes: &[u8],
        cond: PutCondition,
        cache_control: Option<&str>,
        _content_type: Option<&str>,
    ) -> Result<ETag, StoreError> {
        self.put(key, bytes, cond, cache_control)
    }

    fn put_file(
        &self,
        key: &str,
        path: &Path,
        cond: PutCondition,
        cache_control: Option<&str>,
    ) -> Result<ETag, StoreError>;
}

fn other(e: impl std::fmt::Display) -> StoreError {
    StoreError::Other(e.to_string())
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// ---------------------------------------------------------------- DirStore

/// A store backed by a directory: keys are paths under `root`.
pub struct DirStore {
    root: PathBuf,
    cache_controls: std::sync::Mutex<std::collections::HashMap<String, String>>,
}

/// Holds an advisory lock on a key's sidecar lock file. The kernel drops the lock
/// when the file closes, including when the process is killed, so no lock outlives
/// its holder. The sidecar file itself stays behind, unlocked.
struct LockGuard(
    #[expect(dead_code, reason = "held for its drop, which releases the lock")] fs::File,
);

impl DirStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        DirStore {
            root: root.into(),
            cache_controls: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn path_of(&self, key: &str) -> PathBuf {
        self.root.join(key)
    }

    fn lock(&self, path: &Path) -> Result<LockGuard, StoreError> {
        let mut name = path.as_os_str().to_owned();
        name.push(".lock");
        let lock_path = PathBuf::from(name);
        let file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(other)?;
        let start = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(LockGuard(file)),
                Err(fs::TryLockError::WouldBlock) => {
                    if start.elapsed() > Duration::from_secs(30) {
                        return Err(other(format!(
                            "timed out waiting for the lock file {}",
                            lock_path.display()
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(fs::TryLockError::Error(e)) => return Err(other(e)),
            }
        }
    }

    fn etag_of_existing(path: &Path) -> Result<Option<ETag>, StoreError> {
        match fs::read(path) {
            Ok(b) => Ok(Some(ETag(sha256_hex(&b)))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(other(e)),
        }
    }
}

impl ObjectStore for DirStore {
    /// The ETag is the content's SHA-256, so it is the content hash too.
    fn head(&self, key: &str) -> Result<Option<ObjectHead>, StoreError> {
        let cache_control = self
            .cache_controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned();
        Ok(
            Self::etag_of_existing(&self.path_of(key))?.map(|etag| ObjectHead {
                sha256: Some(etag.0.clone()),
                etag,
                cache_control,
            }),
        )
    }

    fn get(&self, key: &str) -> Result<Option<(Vec<u8>, ETag)>, StoreError> {
        match fs::read(self.path_of(key)) {
            Ok(b) => {
                let etag = ETag(sha256_hex(&b));
                Ok(Some((b, etag)))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(other(e)),
        }
    }

    fn put(
        &self,
        key: &str,
        bytes: &[u8],
        cond: PutCondition,
        cache_control: Option<&str>,
    ) -> Result<ETag, StoreError> {
        let path = self.path_of(key);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(other)?;
        }
        let _guard = self.lock(&path)?;
        let current = Self::etag_of_existing(&path)?;
        match (&cond, &current) {
            (PutCondition::IfAbsent, Some(_)) => return Err(StoreError::PreconditionFailed),
            (PutCondition::IfMatch(want), Some(have)) if want != have => {
                return Err(StoreError::PreconditionFailed);
            }
            (PutCondition::IfMatch(_), None) => return Err(StoreError::PreconditionFailed),
            _ => {}
        }
        let mut tmp_name = path.as_os_str().to_owned();
        tmp_name.push(".tmp");
        let tmp = PathBuf::from(tmp_name);
        let mut f = fs::File::create(&tmp).map_err(other)?;
        f.write_all(bytes).map_err(other)?;
        f.sync_all().map_err(other)?;
        drop(f);
        fs::rename(&tmp, &path).map_err(other)?;
        let mut map = self
            .cache_controls
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match cache_control {
            Some(cc) => {
                map.insert(key.to_string(), cc.to_string());
            }
            None => {
                map.remove(key);
            }
        }
        Ok(ETag(sha256_hex(bytes)))
    }

    fn put_file(
        &self,
        key: &str,
        path: &Path,
        cond: PutCondition,
        cache_control: Option<&str>,
    ) -> Result<ETag, StoreError> {
        let bytes = fs::read(path).map_err(other)?;
        self.put(key, &bytes, cond, cache_control)
    }
}

// ---------------------------------------------------------------- S3Store

/// A request ready to send: the presigned URL and the headers that must accompany it.
#[derive(Clone)]
pub(crate) struct PreparedRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
}

// The URL is presigned: its query holds the key id and the signature, so Debug
// prints the path only.
impl std::fmt::Debug for PreparedRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let shown = self.url.split('?').next().unwrap_or_default();
        f.debug_struct("PreparedRequest")
            .field("url", &format_args!("{shown}?<redacted>"))
            .field("headers", &self.headers)
            .finish()
    }
}

/// Map an HTTP status to the store error it stands for, if it is one.
fn map_status(status: u16) -> Option<StoreError> {
    match status {
        // 409 is S3's ConditionalRequestConflict: a racing conditional write.
        409 | 412 => Some(StoreError::PreconditionFailed),
        429 | 503 => Some(StoreError::Throttled),
        _ => None,
    }
}

/// An S3-compatible bucket (Cloudflare R2 among them), path-style addressed.
pub struct S3Store {
    bucket: Bucket,
    credentials: Credentials,
    agent: ureq::Agent,
}

const SIGN_FOR: Duration = Duration::from_secs(3600);

/// One agent per store, with timeouts so a stalled endpoint fails instead of hanging. Its
/// requests name arc, after the program running arc when that program gives its name.
fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .user_agent(&crate::user_agent::naming_caller(concat!(
            "arc/",
            env!("CARGO_PKG_VERSION")
        )))
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(120))
        .timeout_write(Duration::from_secs(120))
        .build()
}

/// An agent that never follows redirects, used for signed object-store requests
/// (whose presigned URLs carry credentials) and cache-bypassing reads.
fn no_redirect_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .user_agent(&crate::user_agent::naming_caller(concat!(
            "arc/",
            env!("CARGO_PKG_VERSION")
        )))
        .redirects(0)
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(120))
        .timeout_write(Duration::from_secs(120))
        .build()
}

/// The response's ETag, or an error: a store that omits it cannot be written to
/// conditionally afterwards.
fn etag_of(resp: &ureq::Response, key: &str) -> Result<ETag, StoreError> {
    resp.header("etag")
        .map(|e| ETag(e.to_string()))
        .ok_or_else(|| StoreError::Other(format!("missing ETag for {key}")))
}

impl S3Store {
    /// Cloudflare R2: `https://<account_id>.r2.cloudflarestorage.com`, region `auto`.
    pub fn r2(
        account_id: &str,
        bucket: &str,
        key_id: &str,
        secret: &str,
    ) -> Result<Self, StoreError> {
        Self::new(
            &format!("https://{account_id}.r2.cloudflarestorage.com"),
            bucket,
            "auto",
            key_id,
            secret,
        )
    }

    pub fn new(
        endpoint_url: &str,
        bucket: &str,
        region: &str,
        key_id: &str,
        secret: &str,
    ) -> Result<Self, StoreError> {
        let endpoint = url::Url::parse(endpoint_url)
            .map_err(|_| other("the object-store endpoint is not a valid URL"))?;
        let bucket = Bucket::new(
            endpoint,
            UrlStyle::Path,
            bucket.to_string(),
            region.to_string(),
        )
        .map_err(|e| other(format!("invalid object-store bucket: {e}")))?;
        Ok(S3Store {
            bucket,
            credentials: Credentials::new(key_id, secret),
            agent: no_redirect_agent(),
        })
    }

    /// Build the signed request for `method` on `key`. The condition's header is
    /// signed, so the store cannot be made to ignore it.
    pub(crate) fn request(
        &self,
        method: Method,
        key: &str,
        cond: &PutCondition,
    ) -> PreparedRequest {
        self.request_with(method, key, cond, None, None)
    }

    /// [`Self::request`], for a PUT carrying its content's SHA-256 as user metadata
    /// and an optional `Content-Type`, signed like the condition.
    fn request_with(
        &self,
        method: Method,
        key: &str,
        cond: &PutCondition,
        sha256: Option<&str>,
        content_type: Option<&str>,
    ) -> PreparedRequest {
        let mut headers: Vec<(String, String)> = Vec::new();
        if let Some(sha) = sha256 {
            headers.push((SHA256_META.into(), sha.to_string()));
        }
        if let Some(ct) = content_type {
            headers.push(("content-type".into(), ct.to_string()));
        }
        match cond {
            PutCondition::Any => {}
            PutCondition::IfMatch(ETag(e)) => headers.push(("if-match".into(), e.clone())),
            PutCondition::IfAbsent => headers.push(("if-none-match".into(), "*".into())),
        }
        let url = match method {
            Method::Put => {
                let mut a = PutObject::new(&self.bucket, Some(&self.credentials), key);
                for (k, v) in &headers {
                    a.headers_mut().insert(k.clone(), v.clone());
                }
                a.sign(SIGN_FOR)
            }
            Method::Head => {
                let mut a = HeadObject::new(&self.bucket, Some(&self.credentials), key);
                for (k, v) in &headers {
                    a.headers_mut().insert(k.clone(), v.clone());
                }
                a.sign(SIGN_FOR)
            }
            _ => {
                let mut a = GetObject::new(&self.bucket, Some(&self.credentials), key);
                for (k, v) in &headers {
                    a.headers_mut().insert(k.clone(), v.clone());
                }
                a.sign(SIGN_FOR)
            }
        };
        PreparedRequest {
            url: url.to_string(),
            headers,
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper pairing key, body, hash, condition, cache policy and content type"
    )]
    fn send_put(
        &self,
        key: &str,
        len: u64,
        sha256: &str,
        body: impl std::io::Read,
        cond: PutCondition,
        cache_control: Option<&str>,
        content_type: Option<&str>,
    ) -> Result<ETag, StoreError> {
        let prepared = self.request_with(Method::Put, key, &cond, Some(sha256), content_type);
        let mut req = self
            .agent
            .put(&prepared.url)
            .set("Content-Length", &len.to_string());
        for (k, v) in &prepared.headers {
            req = req.set(k, v);
        }
        if let Some(cc) = cache_control {
            req = req.set("Cache-Control", cc);
        }
        match req.send(body) {
            Ok(resp) if (200..300).contains(&resp.status()) => etag_of(&resp, key),
            Ok(resp) => Err(StoreError::Other(format!(
                "the object store answered HTTP {} for `{key}`",
                resp.status()
            ))),
            Err(e) => Err(map_ureq_error(e, key)),
        }
    }
}

/// Turn a ureq failure into a `StoreError` naming only the object key and the HTTP
/// status. A presigned URL holds the key id and signature, so no URL (and no
/// transport message, which may quote one) is ever carried into the error.
fn map_ureq_error(e: ureq::Error, key: &str) -> StoreError {
    match e {
        ureq::Error::Status(code, _) => map_status(code).unwrap_or_else(|| {
            if code == 404 {
                StoreError::NotFound
            } else {
                StoreError::Other(format!("the object store answered HTTP {code} for `{key}`"))
            }
        }),
        ureq::Error::Transport(t) => StoreError::Other(format!(
            "the object store could not be reached for `{key}` ({:?})",
            t.kind()
        )),
    }
}

fn read_get_response(
    result: Result<ureq::Response, ureq::Error>,
    key: &str,
) -> Result<Option<(Vec<u8>, ETag)>, StoreError> {
    match result {
        Ok(resp) if (200..300).contains(&resp.status()) => {
            let etag = etag_of(&resp, key)?;
            let mut bytes = Vec::new();
            resp.into_reader()
                .read_to_end(&mut bytes)
                .map_err(|_| other("reading the object-store response failed"))?;
            Ok(Some((bytes, etag)))
        }
        Ok(resp) => Err(StoreError::Other(format!(
            "the object store answered HTTP {} for `{key}`",
            resp.status()
        ))),
        Err(ureq::Error::Status(404, _)) => Ok(None),
        Err(e) => Err(map_ureq_error(e, key)),
    }
}

use std::io::Read as _;

/// A HEAD response's ETag, content hash and cache-control policy, `None` on 404.
fn read_head_response(
    result: Result<ureq::Response, ureq::Error>,
    key: &str,
) -> Result<Option<ObjectHead>, StoreError> {
    match result {
        Ok(resp) if (200..300).contains(&resp.status()) => Ok(Some(ObjectHead {
            etag: etag_of(&resp, key)?,
            sha256: resp.header(SHA256_META).map(str::to_string),
            cache_control: resp.header("cache-control").map(str::to_string),
        })),
        Ok(resp) => Err(StoreError::Other(format!(
            "the object store answered HTTP {} for `{key}`",
            resp.status()
        ))),
        Err(ureq::Error::Status(404, _)) => Ok(None),
        Err(e) => Err(map_ureq_error(e, key)),
    }
}

impl ObjectStore for S3Store {
    fn head(&self, key: &str) -> Result<Option<ObjectHead>, StoreError> {
        let prepared = self.request(Method::Head, key, &PutCondition::Any);
        read_head_response(self.agent.head(&prepared.url).call(), key)
    }

    fn get(&self, key: &str) -> Result<Option<(Vec<u8>, ETag)>, StoreError> {
        let prepared = self.request(Method::Get, key, &PutCondition::Any);
        read_get_response(self.agent.get(&prepared.url).call(), key)
    }

    fn put(
        &self,
        key: &str,
        bytes: &[u8],
        cond: PutCondition,
        cache_control: Option<&str>,
    ) -> Result<ETag, StoreError> {
        let sha = sha256_hex(bytes);
        self.send_put(
            key,
            bytes.len() as u64,
            &sha,
            bytes,
            cond,
            cache_control,
            None,
        )
    }

    fn put_typed(
        &self,
        key: &str,
        bytes: &[u8],
        cond: PutCondition,
        cache_control: Option<&str>,
        content_type: Option<&str>,
    ) -> Result<ETag, StoreError> {
        let sha = sha256_hex(bytes);
        self.send_put(
            key,
            bytes.len() as u64,
            &sha,
            bytes,
            cond,
            cache_control,
            content_type,
        )
    }

    fn put_file(
        &self,
        key: &str,
        path: &Path,
        cond: PutCondition,
        cache_control: Option<&str>,
    ) -> Result<ETag, StoreError> {
        // Hashed first, then sent: the hash travels in a signed header.
        let mut hasher = Sha256::new();
        let len =
            std::io::copy(&mut fs::File::open(path).map_err(other)?, &mut hasher).map_err(other)?;
        let sha: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let file = fs::File::open(path).map_err(other)?;
        self.send_put(key, len, &sha, file, cond, cache_control, None)
    }
}

// --------------------------------------------------------- PublicHttpStore

/// Read-only access to a publicly readable bucket over plain https, no credentials.
pub struct PublicHttpStore {
    base_url: String,
    agent: ureq::Agent,
}

impl PublicHttpStore {
    pub fn new(base_url: impl Into<String>) -> Self {
        PublicHttpStore {
            base_url: base_url.into(),
            agent: agent(),
        }
    }
}

/// The total length a `Content-Range` header states (`bytes 0-0/1234` or
/// `bytes */1234`), `None` when it states none (`bytes 0-0/*`) or is malformed.
fn range_total(header: &str) -> Option<u64> {
    header.rsplit_once('/')?.1.trim().parse().ok()
}

/// Append a cache-busting `?v=<nonce>` (or `&v=<nonce>`) parameter to an http(s) URL.
pub(crate) fn cache_bust_url(url: &str, nonce: &str) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}v={nonce}")
}

/// Generate a unique 16-hex-char cache-busting nonce.
pub(crate) fn cache_bust_nonce() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let input = format!("{}-{nanos}-{seq}", std::process::id());
    sha256_hex(input.as_bytes())[..16].to_string()
}

/// The length of the publicly readable object at `url`, read without its bytes: a
/// ranged GET for its first byte, whose `Content-Range` states the whole length, or
/// the `Content-Length` of a server that ignores the range. `None` on 404. No
/// credential is sent, so following a redirect carries none.
#[cfg(test)]
pub fn public_length(url: &str) -> Result<Option<u64>, StoreError> {
    public_length_with_bypass(url, false)
}

/// [`public_length`], optionally appending a cache-busting nonce and refusing
/// redirects so reads reach the origin rather than an edge cache.
pub(crate) fn public_length_with_bypass(
    url: &str,
    bypass_edge: bool,
) -> Result<Option<u64>, StoreError> {
    let target = if bypass_edge {
        cache_bust_url(url, &cache_bust_nonce())
    } else {
        url.to_string()
    };
    let client = if bypass_edge {
        no_redirect_agent()
    } else {
        agent()
    };
    let stated = |total: Option<u64>| {
        total.ok_or_else(|| StoreError::Other(format!("{url} did not state its length")))
    };
    match client.get(&target).set("Range", "bytes=0-0").call() {
        Ok(resp) if resp.status() == 206 => {
            stated(resp.header("content-range").and_then(range_total)).map(Some)
        }
        Ok(resp) if resp.status() == 200 => stated(
            resp.header("content-length")
                .and_then(|n| n.trim().parse().ok()),
        )
        .map(Some),
        Ok(resp) => Err(StoreError::Other(format!(
            "{url} answered HTTP {} to a request for its length",
            resp.status()
        ))),
        // An empty object has no first byte to send.
        Err(ureq::Error::Status(416, resp)) => {
            stated(resp.header("content-range").and_then(range_total)).map(Some)
        }
        Err(ureq::Error::Status(404, _)) => Ok(None),
        Err(e) => Err(map_ureq_error(e, url)),
    }
}

/// Download a publicly readable object at `url` (no credentials), capping the response
/// at `max_bytes` (returning `Ok(Err(actual_at_least))` when it exceeds `max_bytes` so
/// callers can distinguish a budget overrun from a transport fault). When `bypass_edge`
/// is set, appends a cache-busting nonce and refuses redirects.
pub(crate) fn fetch_public_bytes(
    url: &str,
    bypass_edge: bool,
    max_bytes: usize,
) -> Result<std::result::Result<Vec<u8>, usize>, StoreError> {
    let target = if bypass_edge {
        cache_bust_url(url, &cache_bust_nonce())
    } else {
        url.to_string()
    };
    let client = if bypass_edge {
        no_redirect_agent()
    } else {
        agent()
    };
    match client.get(&target).call() {
        Ok(resp) if resp.status() == 200 => {
            let mut bytes = Vec::new();
            resp.into_reader()
                .take(max_bytes.saturating_add(1) as u64)
                .read_to_end(&mut bytes)
                .map_err(|_| other(format!("reading {url} failed")))?;
            if bytes.len() > max_bytes {
                return Ok(Err(bytes.len()));
            }
            Ok(Ok(bytes))
        }
        Ok(resp) => Err(StoreError::Other(format!(
            "{url} answered HTTP {}",
            resp.status()
        ))),
        Err(e) => Err(map_ureq_error(e, url)),
    }
}

impl ObjectStore for PublicHttpStore {
    fn head(&self, key: &str) -> Result<Option<ObjectHead>, StoreError> {
        let url = format!("{}/{}", self.base_url.trim_end_matches('/'), key);
        read_head_response(self.agent.head(&url).call(), key)
    }

    fn get(&self, key: &str) -> Result<Option<(Vec<u8>, ETag)>, StoreError> {
        let url = format!("{}/{}", self.base_url.trim_end_matches('/'), key);
        read_get_response(self.agent.get(&url).call(), key)
    }

    fn put(
        &self,
        _key: &str,
        _bytes: &[u8],
        _cond: PutCondition,
        _cache_control: Option<&str>,
    ) -> Result<ETag, StoreError> {
        Err(StoreError::Other("read-only".into()))
    }

    fn put_file(
        &self,
        _key: &str,
        _path: &Path,
        _cond: PutCondition,
        _cache_control: Option<&str>,
    ) -> Result<ETag, StoreError> {
        Err(StoreError::Other("read-only".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    fn store() -> (tempfile::TempDir, DirStore) {
        let dir = tempfile::tempdir().unwrap();
        let s = DirStore::new(dir.path());
        (dir, s)
    }

    #[test]
    fn a_content_range_states_the_whole_length() {
        assert_eq!(range_total("bytes 0-0/1234"), Some(1234));
        assert_eq!(range_total("bytes */0"), Some(0));
        assert_eq!(range_total("bytes 0-0/*"), None);
        assert_eq!(range_total("nonsense"), None);
    }

    #[test]
    fn a_public_objects_length_is_read_from_a_ranged_get() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.bin"), b"twelve bytes").unwrap();
        let server = crate::lake::test_server::TestServer::serve(dir.path());
        assert_eq!(public_length(&server.url("a.bin")).unwrap(), Some(12));
        assert_eq!(public_length(&server.url("missing.bin")).unwrap(), None);
    }

    #[test]
    fn dir_store_round_trips_and_reports_etag() {
        let (_d, s) = store();
        let put_tag = s.put("a/b.bin", b"hello", PutCondition::Any, None).unwrap();
        let (bytes, tag) = s.get("a/b.bin").unwrap().unwrap();
        assert_eq!(bytes, b"hello");
        assert_eq!(tag, put_tag);
        assert!(s.get("missing").unwrap().is_none());
    }

    #[test]
    fn if_match_refuses_a_stale_etag() {
        let (_d, s) = store();
        let a = s.put("k", b"A", PutCondition::Any, None).unwrap();
        s.put("k", b"B", PutCondition::Any, None).unwrap();
        let err = s
            .put("k", b"C", PutCondition::IfMatch(a), None)
            .unwrap_err();
        assert_eq!(err, StoreError::PreconditionFailed);
        assert_eq!(s.get("k").unwrap().unwrap().0, b"B");
    }

    #[test]
    fn if_absent_refuses_an_existing_key() {
        let (_d, s) = store();
        s.put("k", b"A", PutCondition::IfAbsent, None).unwrap();
        let err = s.put("k", b"B", PutCondition::IfAbsent, None).unwrap_err();
        assert_eq!(err, StoreError::PreconditionFailed);
        assert_eq!(s.get("k").unwrap().unwrap().0, b"A");
    }

    #[test]
    fn racing_conditional_writes_have_one_winner() {
        let (_d, s) = store();
        s.put("k", b"seed", PutCondition::Any, None).unwrap();
        let s = Arc::new(s);
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let (s, barrier) = (s.clone(), barrier.clone());
                std::thread::spawn(move || {
                    let (_, tag) = s.get("k").unwrap().unwrap();
                    barrier.wait();
                    s.put(
                        "k",
                        format!("w{i}").as_bytes(),
                        PutCondition::IfMatch(tag),
                        None,
                    )
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(
            results
                .iter()
                .filter_map(|r| r.as_ref().err())
                .all(|e| *e == StoreError::PreconditionFailed)
        );
    }

    #[test]
    fn s3_store_signs_conditional_headers() {
        let s = S3Store::r2("acct", "bucket", "k", "s3cr3t-value").unwrap();
        let req = s.request(
            Method::Put,
            "cat/live.ducklake",
            &PutCondition::IfMatch(ETag("\"abc\"".into())),
        );
        let url = url::Url::parse(&req.url).unwrap();
        assert_eq!(url.host_str(), Some("acct.r2.cloudflarestorage.com"));
        assert!(url.path().starts_with("/bucket/"));
        let signed = url
            .query_pairs()
            .find(|(k, _)| k == "X-Amz-SignedHeaders")
            .unwrap()
            .1
            .into_owned();
        assert!(signed.split(';').any(|h| h == "if-match"), "{signed}");
        assert!(
            req.headers
                .iter()
                .any(|(k, v)| k == "if-match" && v == "\"abc\"")
        );
        let all = format!("{} {:?}", req.url, req.headers);
        assert!(!all.contains("s3cr3t-value"));

        let absent = s.request(Method::Put, "k", &PutCondition::IfAbsent);
        assert!(
            absent
                .headers
                .contains(&("if-none-match".into(), "*".into()))
        );
    }

    #[test]
    fn s3_status_codes_map_to_store_errors() {
        assert_eq!(map_status(412), Some(StoreError::PreconditionFailed));
        assert_eq!(map_status(429), Some(StoreError::Throttled));
        assert_eq!(map_status(409), Some(StoreError::PreconditionFailed));
        assert_eq!(map_status(503), Some(StoreError::Throttled));
        assert_eq!(map_status(200), None);
    }

    #[test]
    fn a_transport_error_names_no_secret() {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let s = S3Store::new(
            &format!("http://127.0.0.1:{port}"),
            "bucket",
            "auto",
            "KEYID-123",
            "s3cr3t-value",
        )
        .unwrap();
        let err = s.get("cat/live.ducklake").unwrap_err();
        assert!(matches!(err, StoreError::Other(_)));
        let shown = err.to_string();
        assert!(shown.contains("cat/live.ducklake"), "{shown}");
        for bad in [
            "KEYID-123",
            "s3cr3t-value",
            "X-Amz-Signature",
            "X-Amz-Credential",
        ] {
            assert!(!shown.contains(bad), "{shown}");
        }
    }

    #[test]
    fn a_leftover_lock_file_does_not_block_a_write() {
        let (d, s) = store();
        std::fs::write(d.path().join("k.lock"), b"").unwrap();
        s.put("k", b"A", PutCondition::Any, None).unwrap();
        assert_eq!(s.get("k").unwrap().unwrap().0, b"A");
    }

    #[test]
    fn a_prepared_request_debug_hides_the_signature() {
        let s = S3Store::r2("acct", "bucket", "KEYID-123", "s3cr3t-value").unwrap();
        let req = s.request(Method::Get, "k", &PutCondition::Any);
        let shown = format!("{req:?}");
        assert!(!shown.contains("KEYID-123") && !shown.contains("X-Amz-Signature"));
    }

    #[test]
    fn public_http_store_is_read_only() {
        let s = PublicHttpStore::new("https://example.invalid");
        assert_eq!(
            s.put("k", b"x", PutCondition::Any, None),
            Err(StoreError::Other("read-only".into()))
        );
    }

    #[test]
    fn dir_store_etag_matches_get() {
        let (_d, s) = store();
        assert_eq!(s.etag("missing").unwrap(), None);
        let put = s.put("a/b.bin", b"hello", PutCondition::Any, None).unwrap();
        assert_eq!(s.etag("a/b.bin").unwrap(), Some(put.clone()));
        assert_eq!(s.get("a/b.bin").unwrap().unwrap().1, put);
    }

    /// An upload carries its content's SHA-256 in signed user metadata, which HEAD
    /// returns, so a later publish can tell the object already holds its bytes.
    #[test]
    fn s3_store_signs_the_content_hash_into_an_upload() {
        let s = S3Store::r2("acct", "bucket", "KEYID-123", "s3cr3t-value").unwrap();
        let req = s.request_with(
            Method::Put,
            "ns/a.parquet",
            &PutCondition::Any,
            Some("abc123"),
            Some("application/gzip"),
        );
        assert!(
            req.headers
                .contains(&("x-amz-meta-sha256".into(), "abc123".into()))
        );
        assert!(
            req.headers
                .contains(&("content-type".into(), "application/gzip".into()))
        );
        let url = url::Url::parse(&req.url).unwrap();
        let signed = url
            .query_pairs()
            .find(|(k, _)| k == "X-Amz-SignedHeaders")
            .unwrap()
            .1
            .into_owned();
        assert!(
            signed.split(';').any(|h| h == "x-amz-meta-sha256"),
            "{signed}"
        );
        assert!(signed.split(';').any(|h| h == "content-type"), "{signed}");
    }

    #[test]
    fn dir_store_head_reports_the_content_hash() {
        let (_d, s) = store();
        assert_eq!(s.head("missing").unwrap(), None);
        s.put("k", b"hello", PutCondition::Any, None).unwrap();
        let head = s.head("k").unwrap().unwrap();
        assert_eq!(head.sha256.as_deref(), Some(sha256_hex(b"hello").as_str()));
    }

    #[test]
    fn s3_store_signs_a_head_request() {
        let s = S3Store::r2("acct", "bucket", "KEYID-123", "s3cr3t-value").unwrap();
        let req = s.request(Method::Head, "ns/a.parquet", &PutCondition::Any);
        let url = url::Url::parse(&req.url).unwrap();
        assert_eq!(url.path(), "/bucket/ns/a.parquet");
        assert!(url.query_pairs().any(|(k, _)| k == "X-Amz-Signature"));
        assert!(!req.url.contains("s3cr3t-value"));
    }
}
