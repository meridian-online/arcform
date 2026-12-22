//! `arc object`: read a published object from its URL, as a stranger holding only
//! that URL would, and check it.
//!
//! - `verify` downloads the object whole, measures its length and SHA-256 in one
//!   pass, and compares them with what a descriptor declares: a `datapackage.json`
//!   (a file or a URL) whose resource's `path` is the object's URL, or the lake's
//!   record of the publish that served it.
//! - `trace` downloads it the same way and names the Run that made it: the lake
//!   snapshot whose run uploaded these bytes, and that run's published run log.
//! - `descriptor` prints the descriptor stamped in the object's Parquet footer under
//!   `datapackage.json`, read with ranged requests rather than a download.
//!
//! These are auditors, so they read by a code path apart from the publish step's.
//! The download here is its own: a ureq agent that follows no redirect, insists on
//! a `Content-Length` and refuses a body that stops short of it, and hashes the bytes
//! as they arrive. Every verb asks for the object through it first, so an object not
//! served is a finding and a redirect at its address is reported the same way in
//! each. The reads after that are not held to the no-redirect rule: the footer is
//! read through httpfs, which may still follow a redirect, and the catalogue and run
//! logs are other addresses, read by the lake reader, which follows redirects. The publish step hashes the local file it uploads and never reads
//! the served copy back; `arc lake descriptor` reads only the served copy's length,
//! so a copy rewritten to other bytes of the same length is caught here and not
//! there. What the lake recorded is read with `arc lake descriptor`'s reader of the
//! catalogue and run logs, which is itself a reader and writes nothing.
//!
//! A disagreement exits 1 ([`Error::ObjectCheckFailed`]); a check that could not be
//! made (an unreachable address, a descriptor that does not parse, a lake that
//! cannot be read) exits 2 ([`Error::ObjectCheckFault`]), so a status alone tells a
//! finding from a fault.

use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::lake::descriptor::{Lake, Served, read_lake};

/// A finding about the object: exits 1.
fn finding(msg: impl Into<String>) -> Error {
    Error::ObjectCheckFailed(msg.into())
}

/// A check that could not be made: exits 2.
fn fault(msg: impl Into<String>) -> Error {
    Error::ObjectCheckFault(msg.into())
}

fn is_url(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://")
}

/// The length and SHA-256 of one pass over the bytes served.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Measured {
    pub bytes: u64,
    /// Lowercase hex, no prefix.
    pub sha256: String,
}

impl Measured {
    fn describe(&self) -> String {
        format!("{} bytes, sha256:{}", self.bytes, self.sha256)
    }
}

/// An agent of its own, apart from the object store's, that follows no redirect: an
/// object that has moved is reported with where it points, so what is checked is
/// always the address given.
fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .user_agent(&crate::user_agent::naming_caller(concat!(
            "arc/",
            env!("CARGO_PKG_VERSION")
        )))
        .redirects(0)
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(120))
        .build()
}

/// The response to a GET of `url`, refusing anything but a 200.
fn get(url: &str) -> Result<ureq::Response> {
    request(url, None)
}

/// The response to a GET of `url`, for `range` (`bytes=…`) when given: a 200, or a
/// 206 to a ranged request. A 404 is a finding, since the object is not served; a
/// redirect, any other status, or no answer is a fault.
fn request(url: &str, range: Option<&str>) -> Result<ureq::Response> {
    if !is_url(url) {
        return Err(fault(format!("{url} is not an http(s) address")));
    }
    let mut req = agent().get(url);
    if let Some(range) = range {
        req = req.set("Range", range);
    }
    let resp = match req.call() {
        Ok(resp) => resp,
        Err(ureq::Error::Status(404, _)) => {
            return Err(finding(format!("{url} serves nothing: HTTP 404")));
        }
        // An empty object has no first byte to send, so a ranged request for it is
        // answered 416 with a `Content-Range` of `bytes */0`: it is served, and empty.
        Err(ureq::Error::Status(416, resp))
            if range.is_some()
                && resp
                    .header("content-range")
                    .is_some_and(|r| r.trim().ends_with("/0")) =>
        {
            return Ok(resp);
        }
        Err(ureq::Error::Status(code, _)) => {
            return Err(fault(format!("{url} answered HTTP {code}")));
        }
        Err(ureq::Error::Transport(t)) => {
            return Err(fault(format!(
                "{url} could not be reached ({:?})",
                t.kind()
            )));
        }
    };
    match resp.status() {
        200 => Ok(resp),
        206 if range.is_some() => Ok(resp),
        code @ 300..=399 => Err(fault(format!(
            "{url} answered HTTP {code}, a redirect to {}; check that address instead, \
             since arc follows no redirect when it checks an object",
            resp.header("location")
                .unwrap_or("an address it did not give")
        ))),
        code => Err(fault(format!("{url} answered HTTP {code}"))),
    }
}

/// Download the object at `url` and measure it. A body that stops short of its
/// announced `Content-Length`, or a response that announces none, is refused rather
/// than measured: a truncated download would look like a smaller object.
pub(crate) fn measure(url: &str) -> Result<Measured> {
    fetch(url, &mut std::io::sink())
}

/// Download the object at `url` into the file `dest`, measuring it on the way, as
/// [`measure`] does. The file is written whole or the download is refused.
pub(crate) fn download(url: &str, dest: &Path) -> Result<Measured> {
    let file = std::fs::File::create(dest)
        .map_err(|e| fault(format!("{} could not be written: {e}", dest.display())))?;
    let mut sink = std::io::BufWriter::new(file);
    let measured = fetch(url, &mut sink)?;
    sink.flush()
        .map_err(|e| fault(format!("{} could not be written: {e}", dest.display())))?;
    Ok(measured)
}

/// GET `url`, writing its body to `sink` and measuring it.
fn fetch(url: &str, sink: &mut impl Write) -> Result<Measured> {
    let resp = get(url)?;
    let announced: u64 = resp
        .header("content-length")
        .and_then(|n| n.trim().parse().ok())
        .ok_or_else(|| {
            fault(format!(
                "{url} announced no Content-Length, so a complete download cannot be told \
                 from a truncated one"
            ))
        })?;
    let mut reader = resp.into_reader();
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(fault(format!(
                    "{url} stopped after {total} of an announced {announced} bytes: {e}"
                )));
            }
        };
        hasher.update(&buf[..n]);
        sink.write_all(&buf[..n])
            .map_err(|e| fault(format!("{url} could not be kept: {e}")))?;
        total += n as u64;
    }
    if total != announced {
        return Err(fault(format!(
            "{url} delivered {total} bytes of an announced {announced}"
        )));
    }
    Ok(Measured {
        bytes: total,
        sha256: format!("{:x}", hasher.finalize()),
    })
}

/// The JSON document at `source`, a file or an http(s) address.
fn read_json(source: &str) -> Result<Value> {
    let bytes = if is_url(source) {
        let mut bytes = Vec::new();
        // A descriptor that is not served is a check that cannot be made, not a
        // finding about the object.
        get(source)
            .map_err(|e| fault(e.to_string()))?
            .into_reader()
            .read_to_end(&mut bytes)
            .map_err(|e| fault(format!("{source} could not be read: {e}")))?;
        bytes
    } else {
        std::fs::read(Path::new(source))
            .map_err(|e| fault(format!("{source} could not be read: {e}")))?
    };
    serde_json::from_slice(&bytes).map_err(|e| fault(format!("{source} is not JSON: {e}")))
}

fn open_lake(catalog: &str) -> Result<Lake> {
    read_lake(catalog).map_err(|e| fault(e.to_string()))
}

/// Where `verify` reads what the object should be.
pub(crate) enum Declared<'a> {
    /// A `datapackage.json`, a file or a URL.
    Descriptor(&'a str),
    /// A lake's catalogue, a file or a URL.
    Catalog(&'a str),
}

/// What the declaration says of the object: its length and SHA-256, and a phrase
/// naming where that was read.
fn declared(url: &str, from: &Declared) -> Result<(Measured, String)> {
    match from {
        Declared::Descriptor(source) => {
            let doc = read_json(source)?;
            let resource = doc
                .get("resources")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|r| r.get("path").and_then(Value::as_str) == Some(url))
                .ok_or_else(|| {
                    fault(format!(
                        "{source} declares no resource whose `path` is {url}"
                    ))
                })?;
            let name = resource
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("its resource");
            let bytes = resource.get("bytes").and_then(Value::as_u64);
            let hash = resource.get("hash").and_then(Value::as_str);
            let (Some(bytes), Some(hash)) = (bytes, hash) else {
                return Err(finding(format!(
                    "{source} declares no `bytes` and `hash` for {name} at {url}, so there \
                     is nothing to hold the object to"
                )));
            };
            let sha256 = hash.strip_prefix("sha256:").ok_or_else(|| {
                fault(format!(
                    "{source} gives {name} the hash `{hash}`; arc checks a `sha256:` hash \
                     and no other"
                ))
            })?;
            Ok((
                Measured {
                    bytes,
                    sha256: sha256.to_ascii_lowercase(),
                },
                format!("{source} ({name})"),
            ))
        }
        Declared::Catalog(catalog) => match open_lake(catalog)?.served(url) {
            Ok(Served::Published { table, publication }) => Ok((
                Measured {
                    bytes: publication.bytes,
                    sha256: publication.sha256,
                },
                format!(
                    "the lake's publish of {table} (snapshot {})",
                    publication.snapshot
                ),
            )),
            Ok(Served::NoTable) => Err(finding(format!(
                "no table in the lake at {catalog} has its readable copy at {url}"
            ))),
            Ok(Served::Unaccounted { why }) => Err(finding(why)),
            Err(e) => Err(fault(e.to_string())),
        },
    }
}

/// `arc object verify`: download the object at `url` and hold its length and SHA-256
/// to what `from` declares.
pub(crate) fn verify(url: &str, from: &Declared, out: &mut impl Write) -> Result<()> {
    // The object's first byte before anything else, so one that is not served is the
    // same finding whatever declares it; the declaration before the whole download,
    // so a bad one is refused without fetching a large object.
    request(url, Some("bytes=0-0"))?;
    let (expected, source) = declared(url, from)?;
    let served = measure(url)?;
    let mut differ = Vec::new();
    if served.bytes != expected.bytes {
        differ.push(format!(
            "bytes: {source} declares {}; {url} serves {}",
            expected.bytes, served.bytes
        ));
    }
    if served.sha256 != expected.sha256 {
        differ.push(format!(
            "hash: {source} declares sha256:{}; {url} serves sha256:{}",
            expected.sha256, served.sha256
        ));
    }
    if !differ.is_empty() {
        return Err(finding(format!(
            "{url} is not the object declared\n  {}",
            differ.join("\n  ")
        )));
    }
    writeln!(
        out,
        "verify: {url} serves {}, as {source} declares",
        served.describe()
    )?;
    Ok(())
}

/// `arc object trace`: download the object at `url` and name the Run that made it,
/// from the lake whose catalogue is `catalog`.
pub(crate) fn trace(url: &str, catalog: &str, out: &mut impl Write) -> Result<()> {
    request(url, Some("bytes=0-0"))?;
    let lake = open_lake(catalog)?;
    let (table, publication) = match lake.served(url) {
        Ok(Served::Published { table, publication }) => (table, publication),
        Ok(Served::NoTable) => {
            return Err(finding(format!(
                "no Run in the lake at {catalog} made {url}: no table's readable copy is at \
                 that address"
            )));
        }
        Ok(Served::Unaccounted { why }) => return Err(finding(why)),
        Err(e) => return Err(fault(e.to_string())),
    };
    let served = measure(url)?;
    if served.sha256 != publication.sha256 || served.bytes != publication.bytes {
        return Err(finding(format!(
            "{url} serves {}, but the run that published {table} in snapshot {} uploaded \
             {} bytes, sha256:{}: the copy was replaced after its last publish, by no Run \
             of this lake",
            served.describe(),
            publication.snapshot,
            publication.bytes,
            publication.sha256
        )));
    }
    let record = lake
        .record(&publication.record)
        .map_err(|e| fault(e.to_string()))?
        .ok_or_else(|| {
            finding(format!(
                "snapshot {} published {url}, but the run log it names, {}, is not served, \
                 so nothing says which Run made it",
                publication.snapshot, publication.record
            ))
        })?;
    let run = record.get("run").unwrap_or(&Value::Null);
    let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
    let run_id = text(run, "run_id")
        .or_else(|| text(&record, "run_id"))
        .ok_or_else(|| {
            finding(format!(
                "the run log {} names no run id",
                publication.record
            ))
        })?;
    let or_none = |v: Option<String>| v.unwrap_or_else(|| "not recorded".to_string());
    let protocol = run.get("protocol").unwrap_or(&Value::Null);
    let engine = run.get("engine").unwrap_or(&Value::Null);
    let engines: Vec<String> = ["arc", "duckdb"]
        .iter()
        .filter_map(|k| text(engine, k).map(|v| format!("{k} {v}")))
        .collect();
    writeln!(out, "trace: {url} serves {}", served.describe())?;
    writeln!(
        out,
        "trace: the readable copy of {table}, published in snapshot {} at {}",
        publication.snapshot, publication.created
    )?;
    writeln!(
        out,
        "trace: Run {run_id} made it; its run log is {}",
        publication.record
    )?;
    let rows = [
        ("protocol", text(protocol, "name")),
        ("manifest_sha256", text(protocol, "manifest_sha256")),
        ("reference", text(protocol, "reference")),
        ("git_commit", text(&protocol["git"], "commit")),
        (
            "git_dirty",
            protocol["git"]["dirty"].as_bool().map(|d| d.to_string()),
        ),
        ("engine", (!engines.is_empty()).then(|| engines.join(", "))),
        ("target", text(run, "target")),
        ("started_at", text(run, "started_at")),
        ("finished_at", text(run, "finished_at")),
        ("outcome", text(run, "outcome")),
    ];
    for (key, value) in rows {
        writeln!(out, "  {key:<16} {}", or_none(value))?;
    }
    Ok(())
}

/// `arc object descriptor`: print the descriptor stamped in the Parquet footer of the
/// object at `target`, an http(s) address or a file. Only the footer is read, with
/// ranged requests.
pub(crate) fn descriptor(target: &str, out: &mut impl Write) -> Result<()> {
    let key = crate::operator::DESCRIPTOR_KEY;
    let conn = crate::scratch_duckdb::open_in_memory()
        .map_err(|e| fault(format!("open duckdb to read {target}: {e}")))?;
    if is_url(target) {
        // Its first byte by this module's own request first: an object not served is
        // a finding and a redirect is reported, as for `verify` and `trace`, rather
        // than left to httpfs, which follows redirects.
        request(target, Some("bytes=0-0"))?;
        conn.execute_batch("INSTALL httpfs; LOAD httpfs;")
            .map_err(|e| fault(format!("load httpfs to read {target}: {e}")))?;
    } else if !Path::new(target).is_file() {
        return Err(fault(format!(
            "{target} is neither an http(s) address nor a file"
        )));
    }
    let mut stmt = conn
        .prepare("SELECT decode(value) FROM parquet_kv_metadata(?) WHERE decode(key) = ?")
        .map_err(|e| fault(format!("read the footer of {target}: {e}")))?;
    let rows: Vec<String> = stmt
        .query_map([target, key], |r| r.get::<_, String>(0))
        .and_then(|rows| rows.collect())
        .map_err(|e| fault(format!("read the footer of {target}: {e}")))?;
    let text = match rows.as_slice() {
        [] => {
            return Err(finding(format!(
                "{target} carries no descriptor: its footer has no `{key}` entry"
            )));
        }
        [one] => one,
        many => {
            return Err(finding(format!(
                "{target} carries {} `{key}` entries in its footer, so which describes it \
                 is not said",
                many.len()
            )));
        }
    };
    serde_json::from_str::<Value>(text)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| {
            finding(format!(
                "{target}'s footer `{key}` entry is not a JSON object"
            ))
        })?;
    out.write_all(text.as_bytes())?;
    if !text.ends_with('\n') {
        out.write_all(b"\n")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::lake::descriptor::fixture::FixtureLake;

    const FIPS: &[u8] = b"fips parquet bytes, version one";

    fn hex(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    /// A lake holding `census.fips`, published by run `run-1` with its readable copy
    /// at `census/fips.parquet`, and its run log carrying a `run` block as `arc run`
    /// writes one.
    fn lake(dir: &Path) -> FixtureLake {
        lake_with_git(dir, None)
    }

    /// As [`lake`], its run log's `protocol` carrying `git` when given.
    fn lake_with_git(dir: &Path, git: Option<Value>) -> FixtureLake {
        let lake = FixtureLake::new(dir);
        let url = lake.server.url("census/fips.parquet");
        lake.store(
            "census.fips",
            &json!({
                "name": "fips",
                "resources": [{"name": "fips", "format": "parquet", "path": url}],
            }),
        );
        lake.run(
            "run-1",
            "2026-11-14 10:30:03",
            &["census.fips"],
            &[("census/fips.parquet", FIPS)],
            &[],
        );
        let path = dir.join("runs/run-1.json");
        let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let mut protocol = json!({"name": "fips", "manifest_sha256": "abc123", "dir": "."});
        if let Some(git) = git {
            protocol["git"] = git;
        }
        record["run"] = json!({
            "run_id": "run-1",
            "protocol": protocol,
            "engine": {"arc": "0.2.0", "duckdb": "v2.0.1"},
            "target": "prod",
            "started_at": "2026-11-14T10:30:01Z",
            "finished_at": "2026-11-14T10:30:04Z",
            "outcome": "success",
        });
        std::fs::write(&path, record.to_string()).unwrap();
        lake
    }

    fn run_verify(url: &str, from: &Declared) -> (Result<()>, String) {
        let mut out = Vec::new();
        let result = verify(url, from, &mut out);
        (result, String::from_utf8(out).unwrap())
    }

    fn run_trace(url: &str, catalog: &str) -> (Result<()>, String) {
        let mut out = Vec::new();
        let result = trace(url, catalog, &mut out);
        (result, String::from_utf8(out).unwrap())
    }

    fn found(result: Result<()>) -> String {
        match result {
            Err(e @ Error::ObjectCheckFailed(_)) => {
                assert_eq!(e.exit_code(), 1);
                e.to_string()
            }
            other => panic!("expected a finding, got {other:?}"),
        }
    }

    fn faulted(result: Result<()>) -> String {
        match result {
            Err(e @ Error::ObjectCheckFault(_)) => {
                assert_eq!(e.exit_code(), 2);
                e.to_string()
            }
            other => panic!("expected a fault, got {other:?}"),
        }
    }

    #[test]
    fn verify_holds_a_served_object_to_the_lakes_publish() {
        let dir = TempDir::new().unwrap();
        let lake = lake(dir.path());
        let url = lake.server.url("census/fips.parquet");
        let (result, out) = run_verify(&url, &Declared::Catalog(&lake.catalog_url()));
        result.unwrap();
        assert!(
            out.contains(&format!(
                "serves {} bytes, sha256:{}",
                FIPS.len(),
                hex(FIPS)
            )),
            "{out}"
        );
        assert!(out.contains("census.fips"), "{out}");
    }

    /// The break test the lake's own descriptor read cannot pass: the copy rewritten to
    /// other bytes of the same length, which only a download and hash catches.
    #[test]
    fn verify_finds_a_copy_corrupted_to_the_same_length() {
        let dir = TempDir::new().unwrap();
        let lake = lake(dir.path());
        let mut corrupt = FIPS.to_vec();
        corrupt[3] ^= 0x01;
        std::fs::write(dir.path().join("census/fips.parquet"), &corrupt).unwrap();
        // The lake's descriptor still reads: it checks the length alone.
        crate::lake::descriptor::descriptors(&lake.catalog_url(), Some("census.fips")).unwrap();
        let url = lake.server.url("census/fips.parquet");
        let msg = found(run_verify(&url, &Declared::Catalog(&lake.catalog_url())).0);
        assert!(
            msg.contains(&format!("declares sha256:{}", hex(FIPS))),
            "{msg}"
        );
        assert!(
            msg.contains(&format!("serves sha256:{}", hex(&corrupt))),
            "{msg}"
        );
        assert!(!msg.contains("bytes:"), "the length agrees: {msg}");
    }

    #[test]
    fn verify_finds_a_copy_whose_length_no_publish_accounts_for() {
        let dir = TempDir::new().unwrap();
        let lake = lake(dir.path());
        std::fs::write(dir.path().join("census/fips.parquet"), b"short").unwrap();
        let url = lake.server.url("census/fips.parquet");
        let msg = found(run_verify(&url, &Declared::Catalog(&lake.catalog_url())).0);
        assert!(msg.contains("the copy has changed since"), "{msg}");
    }

    #[test]
    fn verify_holds_an_object_to_a_descriptor_file_or_url() {
        let dir = TempDir::new().unwrap();
        let lake = lake(dir.path());
        let url = lake.server.url("census/fips.parquet");
        let package = |bytes: usize, hash: &str| {
            json!({"resources": [
                {"name": "other", "path": "https://example.invalid/other.parquet"},
                {"name": "fips", "path": url, "bytes": bytes, "hash": hash},
            ]})
        };
        let file = dir.path().join("datapackage.json");
        std::fs::write(
            &file,
            package(FIPS.len(), &format!("sha256:{}", hex(FIPS))).to_string(),
        )
        .unwrap();
        let (result, out) = run_verify(&url, &Declared::Descriptor(file.to_str().unwrap()));
        result.unwrap();
        assert!(out.contains("(fips)"), "{out}");
        // Served beside the object, the same descriptor is read from its URL.
        let served = lake.server.url("datapackage.json");
        run_verify(&url, &Declared::Descriptor(&served)).0.unwrap();

        std::fs::write(&file, package(FIPS.len() + 1, "sha256:00").to_string()).unwrap();
        let msg = found(run_verify(&url, &Declared::Descriptor(file.to_str().unwrap())).0);
        assert!(
            msg.contains(&format!("declares {}; ", FIPS.len() + 1)),
            "{msg}"
        );
        assert!(msg.contains("declares sha256:00;"), "{msg}");
    }

    #[test]
    fn verify_refuses_a_descriptor_that_cannot_hold_the_object() {
        let dir = TempDir::new().unwrap();
        let lake = lake(dir.path());
        let url = lake.server.url("census/fips.parquet");
        let file = dir.path().join("dp.json");
        let path = file.to_str().unwrap();

        std::fs::write(
            &file,
            json!({"resources": [{"name": "fips", "path": url}]}).to_string(),
        )
        .unwrap();
        let msg = found(run_verify(&url, &Declared::Descriptor(path)).0);
        assert!(msg.contains("declares no `bytes` and `hash`"), "{msg}");

        std::fs::write(
            &file,
            json!({"resources": [{"name": "x", "path": "elsewhere"}]}).to_string(),
        )
        .unwrap();
        let msg = faulted(run_verify(&url, &Declared::Descriptor(path)).0);
        assert!(msg.contains("no resource whose `path` is"), "{msg}");

        std::fs::write(
            &file,
            json!({"resources": [{"name": "fips", "path": url, "bytes": 1, "hash": "abcd"}]})
                .to_string(),
        )
        .unwrap();
        let msg = faulted(run_verify(&url, &Declared::Descriptor(path)).0);
        assert!(msg.contains("`sha256:` hash and no other"), "{msg}");

        std::fs::write(&file, "not json").unwrap();
        faulted(run_verify(&url, &Declared::Descriptor(path)).0);
    }

    #[test]
    fn trace_names_the_run_that_made_a_served_object() {
        let dir = TempDir::new().unwrap();
        let lake = lake(dir.path());
        let url = lake.server.url("census/fips.parquet");
        let (result, out) = run_trace(&url, &lake.catalog_url());
        result.unwrap();
        let record = lake.server.url("runs/run-1.json");
        for want in [
            format!("trace: Run run-1 made it; its run log is {record}"),
            "the readable copy of census.fips, published in snapshot".to_string(),
            "at 2026-11-14T10:30:03Z".to_string(),
            "protocol         fips".to_string(),
            "manifest_sha256  abc123".to_string(),
            "engine           arc 0.2.0, duckdb v2.0.1".to_string(),
            "target           prod".to_string(),
            "outcome          success".to_string(),
            "reference        not recorded".to_string(),
            "git_commit       not recorded".to_string(),
            "git_dirty        not recorded".to_string(),
        ] {
            assert!(out.contains(&want), "missing {want:?} in\n{out}");
        }
    }

    #[test]
    fn trace_names_the_published_version_a_run_record_carries() {
        let dir = TempDir::new().unwrap();
        let lake = lake(dir.path());
        let path = dir.path().join("runs/run-1.json");
        let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let reference = "census/fips@0123456789abcdef0123456789abcdef01234567";
        record["run"]["protocol"]["reference"] = json!(reference);
        std::fs::write(&path, record.to_string()).unwrap();
        let url = lake.server.url("census/fips.parquet");
        let (result, out) = run_trace(&url, &lake.catalog_url());
        result.unwrap();
        let want = format!("reference        {reference}");
        assert!(out.contains(&want), "missing {want:?} in\n{out}");
    }

    #[test]
    fn trace_names_the_git_commit_a_run_record_carries() {
        let dir = TempDir::new().unwrap();
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let lake = lake_with_git(dir.path(), Some(json!({"commit": commit, "dirty": true})));
        let url = lake.server.url("census/fips.parquet");
        let (result, out) = run_trace(&url, &lake.catalog_url());
        result.unwrap();
        for want in [
            format!("git_commit       {commit}"),
            "git_dirty        true".to_string(),
        ] {
            assert!(out.contains(&want), "missing {want:?} in\n{out}");
        }
    }

    /// The break test: an object served from the lake's address that no table's copy
    /// is at, so no Run of this lake made it.
    #[test]
    fn trace_refuses_a_url_no_run_made() {
        let dir = TempDir::new().unwrap();
        let lake = lake(dir.path());
        std::fs::write(dir.path().join("census/by_hand.parquet"), FIPS).unwrap();
        let url = lake.server.url("census/by_hand.parquet");
        let msg = found(run_trace(&url, &lake.catalog_url()).0);
        assert!(msg.contains("no Run in the lake"), "{msg}");
        assert!(
            msg.contains("no table's readable copy is at that address"),
            "{msg}"
        );
    }

    /// A table the lake stores whose copy no snapshot's run uploaded: a URL no Run made,
    /// though a descriptor names it.
    #[test]
    fn trace_refuses_a_copy_no_publish_uploaded() {
        let dir = TempDir::new().unwrap();
        let lake = lake(dir.path());
        let url = lake.server.url("census/states.parquet");
        lake.store(
            "census.states",
            &json!({"name": "states", "resources": [{"name": "states", "path": url}]}),
        );
        std::fs::write(dir.path().join("census/states.parquet"), FIPS).unwrap();
        let msg = found(run_trace(&url, &lake.catalog_url()).0);
        assert!(
            msg.contains("no catalogue snapshot publishes this table"),
            "{msg}"
        );
        let msg = found(run_verify(&url, &Declared::Catalog(&lake.catalog_url())).0);
        assert!(
            msg.contains("no catalogue snapshot publishes this table"),
            "{msg}"
        );
    }

    #[test]
    fn trace_refuses_a_copy_replaced_after_its_publish() {
        let dir = TempDir::new().unwrap();
        let lake = lake(dir.path());
        let mut replaced = FIPS.to_vec();
        replaced[0] = b'F';
        std::fs::write(dir.path().join("census/fips.parquet"), &replaced).unwrap();
        let url = lake.server.url("census/fips.parquet");
        let msg = found(run_trace(&url, &lake.catalog_url()).0);
        assert!(msg.contains("replaced after its last publish"), "{msg}");
        assert!(msg.contains(&hex(&replaced)), "{msg}");
    }

    #[test]
    fn trace_refuses_when_the_publishing_run_log_is_not_served() {
        let dir = TempDir::new().unwrap();
        let lake = FixtureLake::new(dir.path());
        let url = lake.server.url("census/fips.parquet");
        lake.store(
            "census.fips",
            &json!({"name": "fips", "resources": [{"name": "fips", "path": url}]}),
        );
        // The snapshot landed and its copy was uploaded, then the run failed and its
        // run log was never served.
        lake.failed_run(
            "run-2",
            "2026-11-15 09:00:00",
            &["census.fips"],
            &[("census/fips.parquet", FIPS)],
            true,
        );
        std::fs::remove_file(dir.path().join("runs/run-2.json")).unwrap();
        let msg = found(run_trace(&url, &lake.catalog_url()).0);
        assert!(msg.contains("is not served"), "{msg}");
    }

    #[test]
    fn a_lake_that_cannot_be_read_is_a_fault_not_a_finding() {
        let dir = TempDir::new().unwrap();
        let lake = lake(dir.path());
        let url = lake.server.url("census/fips.parquet");
        let missing = lake.server.url("catalog/none.ducklake");
        faulted(run_trace(&url, &missing).0);
        faulted(run_verify(&url, &Declared::Catalog(&missing)).0);
    }

    /// Write a Parquet at `path` with `metadata` in its footer, as `parquet_export` does.
    fn parquet(path: &Path, metadata: &[(&str, &str)]) {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let kv = metadata
            .iter()
            .map(|(k, v)| {
                format!(
                    "{}: {}",
                    crate::operator::sql_string_literal(k),
                    crate::operator::sql_string_literal(v)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let options = if kv.is_empty() {
            "FORMAT parquet".to_string()
        } else {
            format!("FORMAT parquet, KV_METADATA {{{kv}}}")
        };
        conn.execute_batch(&format!(
            "COPY (SELECT 1 AS code) TO {} ({options});",
            crate::operator::sql_string_literal(&path.display().to_string())
        ))
        .unwrap();
    }

    #[test]
    fn descriptor_prints_what_a_served_footer_carries() {
        let dir = TempDir::new().unwrap();
        let server = crate::lake::test_server::TestServer::serve(dir.path());
        let text = "{\n  \"name\": \"fips\",\n  \"title\": \"Côte\"\n}\n";
        parquet(
            &dir.path().join("fips.parquet"),
            &[("datapackage.json", text), ("other", "x")],
        );
        let mut out = Vec::new();
        descriptor(&server.url("fips.parquet"), &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), text);
        // A file reads the same.
        let mut out = Vec::new();
        descriptor(dir.path().join("fips.parquet").to_str().unwrap(), &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), text);
    }

    /// The break test: a footer without its descriptor.
    #[test]
    fn descriptor_finds_a_footer_without_its_descriptor() {
        let dir = TempDir::new().unwrap();
        let server = crate::lake::test_server::TestServer::serve(dir.path());
        parquet(&dir.path().join("bare.parquet"), &[("other", "x")]);
        let mut out = Vec::new();
        let msg = found(descriptor(&server.url("bare.parquet"), &mut out));
        assert!(msg.contains("carries no descriptor"), "{msg}");
        assert!(out.is_empty());

        parquet(
            &dir.path().join("broken.parquet"),
            &[("datapackage.json", "[1, 2")],
        );
        let msg = found(descriptor(&server.url("broken.parquet"), &mut out));
        assert!(msg.contains("not a JSON object"), "{msg}");
    }

    #[test]
    fn descriptor_of_what_is_not_parquet_is_a_fault() {
        let dir = TempDir::new().unwrap();
        let server = crate::lake::test_server::TestServer::serve(dir.path());
        std::fs::write(dir.path().join("x.parquet"), b"not parquet at all").unwrap();
        faulted(descriptor(&server.url("x.parquet"), &mut Vec::new()));
        faulted(descriptor(
            dir.path().join("nope").to_str().unwrap(),
            &mut Vec::new(),
        ));
    }

    /// Answer every request on a fresh port with `response`, verbatim, then close.
    fn answer_with(response: &'static [u8]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                    line.clear();
                }
                let mut stream = stream;
                let _ = stream.write_all(response);
            }
        });
        format!("http://127.0.0.1:{port}/object.parquet")
    }

    #[test]
    fn a_download_cut_short_is_refused_not_measured() {
        let url =
            answer_with(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nhalf");
        let msg = faulted(measure(&url).map(drop));
        assert!(msg.contains("of an announced 10"), "{msg}");
    }

    #[test]
    fn a_response_with_no_length_is_refused() {
        let url = answer_with(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nwhole body");
        let msg = faulted(measure(&url).map(drop));
        assert!(msg.contains("no Content-Length"), "{msg}");
    }

    #[test]
    fn a_redirect_is_reported_not_followed() {
        let url = answer_with(
            b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let msg = faulted(measure(&url).map(drop));
        assert!(
            msg.contains("a redirect to http://127.0.0.1:9/elsewhere"),
            "{msg}"
        );
    }

    /// A deleted object is the same finding from every verb, whatever it is held to.
    #[test]
    fn a_deleted_object_is_a_finding_from_every_verb() {
        let dir = TempDir::new().unwrap();
        let lake = lake(dir.path());
        std::fs::remove_file(dir.path().join("census/fips.parquet")).unwrap();
        let url = lake.server.url("census/fips.parquet");
        let catalog = lake.catalog_url();
        let file = dir.path().join("dp.json");
        std::fs::write(
            &file,
            json!({"resources": [{"name": "fips", "path": url, "bytes": 1, "hash": "sha256:00"}]})
                .to_string(),
        )
        .unwrap();
        for msg in [
            found(run_verify(&url, &Declared::Catalog(&catalog)).0),
            found(run_verify(&url, &Declared::Descriptor(file.to_str().unwrap())).0),
            found(run_trace(&url, &catalog).0),
            found(descriptor(&url, &mut Vec::new())),
        ] {
            assert!(msg.contains("HTTP 404"), "{msg}");
        }
    }

    #[test]
    fn descriptor_reports_a_redirect_rather_than_following_it() {
        let url = answer_with(
            b"HTTP/1.1 301 Moved Permanently\r\nLocation: http://127.0.0.1:9/x.parquet\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let msg = faulted(descriptor(&url, &mut Vec::new()));
        assert!(
            msg.contains("a redirect to http://127.0.0.1:9/x.parquet"),
            "{msg}"
        );
    }

    /// An empty object answers the first-byte probe 416, and is measured, not refused.
    #[test]
    fn an_empty_object_is_measured_not_refused() {
        let url = answer_with(
            b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        request(&url, Some("bytes=0-0")).unwrap();
        let other = answer_with(
            b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */9\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        faulted(request(&other, Some("bytes=0-0")).map(drop));
        let empty =
            answer_with(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let measured = measure(&empty).unwrap();
        assert_eq!(measured.bytes, 0);
        assert_eq!(measured.sha256, hex(b""));
    }

    #[test]
    fn an_object_not_served_is_a_finding() {
        let dir = TempDir::new().unwrap();
        let server = crate::lake::test_server::TestServer::serve(dir.path());
        let msg = found(measure(&server.url("gone.parquet")).map(drop));
        assert!(msg.contains("HTTP 404"), "{msg}");
    }
}
