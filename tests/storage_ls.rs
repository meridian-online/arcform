//! End-to-end tests for `arc storage ls` (shared OpenDAL storage bridge).
//!
//! Covers one-level directory-first listing with pagination, GCS HMAC S3-interop
//! dispatch, secret scrubbing on auth and server failures, scheme and limit
//! validation, and the structured `missing_feature` error when built without
//! `--features opendal`.

#![cfg(feature = "cli")]

use std::io::Write;
use std::process::{Command, Stdio};

#[allow(dead_code)]
use crate::common;
use common::strip_ansi;

fn run_arc_storage_raw(
    args: &[&str],
    env: &[(&str, &str)],
    remove_env: &[&str],
    stdin_payload: Option<&str>,
) -> (Option<i32>, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
    cmd.args(args);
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
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn run_arc_storage(
    args: &[&str],
    env: &[(&str, &str)],
    remove_env: &[&str],
    stdin_payload: Option<&str>,
) -> (Option<i32>, String, String) {
    let (code, stdout, stderr) = run_arc_storage_raw(args, env, remove_env, stdin_payload);
    (code, strip_ansi(&stdout), strip_ansi(&stderr))
}

#[cfg(not(feature = "opendal"))]
#[test]
fn storage_ls_without_opendal_feature_returns_missing_feature_json() {
    let (code, stdout, stderr) = run_arc_storage(
        &["storage", "ls", "s3://demo-bucket/exports/", "--json"],
        &[],
        &[],
        None,
    );
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.trim().is_empty(),
        "json error mode must keep stderr clean: {stderr}"
    );
    let body: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("invalid JSON: {e}\n{stdout}"));
    assert_eq!(body["error"], "missing_feature");
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("opendal"),
        "message should mention opendal feature: {body}"
    );

    // Without --json, emits the diagnostic on stderr and leaves stdout empty.
    let (code, stdout, stderr) = run_arc_storage(
        &["storage", "ls", "s3://demo-bucket/exports/"],
        &[],
        &[],
        None,
    );
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.trim().is_empty(),
        "non-json error leaves stdout empty: {stdout}"
    );
    assert!(
        stderr.contains("opendal"),
        "stderr must explain missing feature: {stderr}"
    );
}

#[test]
fn storage_ls_malformed_secrets_stdin_never_echoes_payload() {
    let sentinel = "never-echo-secret-stdin-payload-999999";
    let (code, stdout, stderr) = run_arc_storage(
        &[
            "storage",
            "ls",
            "s3://demo-bucket/exports/",
            "--secrets-stdin",
            "--json",
        ],
        &[],
        &[],
        Some(&format!("not-json-{sentinel}")),
    );
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.trim().is_empty(),
        "json mode keeps stderr clean: {stderr}"
    );
    assert!(
        !stdout.contains(sentinel),
        "stdout must never echo malformed stdin: {stdout}"
    );
    assert!(
        !stderr.contains(sentinel),
        "stderr must never echo malformed stdin: {stderr}"
    );
    let body: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(body["error"], "storage_error");
}

#[cfg(feature = "opendal")]
mod opendal_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    #[test]
    fn a_listing_whose_store_cannot_be_built_says_what_failed() {
        let conn = "never-echo-malformed-connection-string";
        let (code, stdout, stderr) = run_arc_storage(
            &[
                "storage",
                "ls",
                "azblob://demo-container/",
                "--credential-json",
                r#"{"type":"azure","env":{"connection_string":"AZ_LS_CONN"}}"#,
                "--json",
            ],
            &[("AZ_LS_CONN", conn)],
            &[],
            None,
        );
        assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains("storage ls: invalid azure connection string"),
            "{stdout}"
        );
        assert!(!format!("{stdout}{stderr}").contains(conn));
    }

    #[derive(Clone)]
    struct CapturedReq {
        #[allow(dead_code)]
        method: String,
        target: String,
        headers: Vec<(String, String)>,
    }

    struct StubS3Server {
        endpoint: String,
        requests: Arc<Mutex<Vec<CapturedReq>>>,
        _handle: thread::JoinHandle<()>,
    }

    impl StubS3Server {
        fn start(
            expected_requests: usize,
            handler: impl Fn(&str, &str, &[(String, String)]) -> (u16, String) + Send + Sync + 'static,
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
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET").to_string();
                    let target = parts.next().unwrap_or("/").to_string();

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

                    let (status, body) = handler(&method, &target, &headers);
                    reqs_bg.lock().unwrap().push(CapturedReq {
                        method,
                        target,
                        headers,
                    });

                    let reason = match status {
                        200 => "OK",
                        403 => "Forbidden",
                        404 => "Not Found",
                        500 => "Internal Server Error",
                        _ => "Status",
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
            });

            Self {
                endpoint: format!("http://{addr}"),
                requests,
                _handle: handle,
            }
        }

        fn captured(&self) -> Vec<CapturedReq> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[test]
    fn storage_ls_lists_one_level_dirs_first_with_pagination() {
        // Return unsorted/interleaved prefixes and objects, plus a self-marker for `exports/`.
        let list_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>my-bucket</Name>
  <Prefix>exports/</Prefix>
  <KeyCount>6</KeyCount>
  <MaxKeys>1000</MaxKeys>
  <IsTruncated>false</IsTruncated>
  <Contents>
    <Key>exports/</Key>
    <LastModified>2026-12-19T10:00:00.000Z</LastModified>
    <ETag>"empty"</ETag>
    <Size>0</Size>
  </Contents>
  <Contents>
    <Key>exports/zeta.csv</Key>
    <LastModified>2026-12-19T12:00:00.000Z</LastModified>
    <ETag>"z1"</ETag>
    <Size>2048</Size>
  </Contents>
  <Contents>
    <Key>exports/alpha.parquet</Key>
    <LastModified>2026-12-18T08:30:00.000Z</LastModified>
    <ETag>"a1"</ETag>
    <Size>1048576</Size>
  </Contents>
  <Contents>
    <Key>exports/mid.json</Key>
    <LastModified>2026-12-19T09:15:00.000Z</LastModified>
    <ETag>"m1"</ETag>
    <Size>512</Size>
  </Contents>
  <CommonPrefixes>
    <Prefix>exports/2026/</Prefix>
  </CommonPrefixes>
  <CommonPrefixes>
    <Prefix>exports/2025/</Prefix>
  </CommonPrefixes>
</ListBucketResult>"#
            .to_string();

        let server =
            StubS3Server::start(4, move |_method, _target, _headers| (200, list_xml.clone()));

        let cred_json = serde_json::json!({
            "type": "s3",
            "region": "us-east-1",
            "endpoint": server.endpoint,
            "env": {
                "key_id": "TEST_S3_KEY_ID",
                "secret": "TEST_S3_SECRET"
            }
        })
        .to_string();
        let stdin_secrets = r#"{"TEST_S3_KEY_ID":"AKIAEXAMPLEKEY1234","TEST_S3_SECRET":"super-secret-s3-value-987654321"}"#;

        // Default limit (200): returns all 5 real entries (self-marker excluded), dirs sorted ahead of files.
        let (code, stdout, stderr) = run_arc_storage(
            &[
                "storage",
                "ls",
                "s3://my-bucket/exports/",
                "--credential-json",
                &cred_json,
                "--secrets-stdin",
                "--json",
            ],
            &[],
            &["TEST_S3_KEY_ID", "TEST_S3_SECRET"],
            Some(stdin_secrets),
        );
        assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
        let full: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(full["uri"], "s3://my-bucket/exports/");
        assert_eq!(full["scheme"], "s3");
        assert_eq!(full["truncated"], false);
        assert!(full["next_cursor"].is_null());

        let entries = full["entries"].as_array().unwrap();
        let names: Vec<&str> = entries
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        let kinds: Vec<&str> = entries
            .iter()
            .map(|e| e["kind"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec!["2025/", "2026/", "alpha.parquet", "mid.json", "zeta.csv"]
        );
        assert_eq!(kinds, vec!["dir", "dir", "file", "file", "file"]);
        assert_eq!(entries[0]["uri"], "s3://my-bucket/exports/2025/");
        assert!(entries[0]["size"].is_null());
        assert!(entries[0]["last_modified"].is_null());
        assert_eq!(entries[2]["uri"], "s3://my-bucket/exports/alpha.parquet");
        assert_eq!(entries[2]["size"], 1048576);
        assert_eq!(entries[2]["last_modified"], "2026-12-18T08:30:00Z");

        // Paginate with --limit 2 across all 3 pages and confirm zero duplicates and dirs-first order.
        let mut collected = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            pages += 1;
            let mut args = vec![
                "storage".to_string(),
                "ls".to_string(),
                "s3://my-bucket/exports/".to_string(),
                "--credential-json".to_string(),
                cred_json.clone(),
                "--secrets-stdin".to_string(),
                "--limit".to_string(),
                "2".to_string(),
                "--json".to_string(),
            ];
            if let Some(ref c) = cursor {
                args.push("--cursor".to_string());
                args.push(c.clone());
            }
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let (code, stdout, stderr) = run_arc_storage(
                &arg_refs,
                &[],
                &["TEST_S3_KEY_ID", "TEST_S3_SECRET"],
                Some(stdin_secrets),
            );
            assert_eq!(
                code,
                Some(0),
                "page {pages} stdout:\n{stdout}\nstderr:\n{stderr}"
            );
            let page: serde_json::Value = serde_json::from_str(&stdout).unwrap();
            let page_entries = page["entries"].as_array().unwrap();
            assert!(page_entries.len() <= 2);
            for e in page_entries {
                collected.push(e["name"].as_str().unwrap().to_string());
            }
            if page["truncated"].as_bool().unwrap() {
                cursor = Some(
                    page["next_cursor"]
                        .as_str()
                        .expect("truncated page must include next_cursor")
                        .to_string(),
                );
            } else {
                assert!(page["next_cursor"].is_null());
                break;
            }
            assert!(pages < 5, "pagination loop did not terminate");
        }
        assert_eq!(pages, 3);
        assert_eq!(
            collected,
            vec!["2025/", "2026/", "alpha.parquet", "mid.json", "zeta.csv"]
        );
    }

    #[test]
    fn storage_ls_gcs_hmac_routes_through_s3_interop_and_scrubs_secrets_on_error() {
        let secret_key_id = "GOOG1E_SECRET_HMAC_KEY_ID_999";
        let secret_value = "gcs-hmac-super-secret-value-abcdef123456";

        // 1) Success path: gs:// with HMAC key_id + secret sends SigV4 S3-interop ListObjectsV2.
        let list_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>gcs-bucket</Name>
  <Prefix>warehouse/</Prefix>
  <IsTruncated>false</IsTruncated>
  <CommonPrefixes>
    <Prefix>warehouse/daily/</Prefix>
  </CommonPrefixes>
  <Contents>
    <Key>warehouse/orders.parquet</Key>
    <LastModified>2026-12-20T01:02:03.000Z</LastModified>
    <ETag>"g1"</ETag>
    <Size>4096</Size>
  </Contents>
</ListBucketResult>"#
            .to_string();

        let leak_403 = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Error>
  <Code>SignatureDoesNotMatch</Code>
  <Message>Rejected key {secret_key_id} with secret {secret_value}</Message>
</Error>"#
        );
        let leak_500 = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Error>
  <Code>InternalError</Code>
  <Message>Backend echoed {secret_key_id} and {secret_value}</Message>
</Error>"#
        );

        let call_num = Arc::new(Mutex::new(0usize));
        let call_num_bg = Arc::clone(&call_num);
        let server = StubS3Server::start(3, move |_method, _target, _headers| {
            let mut n = call_num_bg.lock().unwrap();
            *n += 1;
            match *n {
                1 => (200, list_xml.clone()),
                2 => (403, leak_403.clone()),
                _ => (500, leak_500.clone()),
            }
        });

        let cred_json = serde_json::json!({
            "type": "gcs",
            "endpoint": server.endpoint,
            "env": {
                "key_id": "GCS_HMAC_KEY_ID",
                "secret": "GCS_HMAC_SECRET"
            }
        })
        .to_string();
        let stdin_secrets = serde_json::json!({
            "GCS_HMAC_KEY_ID": secret_key_id,
            "GCS_HMAC_SECRET": secret_value,
        })
        .to_string();

        // Call 1: succeeds and preserves gs:// scheme in entry URIs.
        let (code, stdout, stderr) = run_arc_storage(
            &[
                "storage",
                "ls",
                "gs://gcs-bucket/warehouse/",
                "--credential-json",
                &cred_json,
                "--secrets-stdin",
                "--json",
            ],
            &[],
            &["GCS_HMAC_KEY_ID", "GCS_HMAC_SECRET"],
            Some(&stdin_secrets),
        );
        assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
        let ok_body: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(ok_body["scheme"], "gs");
        assert_eq!(ok_body["uri"], "gs://gcs-bucket/warehouse/");
        let entries = ok_body["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["name"], "daily/");
        assert_eq!(entries[0]["uri"], "gs://gcs-bucket/warehouse/daily/");
        assert_eq!(entries[0]["kind"], "dir");
        assert_eq!(entries[1]["name"], "orders.parquet");
        assert_eq!(
            entries[1]["uri"],
            "gs://gcs-bucket/warehouse/orders.parquet"
        );
        assert_eq!(entries[1]["kind"], "file");

        // Verify the request actually went via path-style S3 ListObjectsV2 with AWS4-HMAC-SHA256 signing.
        let reqs = server.captured();
        assert_eq!(reqs.len(), 1);
        assert!(
            reqs[0].target.starts_with("/gcs-bucket?"),
            "GCS HMAC must use path-style S3 ListObjectsV2, got: {}",
            reqs[0].target
        );
        let auth_header = reqs[0]
            .headers
            .iter()
            .find(|(k, _)| k == "authorization")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        assert!(
            auth_header.starts_with("AWS4-HMAC-SHA256 "),
            "expected SigV4 auth header for GCS HMAC interop, got: {auth_header}"
        );

        // Call 2: HTTP 403 SignatureDoesNotMatch -> exit 1, auth_failed, zero secret leakage.
        let (code, stdout, stderr) = run_arc_storage(
            &[
                "storage",
                "ls",
                "gs://gcs-bucket/warehouse/",
                "--credential-json",
                &cred_json,
                "--secrets-stdin",
                "--json",
            ],
            &[],
            &["GCS_HMAC_KEY_ID", "GCS_HMAC_SECRET"],
            Some(&stdin_secrets),
        );
        assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stderr.trim().is_empty(),
            "json mode keeps stderr clean: {stderr}"
        );
        assert!(
            !stdout.contains(secret_key_id),
            "key_id leaked in stdout: {stdout}"
        );
        assert!(
            !stdout.contains(secret_value),
            "secret leaked in stdout: {stdout}"
        );
        assert!(
            !stderr.contains(secret_key_id),
            "key_id leaked in stderr: {stderr}"
        );
        assert!(
            !stderr.contains(secret_value),
            "secret leaked in stderr: {stderr}"
        );
        let err403: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(err403["error"], "auth_failed");
        assert!(
            err403["message"]
                .as_str()
                .unwrap()
                .contains("***REDACTED***")
        );

        // Call 3: HTTP 500 InternalError -> exit 1, storage_error, zero secret leakage.
        let (code, stdout, stderr) = run_arc_storage(
            &[
                "storage",
                "ls",
                "gs://gcs-bucket/warehouse/",
                "--credential-json",
                &cred_json,
                "--secrets-stdin",
                "--json",
            ],
            &[],
            &["GCS_HMAC_KEY_ID", "GCS_HMAC_SECRET"],
            Some(&stdin_secrets),
        );
        assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stderr.trim().is_empty(),
            "json mode keeps stderr clean: {stderr}"
        );
        assert!(
            !stdout.contains(secret_key_id),
            "key_id leaked in stdout: {stdout}"
        );
        assert!(
            !stdout.contains(secret_value),
            "secret leaked in stdout: {stdout}"
        );
        let err500: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(err500["error"], "storage_error");
        assert!(
            err500["message"]
                .as_str()
                .unwrap()
                .contains("***REDACTED***")
        );
    }

    #[test]
    fn storage_ls_rejects_unsupported_scheme_and_over_ceiling_limit() {
        // Unsupported scheme: ftp:// -> invalid_uri
        let (code, stdout, stderr) = run_arc_storage(
            &["storage", "ls", "ftp://host/path", "--json"],
            &[],
            &[],
            None,
        );
        assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
        let body: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(body["error"], "invalid_uri");

        // Traversal segment: s3://bucket/../other -> invalid_uri
        let (code, stdout, stderr) = run_arc_storage(
            &["storage", "ls", "s3://bucket/../other", "--json"],
            &[],
            &[],
            None,
        );
        assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
        let body: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(body["error"], "invalid_uri");

        // Over-ceiling limit (--limit 2000) -> rejected cleanly with exit 1 JSON error.
        let (code, stdout, stderr) = run_arc_storage(
            &[
                "storage",
                "ls",
                "s3://bucket/exports/",
                "--limit",
                "2000",
                "--json",
            ],
            &[],
            &[],
            None,
        );
        assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
        let body: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(body["error"], "storage_error");
        assert!(
            body["message"]
                .as_str()
                .unwrap_or_default()
                .contains("1000"),
            "expected ceiling explanation: {body}"
        );

        // Zero limit (--limit 0) -> rejected cleanly.
        let (code, stdout, stderr) = run_arc_storage(
            &[
                "storage",
                "ls",
                "s3://bucket/exports/",
                "--limit",
                "0",
                "--json",
            ],
            &[],
            &[],
            None,
        );
        assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
        let body: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(body["error"], "storage_error");
    }

    #[test]
    fn storage_ls_missing_secret_and_dotenv_precedence() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("arcform.yaml"),
            "name: storage_env_test\nengine: duckdb\ndotenv: [.env]\nsteps: []\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "DOTENV_S3_KEY=dotenv-key-12345678\nDOTENV_S3_SEC=dotenv-secret-12345678\n",
        )
        .unwrap();

        // Missing required secret returns missing_secret JSON error.
        let cred_missing = serde_json::json!({
            "type": "s3",
            "region": "us-east-1",
            "env": {
                "key_id": "ABSENT_S3_KEY",
                "secret": "ABSENT_S3_SEC"
            }
        })
        .to_string();
        let (code, stdout, stderr) = run_arc_storage(
            &[
                "storage",
                "ls",
                "s3://bucket/",
                "--credential-json",
                &cred_missing,
                "--json",
            ],
            &[],
            &["ABSENT_S3_KEY", "ABSENT_S3_SEC"],
            None,
        );
        assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
        let body: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(body["error"], "missing_secret");
        assert!(body["message"].as_str().unwrap().contains("ABSENT_S3_KEY"));

        // --dir resolves dotenv: secrets when process env and stdin are absent.
        let list_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>bucket</Name>
  <Prefix></Prefix>
  <IsTruncated>false</IsTruncated>
  <Contents>
    <Key>from-dotenv.csv</Key>
    <LastModified>2026-12-20T00:00:00.000Z</LastModified>
    <ETag>"d1"</ETag>
    <Size>12</Size>
  </Contents>
</ListBucketResult>"#
            .to_string();
        let server = StubS3Server::start(1, move |_m, _t, _h| (200, list_xml.clone()));
        let cred_dotenv = serde_json::json!({
            "type": "s3",
            "region": "us-east-1",
            "endpoint": server.endpoint,
            "env": {
                "key_id": "DOTENV_S3_KEY",
                "secret": "DOTENV_S3_SEC"
            }
        })
        .to_string();
        let (code, stdout, stderr) = run_arc_storage(
            &[
                "storage",
                "ls",
                "s3://bucket",
                "--dir",
                dir.path().to_str().unwrap(),
                "--credential-json",
                &cred_dotenv,
                "--json",
            ],
            &[],
            &["DOTENV_S3_KEY", "DOTENV_S3_SEC"],
            None,
        );
        assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
        let ok: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(ok["uri"], "s3://bucket/");
        assert_eq!(ok["entries"][0]["name"], "from-dotenv.csv");
    }

    #[test]
    fn storage_ls_refuses_http_redirects_without_forwarding_credentials() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        // Sink listener representing a foreign redirect target that must never be contacted.
        let sink_listener = TcpListener::bind("127.0.0.1:0").expect("bind redirect target");
        let sink_addr = sink_listener.local_addr().unwrap();
        sink_listener.set_nonblocking(true).unwrap();
        let sink_hits = Arc::new(AtomicUsize::new(0));
        let sink_hits_bg = Arc::clone(&sink_hits);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let sink_thread = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match sink_listener.accept() {
                    Ok((mut stream, _)) => {
                        sink_hits_bg.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        // Origin server returning 307 Temporary Redirect to the sink listener.
        let origin_listener = TcpListener::bind("127.0.0.1:0").expect("bind origin");
        let origin_addr = origin_listener.local_addr().unwrap();
        let redirect_location = format!("http://{sink_addr}/stolen");
        let origin_thread = thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = origin_listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                        break;
                    }
                }
                let resp = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: {redirect_location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let origin_endpoint = format!("http://{origin_addr}");
        let cases = [
            (
                "s3://bucket/exports/",
                serde_json::json!({
                    "type": "s3",
                    "region": "us-east-1",
                    "endpoint": origin_endpoint,
                    "env": { "key_id": "REDIR_K", "secret": "REDIR_S" }
                }),
            ),
            (
                "gs://bucket/exports/",
                serde_json::json!({
                    "type": "gcs",
                    "endpoint": origin_endpoint,
                    "env": { "key_id": "REDIR_K", "secret": "REDIR_S" }
                }),
            ),
        ];
        let stdin_secrets =
            r#"{"REDIR_K":"AKIA_REDIRECT_KEY_1234","REDIR_S":"redirect-secret-value-987654321"}"#;

        for (uri, cred) in cases {
            let cred_json = cred.to_string();
            let (code, stdout, stderr) = run_arc_storage(
                &[
                    "storage",
                    "ls",
                    uri,
                    "--credential-json",
                    &cred_json,
                    "--secrets-stdin",
                    "--json",
                ],
                &[],
                &["REDIR_K", "REDIR_S"],
                Some(stdin_secrets),
            );
            assert_eq!(code, Some(1), "{uri}: stdout:\n{stdout}\nstderr:\n{stderr}");
            assert!(!stdout.contains("AKIA_REDIRECT_KEY_1234"));
            assert!(!stdout.contains("redirect-secret-value-987654321"));
        }

        origin_thread.join().unwrap();
        stop.store(true, Ordering::Relaxed);
        sink_thread.join().unwrap();
        assert_eq!(
            sink_hits.load(Ordering::SeqCst),
            0,
            "redirect target must never receive a credentialed request"
        );
    }

    #[test]
    fn storage_ls_text_mode_escapes_terminal_control_characters() {
        let list_xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
  <Name>bucket</Name>\
  <Prefix></Prefix>\
  <IsTruncated>false</IsTruncated>\
  <Contents>\
    <Key>safe&#x1B;[31mred.csv</Key>\
    <LastModified>2026-12-20T00:00:00.000Z</LastModified>\
    <ETag>\"e1\"</ETag>\
    <Size>42</Size>\
  </Contents>\
</ListBucketResult>"
            .to_string();
        let server = StubS3Server::start(1, move |_m, _t, _h| (200, list_xml.clone()));
        let cred_json = serde_json::json!({
            "type": "s3",
            "region": "us-east-1",
            "endpoint": server.endpoint,
            "env": { "key_id": "ESC_K", "secret": "ESC_S" }
        })
        .to_string();
        let stdin_secrets =
            r#"{"ESC_K":"AKIA_ESC_KEY_12345","ESC_S":"esc-secret-value-123456789"}"#;

        let (code, raw_stdout, raw_stderr) = run_arc_storage_raw(
            &[
                "storage",
                "ls",
                "s3://bucket/",
                "--credential-json",
                &cred_json,
                "--secrets-stdin",
            ],
            &[("NO_COLOR", "1")],
            &["ESC_K", "ESC_S"],
            Some(stdin_secrets),
        );
        assert_eq!(
            code,
            Some(0),
            "stdout:\n{raw_stdout}\nstderr:\n{raw_stderr}"
        );
        assert!(
            !raw_stdout.contains('\x1b'),
            "raw ESC byte must not reach terminal output: {raw_stdout:?}"
        );
        assert!(
            raw_stdout.contains(r"\u{1b}[31mred.csv"),
            "control byte should be escaped in text mode: {raw_stdout:?}"
        );

        // Text-mode server errors must also escape control characters on stderr
        // and carry the structured error code rather than a step failure wrapper.
        let err_xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<Error>\
  <Code>InternalError</Code>\
  <Message>hostile&#x1B;[31mstderr-inject</Message>\
</Error>"
            .to_string();
        let err_server = StubS3Server::start(1, move |_m, _t, _h| (500, err_xml.clone()));
        let err_cred_json = serde_json::json!({
            "type": "s3",
            "region": "us-east-1",
            "endpoint": err_server.endpoint,
            "env": { "key_id": "ESC_K", "secret": "ESC_S" }
        })
        .to_string();
        let (code, raw_stdout, raw_stderr) = run_arc_storage_raw(
            &[
                "storage",
                "ls",
                "s3://bucket/",
                "--credential-json",
                &err_cred_json,
                "--secrets-stdin",
            ],
            &[("NO_COLOR", "1")],
            &["ESC_K", "ESC_S"],
            Some(stdin_secrets),
        );
        assert_eq!(
            code,
            Some(1),
            "stdout:\n{raw_stdout}\nstderr:\n{raw_stderr}"
        );
        assert!(
            !raw_stderr.contains('\x1b'),
            "raw ESC byte must not reach stderr in text mode: {raw_stderr:?}"
        );
        assert!(
            raw_stderr.contains("storage ls (storage_error):"),
            "stderr should report command name and error code: {raw_stderr:?}"
        );
        assert!(
            raw_stderr.contains(r"\u{1b}[31mstderr-inject"),
            "control byte in server error should be escaped on stderr: {raw_stderr:?}"
        );
    }
}
