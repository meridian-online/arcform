//! End-to-end and contract tests for secret-backed operator authentication across
//! `http_fetch@1`, `html_link_discover@1`, `dlt@1`, `opendal_fetch@1`, `ducklake_write@1`,
//! and `ducklake_publish@1`.

#![cfg(feature = "cli")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use arcform::spec::{Manifest, required_secrets};

#[allow(dead_code)]
use crate::common;
use common::strip_ansi;

fn run_arc(
    dir: &Path,
    args: &[&str],
    env: &[(&str, &str)],
    remove_env: &[&str],
    stdin_payload: Option<&str>,
) -> (Option<i32>, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
    cmd.current_dir(dir)
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .args(args);
    for k in remove_env {
        cmd.env_remove(k);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    if stdin_payload.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn arc");
    if let Some(payload) = stdin_payload {
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin
            .write_all(payload.as_bytes())
            .expect("write secrets stdin");
    }
    let out = child.wait_with_output().expect("wait arc");
    (
        out.status.code(),
        strip_ansi(&String::from_utf8_lossy(&out.stdout)),
        strip_ansi(&String::from_utf8_lossy(&out.stderr)),
    )
}

struct CapturedRequest {
    path: String,
    headers: Vec<(String, String)>,
}

struct StubHttpServer {
    base_url: String,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    _handle: thread::JoinHandle<()>,
}

impl StubHttpServer {
    fn start(
        expected_requests: usize,
        handler: impl Fn(&str, &[(String, String)]) -> (u16, Vec<(String, String)>, Vec<u8>)
        + Send
        + Sync
        + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_bg = Arc::clone(&requests);
        let handler = Arc::new(handler);

        let handle = thread::spawn(move || {
            for _ in 0..expected_requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() || request_line.is_empty() {
                    continue;
                }
                let path = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_string();
                let mut headers = Vec::new();
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        let key = k.trim().to_ascii_lowercase();
                        let val = v.trim().to_string();
                        if key == "content-length" {
                            content_len = val.parse().unwrap_or(0);
                        }
                        headers.push((key, val));
                    }
                }
                if content_len > 0 {
                    let mut body = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut body);
                }

                let (status, resp_headers, body) = handler(&path, &headers);
                reqs_bg
                    .lock()
                    .unwrap()
                    .push(CapturedRequest { path, headers });

                let reason = match status {
                    200 => "OK",
                    302 => "Found",
                    401 => "Unauthorized",
                    404 => "Not Found",
                    _ => "Status",
                };
                let mut resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in resp_headers {
                    resp.push_str(&format!("{k}: {v}\r\n"));
                }
                resp.push_str("\r\n");
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            requests,
            _handle: handle,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn captured(&self) -> Vec<CapturedRequest> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| CapturedRequest {
                path: r.path.clone(),
                headers: r.headers.clone(),
            })
            .collect()
    }
}

#[test]
fn http_fetch_refuses_literal_authorization_and_cookie_headers() {
    let auth_yaml = r#"name: bad_auth
engine: duckdb
db: build/a.db
steps:
  - name: fetch
    op: http_fetch@1
    with:
      url: https://example.invalid/data.csv
      out: build/data.csv
      headers:
        Authorization: "Bearer super-secret-literal-token-999"
"#;
    let err = Manifest::from_yaml_str(auth_yaml)
        .expect_err("literal Authorization header must be refused")
        .to_string();
    assert!(
        err.contains("headers_env"),
        "refusal should point to headers_env: {err}"
    );
    assert!(
        !err.contains("super-secret-literal-token-999"),
        "refusal must never echo secret header value: {err}"
    );

    let cookie_yaml = r#"name: bad_cookie
engine: duckdb
db: build/a.db
steps:
  - name: fetch
    op: http_fetch@1
    with:
      url: https://example.invalid/data.csv
      out: build/data.csv
      headers:
        cookie: "session=top-secret-cookie-888"
"#;
    let err = Manifest::from_yaml_str(cookie_yaml)
        .expect_err("literal Cookie header must be refused")
        .to_string();
    assert!(
        err.contains("headers_env"),
        "refusal should point to headers_env: {err}"
    );
    assert!(
        !err.contains("top-secret-cookie-888"),
        "refusal must never echo secret cookie value: {err}"
    );

    let dup_yaml = r#"name: dup_headers
engine: duckdb
db: build/a.db
steps:
  - name: fetch
    op: http_fetch@1
    with:
      url: https://example.invalid/data.csv
      out: build/data.csv
      headers:
        x-api-key: "plain"
      headers_env:
        X-API-Key: MY_API_KEY
"#;
    let err = Manifest::from_yaml_str(dup_yaml)
        .expect_err("case-insensitive duplicate across headers and headers_env must be refused")
        .to_string();
    assert!(
        err.to_ascii_lowercase().contains("duplicate"),
        "expected duplicate header refusal: {err}"
    );

    let bad_env_yaml = r#"name: bad_env
engine: duckdb
db: build/a.db
steps:
  - name: fetch
    op: http_fetch@1
    with:
      url: https://example.invalid/data.csv
      out: build/data.csv
      headers_env:
        X-API-Key: "sk-live-secret-not-an-env-name"
"#;
    let err = Manifest::from_yaml_str(bad_env_yaml)
        .expect_err("non-env-var value in headers_env must be refused")
        .to_string();
    assert!(
        !err.contains("sk-live-secret-not-an-env-name"),
        "refusal must never echo rejected value: {err}"
    );

    let discover_bad_yaml = r#"name: discover_bad
engine: duckdb
db: build/a.db
steps:
  - name: discover
    op: html_link_discover@1
    with:
      url: https://example.invalid/index.html
      pattern: '\.csv$'
      out: build/links.txt
      headers:
        Authorization: "Bearer leaked-discover-secret"
"#;
    let err = Manifest::from_yaml_str(discover_bad_yaml)
        .expect_err("html_link_discover must refuse literal Authorization header")
        .to_string();
    assert!(err.contains("headers_env"), "{err}");
    assert!(!err.contains("leaked-discover-secret"), "{err}");
}

#[test]
fn http_fetch_headers_env_bypasses_fetch_cache_and_strips_on_redirect() {
    let server = StubHttpServer::start(4, |path, _headers| {
        if path == "/start" {
            (
                302,
                vec![
                    ("Location".to_string(), "/final".to_string()),
                    ("ETag".to_string(), "\"v1\"".to_string()),
                ],
                Vec::new(),
            )
        } else {
            (
                200,
                vec![("ETag".to_string(), "\"v1\"".to_string())],
                b"id,val\n1,hello\n".to_vec(),
            )
        }
    });

    let cache_dir = tempfile::tempdir().unwrap();
    let dir1 = tempfile::tempdir().unwrap();
    let dir2 = tempfile::tempdir().unwrap();

    let manifest = format!(
        r#"name: cred_fetch
engine: duckdb
db: build/a.db
steps:
  - name: fetch
    op: http_fetch@1
    with:
      url: {url}
      out: build/data.csv
      headers:
        X-Trace: trace-1
      headers_env:
        Authorization:
          env: API_TOK
          prefix: "Bearer "
        X-API-Key: KEY2
"#,
        url = server.url("/start")
    );

    std::fs::write(dir1.path().join("arcform.yaml"), &manifest).unwrap();
    std::fs::write(dir2.path().join("arcform.yaml"), &manifest).unwrap();

    // Verify required_secrets discovery on the manifest.
    let parsed = Manifest::from_yaml_str(&manifest).expect("manifest parses");
    let reqs = required_secrets(&parsed).expect("required_secrets");
    assert_eq!(reqs.len(), 2, "{reqs:?}");
    assert!(
        reqs.iter()
            .any(|r| r.env_var == "API_TOK" && r.required && r.sensitive)
    );
    assert!(
        reqs.iter()
            .any(|r| r.env_var == "KEY2" && r.required && r.sensitive)
    );

    let secrets_json = r#"{"API_TOK":"tok-secret-alpha-1234","KEY2":"key-secret-beta-5678"}"#;
    let cache_path = cache_dir.path().to_string_lossy().to_string();

    // First Protocol runs with shared fetch cache enabled.
    let (code, stdout, stderr) = run_arc(
        dir1.path(),
        &["run", "--secrets-stdin"],
        &[("ARCFORM_FETCH_CACHE", &cache_path)],
        &["API_TOK", "KEY2"],
        Some(secrets_json),
    );
    assert_eq!(code, Some(0), "run 1 failed:\n{stdout}\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir1.path().join("build/data.csv")).unwrap(),
        "id,val\n1,hello\n"
    );

    // Sidecar must never contain secret header values.
    let sidecar =
        std::fs::read_to_string(dir1.path().join("build/data.csv.arcmeta")).unwrap_or_default();
    assert!(!sidecar.contains("tok-secret-alpha-1234"), "{sidecar}");
    assert!(!sidecar.contains("key-secret-beta-5678"), "{sidecar}");

    // Cache must NOT have been populated by a credentialed fetch.
    let cache_entries: Vec<_> = std::fs::read_dir(cache_dir.path()).unwrap().collect();
    assert!(
        cache_entries.is_empty(),
        "credentialed fetch must bypass fetch_cache, found: {cache_entries:?}"
    );

    // Second Protocol with the same cache must still hit origin directly (2 more hops).
    let (code, stdout, stderr) = run_arc(
        dir2.path(),
        &["run", "--secrets-stdin"],
        &[("ARCFORM_FETCH_CACHE", &cache_path)],
        &["API_TOK", "KEY2"],
        Some(secrets_json),
    );
    assert_eq!(code, Some(0), "run 2 failed:\n{stdout}\n{stderr}");

    let captured = server.captured();
    assert_eq!(captured.len(), 4, "expected 2 hops x 2 runs");

    // Hop 0 of run 1 carries BOTH Authorization (with prefix) and X-API-Key, plus literal X-Trace.
    let hop0 = &captured[0];
    assert_eq!(hop0.path, "/start");
    assert!(
        hop0.headers
            .iter()
            .any(|(k, v)| k == "authorization" && v == "Bearer tok-secret-alpha-1234"),
        "hop0 missing Authorization: {:?}",
        hop0.headers
    );
    assert!(
        hop0.headers
            .iter()
            .any(|(k, v)| k == "x-api-key" && v == "key-secret-beta-5678"),
        "hop0 missing X-API-Key: {:?}",
        hop0.headers
    );
    assert!(
        hop0.headers
            .iter()
            .any(|(k, v)| k == "x-trace" && v == "trace-1"),
        "hop0 missing X-Trace: {:?}",
        hop0.headers
    );

    // Hop 1 (302 target) strips BOTH Authorization and X-API-Key, while keeping literal X-Trace.
    let hop1 = &captured[1];
    assert_eq!(hop1.path, "/final");
    assert!(
        !hop1.headers.iter().any(|(k, _)| k == "authorization"),
        "redirect hop leaked Authorization: {:?}",
        hop1.headers
    );
    assert!(
        !hop1.headers.iter().any(|(k, _)| k == "x-api-key"),
        "redirect hop leaked X-API-Key: {:?}",
        hop1.headers
    );
    assert!(
        hop1.headers
            .iter()
            .any(|(k, v)| k == "x-trace" && v == "trace-1"),
        "redirect hop dropped non-secret X-Trace: {:?}",
        hop1.headers
    );
}

#[test]
fn dlt_auth_passes_resolved_credentials_via_0600_auth_file_never_argv() {
    // 1. Validate all 4 auth variants in manifest load & required_secrets discovery.
    let all_variants_yaml = r#"name: dlt_auth_variants
engine: duckdb
db: build/a.db
steps:
  - name: s_bearer
    op: dlt@1
    with:
      source:
        client: { base_url: https://api.example.invalid }
        resources: [{ name: a }]
      auth:
        type: bearer
        token_env: DLT_BEARER_TOK
      out: build/a.jsonl
  - name: s_apikey
    op: dlt@1
    with:
      source:
        client: { base_url: https://api.example.invalid }
        resources: [{ name: b }]
      auth:
        type: api_key
        api_key_env: DLT_API_KEY
        name: X-Custom-Key
        location: query
      out: build/b.jsonl
  - name: s_basic
    op: dlt@1
    with:
      source:
        client: { base_url: https://api.example.invalid }
        resources: [{ name: c }]
      auth:
        type: http_basic
        username_env: DLT_USER
        password_env: DLT_PASS
      out: build/c.jsonl
  - name: s_oauth2
    op: dlt@1
    with:
      source:
        client: { base_url: https://api.example.invalid }
        resources: [{ name: d }]
      auth:
        type: oauth2_client_credentials
        access_token_url: https://auth.example.invalid/token
        client_id_env: DLT_CLIENT_ID
        client_secret_env: DLT_CLIENT_SECRET
        scope: "read:items"
      out: build/d.jsonl
"#;
    let parsed = Manifest::from_yaml_str(all_variants_yaml).expect("all 4 dlt auth variants load");
    let reqs = required_secrets(&parsed).expect("required_secrets");
    let find = |var: &str| {
        reqs.iter()
            .find(|r| r.env_var == var)
            .unwrap_or_else(|| panic!("missing {var} in {reqs:?}"))
    };
    assert!(find("DLT_BEARER_TOK").required && find("DLT_BEARER_TOK").sensitive);
    assert!(find("DLT_API_KEY").required && find("DLT_API_KEY").sensitive);
    assert!(find("DLT_USER").required && !find("DLT_USER").sensitive);
    assert!(find("DLT_PASS").required && find("DLT_PASS").sensitive);
    assert!(find("DLT_CLIENT_ID").required && !find("DLT_CLIENT_ID").sensitive);
    assert!(find("DLT_CLIENT_SECRET").required && find("DLT_CLIENT_SECRET").sensitive);

    // Inline secret field on auth must be refused (deny_unknown_fields), even when the
    // required `token_env` field is also present.
    let inline_bad = r#"name: bad_dlt_auth
engine: duckdb
db: build/a.db
steps:
  - name: s
    op: dlt@1
    with:
      source:
        client: { base_url: https://api.example.invalid }
        resources: [{ name: a }]
      auth:
        type: bearer
        token_env: DLT_TOKEN
        token: "sk-inline-leaked-secret"
      out: build/a.jsonl
"#;
    let inline_err = Manifest::from_yaml_str(inline_bad)
        .expect_err("inline token field on dlt auth must be refused by deny_unknown_fields")
        .to_string();
    assert!(inline_err.contains("token"), "{inline_err}");
    assert!(
        !inline_err.contains("sk-inline-leaked-secret"),
        "refusal must not echo inline secret value: {inline_err}"
    );

    // Literal Authorization or Cookie inside `source.client.headers` or `endpoint.headers`
    // must be refused at manifest load without echoing the secret value.
    let source_hdr_bad = r#"name: bad_dlt_source_hdr
engine: duckdb
db: build/a.db
steps:
  - name: s
    op: dlt@1
    with:
      source:
        client:
          base_url: https://api.example.invalid
          headers:
            Authorization: "Bearer leaked-dlt-header-secret-777"
        resources: [{ name: a }]
      out: build/a.jsonl
"#;
    let err = Manifest::from_yaml_str(source_hdr_bad)
        .expect_err("literal Authorization in dlt source.client.headers must be refused")
        .to_string();
    assert!(err.contains("with.auth"), "{err}");
    assert!(!err.contains("leaked-dlt-header-secret-777"), "{err}");

    // 2. End-to-end check with a fake `uv` shim that verifies:
    //    - secret value NEVER appears in argv
    //    - `--auth-file` points to a mode 0600 file inside a mode 0700 temp dir
    //    - the auth file holds the resolved JSON for `bearer`
    //    - the auth file and its AnswerDir are deleted once `arc run` finishes.
    let dir = tempfile::tempdir().unwrap();
    let bin_dir = tempfile::tempdir().unwrap();
    let record_file = dir.path().join("uv_probe.json");

    let uv_shim = bin_dir.path().join("uv");
    let shim_script = format!(
        r#"#!/usr/bin/env python3
import json, os, stat, sys

args = sys.argv[1:]
auth_file = None
out_path = None
for i, a in enumerate(args):
    if a == "--auth-file" and i + 1 < len(args):
        auth_file = args[i + 1]
    elif a == "--out" and i + 1 < len(args):
        out_path = args[i + 1]

auth_mode = None
dir_mode = None
auth_body = None
if auth_file:
    auth_mode = stat.S_IMODE(os.stat(auth_file).st_mode)
    dir_mode = stat.S_IMODE(os.stat(os.path.dirname(auth_file)).st_mode)
    with open(auth_file, "r", encoding="utf-8") as fh:
        auth_body = json.load(fh)

with open({record_path:?}, "w", encoding="utf-8") as fh:
    json.dump({{
        "argv": args,
        "auth_file": auth_file,
        "auth_mode": auth_mode,
        "dir_mode": dir_mode,
        "auth_body": auth_body,
    }}, fh)

if out_path:
    os.makedirs(os.path.dirname(out_path), exist_ok=True)
    with open(out_path, "w", encoding="utf-8") as fh:
        fh.write('{{"id":1}}\n')
"#,
        record_path = record_file.to_string_lossy()
    );
    std::fs::write(&uv_shim, shim_script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&uv_shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let manifest = r#"name: dlt_shim_test
engine: duckdb
db: build/a.db
steps:
  - name: fetch
    op: dlt@1
    with:
      source:
        client:
          base_url: https://api.example.invalid
        resources:
          - name: items
      auth:
        type: bearer
        token_env: DLT_SHIM_TOKEN
      out: build/items.jsonl
"#;
    std::fs::write(dir.path().join("arcform.yaml"), manifest).unwrap();

    let path_env = format!(
        "{}:{}",
        bin_dir.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let secret_val = "dlt-super-secret-token-987654";
    let stdin_json = format!(r#"{{"DLT_SHIM_TOKEN":"{secret_val}"}}"#);
    let (code, stdout, stderr) = run_arc(
        dir.path(),
        &["run", "--secrets-stdin"],
        &[("PATH", &path_env)],
        &["DLT_SHIM_TOKEN"],
        Some(&stdin_json),
    );
    assert_eq!(code, Some(0), "dlt run failed:\n{stdout}\n{stderr}");

    let probe: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&record_file).unwrap()).unwrap();
    let argv: Vec<String> = probe["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(
        !argv.iter().any(|a| a.contains(secret_val)),
        "secret value must never appear in argv: {argv:?}"
    );
    let auth_file = probe["auth_file"].as_str().expect("--auth-file passed");
    #[cfg(unix)]
    {
        assert_eq!(
            probe["auth_mode"].as_u64(),
            Some(0o600),
            "auth file must be 0600"
        );
        assert_eq!(
            probe["dir_mode"].as_u64(),
            Some(0o700),
            "AnswerDir must be 0700"
        );
    }
    assert_eq!(probe["auth_body"]["type"], "bearer");
    assert_eq!(probe["auth_body"]["token"], secret_val);
    assert!(
        !Path::new(auth_file).exists(),
        "auth file must be deleted on exit: {auth_file}"
    );
    assert!(
        !Path::new(auth_file).parent().unwrap().exists(),
        "AnswerDir must be deleted on exit"
    );
}

#[test]
fn opendal_fetch_credential_wires_explicit_slots_and_preserves_ambient_s3_fallback() {
    let manifest_yaml = r#"name: opendal_creds
engine: duckdb
db: build/a.db
steps:
  - name: ambient_s3
    op: opendal_fetch@1
    with:
      from: s3://public-bucket/ambient.parquet
      to: build/ambient.parquet
  - name: explicit_s3
    op: opendal_fetch@1
    with:
      from: s3://private-bucket/data.parquet
      to: build/s3.parquet
      credential:
        type: s3
        region: us-west-2
        endpoint: https://s3.us-west-2.amazonaws.com
        env:
          key_id: S3_KEY_ID
          secret: S3_SECRET
          session_token: S3_SESSION_TOK
  - name: explicit_r2
    op: opendal_fetch@1
    with:
      from: r2://lake-bucket/data.parquet
      to: build/r2.parquet
      credential:
        type: r2
        env:
          key_id: R2_KEY_ID
          secret: R2_SECRET
          account_id: R2_ACCOUNT_ID
  - name: explicit_gcs
    op: opendal_fetch@1
    with:
      from: gcs://gcp-bucket/data.parquet
      to: build/gcs.parquet
      credential:
        type: gcs
        env:
          credential: GCP_SA_JSON
  - name: explicit_azure
    op: opendal_fetch@1
    with:
      from: azblob://my-container/data.parquet
      to: build/az.parquet
      credential:
        type: azure
        account_name: myacct
        env:
          account_key: AZ_ACCOUNT_KEY
  - name: explicit_http
    op: opendal_fetch@1
    with:
      from: https://api.example.invalid/file.parquet
      to: build/http.parquet
      headers_env:
        X-API-Key: HTTP_API_KEY
      credential:
        type: http
        env:
          username: HTTP_USER
          password: HTTP_PASS
"#;

    let parsed = Manifest::from_yaml_str(manifest_yaml).expect("opendal_fetch manifest loads");
    let reqs = required_secrets(&parsed).expect("required_secrets");
    let find = |var: &str| {
        reqs.iter()
            .find(|r| r.env_var == var)
            .unwrap_or_else(|| panic!("missing {var} in {reqs:?}"))
    };

    assert!(find("S3_KEY_ID").required && find("S3_KEY_ID").sensitive);
    assert!(find("S3_SECRET").required && find("S3_SECRET").sensitive);
    assert!(!find("S3_SESSION_TOK").required && find("S3_SESSION_TOK").sensitive);

    assert!(find("R2_KEY_ID").required && find("R2_KEY_ID").sensitive);
    assert!(find("R2_SECRET").required && find("R2_SECRET").sensitive);
    assert!(find("R2_ACCOUNT_ID").required && !find("R2_ACCOUNT_ID").sensitive);

    // An R2 credential whose only endpoint source is `env.endpoint` must mark it required
    // (non-sensitive) so `arc secrets check` reports it missing before step 1 instead of
    // letting OpenDAL fall through to AWS's default S3 endpoint.
    let r2_endpoint_only_dir = tempfile::tempdir().unwrap();
    let r2_endpoint_only_yaml = r#"name: r2_endpoint_only
engine: duckdb
db: build/a.db
steps:
  - name: fetch_r2
    op: opendal_fetch@1
    with:
      from: r2://lake-bucket/data.parquet
      to: build/r2.parquet
      credential:
        type: r2
        env:
          key_id: R2_EP_KEY
          secret: R2_EP_SECRET
          endpoint: R2_EP_URL
"#;
    std::fs::write(
        r2_endpoint_only_dir.path().join("arcform.yaml"),
        r2_endpoint_only_yaml,
    )
    .unwrap();
    let (r2_code, r2_stdout, r2_stderr) = run_arc(
        r2_endpoint_only_dir.path(),
        &["secrets", "check", "--json"],
        &[("R2_EP_KEY", "kid"), ("R2_EP_SECRET", "sec")],
        &["R2_EP_URL"],
        None,
    );
    assert_eq!(
        r2_code,
        Some(1),
        "unset sole R2 env.endpoint must fail secrets check:\n{r2_stdout}\n{r2_stderr}"
    );
    let r2_report: serde_json::Value = serde_json::from_str(&r2_stdout).expect("valid JSON");
    let r2_missing: Vec<&str> = r2_report["missing_required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(r2_missing, vec!["R2_EP_URL"], "{r2_report}");

    assert!(find("GCP_SA_JSON").required && find("GCP_SA_JSON").sensitive);
    assert!(find("AZ_ACCOUNT_KEY").required && find("AZ_ACCOUNT_KEY").sensitive);

    assert!(find("HTTP_API_KEY").required && find("HTTP_API_KEY").sensitive);
    assert!(find("HTTP_USER").required && !find("HTTP_USER").sensitive);
    assert!(find("HTTP_PASS").required && find("HTTP_PASS").sensitive);

    // Literal Authorization header on opendal_fetch must also be refused.
    let bad_hdr = r#"name: bad_opendal_hdr
engine: duckdb
db: build/a.db
steps:
  - name: f
    op: opendal_fetch@1
    with:
      from: https://example.invalid/a.bin
      to: build/a.bin
      headers:
        Authorization: "Bearer literal-secret-123"
"#;
    let err = Manifest::from_yaml_str(bad_hdr)
        .expect_err("opendal_fetch must refuse literal Authorization header")
        .to_string();
    assert!(err.contains("headers_env"), "{err}");
    assert!(!err.contains("literal-secret-123"), "{err}");

    // Mismatched scheme/credential, headers_env on non-http, and r2:// without credential
    // are refused at manifest load in every build (with or without `opendal`).
    for bad_manifest in [
        "name: bad_scheme\nengine: duckdb\ndb: build/a.db\nsteps:\n  - name: f\n    op: opendal_fetch@1\n    with:\n      from: s3://b/k\n      to: build/a.bin\n      credential:\n        type: gcs\n        env: { token: TOK }\n",
        "name: bad_hdr_env\nengine: duckdb\ndb: build/a.db\nsteps:\n  - name: f\n    op: opendal_fetch@1\n    with:\n      from: s3://b/k\n      to: build/a.bin\n      headers_env: { X-API-Key: KEY }\n",
        "name: bad_r2\nengine: duckdb\ndb: build/a.db\nsteps:\n  - name: f\n    op: opendal_fetch@1\n    with:\n      from: r2://b/k\n      to: build/a.bin\n",
        "name: bad_az\nengine: duckdb\ndb: build/a.db\nsteps:\n  - name: f\n    op: opendal_fetch@1\n    with:\n      from: azblob://c/k\n      to: build/a.bin\n",
    ] {
        assert!(
            Manifest::from_yaml_str(bad_manifest).is_err(),
            "expected manifest validation refusal for:\n{bad_manifest}"
        );
    }

    // Under `--features opendal`, verify live HTTP fetch sends resolved `headers_env`.
    #[cfg(feature = "opendal")]
    {
        let server = StubHttpServer::start(2, |_path, _headers| {
            (200, Vec::new(), b"opendal-secret-payload".to_vec())
        });
        let dir = tempfile::tempdir().unwrap();
        let http_manifest = format!(
            r#"name: opendal_http_live
engine: duckdb
db: build/a.db
steps:
  - name: fetch
    op: opendal_fetch@1
    with:
      from: {url}
      to: build/out.bin
      headers_env:
        X-API-Key: OPENDAL_KEY
      credential:
        type: http
        env:
          token: OPENDAL_BEARER
"#,
            url = server.url("/data.bin")
        );
        std::fs::write(dir.path().join("arcform.yaml"), &http_manifest).unwrap();
        let stdin_json =
            r#"{"OPENDAL_KEY":"od-key-secret-111","OPENDAL_BEARER":"od-bearer-secret-222"}"#;
        let (code, stdout, stderr) = run_arc(
            dir.path(),
            &["run", "--secrets-stdin"],
            &[],
            &["OPENDAL_KEY", "OPENDAL_BEARER"],
            Some(stdin_json),
        );
        assert_eq!(
            code,
            Some(0),
            "opendal http run failed:\n{stdout}\n{stderr}"
        );
        assert_eq!(
            std::fs::read(dir.path().join("build/out.bin")).unwrap(),
            b"opendal-secret-payload"
        );
        let reqs = server.captured();
        assert!(!reqs.is_empty());
        assert!(
            reqs.iter().any(|r| r
                .headers
                .iter()
                .any(|(k, v)| k == "x-api-key" && v == "od-key-secret-111")),
            "expected X-API-Key header: {:?}",
            reqs.iter().map(|r| &r.headers).collect::<Vec<_>>()
        );

        // Credentialed opendal_fetch HTTP must refuse 302 redirects and never contact the target.
        let target_srv = StubHttpServer::start(1, |_path, _headers| {
            (200, Vec::new(), b"should-never-reach".to_vec())
        });
        let target_url = target_srv.url("/secret-leak");
        let redirect_srv = StubHttpServer::start(4, move |_path, _headers| {
            (
                302,
                vec![("Location".to_string(), target_url.clone())],
                Vec::new(),
            )
        });
        let dir_redir = tempfile::tempdir().unwrap();
        let redir_manifest = format!(
            r#"name: opendal_http_redir
engine: duckdb
db: build/a.db
steps:
  - name: fetch
    op: opendal_fetch@1
    with:
      from: {url}
      to: build/out.bin
      headers_env:
        X-API-Key: OPENDAL_KEY
"#,
            url = redirect_srv.url("/start")
        );
        std::fs::write(dir_redir.path().join("arcform.yaml"), &redir_manifest).unwrap();
        let (code, stdout, stderr) = run_arc(
            dir_redir.path(),
            &["run", "--secrets-stdin"],
            &[],
            &["OPENDAL_KEY"],
            Some(r#"{"OPENDAL_KEY":"od-redirect-secret-333"}"#),
        );
        assert_ne!(
            code,
            Some(0),
            "credentialed opendal_fetch HTTP must refuse 302:\n{stdout}\n{stderr}"
        );
        assert!(
            !dir_redir.path().join("build/out.bin").exists(),
            "output must not be written on refused redirect"
        );
        assert!(
            target_srv.captured().is_empty(),
            "redirect target must not receive any request"
        );

        // Malformed Azure connection string must fail with a static error naming
        // `credential.env.connection_string` and never echo any malformed segment.
        let dir_az = tempfile::tempdir().unwrap();
        let az_manifest = r#"name: opendal_az_malformed
engine: duckdb
db: build/a.db
steps:
  - name: fetch
    op: opendal_fetch@1
    with:
      from: azblob://mycontainer/data.parquet
      to: build/out.parquet
      credential:
        type: azure
        env:
          connection_string: AZ_MALFORMED_CONN
"#;
        std::fs::write(dir_az.path().join("arcform.yaml"), az_manifest).unwrap();
        let leaked_segment = "malformed-secret-segment-99999";
        let conn_val = format!("AccountName=myacct;{leaked_segment};AccountKey=abc123456789");
        let az_stdin = serde_json::json!({ "AZ_MALFORMED_CONN": conn_val }).to_string();
        let (code, stdout, stderr) = run_arc(
            dir_az.path(),
            &["run", "--secrets-stdin"],
            &[],
            &["AZ_MALFORMED_CONN"],
            Some(&az_stdin),
        );
        assert_ne!(
            code,
            Some(0),
            "malformed azure connection string must fail:\n{stdout}\n{stderr}"
        );
        let az_combined = format!("{stdout}\n{stderr}");
        assert!(
            az_combined.contains("opendal_fetch: invalid azure connection string")
                && az_combined.contains("credential.env.connection_string"),
            "expected static message naming credential.env.connection_string:\n{az_combined}"
        );
        assert!(
            !az_combined.contains(leaked_segment),
            "malformed azure connection string segment must never be echoed:\n{az_combined}"
        );
    }
}

#[test]
fn ducklake_write_and_publish_report_required_secrets_and_preserve_existing_schema() {
    let manifest_yaml = r#"name: ducklake_secrets_contract
engine: duckdb
db: build/a.db
steps:
  - name: write_r2
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/open.ducklake
      data_path: lake/
      local_catalog: build/lake/open.ducklake
      tables:
        - table: demo.t
          from: build/t.parquet
          descriptor: t.datapackage.json
      credential:
        type: r2
        bucket: openlake
        env:
          key_id: LAKE_R2_KEY_ID
          secret: LAKE_R2_SECRET
          account_id: LAKE_R2_ACCOUNT_ID
  - name: write_s3
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/s3.ducklake
      data_path: s3lake/
      local_catalog: build/lake/s3.ducklake
      tables:
        - table: demo.t2
          from: build/t2.parquet
          descriptor: t2.datapackage.json
      credential:
        type: s3
        bucket: s3lake
        env:
          key_id: LAKE_S3_KEY_ID
          secret: LAKE_S3_SECRET
          endpoint: LAKE_S3_ENDPOINT
          region: LAKE_S3_REGION
  - name: pub_lake
    op: ducklake_publish@1
    with:
      file: build/t.parquet
      catalog: build/pub.ducklake
      table: demo.t
      credential:
        type: s3
        env:
          key_id: PUB_KEY_ID
          secret: PUB_SECRET
          region: PUB_REGION
          endpoint: PUB_ENDPOINT
"#;

    let parsed = Manifest::from_yaml_str(manifest_yaml).expect("existing ducklake schemas load");
    let reqs = required_secrets(&parsed).expect("required_secrets");
    let find = |var: &str| {
        reqs.iter()
            .find(|r| r.env_var == var)
            .unwrap_or_else(|| panic!("missing {var} in {reqs:?}"))
    };

    // ducklake_write: required: false by default (local fallback), sensitive only on key_id/secret.
    assert!(!find("LAKE_R2_KEY_ID").required && find("LAKE_R2_KEY_ID").sensitive);
    assert!(!find("LAKE_R2_SECRET").required && find("LAKE_R2_SECRET").sensitive);
    assert!(!find("LAKE_R2_ACCOUNT_ID").required && !find("LAKE_R2_ACCOUNT_ID").sensitive);

    assert!(!find("LAKE_S3_KEY_ID").required && find("LAKE_S3_KEY_ID").sensitive);
    assert!(!find("LAKE_S3_SECRET").required && find("LAKE_S3_SECRET").sensitive);
    assert!(!find("LAKE_S3_ENDPOINT").required && !find("LAKE_S3_ENDPOINT").sensitive);
    assert!(!find("LAKE_S3_REGION").required && !find("LAKE_S3_REGION").sensitive);

    // ducklake_publish: required: true, sensitive on key_id/secret, non-sensitive on region/endpoint.
    assert!(find("PUB_KEY_ID").required && find("PUB_KEY_ID").sensitive);
    assert!(find("PUB_SECRET").required && find("PUB_SECRET").sensitive);
    assert!(find("PUB_REGION").required && !find("PUB_REGION").sensitive);
    assert!(find("PUB_ENDPOINT").required && !find("PUB_ENDPOINT").sensitive);

    // Non-secret env values (like `us-west-2` or `https://lake.example/`) in `ducklake_write`
    // must NOT be scrubbed from step output, while sensitive values (`key_id`/`secret`) ARE scrubbed.
    // Also verify `arc secrets check --publish --json` flips `ducklake_write` slots to required.
    let dir = tempfile::tempdir().unwrap();
    let echo_manifest = r#"name: non_secret_unscrubbed
engine: duckdb
db: build/a.db
steps:
  - name: say_region
    command: "echo region=us-west-2 endpoint=https://lake.example/ key=key-secret-value; exit 1"
  - name: write_s3
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/s3.ducklake
      data_path: s3lake/
      local_catalog: build/lake/s3.ducklake
      tables:
        - table: demo.t2
          from: build/t2.parquet
          descriptor: t2.datapackage.json
      credential:
        type: s3
        bucket: s3lake
        env:
          key_id: LAKE_S3_KEY_ID
          secret: LAKE_S3_SECRET
          endpoint: LAKE_S3_ENDPOINT
          region: LAKE_S3_REGION
"#;
    std::fs::write(dir.path().join("arcform.yaml"), echo_manifest).unwrap();

    // `arc secrets check --publish --json` reports missing required ducklake_write vars.
    let (check_code, check_stdout, check_stderr) = run_arc(
        dir.path(),
        &["secrets", "check", "--publish", "--json"],
        &[],
        &[
            "LAKE_S3_KEY_ID",
            "LAKE_S3_SECRET",
            "LAKE_S3_ENDPOINT",
            "LAKE_S3_REGION",
        ],
        None,
    );
    assert_eq!(
        check_code,
        Some(1),
        "expected exit 1 on missing --publish creds:\n{check_stdout}\n{check_stderr}"
    );
    let report: serde_json::Value = serde_json::from_str(&check_stdout).expect("valid JSON report");
    let missing: Vec<&str> = report["missing_required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(missing.contains(&"LAKE_S3_KEY_ID"), "{missing:?}");
    assert!(missing.contains(&"LAKE_S3_SECRET"), "{missing:?}");
    assert!(missing.contains(&"LAKE_S3_ENDPOINT"), "{missing:?}");
    assert!(missing.contains(&"LAKE_S3_REGION"), "{missing:?}");

    let stdin_json = r#"{"LAKE_S3_KEY_ID":"key-secret-value","LAKE_S3_SECRET":"sec-secret-value","LAKE_S3_ENDPOINT":"https://lake.example/","LAKE_S3_REGION":"us-west-2"}"#;
    let (code, stdout, stderr) = run_arc(
        dir.path(),
        &["run", "--secrets-stdin"],
        &[],
        &[
            "LAKE_S3_KEY_ID",
            "LAKE_S3_SECRET",
            "LAKE_S3_ENDPOINT",
            "LAKE_S3_REGION",
        ],
        Some(stdin_json),
    );
    assert_ne!(code, Some(0), "say_region exits 1 before write_s3");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("region=us-west-2")
            && combined.contains("endpoint=https://lake.example/"),
        "non-sensitive region/endpoint must not be redacted:\n{combined}"
    );
    assert!(
        !combined.contains("key-secret-value"),
        "sensitive key_id must be redacted:\n{combined}"
    );
}

/// A run that may not publish leaves a publishing step out, so it does not ask for the
/// credentials only that step reads.
#[test]
fn a_run_that_may_not_publish_does_not_need_the_publishing_steps_secrets() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        r#"name: unpublished
engine: duckdb
db: build/a.db
steps:
  - name: make
    command: "mkdir -p build && echo made > build/t.parquet"
    produces: [build/t.parquet]
  - name: publish
    op: ducklake_publish@1
    with:
      file: build/t.parquet
      catalog: build/pub.ducklake
      table: demo.t
      credential:
        type: s3
        env:
          key_id: ARC_UNSET_KEY_ID
          secret: ARC_UNSET_SECRET
"#,
    )
    .unwrap();
    let unset = ["ARC_UNSET_KEY_ID", "ARC_UNSET_SECRET"];

    let (code, out, err) = run_arc(dir.path(), &["run", "--no-publish"], &[], &unset, None);
    assert_eq!(code, Some(0), "{out}{err}");

    let (code, out, err) = run_arc(dir.path(), &["run"], &[], &unset, None);
    assert_ne!(code, Some(0), "{out}{err}");
    assert!(err.contains("ARC_UNSET_KEY_ID"), "{err}");
}
