//! Integration tests for the local asset packs `arc run` needs: `--preflight-assets`,
//! the auto-download threshold, `--offline` / `--no-download-assets`, `--verify-assets`,
//! pack staleness, and `steps[i].packs` in the run record.
//!
//! Drives the compiled `arc` binary with the debug-only `pack_probe` operator (enabled by
//! `ARCFORM_TEST_PACK_PROBE=1`), a JSON catalogue named by `ARCFORM_ASSETS_CATALOGUE`, and a
//! local `TcpListener` HTTP server: no external network. `pack_probe` exists only in a
//! debug build, so a release test run skips this file.
#![cfg(debug_assertions)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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

/// A local HTTP server serving static byte routes, counting the requests it answers.
struct LocalHttpServer {
    base_url: String,
    requests: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LocalHttpServer {
    fn start(routes: Vec<(String, Vec<u8>)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(AtomicUsize::new(0));
        let (stop_flag, counter) = (Arc::clone(&stop), Arc::clone(&requests));
        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        counter.fetch_add(1, Ordering::SeqCst);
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
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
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

/// One file-backed pack revision served by the fixture server.
struct Rev {
    rev: &'static str,
    route: &'static str,
    bytes: Vec<u8>,
}

impl Rev {
    fn new(rev: &'static str, route: &'static str, bytes: Vec<u8>) -> Self {
        Self { rev, route, bytes }
    }

    fn pack_sha(&self, file: &str) -> String {
        compute_pack_sha256(&[(file, &sha256_hex(&self.bytes))])
    }
}

/// A catalogue entry: `(id, policy, data file name, revisions newest first)`.
fn pack_json(server: &LocalHttpServer, id: &str, policy: &str, file: &str, revs: &[&Rev]) -> Value {
    let revisions: Vec<Value> = revs
        .iter()
        .map(|r| {
            json!({
                "rev": r.rev,
                "released_at": "2026-01-01",
                "source": { "Files": [{
                    "rel_path": file,
                    "url": server.url(r.route),
                    "sha256": sha256_hex(&r.bytes),
                    "download_bytes": r.bytes.len(),
                }]},
                "pack_sha256": r.pack_sha(file),
                "licence": "MIT",
                "attribution_url": "https://example.invalid/pack",
            })
        })
        .collect();
    json!({
        "id": id,
        "name": format!("Fixture {id}"),
        "description": "Test pack",
        "operators": ["pack_probe"],
        "policy": policy,
        "revisions": revisions,
    })
}

/// An isolated home, asset store, working-database folder and Protocol directory.
struct TestEnv {
    root: tempfile::TempDir,
    proto: PathBuf,
    assets_dir: PathBuf,
    catalogue_path: PathBuf,
}

impl TestEnv {
    fn new(catalogue: &Value, manifest: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let proto = root.path().join("proto");
        std::fs::create_dir_all(proto.join("models")).unwrap();
        std::fs::create_dir_all(root.path().join("home")).unwrap();
        std::fs::write(proto.join("arcform.yaml"), manifest).unwrap();
        let env = Self {
            assets_dir: root.path().join("assets"),
            catalogue_path: root.path().join("catalogue.json"),
            proto,
            root,
        };
        env.set_catalogue(catalogue);
        env
    }

    fn set_catalogue(&self, catalogue: &Value) {
        std::fs::write(
            &self.catalogue_path,
            serde_json::to_vec_pretty(catalogue).unwrap(),
        )
        .unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
        cmd.args(args)
            .current_dir(&self.proto)
            .env("HOME", self.root.path().join("home"))
            .env("ARCFORM_ASSETS_DIR", &self.assets_dir)
            .env("ARCFORM_ASSETS_CATALOGUE", &self.catalogue_path)
            .env("ARCFORM_DB_DIR", self.root.path().join("db"))
            .env("ARCFORM_FETCH_CACHE", "off")
            .env("ARCFORM_TEST_PACK_PROBE", "1")
            .env_remove("ARCFORM_OFFLINE")
            .env_remove("ARCFORM_AUTO_DOWNLOAD_MAX_BYTES");
        cmd
    }

    fn cmd(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("spawn arc")
    }

    fn ok(&self, args: &[&str]) -> Output {
        let out = self.cmd(args);
        assert!(
            out.status.success(),
            "arc {} failed ({:?}):\nstdout:\n{}\nstderr:\n{}",
            args.join(" "),
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn pack_data_dir(&self, id: &str, pack_sha: &str) -> PathBuf {
        self.assets_dir
            .join("packs")
            .join(id)
            .join(pack_sha)
            .join("data")
    }

    /// The newest run record (`build/.arcform/runs/<run_id>.json`).
    fn newest_record(&self) -> Value {
        let runs = self.proto.join("build/.arcform/runs");
        let mut records: Vec<PathBuf> = std::fs::read_dir(&runs)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        records.sort();
        let newest = records.last().expect("a run record");
        serde_json::from_slice(&std::fs::read(newest).unwrap()).unwrap()
    }
}

/// Standard output with any terminal colour codes taken out.
fn stdout(out: &Output) -> String {
    let raw = String::from_utf8_lossy(&out.stdout);
    let mut plain = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            plain.push(c);
        }
    }
    plain
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn edit(path: &Path, from: &str, to: &str) {
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains(from), "{from:?} not in {}", path.display());
    std::fs::write(path, text.replace(from, to)).unwrap();
}

fn probe_manifest(packs: &str, pins: &str) -> String {
    format!(
        "name: packs\nengine: duckdb\n{pins}steps:\n  - name: probe\n    op: pack_probe@1\n    with:\n      packs: [{packs}]\n      out: build/probe.tsv\n"
    )
}

#[test]
fn run_preflight_assets_json_classifies_satisfied_auto_download_confirm_required_and_unknown_pins()
{
    let small = Rev::new("2026-01", "/small.bin", vec![b's'; 512]);
    let big = Rev::new("2026-01", "/big.bin", vec![b'b'; 2048]);
    let have = Rev::new("2026-01", "/have.bin", b"already-here".to_vec());
    let pinned = Rev::new("2026-01", "/pinned.bin", b"weights".to_vec());
    let server = LocalHttpServer::start(
        [&small, &big, &have, &pinned]
            .iter()
            .map(|r| (r.route.to_string(), r.bytes.clone()))
            .collect(),
    );
    let catalogue = json!([
        pack_json(&server, "small", "rolling", "a.bin", &[&small]),
        pack_json(&server, "big", "rolling", "a.bin", &[&big]),
        pack_json(&server, "have", "rolling", "a.bin", &[&have]),
        pack_json(&server, "weights", "pinned", "a.bin", &[&pinned]),
    ]);
    let unknown_sha = "f".repeat(64);
    let manifest = probe_manifest(
        "small, big, have, weights",
        &format!("packs:\n  weights:\n    rev: \"2099-01\"\n    sha256: \"{unknown_sha}\"\n"),
    );
    let env = TestEnv::new(&catalogue, &manifest);
    env.ok(&["assets", "pull", "have", "--json"]);
    let before = server.requests();

    let out = env
        .command(&["run", "--preflight-assets", "--json"])
        .env("ARCFORM_AUTO_DOWNLOAD_MAX_BYTES", "1024")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let report: Value = serde_json::from_slice(&out.stdout).expect("preflight JSON");

    let ids = |key: &str| -> Vec<String> {
        report[key]
            .as_array()
            .unwrap_or_else(|| panic!("{key} in {report}"))
            .iter()
            .map(|p| p["pack_id"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(report["threshold_bytes"], 1024);
    assert_eq!(ids("satisfied"), vec!["have"]);
    assert_eq!(ids("auto_download"), vec!["small"]);
    assert_eq!(ids("confirm_required"), vec!["big"]);
    assert_eq!(ids("unknown_pins"), vec!["weights"]);
    assert_eq!(report["unknown_pins"][0]["rev"], "2099-01");
    assert_eq!(report["auto_download"][0]["download_bytes"], 512);
    assert_eq!(report["confirm_required"][0]["download_bytes"], 2048);
    assert_eq!(report["auto_download"][0]["steps"], json!(["probe"]));
    assert!(report["free_bytes"].as_u64().is_some());
    assert_eq!(
        report["assets_root"].as_str().unwrap(),
        env.assets_dir.to_str().unwrap()
    );

    // Nothing was fetched and nothing ran.
    assert_eq!(
        server.requests(),
        before,
        "preflight must not touch the network"
    );
    assert!(!env.proto.join("build/probe.tsv").exists());
    assert!(!env.proto.join("build/.arcform/runs").exists());
    assert!(!env.assets_dir.join("packs/small").exists());

    // The human report names each pack.
    let human = stdout(&env.ok(&["run", "--preflight-assets"]));
    assert!(human.contains("small"), "{human}");
    assert!(human.contains("does not know"), "{human}");

    // A run refuses an unknown pin before downloading anything.
    let refused = env.cmd(&["run"]);
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("2099-01"), "{}", stderr(&refused));
    assert_eq!(server.requests(), before);
}

#[test]
fn run_auto_downloads_below_threshold_and_records_packs_in_b5_1_contract() {
    let addr = Rev::new("2026-01", "/addr.bin", b"address-table".to_vec());
    let server = LocalHttpServer::start(vec![(addr.route.to_string(), addr.bytes.clone())]);
    let catalogue = json!([pack_json(
        &server,
        "addr",
        "rolling",
        "addresses.bin",
        &[&addr]
    )]);
    let env = TestEnv::new(&catalogue, &probe_manifest("addr", ""));

    let out = env.ok(&["run"]);
    assert!(stderr(&out).contains("Installed addr"), "{}", stderr(&out));

    // The operator was handed the verified `data/` directory of the installed revision.
    let pack_sha = addr.pack_sha("addresses.bin");
    let probe = std::fs::read_to_string(env.proto.join("build/probe.tsv")).unwrap();
    let row: Vec<&str> = probe.lines().nth(1).unwrap().split('\t').collect();
    assert_eq!(row[0], "addr");
    assert_eq!(row[1], "2026-01");
    assert_eq!(row[2], pack_sha);
    assert_eq!(
        Path::new(row[3]),
        env.pack_data_dir("addr", &pack_sha).as_path()
    );
    assert_eq!(row[4], "1");

    let record = env.newest_record();
    assert_eq!(record["contract_version"], "b5/1");
    let step = &record["steps"][0];
    assert_eq!(step["name"], "probe");
    assert_eq!(
        step["packs"],
        json!([{
            "pack_id": "addr",
            "revision": "2026-01",
            "pack_sha256": pack_sha,
            "policy": "rolling",
        }])
    );

    // A second run skips the step, and its record carries no packs for it.
    let again = env.ok(&["run"]);
    assert!(
        stdout(&again).contains("Skipped probe (hash_clean)"),
        "{}",
        stdout(&again)
    );
    let record = env.newest_record();
    assert!(record["steps"][0].get("packs").is_none(), "{record}");
}

#[test]
fn run_non_interactive_auto_downloads_above_threshold_unless_no_download_or_offline() {
    let addr = Rev::new("2026-01", "/addr.bin", vec![b'a'; 64]);
    let server = LocalHttpServer::start(vec![(addr.route.to_string(), addr.bytes.clone())]);
    let catalogue = json!([pack_json(
        &server,
        "addr",
        "rolling",
        "addresses.bin",
        &[&addr]
    )]);
    let env = TestEnv::new(&catalogue, &probe_manifest("addr", ""));

    // Refused three ways, each naming the pack and the command that installs it.
    for (args, offline_env) in [
        (vec!["run", "--no-download-assets"], false),
        (vec!["run", "--offline"], false),
        (vec!["run"], true),
    ] {
        let mut cmd = env.command(&args);
        cmd.env("ARCFORM_AUTO_DOWNLOAD_MAX_BYTES", "16");
        if offline_env {
            cmd.env("ARCFORM_OFFLINE", "1");
        }
        let out = cmd.output().unwrap();
        assert!(!out.status.success(), "{args:?} must refuse");
        let err = stderr(&out);
        assert!(err.contains("addr"), "{err}");
        assert!(err.contains("arc assets pull addr"), "{err}");
        assert_eq!(server.requests(), 0, "{args:?} touched the network");
        assert!(!env.proto.join("build/probe.tsv").exists());
    }

    // A threshold that is not a number is named as the variable it is, not the manifest.
    let bad = env
        .command(&["run", "--preflight-assets"])
        .env("ARCFORM_AUTO_DOWNLOAD_MAX_BYTES", "100MB")
        .output()
        .unwrap();
    assert!(!bad.status.success());
    let err = stderr(&bad);
    assert!(
        err.contains("ARCFORM_AUTO_DOWNLOAD_MAX_BYTES is '100MB'"),
        "{err}"
    );
    assert!(!err.contains("manifest"), "{err}");

    // With stdin not a terminal, a pack at or above the threshold downloads with a notice.
    let out = env
        .command(&["run"])
        .env("ARCFORM_AUTO_DOWNLOAD_MAX_BYTES", "16")
        .stdin(std::process::Stdio::piped())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("note: downloading"), "{err}");
    assert!(err.contains("--no-download-assets"), "{err}");
    assert!(env.proto.join("build/probe.tsv").exists());
}

#[test]
fn removing_rolling_pack_keeps_clean_step_skipped_and_installing_new_revision_marks_stale() {
    let v1 = Rev::new("2026-01", "/addr-v1.bin", b"address-table-v1".to_vec());
    let v2 = Rev::new(
        "2026-02",
        "/addr-v2.bin",
        b"address-table-v2-updated".to_vec(),
    );
    let server = LocalHttpServer::start(vec![
        (v1.route.to_string(), v1.bytes.clone()),
        (v2.route.to_string(), v2.bytes.clone()),
    ]);
    let manifest = format!(
        "{}  - name: downstream\n    sql: models/downstream.sql\n",
        probe_manifest("addr", "")
    );
    let env = TestEnv::new(
        &json!([pack_json(
            &server,
            "addr",
            "rolling",
            "addresses.bin",
            &[&v1]
        )]),
        &manifest,
    );
    let sql = env.proto.join("models/downstream.sql");
    std::fs::write(
        &sql,
        "CREATE OR REPLACE TABLE downstream AS SELECT 1 AS v;\n",
    )
    .unwrap();

    // A clean run with rolling revision 1, downloaded on demand.
    env.ok(&["run"]);
    let v1_sha = v1.pack_sha("addresses.bin");
    assert!(env.pack_data_dir("addr", &v1_sha).is_dir());

    // Remove the pack, edit the downstream SQL, run offline: the probe stays skipped.
    env.ok(&["assets", "remove", "addr"]);
    assert!(!env.pack_data_dir("addr", &v1_sha).exists());
    edit(&sql, "SELECT 1", "SELECT 2");
    let out = env.ok(&["run", "--offline"]);
    let text = stdout(&out);
    assert!(text.contains("Skipped probe (hash_clean)"), "{text}");
    assert!(text.contains("Ran downstream"), "{text}");

    // Preflight agrees: the clean probe needs nothing, unless every step is forced.
    let report: Value =
        serde_json::from_slice(&env.ok(&["run", "--preflight-assets", "--json"]).stdout).unwrap();
    assert_eq!(report["auto_download"], json!([]), "{report}");
    let forced: Value = serde_json::from_slice(
        &env.ok(&["run", "--force", "--preflight-assets", "--json"])
            .stdout,
    )
    .unwrap();
    assert_eq!(forced["auto_download"][0]["pack_id"], "addr", "{forced}");
    assert_eq!(forced["auto_download"][0]["steps"], json!(["probe"]));

    // A newer rolling revision installed makes the probe stale, naming the update.
    env.set_catalogue(&json!([pack_json(
        &server,
        "addr",
        "rolling",
        "addresses.bin",
        &[&v2, &v1]
    )]));
    env.ok(&["assets", "pull", "addr", "--json"]);
    let out = env.ok(&["run", "--offline"]);
    let text = stdout(&out);
    assert!(
        text.contains("Ran probe") && text.contains("(stale: pack 'addr' updated)"),
        "{text}"
    );
    assert!(text.contains("Skipped downstream (hash_clean)"), "{text}");
    let probe = std::fs::read_to_string(env.proto.join("build/probe.tsv")).unwrap();
    assert!(probe.contains("2026-02"), "{probe}");

    // With the pack gone again, a change to the step's own config needs the pack.
    env.ok(&["assets", "remove", "addr"]);
    edit(
        &env.proto.join("arcform.yaml"),
        "      out: build/probe.tsv\n",
        "      out: build/probe.tsv\n      note: edited\n",
    );
    let report: Value =
        serde_json::from_slice(&env.ok(&["run", "--preflight-assets", "--json"]).stdout).unwrap();
    assert_eq!(report["auto_download"][0]["pack_id"], "addr", "{report}");
    assert_eq!(report["auto_download"][0]["rev"], "2026-02", "{report}");
    let refused = env.cmd(&["run", "--offline"]);
    assert!(!refused.status.success());
    assert!(
        stderr(&refused).contains("arc assets pull addr"),
        "{}",
        stderr(&refused)
    );
}

#[test]
fn run_verify_assets_catches_same_length_tampering() {
    let addr = Rev::new("2026-01", "/addr.bin", b"address-table".to_vec());
    let server = LocalHttpServer::start(vec![(addr.route.to_string(), addr.bytes.clone())]);
    let catalogue = json!([pack_json(
        &server,
        "addr",
        "rolling",
        "addresses.bin",
        &[&addr]
    )]);
    let env = TestEnv::new(&catalogue, &probe_manifest("addr", ""));
    env.ok(&["assets", "pull", "addr", "--json"]);

    let data_file = env
        .pack_data_dir("addr", &addr.pack_sha("addresses.bin"))
        .join("addresses.bin");
    let mut bytes = std::fs::read(&data_file).unwrap();
    bytes[0] ^= 0xff;
    std::fs::write(&data_file, &bytes).unwrap();

    let out = env.cmd(&["run", "--verify-assets"]);
    assert!(
        !out.status.success(),
        "a tampered pack must fail --verify-assets"
    );
    let err = stderr(&out);
    assert!(err.contains("addr"), "{err}");
    assert!(err.contains("arc assets pull --force addr"), "{err}");
    assert!(!env.proto.join("build/probe.tsv").exists());

    // The fast check on load sees the same length and lets the run through.
    env.ok(&["run"]);
}

#[test]
fn offline_refusal_for_a_pinned_pack_names_its_pinned_revision() {
    let new = Rev::new("2026-02", "/w2.bin", b"weights-v2".to_vec());
    let old = Rev::new("2026-01", "/w1.bin", b"weights-v1".to_vec());
    let server = LocalHttpServer::start(vec![
        (new.route.to_string(), new.bytes.clone()),
        (old.route.to_string(), old.bytes.clone()),
    ]);
    let catalogue = json!([pack_json(
        &server,
        "weights",
        "pinned",
        "w.bin",
        &[&new, &old]
    )]);
    let pin = format!(
        "packs:\n  weights:\n    rev: \"2026-01\"\n    sha256: \"{}\"\n",
        old.pack_sha("w.bin")
    );
    let env = TestEnv::new(&catalogue, &probe_manifest("weights", &pin));

    let refused = env.cmd(&["run", "--offline"]);
    assert!(!refused.status.success());
    let err = stderr(&refused);
    assert!(err.contains("`arc assets pull weights@2026-01`"), "{err}");

    // The command it names installs the pinned revision, and the run then loads it.
    env.ok(&["assets", "pull", "weights@2026-01", "--json"]);
    env.ok(&["run", "--offline"]);
    let probe = std::fs::read_to_string(env.proto.join("build/probe.tsv")).unwrap();
    assert!(probe.contains("\t2026-01\t"), "{probe}");
    let record = env.newest_record();
    assert_eq!(record["steps"][0]["packs"][0]["policy"], "pinned");
}

#[test]
fn a_corrupt_installed_pack_refuses_the_run_before_any_download() {
    let missing = Rev::new("2026-01", "/aaa.bin", b"first-pack".to_vec());
    let broken = Rev::new("2026-01", "/zzz.bin", b"second-pack".to_vec());
    let server = LocalHttpServer::start(vec![
        (missing.route.to_string(), missing.bytes.clone()),
        (broken.route.to_string(), broken.bytes.clone()),
    ]);
    let catalogue = json!([
        pack_json(&server, "aaa", "rolling", "a.bin", &[&missing]),
        pack_json(&server, "zzz", "rolling", "z.bin", &[&broken]),
    ]);
    let env = TestEnv::new(&catalogue, &probe_manifest("aaa, zzz", ""));
    env.ok(&["assets", "pull", "zzz", "--json"]);
    let data_file = env
        .pack_data_dir("zzz", &broken.pack_sha("z.bin"))
        .join("z.bin");
    std::fs::write(&data_file, b"short").unwrap();
    let before = server.requests();

    let out = env.cmd(&["run"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("arc assets pull --force zzz"), "{err}");
    assert_eq!(
        server.requests(),
        before,
        "nothing may download before the refusal"
    );
    assert!(!env.assets_dir.join("packs/aaa").exists());
}

#[test]
fn a_corrupt_pinned_pack_names_the_pinned_revision_to_repair() {
    let new = Rev::new("2026-02", "/w2.bin", b"weights-v2".to_vec());
    let old = Rev::new("2026-01", "/w1.bin", b"weights-v1".to_vec());
    let server = LocalHttpServer::start(vec![
        (new.route.to_string(), new.bytes.clone()),
        (old.route.to_string(), old.bytes.clone()),
    ]);
    let catalogue = json!([pack_json(
        &server,
        "weights",
        "pinned",
        "w.bin",
        &[&new, &old]
    )]);
    let pin = format!(
        "packs:\n  weights:\n    rev: \"2026-01\"\n    sha256: \"{}\"\n",
        old.pack_sha("w.bin")
    );
    let env = TestEnv::new(&catalogue, &probe_manifest("weights", &pin));
    env.ok(&["assets", "pull", "weights@2026-01", "--json"]);
    let data_file = env
        .pack_data_dir("weights", &old.pack_sha("w.bin"))
        .join("w.bin");
    std::fs::write(&data_file, b"short").unwrap();

    let refused = env.cmd(&["run"]);
    assert!(!refused.status.success());
    let err = stderr(&refused);
    assert!(
        err.contains("`arc assets pull --force weights@2026-01`"),
        "{err}"
    );

    let report: Value =
        serde_json::from_slice(&env.ok(&["run", "--preflight-assets", "--json"]).stdout).unwrap();
    assert_eq!(report["corrupt"][0]["pull"], "weights@2026-01", "{report}");
    let human = stdout(&env.ok(&["run", "--preflight-assets"]));
    assert!(
        human.contains("arc assets pull --force weights@2026-01"),
        "{human}"
    );

    // The command it names repairs the pinned revision, and the run then passes.
    env.ok(&["assets", "pull", "--force", "weights@2026-01", "--json"]);
    env.ok(&["run"]);
}

#[test]
fn preflight_assets_honours_param_overrides_for_downstream_pack_steps() {
    let rev = Rev::new("2026-01", "/p.bin", b"pack-bytes".to_vec());
    let server = LocalHttpServer::start(vec![(rev.route.to_string(), rev.bytes.clone())]);
    let catalogue = json!([pack_json(&server, "p1", "rolling", "p.bin", &[&rev])]);
    let manifest = "\
name: preflight_param
engine: duckdb
db: build/preflight_param.db
params:
  threshold:
    default: \"10\"
steps:
  - name: filter
    sql: models/filter.sql
  - name: probe
    op: pack_probe@1
    depends_on: [filtered]
    with:
      packs: [p1]
      out: build/probe.txt
";
    let env = TestEnv::new(&catalogue, manifest);
    std::fs::write(
        env.proto.join("models/filter.sql"),
        "CREATE OR REPLACE TABLE filtered AS SELECT CAST(getenv('ARC_PARAM_THRESHOLD') AS INTEGER) AS v;\n",
    )
    .unwrap();
    // Run once to settle both steps, then remove the rolling pack.
    env.ok(&["run"]);
    env.ok(&["assets", "remove", "p1"]);

    // With default threshold=10, filter is clean and probe stays skipped -> no packs needed.
    let same: Value = serde_json::from_slice(
        &env.ok(&[
            "run",
            "--preflight-assets",
            "--json",
            "--param",
            "threshold=10",
        ])
        .stdout,
    )
    .unwrap();
    assert_eq!(same["auto_download"].as_array().unwrap().len(), 0, "{same}");

    // With changed threshold=50, filter goes stale, propagating to probe -> p1 needed.
    let changed: Value = serde_json::from_slice(
        &env.ok(&[
            "run",
            "--preflight-assets",
            "--json",
            "--param",
            "threshold=50",
        ])
        .stdout,
    )
    .unwrap();
    assert_eq!(
        changed["auto_download"][0]["pack_id"], "p1",
        "changed --param must make downstream pack step stale in preflight: {changed}"
    );

    // A malformed --param is refused by --preflight-assets rather than silently dropped.
    let bad = env.cmd(&["run", "--preflight-assets", "--param", "missing_equals"]);
    assert!(
        !bad.status.success(),
        "malformed --param must fail --preflight-assets"
    );
    let err = stderr(&bad);
    assert!(
        err.contains("missing_equals") && err.contains("KEY=VALUE"),
        "{err}"
    );
}
