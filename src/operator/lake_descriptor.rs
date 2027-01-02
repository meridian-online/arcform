//! `lake_descriptor` — the step form of `arc lake descriptor`: it reads a table's
//! finished Data Package descriptor, and optionally every table's, out of a lake,
//! so a Protocol can hand `parquet_export`'s
//! `carry_created_from` the published copy, and a check the other tables, with no
//! `command:` step.
//!
//! The one place it differs from the command: a table the lake's `meta.descriptors`
//! has no row for is a first publish, not an error. The step then leaves no file at
//! `out` (removing one an earlier run left), and `parquet_export` reads a missing
//! `carry_created_from` as nothing to carry, so the descriptor's own `created`
//! stands. A catalogue, run log or readable copy that cannot be read, or a stored
//! table the lake cannot complete, still fails the step.

#[cfg(feature = "http-fetch")]
use std::path::Path;

use serde::Deserialize;
#[cfg(feature = "http-fetch")]
use serde_json::json;
use serde_yaml::Value;

use super::{OpAssets, OpContext, Operator};
use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
#[cfg(feature = "http-fetch")]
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

#[cfg(feature = "http-fetch")]
fn failed(msg: impl std::fmt::Display) -> Error {
    Error::StepFailed {
        step: String::new(), // the runner fills in the step's name
        code: 1,
        stderr: format!("{NAME}: {msg}"),
    }
}

/// A lake read's error as the step's failure, without the command's own prefix.
#[cfg(feature = "http-fetch")]
fn lake_failed(e: Error) -> Error {
    let text = match e {
        Error::Io(io) => io.to_string(),
        other => other.to_string(),
    };
    failed(text.strip_prefix("lake descriptor: ").unwrap_or(&text))
}

pub(crate) fn is_url(s: &str) -> bool {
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

/// What a step writes: `table`'s finished descriptor to `out`, and every table's to
/// `all`, each resolved against the Protocol's directory.
#[cfg(any(feature = "http-fetch", test))]
pub(super) struct Targets {
    pub(super) table: Option<(String, std::path::PathBuf)>,
    pub(super) all: Option<std::path::PathBuf>,
}

#[cfg(any(feature = "http-fetch", test))]
impl LakeDescriptorConfig {
    pub(super) fn targets(&self, dir: &std::path::Path) -> Targets {
        Targets {
            table: self
                .table
                .clone()
                .zip(self.out.as_ref().map(|out| dir.join(out))),
            all: self.all.as_ref().map(|all| dir.join(all)),
        }
    }
}

/// What a step from `with` writes, for the test that holds a key left out to
/// taking no value.
#[cfg(test)]
pub(super) fn plan(with: &Value, dir: &std::path::Path) -> Result<serde_json::Value> {
    let targets = LakeDescriptorConfig::parse(with)?.targets(dir);
    Ok(serde_json::json!({ "table": targets.table, "all": targets.all }))
}

/// The catalogue's address as `crate::lake::descriptor` reads it: a URL as written,
/// a file resolved against the Protocol's directory.
#[cfg(feature = "http-fetch")]
fn resolve(address: &str, dir: &Path) -> String {
    let bare = address.strip_prefix("ducklake:").unwrap_or(address);
    if is_url(bare) {
        bare.to_string()
    } else {
        dir.join(bare).to_string_lossy().into_owned()
    }
}

#[cfg(feature = "http-fetch")]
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

    #[cfg(not(feature = "http-fetch"))]
    fn missing_feature(&self) -> Option<&'static str> {
        Some("http-fetch")
    }

    #[cfg(not(feature = "http-fetch"))]
    fn run(&self, _with: &Value, _ctx: &OpContext) -> Result<StepOutput> {
        Err(super::transport_missing(NAME, NAME, "http-fetch"))
    }

    #[cfg(feature = "http-fetch")]
    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = LakeDescriptorConfig::parse(with)?;
        let mut writes = Vec::new();
        if let Some(out) = &cfg.out {
            writes.push(("out", out.as_str()));
        }
        if let Some(all) = &cfg.all {
            writes.push(("all", all.as_str()));
        }
        super::packaged_script::refuse_protected_writes(NAME, &writes, ctx.dir)?;
        let catalog = resolve(&cfg.catalog, ctx.dir);
        let lake = descriptor::read_lake(&catalog).map_err(lake_failed)?;
        let stored = lake.stored();

        let mut stderr = String::new();
        let mut report = serde_json::Map::new();
        let targets = cfg.targets(ctx.dir);
        if let (Some((table, path)), Some(out)) = (&targets.table, &cfg.out) {
            match stored.get(table) {
                Some(_) => {
                    let full = lake.full_descriptor(table).map_err(lake_failed)?;
                    write(path, &full)?;
                }
                None => {
                    // A stale copy would carry an earlier run's `created`.
                    match std::fs::remove_file(path) {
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
        if let Some(all) = &targets.all {
            let every = lake.every_descriptor().map_err(lake_failed)?;
            report.insert("tables".into(), json!(every.len()));
            write(all, &serde_json::Value::Object(every.into_iter().collect()))?;
        }
        Ok(StepOutput {
            stderr,
            stdout: None,
            report: Some(serde_json::Value::Object(report)),
            child_run: None,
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

#[cfg(all(test, feature = "http-fetch"))]
mod tests {
    use super::*;
    use crate::lake::descriptor::fixture::FixtureLake;
    use serde_json::{Value as Json, json};
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use tempfile::TempDir;

    fn stored(name: &str, path: &str) -> Json {
        json!({
            "name": name,
            "resources": [{"name": name, "format": "parquet", "path": path}],
        })
    }

    /// A lake in `dir/lake/`, served over http, holding one table, `census.fips`,
    /// published once.
    fn lake(dir: &Path) -> FixtureLake {
        let lake = FixtureLake::new(&dir.join("lake"));
        lake.store(
            "census.fips",
            &stored("fips", &format!("{}census/fips.parquet", lake.base())),
        );
        lake.run(
            "run-1",
            "2026-11-16 00:16:54",
            &["census.fips"],
            &[("census/fips.parquet", b"fips v1")],
            &[],
        );
        lake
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
            step_name: "lake_descriptor",
            workspace_key: None,
            source_dir: dir,
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
            rotated_secrets: None,
            secrets: super::super::ResolvedStepSecrets::empty(),
            strip_env: super::super::no_strip_env(),
            scrubber: super::super::no_scrubber(),
            parent_inputs: super::super::no_parent_inputs(),
            connection: None,
        };
        LakeDescriptor.run(&with(yaml), &ctx)
    }

    fn read(path: &Path) -> Json {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    /// The catalogue as a file relative to the Protocol.
    const LOCAL: &str = "catalog: lake/catalog/open.ducklake\n";

    #[test]
    fn a_held_table_is_written_with_created_bytes_and_hash() {
        let dir = TempDir::new().unwrap();
        lake(dir.path());
        let out = run(
            dir.path(),
            &format!("{LOCAL}table: census.fips\nout: build/lake/fips.json"),
        )
        .unwrap();
        let d = read(&dir.path().join("build/lake/fips.json"));
        assert_eq!(d["created"], json!("2026-11-16T00:16:54Z"));
        assert_eq!(d["resources"][0]["bytes"], json!(7));
        assert_eq!(
            d["resources"][0]["hash"],
            json!(format!("sha256:{:x}", Sha256::digest(b"fips v1")))
        );
        assert_eq!(
            out.report,
            Some(json!({"table": "census.fips", "in_lake": true}))
        );
        assert!(out.stderr.is_empty(), "{}", out.stderr);
    }

    /// A descriptor that cannot be written fails the step: a run that reported
    /// success would leave `out` as an earlier run wrote it, carrying that run's
    /// `created`.
    #[test]
    fn a_descriptor_that_cannot_be_written_fails_the_step() {
        let dir = TempDir::new().unwrap();
        lake(dir.path());
        // `out` sits under a file, so no directory can be made for it.
        std::fs::write(dir.path().join("blocker"), b"").unwrap();
        let refused = run(
            dir.path(),
            &format!("{LOCAL}table: census.fips\nout: blocker/fips.json"),
        );
        assert!(
            refused.is_err(),
            "a descriptor that cannot be written must fail the step"
        );
        let refused = run(dir.path(), &format!("{LOCAL}all: blocker/all.json"));
        assert!(
            refused.is_err(),
            "descriptors that cannot be written to `all` must fail the step"
        );
    }

    #[test]
    fn a_republish_and_an_unchanged_rerun_each_give_the_publication_that_uploaded_the_copy() {
        let dir = TempDir::new().unwrap();
        let lake = lake(dir.path());
        let yaml = format!("{LOCAL}table: census.fips\nout: fips.json");
        lake.run(
            "run-2",
            "2026-11-20 08:00:00",
            &["census.fips"],
            &[("census/fips.parquet", b"fips v2, longer")],
            &[],
        );
        run(dir.path(), &yaml).unwrap();
        let d = read(&dir.path().join("fips.json"));
        assert_eq!(d["created"], json!("2026-11-20T08:00:00Z"));
        assert_eq!(d["resources"][0]["bytes"], json!(15));

        lake.run(
            "run-3",
            "2026-11-25 08:00:00",
            &["census.fips"],
            &[],
            &["census/fips.parquet"],
        );
        run(dir.path(), &yaml).unwrap();
        let again = read(&dir.path().join("fips.json"));
        assert_eq!(
            again, d,
            "an unchanged re-run leaves the descriptor as it was"
        );
    }

    #[test]
    fn a_table_the_lake_lacks_is_a_first_publish_and_clears_a_stale_copy() {
        let dir = TempDir::new().unwrap();
        lake(dir.path());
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
        lake(dir.path());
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
        assert_eq!(all["census.fips"]["resources"][0]["bytes"], json!(7));
        assert_eq!(out.report.unwrap()["tables"], json!(1));
    }

    #[test]
    fn the_lake_is_read_over_http() {
        let dir = TempDir::new().unwrap();
        let lake = lake(dir.path());
        run(
            dir.path(),
            &format!(
                "catalog: ducklake:{}\ntable: census.fips\nout: fips.json",
                lake.catalog_url()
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
        lake(dir.path());
        // A server that is gone: bind a port, then drop it.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let err = failure(
            dir.path(),
            &format!(
                "catalog: http://127.0.0.1:{port}/open.ducklake\ntable: census.fips\nout: f.json"
            ),
        );
        assert!(err.contains("attach the catalogue"), "{err}");
        let err = failure(dir.path(), "catalog: nowhere.ducklake\nall: a.json");
        assert!(err.contains("does not exist"), "{err}");
    }

    #[test]
    fn a_copy_no_publish_accounts_for_fails_the_step() {
        let dir = TempDir::new().unwrap();
        lake(dir.path());
        std::fs::remove_file(dir.path().join("lake/runs/run-1.json")).unwrap();
        std::fs::write(dir.path().join("lake/census/fips.parquet"), b"other").unwrap();
        let err = failure(
            dir.path(),
            &format!("{LOCAL}table: census.fips\nout: f.json"),
        );
        assert!(
            err.contains("no snapshot naming this table uploaded")
                && err.contains("run-1.json was not found"),
            "{err}"
        );
        assert!(
            !err.starts_with("lake_descriptor: lake descriptor:"),
            "{err}"
        );
    }

    #[test]
    fn a_held_table_the_lake_cannot_complete_fails_the_step() {
        let dir = TempDir::new().unwrap();
        let lake = lake(dir.path());
        lake.store(
            "census.new",
            &stored("new", &format!("{}census/new.parquet", lake.base())),
        );
        let err = failure(
            dir.path(),
            &format!("{LOCAL}table: census.new\nout: new.json"),
        );
        assert!(err.contains("no catalogue snapshot"), "{err}");
        let err = failure(dir.path(), &format!("{LOCAL}all: all.json"));
        assert!(err.contains("census.new"), "{err}");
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
        assert!(refusal("catalog: ' '\nall: a.json").contains("`catalog`"));
        for bad in ["fips", "census_fips", ".fips", "census.", "a.b.c"] {
            assert!(
                refusal(&format!("{LOCAL}table: '{bad}'\nout: f.json")).contains("`schema.table`"),
                "{bad}"
            );
        }
        assert!(refusal(&format!("{LOCAL}all: a.json\nextra: 1")).contains("invalid"));
        // The manifest is no longer read, so naming one is refused, not ignored.
        assert!(
            refusal(&format!("{LOCAL}manifest: m.json\nall: a.json")).contains("unknown field")
        );
    }

    #[test]
    fn it_always_runs_and_counts_as_a_fetch() {
        assert!(LakeDescriptor.always_runs());
        assert!(LakeDescriptor.ingress());
        assert!(!LakeDescriptor.publishes());
    }
}
