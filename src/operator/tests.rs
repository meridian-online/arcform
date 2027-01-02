//! Unit tests for the operators, one module per operator or concern, with the helpers
//! more than one of them uses.

use super::*;
use crate::operator::archive_extract::*;
use crate::operator::datapackage_describe::*;
use crate::operator::dlt::*;
use crate::operator::find_topics::*;
use crate::operator::finetype_validate::*;
use crate::operator::frictionless_validate::*;
use crate::operator::html_link_discover::*;
use crate::operator::http_fetch::*;
use crate::operator::opendal_fetch::*;
use crate::operator::packaged_script::*;
use crate::operator::parquet_export::*;
use crate::operator::process::*;
use crate::operator::splink::*;
use crate::operator::statsforecast::*;
use crate::operator::surprise::*;
use crate::operator::umap_project::*;
use crate::operator::uv::*;
use crate::operator::ydf::*;
use crate::storage::{OpendalCredential, OpendalCredentialKind};

mod datapackage_describe;
mod fetch_cache;
mod finetype_validate;
mod packaged_scripts;
mod parquet_export;
mod processes;
mod protected_writes;
mod step_secrets;
mod transport;
mod umap_project;
mod uv_scripts;

pub(super) fn test_ctx<'a>(dir: &'a Path, env: &'a HashMap<String, String>) -> OpContext<'a> {
    static EMPTY_SECRETS: std::sync::OnceLock<std::sync::Mutex<Vec<String>>> =
        std::sync::OnceLock::new();
    OpContext {
        dir,
        db_path: dir,
        env,
        dotenv: no_dotenv(),
        timeout: None,
        cache: None,
        packs: HashMap::new(),
        step_name: "test",
        workspace_key: None,
        source_dir: dir,
        force: false,
        publish: false,
        no_publish: false,
        offline: false,
        assets: crate::local_assets::run_plan::AssetRunOptions::default(),
        forwarded_secrets: EMPTY_SECRETS.get_or_init(|| std::sync::Mutex::new(Vec::new())),
        rotated_secrets: None,
        secrets: ResolvedStepSecrets::empty(),
        strip_env: no_strip_env(),
        scrubber: no_scrubber(),
        parent_inputs: no_parent_inputs(),
        connection: None,
    }
}

fn field(name: &str, extra: serde_json::Value) -> serde_json::Value {
    let mut obj = extra.as_object().cloned().unwrap_or_default();
    obj.insert(
        "name".to_string(),
        serde_json::Value::String(name.to_string()),
    );
    serde_json::Value::Object(obj)
}

// ── statsforecast and surprise ─────────────────────────────────────────────

fn statsforecast_with(extra: &str) -> Value {
    serde_yaml::from_str(&format!(
        "input: build/in.parquet\ntime: month\nvalue: sales\nhorizon: 3\nout: build/out.parquet\n{extra}"
    ))
    .unwrap()
}

fn surprise_with(extra: &str) -> Value {
    serde_yaml::from_str(&format!(
        "ratings: build/r.parquet\nuser: person\nitem: film\nrating: stars\nout: build/out.parquet\n{extra}"
    ))
    .unwrap()
}

// ── the redirect fixture ────────────────────────────────────────────────
//
// A loopback origin with a dataset host's shape: `/file` answers `302` with a
// RELATIVE `Location`, and the redirect target `/blob` answers `200` under
// `STORAGE_VALIDATOR` and `304` to a conditional request carrying it. What the
// `302` itself carries is per-test, which is the axis the fetch has to get right.
// It records every request head it receives and every payload byte it writes,
// which is what the assertions below read.
#[cfg(feature = "http-fetch")]
mod origin {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    pub const PAYLOAD: &[u8] = b"the artifact bytes, transferred at most once";
    pub const STORAGE_VALIDATOR: &str = "\"storage-object-id\"";

    /// The headers the `302` from `/file` carries, and whether `/file` itself
    /// honours a conditional request.
    #[derive(Default)]
    pub struct Spec {
        /// Served as `X-Linked-ETag` on the redirect when set.
        pub linked: Option<String>,
        /// Served as `Last-Modified` on the redirect when set.
        pub redirect_last_modified: Option<String>,
        /// When true, `/file` answers `304` to an `If-None-Match` matching
        /// `linked`; when false it always redirects.
        pub honour_conditional: bool,
    }

    impl Spec {
        /// The dataset-host shape: a `302` carrying `linked`, answering `304` to
        /// a conditional request that replays it.
        pub fn linked(validator: &str) -> Self {
            Self {
                linked: Some(validator.to_string()),
                honour_conditional: true,
                ..Self::default()
            }
        }

        /// The same `302`, from an origin that ignores conditional requests.
        pub fn linked_unconditional(validator: &str) -> Self {
            Self {
                linked: Some(validator.to_string()),
                ..Self::default()
            }
        }
    }

    #[derive(Default)]
    pub struct Log {
        /// Request-target of each request, in arrival order.
        pub paths: Vec<String>,
        /// Full request head of each request, in arrival order.
        pub heads: Vec<String>,
        /// Payload bytes written to clients.
        pub bytes_served: usize,
    }

    pub struct Origin {
        port: u16,
        log: Arc<Mutex<Log>>,
    }

    impl Origin {
        pub fn start(spec: Spec) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let log = Arc::new(Mutex::new(Log::default()));
            let served = Arc::clone(&log);
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    serve(stream, &served, &spec);
                }
            });
            Self { port, log }
        }

        pub fn url(&self, path: &str) -> String {
            format!("http://127.0.0.1:{}{}", self.port, path)
        }

        pub fn hits(&self, path: &str) -> usize {
            self.log
                .lock()
                .unwrap()
                .paths
                .iter()
                .filter(|p| *p == path)
                .count()
        }

        pub fn bytes_served(&self) -> usize {
            self.log.lock().unwrap().bytes_served
        }

        pub fn heads(&self) -> Vec<String> {
            self.log.lock().unwrap().heads.clone()
        }
    }

    /// True when the request head replays `validator` in `If-None-Match`.
    fn replays(head: &str, validator: &str) -> bool {
        head.to_ascii_lowercase().contains(&format!(
            "if-none-match: {}",
            validator.to_ascii_lowercase()
        ))
    }

    fn serve(mut stream: TcpStream, log: &Arc<Mutex<Log>>, spec: &Spec) {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match stream.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => return,
            }
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
        let origin_304 =
            spec.honour_conditional && spec.linked.as_deref().is_some_and(|v| replays(&head, v));
        let target_304 = replays(&head, STORAGE_VALIDATOR);

        let mut l = log.lock().unwrap();
        l.paths.push(path.clone());
        l.heads.push(head);
        let serve_body = path == "/blob" && !target_304;
        let response = if path == "/blob" {
            if target_304 {
                "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".to_string()
            } else {
                l.bytes_served += PAYLOAD.len();
                format!(
                    "HTTP/1.1 200 OK\r\nETag: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    STORAGE_VALIDATOR,
                    PAYLOAD.len()
                )
            }
        } else if origin_304 {
            "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".to_string()
        } else {
            let mut r = "HTTP/1.1 302 Found\r\nLocation: /blob\r\n".to_string();
            if let Some(ref v) = spec.linked {
                r.push_str(&format!("X-Linked-ETag: {}\r\n", v));
            }
            if let Some(ref lm) = spec.redirect_last_modified {
                r.push_str(&format!("Last-Modified: {}\r\n", lm));
            }
            r.push_str("Content-Length: 0\r\nConnection: close\r\n\r\n");
            r
        };
        drop(l);
        let _ = stream.write_all(response.as_bytes());
        if serve_body {
            let _ = stream.write_all(PAYLOAD);
        }
        let _ = stream.flush();
    }
}

#[cfg(feature = "http-fetch")]
fn payload_digest() -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(origin::PAYLOAD))
}

// ── the shared fetch cache ──────────────────────────────────────────────
//
// The fixture above is a whole origin, so these read the same counters the
// freshness tests do: `bytes_served` is the number that has to stop growing when a
// second Protocol wants bytes a first one already has.

/// An opaque validator — no content hash inside it, so a `304` is the only way the
/// origin can decline to re-send the payload. That isolates the conditional
/// request; the declared-hash shortcut has its own test below.
#[cfg(feature = "http-fetch")]
const OPAQUE: &str = "\"opaque-v1\"";

/// A cache under a directory of its own, returned with the directory so the
/// caller keeps it alive.
#[cfg(feature = "http-fetch")]
fn shared_cache() -> (tempfile::TempDir, crate::fetch_cache::FetchCache) {
    let store = tempfile::tempdir().unwrap();
    let cache = crate::fetch_cache::FetchCache::at(store.path().join("cache"));
    (store, cache)
}

/// One Protocol's fetch of `url`, with whatever cache the run has and any extra
/// `with:` lines the test needs.
#[cfg(feature = "http-fetch")]
fn fetch_with(
    dir: &Path,
    url: &str,
    cache: Option<&crate::fetch_cache::FetchCache>,
    extra: &str,
) -> Result<StepOutput> {
    let env = HashMap::new();
    let with: Value =
        serde_yaml::from_str(&format!("url: {url}\nout: build/artifact.bin\n{extra}")).unwrap();
    HttpFetch.run(
        &with,
        &OpContext {
            dir,
            db_path: dir,
            env: &env,
            dotenv: no_dotenv(),
            timeout: None,
            cache,
            packs: HashMap::new(),
            step_name: "fetch",
            workspace_key: None,
            source_dir: dir,
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
            rotated_secrets: None,
            secrets: ResolvedStepSecrets::empty(),
            strip_env: no_strip_env(),
            scrubber: no_scrubber(),
            parent_inputs: no_parent_inputs(),
            connection: None,
        },
    )
}

#[cfg(feature = "http-fetch")]
fn artifact(dir: &Path) -> PathBuf {
    dir.join("build/artifact.bin")
}
