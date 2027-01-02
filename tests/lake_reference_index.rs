//! End-to-end CLI and S3 loopback integration tests for `arc lake reference-index`
//! (`build`, `publish`, `verify`) and `ducklake_write@1`'s `reference_index:` option.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use flate2::read::GzDecoder;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::common;
use common::strip_ansi;

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn make_parquet(path: &Path, sql_select: &str) -> Vec<u8> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let conn = duckdb::Connection::open_in_memory().unwrap();
    let escaped = path.display().to_string().replace('\'', "''");
    conn.execute_batch(&format!(
        "COPY ({sql_select}) TO '{escaped}' (FORMAT PARQUET);"
    ))
    .unwrap();
    fs::read(path).unwrap()
}

#[derive(Clone, Debug)]
struct StoredObject {
    bytes: Vec<u8>,
    etag: String,
    sha256: Option<String>,
    cache_control: Option<String>,
    content_type: Option<String>,
}

#[derive(Clone, Debug)]
struct RecordedReq {
    method: String,
    path: String,
    query: String,
    headers: BTreeMap<String, String>,
}

#[derive(Default)]
struct ServerState {
    /// Objects in the bucket, keyed by store key (without leading `/` or bucket name).
    objects: BTreeMap<String, StoredObject>,
    /// Recorded requests against the S3 path (`/s3/<bucket>/<key>`).
    s3_requests: Vec<RecordedReq>,
    /// Optional HTTP status to inject on PUT for a specific key (e.g. 500 or 302).
    fail_put_key: Option<(String, u16)>,
}

/// Loopback HTTP server serving BOTH:
/// - Public reads at `/<key>` (GET/HEAD with single byte ranges, stripping `?v=...`), AND
/// - Path-style S3 endpoint at `/s3/<bucket>/<key>` (GET/HEAD/PUT, verifying presigned
///   SigV4 query params, recording headers and storing `x-amz-meta-sha256`, `Cache-Control`,
///   and `Content-Type`).
struct MockLakeS3 {
    port: u16,
    bucket: String,
    state: Arc<Mutex<ServerState>>,
}

impl MockLakeS3 {
    fn start(bucket: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(ServerState::default()));
        let bucket_owned = bucket.to_string();
        let state_bg = Arc::clone(&state);
        let bucket_bg = bucket_owned.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = Arc::clone(&state_bg);
                let bucket = bucket_bg.clone();
                std::thread::spawn(move || {
                    let _ = handle_conn(stream, &bucket, &state);
                });
            }
        });
        Self {
            port,
            bucket: bucket_owned,
            state,
        }
    }

    fn public_base(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }

    fn public_url(&self, key: &str) -> String {
        format!(
            "http://127.0.0.1:{}/{}",
            self.port,
            key.trim_start_matches('/')
        )
    }

    fn s3_endpoint(&self) -> String {
        format!("http://127.0.0.1:{}/s3", self.port)
    }

    fn get_object(&self, key: &str) -> Option<StoredObject> {
        self.state.lock().unwrap().objects.get(key).cloned()
    }

    fn s3_requests(&self) -> Vec<RecordedReq> {
        self.state.lock().unwrap().s3_requests.clone()
    }

    fn clear_s3_requests(&self) {
        self.state.lock().unwrap().s3_requests.clear();
    }

    fn set_cache_control(&self, key: &str, cc: Option<&str>) {
        if let Some(obj) = self.state.lock().unwrap().objects.get_mut(key) {
            obj.cache_control = cc.map(str::to_string);
        }
    }

    fn set_fail_put(&self, key: Option<(&str, u16)>) {
        self.state.lock().unwrap().fail_put_key = key.map(|(k, s)| (k.to_string(), s));
    }
}

fn parse_range(header: &str, len: usize) -> Option<(usize, usize)> {
    let spec = header.trim().strip_prefix("bytes=")?;
    let (start, end) = spec.split_once('-')?;
    let (s, e) = if start.is_empty() {
        let suffix: usize = end.parse().ok()?;
        (len.saturating_sub(suffix), len.checked_sub(1)?)
    } else {
        let s: usize = start.parse().ok()?;
        let e = if end.is_empty() {
            len.checked_sub(1)?
        } else {
            end.parse::<usize>().ok()?.min(len.checked_sub(1)?)
        };
        (s, e)
    };
    (s <= e && e < len).then_some((s, e))
}

fn handle_conn(
    stream: TcpStream,
    bucket: &str,
    state: &Arc<Mutex<ServerState>>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut out = stream;
    loop {
        let mut req_line = String::new();
        if reader.read_line(&mut req_line)? == 0 {
            return Ok(());
        }
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let target = parts.next().unwrap_or_default().to_string();
        let mut headers = BTreeMap::new();
        let mut content_length: usize = 0;
        let mut close = false;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                let kl = k.trim().to_ascii_lowercase();
                let vl = v.trim().to_string();
                if kl == "content-length" {
                    content_length = vl.parse().unwrap_or(0);
                } else if kl == "connection" {
                    close = vl.eq_ignore_ascii_case("close");
                }
                headers.insert(kl, vl);
            }
        }
        let mut body = vec![0u8; content_length];
        if content_length > 0 {
            reader.read_exact(&mut body)?;
        }

        let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
        let s3_prefix = format!("/s3/{bucket}/");
        if let Some(key) = path.strip_prefix(&s3_prefix) {
            let key = key.to_string();
            // Verify presigned SigV4 OR Authorization header is present.
            let signed = query.contains("X-Amz-Signature=")
                || headers
                    .get("authorization")
                    .is_some_and(|a| a.starts_with("AWS4-HMAC-SHA256 "));
            if !signed {
                out.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")?;
                out.flush()?;
                if close {
                    return Ok(());
                }
                continue;
            }
            let mut st = state.lock().unwrap();
            st.s3_requests.push(RecordedReq {
                method: method.clone(),
                path: path.to_string(),
                query: query.to_string(),
                headers: headers.clone(),
            });
            match method.as_str() {
                "HEAD" => {
                    if let Some(obj) = st.objects.get(&key) {
                        let mut resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: {}\r\n",
                            obj.bytes.len(),
                            obj.etag
                        );
                        if let Some(sha) = &obj.sha256 {
                            resp.push_str(&format!("x-amz-meta-sha256: {sha}\r\n"));
                        }
                        if let Some(cc) = &obj.cache_control {
                            resp.push_str(&format!("Cache-Control: {cc}\r\n"));
                        }
                        if let Some(ct) = &obj.content_type {
                            resp.push_str(&format!("Content-Type: {ct}\r\n"));
                        }
                        resp.push_str("\r\n");
                        out.write_all(resp.as_bytes())?;
                    } else {
                        out.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")?;
                    }
                }
                "GET" => {
                    if let Some(obj) = st.objects.get(&key) {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: {}\r\n\r\n",
                            obj.bytes.len(),
                            obj.etag
                        );
                        out.write_all(resp.as_bytes())?;
                        out.write_all(&obj.bytes)?;
                    } else {
                        out.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")?;
                    }
                }
                "PUT" => {
                    if let Some((fail_k, code)) = &st.fail_put_key
                        && fail_k == &key
                    {
                        let status = match *code {
                            302 => "302 Found\r\nLocation: http://127.0.0.1/redirected",
                            500 => "500 Internal Server Error",
                            _ => "500 Error",
                        };
                        out.write_all(
                            format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n").as_bytes(),
                        )?;
                        out.flush()?;
                        if close {
                            return Ok(());
                        }
                        continue;
                    }
                    // Conditional headers used by ducklake_write@1.
                    if let Some(want) = headers.get("if-match") {
                        let cur = st.objects.get(&key).map(|o| o.etag.as_str());
                        if cur != Some(want.as_str()) {
                            out.write_all(
                                b"HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\n\r\n",
                            )?;
                            out.flush()?;
                            if close {
                                return Ok(());
                            }
                            continue;
                        }
                    }
                    if headers.get("if-none-match").is_some_and(|v| v == "*")
                        && st.objects.contains_key(&key)
                    {
                        out.write_all(
                            b"HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\n\r\n",
                        )?;
                        out.flush()?;
                        if close {
                            return Ok(());
                        }
                        continue;
                    }
                    let etag = format!("\"{}\"", sha256_hex(&body));
                    st.objects.insert(
                        key,
                        StoredObject {
                            bytes: body,
                            etag: etag.clone(),
                            sha256: headers.get("x-amz-meta-sha256").cloned(),
                            cache_control: headers.get("cache-control").cloned(),
                            content_type: headers.get("content-type").cloned(),
                        },
                    );
                    out.write_all(
                        format!("HTTP/1.1 200 OK\r\nETag: {etag}\r\nContent-Length: 0\r\n\r\n")
                            .as_bytes(),
                    )?;
                }
                _ => {
                    out.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n")?;
                }
            }
        } else {
            // Public read of `/<key>`.
            let key = path.trim_start_matches('/');
            let obj = state.lock().unwrap().objects.get(key).cloned();
            let head = method.eq_ignore_ascii_case("HEAD");
            match obj {
                Some(obj) if method == "GET" || head => {
                    let (status, slice, content_range) = match headers
                        .get("range")
                        .and_then(|r| parse_range(r, obj.bytes.len()))
                    {
                        Some((s, e)) => (
                            "206 Partial Content",
                            &obj.bytes[s..=e],
                            Some(format!("bytes {s}-{e}/{}", obj.bytes.len())),
                        ),
                        None => ("200 OK", &obj.bytes[..], None),
                    };
                    let mut resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\n\
                         ETag: {}\r\nLast-Modified: Thu, 01 Jan 2026 00:00:00 GMT\r\n",
                        slice.len(),
                        obj.etag
                    );
                    if let Some(cr) = content_range {
                        resp.push_str(&format!("Content-Range: {cr}\r\n"));
                    }
                    resp.push_str("\r\n");
                    out.write_all(resp.as_bytes())?;
                    if !head {
                        out.write_all(slice)?;
                    }
                }
                Some(_) => {
                    out.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n")?;
                }
                None => {
                    out.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")?;
                }
            }
        }
        out.flush()?;
        if close {
            return Ok(());
        }
    }
}

fn run_arc(cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
    cmd.current_dir(cwd)
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .args(args);
    for var in [
        "ARC_RI_KEY_ID",
        "ARC_RI_SECRET",
        "ARC_RI_ENDPOINT",
        "ARC_RI_REGION",
        "ARC_PUBLISH",
    ] {
        cmd.env_remove(var);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn arc");
    (
        out.status.code(),
        strip_ansi(&String::from_utf8_lossy(&out.stdout)),
        strip_ansi(&String::from_utf8_lossy(&out.stderr)),
    )
}

/// Seed a Protocol that publishes `census.fips` via `ducklake_write@1` into `server`.
fn write_fips_protocol(
    dir: &Path,
    server: &MockLakeS3,
    rows_sql: &str,
    ref_index_block: &str,
) -> PathBuf {
    fs::create_dir_all(dir.join("data")).unwrap();
    make_parquet(&dir.join("data/fips.parquet"), rows_sql);
    let desc = json!({
        "name": "fips",
        "title": "US FIPS Codes",
        "description": "US county FIPS codes.",
        "homepage": "https://meridian.online/datasets/census/fips",
        "licenses": [{"name": "CC0-1.0", "title": "Public Domain"}],
        "resources": [{
            "name": "fips",
            "format": "parquet",
            "path": server.public_url("census/fips.parquet"),
            "schema": {
                "primaryKey": ["code"],
                "fields": [
                    {"name": "code", "type": "string", "x-finetype-label": "representation.identifier.numeric_code", "constraints": {"pattern": "^[0-9]{5}$"}},
                    {"name": "name", "type": "string"}
                ]
            }
        }]
    });
    fs::write(
        dir.join("fips.datapackage.json"),
        serde_json::to_string_pretty(&desc).unwrap(),
    )
    .unwrap();
    let manifest = format!(
        r#"name: fips
db: build/fips.duckdb
steps:
  - name: publish
    op: ducklake_write@1
    with:
      public_base: {base}
      catalog: catalog/open.ducklake
      data_path: lake/
      local_catalog: build/lake/open.ducklake
{ref_index_block}      tables:
        - table: census.fips
          from: data/fips.parquet
          descriptor: fips.datapackage.json
          readable_copy: census/fips.parquet
      credential:
        type: s3
        bucket: {bucket}
        env:
          key_id: ARC_RI_KEY_ID
          secret: ARC_RI_SECRET
          endpoint: ARC_RI_ENDPOINT
          region: ARC_RI_REGION
"#,
        base = server.public_base(),
        bucket = server.bucket,
    );
    fs::write(dir.join("arcform.yaml"), manifest).unwrap();
    dir.to_path_buf()
}

fn s3_env(server: &MockLakeS3) -> Vec<(&'static str, String)> {
    vec![
        ("ARC_RI_KEY_ID", "AKIA_TEST_KEY".to_string()),
        ("ARC_RI_SECRET", "SUPER_SECRET_NEVER_PRINT".to_string()),
        ("ARC_RI_ENDPOINT", server.s3_endpoint()),
        ("ARC_RI_REGION", "auto".to_string()),
    ]
}

fn decode_gz_json(bytes: &[u8]) -> Value {
    let mut raw = Vec::new();
    GzDecoder::new(bytes).read_to_end(&mut raw).unwrap();
    serde_json::from_slice(&raw).unwrap()
}

#[test]
fn cli_build_publish_and_verify_round_trip_with_s3_headers_and_idempotency() {
    let tmp = TempDir::new().unwrap();
    let server = MockLakeS3::start("meridian-open");
    let proto_dir = tmp.path().join("proto");
    write_fips_protocol(
        &proto_dir,
        &server,
        "SELECT * FROM (VALUES ('06001', 'Alameda'), ('06037', 'Los Angeles')) t(code, name)",
        "",
    );

    // Publish the table into the mock lake so the catalogue, data files, readable copy
    // and run log are all live on the mock S3 + public server.
    let env_owned = s3_env(&server);
    let env_refs: Vec<(&str, &str)> = env_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let (code, stdout, stderr) = run_arc(&proto_dir, &["run", "--publish"], &env_refs);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    // Write a declarative policy config file.
    let config_path = tmp.path().join("reference-index.yaml");
    fs::write(
        &config_path,
        r#"
homepage_base: https://meridian.online/datasets
tables:
  census.fips:
    keys:
      code:
        normalisation: fips_code
        name_hints: [fips, fips_code, county_fips]
"#,
    )
    .unwrap();

    let catalog_url = server.public_url("catalog/open.ducklake");
    let out1 = tmp.path().join("idx1.json.gz");
    let out2 = tmp.path().join("idx2.json.gz");

    // 1. `arc lake reference-index build` produces deterministic gzipped ReferenceIndex v1.
    for out_path in [&out1, &out2] {
        let (c, so, se) = run_arc(
            tmp.path(),
            &[
                "lake",
                "reference-index",
                "build",
                "--catalog",
                &catalog_url,
                "--out",
                out_path.to_str().unwrap(),
                "--config",
                config_path.to_str().unwrap(),
                "--generated-at",
                "2027-01-02T00:00:00Z",
                "--quiet",
            ],
            &[],
        );
        assert_eq!(c, Some(0), "stdout:\n{so}\nstderr:\n{se}");
    }
    let gz1 = fs::read(&out1).unwrap();
    let gz2 = fs::read(&out2).unwrap();
    assert_eq!(gz1, gz2, "two builds must produce byte-identical gzip");
    assert_eq!(&gz1[4..8], &[0, 0, 0, 0], "gzip mtime must be 0");

    let doc = decode_gz_json(&gz1);
    assert_eq!(doc["version"], 1);
    assert_eq!(doc["generated_at"], "2027-01-02T00:00:00Z");
    assert_eq!(doc["catalog_url"], catalog_url);
    assert_eq!(doc["datasets"].as_array().unwrap().len(), 1);
    assert_eq!(doc["datasets"][0]["id"], "census/fips");
    assert_eq!(doc["datasets"][0]["keys"][0]["normalisation"], "fips_code");

    // 2. `verify --file` passes (exit 0) and fails (exit 1) when tampered.
    let (c, so, se) = run_arc(
        tmp.path(),
        &[
            "lake",
            "reference-index",
            "verify",
            "--catalog",
            &catalog_url,
            "--file",
            out1.to_str().unwrap(),
            "--config",
            config_path.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(c, Some(0), "stdout:\n{so}\nstderr:\n{se}");
    assert!(so.contains("verify: ok:"), "{so}");

    let corrupt = tmp.path().join("corrupt.json.gz");
    fs::write(&corrupt, b"not gzip at all").unwrap();
    let (c, _, _) = run_arc(
        tmp.path(),
        &[
            "lake",
            "reference-index",
            "verify",
            "--catalog",
            &catalog_url,
            "--file",
            corrupt.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(c, Some(1));

    // Missing file exits 2 (operational fault).
    let (c, _, _) = run_arc(
        tmp.path(),
        &[
            "lake",
            "reference-index",
            "verify",
            "--catalog",
            &catalog_url,
            "--file",
            tmp.path().join("does-not-exist.json.gz").to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(c, Some(2));

    // 3. `publish --dry-run` works with zero credentials and makes no S3 calls.
    server.clear_s3_requests();
    let (c, so, se) = run_arc(
        tmp.path(),
        &[
            "lake",
            "reference-index",
            "publish",
            "--catalog",
            &catalog_url,
            "--config",
            config_path.to_str().unwrap(),
            "--dry-run",
            "--quiet",
        ],
        &[],
    );
    assert_eq!(c, Some(0), "stdout:\n{so}\nstderr:\n{se}");
    assert!(so.contains("dry-run:"), "{so}");
    assert!(server.s3_requests().is_empty());

    // 4. `publish` with missing credentials exits 2 before indexing and never leaks secrets.
    let (c, _, se) = run_arc(
        tmp.path(),
        &[
            "lake",
            "reference-index",
            "publish",
            "--catalog",
            &catalog_url,
            "--bucket",
            "meridian-open",
            "--credential-env",
            "s3:endpoint=ARC_RI_ENDPOINT,key_id=ARC_RI_KEY_ID,secret=ARC_RI_SECRET,region=ARC_RI_REGION",
            "--quiet",
        ],
        &[],
    );
    assert_eq!(c, Some(2), "{se}");
    assert!(se.contains("ARC_RI_ENDPOINT"), "{se}");

    // 5. Real `publish` uploads with Content-Type, Cache-Control, signed x-amz-meta-sha256.
    server.clear_s3_requests();
    let cred_spec = "s3:endpoint=ARC_RI_ENDPOINT,key_id=ARC_RI_KEY_ID,secret=ARC_RI_SECRET,region=ARC_RI_REGION";
    let (c, so, se) = run_arc(
        tmp.path(),
        &[
            "lake",
            "reference-index",
            "publish",
            "--catalog",
            &catalog_url,
            "--bucket",
            "meridian-open",
            "--credential-env",
            cred_spec,
            "--config",
            config_path.to_str().unwrap(),
            "--generated-at",
            "2027-01-02T00:00:00Z",
            "--quiet",
        ],
        &env_refs,
    );
    assert_eq!(c, Some(0), "stdout:\n{so}\nstderr:\n{se}");
    assert!(
        so.contains("uploaded meridian-open/catalog/reference-index.json.gz"),
        "{so}"
    );
    assert!(!so.contains("SUPER_SECRET_NEVER_PRINT") && !se.contains("SUPER_SECRET_NEVER_PRINT"));

    let uploaded = server
        .get_object("catalog/reference-index.json.gz")
        .expect("uploaded object");
    assert_eq!(uploaded.content_type.as_deref(), Some("application/gzip"));
    assert_eq!(
        uploaded.cache_control.as_deref(),
        Some("public, max-age=60")
    );
    assert_eq!(
        uploaded.sha256.as_deref(),
        Some(sha256_hex(&uploaded.bytes).as_str())
    );
    let put_req = server
        .s3_requests()
        .into_iter()
        .find(|r| r.method == "PUT" && r.path.ends_with("/catalog/reference-index.json.gz"))
        .expect("PUT request recorded");
    assert!(
        put_req.query.contains("x-amz-meta-sha256"),
        "{}",
        put_req.query
    );
    assert!(put_req.query.contains("content-type"), "{}", put_req.query);
    assert_eq!(
        put_req.headers.get("content-type").map(String::as_str),
        Some("application/gzip")
    );
    assert_eq!(
        put_req.headers.get("cache-control").map(String::as_str),
        Some("public, max-age=60")
    );
    assert_eq!(
        put_req.headers.get("x-amz-meta-sha256").map(String::as_str),
        Some(sha256_hex(&uploaded.bytes).as_str())
    );

    // 6. `verify --url --bypass-edge` passes against the uploaded object.
    let index_url = server.public_url("catalog/reference-index.json.gz");
    let (c, so, se) = run_arc(
        tmp.path(),
        &[
            "lake",
            "reference-index",
            "verify",
            "--catalog",
            &catalog_url,
            "--url",
            &index_url,
            "--config",
            config_path.to_str().unwrap(),
            "--bypass-edge",
        ],
        &[],
    );
    assert_eq!(c, Some(0), "stdout:\n{so}\nstderr:\n{se}");

    // 7. Second `publish` is unchanged (HEAD only, no PUT).
    server.clear_s3_requests();
    let (c, so, se) = run_arc(
        tmp.path(),
        &[
            "lake",
            "reference-index",
            "publish",
            "--catalog",
            &catalog_url,
            "--bucket",
            "meridian-open",
            "--credential-env",
            cred_spec,
            "--config",
            config_path.to_str().unwrap(),
            "--generated-at",
            "2027-01-02T00:00:00Z",
            "--quiet",
        ],
        &env_refs,
    );
    assert_eq!(c, Some(0), "stdout:\n{so}\nstderr:\n{se}");
    assert!(
        so.contains("unchanged at meridian-open/catalog/reference-index.json.gz"),
        "{so}"
    );
    assert!(
        server.s3_requests().iter().all(|r| r.method == "HEAD"),
        "{:?}",
        server.s3_requests()
    );

    // 8. Stale Cache-Control on remote triggers repair PUT even with identical SHA-256.
    server.set_cache_control(
        "catalog/reference-index.json.gz",
        Some("public, max-age=86400"),
    );
    server.clear_s3_requests();
    let (c, so, se) = run_arc(
        tmp.path(),
        &[
            "lake",
            "reference-index",
            "publish",
            "--catalog",
            &catalog_url,
            "--bucket",
            "meridian-open",
            "--credential-env",
            cred_spec,
            "--config",
            config_path.to_str().unwrap(),
            "--generated-at",
            "2027-01-02T00:00:00Z",
            "--quiet",
        ],
        &env_refs,
    );
    assert_eq!(c, Some(0), "stdout:\n{so}\nstderr:\n{se}");
    assert!(so.contains("uploaded"), "{so}");
    assert_eq!(
        server
            .get_object("catalog/reference-index.json.gz")
            .unwrap()
            .cache_control
            .as_deref(),
        Some("public, max-age=60")
    );

    // 9. HTTP 302 redirect on S3 PUT is refused (never treated as 2xx or followed).
    server.set_fail_put(Some(("catalog/reference-index.json.gz", 302)));
    let (c, _, se) = run_arc(
        tmp.path(),
        &[
            "lake",
            "reference-index",
            "publish",
            "--catalog",
            &catalog_url,
            "--bucket",
            "meridian-open",
            "--credential-env",
            cred_spec,
            "--config",
            config_path.to_str().unwrap(),
            "--force",
            "--quiet",
        ],
        &env_refs,
    );
    assert_eq!(c, Some(2), "{se}");
    assert!(se.contains("HTTP 302"), "{se}");
    assert!(!se.contains("SUPER_SECRET_NEVER_PRINT"), "{se}");
}

#[test]
fn ducklake_write_reference_index_live_unchanged_failure_after_commit_and_local_fallback() {
    let tmp = TempDir::new().unwrap();
    let server = MockLakeS3::start("meridian-open");
    let proto_dir = tmp.path().join("proto");
    fs::create_dir_all(&proto_dir).unwrap();
    fs::write(
        proto_dir.join("reference-index.yaml"),
        r#"
homepage_base: https://meridian.online/datasets
tables:
  census.fips:
    keys:
      code:
        normalisation: fips_code
        name_hints: [fips, fips_code]
"#,
    )
    .unwrap();
    write_fips_protocol(
        &proto_dir,
        &server,
        "SELECT * FROM (VALUES ('06001', 'Alameda'), ('06037', 'Los Angeles')) t(code, name)",
        "      reference_index:\n        config: reference-index.yaml\n",
    );

    let env_owned = s3_env(&server);
    let env_refs: Vec<(&str, &str)> = env_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();

    // 1. Live publish builds and uploads catalog/reference-index.json.gz automatically.
    let (c, so, se) = run_arc(&proto_dir, &["run", "--publish"], &env_refs);
    assert_eq!(c, Some(0), "stdout:\n{so}\nstderr:\n{se}");
    assert!(
        se.contains("reference index uploaded at catalog/reference-index.json.gz"),
        "{se}"
    );
    let uploaded = server
        .get_object("catalog/reference-index.json.gz")
        .expect("reference index uploaded by ducklake_write@1");
    assert_eq!(uploaded.content_type.as_deref(), Some("application/gzip"));
    assert_eq!(
        uploaded.cache_control.as_deref(),
        Some("public, max-age=60")
    );

    // Verify the index matches the catalogue via `arc lake reference-index verify`.
    let (vc, vso, vse) = run_arc(
        &proto_dir,
        &[
            "lake",
            "reference-index",
            "verify",
            "--catalog",
            &server.public_url("catalog/open.ducklake"),
            "--url",
            &server.public_url("catalog/reference-index.json.gz"),
            "--config",
            proto_dir.join("reference-index.yaml").to_str().unwrap(),
            "--bypass-edge",
        ],
        &[],
    );
    assert_eq!(vc, Some(0), "stdout:\n{vso}\nstderr:\n{vse}");

    // 2. Unchanged re-run commits nothing and reports reference_index unchanged with no PUT.
    server.clear_s3_requests();
    let before_unchanged: std::collections::BTreeSet<PathBuf> =
        fs::read_dir(proto_dir.join("build/.arcform/runs"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
    let (c, so, se) = run_arc(&proto_dir, &["run", "--publish"], &env_refs);
    assert_eq!(c, Some(0), "stdout:\n{so}\nstderr:\n{se}");
    assert!(
        se.contains("reference index unchanged at catalog/reference-index.json.gz"),
        "{se}"
    );
    assert!(
        !server
            .s3_requests()
            .iter()
            .any(|r| r.method == "PUT" && r.path.ends_with("/catalog/reference-index.json.gz")),
        "unchanged re-run must not re-upload reference-index.json.gz"
    );
    let after_unchanged: std::collections::BTreeSet<PathBuf> =
        fs::read_dir(proto_dir.join("build/.arcform/runs"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
    let unchanged_log = after_unchanged
        .difference(&before_unchanged)
        .find(|p| p.extension().is_some_and(|x| x == "json"))
        .expect("unchanged local run log");
    let unchanged_doc: Value = serde_json::from_slice(&fs::read(unchanged_log).unwrap()).unwrap();
    let unchanged_id = unchanged_doc["run"]["run_id"].as_str().unwrap();
    assert_eq!(unchanged_doc["run"]["outcome"], "success");
    assert_eq!(
        unchanged_doc["steps"][0]["report"]["reference_index"]["status"],
        "unchanged"
    );
    let unchanged_stream =
        fs::read_to_string(proto_dir.join(format!("build/.arcform/runs/{unchanged_id}.jsonl")))
            .unwrap();
    let unchanged_done = unchanged_stream
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["event"] == "run_complete")
        .expect("run_complete on unchanged run");
    assert_eq!(unchanged_done["outcome"], "success");

    // 3. Failure after snapshot commit lands: mutate data so a new snapshot commits,
    //    then fail PUT on catalog/reference-index.json.gz with HTTP 500.
    //    Every run record (DuckDB state, local run log, published run log, .jsonl
    //    status stream) MUST agree on outcome = "error" and the same run_id.
    make_parquet(
        &proto_dir.join("data/fips.parquet"),
        "SELECT * FROM (VALUES ('06001', 'Alameda'), ('06037', 'Los Angeles'), ('36061', 'New York')) t(code, name)",
    );
    server.set_fail_put(Some(("catalog/reference-index.json.gz", 500)));
    let before_runs: std::collections::BTreeSet<PathBuf> =
        fs::read_dir(proto_dir.join("build/.arcform/runs"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
    let (c, _, se) = run_arc(&proto_dir, &["run", "--publish"], &env_refs);
    assert_ne!(
        c,
        Some(0),
        "expected failure when reference-index upload fails"
    );
    assert!(se.contains("500"), "{se}");
    assert!(!se.contains("SUPER_SECRET_NEVER_PRINT"), "{se}");

    let after_runs: std::collections::BTreeSet<PathBuf> =
        fs::read_dir(proto_dir.join("build/.arcform/runs"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
    let new_local_log = after_runs
        .difference(&before_runs)
        .find(|p| p.extension().is_some_and(|x| x == "json"))
        .expect("new local run log")
        .clone();
    let local_doc: Value = serde_json::from_slice(&fs::read(&new_local_log).unwrap()).unwrap();
    let run_id = local_doc["run"]["run_id"].as_str().unwrap().to_string();
    assert_eq!(local_doc["run"]["outcome"], "error");

    // DuckDB state agrees on the failure outcome ("failed") and the same run_id.
    {
        let db = duckdb::Connection::open(proto_dir.join("build/fips.duckdb")).unwrap();
        let db_outcome: String = db
            .query_row(
                "SELECT outcome FROM _arcform_runs WHERE run_id = ?",
                [&run_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(db_outcome, "failed");
    }

    // Published run log was still uploaded because the snapshot landed, and agrees on error.
    let published_key = format!("runs/{run_id}.json");
    let published_obj = server
        .get_object(&published_key)
        .expect("published run log must be uploaded after snapshot landed");
    let published_doc: Value = serde_json::from_slice(&published_obj.bytes).unwrap();
    assert_eq!(published_doc["run"]["run_id"], run_id);
    assert_eq!(published_doc["run"]["outcome"], "error");

    // Status stream (`<run_id>.jsonl`) agrees on error.
    let stream_text =
        fs::read_to_string(proto_dir.join(format!("build/.arcform/runs/{run_id}.jsonl"))).unwrap();
    let complete_line = stream_text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["event"] == "run_complete")
        .expect("run_complete event in status stream");
    assert_eq!(complete_line["outcome"], "error");

    // 4. Local fallback (no credentials): succeeds offline with valid config,
    //    fails offline with malformed config.
    server.set_fail_put(None);
    server.clear_s3_requests();
    let (c, so, se) = run_arc(&proto_dir, &["run"], &[]);
    assert_eq!(c, Some(0), "stdout:\n{so}\nstderr:\n{se}");
    assert!(
        server.s3_requests().is_empty(),
        "local fallback must make no S3 requests"
    );

    fs::write(
        proto_dir.join("reference-index.yaml"),
        "unknown_field_should_fail: true\n",
    )
    .unwrap();
    let (c, _, se) = run_arc(&proto_dir, &["run"], &[]);
    assert_ne!(
        c,
        Some(0),
        "malformed policy must fail even in local fallback"
    );
    assert!(se.contains("unknown_field_should_fail"), "{se}");
}
