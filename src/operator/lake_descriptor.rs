//! `lake_descriptor` — the step form of `arc lake descriptor`: it reads a table's
//! finished Data Package descriptor, and optionally every table's, out of a lake's
//! catalogue and manifest, so a Protocol can hand `parquet_export`'s
//! `carry_created_from` the published copy, and a check the other tables, with no
//! `command:` step.
//!
//! The one place it differs from the command: a table the lake's `meta.descriptors`
//! has no row for is a first publish, not an error. The step then leaves no file at
//! `out` (removing one an earlier run left), and `parquet_export` reads a missing
//! `carry_created_from` as nothing to carry, so the descriptor's own `created`
//! stands. A catalogue or manifest that cannot be read, a malformed manifest, or a
//! stored table the manifest cannot complete still fails the step.

use std::path::Path;

use serde::Deserialize;
use serde_json::json;
use serde_yaml::Value;

use super::{OpAssets, OpContext, Operator};
use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::lake::descriptor;

pub(super) struct LakeDescriptor;

const NAME: &str = "lake_descriptor";

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct LakeDescriptorConfig {
    /// The lake's catalogue: an http(s) URL or a file relative to the Protocol, with
    /// or without `ducklake:`.
    catalog: String,
    /// The lake's `manifest.json`: an http(s) URL or a file relative to the Protocol.
    manifest: String,
    /// The table whose descriptor `out` takes, as `schema.table`.
    #[serde(default)]
    table: Option<String>,
    /// Where `table`'s finished descriptor is written.
    #[serde(default)]
    out: Option<String>,
    /// Where every stored table's finished descriptor is written, as one object keyed
    /// by table name.
    #[serde(default)]
    all: Option<String>,
}

fn refused(msg: impl std::fmt::Display) -> Error {
    Error::ManifestValidation(format!("{NAME}: {msg}"))
}

fn failed(msg: impl std::fmt::Display) -> Error {
    Error::StepFailed {
        step: String::new(), // the runner fills in the step's name
        code: 1,
        stderr: format!("{NAME}: {msg}"),
    }
}

/// A lake read's error as the step's failure, without the command's own prefix.
fn lake_failed(e: Error) -> Error {
    let text = match e {
        Error::Io(io) => io.to_string(),
        other => other.to_string(),
    };
    failed(text.strip_prefix("lake descriptor: ").unwrap_or(&text))
}

fn is_url(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://")
}

impl LakeDescriptorConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone())
            .map_err(|e| refused(format!("invalid `with:` config: {e}")))?;
        let blank = |key: &str, v: &str| {
            if v.trim().is_empty() {
                Err(refused(format!("`{key}` must not be empty")))
            } else {
                Ok(())
            }
        };
        blank("catalog", &cfg.catalog)?;
        blank("manifest", &cfg.manifest)?;
        for (key, v) in [("table", &cfg.table), ("out", &cfg.out), ("all", &cfg.all)] {
            if let Some(v) = v {
                blank(key, v)?;
            }
        }
        // A name of another shape can never match a row, so it would pass every run
        // as a first publish.
        if let Some(table) = &cfg.table {
            let shaped = table.split_once('.').is_some_and(|(schema, name)| {
                !schema.trim().is_empty() && !name.trim().is_empty() && !name.contains('.')
            });
            if !shaped {
                return Err(refused(format!(
                    "`table` must be `schema.table`, as the lake names it, found `{table}`"
                )));
            }
        }
        match (&cfg.table, &cfg.out, &cfg.all) {
            (_, None, None) => Err(refused("set `out` (with `table`), `all`, or both")),
            (None, Some(_), _) => Err(refused("`out` needs `table`, the table it describes")),
            (Some(_), None, _) => Err(refused("`table` needs `out`, where its descriptor goes")),
            (_, Some(out), Some(all)) if out == all => {
                Err(refused("`out` and `all` must name different files"))
            }
            _ => Ok(cfg),
        }
    }
}

/// `address` as `crate::lake::descriptor` reads it: a URL as written, a file
/// resolved against the Protocol's directory.
fn resolve(address: &str, dir: &Path) -> String {
    let bare = address.strip_prefix("ducklake:").unwrap_or(address);
    if is_url(bare) {
        bare.to_string()
    } else {
        dir.join(bare).to_string_lossy().into_owned()
    }
}

fn write(path: &Path, value: &serde_json::Value) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| failed(format!("create {}: {e}", parent.display())))?;
    }
    crate::edit::write_atomic(path, descriptor::encode(value).as_bytes())
        .map_err(|e| failed(format!("write {}: {e}", path.display())))
}

impl Operator for LakeDescriptor {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = LakeDescriptorConfig::parse(with)?;
        let mut assets = OpAssets::default();
        for path in [&cfg.out, &cfg.all].into_iter().flatten() {
            assets.record_produces(path.clone(), AssetKind::File);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = LakeDescriptorConfig::parse(with)?;
        let catalog = resolve(&cfg.catalog, ctx.dir);
        let manifest = resolve(&cfg.manifest, ctx.dir);
        let stored = descriptor::read_stored(&catalog).map_err(lake_failed)?;
        let manifest = descriptor::read_manifest(&manifest).map_err(lake_failed)?;

        let mut stderr = String::new();
        let mut report = serde_json::Map::new();
        if let (Some(table), Some(out)) = (&cfg.table, &cfg.out) {
            let path = ctx.dir.join(out);
            match stored.get(table) {
                Some(d) => {
                    let full =
                        descriptor::full_descriptor(table, d, &manifest).map_err(lake_failed)?;
                    write(&path, &full)?;
                }
                None => {
                    // A stale copy would carry an earlier run's `created`.
                    match std::fs::remove_file(&path) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(failed(format!("remove {out}: {e}"))),
                    }
                    stderr.push_str(&format!(
                        "{NAME}: the lake holds no {table}, so this is its first publish; \
                         no descriptor written to {out}\n"
                    ));
                }
            }
            report.insert("table".into(), json!(table));
            report.insert("in_lake".into(), json!(stored.contains_key(table)));
        }
        if let Some(all) = &cfg.all {
            let every = descriptor::every_descriptor(&stored, &manifest).map_err(lake_failed)?;
            report.insert("tables".into(), json!(every.len()));
            write(
                &ctx.dir.join(all),
                &serde_json::Value::Object(every.into_iter().collect()),
            )?;
        }
        Ok(StepOutput {
            stderr,
            stdout: None,
            report: Some(serde_json::Value::Object(report)),
        })
    }

    /// The lake changes outside the Protocol, so unchanged `with:` says nothing about
    /// whether the last run's copy is still the published one.
    fn always_runs(&self) -> bool {
        true
    }

    /// It reads the lake over the network, so `arc test` must give its outputs
    /// fixtures.
    fn ingress(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lake::test_server::TestServer;
    use serde_json::{Value as Json, json};
    use std::collections::HashMap;
    use tempfile::TempDir;

    const FIPS_PATH: &str = "https://example.test/census/fips.parquet";

    fn stored(name: &str, path: &str) -> Json {
        json!({
            "name": name,
            "resources": [{"name": name, "format": "parquet", "path": path}],
        })
    }

    fn manifest() -> Json {
        json!({"datasets": {
            "census/fips": {"url": FIPS_PATH, "bytes": 111, "published": "2026-11-16T00:16:54Z", "sha256": "ab".repeat(32)},
        }})
    }

    /// A lake in `dir/lake/` holding one table, `census.fips`, with `manifest` beside it.
    fn lake(dir: &Path, manifest: &Json) {
        let d = dir.join("lake");
        std::fs::create_dir_all(&d).unwrap();
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "LOAD ducklake; ATTACH 'ducklake:{d}/open.ducklake' AS l (DATA_PATH '{d}/data/'); \
             CREATE SCHEMA l.meta; \
             CREATE TABLE l.meta.descriptors (table_name VARCHAR, descriptor JSON);",
            d = d.display()
        ))
        .unwrap();
        conn.execute(
            "INSERT INTO l.meta.descriptors VALUES (?, ?)",
            [
                "census.fips".to_string(),
                stored("fips", FIPS_PATH).to_string(),
            ],
        )
        .unwrap();
        conn.execute_batch("DETACH l").unwrap();
        std::fs::write(d.join("manifest.json"), manifest.to_string()).unwrap();
    }

    fn with(yaml: &str) -> Value {
        serde_yaml::from_str(yaml).unwrap()
    }

    fn run(dir: &Path, yaml: &str) -> Result<StepOutput> {
        let env = HashMap::new();
        let ctx = OpContext {
            dir,
            db_path: &dir.join("arc.duckdb"),
            env: &env,
            dotenv: super::super::no_dotenv(),
            timeout: None,
            cache: None,
            packs: HashMap::new(),
        };
        LakeDescriptor.run(&with(yaml), &ctx)
    }

    fn read(path: &Path) -> Json {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    const LOCAL: &str = "catalog: lake/open.ducklake\nmanifest: lake/manifest.json\n";

    #[test]
    fn a_held_table_is_written_with_created_bytes_and_hash() {
        let dir = TempDir::new().unwrap();
        lake(dir.path(), &manifest());
        let out = run(
            dir.path(),
            &format!("{LOCAL}table: census.fips\nout: build/lake/fips.json"),
        )
        .unwrap();
        let d = read(&dir.path().join("build/lake/fips.json"));
        assert_eq!(d["created"], json!("2026-11-16T00:16:54Z"));
        assert_eq!(d["resources"][0]["bytes"], json!(111));
        assert_eq!(
            d["resources"][0]["hash"],
            json!(format!("sha256:{}", "ab".repeat(32)))
        );
        assert_eq!(
            out.report,
            Some(json!({"table": "census.fips", "in_lake": true}))
        );
        assert!(out.stderr.is_empty(), "{}", out.stderr);
    }

    #[test]
    fn a_table_the_lake_lacks_is_a_first_publish_and_clears_a_stale_copy() {
        let dir = TempDir::new().unwrap();
        lake(dir.path(), &manifest());
        let stale = dir.path().join("build/new.json");
        std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
        std::fs::write(&stale, "{\"created\": \"then\"}").unwrap();
        let out = run(
            dir.path(),
            &format!("{LOCAL}table: census.new\nout: build/new.json"),
        )
        .unwrap();
        assert!(!stale.exists(), "a stale copy would carry an old `created`");
        assert!(out.stderr.contains("first publish"), "{}", out.stderr);
        assert_eq!(
            out.report,
            Some(json!({"table": "census.new", "in_lake": false}))
        );
    }

    #[test]
    fn all_writes_every_table_keyed_by_name() {
        let dir = TempDir::new().unwrap();
        lake(dir.path(), &manifest());
        let out = run(
            dir.path(),
            &format!("{LOCAL}table: census.new\nout: new.json\nall: build/all.json"),
        )
        .unwrap();
        let all = read(&dir.path().join("build/all.json"));
        assert_eq!(
            all.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["census.fips"]
        );
        assert_eq!(all["census.fips"]["resources"][0]["bytes"], json!(111));
        assert_eq!(out.report.unwrap()["tables"], json!(1));
    }

    #[test]
    fn the_lake_is_read_over_http() {
        let dir = TempDir::new().unwrap();
        lake(dir.path(), &manifest());
        let server = TestServer::serve(dir.path().join("lake"));
        run(
            dir.path(),
            &format!(
                "catalog: {}\nmanifest: {}\ntable: census.fips\nout: fips.json",
                server.url("open.ducklake"),
                server.url("manifest.json")
            ),
        )
        .unwrap();
        assert_eq!(
            read(&dir.path().join("fips.json"))["created"],
            json!("2026-11-16T00:16:54Z")
        );
    }

    fn failure(dir: &Path, yaml: &str) -> String {
        match run(dir, yaml) {
            Err(Error::StepFailed { stderr, .. }) => stderr,
            other => panic!("expected a failed step, got {other:?}"),
        }
    }

    #[test]
    fn an_unreachable_lake_fails_the_step() {
        let dir = TempDir::new().unwrap();
        lake(dir.path(), &manifest());
        // A server that is gone: bind a port, then drop it.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let gone = format!("http://127.0.0.1:{port}");
        let err = failure(
            dir.path(),
            &format!(
                "catalog: lake/open.ducklake\nmanifest: {gone}/manifest.json\ntable: census.fips\nout: f.json"
            ),
        );
        assert!(err.contains("download the manifest"), "{err}");
        let err = failure(
            dir.path(),
            &format!(
                "catalog: {gone}/open.ducklake\nmanifest: lake/manifest.json\ntable: census.fips\nout: f.json"
            ),
        );
        assert!(err.contains("attach the catalogue"), "{err}");
        let err = failure(
            dir.path(),
            "catalog: nowhere.ducklake\nmanifest: lake/manifest.json\nall: a.json",
        );
        assert!(err.contains("does not exist"), "{err}");
    }

    #[test]
    fn a_malformed_manifest_fails_the_step_even_for_a_first_publish() {
        let dir = TempDir::new().unwrap();
        lake(dir.path(), &json!({"tables": {}}));
        let err = failure(
            dir.path(),
            &format!("{LOCAL}table: census.new\nout: new.json"),
        );
        assert!(err.contains("no `datasets` object"), "{err}");
    }

    #[test]
    fn a_held_table_the_manifest_cannot_complete_fails_the_step() {
        let dir = TempDir::new().unwrap();
        lake(dir.path(), &json!({"datasets": {}}));
        let err = failure(
            dir.path(),
            &format!("{LOCAL}table: census.fips\nout: fips.json"),
        );
        assert!(err.contains("no entry"), "{err}");
        let err = failure(dir.path(), &format!("{LOCAL}all: all.json"));
        assert!(err.contains("no entry"), "{err}");
    }

    #[test]
    fn it_declares_its_outputs_as_files_and_reads_nothing() {
        let a = LakeDescriptor
            .assets(&with(&format!(
                "{LOCAL}table: census.fips\nout: build/f.json\nall: build/all.json"
            )))
            .unwrap();
        assert_eq!(a.produces, ["build/f.json", "build/all.json"]);
        assert!(a.reads.is_empty());
        assert!(a.kinds.values().all(|k| *k == AssetKind::File));
    }

    #[test]
    fn a_config_without_a_coherent_output_is_refused() {
        let refusal = |yaml: &str| match LakeDescriptorConfig::parse(&with(yaml)) {
            Err(e) => e.to_string(),
            Ok(cfg) => panic!("{yaml} was admitted: {cfg:?}"),
        };
        assert!(refusal(LOCAL).contains("set `out`"));
        assert!(refusal(&format!("{LOCAL}out: f.json")).contains("`out` needs `table`"));
        assert!(
            refusal(&format!("{LOCAL}table: t.x\nall: a.json")).contains("`table` needs `out`")
        );
        assert!(
            refusal(&format!("{LOCAL}table: t.x\nout: a.json\nall: a.json"))
                .contains("different files")
        );
        assert!(refusal("catalog: ' '\nmanifest: m.json\nall: a.json").contains("`catalog`"));
        for bad in ["fips", "census_fips", ".fips", "census.", "a.b.c"] {
            assert!(
                refusal(&format!("{LOCAL}table: '{bad}'\nout: f.json")).contains("`schema.table`"),
                "{bad}"
            );
        }
        assert!(refusal(&format!("{LOCAL}all: a.json\nextra: 1")).contains("invalid"));
    }

    #[test]
    fn it_always_runs_and_counts_as_a_fetch() {
        assert!(LakeDescriptor.always_runs());
        assert!(LakeDescriptor.ingress());
        assert!(!LakeDescriptor.publishes());
    }
}
