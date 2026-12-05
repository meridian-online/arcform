//! A table's full Frictionless descriptor, read back out of a lake.
//!
//! `ducklake_write` stores each table's descriptor in the lake's `meta.descriptors`
//! without what every republish changes: the package's `created` and its resource's
//! `bytes` and `hash`. The lake's `manifest.json` holds those three for each table
//! with a readable copy (`published`, `bytes`, `sha256`). `arc lake descriptor` joins
//! the two back into the descriptor a reader downloads, from addresses anyone can
//! read: no credential is needed.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Map, Value};

use super::store::{ObjectStore, PublicHttpStore};
use crate::error::{Error, Result};
use crate::operator::sql_string_literal;

fn failed(msg: impl std::fmt::Display) -> Error {
    Error::Io(std::io::Error::other(format!("lake descriptor: {msg}")))
}

fn is_url(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://")
}

/// Every row of the lake's `meta.descriptors`: table name to its stored descriptor.
/// `catalog` is a catalogue file or an http(s) URL, with or without `ducklake:`.
pub fn read_stored(catalog: &str) -> Result<BTreeMap<String, Value>> {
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
    let mut stmt = conn
        .prepare("SELECT table_name, descriptor::VARCHAR FROM lake.meta.descriptors ORDER BY 1")
        .map_err(db("read meta.descriptors from"))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(db("read meta.descriptors from"))?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (table, text) = row.map_err(db("read meta.descriptors from"))?;
        let value = serde_json::from_str(&text)
            .map_err(|e| failed(format!("{table}: the stored descriptor is not JSON: {e}")))?;
        out.insert(table, value);
    }
    Ok(out)
}

/// The manifest at `manifest`, a file or an http(s) URL. It must be a JSON object
/// with a `datasets` object.
pub fn read_manifest(manifest: &str) -> Result<Value> {
    let bytes = if is_url(manifest) {
        let (base, key) = manifest
            .rsplit_once('/')
            .filter(|(_, key)| !key.is_empty())
            .ok_or_else(|| failed(format!("{manifest} does not name a manifest file")))?;
        PublicHttpStore::new(base)
            .get(key)
            .map_err(|e| failed(format!("download the manifest {manifest}: {e}")))?
            .ok_or_else(|| failed(format!("the manifest {manifest} was not found")))?
            .0
    } else {
        std::fs::read(manifest).map_err(|e| failed(format!("read the manifest {manifest}: {e}")))?
    };
    let doc: Value = serde_json::from_slice(&bytes)
        .map_err(|e| failed(format!("the manifest {manifest} is not JSON: {e}")))?;
    if !doc.get("datasets").is_some_and(Value::is_object) {
        return Err(failed(format!(
            "the manifest {manifest} has no `datasets` object"
        )));
    }
    Ok(doc)
}

/// The manifest entry for `table`: the one whose `url` is the resource's `path`,
/// else the one at `schema/table`.
fn entry_for<'a>(table: &str, path: Option<&str>, manifest: &'a Value) -> Option<&'a Value> {
    let datasets = manifest.get("datasets")?.as_object()?;
    if let Some(path) = path {
        let by_url = datasets
            .values()
            .find(|e| e.get("url").and_then(Value::as_str) == Some(path));
        if by_url.is_some() {
            return by_url;
        }
    }
    datasets.get(&table.replacen('.', "/", 1))
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `stored` with `created` from the manifest entry's `published`, and its sole
/// resource's `bytes` and `hash` (`sha256:<hex>`) from the entry's `bytes` and `sha256`.
pub fn full_descriptor(table: &str, stored: &Value, manifest: &Value) -> Result<Value> {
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
    let path = resources[0].get("path").and_then(Value::as_str);
    let entry = entry_for(table, path, manifest)
        .ok_or_else(|| failed(format!("{table}: the manifest has no entry for this table")))?;
    let published = entry
        .get("published")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            failed(format!(
                "{table}: the manifest entry has no `published` time"
            ))
        })?;
    let bytes = entry.get("bytes").and_then(Value::as_u64).ok_or_else(|| {
        failed(format!(
            "{table}: the manifest entry has no whole-number `bytes`"
        ))
    })?;
    let sha = entry.get("sha256").and_then(Value::as_str).unwrap_or("");
    if !is_sha256(sha) {
        return Err(failed(format!(
            "{table}: the manifest entry's `sha256` must be 64 lowercase hex characters, found {}",
            entry
                .get("sha256")
                .map_or("nothing".to_string(), Value::to_string)
        )));
    }
    let resource = resources[0]
        .as_object_mut()
        .ok_or_else(|| failed(format!("{table}: the stored resource is not an object")))?;
    resource.insert("bytes".into(), bytes.into());
    resource.insert("hash".into(), format!("sha256:{sha}").into());
    out.as_object_mut()
        .ok_or_else(|| failed(format!("{table}: the stored descriptor is not an object")))?
        .insert("created".into(), published.into());
    Ok(out)
}

/// The full descriptor of `table`, or of every table the lake stores one for when
/// `table` is `None`, keyed by table name.
pub fn descriptors(
    catalog: &str,
    manifest: &str,
    table: Option<&str>,
) -> Result<BTreeMap<String, Value>> {
    let stored = read_stored(catalog)?;
    let manifest = read_manifest(manifest)?;
    let mut out = BTreeMap::new();
    match table {
        Some(t) => {
            let d = stored.get(t).ok_or_else(|| {
                failed(format!(
                    "{t}: the lake's meta.descriptors has no row for this table"
                ))
            })?;
            out.insert(t.to_string(), full_descriptor(t, d, &manifest)?);
        }
        None => out = every_descriptor(&stored, &manifest)?,
    }
    Ok(out)
}

/// The full descriptor of every table in `stored`, keyed by table name. Refuses
/// rather than skipping a table the manifest cannot complete, so a bundle is never
/// partial.
pub fn every_descriptor(
    stored: &BTreeMap<String, Value>,
    manifest: &Value,
) -> Result<BTreeMap<String, Value>> {
    stored
        .iter()
        .map(|(t, d)| Ok((t.clone(), full_descriptor(t, d, manifest)?)))
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lake::test_server::TestServer;
    use serde_json::json;
    use tempfile::TempDir;

    const FIPS_PATH: &str = "https://example.test/census/fips.parquet";
    const SOC_PATH: &str = "https://example.test/bls/soc_2018.parquet";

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

    fn manifest() -> Value {
        json!({"datasets": {
            "census/fips": {"url": FIPS_PATH, "bytes": 111, "published": "2026-11-16T00:16:54Z", "sha256": "ab".repeat(32)},
            "bls/soc_2018": {"url": SOC_PATH, "bytes": 222, "published": "2026-11-14T10:30:03Z", "sha256": "cd".repeat(32)},
        }})
    }

    /// A lake in `dir` holding `rows` in `meta.descriptors`, and `manifest.json` beside it.
    fn lake(dir: &Path, rows: &[(&str, Value)], manifest: &Value) {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "LOAD ducklake; ATTACH 'ducklake:{d}/open.ducklake' AS l (DATA_PATH '{d}/lake/'); \
             CREATE SCHEMA l.meta; \
             CREATE TABLE l.meta.descriptors (table_name VARCHAR, descriptor JSON);",
            d = dir.display()
        ))
        .unwrap();
        for (t, d) in rows {
            conn.execute(
                "INSERT INTO l.meta.descriptors VALUES (?, ?)",
                [t.to_string(), d.to_string()],
            )
            .unwrap();
        }
        conn.execute_batch("DETACH l").unwrap();
        std::fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
    }

    fn both() -> Vec<(&'static str, Value)> {
        vec![
            ("census.fips", stored("fips", FIPS_PATH)),
            ("bls.soc_2018", stored("soc_2018", SOC_PATH)),
        ]
    }

    #[test]
    fn a_table_gets_created_bytes_and_hash_from_the_manifest() {
        let dir = TempDir::new().unwrap();
        lake(dir.path(), &both(), &manifest());
        let p = dir.path().display();
        let got = descriptors(
            &format!("{p}/open.ducklake"),
            &format!("{p}/manifest.json"),
            Some("census.fips"),
        )
        .unwrap();
        let mut want = stored("fips", FIPS_PATH);
        want["created"] = json!("2026-11-16T00:16:54Z");
        want["resources"][0]["bytes"] = json!(111);
        want["resources"][0]["hash"] = json!(format!("sha256:{}", "ab".repeat(32)));
        assert_eq!(got.keys().collect::<Vec<_>>(), ["census.fips"]);
        assert_eq!(got["census.fips"], want);
    }

    #[test]
    fn every_table_is_emitted_when_none_is_named() {
        let dir = TempDir::new().unwrap();
        lake(dir.path(), &both(), &manifest());
        let p = dir.path().display();
        let got = descriptors(
            &format!("ducklake:{p}/open.ducklake"),
            &format!("{p}/manifest.json"),
            None,
        )
        .unwrap();
        assert_eq!(
            got.keys().collect::<Vec<_>>(),
            ["bls.soc_2018", "census.fips"]
        );
        assert_eq!(got["bls.soc_2018"]["resources"][0]["bytes"], json!(222));
    }

    #[test]
    fn the_catalogue_and_manifest_are_read_over_http() {
        let dir = TempDir::new().unwrap();
        lake(dir.path(), &both(), &manifest());
        let server = TestServer::serve(dir.path());
        let got = descriptors(
            &server.url("open.ducklake"),
            &server.url("manifest.json"),
            Some("bls.soc_2018"),
        )
        .unwrap();
        assert_eq!(
            got["bls.soc_2018"]["created"],
            json!("2026-11-14T10:30:03Z")
        );
    }

    #[test]
    fn the_entry_is_found_by_its_url_before_its_address() {
        let m = json!({"datasets": {
            "census/fips": {"url": "https://example.test/other.parquet", "bytes": 1, "published": "x", "sha256": "00".repeat(32)},
            "renamed/copy": {"url": FIPS_PATH, "bytes": 2, "published": "y", "sha256": "11".repeat(32)},
        }});
        let d = full_descriptor("census.fips", &stored("fips", FIPS_PATH), &m).unwrap();
        assert_eq!(d["resources"][0]["bytes"], json!(2));
    }

    fn refusal(table: &str, stored: &Value, manifest: &Value) -> String {
        full_descriptor(table, stored, manifest)
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn a_missing_or_malformed_entry_is_refused() {
        let s = stored("fips", "https://example.test/elsewhere.parquet");
        assert!(refusal("census.nope", &s, &manifest()).contains("no entry"));
        let bad = |key: &str, v: Value| {
            let mut m = manifest();
            m["datasets"]["census/fips"][key] = v;
            refusal("census.fips", &s, &m)
        };
        assert!(bad("sha256", json!("AB".repeat(32))).contains("64 lowercase hex"));
        assert!(bad("bytes", json!("111")).contains("bytes"));
        assert!(bad("published", Value::Null).contains("published"));
    }

    #[test]
    fn a_descriptor_without_exactly_one_resource_is_refused() {
        let mut s = stored("fips", FIPS_PATH);
        s["resources"] = json!([]);
        assert!(refusal("census.fips", &s, &manifest()).contains("0 resources, not one"));
    }

    #[test]
    fn a_table_the_lake_does_not_store_is_refused() {
        let dir = TempDir::new().unwrap();
        lake(dir.path(), &both(), &manifest());
        let p = dir.path().display();
        let err = descriptors(
            &format!("{p}/open.ducklake"),
            &format!("{p}/manifest.json"),
            Some("census.missing"),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("census.missing") && err.contains("no row"),
            "{err}"
        );
    }

    #[test]
    fn every_table_refuses_rather_than_skipping_one_the_manifest_cannot_complete() {
        let dir = TempDir::new().unwrap();
        let mut m = manifest();
        m["datasets"]
            .as_object_mut()
            .unwrap()
            .remove("bls/soc_2018");
        lake(dir.path(), &both(), &m);
        let p = dir.path().display();
        let err = descriptors(
            &format!("{p}/open.ducklake"),
            &format!("{p}/manifest.json"),
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("bls.soc_2018") && err.contains("no entry"),
            "{err}"
        );
    }

    #[test]
    fn a_manifest_without_datasets_is_refused() {
        let dir = TempDir::new().unwrap();
        lake(dir.path(), &both(), &json!({"tables": {}}));
        let p = dir.path().display();
        let err = descriptors(
            &format!("{p}/open.ducklake"),
            &format!("{p}/manifest.json"),
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("no `datasets` object"), "{err}");
    }

    #[test]
    fn encoding_sorts_keys_and_keeps_utf8() {
        let text = encode(&json!({"b": 1, "a": {"z": "Côte", "y": []}}));
        assert_eq!(
            text,
            "{\n  \"a\": {\n    \"y\": [],\n    \"z\": \"Côte\"\n  },\n  \"b\": 1\n}\n"
        );
    }
}
