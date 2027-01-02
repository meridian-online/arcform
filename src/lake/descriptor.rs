//! A table's full Frictionless descriptor, read back out of a lake.
//!
//! `ducklake_write` stores each table's descriptor in the lake's `meta.descriptors`
//! without what every republish changes: the package's `created` and its resource's
//! `bytes` and `hash`. The lake holds all three elsewhere, at addresses anyone can
//! read with no credential:
//!
//! - each publish is a catalogue snapshot whose commit info names its run's record
//!   and every table of the run;
//! - the run log's publish report lists each object the run uploaded, by key with
//!   its sha256, and the keys whose bytes it found already published (`unchanged`);
//! - the readable copy itself, at the resource's `path`, states its own length.
//!
//! A snapshot names every table of its run, changed or not, so a table's publication
//! is the newest snapshot whose run uploaded its readable copy, found by walking back
//! past runs that list it unchanged and past snapshots that name no run log (a
//! local publish, which serves nothing live). `created` is that snapshot's commit
//! time, `hash` the sha256 its run uploaded, and `bytes` the served copy's length,
//! which must be the length that run uploaded.
//!
//! A publish that failed after its snapshot landed has no report in its record, and
//! perhaps no record at all, but its snapshot's commit info lists the copies it meant
//! to serve (`copies`). The newest such run whose intended copy has the served length
//! is the publication, unless the next reported upload back had the same sha256, in
//! which case the failed run changed nothing and that earlier publication stands. One
//! whose intended copy has another length did not land it and is passed over.
//!
//! Only the length is compared, since the copy is not downloaded: a copy rewritten to
//! other bytes of the same length is not caught. `arc lake descriptor` and
//! `lake_descriptor@1` join these back into the descriptor a reader downloads.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::rc::Rc;

use serde_json::{Map, Value};

use super::store::{
    ObjectStore, PublicHttpStore, StoreError, fetch_public_bytes, public_length_with_bypass,
};
use crate::error::{Error, Result};
use crate::operator::sql_string_literal;

fn failed(msg: impl std::fmt::Display) -> Error {
    Error::Io(std::io::Error::other(format!("lake descriptor: {msg}")))
}

fn is_url(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://")
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A readable copy a publish meant to serve, as its snapshot's commit info states it.
#[derive(Debug, Clone, PartialEq)]
struct Copy {
    url: String,
    bytes: u64,
    sha256: String,
}

/// One snapshot naming a table: its id, its commit time as ISO UTC to the second, the
/// address of the record of the run that committed it, if it names one, and the
/// readable copies it meant to serve.
#[derive(Debug, Clone)]
struct Write {
    snapshot: i64,
    published: String,
    record: Option<String>,
    copies: Vec<Copy>,
}

/// What a snapshot's commit info names.
#[derive(Debug, Default)]
struct Named {
    tables: Vec<String>,
    record: Option<String>,
    copies: Vec<Copy>,
}

/// What a lake says about its tables: each stored descriptor, and the snapshots that
/// name each table, newest first. Run logs are fetched as they are needed, once
/// each, since one run's record serves every table it published.
pub struct Lake {
    stored: BTreeMap<String, Value>,
    writes: BTreeMap<String, Vec<Write>>,
    records: RefCell<HashMap<String, Option<Rc<Value>>>>,
    bypass_edge: bool,
}

/// The tables a snapshot's commit info names, and the run log it names. Commit
/// info that is not the JSON `ducklake_write` writes names nothing.
fn commit_names(extra: &str) -> Named {
    let Ok(info) = serde_json::from_str::<Value>(extra) else {
        return Named::default();
    };
    let tables = info
        .get("tables")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| t.get("table").and_then(Value::as_str))
        // A table published without a schema is in `main`, and `meta.descriptors`
        // names it so.
        .map(|t| {
            if t.contains('.') {
                t.to_string()
            } else {
                format!("main.{t}")
            }
        })
        .collect();
    // A snapshot committed before the run record was called the run log names it
    // `run_record`.
    let record = info
        .get("run_log")
        .or_else(|| info.get("run_record"))
        .and_then(Value::as_str)
        .map(str::to_string);
    // A snapshot committed before `copies` was written names none.
    let copies = info
        .get("copies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| {
            Some(Copy {
                url: c.get("url")?.as_str()?.to_string(),
                bytes: c.get("bytes")?.as_u64()?,
                sha256: c
                    .get("sha256")?
                    .as_str()
                    .filter(|h| is_sha256(h))?
                    .to_string(),
            })
        })
        .collect();
    Named {
        tables,
        record,
        copies,
    }
}

/// Microseconds since the epoch as ISO UTC to the second, the form `ducklake_write`
/// gives a publish's time: fractions are dropped, not rounded.
pub(crate) fn iso_second(micros: i64) -> String {
    let at = std::time::UNIX_EPOCH
        + std::time::Duration::from_micros(u64::try_from(micros).unwrap_or_default());
    humantime::format_rfc3339_seconds(at).to_string()
}

/// The lake whose catalogue is `catalog`, a file or an http(s) URL, with or without
/// `ducklake:`: every row of its `meta.descriptors`, and every snapshot's commit info.
pub fn read_lake(catalog: &str) -> Result<Lake> {
    let catalog = catalog.strip_prefix("ducklake:").unwrap_or(catalog);
    if !is_url(catalog) && !Path::new(catalog).is_file() {
        return Err(failed(format!("the catalogue {catalog} does not exist")));
    }
    let db =
        |context: &'static str| move |e: duckdb::Error| failed(format!("{context} {catalog}: {e}"));
    let conn = crate::scratch_duckdb::open_in_memory().map_err(db("open duckdb for"))?;
    conn.execute_batch("INSTALL ducklake; LOAD ducklake; INSTALL httpfs; LOAD httpfs;")
        .map_err(db("load ducklake to read"))?;
    conn.execute_batch(&format!(
        "ATTACH {} AS lake (READ_ONLY);",
        sql_string_literal(&format!("ducklake:{catalog}"))
    ))
    .map_err(db("attach the catalogue"))?;
    let (lake, _) = read_lake_from_conn(&conn, catalog, false)?;
    Ok(lake)
}

/// Read `meta.descriptors` and snapshot commit info from a DuckDB connection that
/// already has the catalogue attached as `lake`, returning the [`Lake`] and the newest
/// snapshot's ISO UTC timestamp (if any snapshots exist).
pub(crate) fn read_lake_from_conn(
    conn: &duckdb::Connection,
    catalog: &str,
    bypass_edge: bool,
) -> Result<(Lake, Option<String>)> {
    let db =
        |context: &'static str| move |e: duckdb::Error| failed(format!("{context} {catalog}: {e}"));
    let mut stmt = conn
        .prepare("SELECT table_name, descriptor::VARCHAR FROM lake.meta.descriptors ORDER BY 1")
        .map_err(db("read meta.descriptors from"))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(db("read meta.descriptors from"))?;
    let mut stored = BTreeMap::new();
    for row in rows {
        let (table, text) = row.map_err(db("read meta.descriptors from"))?;
        let value = serde_json::from_str(&text)
            .map_err(|e| failed(format!("{table}: the stored descriptor is not JSON: {e}")))?;
        stored.insert(table, value);
    }

    let mut stmt = conn
        .prepare(
            "SELECT snapshot_id, epoch_us(snapshot_time), commit_extra_info \
             FROM ducklake_snapshots('lake') ORDER BY snapshot_id DESC",
        )
        .map_err(db("read the snapshots of"))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(db("read the snapshots of"))?;
    let mut writes: BTreeMap<String, Vec<Write>> = BTreeMap::new();
    let mut latest_micros: Option<i64> = None;
    for row in rows {
        let (snapshot, micros, extra) = row.map_err(db("read the snapshots of"))?;
        latest_micros = Some(latest_micros.map_or(micros, |prev| prev.max(micros)));
        let named = commit_names(extra.as_deref().unwrap_or_default());
        for table in named.tables {
            writes.entry(table).or_default().push(Write {
                snapshot,
                published: iso_second(micros),
                record: named.record.clone(),
                copies: named.copies.clone(),
            });
        }
    }
    let latest_time = latest_micros.map(iso_second);
    Ok((
        Lake {
            stored,
            writes,
            records: RefCell::default(),
            bypass_edge,
        },
        latest_time,
    ))
}

/// Maximum run log size read when fetching with cache bypass (64 MiB).
const MAX_RECORD_BYTES: usize = 64 * 1024 * 1024;

/// The JSON document at `url`, read over http(s) with no credential, or `None` when
/// there is none. When `bypass_edge` is true, appends a cache-busting parameter and
/// refuses redirects so reads reach origin and never poison an edge cache with a 404.
fn fetch_json(url: &str, bypass_edge: bool) -> Result<Option<Value>> {
    let bytes = if bypass_edge {
        match fetch_public_bytes(url, true, MAX_RECORD_BYTES) {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(at_least)) => {
                return Err(failed(format!(
                    "download {url}: response exceeds {MAX_RECORD_BYTES} bytes ({at_least})"
                )));
            }
            Err(StoreError::NotFound) => return Ok(None),
            Err(e) => return Err(failed(format!("download {url}: {e}"))),
        }
    } else {
        let (base, key) = url
            .rsplit_once('/')
            .filter(|(_, key)| !key.is_empty())
            .ok_or_else(|| failed(format!("{url} does not name a file")))?;
        let Some((bytes, _)) = PublicHttpStore::new(base)
            .get(key)
            .map_err(|e| failed(format!("download {url}: {e}")))?
        else {
            return Ok(None);
        };
        bytes
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| failed(format!("{url} is not JSON: {e}")))
}

/// What one run's publish reports say of the object at `url`.
enum Upload {
    Uploaded {
        bytes: u64,
        sha256: String,
    },
    Unchanged,
    /// No report of the run names it: the run published no copy there, or its
    /// publish failed after the snapshot landed and so left no report.
    Absent,
}

/// How the run whose record is `record` (fetched from `record_url`) treated the
/// object at `url`. Each publish report names the key its record was uploaded at, so
/// the record's address less that key is the lake's base, and `url` less the base is
/// the object's key.
fn upload_of(record: &Value, record_url: &str, url: &str) -> Result<Upload> {
    let reports = record
        .get("steps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|s| s.get("report"))
        .filter(|r| r.get("uploaded").is_some_and(Value::is_array));
    let keys = |report: &Value, field: &str| -> Vec<String> {
        report
            .get(field)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    };
    let mut verdict = Upload::Absent;
    for report in reports {
        // A run may hold several publish steps. One that committed nothing, or
        // published locally, queued no record and names none; one with another
        // `runs:` prefix names another record. Neither is this record's publish.
        // A run log written before it was called that names itself `run_record`.
        let Some(base) = report
            .get("run_log")
            .or_else(|| report.get("run_record"))
            .and_then(Value::as_str)
            .filter(|own| !own.is_empty())
            .and_then(|own| record_url.strip_suffix(own))
        else {
            continue;
        };
        let Some(key) = url.strip_prefix(base) else {
            continue;
        };
        let uploaded = report["uploaded"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|u| u.get("key").and_then(Value::as_str) == Some(key));
        if let Some(u) = uploaded {
            let bytes = u.get("bytes").and_then(Value::as_u64).ok_or_else(|| {
                failed(format!(
                    "the run log {record_url} gives no whole-number `bytes` for {key}"
                ))
            })?;
            let sha256 = u.get("sha256").and_then(Value::as_str).unwrap_or("");
            if !is_sha256(sha256) {
                return Err(failed(format!(
                    "the run log {record_url} gives {key} a `sha256` that is not 64 \
                     lowercase hex characters"
                )));
            }
            return Ok(Upload::Uploaded {
                bytes,
                sha256: sha256.to_string(),
            });
        }
        // A copy skipped because a newer snapshot changed its table was published, if
        // at all, by that newer snapshot's run, which the walk has already passed.
        if keys(report, "unchanged").iter().any(|k| k == key)
            || keys(report, "superseded").iter().any(|k| k == key)
        {
            verdict = Upload::Unchanged;
        }
    }
    Ok(verdict)
}

/// Where and when a table's readable copy was published.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Publication {
    /// The commit time of the snapshot that published it, ISO UTC to the second.
    pub created: String,
    pub bytes: u64,
    /// Lowercase hex, no prefix.
    pub sha256: String,
    /// The snapshot that published it.
    pub snapshot: i64,
    /// The address of the run log of the run that committed that snapshot.
    pub record: String,
}

/// What the lake says of the readable copy at an address.
pub(crate) enum Served {
    /// The publication that served it, and the table whose copy it is.
    Published {
        table: String,
        publication: Publication,
    },
    /// No stored descriptor names the address as its resource's `path`.
    NoTable,
    /// No publish of its table accounts for the copy served: the message says why.
    Unaccounted { why: String },
}

impl Lake {
    /// Every table the lake stores a descriptor for, by name, with that descriptor.
    pub fn stored(&self) -> &BTreeMap<String, Value> {
        &self.stored
    }

    /// The run log at `url`, or `None` when it was never uploaded.
    pub(crate) fn record(&self, url: &str) -> Result<Option<Rc<Value>>> {
        if let Some(r) = self.records.borrow().get(url) {
            return Ok(r.clone());
        }
        if !is_url(url) {
            return Err(failed(format!(
                "the run log {url} is not an http(s) address"
            )));
        }
        let record = fetch_json(url, self.bypass_edge)?.map(Rc::new);
        self.records
            .borrow_mut()
            .insert(url.to_string(), record.clone());
        Ok(record)
    }

    /// The publication of `table`'s readable copy at `url`.
    ///
    /// The run that uploaded the copy says so in its record's publish report. A run
    /// whose publish failed after its snapshot landed left no report, and perhaps no
    /// record, though its upload of the copy may have landed: its snapshot's commit
    /// info still names the copy it meant to serve. The newest such copy whose length
    /// is the served copy's is taken as served, unless the next run back that did
    /// report an upload uploaded the same bytes, in which case the failed run changed
    /// nothing and the earlier publication stands.
    ///
    /// The outer error is a lake that cannot be read; the inner one says no publish
    /// accounts for the copy (none of the table, none uploading this address, or none
    /// of the served length), which is a finding about the copy.
    pub(crate) fn publication(
        &self,
        table: &str,
        url: &str,
    ) -> Result<std::result::Result<Publication, String>> {
        self.publication_of(table, url, None)
    }

    /// [`Lake::publication`], with the served copy's length already measured when
    /// `measured` is given, so the copy is not asked for again.
    fn publication_of(
        &self,
        table: &str,
        url: &str,
        measured: Option<u64>,
    ) -> Result<std::result::Result<Publication, String>> {
        let Some(writes) = self.writes.get(table).filter(|w| !w.is_empty()) else {
            return Ok(Err(format!(
                "{table}: no catalogue snapshot publishes this table"
            )));
        };
        let mut served = measured;
        let mut length = || -> Result<u64> {
            if let Some(n) = served {
                return Ok(n);
            }
            let n = public_length_with_bypass(url, self.bypass_edge)
                .map_err(|e| failed(format!("{table}: read the length of {url}: {e}")))?
                .ok_or_else(|| failed(format!("{table}: {url} was not found")))?;
            served = Some(n);
            Ok(n)
        };
        let mut intended: Option<Publication> = None;
        let mut missing = Vec::new();
        for w in writes {
            // Only a live publish names a run log: a local one serves nothing at
            // the live address, so its snapshot says nothing about the copy there.
            let Some(record_url) = &w.record else {
                continue;
            };
            let upload = match self.record(record_url)? {
                Some(record) => upload_of(&record, record_url, url)?,
                None => {
                    missing.push(record_url.as_str());
                    Upload::Absent
                }
            };
            match upload {
                Upload::Unchanged => {}
                Upload::Absent => {
                    if intended.is_none()
                        && let Some(copy) = w.copies.iter().find(|c| c.url == url)
                        && copy.bytes == length()?
                    {
                        intended = Some(Publication {
                            created: w.published.clone(),
                            bytes: copy.bytes,
                            sha256: copy.sha256.clone(),
                            snapshot: w.snapshot,
                            record: record_url.clone(),
                        });
                    }
                }
                Upload::Uploaded { bytes, sha256 } => {
                    let this = Publication {
                        created: w.published.clone(),
                        bytes,
                        sha256,
                        snapshot: w.snapshot,
                        record: record_url.clone(),
                    };
                    if let Some(newer) = intended {
                        return Ok(Ok(if newer.sha256 == this.sha256 {
                            this
                        } else {
                            newer
                        }));
                    }
                    let served = length()?;
                    if served != bytes {
                        return Ok(Err(format!(
                            "{table}: {url} is {served} bytes, but snapshot {} uploaded \
                             {bytes}, and no later publish meant to serve a copy of that \
                             length: the copy has changed since",
                            w.snapshot
                        )));
                    }
                    return Ok(Ok(this));
                }
            }
        }
        if let Some(newer) = intended {
            return Ok(Ok(newer));
        }
        let unfound = match missing.as_slice() {
            [] => String::new(),
            [one] => format!(" (the run log {one} was not found)"),
            [first, rest @ ..] => format!(
                " ({} run logs were not found, {first} among them)",
                rest.len() + 1
            ),
        };
        Ok(Err(format!(
            "{table}: no snapshot naming this table uploaded {url}{unfound}"
        )))
    }

    /// What the lake says of the readable copy at `url`: the table whose stored
    /// resource's `path` it is, and the publication that served it.
    pub(crate) fn served(&self, url: &str) -> Result<Served> {
        self.served_of(url, None)
    }

    /// [`Lake::served`] for a copy whose length was measured from its own download, so
    /// the lake asks for nothing at `url`: a reader that read the copy past a cache
    /// gets an answer about the bytes it read.
    pub(crate) fn served_measured(&self, url: &str, bytes: u64) -> Result<Served> {
        self.served_of(url, Some(bytes))
    }

    fn served_of(&self, url: &str, measured: Option<u64>) -> Result<Served> {
        let table = self.stored.iter().find_map(|(table, descriptor)| {
            let resources = descriptor.get("resources").and_then(Value::as_array)?;
            resources
                .iter()
                .any(|r| r.get("path").and_then(Value::as_str) == Some(url))
                .then(|| table.clone())
        });
        let Some(table) = table else {
            return Ok(Served::NoTable);
        };
        Ok(match self.publication_of(&table, url, measured)? {
            Ok(publication) => Served::Published { table, publication },
            Err(why) => Served::Unaccounted { why },
        })
    }

    /// `table`'s stored descriptor with `created` from its publication's snapshot,
    /// and its sole resource's `bytes` and `hash` (`sha256:<hex>`) from the readable
    /// copy at the resource's `path`.
    pub fn full_descriptor(&self, table: &str) -> Result<Value> {
        self.completed(table, None)
    }

    /// [`Lake::full_descriptor`], from `publication` when the caller already holds the one
    /// that served the copy, so nothing is asked for at the copy's address.
    pub(crate) fn completed(
        &self,
        table: &str,
        publication: Option<&Publication>,
    ) -> Result<Value> {
        let stored = self.stored.get(table).ok_or_else(|| {
            failed(format!(
                "{table}: the lake's meta.descriptors has no row for this table"
            ))
        })?;
        let mut out = stored.clone();
        let resources = out
            .get_mut("resources")
            .and_then(Value::as_array_mut)
            .filter(|r| r.len() == 1)
            .ok_or_else(|| {
                let n = stored
                    .get("resources")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                failed(format!(
                    "{table}: the stored descriptor has {n} resources, not one"
                ))
            })?;
        let path = resources[0]
            .get("path")
            .and_then(Value::as_str)
            .filter(|p| is_url(p))
            .ok_or_else(|| {
                failed(format!(
                    "{table}: the stored resource's `path` is not the http(s) address of \
                     its readable copy"
                ))
            })?
            .to_string();
        let found = match publication {
            Some(known) => known.clone(),
            None => self.publication(table, &path)?.map_err(failed)?,
        };
        let resource = resources[0]
            .as_object_mut()
            .ok_or_else(|| failed(format!("{table}: the stored resource is not an object")))?;
        resource.insert("bytes".into(), found.bytes.into());
        resource.insert("hash".into(), format!("sha256:{}", found.sha256).into());
        out.as_object_mut()
            .ok_or_else(|| failed(format!("{table}: the stored descriptor is not an object")))?
            .insert("created".into(), found.created.into());
        Ok(out)
    }

    /// The full descriptor of every stored table, keyed by table name. Refuses rather
    /// than skipping a table the lake cannot complete, so a bundle is never partial.
    pub fn every_descriptor(&self) -> Result<BTreeMap<String, Value>> {
        self.stored
            .keys()
            .map(|t| Ok((t.clone(), self.full_descriptor(t)?)))
            .collect()
    }
}

/// The full descriptor of `table`, or of every table the lake stores one for when
/// `table` is `None`, keyed by table name.
pub fn descriptors(catalog: &str, table: Option<&str>) -> Result<BTreeMap<String, Value>> {
    let lake = read_lake(catalog)?;
    match table {
        Some(t) => Ok(BTreeMap::from([(t.to_string(), lake.full_descriptor(t)?)])),
        None => lake.every_descriptor(),
    }
}

/// `value` with every object's keys in sorted order.
fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), sorted(&m[k])))
                    .collect::<Map<_, _>>(),
            )
        }
        Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
        v => v.clone(),
    }
}

/// The one encoding every output uses: two-space indent, keys sorted, UTF-8 left
/// unescaped, a final newline.
pub fn encode(value: &Value) -> String {
    let mut text = serde_json::to_string_pretty(&sorted(value)).expect("a JSON value serialises");
    text.push('\n');
    text
}

/// A lake for tests, laid out as a live one is and served over http: its catalogue
/// at `catalog/open.ducklake`, each run's record at `runs/<id>.json` and each
/// readable copy at its key, all under one base address.
#[cfg(test)]
pub(crate) mod fixture {
    use std::path::{Path, PathBuf};

    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    use crate::lake::test_server::TestServer;

    pub(crate) struct FixtureLake {
        pub root: PathBuf,
        pub server: TestServer,
    }

    impl FixtureLake {
        /// An empty lake in `root`, with a `meta.descriptors` table and no publish.
        pub fn new(root: &Path) -> Self {
            std::fs::create_dir_all(root.join("catalog")).unwrap();
            let lake = FixtureLake {
                root: root.to_path_buf(),
                server: TestServer::serve(root),
            };
            lake.sql(
                "CREATE SCHEMA l.meta; \
                 CREATE TABLE l.meta.descriptors (table_name VARCHAR, descriptor JSON); \
                 CREATE TABLE l.meta.runs (n INTEGER);",
            );
            lake
        }

        /// The address every object of the lake sits under, ending in `/`.
        pub fn base(&self) -> String {
            self.server.url("")
        }

        pub fn catalog_url(&self) -> String {
            self.server.url("catalog/open.ducklake")
        }

        pub fn catalog_file(&self) -> PathBuf {
            self.root.join("catalog/open.ducklake")
        }

        pub fn sql(&self, sql: &str) {
            let conn = crate::scratch_duckdb::open_in_memory().unwrap();
            conn.execute_batch(&format!(
                "LOAD ducklake; ATTACH 'ducklake:{c}' AS l (DATA_PATH '{d}/data/'); {sql} DETACH l;",
                c = self.catalog_file().display(),
                d = self.root.display(),
            ))
            .unwrap();
        }

        /// Store `descriptor` as `table`'s row of `meta.descriptors`.
        pub fn store(&self, table: &str, descriptor: &Value) {
            let t = table.replace('\'', "''");
            let d = descriptor.to_string().replace('\'', "''");
            self.sql(&format!(
                "DELETE FROM l.meta.descriptors WHERE table_name = '{t}'; \
                 INSERT INTO l.meta.descriptors VALUES ('{t}', '{d}');"
            ));
        }

        /// Commit a snapshot at `at` (`YYYY-MM-DD HH:MM:SS` UTC) naming `tables` and
        /// the record `runs/<id>.json`, with each `(key, bytes)` of `copies` as a copy
        /// it means to serve, as `ducklake_write` writes its commit info.
        fn commit(&self, id: &str, at: &str, tables: &[&str], copies: &[(&str, &[u8])]) {
            let info = json!({
                "op": "ducklake_write",
                "run_id": id,
                "run_log": self.server.url(&format!("runs/{id}.json")),
                "tables": tables.iter().map(|t| json!({"table": t, "rows": 2})).collect::<Vec<_>>(),
                "copies": copies.iter().map(|(key, bytes)| json!({
                    "url": self.server.url(key),
                    "bytes": bytes.len(),
                    "sha256": format!("{:x}", Sha256::digest(bytes)),
                })).collect::<Vec<_>>(),
            });
            self.sql(&format!(
                "BEGIN; CALL l.set_commit_message('arcform', 'publish', extra_info => '{}'); \
                 INSERT INTO l.meta.runs VALUES (1); COMMIT; \
                 UPDATE __ducklake_metadata_l.ducklake_snapshot SET snapshot_time = \
                 TIMESTAMPTZ '{at}+00' WHERE snapshot_id = \
                 (SELECT max(snapshot_id) FROM __ducklake_metadata_l.ducklake_snapshot);",
                info.to_string().replace('\'', "''")
            ));
        }

        /// Put `bytes` at `key`, as an upload does.
        fn upload(&self, key: &str, bytes: &[u8]) {
            let path = self.root.join(key);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
        }

        fn write_record(&self, id: &str, record: &Value) {
            std::fs::create_dir_all(self.root.join("runs")).unwrap();
            std::fs::write(
                self.root.join(format!("runs/{id}.json")),
                record.to_string(),
            )
            .unwrap();
        }

        /// One run, `id`, committed at `at` naming `tables`, uploading each
        /// `(key, bytes)` of `uploaded` and listing `unchanged` keys as already
        /// published, with its record at `runs/<id>.json`.
        pub fn run(
            &self,
            id: &str,
            at: &str,
            tables: &[&str],
            uploaded: &[(&str, &[u8])],
            unchanged: &[&str],
        ) {
            self.commit(id, at, tables, uploaded);
            let mut objects = Vec::new();
            for (key, bytes) in uploaded {
                self.upload(key, bytes);
                objects.push(json!({
                    "key": key,
                    "bytes": bytes.len(),
                    "sha256": format!("{:x}", Sha256::digest(bytes)),
                }));
            }
            self.write_record(
                id,
                &json!({
                    "run_id": id,
                    "steps": [
                        {"name": "build", "report": null},
                        {"name": "publish", "report": {
                            "target": "live",
                            "committed": true,
                            "uploaded": objects,
                            "unchanged": unchanged,
                            "run_log": format!("runs/{id}.json"),
                        }},
                    ],
                }),
            );
        }

        /// A run whose snapshot landed naming `tables`, meaning to serve `copies`,
        /// and whose publish then failed: its record is uploaded with no report for
        /// the step. The copies were uploaded before the failure when `landed`.
        pub fn failed_run(
            &self,
            id: &str,
            at: &str,
            tables: &[&str],
            copies: &[(&str, &[u8])],
            landed: bool,
        ) {
            self.commit(id, at, tables, copies);
            if landed {
                for (key, bytes) in copies {
                    self.upload(key, bytes);
                }
            }
            self.write_record(
                id,
                &json!({"run_id": id, "steps": [{"name": "publish", "report": null}]}),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::FixtureLake;
    use super::*;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use tempfile::TempDir;

    fn sha(bytes: &[u8]) -> String {
        format!("sha256:{:x}", Sha256::digest(bytes))
    }

    fn stored(name: &str, path: &str) -> Value {
        json!({
            "name": name,
            "licenses": [{"name": "other-pd"}],
            "resources": [{
                "name": name,
                "format": "parquet",
                "path": path,
                "schema": {"fields": [{"name": "code", "type": "string", "description": "Côte"}]},
            }],
        })
    }

    /// A lake holding `census.fips` and `bls.soc_2018`, both published by one run.
    fn two_tables(dir: &Path) -> FixtureLake {
        let lake = FixtureLake::new(dir);
        let base = lake.base();
        lake.store(
            "census.fips",
            &stored("fips", &format!("{base}census/fips.parquet")),
        );
        lake.store(
            "bls.soc_2018",
            &stored("soc_2018", &format!("{base}bls/soc_2018.parquet")),
        );
        lake.run(
            "run-1",
            "2026-11-14 10:30:03.25",
            &["census.fips", "bls.soc_2018"],
            &[
                ("census/fips.parquet", b"fips v1"),
                ("bls/soc_2018.parquet", b"soc"),
            ],
            &[],
        );
        lake
    }

    #[test]
    fn a_table_gets_created_bytes_and_hash_from_its_publication() {
        let dir = TempDir::new().unwrap();
        let lake = two_tables(dir.path());
        let got = descriptors(&lake.catalog_url(), Some("census.fips")).unwrap();
        let mut want = stored("fips", &format!("{}census/fips.parquet", lake.base()));
        want["created"] = json!("2026-11-14T10:30:03Z");
        want["resources"][0]["bytes"] = json!(7);
        want["resources"][0]["hash"] = json!(sha(b"fips v1"));
        assert_eq!(got.keys().collect::<Vec<_>>(), ["census.fips"]);
        assert_eq!(got["census.fips"], want);
    }

    #[test]
    fn every_table_is_emitted_when_none_is_named() {
        let dir = TempDir::new().unwrap();
        let lake = two_tables(dir.path());
        // The catalogue file, prefixed, reads as its URL does.
        let got =
            descriptors(&format!("ducklake:{}", lake.catalog_file().display()), None).unwrap();
        assert_eq!(
            got.keys().collect::<Vec<_>>(),
            ["bls.soc_2018", "census.fips"]
        );
        assert_eq!(got["bls.soc_2018"]["resources"][0]["bytes"], json!(3));
        assert_eq!(
            got["bls.soc_2018"]["resources"][0]["hash"],
            json!(sha(b"soc"))
        );
    }

    #[test]
    fn a_table_republished_with_new_bytes_takes_the_newer_publication() {
        let dir = TempDir::new().unwrap();
        let lake = two_tables(dir.path());
        lake.run(
            "run-2",
            "2026-11-20 08:00:00",
            &["census.fips"],
            &[("census/fips.parquet", b"fips version two")],
            &[],
        );
        let d = &descriptors(&lake.catalog_url(), Some("census.fips")).unwrap()["census.fips"];
        assert_eq!(d["created"], json!("2026-11-20T08:00:00Z"));
        assert_eq!(d["resources"][0]["bytes"], json!(16));
        assert_eq!(d["resources"][0]["hash"], json!(sha(b"fips version two")));
    }

    #[test]
    fn an_unchanged_rerun_keeps_the_publication_that_uploaded_the_copy() {
        let dir = TempDir::new().unwrap();
        let lake = two_tables(dir.path());
        // A run that rewrote only soc_2018 still names fips in its snapshot, and lists
        // fips' copy unchanged.
        lake.run(
            "run-2",
            "2026-11-20 08:00:00",
            &["census.fips", "bls.soc_2018"],
            &[("bls/soc_2018.parquet", b"soc v2")],
            &["census/fips.parquet"],
        );
        let got = descriptors(&lake.catalog_url(), None).unwrap();
        assert_eq!(got["census.fips"]["created"], json!("2026-11-14T10:30:03Z"));
        assert_eq!(
            got["census.fips"]["resources"][0]["hash"],
            json!(sha(b"fips v1"))
        );
        assert_eq!(
            got["bls.soc_2018"]["created"],
            json!("2026-11-20T08:00:00Z")
        );
        assert_eq!(
            got["bls.soc_2018"]["resources"][0]["hash"],
            json!(sha(b"soc v2"))
        );
    }

    fn refusal(lake: &FixtureLake, table: Option<&str>) -> String {
        descriptors(&lake.catalog_url(), table)
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn a_copy_whose_length_changed_after_its_publish_is_refused() {
        let dir = TempDir::new().unwrap();
        let lake = two_tables(dir.path());
        std::fs::write(dir.path().join("census/fips.parquet"), b"rewritten").unwrap();
        let err = refusal(&lake, Some("census.fips"));
        assert!(
            err.contains("9 bytes") && err.contains("uploaded 7"),
            "{err}"
        );
    }

    #[test]
    fn a_table_no_run_uploaded_is_refused() {
        let dir = TempDir::new().unwrap();
        let lake = two_tables(dir.path());
        let base = lake.base();
        // Stored, but no snapshot names it.
        lake.store(
            "census.new",
            &stored("new", &format!("{base}census/new.parquet")),
        );
        let err = refusal(&lake, Some("census.new"));
        assert!(err.contains("no catalogue snapshot"), "{err}");
        // `all` refuses rather than skipping it.
        assert!(refusal(&lake, None).contains("census.new"));

        // Named only by runs that list it unchanged, or upload nothing there.
        lake.run(
            "run-2",
            "2026-11-20 08:00:00",
            &["census.new"],
            &[],
            &["census/new.parquet"],
        );
        lake.run("run-3", "2026-11-21 08:00:00", &["census.new"], &[], &[]);
        let err = refusal(&lake, Some("census.new"));
        assert!(
            err.contains("no snapshot naming this table uploaded"),
            "{err}"
        );
    }

    #[test]
    fn a_publish_that_failed_before_its_upload_landed_is_passed_over() {
        let dir = TempDir::new().unwrap();
        let lake = two_tables(dir.path());
        // The snapshot names fips, but the upload failed: the copy is still run-1's.
        lake.failed_run(
            "run-2",
            "2026-11-20 08:00:00",
            &["census.fips"],
            &[("census/fips.parquet", b"fips version two")],
            false,
        );
        let d = &descriptors(&lake.catalog_url(), Some("census.fips")).unwrap()["census.fips"];
        assert_eq!(d["created"], json!("2026-11-14T10:30:03Z"));
        assert_eq!(d["resources"][0]["hash"], json!(sha(b"fips v1")));

        // A record that was never uploaded says no more than a failed one.
        lake.run("run-3", "2026-11-21 08:00:00", &["census.fips"], &[], &[]);
        std::fs::remove_file(dir.path().join("runs/run-3.json")).unwrap();
        let d = &descriptors(&lake.catalog_url(), Some("census.fips")).unwrap()["census.fips"];
        assert_eq!(d["created"], json!("2026-11-14T10:30:03Z"));

        // The next publish that does upload the copy is the table's publication.
        lake.run(
            "run-4",
            "2026-11-22 08:00:00",
            &["census.fips"],
            &[("census/fips.parquet", b"fips v4")],
            &[],
        );
        let d = &descriptors(&lake.catalog_url(), Some("census.fips")).unwrap()["census.fips"];
        assert_eq!(d["created"], json!("2026-11-22T08:00:00Z"));
        assert_eq!(d["resources"][0]["hash"], json!(sha(b"fips v4")));
    }

    #[test]
    fn a_publish_that_failed_after_its_upload_landed_is_the_publication() {
        let dir = TempDir::new().unwrap();
        let lake = two_tables(dir.path());
        // fips' copy landed, then the publish failed (on another copy, or later):
        // its record has no report, and an unchanged re-run commits nothing more.
        lake.failed_run(
            "run-2",
            "2026-11-20 08:00:00",
            &["census.fips", "bls.soc_2018"],
            &[("census/fips.parquet", b"fips version two")],
            true,
        );
        let got = descriptors(&lake.catalog_url(), None).unwrap();
        let d = &got["census.fips"];
        assert_eq!(d["created"], json!("2026-11-20T08:00:00Z"));
        assert_eq!(d["resources"][0]["bytes"], json!(16));
        assert_eq!(d["resources"][0]["hash"], json!(sha(b"fips version two")));
        // soc_2018, which the failed run did not mean to change, is as it was.
        assert_eq!(
            got["bls.soc_2018"]["created"],
            json!("2026-11-14T10:30:03Z")
        );
    }

    #[test]
    fn a_failed_publish_of_the_same_bytes_changes_nothing() {
        let dir = TempDir::new().unwrap();
        let lake = two_tables(dir.path());
        lake.failed_run(
            "run-2",
            "2026-11-20 08:00:00",
            &["census.fips"],
            &[("census/fips.parquet", b"fips v1")],
            true,
        );
        let d = &descriptors(&lake.catalog_url(), Some("census.fips")).unwrap()["census.fips"];
        assert_eq!(d["created"], json!("2026-11-14T10:30:03Z"));
    }

    #[test]
    fn a_copy_no_publish_accounts_for_is_refused() {
        let dir = TempDir::new().unwrap();
        let lake = two_tables(dir.path());
        // A failed run that meant to serve other bytes, and a copy of a third length.
        lake.failed_run(
            "run-2",
            "2026-11-20 08:00:00",
            &["census.fips"],
            &[("census/fips.parquet", b"fips version two")],
            false,
        );
        std::fs::write(dir.path().join("census/fips.parquet"), b"fips, rewritten").unwrap();
        let err = refusal(&lake, Some("census.fips"));
        assert!(
            err.contains("15 bytes") && err.contains("uploaded 7"),
            "{err}"
        );
    }

    #[test]
    fn a_refusal_names_a_run_log_that_was_not_found() {
        let dir = TempDir::new().unwrap();
        let lake = two_tables(dir.path());
        std::fs::remove_file(dir.path().join("runs/run-1.json")).unwrap();
        // No upload is known, and the copy's length matches no intended copy.
        std::fs::write(dir.path().join("census/fips.parquet"), b"other").unwrap();
        let err = refusal(&lake, Some("census.fips"));
        assert!(
            err.contains("no snapshot naming this table uploaded")
                && err.contains("runs/run-1.json was not found"),
            "{err}"
        );
    }

    #[test]
    fn a_snapshot_naming_no_run_log_is_passed_over_with_its_copies() {
        let dir = TempDir::new().unwrap();
        let lake = two_tables(dir.path());
        // A local publish of other bytes of the same length, as if it named its copy.
        let info = json!({
            "op": "ducklake_write",
            "run_id": null,
            "run_log": null,
            "tables": [{"table": "census.fips", "rows": 2}],
            "copies": [{
                "url": format!("{}census/fips.parquet", lake.base()),
                "bytes": 7,
                "sha256": "ab".repeat(32),
            }],
        });
        lake.sql(&format!(
            "BEGIN; CALL l.set_commit_message('arcform', 'publish', extra_info => '{info}'); \
             INSERT INTO l.meta.runs VALUES (1); COMMIT;"
        ));
        let d = &descriptors(&lake.catalog_url(), Some("census.fips")).unwrap()["census.fips"];
        assert_eq!(d["created"], json!("2026-11-14T10:30:03Z"));
        assert_eq!(d["resources"][0]["hash"], json!(sha(b"fips v1")));
    }

    #[test]
    fn a_missing_copy_is_refused() {
        let dir = TempDir::new().unwrap();
        let lake = two_tables(dir.path());
        std::fs::remove_file(dir.path().join("census/fips.parquet")).unwrap();
        assert!(refusal(&lake, Some("census.fips")).contains("was not found"));
    }

    #[test]
    fn a_descriptor_without_one_readable_resource_is_refused() {
        let dir = TempDir::new().unwrap();
        let lake = two_tables(dir.path());
        let mut s = stored("fips", "");
        s["resources"] = json!([]);
        lake.store("census.fips", &s);
        assert!(refusal(&lake, Some("census.fips")).contains("0 resources, not one"));
        lake.store("census.fips", &stored("fips", "fips.parquet"));
        assert!(refusal(&lake, Some("census.fips")).contains("not the http(s) address"));
    }

    #[test]
    fn a_table_the_lake_does_not_store_is_refused() {
        let dir = TempDir::new().unwrap();
        let lake = two_tables(dir.path());
        let err = refusal(&lake, Some("census.missing"));
        assert!(
            err.contains("census.missing") && err.contains("no row"),
            "{err}"
        );
        let err = descriptors(
            &dir.path().join("nowhere.ducklake").display().to_string(),
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("does not exist"), "{err}");
    }

    #[test]
    fn a_report_is_matched_to_the_copy_by_the_lake_base_it_names() {
        // A shorter key that is a suffix of the copy's address is another object.
        let record = json!({"steps": [{"report": {
            "run_log": "runs/r.json",
            "uploaded": [
                {"key": "fips.parquet", "bytes": 1, "sha256": "00".repeat(32)},
                {"key": "census/fips.parquet", "bytes": 2, "sha256": "11".repeat(32)},
            ],
        }}]});
        match upload_of(
            &record,
            "https://lake.test/runs/r.json",
            "https://lake.test/census/fips.parquet",
        )
        .unwrap()
        {
            Upload::Uploaded { bytes, .. } => assert_eq!(bytes, 2),
            _ => panic!("expected the upload"),
        }
        // An address under another base is not this run's.
        assert!(matches!(
            upload_of(
                &record,
                "https://lake.test/runs/r.json",
                "https://other.test/census/fips.parquet"
            )
            .unwrap(),
            Upload::Absent
        ));
        // A run's other publish steps, one naming no record (it committed nothing)
        // and one naming another, do not stop this record's report being found,
        // whichever order they come in.
        let several = json!({"steps": [
            {"report": {"uploaded": []}},
            {"report": {"run_log": "other/r.json", "uploaded": []}},
            {"report": {"run_log": "runs/r.json",
                "uploaded": [{"key": "census/fips.parquet", "bytes": 2, "sha256": "11".repeat(32)}]}},
            {"report": {"run_log": "", "uploaded": [], "unchanged": ["census/fips.parquet"]}},
        ]});
        assert!(matches!(
            upload_of(
                &several,
                "https://lake.test/runs/r.json",
                "https://lake.test/census/fips.parquet"
            )
            .unwrap(),
            Upload::Uploaded { bytes: 2, .. }
        ));
        // A malformed hash is refused.
        let bad = json!({"steps": [{"report": {"run_log": "runs/r.json",
            "uploaded": [{"key": "a.parquet", "bytes": 1, "sha256": "AB".repeat(32)}]}}]});
        let err = upload_of(
            &bad,
            "https://lake.test/runs/r.json",
            "https://lake.test/a.parquet",
        )
        .err()
        .unwrap()
        .to_string();
        assert!(err.contains("64"), "{err}");
    }

    #[test]
    fn a_snapshot_and_a_report_written_before_the_run_log_was_called_that_are_read() {
        let named = commit_names(r#"{"run_record": "https://l/runs/a.json", "tables": []}"#);
        assert_eq!(named.record.as_deref(), Some("https://l/runs/a.json"));
        let record = json!({"steps": [{"report": {
            "run_record": "runs/r.json",
            "uploaded": [{"key": "census/fips.parquet", "bytes": 2, "sha256": "11".repeat(32)}],
        }}]});
        assert!(matches!(
            upload_of(
                &record,
                "https://lake.test/runs/r.json",
                "https://lake.test/census/fips.parquet"
            )
            .unwrap(),
            Upload::Uploaded { bytes: 2, .. }
        ));
    }

    #[test]
    fn commit_info_that_is_not_ducklake_writes_names_nothing() {
        assert!(commit_names("").tables.is_empty());
        assert!(commit_names("{\"digest\": \"x\"}").tables.is_empty());
        let named = commit_names(&format!(
            r#"{{"run_log": "https://l/runs/a.json", "tables": [{{"table": "a.b", "rows": 1}}],
                "copies": [{{"url": "https://l/a.parquet", "bytes": 3, "sha256": "{}"}},
                           {{"url": "https://l/bad.parquet", "bytes": 3, "sha256": "AB"}}]}}"#,
            "ab".repeat(32)
        ));
        assert_eq!(named.tables, ["a.b"]);
        // A table published without a schema is `main`'s, as `meta.descriptors` has it.
        let bare = commit_names(r#"{"tables": [{"table": "codes"}, {"table": "s.t"}]}"#);
        assert_eq!(bare.tables, ["main.codes", "s.t"]);
        assert_eq!(named.record.as_deref(), Some("https://l/runs/a.json"));
        assert_eq!(
            named.copies,
            [Copy {
                url: "https://l/a.parquet".into(),
                bytes: 3,
                sha256: "ab".repeat(32),
            }],
            "a malformed copy is left out"
        );
    }

    #[test]
    fn encoding_sorts_keys_and_keeps_utf8() {
        let text = encode(&json!({"b": 1, "a": {"z": "Côte", "y": []}}));
        assert_eq!(
            text,
            "{\n  \"a\": {\n    \"y\": [],\n    \"z\": \"Côte\"\n  },\n  \"b\": 1\n}\n"
        );
    }

    #[test]
    fn fetch_json_with_bypass_edge_busts_cache_maps_404_and_refuses_redirects() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen_targets: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_bg = Arc::clone(&seen_targets);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let seen = Arc::clone(&seen_bg);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut out = stream;
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                        return;
                    }
                    let target = req_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or_default()
                        .to_string();
                    seen.lock().unwrap().push(target.clone());
                    let path = target.split('?').next().unwrap_or_default();
                    let resp = match path {
                        "/runs/ok.json" => {
                            let body = r#"{"ok":true}"#;
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                        "/runs/redirect.json" => {
                            "HTTP/1.1 302 Found\r\nLocation: /runs/ok.json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_string()
                        }
                        _ => {
                            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_string()
                        }
                    };
                    let _ = out.write_all(resp.as_bytes());
                });
            }
        });

        let ok_url = format!("http://127.0.0.1:{port}/runs/ok.json");
        let doc = fetch_json(&ok_url, true).unwrap().unwrap();
        assert_eq!(doc["ok"], true);
        let missing_url = format!("http://127.0.0.1:{port}/runs/missing.json");
        assert!(fetch_json(&missing_url, true).unwrap().is_none());
        let redir_url = format!("http://127.0.0.1:{port}/runs/redirect.json");
        let err = fetch_json(&redir_url, true).unwrap_err().to_string();
        assert!(err.contains("302"), "{err}");

        let targets = seen_targets.lock().unwrap();
        assert!(
            targets.iter().all(|t| t.contains("?v=")),
            "bypass_edge must append ?v= to every run-log request: {targets:?}"
        );
    }
}
