//! Integration tests for the `arc assets` CLI and three-category storage inspector.
//!
//! Drives the compiled `arc` binary against isolated temporary directories for
//! `HOME`, `ARCFORM_ASSETS_DIR`, `ARCFORM_FETCH_CACHE`, `ARCFORM_DB_DIR`, and a local
//! `TcpListener` HTTP server via `ARCFORM_ASSETS_CATALOGUE` (zero external network).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

fn compute_pack_sha256(files: &[(&str, &str)]) -> String {
    let mut sorted = files.to_vec();
    sorted.sort_unstable();
    let mut buf = Vec::new();
    for (path, sha) in sorted {
        buf.extend_from_slice(path.as_bytes());
        buf.push(0);
        buf.extend_from_slice(sha.as_bytes());
        buf.push(b'\n');
    }
    sha256_hex(&buf)
}

/// Minimal local HTTP server serving static byte routes on `127.0.0.1:0`.
struct LocalHttpServer {
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LocalHttpServer {
    fn start(routes: Vec<(String, Vec<u8>)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking on test listener");
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let routes = Arc::new(routes);

        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        handle_connection(stream, &routes);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }
}

impl Drop for LocalHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_connection(mut stream: TcpStream, routes: &[(String, Vec<u8>)]) {
    let mut buf = [0u8; 4096];
    let n = match stream.read(&mut buf) {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let req = String::from_utf8_lossy(&buf[..n]);
    let target = req
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");

    if let Some((_, body)) = routes.iter().find(|(path, _)| path == target) {
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(header.as_bytes());
        let _ = stream.write_all(body);
    } else {
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    }
    let _ = stream.flush();
}

/// Isolated test environment for `arc assets` invocations.
struct TestEnv {
    _root: tempfile::TempDir,
    home: PathBuf,
    assets_dir: PathBuf,
    fetch_cache: PathBuf,
    db_dir: PathBuf,
    catalogue_path: PathBuf,
}

impl TestEnv {
    fn new(catalogue_json: &Value) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let home = root.path().join("home");
        let assets_dir = root.path().join("assets");
        let fetch_cache = root.path().join("fetch-cache");
        let db_dir = root.path().join("db");
        let catalogue_path = root.path().join("catalogue.json");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            &catalogue_path,
            serde_json::to_vec_pretty(catalogue_json).unwrap(),
        )
        .unwrap();
        Self {
            _root: root,
            home,
            assets_dir,
            fetch_cache,
            db_dir,
            catalogue_path,
        }
    }

    fn cmd(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_arc"))
            .args(args)
            .env("HOME", &self.home)
            .env("ARCFORM_ASSETS_DIR", &self.assets_dir)
            .env("ARCFORM_FETCH_CACHE", &self.fetch_cache)
            .env("ARCFORM_DB_DIR", &self.db_dir)
            .env("ARCFORM_ASSETS_CATALOGUE", &self.catalogue_path)
            .env_remove("UV_CACHE_DIR")
            .env_remove("XDG_CACHE_HOME")
            .env_remove("HF_HOME")
            .env_remove("BRIGHTFIELD_FINETYPE_MODEL")
            .env_remove("FINETYPE_MODEL_DIR")
            .env_remove("DUCKDB_EXTENSION_DIRECTORY")
            .output()
            .expect("spawn arc")
    }

    fn run_ok(&self, args: &[&str]) -> String {
        let out = self.cmd(args);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            out.status.success(),
            "arc {} failed (code {:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            args.join(" "),
            out.status.code()
        );
        stdout
    }

    fn seed_fetch_cache(&self, url: &str, bytes: &[u8], fetched_unix: Option<u64>) {
        let sha = sha256_hex(bytes);
        let objects_dir = self.fetch_cache.join("objects");
        let urls_dir = self.fetch_cache.join("urls");
        std::fs::create_dir_all(&objects_dir).unwrap();
        std::fs::create_dir_all(&urls_dir).unwrap();
        std::fs::write(objects_dir.join(&sha), bytes).unwrap();
        let url_hash = sha256_hex(url.as_bytes());
        let mut yaml = format!("url: {url}\nsha256: {sha}\n");
        if let Some(ts) = fetched_unix {
            yaml.push_str(&format!("fetched_unix: {ts}\n"));
        }
        std::fs::write(urls_dir.join(format!("{url_hash}.arcmeta")), yaml).unwrap();
    }

    fn seed_working_db(&self, key: &str, name: &str, bytes: &[u8]) {
        let dir = self.db_dir.join(key);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{name}.duckdb")), bytes).unwrap();
        std::fs::write(dir.join("protocol-path"), "/tmp/example-protocol\n").unwrap();
    }
}

fn fixture_catalogue(server: &LocalHttpServer) -> (Value, String, String, String, String) {
    let v1_bytes = b"model-weights-v1-payload-bytes".to_vec();
    let v2_bytes = b"model-weights-v2-longer-payload-bytes".to_vec();
    let roll_v1_bytes = b"address-table-v1".to_vec();
    let roll_v2_bytes = b"address-table-v2-updated".to_vec();

    let v1_sha = sha256_hex(&v1_bytes);
    let v2_sha = sha256_hex(&v2_bytes);
    let roll_v1_sha = sha256_hex(&roll_v1_bytes);
    let roll_v2_sha = sha256_hex(&roll_v2_bytes);

    let v1_pack_sha = compute_pack_sha256(&[("model.onnx", &v1_sha)]);
    let v2_pack_sha = compute_pack_sha256(&[("model.onnx", &v2_sha)]);
    let roll_v1_pack_sha = compute_pack_sha256(&[("addresses.bin", &roll_v1_sha)]);
    let roll_v2_pack_sha = compute_pack_sha256(&[("addresses.bin", &roll_v2_sha)]);

    let catalogue = json!([
        {
            "id": "fixture-embed",
            "name": "Fixture Embeddings",
            "description": "Test pinned embedding model pack",
            "operators": ["model.text.embed"],
            "policy": "pinned",
            "revisions": [
                {
                    "rev": "2026-02",
                    "released_at": "2026-02-01",
                    "source": {
                        "Files": [
                            {
                                "rel_path": "model.onnx",
                                "url": server.url("/embed-v2.onnx"),
                                "sha256": v2_sha,
                                "download_bytes": v2_bytes.len()
                            }
                        ]
                    },
                    "pack_sha256": v2_pack_sha,
                    "licence": "MIT",
                    "attribution_url": "https://example.invalid/fixture-embed"
                },
                {
                    "rev": "2026-01",
                    "released_at": "2026-01-01",
                    "source": {
                        "Files": [
                            {
                                "rel_path": "model.onnx",
                                "url": server.url("/embed-v1.onnx"),
                                "sha256": v1_sha,
                                "download_bytes": v1_bytes.len()
                            }
                        ]
                    },
                    "pack_sha256": v1_pack_sha,
                    "licence": "MIT",
                    "attribution_url": "https://example.invalid/fixture-embed"
                }
            ]
        },
        {
            "id": "fixture-addresses",
            "name": "Fixture Addresses",
            "description": "Test rolling address reference pack",
            "operators": ["address.parse"],
            "policy": "rolling",
            "revisions": [
                {
                    "rev": "2026-02",
                    "released_at": "2026-02-15",
                    "source": {
                        "Files": [
                            {
                                "rel_path": "addresses.bin",
                                "url": server.url("/addr-v2.bin"),
                                "sha256": roll_v2_sha,
                                "download_bytes": roll_v2_bytes.len()
                            }
                        ]
                    },
                    "pack_sha256": roll_v2_pack_sha,
                    "licence": "Apache-2.0",
                    "attribution_url": "https://example.invalid/fixture-addresses"
                },
                {
                    "rev": "2026-01",
                    "released_at": "2026-01-15",
                    "source": {
                        "Files": [
                            {
                                "rel_path": "addresses.bin",
                                "url": server.url("/addr-v1.bin"),
                                "sha256": roll_v1_sha,
                                "download_bytes": roll_v1_bytes.len()
                            }
                        ]
                    },
                    "pack_sha256": roll_v1_pack_sha,
                    "licence": "Apache-2.0",
                    "attribution_url": "https://example.invalid/fixture-addresses"
                }
            ]
        }
    ]);

    (
        catalogue,
        v1_pack_sha,
        v2_pack_sha,
        roll_v1_pack_sha,
        roll_v2_pack_sha,
    )
}

fn start_fixture_server() -> LocalHttpServer {
    LocalHttpServer::start(vec![
        (
            "/embed-v1.onnx".to_string(),
            b"model-weights-v1-payload-bytes".to_vec(),
        ),
        (
            "/embed-v2.onnx".to_string(),
            b"model-weights-v2-longer-payload-bytes".to_vec(),
        ),
        ("/addr-v1.bin".to_string(), b"address-table-v1".to_vec()),
        (
            "/addr-v2.bin".to_string(),
            b"address-table-v2-updated".to_vec(),
        ),
    ])
}

#[test]
fn assets_list_json_reports_all_three_categories_and_one_row_per_pack() {
    let server = start_fixture_server();
    let (catalogue, _, _, _, _) = fixture_catalogue(&server);
    let env = TestEnv::new(&catalogue);

    // Install 2 revisions of fixture-embed (pinned).
    env.run_ok(&["assets", "pull", "fixture-embed@2026-01", "--json"]);
    env.run_ok(&["assets", "pull", "fixture-embed@2026-02", "--json"]);

    // Seed 2 fetch-cache entries with distinct sizes to verify sort order (bytes desc, then url).
    env.seed_fetch_cache(
        "https://example.invalid/small.csv",
        b"a,b\n1,2\n",
        Some(1_700_000_000),
    );
    env.seed_fetch_cache(
        "https://example.invalid/large.parquet",
        &[b'x'; 256],
        Some(1_700_000_100),
    );

    // Seed 1 working DB file.
    env.seed_working_db("0123456789abcdef", "demo", &[b'd'; 512]);

    // Seed an optional DuckDB extensions dir under fake HOME to verify runtime detection.
    let ext_dir = env.home.join(".duckdb").join("extensions");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(ext_dir.join("parquet.duckdb_extension"), [0u8; 128]).unwrap();

    let raw = env.run_ok(&["assets", "list", "--json"]);
    let summary: Value = serde_json::from_str(&raw).expect("valid JSON from assets list");

    assert_eq!(
        PathBuf::from(summary["assets_root"].as_str().unwrap()),
        env.assets_dir
    );
    assert!(summary["free_bytes"].as_u64().unwrap() > 0);

    // Category 1: Operator packs (one row per catalogue pack).
    let packs = summary["operator_packs"].as_array().unwrap();
    assert_eq!(packs.len(), 2, "one row per catalogue pack");
    assert_eq!(packs[0]["id"], "fixture-embed");
    assert_eq!(packs[0]["status"], "installed_current");
    let installed = packs[0]["installed_revisions"].as_array().unwrap();
    assert_eq!(installed.len(), 2);
    assert_eq!(installed[0]["rev"], "2026-02", "newest installed first");
    assert_eq!(installed[1]["rev"], "2026-01");
    let expected_pack_bytes =
        b"model-weights-v1-payload-bytes".len() + b"model-weights-v2-longer-payload-bytes".len();
    assert_eq!(
        packs[0]["total_installed_bytes"].as_u64().unwrap(),
        expected_pack_bytes as u64
    );

    assert_eq!(packs[1]["id"], "fixture-addresses");
    assert_eq!(packs[1]["status"], "not_downloaded");
    assert_eq!(packs[1]["total_installed_bytes"].as_u64().unwrap(), 0);

    // Category 2: Cached datasets.
    let cached = &summary["cached_datasets"];
    assert_eq!(cached["file_count"].as_u64().unwrap(), 2);
    assert_eq!(
        cached["bytes"].as_u64().unwrap(),
        (256 + b"a,b\n1,2\n".len()) as u64
    );
    let entries = cached["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["url"], "https://example.invalid/large.parquet");
    assert_eq!(entries[0]["bytes"].as_u64().unwrap(), 256);
    assert!(entries[0]["fetched_at"].as_str().is_some());
    assert_eq!(entries[1]["url"], "https://example.invalid/small.csv");

    // Category 3: Runtime artefacts (aggregate rows only, including working_dbs).
    let runtime = &summary["runtime_artefacts"];
    let items = runtime["items"].as_array().unwrap();
    let working_dbs = items
        .iter()
        .find(|i| i["id"] == "working_dbs")
        .expect("runtime_artefacts.items must include working_dbs");
    assert!(working_dbs["bytes"].as_u64().unwrap() >= 512);
    assert_eq!(working_dbs["clearable"], true);
    assert_eq!(working_dbs["clear_category"], "working-dbs");
    assert!(
        working_dbs.get("files").is_none(),
        "runtime items must stay compact aggregates"
    );

    let duckdb_ext = items
        .iter()
        .find(|i| i["id"] == "duckdb_extensions")
        .expect("duckdb_extensions present when directory exists");
    assert_eq!(duckdb_ext["bytes"].as_u64().unwrap(), 128);
    assert_eq!(duckdb_ext["clearable"], false);

    // Total bytes equals sum of all three categories.
    let expected_total = expected_pack_bytes as u64
        + cached["bytes"].as_u64().unwrap()
        + runtime["bytes"].as_u64().unwrap();
    assert_eq!(summary["total_bytes"].as_u64().unwrap(), expected_total);
}

#[test]
fn assets_pull_json_streams_valid_ndjson_events_and_update_marks_current() {
    let server = start_fixture_server();
    let (catalogue, _, _, _, _) = fixture_catalogue(&server);
    let env = TestEnv::new(&catalogue);

    // Pull older revision of the rolling pack (installed via explicit @rev).
    let pull_stdout = env.run_ok(&["assets", "pull", "fixture-addresses@2026-01", "--json"]);
    let events: Vec<Value> = pull_stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("every NDJSON line must be valid JSON"))
        .collect();
    assert!(
        events.len() >= 3,
        "expected start, progress/verifying, and complete events: {events:?}"
    );
    assert_eq!(events.first().unwrap()["event"], "pack_start");
    assert_eq!(events.first().unwrap()["pack_id"], "fixture-addresses");
    assert_eq!(events.first().unwrap()["rev"], "2026-01");
    assert!(
        events.iter().any(|e| e["event"] == "pack_verifying"),
        "expected pack_verifying in {events:?}"
    );
    assert_eq!(events.last().unwrap()["event"], "pack_complete");
    assert_eq!(events.last().unwrap()["rev"], "2026-01");

    // List should now report update_available for fixture-addresses.
    let before_update: Value =
        serde_json::from_str(&env.run_ok(&["assets", "list", "--json"])).unwrap();
    let addr = before_update["operator_packs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "fixture-addresses")
        .unwrap();
    assert_eq!(addr["status"], "update_available");
    assert_eq!(addr["latest_rev"], "2026-02");

    // Update via `arc assets update --all --json`.
    let update_stdout = env.run_ok(&["assets", "update", "--all", "--json"]);
    let update_events: Vec<Value> = update_stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid NDJSON line"))
        .collect();
    assert_eq!(update_events.first().unwrap()["event"], "pack_start");
    assert_eq!(update_events.last().unwrap()["event"], "pack_complete");
    assert_eq!(update_events.last().unwrap()["rev"], "2026-02");

    // List now reports installed_current.
    let after_update: Value =
        serde_json::from_str(&env.run_ok(&["assets", "list", "--json"])).unwrap();
    let addr_after = after_update["operator_packs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "fixture-addresses")
        .unwrap();
    assert_eq!(addr_after["status"], "installed_current");
    assert_eq!(addr_after["active_rev"], "2026-02");
    assert_eq!(
        addr_after["installed_revisions"][0]["installed_via"],
        "rolling"
    );

    // Pull a rolling pack directly without @rev and verify installed_via is rolling,
    // and pull a pinned pack without @rev and verify installed_via is pinned.
    env.run_ok(&["assets", "pull", "fixture-embed", "--json"]);
    let after_pinned: Value =
        serde_json::from_str(&env.run_ok(&["assets", "list", "--json"])).unwrap();
    let embed = after_pinned["operator_packs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "fixture-embed")
        .unwrap();
    assert_eq!(embed["installed_revisions"][0]["installed_via"], "pinned");
}

#[test]
fn assets_clear_cached_datasets_and_working_dbs_reclaims_bytes_and_leaves_operator_packs_untouched()
{
    let server = start_fixture_server();
    let (catalogue, _, _, _, _) = fixture_catalogue(&server);
    let env = TestEnv::new(&catalogue);

    env.run_ok(&["assets", "pull", "fixture-addresses", "--json"]);
    env.seed_fetch_cache("https://example.invalid/a.csv", &[b'a'; 128], None);
    env.seed_fetch_cache("https://example.invalid/b.csv", &[b'b'; 256], None);
    env.seed_working_db("abcdef0123456789", "sales", &[b'w'; 512]);

    // Clear cached-datasets.
    let clear_cached: Value = serde_json::from_str(&env.run_ok(&[
        "assets",
        "clear",
        "--category",
        "cached-datasets",
        "--json",
    ]))
    .unwrap();
    assert_eq!(clear_cached["category"], "cached-datasets");
    assert!(clear_cached["reclaimed_bytes"].as_u64().unwrap() >= 384);

    // Fetch cache is empty; operator pack and working DBs are untouched.
    let after_cached: Value =
        serde_json::from_str(&env.run_ok(&["assets", "list", "--json"])).unwrap();
    assert_eq!(after_cached["cached_datasets"]["file_count"], 0);
    assert_eq!(after_cached["cached_datasets"]["bytes"], 0);
    let working_dbs_before = after_cached["runtime_artefacts"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == "working_dbs")
        .unwrap();
    assert!(working_dbs_before["bytes"].as_u64().unwrap() >= 512);

    // Clear working-dbs.
    let clear_db: Value = serde_json::from_str(&env.run_ok(&[
        "assets",
        "clear",
        "--category",
        "working-dbs",
        "--json",
    ]))
    .unwrap();
    assert_eq!(clear_db["category"], "working-dbs");
    assert!(clear_db["reclaimed_bytes"].as_u64().unwrap() >= 512);

    // Working DBs are 0 B; operator pack is still installed and verifies cleanly.
    let after_db: Value = serde_json::from_str(&env.run_ok(&["assets", "list", "--json"])).unwrap();
    let working_dbs_after = after_db["runtime_artefacts"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == "working_dbs")
        .unwrap();
    assert_eq!(working_dbs_after["bytes"], 0);
    let addr = after_db["operator_packs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "fixture-addresses")
        .unwrap();
    assert_eq!(addr["status"], "installed_current");

    let verify: Value = serde_json::from_str(&env.run_ok(&["assets", "verify", "--json"])).unwrap();
    assert_eq!(verify["ok"], true);
    assert_eq!(verify["checked"], 1);
    assert_eq!(verify["failed"], 0);
}

#[test]
fn assets_inspect_and_remove_single_revision_vs_all() {
    let server = start_fixture_server();
    let (catalogue, v1_sha, v2_sha, _, _) = fixture_catalogue(&server);
    let env = TestEnv::new(&catalogue);

    env.run_ok(&["assets", "pull", "fixture-embed@2026-01", "--json"]);
    env.run_ok(&["assets", "pull", "fixture-embed@2026-02", "--json"]);

    let inspect: Value =
        serde_json::from_str(&env.run_ok(&["assets", "inspect", "fixture-embed", "--json"]))
            .unwrap();
    assert_eq!(inspect["id"], "fixture-embed");
    assert_eq!(inspect["name"], "Fixture Embeddings");
    assert_eq!(inspect["licence"], "MIT");
    assert_eq!(inspect["operators"], json!(["model.text.embed"]));
    assert_eq!(inspect["installed_revisions"].as_array().unwrap().len(), 2);
    assert_eq!(inspect["available_revisions"].as_array().unwrap().len(), 2);
    assert_eq!(inspect["installed_revisions"][0]["pack_sha256"], v2_sha);
    assert_eq!(inspect["installed_revisions"][0]["file_count"], 1);
    assert_eq!(inspect["installed_revisions"][0]["healthy"], true);
    assert_eq!(inspect["installed_revisions"][1]["pack_sha256"], v1_sha);

    // Remove a single revision (`fixture-embed@2026-01`).
    let rm_one: Value =
        serde_json::from_str(&env.run_ok(&["assets", "remove", "fixture-embed@2026-01", "--json"]))
            .unwrap();
    assert_eq!(rm_one["pack_id"], "fixture-embed");
    assert_eq!(rm_one["rev"], "2026-01");
    assert_eq!(rm_one["removed_revisions"], json!(["2026-01"]));
    assert!(rm_one["reclaimed_bytes"].as_u64().unwrap() > 0);

    let after_one: Value =
        serde_json::from_str(&env.run_ok(&["assets", "inspect", "fixture-embed", "--json"]))
            .unwrap();
    let remaining = after_one["installed_revisions"].as_array().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["rev"], "2026-02");

    // Re-install 2026-01 and remove ALL revisions with `arc assets remove fixture-embed`.
    env.run_ok(&["assets", "pull", "fixture-embed@2026-01", "--json"]);
    let rm_all: Value =
        serde_json::from_str(&env.run_ok(&["assets", "remove", "fixture-embed", "--json"]))
            .unwrap();
    assert_eq!(rm_all["pack_id"], "fixture-embed");
    assert!(rm_all.get("rev").is_none());
    assert_eq!(rm_all["removed_revisions"].as_array().unwrap().len(), 2);
    assert!(rm_all["reclaimed_bytes"].as_u64().unwrap() > 0);

    let after_all: Value =
        serde_json::from_str(&env.run_ok(&["assets", "list", "--json"])).unwrap();
    let embed = after_all["operator_packs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "fixture-embed")
        .unwrap();
    assert_eq!(embed["status"], "not_downloaded");
    assert!(embed["installed_revisions"].as_array().unwrap().is_empty());
}

#[test]
fn assets_list_with_protocol_reports_pin_status() {
    let server = start_fixture_server();
    let (catalogue, v1_sha, v2_sha, _, _) = fixture_catalogue(&server);
    let env = TestEnv::new(&catalogue);

    env.run_ok(&["assets", "pull", "fixture-embed@2026-01", "--json"]);

    let proto_dir = env._root.path().join("proto-older");
    std::fs::create_dir_all(&proto_dir).unwrap();
    let yaml_path = proto_dir.join("arcform.yaml");
    let yaml_content = format!(
        "name: pin_demo\nengine: duckdb\npacks:\n  fixture-embed:\n    rev: \"2026-01\"\n    sha256: \"{v1_sha}\"\nsteps: []\n"
    );
    std::fs::write(&yaml_path, &yaml_content).unwrap();

    let raw = env.run_ok(&[
        "assets",
        "list",
        "--protocol",
        proto_dir.to_str().unwrap(),
        "--json",
    ]);
    let summary: Value = serde_json::from_str(&raw).unwrap();

    // `arcform.yaml` must remain byte-identical.
    assert_eq!(std::fs::read_to_string(&yaml_path).unwrap(), yaml_content);

    let packs = summary["operator_packs"].as_array().unwrap();
    let embed = packs.iter().find(|p| p["id"] == "fixture-embed").unwrap();
    let pin = &embed["protocol_pin_status"];
    assert_eq!(pin["used"], true);
    assert_eq!(pin["state"], "pinned_older");
    assert_eq!(pin["pinned_rev"], "2026-01");
    assert_eq!(pin["pinned_sha256"], v1_sha);
    assert_eq!(pin["pinned_installed"], true);
    assert_eq!(pin["update_available"], true);

    let addr = packs
        .iter()
        .find(|p| p["id"] == "fixture-addresses")
        .unwrap();
    assert_eq!(addr["protocol_pin_status"]["used"], false);
    assert_eq!(addr["protocol_pin_status"]["state"], "unused");

    // Now test a Protocol pinning the latest revision (not yet installed) -> pinned_current, pinned_installed: false.
    let proto_current = env._root.path().join("proto-current");
    std::fs::create_dir_all(&proto_current).unwrap();
    std::fs::write(
        proto_current.join("arcform.yaml"),
        format!(
            "name: pin_current\nengine: duckdb\npacks:\n  fixture-embed:\n    rev: \"2026-02\"\n    sha256: \"{v2_sha}\"\nsteps: []\n"
        ),
    )
    .unwrap();
    let current_summary: Value = serde_json::from_str(&env.run_ok(&[
        "assets",
        "list",
        "--protocol",
        proto_current.to_str().unwrap(),
        "--json",
    ]))
    .unwrap();
    let embed_cur = current_summary["operator_packs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "fixture-embed")
        .unwrap();
    assert_eq!(embed_cur["protocol_pin_status"]["state"], "pinned_current");
    assert_eq!(embed_cur["protocol_pin_status"]["pinned_installed"], false);
    assert_eq!(embed_cur["protocol_pin_status"]["update_available"], false);

    // Test unknown pinned revision.
    let proto_unknown = env._root.path().join("proto-unknown");
    std::fs::create_dir_all(&proto_unknown).unwrap();
    let fake_sha = "f".repeat(64);
    std::fs::write(
        proto_unknown.join("arcform.yaml"),
        format!(
            "name: pin_unknown\nengine: duckdb\npacks:\n  fixture-embed:\n    rev: \"2099-01\"\n    sha256: \"{fake_sha}\"\nsteps: []\n"
        ),
    )
    .unwrap();
    let unknown_summary: Value = serde_json::from_str(&env.run_ok(&[
        "assets",
        "list",
        "--protocol",
        proto_unknown.to_str().unwrap(),
        "--json",
    ]))
    .unwrap();
    let embed_unk = unknown_summary["operator_packs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "fixture-embed")
        .unwrap();
    assert_eq!(embed_unk["protocol_pin_status"]["state"], "pinned_unknown");
}

#[test]
fn assets_verify_catches_tampering_and_force_pull_repairs() {
    let server = start_fixture_server();
    let (catalogue, _, _, _, roll_v2_sha) = fixture_catalogue(&server);
    let env = TestEnv::new(&catalogue);

    env.run_ok(&["assets", "pull", "fixture-addresses", "--json"]);

    // Flip one byte keeping the same file length.
    let data_file = env
        .assets_dir
        .join("packs")
        .join("fixture-addresses")
        .join(&roll_v2_sha)
        .join("data")
        .join("addresses.bin");
    let mut bytes = std::fs::read(&data_file).unwrap();
    bytes[0] ^= 0xff;
    std::fs::write(&data_file, &bytes).unwrap();

    // Install a second healthy pack so `verify fixture-addresses` proves the pack filter works.
    env.run_ok(&["assets", "pull", "fixture-embed", "--json"]);
    let healthy_only: Value =
        serde_json::from_str(&env.run_ok(&["assets", "verify", "fixture-embed", "--json"]))
            .unwrap();
    assert_eq!(healthy_only["ok"], true);
    assert_eq!(healthy_only["checked"], 1);

    // `arc assets verify --json` exits non-zero AND emits a valid JSON failure report.
    let out = env.cmd(&["assets", "verify", "fixture-addresses", "--json"]);
    assert!(!out.status.success(), "tampered pack must fail verify");
    let report: Value = serde_json::from_slice(&out.stdout).expect("valid JSON on verify failure");
    assert_eq!(report["ok"], false);
    assert_eq!(report["checked"], 1);
    assert_eq!(report["failed"], 1);
    assert_eq!(report["results"][0]["ok"], false);
    assert!(report["results"][0]["error"].as_str().is_some());

    // Human verify output also prints Failed for the tampered pack.
    let human_fail = env.cmd(&["assets", "verify", "fixture-addresses"]);
    assert!(!human_fail.status.success());
    assert!(String::from_utf8_lossy(&human_fail.stdout).contains("Failed fixture-addresses"));

    // Truncate the file so fast_check catches it in `assets list`.
    std::fs::write(&data_file, b"short").unwrap();
    let listed: Value = serde_json::from_str(&env.run_ok(&["assets", "list", "--json"])).unwrap();
    let addr = listed["operator_packs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "fixture-addresses")
        .unwrap();
    assert_eq!(addr["status"], "corrupt");

    // `arc assets pull --force` repairs it cleanly.
    env.run_ok(&["assets", "pull", "fixture-addresses", "--force", "--json"]);
    let repaired: Value =
        serde_json::from_str(&env.run_ok(&["assets", "verify", "fixture-addresses", "--json"]))
            .unwrap();
    assert_eq!(repaired["ok"], true);
    assert_eq!(repaired["failed"], 0);
}

#[test]
fn assets_pull_unknown_pack_or_revision_emits_pack_error_ndjson() {
    let server = start_fixture_server();
    let (catalogue, _, _, _, _) = fixture_catalogue(&server);
    let env = TestEnv::new(&catalogue);

    for (spec, expected_code) in [
        ("does-not-exist", "unknown_pack"),
        ("fixture-embed@9999-99", "unknown_revision"),
    ] {
        let out = env.cmd(&["assets", "pull", spec, "--json"]);
        assert!(!out.status.success(), "expected failure for {spec}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<Value> = stdout
            .lines()
            .map(|l| serde_json::from_str(l).expect("valid NDJSON error line"))
            .collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["event"], "pack_error");
        assert_eq!(lines[0]["code"], expected_code);
    }

    // Updating an uninstalled pack emits `not_installed` error and exits non-zero.
    let upd_out = env.cmd(&["assets", "update", "fixture-addresses", "--json"]);
    assert!(!upd_out.status.success());
    let upd_lines: Vec<Value> = String::from_utf8_lossy(&upd_out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid NDJSON error line"))
        .collect();
    assert_eq!(upd_lines.len(), 1);
    assert_eq!(upd_lines[0]["event"], "pack_error");
    assert_eq!(upd_lines[0]["code"], "not_installed");
}

#[test]
fn assets_human_output_renders_all_subcommands_cleanly() {
    let server = start_fixture_server();
    let (catalogue, _, _, _, _) = fixture_catalogue(&server);
    let env = TestEnv::new(&catalogue);

    // Seed a stale staging dir from a dead PID to verify `arc assets list` cleans it up.
    let stale_staging = env
        .assets_dir
        .join("staging")
        .join("fixture-embed-999999-1");
    std::fs::create_dir_all(&stale_staging).unwrap();
    std::fs::write(stale_staging.join("partial.bin"), b"partial").unwrap();

    let list_before = env.run_ok(&["assets", "list"]);
    assert!(list_before.contains("Operator packs"));
    assert!(list_before.contains("Cached datasets"));
    assert!(list_before.contains("Runtime artefacts"));
    assert!(list_before.contains("Fixture Embeddings"));
    assert!(list_before.contains("download"));
    assert!(list_before.contains("latest 2026-02"));
    assert!(
        !stale_staging.exists(),
        "dead-PID staging dir must be cleaned by arc assets"
    );

    let pull_out = env.run_ok(&["assets", "pull", "fixture-addresses@2026-01"]);
    assert!(pull_out.contains("Downloading fixture-addresses"));
    assert!(pull_out.contains("Installed fixture-addresses"));

    let list_outdated = env.run_ok(&["assets", "list"]);
    assert!(list_outdated.contains("rev 2026-01 -> 2026-02"));

    let update_out = env.run_ok(&["assets", "update", "fixture-addresses"]);
    assert!(update_out.contains("Installed fixture-addresses"));

    let list_current = env.run_ok(&["assets", "list"]);
    assert!(list_current.contains("rev 2026-02"));
    assert!(!list_current.contains("rev 2026-01 ->"));

    let update_noop = env.run_ok(&["assets", "update", "--all"]);
    assert!(update_noop.contains("up to date"));

    let inspect_out = env.run_ok(&["assets", "inspect", "fixture-addresses"]);
    assert!(inspect_out.contains("Fixture Addresses"));
    assert!(inspect_out.contains("Test rolling address reference pack"));
    assert!(inspect_out.contains("Operators: address.parse"));
    assert!(inspect_out.contains("Licence: Apache-2.0"));

    let verify_out = env.run_ok(&["assets", "verify"]);
    assert!(verify_out.contains("Verified fixture-addresses"));

    let clear_out = env.run_ok(&["assets", "clear", "--category", "cached-datasets"]);
    assert!(clear_out.contains("Cleared cached-datasets"));

    let remove_out = env.run_ok(&["assets", "remove", "fixture-addresses"]);
    assert!(remove_out.contains("Removed fixture-addresses"));
    let remove_again = env.run_ok(&["assets", "remove", "fixture-addresses"]);
    assert!(remove_again.contains("Nothing installed to remove"));

    let verify_empty = env.run_ok(&["assets", "verify"]);
    assert!(verify_empty.contains("No installed packs to verify"));

    // Verify helper Path is used cleanly without warnings.
    assert!(Path::new(&env.assets_dir).exists());
}

#[test]
fn assets_update_all_continues_after_one_pack_fails() {
    // Serve v1 of both packs and v2 ONLY for fixture-addresses (v2 of fixture-embed returns 404).
    let server = LocalHttpServer::start(vec![
        (
            "/embed-v1.onnx".to_string(),
            b"model-weights-v1-payload-bytes".to_vec(),
        ),
        ("/addr-v1.bin".to_string(), b"address-table-v1".to_vec()),
        (
            "/addr-v2.bin".to_string(),
            b"address-table-v2-updated".to_vec(),
        ),
    ]);
    let (catalogue, _, _, _, _) = fixture_catalogue(&server);
    let env = TestEnv::new(&catalogue);

    env.run_ok(&["assets", "pull", "fixture-embed@2026-01", "--json"]);
    env.run_ok(&["assets", "pull", "fixture-addresses@2026-01", "--json"]);

    let out = env.cmd(&["assets", "update", "--all", "--json"]);
    assert!(
        !out.status.success(),
        "update --all must exit non-zero when a pack fails"
    );
    let events: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid NDJSON event"))
        .collect();
    assert!(
        events
            .iter()
            .any(|e| e["event"] == "pack_error" && e["pack_id"] == "fixture-embed"),
        "expected pack_error for fixture-embed in {events:?}"
    );
    assert!(
        events.iter().any(|e| e["event"] == "pack_complete"
            && e["pack_id"] == "fixture-addresses"
            && e["rev"] == "2026-02"),
        "expected fixture-addresses to still complete update in {events:?}"
    );

    let listed: Value = serde_json::from_str(&env.run_ok(&["assets", "list", "--json"])).unwrap();
    let addr = listed["operator_packs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "fixture-addresses")
        .unwrap();
    assert_eq!(addr["status"], "installed_current");
    assert_eq!(addr["active_rev"], "2026-02");
}
