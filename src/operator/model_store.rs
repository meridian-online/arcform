//! `model_store@1` (model): keep a model `train-linear-model` or `sklearn_linear` made as
//! a folder of files, and load it back into a table, refusing one that another library or
//! another version of it made.
//!
//! A store is a folder holding [`MODEL_FILE`], the model table, and [`RECORD_FILE`], which
//! names the library and version that trained it and the SHA-256 of the table. A forest
//! needs no store: `ydf@1` saves its own, and `ydf_apply@1` reads it.

use std::path::{Path, PathBuf};

use duckdb::Connection;
use serde::{Deserialize, Serialize};
use serde_yaml::Value;

use super::column_transform::{
    quote_table_ref, split_table_ref, validate_distinct_tables, validate_table_ref,
};
use super::parquet_export::measure_file;
use super::{OpAssets, OpContext, Operator, sql_string_literal};
use crate::asset_kind::AssetKind;
use crate::contract::quote_ident;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::manifest::{
    normalize_declared_path, normalized_paths_overlap, validate_relative_output_paths,
};

const NAME: &str = "model_store";
const MODEL_FILE: &str = "model.parquet";
const RECORD_FILE: &str = "model.json";
/// The layout of a store this version writes and reads.
const FORMAT: u32 = 1;

pub(super) struct ModelStore;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct ModelStoreConfig {
    /// The model table saved (a `reads` asset), to `store`.
    #[serde(default)]
    table: Option<String>,
    /// The folder a model is saved to (a `produces` asset).
    #[serde(default)]
    store: Option<String>,
    /// The folder a model is loaded from (a `reads` asset), into `into`.
    #[serde(default)]
    from: Option<String>,
    /// The table a model is loaded into (a `produces` asset).
    #[serde(default)]
    into: Option<String>,
    /// The library a loaded model must have been trained with.
    #[serde(default)]
    library: Option<String>,
    /// The version of `library` a loaded model must have been trained with.
    #[serde(default)]
    library_version: Option<String>,
}

/// What a step does, read from its configuration: a save, a load, or both.
struct Work<'a> {
    save: Option<Save<'a>>,
    load: Option<Load<'a>>,
}

struct Save<'a> {
    table: &'a str,
    store: &'a str,
}

struct Load<'a> {
    from: &'a str,
    into: &'a str,
    library: &'a str,
    library_version: &'a str,
}

/// The library and version a model was trained with.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Trained {
    library: String,
    library_version: String,
}

/// [`RECORD_FILE`]'s contents.
#[derive(Serialize, Deserialize)]
struct Record {
    format: u32,
    #[serde(flatten)]
    trained: Trained,
    /// `sha256:<hex>` of [`MODEL_FILE`].
    hash: String,
}

fn failed(why: impl std::fmt::Display) -> Error {
    Error::StepFailed {
        step: String::new(),
        code: 1,
        stderr: format!("{NAME}: {why}"),
    }
}

impl ModelStoreConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("{NAME}: invalid `with:` config: {e}"))
        })?;
        cfg.work()?;
        Ok(cfg)
    }

    fn work(&self) -> Result<Work<'_>> {
        let refuse = |why: String| Err(Error::ManifestValidation(format!("{NAME}: {why}")));
        let save = match (self.table.as_deref(), self.store.as_deref()) {
            (Some(table), Some(store)) => {
                validate_table_ref(NAME, "table", table)?;
                validate_relative_output_paths(&[store.to_string()], "model_store: with")?;
                Some(Save { table, store })
            }
            (None, None) => None,
            _ => {
                return refuse("saving a model needs both `table` and `store`".to_string());
            }
        };
        let load = match (
            self.from.as_deref(),
            self.into.as_deref(),
            self.library.as_deref(),
            self.library_version.as_deref(),
        ) {
            (Some(from), Some(into), Some(library), Some(library_version)) => {
                validate_table_ref(NAME, "into", into)?;
                for (key, value) in [
                    ("from", from),
                    ("library", library),
                    ("library_version", library_version),
                ] {
                    if value.trim().is_empty() {
                        return refuse(format!("`{key}` is empty"));
                    }
                }
                Some(Load {
                    from,
                    into,
                    library,
                    library_version,
                })
            }
            (None, None, None, None) => None,
            _ => {
                return refuse(
                    "loading a model needs all of `from`, `into`, `library` and `library_version`"
                        .to_string(),
                );
            }
        };
        match (&save, &load) {
            (None, None) => {
                return refuse(
                    "the step names no model: set `table` and `store` to save one, or `from`, \
                     `into`, `library` and `library_version` to load one"
                        .to_string(),
                );
            }
            (Some(save), Some(load)) => {
                validate_distinct_tables(NAME, save.table, load.into)?;
                if normalized_paths_overlap(
                    &normalize_declared_path(save.store),
                    &normalize_declared_path(load.from),
                ) {
                    return refuse(format!(
                        "{:?} is written over {:?}, which the step reads",
                        save.store, load.from
                    ));
                }
            }
            _ => {}
        }
        Ok(Work { save, load })
    }
}

impl Operator for ModelStore {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = ModelStoreConfig::parse(with)?;
        let work = cfg.work()?;
        let mut assets = OpAssets::default();
        if let Some(save) = work.save {
            assets.record_reads(save.table.to_string(), AssetKind::Table);
            assets.record_produces(save.store.to_string(), AssetKind::Directory);
        }
        if let Some(load) = work.load {
            assets.record_reads(load.from.to_string(), AssetKind::Directory);
            assets.record_produces(load.into.to_string(), AssetKind::Table);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = ModelStoreConfig::parse(with)?;
        let work = cfg.work()?;
        if let Some(save) = &work.save {
            save.check_destination(ctx.dir)?;
        }
        let conn = crate::scratch_duckdb::open(ctx.db_path)
            .map_err(|e| failed(format!("open db {}: {e}", ctx.db_path.display())))?;
        // The load first: it is the half that refuses, and it leaves nothing written.
        if let Some(load) = work.load {
            load.run(&conn, ctx.dir)?;
        }
        if let Some(save) = work.save {
            save.run(&conn, ctx.dir)?;
        }
        Ok(StepOutput {
            stderr: String::new(),
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}

/// The one library and version `source`, a table or a table function, says its model
/// was trained with.
fn trained_with(conn: &Connection, source: &str, called: &str) -> Result<Trained> {
    let not_a_model = |why: String| {
        failed(format!(
            "{called} holds no model `train-linear-model` or `sklearn_linear` made: {why}"
        ))
    };
    let mut statement = conn
        .prepare(&format!(
            "SELECT DISTINCT CAST(library AS VARCHAR), CAST(library_version AS VARCHAR) \
             FROM (SELECT algorithm, target, target_type, class, feature, parameter, value, \
             library, library_version FROM {source}) LIMIT 2"
        ))
        .map_err(|e| not_a_model(e.to_string()))?;
    type Named = (Option<String>, Option<String>);
    let found: Vec<Named> = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
            ))
        })
        .and_then(|rows| rows.collect::<duckdb::Result<Vec<Named>>>())
        .map_err(|e| not_a_model(e.to_string()))?;
    match found.as_slice() {
        [(Some(library), Some(library_version))] => Ok(Trained {
            library: library.clone(),
            library_version: library_version.clone(),
        }),
        [] => Err(not_a_model("it has no rows".to_string())),
        _ => Err(not_a_model(
            "its rows do not name one library and one version".to_string(),
        )),
    }
}

impl Save<'_> {
    fn check_destination(&self, dir: &Path) -> Result<PathBuf> {
        let store = dir.join(normalize_declared_path(self.store));
        if !crate::protocol_files::resolves_inside(dir, &store)? {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: `store: {}` resolves outside the Protocol's folder through a symbolic \
                 link, and the step writes only inside it",
                self.store
            )));
        }
        let protected = crate::protocol_files::ProtectedTargets::scan(dir);
        for target in [
            dir.join(self.store),
            store.join(MODEL_FILE),
            store.join(RECORD_FILE),
        ] {
            if let Some(own) = protected.check(&target) {
                return Err(Error::ManifestValidation(format!(
                    "{NAME}: `store: {}` is a Protocol's {own}, and the step does not write over \
                     a spec or a version log",
                    self.store
                )));
            }
        }
        Ok(store)
    }

    fn run(&self, conn: &Connection, dir: &Path) -> Result<()> {
        let store = self.check_destination(dir)?;
        refuse_other_contents(&store, self.store)?;
        let table = quote_table_ref(self.table);
        let trained = trained_with(conn, &table, &format!("`table: {}`", self.table))?;

        let parent = store.parent().unwrap_or(dir);
        let io = |e: std::io::Error| failed(format!("write `store: {}`: {e}", self.store));
        std::fs::create_dir_all(parent).map_err(io)?;
        // Written whole in a folder beside the store, then moved in, so a failure leaves
        // the old one. The folder's name is new, so nothing already there is touched.
        let since = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
        let staged = parent.join(format!(
            ".model-store-{}-{}",
            std::process::id(),
            since.as_nanos()
        ));
        std::fs::create_dir(&staged).map_err(io)?;
        let written = self
            .write(conn, &table, trained, &staged.join("new"))
            .and_then(|()| self.replace(&staged, &store));
        // An earlier store that could not be put back stays where it was moved to.
        if store.exists() || !staged.join("old").exists() {
            let _ = std::fs::remove_dir_all(&staged);
        }
        written
    }

    /// Write the model and its record to `new`, a folder yet to be made.
    fn write(&self, conn: &Connection, table: &str, trained: Trained, new: &Path) -> Result<()> {
        let io = |e: std::io::Error| failed(format!("write `store: {}`: {e}", self.store));
        std::fs::create_dir(new).map_err(io)?;
        let model = new.join(MODEL_FILE);
        conn.execute_batch(&format!(
            "COPY (SELECT * FROM {table}) TO {} (FORMAT parquet)",
            sql_string_literal(&model.display().to_string())
        ))
        .map_err(|e| failed(format!("save `table: {}`: {e}", self.table)))?;
        let record = Record {
            format: FORMAT,
            trained,
            hash: measure_file(&model).map_err(io)?.1,
        };
        let mut text = serde_json::to_string_pretty(&record).expect("a record is JSON");
        text.push('\n');
        std::fs::write(new.join(RECORD_FILE), text).map_err(io)
    }

    /// Move `staged/new` to `store`, putting back the store it replaces if it cannot.
    fn replace(&self, staged: &Path, store: &Path) -> Result<()> {
        let io = |e: std::io::Error| failed(format!("write `store: {}`: {e}", self.store));
        let old = staged.join("old");
        let had_one = store.exists();
        if had_one {
            std::fs::rename(store, &old).map_err(io)?;
        }
        std::fs::rename(staged.join("new"), store).map_err(|e| {
            if had_one && std::fs::rename(&old, store).is_err() {
                return failed(format!(
                    "write `store: {}`: {e}; the earlier store is at {}",
                    self.store,
                    old.display()
                ));
            }
            io(e)
        })
    }
}

/// Refuse to replace anything at `store` but an empty folder or an earlier store.
fn refuse_other_contents(store: &Path, called: &str) -> Result<()> {
    let left = |why: &str| {
        Err(failed(format!(
            "`store: {called}` {why}; it is left as it is, so give the model a folder of its own"
        )))
    };
    let Ok(at) = std::fs::symlink_metadata(store) else {
        return Ok(());
    };
    if !at.is_dir() {
        return left("exists and is not a folder");
    }
    let entries: Vec<std::ffi::OsString> = std::fs::read_dir(store)
        .and_then(|entries| entries.collect::<std::io::Result<Vec<std::fs::DirEntry>>>())
        .map_err(|e| failed(format!("read `store: {called}`: {e}")))?
        .iter()
        .map(std::fs::DirEntry::file_name)
        .collect();
    if entries.is_empty() {
        return Ok(());
    }
    // Both files and nothing else, and the record this operator writes, whatever its
    // layout: a file of the same name something else wrote is not a store's.
    let is_store = entries.len() == 2
        && entries
            .iter()
            .all(|name| name == MODEL_FILE || name == RECORD_FILE)
        && std::fs::read_to_string(store.join(RECORD_FILE))
            .ok()
            .and_then(|text| serde_json::from_str::<Record>(&text).ok())
            .is_some();
    if !is_store {
        return left("holds files that are not a saved model");
    }
    Ok(())
}

impl Load<'_> {
    fn run(&self, conn: &Connection, dir: &Path) -> Result<()> {
        let called = format!("`from: {}`", self.from);
        let store: PathBuf = dir.join(normalize_declared_path(self.from));
        let record = std::fs::read_to_string(store.join(RECORD_FILE))
            .map_err(|e| failed(format!("{called} holds no saved model: {RECORD_FILE}: {e}")))?;
        // The layout first, so a later one is not reported as a malformed record.
        let format = serde_json::from_str::<serde_json::Value>(&record)
            .ok()
            .and_then(|r| r["format"].as_u64());
        if format.is_some_and(|f| f != u64::from(FORMAT)) {
            return Err(failed(format!(
                "{called} is laid out as format {}, and this arc reads format {FORMAT}",
                format.unwrap_or_default()
            )));
        }
        let record: Record = serde_json::from_str(&record).map_err(|e| {
            failed(format!(
                "{called}: {RECORD_FILE} is not a model's record: {e}"
            ))
        })?;
        let model = store.join(MODEL_FILE);
        let hash = measure_file(&model)
            .map_err(|e| failed(format!("{called}: {MODEL_FILE}: {e}")))?
            .1;
        let source = format!(
            "read_parquet({})",
            sql_string_literal(&model.display().to_string())
        );
        if hash != record.hash || trained_with(conn, &source, &called)? != record.trained {
            return Err(failed(format!(
                "{called}: {MODEL_FILE} is not the file {RECORD_FILE} records, so the store has \
                 changed since it was saved; save the model again"
            )));
        }
        let Trained {
            library,
            library_version,
        } = &record.trained;
        if library != self.library || library_version != self.library_version {
            return Err(failed(format!(
                "{called} was trained with {library} {library_version}, and the step asks for {} \
                 {}; train the model again, or ask for the version it has",
                self.library, self.library_version
            )));
        }
        if let (Some(schema), _) = split_table_ref(self.into) {
            conn.execute_batch(&format!(
                "CREATE SCHEMA IF NOT EXISTS {}",
                quote_ident(schema)
            ))
            .map_err(|e| failed(format!("create schema `{schema}`: {e}")))?;
        }
        conn.execute_batch(&format!(
            "CREATE OR REPLACE TABLE {} AS SELECT * FROM {source}",
            quote_table_ref(self.into)
        ))
        .map_err(|e| failed(format!("load into `{}`: {e}", self.into)))
    }
}

/// What a step from `with` acts on for each of its keys, for the catalogue's tests.
#[cfg(test)]
pub(super) fn plan(with: &Value) -> Result<serde_json::Value> {
    let cfg = ModelStoreConfig::parse(with)?;
    let work = cfg.work()?;
    Ok(serde_json::json!({
        "save": work.save.map(|s| serde_json::json!({ "table": s.table, "store": s.store })),
        "load": work.load.map(|l| serde_json::json!({
            "from": l.from,
            "into": l.into,
            "library": l.library,
            "library_version": l.library_version,
        })),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const MODEL: &str = "CREATE TABLE m AS SELECT 'naive_bayes' AS algorithm, 'kind' AS target, \
         'VARCHAR' AS target_type, class, 'size' AS feature, 'mean' AS parameter, \
         value::DOUBLE AS value, 'duckdb' AS library, 'v2.0.1' AS library_version \
         FROM (VALUES ('a', 0.1), ('b', 1e300)) v(class, value);";

    struct Bench {
        dir: tempfile::TempDir,
    }

    impl Bench {
        fn new() -> Self {
            let bench = Bench {
                dir: tempfile::tempdir().unwrap(),
            };
            bench.db().execute_batch(MODEL).unwrap();
            bench
        }

        fn db(&self) -> Connection {
            crate::scratch_duckdb::open(&self.dir.path().join("w.duckdb")).unwrap()
        }

        fn run(&self, with: &str) -> std::result::Result<(), String> {
            let env = HashMap::new();
            let mut ctx = crate::operator::tests::test_ctx(self.dir.path(), &env);
            let db = self.dir.path().join("w.duckdb");
            ctx.db_path = &db;
            ModelStore
                .run(&serde_yaml::from_str(with).unwrap(), &ctx)
                .map(drop)
                .map_err(|e| e.to_string())
        }

        fn load(&self, library: &str, version: &str) -> std::result::Result<(), String> {
            self.run(&format!(
                "from: models/m\ninto: back\nlibrary: {library}\nlibrary_version: {version}"
            ))
        }

        fn has_table(&self, name: &str) -> bool {
            self.db()
                .query_row(
                    "SELECT count(*) FROM duckdb_tables() WHERE table_name = ?",
                    [name],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap()
                == 1
        }
    }

    const SAVE: &str = "table: m\nstore: models/m";

    #[test]
    fn a_saved_model_loads_back_as_it_was() {
        let bench = Bench::new();
        bench.run(SAVE).unwrap();
        let record = std::fs::read(bench.dir.path().join("models/m/model.json")).unwrap();
        // Saving again replaces the store with the same bytes and leaves nothing beside it.
        bench.run(SAVE).unwrap();
        assert_eq!(
            std::fs::read(bench.dir.path().join("models/m/model.json")).unwrap(),
            record
        );
        assert_eq!(
            std::fs::read_dir(bench.dir.path().join("models"))
                .unwrap()
                .count(),
            1
        );
        bench.load("duckdb", "v2.0.1").unwrap();
        let differing: i64 = bench
            .db()
            .query_row(
                "SELECT count(*) FROM ((FROM m EXCEPT ALL FROM back) UNION ALL (FROM back EXCEPT ALL FROM m))",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(differing, 0);

        // A schema the database does not hold yet is made, as other operators make one.
        bench
            .run("from: models/m\ninto: kept.models\nlibrary: duckdb\nlibrary_version: v2.0.1")
            .unwrap();
        assert!(bench.has_table("models"));
    }

    #[test]
    fn a_model_of_another_library_or_version_is_not_loaded() {
        let bench = Bench::new();
        bench.run(SAVE).unwrap();
        for (library, version) in [("stats_duck", "v2.0.1"), ("duckdb", "v2.0.0")] {
            let err = bench.load(library, version).unwrap_err();
            assert!(
                err.contains("was trained with duckdb v2.0.1")
                    && err.contains(&format!("asks for {library} {version}")),
                "{err}"
            );
            assert!(!bench.has_table("back"));
        }
    }

    #[test]
    fn a_store_changed_since_it_was_saved_is_not_loaded() {
        let bench = Bench::new();
        let at = |name: &str| bench.dir.path().join("models/m").join(name);
        bench.run(SAVE).unwrap();
        let record = std::fs::read_to_string(at("model.json")).unwrap();
        // The record made to claim another version, which the model itself denies.
        std::fs::write(at("model.json"), record.replace("v2.0.1", "v9.9.9")).unwrap();
        let err = bench.load("duckdb", "v9.9.9").unwrap_err();
        assert!(err.contains("has changed since it was saved"), "{err}");
        std::fs::write(
            at("model.json"),
            record.replace("\"format\": 1", "\"format\": 2"),
        )
        .unwrap();
        let err = bench.load("duckdb", "v2.0.1").unwrap_err();
        assert!(
            err.contains("format 2, and this arc reads format 1"),
            "{err}"
        );
        // Another model under the record of this one.
        std::fs::write(at("model.json"), &record).unwrap();
        bench
            .db()
            .execute_batch(&format!(
                "COPY (SELECT * REPLACE (value + 1 AS value) FROM m) TO '{}' (FORMAT parquet)",
                at("model.parquet").display()
            ))
            .unwrap();
        let err = bench.load("duckdb", "v2.0.1").unwrap_err();
        assert!(err.contains("has changed since it was saved"), "{err}");
        assert!(!bench.has_table("back"));
    }

    #[test]
    fn a_table_that_is_no_model_is_not_saved() {
        let bench = Bench::new();
        for (make, says) in [
            ("CREATE OR REPLACE TABLE t AS SELECT 1 AS x", "algorithm"),
            ("CREATE OR REPLACE TABLE t AS FROM m LIMIT 0", "has no rows"),
            (
                "CREATE OR REPLACE TABLE t AS FROM m UNION ALL SELECT * REPLACE ('v1' AS library_version) FROM m",
                "one library and one version",
            ),
        ] {
            bench.db().execute_batch(make).unwrap();
            let err = bench.run("table: t\nstore: models/t").unwrap_err();
            assert!(
                err.contains("holds no model") && err.contains(says),
                "{err}"
            );
            assert!(!bench.dir.path().join("models/t").exists());
        }
    }

    #[test]
    fn a_folder_that_is_no_store_is_left_as_it_is() {
        let bench = Bench::new();
        let store = bench.dir.path().join("models/m");
        // The last two are named as a store's files are, and something else wrote them.
        for files in [
            &["notes.txt"][..],
            &["model.parquet"],
            &["model.json"],
            &["model.json", "model.parquet"],
        ] {
            std::fs::create_dir_all(&store).unwrap();
            for file in files {
                std::fs::write(store.join(file), "{\"kept\": true}").unwrap();
            }
            let err = bench.run(SAVE).unwrap_err();
            assert!(
                err.contains("holds files that are not a saved model"),
                "{files:?}: {err}"
            );
            for file in files {
                assert_eq!(
                    std::fs::read_to_string(store.join(file)).unwrap(),
                    "{\"kept\": true}",
                    "{files:?}"
                );
            }
            std::fs::remove_dir_all(&store).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_cannot_carry_the_store_outside_the_protocol() {
        let bench = Bench::new();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), bench.dir.path().join("models")).unwrap();
        let err = bench.run(SAVE).unwrap_err();
        assert!(err.contains("outside the Protocol"), "{err}");
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_step_names_a_whole_save_or_a_whole_load() {
        for (with, says) in [
            ("{}", "names no model"),
            ("table: m", "both `table` and `store`"),
            ("from: s\ninto: t", "needs all of"),
            (
                "from: s\ninto: t\nlibrary: duckdb\nlibrary_version: ''",
                "`library_version` is empty",
            ),
            ("table: m\nstore: ../s", ".."),
            (
                "table: m\nstore: s\nfrom: ./s/\ninto: t\nlibrary: a\nlibrary_version: b",
                "which the step reads",
            ),
            (
                "table: m\nstore: s\nfrom: r\ninto: main.M\nlibrary: a\nlibrary_version: b",
                "different table",
            ),
        ] {
            let err = ModelStoreConfig::parse(&serde_yaml::from_str(with).unwrap())
                .unwrap_err()
                .to_string();
            assert!(err.contains(says), "{with}: {err}");
        }
    }
}
