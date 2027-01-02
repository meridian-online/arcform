//! End-to-end tests for `arc lake edge-check` through the real `arc` binary.
//!
//! A local HTTP server plays both origin and edge: requests carrying an `edge-check=`
//! query parameter are answered as origin; requests without it are answered as the
//! edge, which can serve a stale ETag for a configured number of GETs before handing
//! over. No test reaches beyond `127.0.0.1`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::json;

#[derive(Clone)]
struct ServedObject {
    body: Vec<u8>,
    stale_body: Option<Vec<u8>>,
    etag: String,
    stale_etag: Option<String>,
    stale_for: usize,
    cache_control: Option<String>,
    redirect_to: Option<String>,
}

#[derive(Default)]
struct MockLakeState {
    objects: BTreeMap<String, ServedObject>,
    requests: Vec<String>,
    user_agents: Vec<String>,
}

struct MockLake {
    state: Arc<Mutex<MockLakeState>>,
    port: u16,
}

impl MockLake {
    fn start() -> Self {
        let state = Arc::new(Mutex::new(MockLakeState::default()));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock lake port");
        let port = listener.local_addr().expect("mock lake addr").port();
        let server_state = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = Arc::clone(&server_state);
                std::thread::spawn(move || {
                    let _ = handle_connection(stream, &state);
                });
            }
        });
        MockLake { state, port }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }

    fn url(&self, path: &str) -> String {
        format!(
            "http://127.0.0.1:{}/{}",
            self.port,
            path.trim_start_matches('/')
        )
    }

    fn put(&self, path: &str, obj: ServedObject) {
        self.state
            .lock()
            .unwrap()
            .objects
            .insert(path.to_string(), obj);
    }

    fn remove(&self, path: &str) {
        self.state.lock().unwrap().objects.remove(path);
    }

    fn requested_paths(&self) -> BTreeSet<String> {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .cloned()
            .collect()
    }

    fn clear_requests(&self) {
        let mut st = self.state.lock().unwrap();
        st.requests.clear();
        st.user_agents.clear();
    }

    fn user_agents(&self) -> Vec<String> {
        self.state.lock().unwrap().user_agents.clone()
    }
}

fn ok_obj(etag: &str) -> ServedObject {
    ServedObject {
        body: b"PAR1".to_vec(),
        stale_body: None,
        etag: etag.to_string(),
        stale_etag: None,
        stale_for: 0,
        cache_control: Some("public, max-age=60".to_string()),
        redirect_to: None,
    }
}

fn parse_range(header: &str, len: usize) -> Option<(usize, usize)> {
    let spec = header.trim().strip_prefix("bytes=")?;
    let (start, end) = spec.split_once('-')?;
    let start: usize = start.parse().ok()?;
    let end = if end.is_empty() {
        len.checked_sub(1)?
    } else {
        end.parse::<usize>().ok()?.min(len.checked_sub(1)?)
    };
    (start <= end && end < len).then_some((start, end))
}

fn handle_connection(stream: TcpStream, state: &Arc<Mutex<MockLakeState>>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut out = stream;
    loop {
        let mut request_line = String::new();
        if reader.read_line(&mut request_line)? == 0 {
            return Ok(());
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let target = parts.next().unwrap_or_default().to_string();
        let mut range_header = None;
        let mut user_agent = None;
        let mut close = false;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                match name.trim().to_ascii_lowercase().as_str() {
                    "range" => range_header = Some(value.trim().to_string()),
                    "user-agent" => user_agent = Some(value.trim().to_string()),
                    "connection" => close = value.trim().eq_ignore_ascii_case("close"),
                    _ => {}
                }
            }
        }

        let (path, query) = match target.split_once('?') {
            Some((p, q)) => (p.to_string(), Some(q.to_string())),
            None => (target.clone(), None),
        };
        let as_origin = query
            .as_deref()
            .is_some_and(|q| q.split('&').any(|pair| pair.starts_with("edge-check=")));
        let head = method.eq_ignore_ascii_case("HEAD");

        let response = {
            let mut st = state.lock().unwrap();
            st.requests.push(path.clone());
            if let Some(ua) = user_agent {
                st.user_agents.push(ua);
            }
            st.objects.get_mut(&path).map(|obj| {
                if let Some(loc) = &obj.redirect_to {
                    return (None, String::new(), String::new(), None, Some(loc.clone()));
                }
                let (body, etag, status) = if !head && !as_origin && obj.stale_for > 0 {
                    obj.stale_for -= 1;
                    (
                        obj.stale_body.clone().unwrap_or_else(|| obj.body.clone()),
                        obj.stale_etag.clone().unwrap_or_else(|| obj.etag.clone()),
                        "HIT".to_string(),
                    )
                } else {
                    (
                        obj.body.clone(),
                        obj.etag.clone(),
                        if as_origin {
                            "DYNAMIC".to_string()
                        } else {
                            "REVALIDATED".to_string()
                        },
                    )
                };
                (Some(body), etag, status, obj.cache_control.clone(), None)
            })
        };

        match response {
            None => {
                out.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")?;
            }
            Some((_, _, _, _, Some(location))) => {
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n"
                );
                out.write_all(resp.as_bytes())?;
            }
            Some((Some(body), etag, status, cache_control, None)) if method == "GET" || head => {
                let (http_status, slice, content_range) = match range_header.as_deref() {
                    Some(r) => match parse_range(r, body.len()) {
                        Some((s, e)) => (
                            "206 Partial Content",
                            &body[s..=e],
                            Some(format!("bytes {s}-{e}/{}", body.len())),
                        ),
                        None => {
                            let resp = format!(
                                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nContent-Length: 0\r\n\r\n",
                                body.len()
                            );
                            out.write_all(resp.as_bytes())?;
                            out.flush()?;
                            if close {
                                return Ok(());
                            }
                            continue;
                        }
                    },
                    None => ("200 OK", &body[..], None),
                };
                let mut headers = format!(
                    "HTTP/1.1 {http_status}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\n\
                     cf-cache-status: {status}\r\nAge: 0\r\nContent-Length: {}\r\n",
                    slice.len()
                );
                if let Some(cc) = cache_control {
                    headers.push_str(&format!("Cache-Control: {cc}\r\n"));
                }
                if let Some(cr) = content_range {
                    headers.push_str(&format!("Content-Range: {cr}\r\n"));
                }
                headers.push_str("\r\n");
                out.write_all(headers.as_bytes())?;
                if !head {
                    out.write_all(slice)?;
                }
            }
            _ => {
                out.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n")?;
            }
        }
        out.flush()?;
        if close {
            return Ok(());
        }
    }
}

fn build_catalogue(root: &Path, entries: &[(&str, String)]) -> Vec<u8> {
    let catalog = root.join("open.ducklake");
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let conn = duckdb::Connection::open_in_memory().unwrap();
    conn.execute_batch(&format!(
        "INSTALL ducklake; LOAD ducklake; \
         ATTACH 'ducklake:{}' AS l (DATA_PATH '{}/'); \
         CREATE SCHEMA l.meta; \
         CREATE TABLE l.meta.descriptors (table_name VARCHAR, descriptor JSON);",
        catalog.display(),
        data.display()
    ))
    .unwrap();
    for (table_name, resource_url) in entries {
        let name = table_name.rsplit('.').next().unwrap();
        let descriptor = json!({
            "name": name,
            "resources": [{
                "name": name,
                "format": "parquet",
                "path": resource_url,
            }],
        });
        conn.execute(
            "INSERT INTO l.meta.descriptors VALUES (?, ?)",
            duckdb::params![table_name, descriptor.to_string()],
        )
        .unwrap();
    }
    conn.execute_batch("DETACH l;").unwrap();
    std::fs::read(&catalog).unwrap()
}

fn run_edge_check(base: &str, within: &str, extra_args: &[&str]) -> (Option<i32>, String, String) {
    run_edge_check_env(base, within, extra_args, &[])
}

fn run_edge_check_env(
    base: &str,
    within: &str,
    extra_args: &[&str],
    envs: &[(&str, &str)],
) -> (Option<i32>, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
    cmd.args([
        "lake",
        "edge-check",
        "--lake",
        base,
        "--within",
        within,
        "--interval",
        "0.05",
        "--timeout",
        "5",
    ])
    .args(extra_args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn arc lake edge-check");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn every_stable_address_matches_in_no_arg_mode() {
    let dir = tempfile::tempdir().unwrap();
    let lake = MockLake::start();
    let catalog_bytes = build_catalogue(
        dir.path(),
        &[
            ("fda.ndc", lake.url("fda/ndc.parquet")),
            ("usitc.hts", lake.url("usitc/hts.parquet")),
            (
                "edgar.company_tickers",
                lake.url("edgar/3dc65776711ebb9a.parquet"),
            ),
        ],
    );
    lake.put(
        "/catalog/open.ducklake",
        ServedObject {
            body: catalog_bytes,
            ..ok_obj("\"c\"")
        },
    );
    lake.put("/fda/ndc.parquet", ok_obj("\"new\""));
    lake.put("/usitc/hts.parquet", ok_obj("\"h\""));
    lake.put(
        "/edgar/3dc65776711ebb9a.parquet",
        ServedObject {
            cache_control: Some("public, max-age=31536000, immutable".into()),
            ..ok_obj("\"e\"")
        },
    );

    let (code, stdout, stderr) = run_edge_check(&lake.base_url(), "2", &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    for path in [
        "catalog/open.ducklake",
        "fda/ndc.parquet",
        "usitc/hts.parquet",
        "edgar/3dc65776711ebb9a.parquet",
    ] {
        assert!(
            stdout.contains(&format!("ok   {}: edge matches origin", lake.url(path))),
            "missing {path} in:\n{stdout}"
        );
    }
    let mut requested = lake.requested_paths();
    requested.remove("/catalog/open.ducklake.wal");
    let expected: BTreeSet<String> = [
        "/catalog/open.ducklake",
        "/fda/ndc.parquet",
        "/usitc/hts.parquet",
        "/edgar/3dc65776711ebb9a.parquet",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(requested, expected);
}

#[test]
fn missing_catalogue_in_no_arg_mode_is_a_fault() {
    let lake = MockLake::start();
    let (code, stdout, stderr) = run_edge_check(&lake.base_url(), "2", &[]);
    assert_eq!(code, Some(2), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("cannot read catalogue"),
        "stderr:\n{stderr}"
    );
}

#[test]
fn edge_catching_up_within_the_window_passes() {
    let lake = MockLake::start();
    lake.put("/catalog/open.ducklake", ok_obj("\"c\""));
    lake.put(
        "/fda/ndc.parquet",
        ServedObject {
            stale_etag: Some("\"old\"".into()),
            stale_for: 3,
            ..ok_obj("\"new\"")
        },
    );

    let (code, stdout, stderr) = run_edge_check(&lake.base_url(), "2", &["fda/ndc"]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.contains("edge matches origin"), "stdout:\n{stdout}");
    assert!(stdout.contains("etag \"new\""), "stdout:\n{stdout}");
}

#[test]
fn stale_edge_past_the_window_fails_and_names_both_etags() {
    let lake = MockLake::start();
    lake.put("/catalog/open.ducklake", ok_obj("\"c\""));
    lake.put(
        "/fda/ndc.parquet",
        ServedObject {
            stale_etag: Some("\"old\"".into()),
            stale_for: 10_000,
            ..ok_obj("\"new\"")
        },
    );

    let (code, stdout, stderr) = run_edge_check(&lake.base_url(), "0.3", &["fda/ndc"]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains("edge still differs from origin"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("etag \"old\""), "stdout:\n{stdout}");
    assert!(stdout.contains("origin etag \"new\""), "stdout:\n{stdout}");
    assert!(stdout.contains("cf-cache-status HIT"), "stdout:\n{stdout}");
}

#[test]
fn origin_without_short_max_age_or_with_immutable_or_long_s_maxage_fails() {
    let lake = MockLake::start();
    lake.put("/catalog/open.ducklake", ok_obj("\"c\""));
    lake.put(
        "/usitc/hts.parquet",
        ServedObject {
            cache_control: None,
            ..ok_obj("\"h\"")
        },
    );
    lake.put(
        "/fda/ndc.parquet",
        ServedObject {
            cache_control: Some("public, max-age=14400".into()),
            ..ok_obj("\"n\"")
        },
    );
    lake.put(
        "/cms/hcpcs.parquet",
        ServedObject {
            cache_control: Some("public, max-age=31536000, immutable".into()),
            ..ok_obj("\"m\"")
        },
    );
    lake.put(
        "/census/fips.parquet",
        ServedObject {
            cache_control: Some("public, max-age=60, s-maxage=3600".into()),
            ..ok_obj("\"f\"")
        },
    );

    let (code, stdout, stderr) = run_edge_check(
        &lake.base_url(),
        "2",
        &["usitc/hts", "fda/ndc", "cms/hcpcs", "census/fips"],
    );
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains("hts.parquet: the origin sends cache-control (none)"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("ndc.parquet: the origin sends cache-control public, max-age=14400"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains(
            "hcpcs.parquet: the origin sends cache-control public, max-age=31536000, immutable"
        ),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains(
            "fips.parquet: the origin sends cache-control public, max-age=60, s-maxage=3600"
        ),
        "stdout:\n{stdout}"
    );
}

#[test]
fn named_addresses_check_catalogue_without_reading_meta_descriptors() {
    let lake = MockLake::start();
    // Not a DuckLake file at all: proves named addresses do not open DuckDB.
    lake.put(
        "/catalog/open.ducklake",
        ServedObject {
            body: b"NOT_A_DUCKLAKE_FILE".to_vec(),
            ..ok_obj("\"c\"")
        },
    );
    lake.put("/fda/ndc.parquet", ok_obj("\"n\""));
    lake.put("/usitc/hts.parquet", ok_obj("\"h\""));

    let (code, stdout, stderr) = run_edge_check(&lake.base_url(), "2", &["fda/ndc"]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    for path in ["catalog/open.ducklake", "fda/ndc.parquet"] {
        assert!(
            stdout.contains(&format!("ok   {}: edge matches origin", lake.url(path))),
            "stdout:\n{stdout}"
        );
    }
    assert!(!stdout.contains("usitc/hts.parquet"), "stdout:\n{stdout}");
    let expected: BTreeSet<String> = ["/catalog/open.ducklake", "/fda/ndc.parquet"]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(lake.requested_paths(), expected);
}

#[test]
fn stale_catalogue_fails_named_address_run() {
    let lake = MockLake::start();
    lake.put(
        "/catalog/open.ducklake",
        ServedObject {
            stale_etag: Some("\"c1\"".into()),
            stale_for: 10_000,
            ..ok_obj("\"c2\"")
        },
    );
    lake.put("/fda/ndc.parquet", ok_obj("\"n\""));

    let (code, stdout, stderr) = run_edge_check(&lake.base_url(), "0.3", &["fda/ndc"]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains(&format!(
            "FAIL {}: edge still differs",
            lake.url("catalog/open.ducklake")
        )),
        "stdout:\n{stdout}"
    );
}

#[test]
fn reference_index_flag_checks_handover_and_cache_control() {
    let lake = MockLake::start();
    lake.put("/catalog/open.ducklake", ok_obj("\"c\""));
    lake.put("/fda/ndc.parquet", ok_obj("\"n\""));
    lake.put(
        "/catalog/reference-index.json.gz",
        ServedObject {
            body: b"\x1f\x8btest".to_vec(),
            ..ok_obj("\"ri1\"")
        },
    );

    let (code, stdout, stderr) =
        run_edge_check(&lake.base_url(), "2", &["--reference-index", "fda/ndc"]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains(&format!(
            "ok   {}: edge matches origin",
            lake.url("catalog/reference-index.json.gz")
        )),
        "stdout:\n{stdout}"
    );
    let expected: BTreeSet<String> = [
        "/catalog/open.ducklake",
        "/catalog/reference-index.json.gz",
        "/fda/ndc.parquet",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(lake.requested_paths(), expected);

    // Missing Cache-Control on reference-index.json.gz fails with exit 1.
    lake.put(
        "/catalog/reference-index.json.gz",
        ServedObject {
            body: b"\x1f\x8btest".to_vec(),
            cache_control: None,
            ..ok_obj("\"ri2\"")
        },
    );
    let (code, stdout, stderr) =
        run_edge_check(&lake.base_url(), "2", &["--reference-index", "fda/ndc"]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains("reference-index.json.gz: the origin sends cache-control (none)"),
        "stdout:\n{stdout}"
    );

    // Stale edge on reference-index.json.gz fails with exit 1.
    lake.put(
        "/catalog/reference-index.json.gz",
        ServedObject {
            body: b"\x1f\x8btest".to_vec(),
            stale_etag: Some("\"ri-old\"".into()),
            stale_for: 10_000,
            ..ok_obj("\"ri-new\"")
        },
    );
    let (code, stdout, stderr) =
        run_edge_check(&lake.base_url(), "0.3", &["--reference-index", "fda/ndc"]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains(&format!(
            "FAIL {}: edge still differs",
            lake.url("catalog/reference-index.json.gz")
        )),
        "stdout:\n{stdout}"
    );
}

#[test]
fn content_addressed_object_is_exempt_from_max_age() {
    let lake = MockLake::start();
    lake.put(
        "/edgar/3dc65776711ebb9a.parquet",
        ServedObject {
            cache_control: None,
            ..ok_obj("\"e\"")
        },
    );
    let url = lake.url("edgar/3dc65776711ebb9a.parquet");
    let (code, stdout, stderr) = run_edge_check(&lake.base_url(), "2", &[&url]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.contains(&format!("ok   {url}")), "stdout:\n{stdout}");
}

#[test]
fn direct_url_is_checked_without_the_catalogue() {
    let lake = MockLake::start();
    lake.put("/catalog/open.ducklake", ok_obj("\"c\""));
    lake.put("/fda/ndc.parquet", ok_obj("\"n\""));
    let url = lake.url("fda/ndc.parquet");

    let (code, stdout, stderr) = run_edge_check(&lake.base_url(), "2", &[&url]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !stdout.contains("catalog/open.ducklake"),
        "stdout:\n{stdout}"
    );
    let expected: BTreeSet<String> = ["/fda/ndc.parquet"].into_iter().map(String::from).collect();
    assert_eq!(lake.requested_paths(), expected);
}

#[test]
fn redirect_is_not_followed_and_exits_2() {
    let lake = MockLake::start();
    lake.put("/other/target.parquet", ok_obj("\"t\""));
    lake.put(
        "/fda/ndc.parquet",
        ServedObject {
            redirect_to: Some(lake.url("other/target.parquet")),
            ..ok_obj("\"n\"")
        },
    );
    let url = lake.url("fda/ndc.parquet");
    let (code, stdout, stderr) = run_edge_check(&lake.base_url(), "2", &[&url]);
    assert_eq!(code, Some(2), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stderr.contains("redirect"), "stderr:\n{stderr}");
    assert!(stderr.contains("other/target.parquet"), "stderr:\n{stderr}");
    assert!(
        !lake.requested_paths().contains("/other/target.parquet"),
        "redirect target must not be fetched"
    );
}

#[test]
fn malformed_address_and_missing_object_exit_2() {
    let lake = MockLake::start();
    lake.put("/catalog/open.ducklake", ok_obj("\"c\""));

    let (code, _, stderr) = run_edge_check(&lake.base_url(), "2", &["not-an-address"]);
    assert_eq!(code, Some(2), "stderr:\n{stderr}");
    assert!(
        stderr.contains("expected `<namespace>/<name>`"),
        "stderr:\n{stderr}"
    );

    let (code, _, stderr) = run_edge_check(&lake.base_url(), "2", &["nope/missing"]);
    assert_eq!(code, Some(2), "stderr:\n{stderr}");
    assert!(stderr.contains("404"), "stderr:\n{stderr}");

    let gone = lake.url("gone.parquet");
    let (code, _, stderr) = run_edge_check(&lake.base_url(), "2", &[&gone]);
    assert_eq!(code, Some(2), "stderr:\n{stderr}");
    assert!(stderr.contains("404"), "stderr:\n{stderr}");

    // Ensure removing an object triggers 404 too.
    lake.remove("/catalog/open.ducklake");
    let (code, _, stderr) = run_edge_check(&lake.base_url(), "2", &["fda/ndc"]);
    assert_eq!(code, Some(2), "stderr:\n{stderr}");
    assert!(stderr.contains("404"), "stderr:\n{stderr}");
}

#[test]
fn custom_max_age_flag_adjusts_threshold_and_caller_user_agent_is_sent() {
    let lake = MockLake::start();
    lake.put(
        "/fda/ndc.parquet",
        ServedObject {
            cache_control: Some("public, max-age=120".into()),
            ..ok_obj("\"n\"")
        },
    );
    let url = lake.url("fda/ndc.parquet");

    let (code, stdout, _) = run_edge_check(&lake.base_url(), "2", &[&url]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}");

    lake.clear_requests();
    let (code, stdout, stderr) = run_edge_check_env(
        &lake.base_url(),
        "2",
        &["--max-age", "120", &url],
        &[("ARC_USER_AGENT", "EdgeTestCaller/1.0")],
    );
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let uas = lake.user_agents();
    assert!(!uas.is_empty());
    assert!(
        uas.iter()
            .all(|ua| ua.starts_with("EdgeTestCaller/1.0 arc/")),
        "unexpected User-Agent headers: {uas:?}"
    );
}

#[test]
fn no_arg_mode_reads_catalogue_from_origin_not_stale_edge() {
    let old_dir = tempfile::tempdir().unwrap();
    let new_dir = tempfile::tempdir().unwrap();
    let lake = MockLake::start();
    let old_catalog = build_catalogue(old_dir.path(), &[("fda.ndc", lake.url("fda/ndc.parquet"))]);
    let new_catalog = build_catalogue(
        new_dir.path(),
        &[
            ("fda.ndc", lake.url("fda/ndc.parquet")),
            ("census.new_table", lake.url("census/new_table.parquet")),
        ],
    );

    lake.put("/fda/ndc.parquet", ok_obj("\"n\""));
    lake.put(
        "/census/new_table.parquet",
        ServedObject {
            cache_control: None,
            ..ok_obj("\"t\"")
        },
    );
    lake.put(
        "/catalog/open.ducklake",
        ServedObject {
            body: new_catalog.clone(),
            stale_body: Some(old_catalog.clone()),
            stale_etag: Some("\"c1\"".into()),
            stale_for: 2,
            ..ok_obj("\"c2\"")
        },
    );

    // Even while the edge still serves the old catalogue missing census.new_table,
    // discovery downloads origin's catalogue and catches the new table's missing max-age.
    let (code, stdout, stderr) = run_edge_check_env(
        &lake.base_url(),
        "2",
        &[],
        &[("ARC_USER_AGENT", "OriginDiscovery/1.0")],
    );
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains("new_table.parquet: the origin sends cache-control (none)"),
        "stdout:\n{stdout}"
    );
    let uas = lake.user_agents();
    assert!(!uas.is_empty());
    assert!(
        uas.iter()
            .all(|ua| ua.starts_with("OriginDiscovery/1.0 arc/")),
        "unexpected User-Agent headers: {uas:?}"
    );

    // Once the new table carries a short max-age, no-arg mode checks all three addresses
    // and passes as soon as the edge catalogue hands over.
    lake.put("/census/new_table.parquet", ok_obj("\"t\""));
    lake.put(
        "/catalog/open.ducklake",
        ServedObject {
            body: new_catalog,
            stale_body: Some(old_catalog),
            stale_etag: Some("\"c1\"".into()),
            stale_for: 2,
            ..ok_obj("\"c2\"")
        },
    );
    let (code, stdout, stderr) = run_edge_check(&lake.base_url(), "2", &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    for path in [
        "catalog/open.ducklake",
        "fda/ndc.parquet",
        "census/new_table.parquet",
    ] {
        assert!(
            stdout.contains(&format!("ok   {}: edge matches origin", lake.url(path))),
            "missing {path} in:\n{stdout}"
        );
    }
}

#[test]
fn redirect_on_catalogue_in_no_arg_mode_is_not_followed_and_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    let lake = MockLake::start();
    let catalog_bytes = build_catalogue(dir.path(), &[("fda.ndc", lake.url("fda/ndc.parquet"))]);
    lake.put(
        "/other/open.ducklake",
        ServedObject {
            body: catalog_bytes,
            ..ok_obj("\"c\"")
        },
    );
    lake.put(
        "/catalog/open.ducklake",
        ServedObject {
            redirect_to: Some(lake.url("other/open.ducklake")),
            ..ok_obj("\"c\"")
        },
    );

    let (code, stdout, stderr) = run_edge_check(&lake.base_url(), "2", &[]);
    assert_eq!(code, Some(2), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stderr.contains("redirect"), "stderr:\n{stderr}");
    assert!(stderr.contains("other/open.ducklake"), "stderr:\n{stderr}");
    assert!(
        !lake.requested_paths().contains("/other/open.ducklake"),
        "catalogue redirect target must not be fetched"
    );
}
