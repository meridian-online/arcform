//! `ducklake_write` — the step that ends a Protocol by publishing its tables into a
//! DuckLake catalogue held in object storage, as one snapshot.
//!
//! DuckLake writes the data: each table is upserted on its key, so a snapshot records
//! only the rows that changed and an unchanged rebuild commits nothing. Each table's
//! Frictionless descriptor goes into the lake's `meta` schema in the same snapshot.
//! The building blocks are in [`crate::lake`]; this module is the step around them.
//!
//! # Live or local
//!
//! The write credential comes from the run's secret resolution order: process
//! environment, explicit `--secrets-stdin`/`--secrets-file`, then the manifest's `dotenv:`
//! files. With every variable set, the step publishes
//! into the live lake. With any unset, it publishes into a lake of its own at
//! `local_catalog`, whose data sits beside it, and the run stays green, saying which
//! variables the live lake needs. `arc run --publish` (which sets
//! `ARC_PUBLISH=required`) makes a missing credential fail the step instead.
//!
//! A live publish also queues the run's record for upload to `<runs><run_id>.json`
//! (`runs` defaults to `runs/`) once the run ends (see [`crate::lake::queue_run_log_upload`]); the snapshot's
//! commit metadata names that address.
//!
//! No credential value ever reaches a report, a log line or an error: values are
//! only spliced into the DuckDB secret statement, whose own errors are not passed on,
//! and the object-store client, whose errors name only keys.

use std::path::Path;
#[cfg(feature = "http-fetch")]
use std::path::PathBuf;
#[cfg(feature = "http-fetch")]
use std::sync::Arc;

use serde::Deserialize;
#[cfg(feature = "http-fetch")]
use serde::Serialize;
#[cfg(feature = "http-fetch")]
use serde_json::json;
use serde_yaml::Value;
#[cfg(feature = "http-fetch")]
use sha2::{Digest, Sha256};

#[cfg(feature = "http-fetch")]
use super::sql_string_literal;
use super::{OpAssets, OpContext, Operator};
use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
#[cfg(feature = "http-fetch")]
use crate::lake::commit::{CommitOutcome, TableChange, TableInput};
#[cfg(feature = "http-fetch")]
use crate::lake::meta::table_descriptor;
use crate::lake::meta::{META_SCHEMA, OnDescriptorChange};
#[cfg(feature = "http-fetch")]
use crate::lake::publish::{
    ExtraFile, Lake, PublishRequest, Published, UploadedObject, publish, publish_with_landing,
};
#[cfg(feature = "http-fetch")]
use crate::lake::store::{DirStore, ObjectStore, S3Store};
#[cfg(feature = "http-fetch")]
use crate::runner::{PUBLISH_ENV, RUN_ID_ENV};

pub(super) struct DucklakeWrite;

const NAME: &str = "ducklake_write";

/// How many times a publish is tried when another writer wins.
const MAX_ATTEMPTS: u32 = 5;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct DucklakeWriteConfig {
    /// The bucket's public base address, ending in `/`.
    public_base: String,
    /// The catalogue's key under `public_base`.
    catalog: String,
    /// The data files' key prefix; the persisted data path is `public_base + data_path`.
    data_path: String,
    /// The local fallback catalogue, relative to the Protocol.
    local_catalog: String,
    tables: Vec<TableConfig>,
    #[serde(default)]
    files: Vec<FileConfig>,
    /// The key prefix, ending in `/`, the run log is uploaded under.
    #[serde(default = "default_runs")]
    runs: String,
    /// Optional compact ReferenceIndex v1 built and uploaded after a live publish.
    #[serde(default)]
    reference_index: Option<ReferenceIndexStepConfig>,
    credential: CredentialConfig,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct ReferenceIndexStepConfig {
    /// Object key in the bucket. Omitted: `reference-index.json.gz` beside `catalog`.
    #[serde(default)]
    key: Option<String>,
    /// Optional YAML or JSON policy file, relative to the Protocol directory.
    #[serde(default)]
    config: Option<String>,
    /// Read catalogue and Parquet copies through the edge cache instead of origin.
    #[serde(default)]
    no_bypass_edge: bool,
    /// Upload even when the remote object's SHA-256 and cache policy already match.
    #[serde(default)]
    force: bool,
}

impl ReferenceIndexStepConfig {
    fn resolved_key(&self, catalog: &str) -> String {
        if let Some(key) = &self.key {
            return key.clone();
        }
        let trimmed = catalog.trim_matches('/');
        match trimmed.rsplit_once('/') {
            Some((parent, _)) if !parent.is_empty() => {
                format!("{parent}/reference-index.json.gz")
            }
            _ => "reference-index.json.gz".to_string(),
        }
    }
}

fn default_runs() -> String {
    "runs/".into()
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct TableConfig {
    /// `table` (schema `main`) or `schema.table`.
    table: String,
    /// The Parquet file whose rows the table takes, relative to the Protocol.
    from: String,
    /// The columns rows are matched on. Omitted: the descriptor's `primaryKey`.
    #[serde(default)]
    key: Option<Vec<String>>,
    /// The table's Frictionless descriptor, relative to the Protocol.
    descriptor: String,
    /// The key the readable download copy of `from` is uploaded to.
    #[serde(default)]
    readable_copy: Option<String>,
    #[serde(default)]
    on_schema_change: OnSchemaChange,
    #[serde(default)]
    on_descriptor_change: OnDescriptorChange,
}

#[derive(Deserialize, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
#[serde(rename_all = "lowercase")]
enum OnSchemaChange {
    #[default]
    Fail,
    Replace,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct FileConfig {
    /// A file, or a directory ending in `/`, relative to the Protocol.
    from: String,
    /// The key, or for a directory a key prefix ending in `/`.
    to: String,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
#[serde(rename_all = "lowercase")]
enum CredentialKind {
    R2,
    S3,
}

impl CredentialKind {
    /// The URL scheme DuckDB reads and writes this kind of store through, and the
    /// scope of its secret.
    fn scheme(self) -> &'static str {
        match self {
            CredentialKind::R2 => "r2",
            CredentialKind::S3 => "s3",
        }
    }
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct CredentialConfig {
    #[serde(rename = "type")]
    kind: CredentialKind,
    bucket: String,
    env: CredentialEnv,
}

/// Each secret parameter's environment variable. The manifest names variables and
/// never holds a value.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct CredentialEnv {
    key_id: String,
    secret: String,
    /// `r2` only.
    #[serde(default)]
    account_id: Option<String>,
    /// `s3` only: the endpoint's URL.
    #[serde(default)]
    endpoint: Option<String>,
    /// `s3` only.
    #[serde(default)]
    region: Option<String>,
}

/// The credential's values, resolved from the environment.
#[cfg_attr(test, derive(Clone))]
struct Resolved {
    kind: CredentialKind,
    bucket: String,
    key_id: String,
    secret: String,
    /// The account id (`r2`) or the endpoint URL (`s3`).
    location: String,
    /// `s3` only.
    region: String,
}

fn invalid(msg: impl std::fmt::Display) -> Error {
    Error::ManifestValidation(format!("{NAME}: {msg}"))
}

/// A run-time failure; the runner writes the step's name into it.
fn failed(msg: impl std::fmt::Display) -> Error {
    Error::StepFailed {
        step: String::new(),
        code: 1,
        stderr: format!("{NAME}: {msg}"),
    }
}

/// A store key: relative, with no `..` part, no backslash and no scheme.
fn check_key(field: &str, key: &str) -> Result<()> {
    let unsafe_key = key.is_empty()
        || key.starts_with('/')
        || key.contains('\\')
        || key.contains("://")
        || key.split('/').any(|part| part == "..");
    if unsafe_key {
        return Err(invalid(format!(
            "`{field}: {key}` must be a relative key, without `..`, under the lake's public base"
        )));
    }
    Ok(())
}

/// A file object key: relative, no leading/trailing `/`, no empty segment, `.` or `..`.
fn check_file_key(field: &str, key: &str) -> Result<()> {
    check_key(field, key)?;
    if key.ends_with('/')
        || key
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(invalid(format!(
            "`{field}: {key}` must be a relative file key without trailing `/`, empty segments, `.` or `..`"
        )));
    }
    Ok(())
}

/// https, or plain http to this machine (for tests), ending in `/`.
fn check_public_base(base: &str) -> Result<()> {
    let refuse = || {
        invalid(format!(
            "`public_base: {base}` must be an https address ending in `/` (plain http only \
             for 127.0.0.1 or localhost)"
        ))
    };
    let url = url::Url::parse(base).map_err(|_| refuse())?;
    let local = matches!(url.host_str(), Some("127.0.0.1" | "localhost"));
    let scheme_ok = url.scheme() == "https" || (url.scheme() == "http" && local);
    if !scheme_ok
        || !base.ends_with('/')
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(refuse());
    }
    Ok(())
}

/// `schema.table` → its parts; one part is a table in `main`.
fn split_table(table: &str) -> Option<(&str, &str)> {
    let (schema, name) = table.split_once('.').unwrap_or(("main", table));
    let valid = |part: &str| !part.is_empty() && !part.contains('.');
    (valid(schema) && valid(name)).then_some((schema, name))
}

impl DucklakeWriteConfig {
    fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone())
            .map_err(|e| invalid(format!("invalid `with:` config: {e}")))?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        check_public_base(&self.public_base)?;
        check_key("catalog", &self.catalog)?;
        check_key("data_path", &self.data_path)?;
        check_key("runs", &self.runs)?;
        if !self.runs.ends_with('/') {
            return Err(invalid(format!(
                "`runs: {}` must be a key prefix ending in `/`",
                self.runs
            )));
        }
        if Path::new(&self.local_catalog).file_name().is_none() {
            return Err(invalid(format!(
                "`local_catalog: {}` must name a catalogue file",
                self.local_catalog
            )));
        }
        if self.tables.is_empty() {
            return Err(invalid("`tables` names no table to publish"));
        }
        for t in &self.tables {
            let (schema, _) = split_table(&t.table).ok_or_else(|| {
                invalid(format!(
                    "`table: {}` must be `table` or `schema.table`",
                    t.table
                ))
            })?;
            if schema.eq_ignore_ascii_case(META_SCHEMA) {
                return Err(invalid(format!(
                    "`table: {}` is in the schema `{META_SCHEMA}`, which is reserved for the \
                     lake's descriptors",
                    t.table
                )));
            }
            if let Some(copy) = &t.readable_copy {
                check_key("readable_copy", copy)?;
            }
        }
        for f in &self.files {
            check_key("files.to", &f.to)?;
        }
        if let Some(ri) = &self.reference_index {
            let key = ri.resolved_key(&self.catalog);
            check_file_key("reference_index.key", &key)?;
            if let Some(cfg_path) = &ri.config
                && cfg_path.trim().is_empty()
            {
                return Err(invalid("`reference_index.config` must not be empty"));
            }
        }
        self.check_keys_apart()?;
        self.check_out_of_the_data_path()?;
        self.credential.validate()
    }

    /// DuckLake's orphan cleanup deletes what it does not know under the data path,
    /// so the catalogue, run logs, pinned copies and reference index stay out of it.
    fn check_out_of_the_data_path(&self) -> Result<()> {
        let data = self.data_prefix();
        let mut owned: Vec<(&str, String)> = vec![
            ("catalog", self.catalog.clone()),
            ("catalog", pinned_prefix(&self.catalog)),
            ("runs", self.runs.clone()),
        ];
        if let Some(ri) = &self.reference_index {
            owned.push(("reference_index.key", ri.resolved_key(&self.catalog)));
        }
        for (field, key) in owned {
            if key.starts_with(&data) {
                return Err(invalid(format!(
                    "`{field}: {key}` falls under `data_path: {data}`, where DuckLake's \
                     cleanup could delete it"
                )));
            }
        }
        Ok(())
    }

    /// A readable copy, `files.to`, or `reference_index.key` must not land on the
    /// lake's own objects: the catalogue, the data path, the pinned catalogue prefix
    /// or the run logs. Equal, under a prefix, or a prefix of one all collide.
    fn check_keys_apart(&self) -> Result<()> {
        // (field, value, is a prefix)
        let mut owned: Vec<(&str, String, bool)> = vec![
            ("catalog", self.catalog.clone(), false),
            ("data_path", self.data_prefix(), true),
            ("catalog", pinned_prefix(&self.catalog), true),
            ("runs", self.runs.clone(), true),
        ];
        if let Some(ri) = &self.reference_index {
            let ri_key = ri.resolved_key(&self.catalog);
            for (other, value, is_prefix) in &owned {
                let hit = if *is_prefix {
                    ri_key.starts_with(value.as_str())
                } else {
                    ri_key == *value
                };
                if hit {
                    return Err(invalid(format!(
                        "`reference_index.key: {ri_key}` collides with the lake's own `{other}: {value}`; \
                         keep the reference index apart from it"
                    )));
                }
            }
            owned.push(("reference_index.key", ri_key, false));
        }
        // (field, key, whether the key may also be a folder's prefix)
        let mut keys: Vec<(&str, &str, bool)> = Vec::new();
        for t in &self.tables {
            if let Some(c) = &t.readable_copy {
                keys.push(("readable_copy", c, false));
            }
        }
        for f in &self.files {
            keys.push(("files.to", &f.to, true));
        }
        for (field, key, may_be_folder) in keys {
            // A `files.to` without a trailing `/` may be a file or a folder's prefix.
            let mut variants = vec![key.to_string()];
            if may_be_folder && !key.ends_with('/') {
                variants.push(format!("{key}/"));
            }
            for (other, value, is_prefix) in &owned {
                let hit = variants.iter().any(|v| {
                    let under = if *is_prefix {
                        v.starts_with(value.as_str())
                    } else {
                        v == value
                    };
                    under || (v.ends_with('/') && value.starts_with(v.as_str()))
                });
                if hit {
                    return Err(invalid(format!(
                        "`{field}: {key}` collides with the lake's own `{other}: {value}`; \
                         keep copies and files apart from it"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Each table's file and the key its readable copy is uploaded to, for the
    /// tables that name one.
    #[cfg(any(feature = "http-fetch", test))]
    fn readable_copies(&self, dir: &Path) -> Vec<(std::path::PathBuf, String)> {
        self.tables
            .iter()
            .filter_map(|t| {
                t.readable_copy
                    .as_ref()
                    .map(|key| (dir.join(&t.from), key.clone()))
            })
            .collect()
    }

    /// Each extra file and the key it is uploaded to.
    #[cfg(any(feature = "http-fetch", test))]
    fn extra_files(&self, dir: &Path) -> Vec<(std::path::PathBuf, String)> {
        self.files
            .iter()
            .map(|f| (dir.join(&f.from), f.to.clone()))
            .collect()
    }

    /// Refuse any local fallback destination (`local_catalog`, each `readable_copy`, and
    /// each expanded `files[].to` under `local_catalog`'s parent folder) that would write
    /// over a spec or version log. Live publishes write those keys to remote object
    /// storage and do not call this.
    #[cfg(feature = "http-fetch")]
    fn check_local_destinations(&self, dir: &Path) -> Result<()> {
        let catalog = dir.join(&self.local_catalog);
        let folder = catalog.parent().unwrap_or(dir);
        let protected = crate::protocol_files::ProtectedTargets::scan(dir);
        if let Some(own) = protected.check(&catalog) {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: `local_catalog: {}` is a Protocol's {own}, and the step does not write \
                 over a spec or a version log",
                self.local_catalog
            )));
        }
        for (_, key) in self.readable_copies(dir) {
            if let Some(own) = protected.check(&folder.join(&key)) {
                return Err(Error::ManifestValidation(format!(
                    "{NAME}: `readable_copy: {key}` is a Protocol's {own}, and the step does not \
                     write over a spec or a version log"
                )));
            }
        }
        for (from, to) in self.extra_files(dir) {
            let extra = ExtraFile { from, to };
            for (_, key) in crate::lake::publish::expand(&extra)? {
                if let Some(own) = protected.check(&folder.join(&key)) {
                    return Err(Error::ManifestValidation(format!(
                        "{NAME}: `files.to: {key}` is a Protocol's {own}, and the step does not \
                         write over a spec or a version log"
                    )));
                }
            }
        }
        Ok(())
    }

    /// The key the run log is uploaded to.
    fn log_key(&self, run_id: &str) -> String {
        format!("{}{run_id}.json", self.runs)
    }

    /// The data prefix, ending in `/`.
    fn data_prefix(&self) -> String {
        let mut prefix = self.data_path.clone();
        if !prefix.ends_with('/') {
            prefix.push('/');
        }
        prefix
    }

    /// The live lake, in the credential's bucket. The write path's scheme is the
    /// credential's type, since DuckDB applies a secret only within its scope: an
    /// `r2` secret covers `r2://` and an `s3` secret `s3://`.
    #[cfg(feature = "http-fetch")]
    fn live_lake(&self, credential: &Resolved) -> Lake {
        let data_prefix = self.data_prefix();
        Lake {
            catalog_key: self.catalog.clone(),
            data_path: format!("{}{data_prefix}", self.public_base),
            write_path: format!(
                "{}://{}/{data_prefix}",
                credential.kind.scheme(),
                credential.bucket
            ),
            data_prefix,
            pinned_prefix: Some(pinned_prefix(&self.catalog)),
        }
    }
}

impl TableConfig {
    /// The columns rows are matched on: `key`, or when it is left out the
    /// descriptor's `primaryKey`, as the schema says.
    #[cfg(any(feature = "http-fetch", test))]
    fn match_key(&self, primary_key: &[String]) -> Vec<String> {
        self.key.clone().unwrap_or_else(|| primary_key.to_vec())
    }
}

/// What a step from `with` acts on for each key: the files it uploads and their
/// keys, each table's match key, and the credential's values, with `lookup` standing
/// in for the environment and `primary_key` for each descriptor's. For the test that
/// holds a key left out to taking no value.
#[cfg(test)]
pub(super) fn plan(
    with: &Value,
    dir: &Path,
    primary_key: &[String],
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<serde_json::Value> {
    let cfg = DucklakeWriteConfig::parse(with)?;
    let credential = cfg
        .credential
        .resolve(lookup)
        .map_err(|missing| invalid(format!("unset: {}", missing.join(", "))))?;
    Ok(serde_json::json!({
        // By file, so a copy left out of one table leaves the others where they were.
        "readable_copies": cfg
            .readable_copies(dir)
            .into_iter()
            .map(|(from, key)| (from.display().to_string(), serde_json::json!(key)))
            .collect::<serde_json::Map<_, _>>(),
        "files": cfg.extra_files(dir),
        "tables": cfg.tables.iter().map(|t| serde_json::json!({
            "key": t.match_key(primary_key),
        })).collect::<Vec<_>>(),
        "credential": {
            "bucket": credential.bucket,
            "key_id": credential.key_id,
            "secret": credential.secret,
            "location": credential.location,
            "region": credential.region,
        },
    }))
}

/// `catalog/open.ducklake` → `catalog/open-`.
fn pinned_prefix(catalog: &str) -> String {
    format!("{}-", catalog.strip_suffix(".ducklake").unwrap_or(catalog))
}

impl CredentialConfig {
    fn validate(&self) -> Result<()> {
        if self.bucket.is_empty() {
            return Err(invalid("`credential.bucket` is empty"));
        }
        let needs: &[(&str, &Option<String>)] = match self.kind {
            CredentialKind::R2 => &[("account_id", &self.env.account_id)],
            CredentialKind::S3 => &[
                ("endpoint", &self.env.endpoint),
                ("region", &self.env.region),
            ],
        };
        for (param, var) in needs {
            let Some(var) = var.as_deref().filter(|s| !s.is_empty()) else {
                return Err(invalid(format!(
                    "`credential.env.{param}` must name a variable for a credential of type `{}`",
                    self.kind.scheme()
                )));
            };
            if !crate::secrets::is_env_var_name(var) {
                return Err(invalid(format!(
                    "`credential.env.{param}` must be an environment-variable name matching [A-Za-z_][A-Za-z0-9_]*"
                )));
            }
        }
        if self.env.key_id.is_empty() || self.env.secret.is_empty() {
            return Err(invalid("`credential.env` names an empty variable"));
        }
        if !crate::secrets::is_env_var_name(&self.env.key_id) {
            return Err(invalid(
                "`credential.env.key_id` must be an environment-variable name matching [A-Za-z_][A-Za-z0-9_]*",
            ));
        }
        if !crate::secrets::is_env_var_name(&self.env.secret) {
            return Err(invalid(
                "`credential.env.secret` must be an environment-variable name matching [A-Za-z_][A-Za-z0-9_]*",
            ));
        }
        Ok(())
    }

    /// The variables this credential reads, in manifest order.
    fn variables(&self) -> Vec<&str> {
        let mut vars = vec![self.env.key_id.as_str(), self.env.secret.as_str()];
        match self.kind {
            CredentialKind::R2 => vars.extend(self.env.account_id.as_deref()),
            CredentialKind::S3 => {
                vars.extend(self.env.endpoint.as_deref());
                vars.extend(self.env.region.as_deref());
            }
        }
        vars
    }

    /// Every value, or the names of the variables unset or empty.
    fn resolve(
        &self,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> std::result::Result<Resolved, Vec<String>> {
        let vars = self.variables();
        let mut values = Vec::with_capacity(vars.len());
        let mut missing = Vec::new();
        for var in &vars {
            match lookup(var).filter(|v| !v.is_empty()) {
                Some(v) => values.push(v),
                None => missing.push((*var).to_string()),
            }
        }
        if !missing.is_empty() {
            return Err(missing);
        }
        let mut values = values.into_iter();
        let mut next = || values.next().expect("one value per variable");
        let (key_id, secret, location) = (next(), next(), next());
        let region = match self.kind {
            CredentialKind::R2 => "auto".to_string(),
            CredentialKind::S3 => next(),
        };
        Ok(Resolved {
            kind: self.kind,
            bucket: self.bucket.clone(),
            key_id,
            secret,
            location,
            region,
        })
    }
}

#[cfg(feature = "http-fetch")]
impl Resolved {
    fn store(&self) -> Result<S3Store> {
        match self.kind {
            CredentialKind::R2 => {
                S3Store::r2(&self.location, &self.bucket, &self.key_id, &self.secret)
            }
            CredentialKind::S3 => S3Store::new(
                &self.location,
                &self.bucket,
                &self.region,
                &self.key_id,
                &self.secret,
            ),
        }
        .map_err(|e| failed(format!("the object store: {e}")))
    }

    /// The DuckDB secret letting DuckLake read and write the lake's data through
    /// the write path (`r2://` or `s3://`). Temporary: it dies with the commit's in-memory DuckDB.
    fn secret_sql(&self) -> String {
        let common = format!(
            "KEY_ID {}, SECRET {}",
            sql_string_literal(&self.key_id),
            sql_string_literal(&self.secret)
        );
        match self.kind {
            CredentialKind::R2 => format!(
                "CREATE TEMPORARY SECRET arc_ducklake_write (TYPE r2, {common}, ACCOUNT_ID {});",
                sql_string_literal(&self.location)
            ),
            CredentialKind::S3 => {
                let (host, ssl) = match self.location.split_once("://") {
                    Some(("http", rest)) => (rest, false),
                    Some((_, rest)) => (rest, true),
                    None => (self.location.as_str(), true),
                };
                format!(
                    "CREATE TEMPORARY SECRET arc_ducklake_write (TYPE s3, {common}, ENDPOINT {}, \
                     REGION {}, URL_STYLE 'path', USE_SSL {ssl});",
                    sql_string_literal(host.trim_end_matches('/')),
                    sql_string_literal(&self.region)
                )
            }
        }
    }
}

/// One table, read and checked, ready to commit.
#[cfg(feature = "http-fetch")]
struct Prepared {
    input: TableInput,
    /// The input's row count.
    rows: u64,
}

/// A Parquet file's column names and row count.
#[cfg(feature = "http-fetch")]
fn parquet_shape(path: &Path) -> Result<(Vec<String>, u64)> {
    let context = |what: &str| {
        let what = format!("{what} {}", path.display());
        move |e: duckdb::Error| failed(format!("{what}: {e}"))
    };
    let conn = crate::scratch_duckdb::open_in_memory().map_err(context("open duckdb for"))?;
    let file = sql_string_literal(&path.display().to_string());
    let mut stmt = conn
        .prepare(&format!("DESCRIBE SELECT * FROM read_parquet({file})"))
        .map_err(context("read the columns of"))?;
    let columns = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .and_then(|rows| rows.collect::<duckdb::Result<Vec<_>>>())
        .map_err(context("read the columns of"))?;
    let rows: i64 = conn
        .query_row(
            &format!("SELECT count(*) FROM read_parquet({file})"),
            [],
            |r| r.get(0),
        )
        .map_err(context("count the rows of"))?;
    Ok((columns, u64::try_from(rows).unwrap_or(0)))
}

#[cfg(feature = "http-fetch")]
fn prepare(dir: &Path, t: &TableConfig) -> Result<Prepared> {
    let parquet = dir.join(&t.from);
    if !parquet.is_file() {
        return Err(failed(format!(
            "`{}`, the input of table '{}', does not exist",
            t.from, t.table
        )));
    }
    let descriptor_path = dir.join(&t.descriptor);
    let descriptor: serde_json::Value = std::fs::read(&descriptor_path)
        .map_err(|e| failed(format!("read the descriptor `{}`: {e}", t.descriptor)))
        .and_then(|bytes| {
            serde_json::from_slice(&bytes).map_err(|e| {
                failed(format!(
                    "the descriptor `{}` is not JSON: {e}",
                    t.descriptor
                ))
            })
        })?;
    let (columns, rows) = parquet_shape(&parquet)?;
    let descriptor = table_descriptor(&t.table, &descriptor, &columns)?;
    let key = t.match_key(&descriptor.key);
    Ok(Prepared {
        input: TableInput {
            table: t.table.clone(),
            parquet,
            descriptor,
            key,
            replace_on_schema_change: t.on_schema_change == OnSchemaChange::Replace,
            on_descriptor_change: t.on_descriptor_change,
        },
        rows,
    })
}

/// A private working folder for one publish, removed when dropped.
#[cfg(feature = "http-fetch")]
struct Work(PathBuf);

#[cfg(feature = "http-fetch")]
impl Work {
    fn new() -> Result<Self> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("arc-ducklake-write-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&path)
            .map_err(|e| failed(format!("create {}: {e}", path.display())))?;
        Ok(Work(path))
    }
}

#[cfg(feature = "http-fetch")]
impl Drop for Work {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Reference-index update summary recorded in the live publish report.
#[derive(Serialize)]
#[cfg(feature = "http-fetch")]
struct ReferenceIndexReport {
    key: String,
    /// `uploaded` or `unchanged`.
    status: &'static str,
    datasets: usize,
    filters: usize,
    bytes: u64,
    sha256: String,
}

/// What the step reports, in the run log.
#[derive(Serialize)]
#[cfg(feature = "http-fetch")]
struct Report {
    /// `live` or `local`.
    target: &'static str,
    snapshot_id: i64,
    committed: bool,
    attempts: u32,
    tables: Vec<TableChange>,
    uploaded: Vec<UploadedObject>,
    /// Readable copies and extra files not uploaded because the object already held
    /// their bytes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unchanged: Vec<String>,
    /// Readable copies and extra files skipped because a newer snapshot changed their
    /// table.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    superseded: Vec<String>,
    /// The data and delete files this snapshot added, by store key.
    data_files: Vec<String>,
    pinned_catalog: Option<String>,
    /// Live only: where the run's record is uploaded when the run ends.
    #[serde(skip_serializing_if = "Option::is_none")]
    run_log: Option<String>,
    /// Live only: reference-index update outcome when `reference_index:` is configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    reference_index: Option<ReferenceIndexReport>,
    /// Local only: the variables the live lake needs.
    #[serde(skip_serializing_if = "Option::is_none")]
    missing_credential: Option<Vec<String>>,
}

#[cfg(feature = "http-fetch")]
impl Report {
    fn new(target: &'static str, lake: &Lake, published: Published) -> Self {
        Report {
            target,
            snapshot_id: published.outcome.snapshot_id,
            committed: published.outcome.committed,
            attempts: published.attempts,
            tables: published.outcome.tables,
            uploaded: published.uploaded,
            unchanged: published.unchanged,
            superseded: published.superseded,
            data_files: published
                .outcome
                .new_files
                .iter()
                .map(|f| format!("{}{f}", lake.data_prefix))
                .collect(),
            pinned_catalog: published.pinned_catalog,
            run_log: None,
            reference_index: None,
            missing_credential: None,
        }
    }
}

/// Everything one publish needs, whichever lake it goes to.
#[cfg(feature = "http-fetch")]
struct Job<'a> {
    cfg: &'a DucklakeWriteConfig,
    dir: &'a Path,
    prepared: Vec<Prepared>,
    run_id: Option<String>,
    /// The target the run was pointed at (`ARC_TARGET`), named in the commit's metadata.
    target: Option<String>,
}

#[cfg(feature = "http-fetch")]
impl Job<'_> {
    fn inputs(&self) -> Vec<TableInput> {
        self.prepared.iter().map(|p| p.input.clone()).collect()
    }

    fn readable(&self) -> Vec<(PathBuf, String)> {
        self.cfg.readable_copies(self.dir)
    }

    fn extra(&self) -> Vec<ExtraFile> {
        self.cfg
            .extra_files(self.dir)
            .into_iter()
            .map(|(from, to)| ExtraFile { from, to })
            .collect()
    }

    /// The snapshot's commit info: the run, its log, each table with its row
    /// count, and each readable copy this publish means to serve, by address with its
    /// length and sha256. The copies land with the snapshot, so a publish that fails
    /// after its snapshot lands, and leaves no report in its record, still says what
    /// it uploaded (see [`crate::lake::descriptor`]).
    fn commit_info(&self, run_log: Option<String>) -> Result<serde_json::Value> {
        // A local publish serves nothing at `public_base`, so it names no copy there.
        let readable = if run_log.is_some() {
            self.readable()
        } else {
            Vec::new()
        };
        let copies = readable
            .into_iter()
            .map(|(file, key)| {
                let (bytes, sha256) = file_digest(&file)?;
                Ok(json!({
                    "url": format!("{}{key}", self.cfg.public_base),
                    "bytes": bytes,
                    "sha256": sha256,
                }))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut info = json!({
            "op": NAME,
            "run_id": self.run_id,
            "run_log": run_log,
            "tables": self.prepared.iter().map(|p| json!({
                // As `meta.descriptors` names it: a table given without a schema is `main`'s.
                "table": if p.input.table.contains('.') {
                    p.input.table.clone()
                } else {
                    format!("main.{}", p.input.table)
                },
                "rows": p.rows,
            })).collect::<Vec<_>>(),
            "copies": copies,
        });
        // Only a run on a target names one, so a run on none commits what it did before.
        if let Some(target) = &self.target {
            info["target"] = json!(target);
        }
        Ok(info)
    }

    fn publish(
        &self,
        store: &dyn ObjectStore,
        lake: &Lake,
        secret_sql: Option<&str>,
        work: &Path,
        run_log: Option<String>,
    ) -> Result<Published> {
        publish(
            store,
            &PublishRequest {
                lake,
                secret_sql,
                work,
                tables: &self.inputs(),
                readable: &self.readable(),
                extra: &self.extra(),
                commit_info: &self.commit_info(run_log)?,
                max_attempts: MAX_ATTEMPTS,
            },
        )
    }

    /// The local lake: a catalogue at `local_catalog`, its data in the folder beside
    /// it, so the contributor can attach it and query what the run built, offline.
    fn local(&self, missing: Vec<String>) -> Result<Report> {
        let catalog = self.dir.join(&self.cfg.local_catalog);
        let name = catalog
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| failed("`local_catalog` must name a catalogue file"))?
            .to_string();
        let folder = catalog.parent().unwrap_or(self.dir);
        std::fs::create_dir_all(folder)
            .map_err(|e| failed(format!("create {}: {e}", folder.display())))?;
        let folder = std::path::absolute(folder)
            .map_err(|e| failed(format!("resolve {}: {e}", folder.display())))?;
        let data_prefix = format!("{name}.files/");
        let data_path = format!("{}/{data_prefix}", folder.display());
        // No reader fetches the local catalogue by a pinned address, so it pins none.
        let lake = Lake {
            catalog_key: name.clone(),
            write_path: data_path.clone(),
            data_path,
            data_prefix,
            pinned_prefix: None,
        };
        let store = DirStore::new(&folder);
        let work = Work::new()?;
        let published = self.publish(&store, &lake, None, &work.0, None)?;
        eprintln!(
            "{NAME}: published locally to {}; the live lake needs {} set",
            self.cfg.local_catalog,
            missing.join(", ")
        );
        let mut report = Report::new("local", &lake, published);
        report.missing_credential = Some(missing);
        Ok(report)
    }

    /// The live lake, with the resolved credential.
    fn live(&self, credential: &Resolved) -> Result<Report> {
        let store: Arc<dyn ObjectStore> = Arc::new(credential.store()?);
        let lake = self.cfg.live_lake(credential);
        self.publish_live(store, &lake, Some(&credential.secret_sql()))
    }

    /// Publish into `lake` in `store`. The run log is queued as soon as the
    /// catalogue holds the snapshot, since the snapshot names it: a failure after
    /// that still leaves the record owed.
    fn publish_live(
        &self,
        store: Arc<dyn ObjectStore>,
        lake: &Lake,
        secret_sql: Option<&str>,
    ) -> Result<Report> {
        let run_id = self.run_id.clone().ok_or_else(|| {
            failed(format!(
                "{RUN_ID_ENV} is not set; a live publish runs inside `arc run`, which names \
                 the run its record is uploaded for"
            ))
        })?;
        let log_key = self.cfg.log_key(&run_id);
        let record_url = format!("{}{log_key}", self.cfg.public_base);
        let queued_url = record_url.clone();
        let work = Work::new()?;
        let mut queued = false;
        let mut on_landed = |outcome: &CommitOutcome| {
            // An unchanged publish committed nothing, so no snapshot names a record.
            if outcome.committed {
                crate::lake::queue_run_log_upload(
                    Arc::clone(&store),
                    log_key.clone(),
                    queued_url.clone(),
                    outcome.snapshot_id,
                );
                queued = true;
            }
        };
        let published = publish_with_landing(
            store.as_ref(),
            &PublishRequest {
                lake,
                secret_sql,
                work: &work.0,
                tables: &self.inputs(),
                readable: &self.readable(),
                extra: &self.extra(),
                commit_info: &self.commit_info(Some(record_url))?,
                max_attempts: MAX_ATTEMPTS,
            },
            &mut on_landed,
        )?;
        let mut report = Report::new("live", lake, published);
        report.run_log = queued.then_some(log_key);
        if let Some(ri) = &self.cfg.reference_index {
            let policy = match &ri.config {
                Some(path) => crate::lake::reference_index::ReferenceIndexPolicy::from_path(
                    &self.dir.join(path),
                )
                .map_err(failed)?,
                None => crate::lake::reference_index::ReferenceIndexPolicy::default(),
            };
            let (cat_bytes, _) = store
                .get(&lake.catalog_key)
                .map_err(|e| {
                    failed(format!(
                        "read `{}` for reference index: {e}",
                        lake.catalog_key
                    ))
                })?
                .ok_or_else(|| {
                    failed(format!(
                        "`{}` was not found after publish for reference index",
                        lake.catalog_key
                    ))
                })?;
            let local_copy = work.0.join("reference-index-catalog.ducklake");
            std::fs::write(&local_copy, &cat_bytes)
                .map_err(|e| failed(format!("stage catalogue for reference index: {e}")))?;
            let index_key = ri.resolved_key(&self.cfg.catalog);
            let catalog_url = format!("{}{}", self.cfg.public_base, self.cfg.catalog);
            let opts = crate::lake::reference_index::BuildOptions {
                catalog: catalog_url,
                local_catalog_copy: Some(local_copy),
                policy,
                bypass_edge: !ri.no_bypass_edge,
                generated_at: None,
                verbose: false,
            };
            let outcome = crate::lake::reference_index::publish_index(
                &opts,
                Some(store.as_ref()),
                &index_key,
                None,
                false,
                ri.force,
            )
            .map_err(failed)?;
            report.reference_index = Some(ReferenceIndexReport {
                key: outcome.key,
                status: outcome.status,
                datasets: outcome.datasets,
                filters: outcome.filters,
                bytes: outcome.bytes,
                sha256: outcome.sha256,
            });
        }
        Ok(report)
    }
}

/// A file's size and SHA-256.
#[cfg(feature = "http-fetch")]
fn file_digest(path: &Path) -> Result<(u64, String)> {
    let mut file =
        std::fs::File::open(path).map_err(|e| failed(format!("read {}: {e}", path.display())))?;
    let mut hasher = Sha256::new();
    let bytes = std::io::copy(&mut file, &mut hasher)
        .map_err(|e| failed(format!("read {}: {e}", path.display())))?;
    Ok((bytes, format!("{:x}", hasher.finalize())))
}

impl Operator for DucklakeWrite {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    /// A publish runs every time: a run that published locally is not one that
    /// published live, `--publish` changes what the step must do, and an unchanged
    /// publish commits nothing while still repairing a stale readable copy.
    fn always_runs(&self) -> bool {
        true
    }

    fn publishes(&self) -> bool {
        true
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = DucklakeWriteConfig::parse(with)?;
        let mut assets = OpAssets::default();
        for t in &cfg.tables {
            assets.record_reads(t.from.clone(), AssetKind::File);
            assets.record_reads(t.descriptor.clone(), AssetKind::File);
        }
        for f in &cfg.files {
            let kind = if f.from.ends_with('/') {
                AssetKind::Directory
            } else {
                AssetKind::File
            };
            assets.record_reads(f.from.clone(), kind);
        }
        if let Some(ri) = &cfg.reference_index
            && let Some(config) = &ri.config
        {
            assets.record_reads(config.clone(), AssetKind::File);
        }
        Ok(assets)
    }

    fn required_secrets(&self, with: &Value) -> Result<Vec<crate::secrets::SecretRequirement>> {
        let cfg = DucklakeWriteConfig::parse(with)?;
        let group = Some("s3_r2".to_string());
        let mut reqs = vec![
            crate::secrets::SecretRequirement {
                env_var: cfg.credential.env.key_id.clone(),
                slot: "key_id".to_string(),
                group_kind: group.clone(),
                required: false,
                sensitive: true,
            },
            crate::secrets::SecretRequirement {
                env_var: cfg.credential.env.secret.clone(),
                slot: "secret".to_string(),
                group_kind: group.clone(),
                required: false,
                sensitive: true,
            },
        ];
        match cfg.credential.kind {
            CredentialKind::R2 => {
                if let Some(ref account_id) = cfg.credential.env.account_id {
                    reqs.push(crate::secrets::SecretRequirement {
                        env_var: account_id.clone(),
                        slot: "account_id".to_string(),
                        group_kind: group,
                        required: false,
                        sensitive: false,
                    });
                }
            }
            CredentialKind::S3 => {
                if let Some(ref endpoint) = cfg.credential.env.endpoint {
                    reqs.push(crate::secrets::SecretRequirement {
                        env_var: endpoint.clone(),
                        slot: "endpoint".to_string(),
                        group_kind: group.clone(),
                        required: false,
                        sensitive: false,
                    });
                }
                if let Some(ref region) = cfg.credential.env.region {
                    reqs.push(crate::secrets::SecretRequirement {
                        env_var: region.clone(),
                        slot: "region".to_string(),
                        group_kind: group,
                        required: false,
                        sensitive: false,
                    });
                }
            }
        }
        Ok(reqs)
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
        let cfg = DucklakeWriteConfig::parse(with)?;
        super::packaged_script::refuse_protected_writes(
            NAME,
            &[("local_catalog", &cfg.local_catalog)],
            ctx.dir,
        )?;
        // The asset graph reads a directory's kind from its trailing `/`, as it does
        // every asset name's, without asking the filesystem.
        for f in &cfg.files {
            if !ctx.dir.join(&f.from).exists() {
                return Err(failed(format!(
                    "`files.from: {}` does not exist; nothing was published",
                    f.from
                )));
            }
            if !f.from.ends_with('/') && ctx.dir.join(&f.from).is_dir() {
                return Err(failed(format!(
                    "`files.from: {0}` is a directory; write it `{0}/` so the run logs \
                     it as one",
                    f.from
                )));
            }
        }
        // Unified secret resolution: step-scoped resolved secrets (process env >
        // --secrets-stdin / --secrets-file > dotenv:), falling back to process env > dotenv
        // when invoked directly in unit tests. Never `ctx.env`: that is the run's own `ARC_*`.
        let lookup = |var: &str| {
            ctx.optional_secret(var)
                .map(str::to_string)
                .or_else(|| crate::runner::resolve_env_value(ctx.dotenv, var))
        };
        let credential = cfg.credential.resolve(lookup);
        // Before anything is read: a required publish that cannot go live fails here,
        // naming only the variables.
        if let Err(missing) = &credential {
            if ctx.env.get(PUBLISH_ENV).is_some_and(|v| v == "required") {
                return Err(failed(format!(
                    "--publish requires the live lake, and {} {} unset or empty; set {} and re-run",
                    missing.join(", "),
                    if missing.len() == 1 { "is" } else { "are" },
                    if missing.len() == 1 { "it" } else { "them" },
                )));
            }
            cfg.check_local_destinations(ctx.dir)?;
        }
        // Validate any configured reference-index policy up front, even on a local
        // fallback run, so a malformed policy fails offline before publishing.
        if let Some(ri) = &cfg.reference_index
            && let Some(path) = &ri.config
        {
            crate::lake::reference_index::ReferenceIndexPolicy::from_path(&ctx.dir.join(path))
                .map_err(failed)?;
        }
        let prepared = cfg
            .tables
            .iter()
            .map(|t| prepare(ctx.dir, t))
            .collect::<Result<Vec<_>>>()?;
        let job = Job {
            cfg: &cfg,
            dir: ctx.dir,
            prepared,
            run_id: ctx.env.get(RUN_ID_ENV).cloned(),
            target: ctx.env.get(crate::manifest::TARGET_ENV).cloned(),
        };
        let report = match credential {
            Ok(credential) => job.live(&credential)?,
            Err(missing) => job.local(missing)?,
        };
        let tables = report
            .tables
            .iter()
            .map(|t| format!("{} +{} ~{} -{}", t.table, t.inserted, t.updated, t.deleted))
            .collect::<Vec<_>>()
            .join(", ");
        if report.committed {
            eprintln!(
                "{NAME}: committed snapshot {} to the {} lake ({tables})",
                report.snapshot_id, report.target
            );
        } else {
            eprintln!(
                "{NAME}: nothing changed; the {} lake stays at snapshot {}",
                report.target, report.snapshot_id
            );
        }
        for t in &report.tables {
            for c in &t.descriptor_changes {
                eprintln!("{NAME}: {} descriptor {}", t.table, c.describe());
            }
        }
        if let Some(ri) = &report.reference_index {
            eprintln!(
                "{NAME}: reference index {} at {} ({} datasets, {} filters, {} gzip bytes)",
                ri.status, ri.key, ri.datasets, ri.filters, ri.bytes
            );
        }
        Ok(StepOutput {
            stderr: String::new(),
            stdout: None,
            report: Some(serde_json::to_value(&report).expect("a report serializes")),
            child_run: None,
        })
    }
}

#[cfg(all(test, feature = "http-fetch"))]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const BASE: &str = "public_base: https://lake.example/
catalog: catalog/test.ducklake
data_path: lake/
local_catalog: build/lake/test.ducklake
tables:
  - table: demo.codes
    from: data/codes.parquet
    descriptor: codes.datapackage.json
    readable_copy: demo/codes.parquet
files:
  - from: build/search/
    to: demo/search/
credential:
  type: r2
  bucket: test-bucket
  env: { key_id: K, secret: S, account_id: A }
";

    fn with(yaml: &str) -> Value {
        serde_yaml::from_str(yaml).unwrap()
    }

    fn refusal(yaml: &str) -> String {
        DucklakeWriteConfig::parse(&with(yaml))
            .err()
            .unwrap_or_else(|| panic!("admitted:\n{yaml}"))
            .to_string()
    }

    #[test]
    fn config_refuses_an_unsafe_key_or_base() {
        assert!(DucklakeWriteConfig::parse(&with(BASE)).is_ok());
        for (from, to, names) in [
            (
                "https://lake.example/",
                "http://lake.example/",
                "public_base",
            ),
            (
                "https://lake.example/",
                "https://lake.example",
                "public_base",
            ),
            (
                "https://lake.example/",
                "ftp://lake.example/",
                "public_base",
            ),
            ("catalog/test.ducklake", "/catalog/test.ducklake", "catalog"),
            ("catalog/test.ducklake", "catalog/../x.ducklake", "catalog"),
            ("data_path: lake/", "data_path: ../lake/", "data_path"),
            ("data_path: lake/", "data_path: /lake/", "data_path"),
            ("demo/codes.parquet", "../codes.parquet", "readable_copy"),
            ("to: demo/search/", "to: s3://elsewhere/", "files.to"),
            (
                "demo/codes.parquet",
                "catalog/test.ducklake",
                "readable_copy",
            ),
            ("demo/codes.parquet", "lake/x.parquet", "data_path"),
            (
                "demo/codes.parquet",
                "catalog/test-x.ducklake",
                "readable_copy",
            ),
            ("demo/codes.parquet", "runs/x.json", "runs"),
            ("to: demo/search/", "to: lake/", "files.to"),
            ("to: demo/search/", "to: catalog/", "files.to"),
            ("to: demo/search/", "to: runs", "files.to"),
            ("to: demo/search/", "to: lake", "files.to"),
            ("data_path: lake/", "data_path: catalog/", "data_path"),
            ("data_path: lake/", "data_path: runs/", "data_path"),
        ] {
            let yaml = BASE.replace(from, to);
            let e = refusal(&yaml);
            assert!(e.contains(names), "{to}: {e}");
        }
        // A readable copy is an exact key: `lake` is not under `lake/`.
        let yaml = BASE.replace("demo/codes.parquet", "lake");
        assert!(DucklakeWriteConfig::parse(&with(&yaml)).is_ok());
        // Plain http is for tests on this machine only.
        for local in ["http://127.0.0.1:8080/", "http://localhost/"] {
            let yaml = BASE.replace("https://lake.example/", local);
            assert!(DucklakeWriteConfig::parse(&with(&yaml)).is_ok(), "{local}");
        }
        // A credential of each type names the variables that type needs.
        let s3 = BASE.replace("type: r2", "type: s3");
        assert!(refusal(&s3).contains("credential.env.endpoint"));
        let s3 = s3.replace("account_id: A", "endpoint: E, region: R");
        assert!(DucklakeWriteConfig::parse(&with(&s3)).is_ok());
        // The compatible manifest is no longer written, so naming its retired keys is
        // refused as an unknown field, not ignored.
        assert!(refusal(&format!("{BASE}manifest: manifest.json\n")).contains("unknown field"));
        assert!(
            refusal(&BASE.replace(
                "    readable_copy: demo/codes.parquet\n",
                "    readable_copy: demo/codes.parquet\n    manifest_extra: { searchRows: 3 }\n",
            ))
            .contains("unknown field")
        );
    }

    #[test]
    fn on_descriptor_change_defaults_to_report_and_takes_fail() {
        let cfg = DucklakeWriteConfig::parse(&with(BASE)).unwrap();
        assert_eq!(
            cfg.tables[0].on_descriptor_change,
            OnDescriptorChange::Report
        );
        let set = |value: &str| {
            BASE.replace(
                "    readable_copy: demo/codes.parquet\n",
                &format!(
                    "    readable_copy: demo/codes.parquet\n    on_descriptor_change: {value}\n"
                ),
            )
        };
        let cfg = DucklakeWriteConfig::parse(&with(&set("fail"))).unwrap();
        assert_eq!(cfg.tables[0].on_descriptor_change, OnDescriptorChange::Fail);
        let e = refusal(&set("ignore"));
        assert!(e.contains("ignore") && e.contains("report"), "{e}");
    }

    #[test]
    fn runs_defaults_to_the_runs_prefix_and_refuses_an_unsafe_one() {
        let cfg = DucklakeWriteConfig::parse(&with(BASE)).unwrap();
        assert_eq!(cfg.runs, "runs/");
        assert_eq!(cfg.log_key("run-1"), "runs/run-1.json");
        let with_runs = |runs: &str| format!("{BASE}runs: {runs}\n");
        let ok = DucklakeWriteConfig::parse(&with(&with_runs("lake-test/runs/"))).unwrap();
        assert_eq!(ok.log_key("run-1"), "lake-test/runs/run-1.json");
        for bad in [
            "/runs/",
            "../runs/",
            "a/../runs/",
            "s3://elsewhere/",
            "runs",
        ] {
            let e = refusal(&with_runs(bad));
            assert!(e.contains("runs"), "{bad}: {e}");
        }
    }

    /// A lake under a prefix keeps its run logs there: the record is queued
    /// under the configured prefix and the snapshot names that address.
    #[test]
    fn a_configured_runs_prefix_holds_the_record_and_the_snapshot_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        write_codes(p);
        let yaml = format!(
            "{}runs: lake-test/runs/\n",
            BASE.replace(
                "files:\n  - from: build/search/\n    to: demo/search/\n",
                ""
            )
        );
        let cfg = DucklakeWriteConfig::parse(&with(&yaml)).unwrap();
        let job = Job {
            cfg: &cfg,
            dir: p,
            prepared: vec![prepare(p, &cfg.tables[0]).unwrap()],
            run_id: Some("run-3".into()),
            target: Some("prod".into()),
        };
        let root = p.join("store");
        std::fs::create_dir_all(&root).unwrap();
        let store: Arc<dyn ObjectStore> = Arc::new(DirStore::new(&root));
        let lake = Lake {
            catalog_key: cfg.catalog.clone(),
            data_path: format!("{}/lake/", root.display()),
            data_prefix: "lake/".into(),
            write_path: format!("{}/lake/", root.display()),
            pinned_prefix: Some(pinned_prefix(&cfg.catalog)),
        };
        let report = job.publish_live(Arc::clone(&store), &lake, None).unwrap();
        assert_eq!(report.run_log.as_deref(), Some("lake-test/runs/run-3.json"));
        let queued = crate::lake::take_run_log_uploads();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].key, "lake-test/runs/run-3.json");
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "LOAD ducklake; ATTACH {} AS l (READ_ONLY);",
            sql_string_literal(&format!(
                "ducklake:{}",
                root.join("catalog/test.ducklake").display()
            ))
        ))
        .unwrap();
        let info: String = conn
            .query_row(
                "SELECT commit_extra_info FROM ducklake_snapshots('l') ORDER BY snapshot_id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let info: serde_json::Value = serde_json::from_str(&info).unwrap();
        assert_eq!(
            info["run_log"],
            "https://lake.example/lake-test/runs/run-3.json"
        );
        // The readable copy the publish meant to serve, as the report uploaded it.
        let upload = &serde_json::to_value(&report).unwrap()["uploaded"][0];
        assert_eq!(
            info["copies"],
            json!([{
                "url": format!("https://lake.example/{}", upload["key"].as_str().unwrap()),
                "bytes": upload["bytes"],
                "sha256": upload["sha256"],
            }])
        );
        assert_eq!(info["target"], "prod", "the commit names the run's target");
    }

    #[test]
    fn config_refuses_the_meta_schema() {
        for table in ["meta.codes", "META.codes"] {
            let e = refusal(&BASE.replace("demo.codes", table));
            assert!(e.contains("reserved"), "{table}: {e}");
        }
        assert!(refusal(&BASE.replace("demo.codes", "a.b.c")).contains("schema.table"));
    }

    #[test]
    fn assets_read_every_input() {
        let yaml = BASE.replace(
            "files:\n",
            "  - table: demo.more\n    from: data/more.parquet\n    descriptor: more.json\nfiles:\n  - from: build/notes.txt\n    to: demo/notes.txt\n",
        );
        let assets = DucklakeWrite.assets(&with(&yaml)).unwrap();
        assert_eq!(
            assets.reads,
            [
                "data/codes.parquet",
                "codes.datapackage.json",
                "data/more.parquet",
                "more.json",
                "build/notes.txt",
                "build/search/",
            ]
        );
        assert_eq!(assets.kinds["build/search/"], AssetKind::Directory);
        assert_eq!(assets.kinds["build/notes.txt"], AssetKind::File);
        assert_eq!(assets.kinds["data/codes.parquet"], AssetKind::File);
        assert!(assets.produces.is_empty());
    }

    #[test]
    fn the_secret_statement_holds_the_values_and_its_type() {
        let r2 = Resolved {
            kind: CredentialKind::R2,
            bucket: "b".into(),
            key_id: "kid".into(),
            secret: "it's".into(),
            location: "acct".into(),
            region: "auto".into(),
        };
        assert_eq!(
            r2.secret_sql(),
            "CREATE TEMPORARY SECRET arc_ducklake_write (TYPE r2, KEY_ID 'kid', SECRET 'it''s', ACCOUNT_ID 'acct');"
        );
        let s3 = Resolved {
            kind: CredentialKind::S3,
            location: "http://127.0.0.1:9000/".into(),
            region: "us-east-1".into(),
            ..r2
        };
        assert_eq!(
            s3.secret_sql(),
            "CREATE TEMPORARY SECRET arc_ducklake_write (TYPE s3, KEY_ID 'kid', SECRET 'it''s', ENDPOINT '127.0.0.1:9000', REGION 'us-east-1', URL_STYLE 'path', USE_SSL false);"
        );
    }

    /// DuckDB applies a secret only to paths within its scope, and an `r2` secret's
    /// scope is `r2://`: the live lake's write path must fall inside it, or DuckLake
    /// would reach the data unauthenticated.
    #[test]
    fn the_secret_applies_to_the_write_path() {
        let cfg = DucklakeWriteConfig::parse(&with(BASE)).unwrap();
        let r2 = Resolved {
            kind: CredentialKind::R2,
            bucket: "test-bucket".into(),
            key_id: "kid".into(),
            secret: "sec".into(),
            location: "acct".into(),
            region: "auto".into(),
        };
        let s3 = Resolved {
            kind: CredentialKind::S3,
            location: "http://127.0.0.1:9000/".into(),
            region: "us-east-1".into(),
            ..r2.clone()
        };
        for (credential, kind) in [(&r2, "r2"), (&s3, "s3")] {
            let lake = cfg.live_lake(credential);
            let conn = crate::scratch_duckdb::open_in_memory().unwrap();
            conn.execute_batch("INSTALL httpfs; LOAD httpfs;").unwrap();
            conn.execute_batch(&credential.secret_sql()).unwrap();
            let file = format!("{}ab/cd.parquet", lake.write_path);
            let names: Vec<String> = conn
                .prepare("SELECT name FROM which_secret(?, ?)")
                .unwrap()
                .query_map([file.as_str(), kind], |r| r.get(0))
                .unwrap()
                .collect::<duckdb::Result<_>>()
                .unwrap();
            assert_eq!(names, ["arc_ducklake_write"], "{kind}: {file}");
            assert!(lake.write_path.ends_with("test-bucket/lake/"), "{kind}");
        }
    }

    /// Three codes at `data/codes.parquet`, with their descriptor beside them.
    fn write_codes(p: &Path) {
        std::fs::create_dir_all(p.join("data")).unwrap();
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "COPY (SELECT printf('c%03d', range) AS code, 'label' AS label FROM range(3)) TO {} (FORMAT parquet);",
            sql_string_literal(&p.join("data/codes.parquet").display().to_string())
        ))
        .unwrap();
        std::fs::write(
            p.join("codes.datapackage.json"),
            r#"{"name":"codes","resources":[{"name":"codes","schema":{"fields":[{"name":"code","type":"string"},{"name":"label","type":"string"}],"primaryKey":["code"]}}]}"#,
        )
        .unwrap();
    }

    /// A store on disk that counts catalogue fetches and records every write.
    struct Counting {
        inner: DirStore,
        gets: std::sync::Mutex<HashMap<String, u32>>,
        puts: std::sync::Mutex<Vec<String>>,
    }

    impl Counting {
        fn new(root: &Path) -> Self {
            Counting {
                inner: DirStore::new(root),
                gets: Default::default(),
                puts: Default::default(),
            }
        }

        fn gets(&self, key: &str) -> u32 {
            self.gets.lock().unwrap().get(key).copied().unwrap_or(0)
        }

        fn puts(&self) -> Vec<String> {
            self.puts.lock().unwrap().clone()
        }
    }

    impl ObjectStore for Counting {
        fn get(
            &self,
            key: &str,
        ) -> std::result::Result<
            Option<(Vec<u8>, crate::lake::store::ETag)>,
            crate::lake::store::StoreError,
        > {
            *self
                .gets
                .lock()
                .unwrap()
                .entry(key.to_string())
                .or_default() += 1;
            self.inner.get(key)
        }
        fn head(
            &self,
            key: &str,
        ) -> std::result::Result<
            Option<crate::lake::store::ObjectHead>,
            crate::lake::store::StoreError,
        > {
            self.inner.head(key)
        }
        fn put(
            &self,
            key: &str,
            bytes: &[u8],
            cond: crate::lake::store::PutCondition,
            cache: Option<&str>,
        ) -> std::result::Result<crate::lake::store::ETag, crate::lake::store::StoreError> {
            self.puts.lock().unwrap().push(key.to_string());
            self.inner.put(key, bytes, cond, cache)
        }
        fn put_file(
            &self,
            key: &str,
            path: &Path,
            cond: crate::lake::store::PutCondition,
            cache: Option<&str>,
        ) -> std::result::Result<crate::lake::store::ETag, crate::lake::store::StoreError> {
            self.puts.lock().unwrap().push(key.to_string());
            self.inner.put_file(key, path, cond, cache)
        }
    }

    /// A store that refuses every upload of one key, as a dropped connection would.
    struct RefusingKey {
        inner: DirStore,
        key: &'static str,
    }

    impl ObjectStore for RefusingKey {
        fn get(
            &self,
            key: &str,
        ) -> std::result::Result<
            Option<(Vec<u8>, crate::lake::store::ETag)>,
            crate::lake::store::StoreError,
        > {
            self.inner.get(key)
        }
        fn head(
            &self,
            key: &str,
        ) -> std::result::Result<
            Option<crate::lake::store::ObjectHead>,
            crate::lake::store::StoreError,
        > {
            self.inner.head(key)
        }
        fn put(
            &self,
            key: &str,
            bytes: &[u8],
            cond: crate::lake::store::PutCondition,
            cache: Option<&str>,
        ) -> std::result::Result<crate::lake::store::ETag, crate::lake::store::StoreError> {
            self.inner.put(key, bytes, cond, cache)
        }
        fn put_file(
            &self,
            key: &str,
            path: &Path,
            cond: crate::lake::store::PutCondition,
            cache: Option<&str>,
        ) -> std::result::Result<crate::lake::store::ETag, crate::lake::store::StoreError> {
            if key == self.key {
                return Err(crate::lake::store::StoreError::Other(
                    "the connection dropped".into(),
                ));
            }
            self.inner.put_file(key, path, cond, cache)
        }
    }

    /// The snapshot names the run's record from the moment the catalogue lands, so a
    /// failure after that (here, the readable copy's upload) still leaves the record
    /// queued: the run fails, and its record is uploaded beside the snapshot.
    #[test]
    fn a_failure_after_the_catalogue_lands_still_queues_the_run_log() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        write_codes(p);
        let yaml = BASE.replace(
            "files:\n  - from: build/search/\n    to: demo/search/\n",
            "",
        );
        let cfg = DucklakeWriteConfig::parse(&with(&yaml)).unwrap();
        let job = Job {
            cfg: &cfg,
            dir: p,
            prepared: vec![prepare(p, &cfg.tables[0]).unwrap()],
            run_id: Some("run-9".into()),
            target: None,
        };
        let root = p.join("store");
        std::fs::create_dir_all(&root).unwrap();
        let store: Arc<dyn ObjectStore> = Arc::new(RefusingKey {
            inner: DirStore::new(&root),
            key: "demo/codes.parquet",
        });
        let lake = Lake {
            catalog_key: cfg.catalog.clone(),
            data_path: format!("{}/lake/", root.display()),
            data_prefix: "lake/".into(),
            write_path: format!("{}/lake/", root.display()),
            pinned_prefix: Some(pinned_prefix(&cfg.catalog)),
        };
        let e = job
            .publish_live(Arc::clone(&store), &lake, None)
            .err()
            .expect("the readable copy's upload fails");
        assert!(e.to_string().contains("demo/codes.parquet"), "{e}");
        assert!(
            store.get(&cfg.catalog).unwrap().is_some(),
            "the catalogue landed"
        );
        let queued = crate::lake::take_run_log_uploads();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].key, "runs/run-9.json");
        assert_eq!(queued[0].snapshot_id, 1);
    }

    /// The live path's own work past `publish` and the commit metadata, run against a
    /// store on disk: `publish` and the store are the lake module's, tested there.
    #[test]
    fn a_publish_writes_no_manifest_and_its_snapshot_names_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        write_codes(p);
        let yaml = BASE.replace(
            "files:\n  - from: build/search/\n    to: demo/search/\n",
            "",
        );
        let cfg = DucklakeWriteConfig::parse(&with(&yaml)).unwrap();
        let prepared = vec![prepare(p, &cfg.tables[0]).unwrap()];
        let job = Job {
            cfg: &cfg,
            dir: p,
            prepared,
            run_id: Some("run-1".into()),
            target: None,
        };
        let root = p.join("store");
        std::fs::create_dir_all(&root).unwrap();
        let store: Arc<dyn ObjectStore> = Arc::new(DirStore::new(&root));
        let lake = Lake {
            catalog_key: cfg.catalog.clone(),
            data_path: format!("{}/lake/", root.display()),
            data_prefix: "lake/".into(),
            write_path: format!("{}/lake/", root.display()),
            pinned_prefix: Some(pinned_prefix(&cfg.catalog)),
        };
        let report = job.publish_live(Arc::clone(&store), &lake, None).unwrap();
        assert!(report.committed);
        let written: Vec<&str> = report.tables.iter().map(|t| t.table.as_str()).collect();
        assert_eq!(written, ["demo.codes"]);
        assert!(
            !root.join("manifest.json").exists(),
            "a live publish writes no compatible manifest"
        );
        let _ = crate::lake::take_run_log_uploads();

        let (bytes, sha256) = file_digest(&p.join("data/codes.parquet")).unwrap();

        // The snapshot names the run and its record.
        let info: String = {
            let conn = crate::scratch_duckdb::open_in_memory().unwrap();
            conn.execute_batch(&format!(
                "LOAD ducklake; ATTACH {} AS l (READ_ONLY);",
                sql_string_literal(&format!(
                    "ducklake:{}",
                    root.join("catalog/test.ducklake").display()
                ))
            ))
            .unwrap();
            conn.query_row(
                "SELECT commit_extra_info FROM ducklake_snapshots('l') ORDER BY snapshot_id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        let info: serde_json::Value = serde_json::from_str(&info).unwrap();
        assert_eq!(
            info,
            json!({
                "op": "ducklake_write",
                "run_id": "run-1",
                "run_log": "https://lake.example/runs/run-1.json",
                "tables": [{ "table": "demo.codes", "rows": 3 }],
                "copies": [{
                    "url": "https://lake.example/demo/codes.parquet",
                    "bytes": bytes,
                    "sha256": sha256,
                }],
            })
        );

        // Published again unchanged, by another run: nothing in the store is rewritten.
        let rerun = Job {
            cfg: &cfg,
            dir: p,
            prepared: vec![prepare(p, &cfg.tables[0]).unwrap()],
            run_id: Some("run-2".into()),
            target: None,
        };
        let counting = Arc::new(Counting::new(&root));
        let again = rerun
            .publish_live(Arc::clone(&counting) as Arc<dyn ObjectStore>, &lake, None)
            .unwrap();
        assert!(!again.committed);
        assert!(again.uploaded.is_empty(), "{:?}", again.uploaded);
        assert_eq!(again.unchanged, ["demo/codes.parquet"]);
        assert_eq!(counting.puts(), Vec::<String>::new());
        assert!(!root.join("manifest.json").exists());

        // A copy left stale is still repaired.
        std::fs::write(root.join("demo/codes.parquet"), b"stale").unwrap();
        let repaired = rerun.publish_live(Arc::clone(&store), &lake, None).unwrap();
        assert_eq!(
            repaired
                .uploaded
                .iter()
                .map(|u| u.key.as_str())
                .collect::<Vec<_>>(),
            ["demo/codes.parquet"]
        );
        assert_eq!(
            std::fs::read(root.join("demo/codes.parquet")).unwrap(),
            std::fs::read(p.join("data/codes.parquet")).unwrap()
        );
    }

    /// Where nothing moves after the catalogue lands, the uploads read the
    /// catalogue's version and fetch none of its bytes.
    #[test]
    fn a_publish_fetches_the_catalogue_once_when_nothing_moves() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        write_codes(p);
        std::fs::copy(p.join("data/codes.parquet"), p.join("data/more.parquet")).unwrap();
        std::fs::copy(
            p.join("codes.datapackage.json"),
            p.join("more.datapackage.json"),
        )
        .unwrap();
        std::fs::create_dir_all(p.join("build/search")).unwrap();
        for part in ["a", "b", "c"] {
            std::fs::write(p.join(format!("build/search/{part}.json")), part).unwrap();
        }
        let yaml = BASE.replace(
            "files:\n",
            "  - table: demo.more\n    from: data/more.parquet\n    descriptor: more.datapackage.json\n    readable_copy: demo/more.parquet\nfiles:\n",
        );
        let cfg = DucklakeWriteConfig::parse(&with(&yaml)).unwrap();
        let root = p.join("store");
        std::fs::create_dir_all(&root).unwrap();
        let lake = Lake {
            catalog_key: cfg.catalog.clone(),
            data_path: format!("{}/lake/", root.display()),
            data_prefix: "lake/".into(),
            write_path: format!("{}/lake/", root.display()),
            pinned_prefix: Some(pinned_prefix(&cfg.catalog)),
        };
        for run in ["run-1", "run-2"] {
            let job = Job {
                cfg: &cfg,
                dir: p,
                prepared: cfg.tables.iter().map(|t| prepare(p, t).unwrap()).collect(),
                run_id: Some(run.into()),
                target: None,
            };
            let store = Arc::new(Counting::new(&root));
            let report = job
                .publish_live(Arc::clone(&store) as Arc<dyn ObjectStore>, &lake, None)
                .unwrap();
            let _ = crate::lake::take_run_log_uploads();
            // The first run uploads every copy and file; the second finds them there.
            let mut served: Vec<&str> = if run == "run-1" {
                report.uploaded.iter().map(|u| u.key.as_str()).collect()
            } else {
                report.unchanged.iter().map(String::as_str).collect()
            };
            served.sort_unstable();
            assert_eq!(
                served,
                [
                    "demo/codes.parquet",
                    "demo/more.parquet",
                    "demo/search/a.json",
                    "demo/search/b.json",
                    "demo/search/c.json",
                ],
                "{run}"
            );
            // The attempt's own fetch, and none after the catalogue lands.
            assert_eq!(store.gets(&cfg.catalog), 1, "{run}");
            assert!(!root.join("manifest.json").exists(), "{run}");
        }
    }

    /// Only a publish that committed a snapshot owes a run log: an unchanged
    /// re-run queues nothing, since no snapshot would name it.
    #[test]
    fn an_unchanged_live_publish_queues_no_run_log() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        write_codes(p);
        let yaml = BASE.replace(
            "files:\n  - from: build/search/\n    to: demo/search/\n",
            "",
        );
        let cfg = DucklakeWriteConfig::parse(&with(&yaml)).unwrap();
        let root = p.join("store");
        std::fs::create_dir_all(&root).unwrap();
        let lake = Lake {
            catalog_key: cfg.catalog.clone(),
            data_path: format!("{}/lake/", root.display()),
            data_prefix: "lake/".into(),
            write_path: format!("{}/lake/", root.display()),
            pinned_prefix: Some(pinned_prefix(&cfg.catalog)),
        };
        let store: Arc<dyn ObjectStore> = Arc::new(DirStore::new(&root));
        for (run, committed) in [("run-1", true), ("run-2", false)] {
            let job = Job {
                cfg: &cfg,
                dir: p,
                prepared: cfg.tables.iter().map(|t| prepare(p, t).unwrap()).collect(),
                run_id: Some(run.into()),
                target: None,
            };
            let report = job.publish_live(Arc::clone(&store), &lake, None).unwrap();
            assert_eq!(report.committed, committed, "{run}");
            let queued = crate::lake::take_run_log_uploads();
            assert_eq!(queued.len(), usize::from(committed), "{run}");
            assert_eq!(report.run_log.is_some(), committed, "{run}");
        }
    }

    /// A store where another publish wins the first write of one key.
    struct LosesOnce {
        inner: DirStore,
        key: String,
        lost: std::sync::atomic::AtomicBool,
    }

    impl LosesOnce {
        fn new(root: &Path, key: &str) -> Self {
            LosesOnce {
                inner: DirStore::new(root),
                key: key.to_string(),
                lost: false.into(),
            }
        }
    }

    impl ObjectStore for LosesOnce {
        fn get(
            &self,
            key: &str,
        ) -> std::result::Result<
            Option<(Vec<u8>, crate::lake::store::ETag)>,
            crate::lake::store::StoreError,
        > {
            self.inner.get(key)
        }
        fn head(
            &self,
            key: &str,
        ) -> std::result::Result<
            Option<crate::lake::store::ObjectHead>,
            crate::lake::store::StoreError,
        > {
            self.inner.head(key)
        }
        fn put(
            &self,
            key: &str,
            bytes: &[u8],
            cond: crate::lake::store::PutCondition,
            cache: Option<&str>,
        ) -> std::result::Result<crate::lake::store::ETag, crate::lake::store::StoreError> {
            if key == self.key && !self.lost.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return Err(crate::lake::store::StoreError::PreconditionFailed);
            }
            self.inner.put(key, bytes, cond, cache)
        }
        fn put_file(
            &self,
            key: &str,
            path: &Path,
            cond: crate::lake::store::PutCondition,
            cache: Option<&str>,
        ) -> std::result::Result<crate::lake::store::ETag, crate::lake::store::StoreError> {
            self.inner.put_file(key, path, cond, cache)
        }
    }

    /// The step's lake, in a store on disk at `root`.
    fn lake_on_disk(cfg: &DucklakeWriteConfig, root: &Path) -> Lake {
        std::fs::create_dir_all(root).unwrap();
        Lake {
            catalog_key: cfg.catalog.clone(),
            data_path: format!("{}/lake/", root.display()),
            data_prefix: "lake/".into(),
            write_path: format!("{}/lake/", root.display()),
            pinned_prefix: Some(pinned_prefix(&cfg.catalog)),
        }
    }

    /// Losing the catalogue to another publish once is not a failure, for a publish
    /// with a run log to queue or one without.
    #[test]
    fn a_publish_that_loses_the_catalogue_once_tries_again() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        write_codes(p);
        let yaml = BASE.replace(
            "files:\n  - from: build/search/\n    to: demo/search/\n",
            "",
        );
        let cfg = DucklakeWriteConfig::parse(&with(&yaml)).unwrap();
        let job = Job {
            cfg: &cfg,
            dir: p,
            prepared: vec![prepare(p, &cfg.tables[0]).unwrap()],
            run_id: Some("run-1".into()),
            target: None,
        };

        let root = p.join("plain");
        let lake = lake_on_disk(&cfg, &root);
        let store = LosesOnce::new(&root, &cfg.catalog);
        let published = job
            .publish(&store, &lake, None, &p.join("work"), None)
            .unwrap();
        assert_eq!(published.attempts, 2);
        assert!(root.join(&cfg.catalog).exists());

        let root = p.join("live");
        let lake = lake_on_disk(&cfg, &root);
        let store: Arc<dyn ObjectStore> = Arc::new(LosesOnce::new(&root, &cfg.catalog));
        let report = job.publish_live(store, &lake, None).unwrap();
        assert!(report.committed);
        assert!(root.join(&cfg.catalog).exists());
        assert_eq!(
            crate::lake::take_run_log_uploads().len(),
            1,
            "only the attempt that landed owes a run log"
        );
    }

    /// The commit names each copy by its length and hash, so a copy that cannot be
    /// read is refused by name before anything reaches the store.
    #[test]
    fn a_copy_that_cannot_be_read_is_named_and_nothing_is_published() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        write_codes(p);
        let cfg = DucklakeWriteConfig::parse(&with(BASE)).unwrap();
        let job = Job {
            cfg: &cfg,
            dir: p,
            prepared: vec![prepare(p, &cfg.tables[0]).unwrap()],
            run_id: Some("run-1".into()),
            target: None,
        };
        let copy = p.join("data/codes.parquet");
        std::fs::remove_file(&copy).unwrap();
        let root = p.join("store");
        let lake = lake_on_disk(&cfg, &root);
        let refused = [
            job.publish(
                &DirStore::new(&root),
                &lake,
                None,
                &p.join("work"),
                Some("https://lake.example/runs/run-1.json".into()),
            )
            .map(|_| ()),
            job.publish_live(Arc::new(DirStore::new(&root)), &lake, None)
                .map(|_| ()),
        ];
        for outcome in refused {
            let e = outcome.unwrap_err().to_string();
            assert!(e.contains(&format!("read {}", copy.display())), "{e}");
        }
        assert!(!root.join(&cfg.catalog).exists());
        assert!(crate::lake::take_run_log_uploads().is_empty());
    }

    /// A local publish leaves the files a live one would serve beside its catalogue.
    #[test]
    fn a_local_publish_writes_its_copies_and_files_beside_the_catalogue() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        write_codes(p);
        std::fs::create_dir_all(p.join("build/search")).unwrap();
        std::fs::write(p.join("build/search/a.json"), "a").unwrap();
        let cfg = DucklakeWriteConfig::parse(&with(BASE)).unwrap();
        let job = Job {
            cfg: &cfg,
            dir: p,
            prepared: vec![prepare(p, &cfg.tables[0]).unwrap()],
            run_id: None,
            target: None,
        };
        let report = job.local(Vec::new()).unwrap();
        assert_eq!(report.uploaded.len(), 2);
        assert_eq!(
            std::fs::read(p.join("build/lake/demo/codes.parquet")).unwrap(),
            std::fs::read(p.join("data/codes.parquet")).unwrap()
        );
        assert_eq!(
            std::fs::read(p.join("build/lake/demo/search/a.json")).unwrap(),
            b"a"
        );
    }

    /// No reader fetches the local lake's catalogue by a pinned address, so a local
    /// publish pins none.
    #[test]
    fn a_local_publish_pins_no_catalogue_copy() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        write_codes(p);
        let yaml = BASE.replace(
            "files:\n  - from: build/search/\n    to: demo/search/\n",
            "",
        );
        let env = HashMap::new();
        let ctx = OpContext {
            dir: p,
            db_path: p,
            env: &env,
            dotenv: crate::operator::no_dotenv(),
            timeout: None,
            cache: None,
            packs: HashMap::new(),
            step_name: "publish",
            workspace_key: None,
            source_dir: p,
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
            rotated_secrets: None,
            secrets: crate::operator::ResolvedStepSecrets::empty(),
            strip_env: crate::operator::no_strip_env(),
            scrubber: crate::operator::no_scrubber(),
            parent_inputs: crate::operator::no_parent_inputs(),
            connection: None,
        };
        let out = DucklakeWrite.run(&with(&yaml), &ctx).unwrap();
        let report = out.report.unwrap();
        assert_eq!(report["target"], "local");
        assert_eq!(report["committed"], true);
        assert!(report["pinned_catalog"].is_null(), "{report}");
        let names: Vec<String> = std::fs::read_dir(p.join("build/lake"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".ducklake"))
            .collect();
        assert_eq!(names, ["test.ducklake"]);
        // It serves nothing at `public_base`, so its snapshot names no copy there.
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "LOAD ducklake; ATTACH {} AS l (READ_ONLY);",
            sql_string_literal(&format!(
                "ducklake:{}",
                p.join("build/lake/test.ducklake").display()
            ))
        ))
        .unwrap();
        let info: String = conn
            .query_row(
                "SELECT commit_extra_info FROM ducklake_snapshots('l') ORDER BY snapshot_id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let info: serde_json::Value = serde_json::from_str(&info).unwrap();
        assert_eq!(info["copies"], json!([]), "{info}");
    }

    /// A directory's kind is read from its trailing `/`, as every asset name's is, so
    /// a `files.from` naming a directory without one is refused before anything is
    /// published, rather than recorded as a file.
    #[test]
    fn a_files_directory_without_a_trailing_slash_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        write_codes(p);
        std::fs::create_dir_all(p.join("build/search")).unwrap();
        std::fs::write(p.join("build/search/part.json"), b"{}").unwrap();
        let yaml = BASE.replace("from: build/search/", "from: build/search");
        let env = HashMap::new();
        let ctx = OpContext {
            dir: p,
            db_path: p,
            env: &env,
            dotenv: crate::operator::no_dotenv(),
            timeout: None,
            cache: None,
            packs: HashMap::new(),
            step_name: "publish",
            workspace_key: None,
            source_dir: p,
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
            rotated_secrets: None,
            secrets: crate::operator::ResolvedStepSecrets::empty(),
            strip_env: crate::operator::no_strip_env(),
            scrubber: crate::operator::no_scrubber(),
            parent_inputs: crate::operator::no_parent_inputs(),
            connection: None,
        };
        let e = DucklakeWrite
            .run(&with(&yaml), &ctx)
            .expect_err("refused")
            .to_string();
        assert!(e.contains("`build/search/`"), "{e}");
        assert!(!p.join("build/lake").exists(), "nothing was published");
    }

    /// A `files.from` that does not exist is refused up front, naming the path.
    #[test]
    fn a_missing_files_source_is_refused_before_anything_is_published() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        write_codes(p);
        let env = HashMap::new();
        let ctx = OpContext {
            dir: p,
            db_path: p,
            env: &env,
            dotenv: crate::operator::no_dotenv(),
            timeout: None,
            cache: None,
            packs: HashMap::new(),
            step_name: "publish",
            workspace_key: None,
            source_dir: p,
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
            rotated_secrets: None,
            secrets: crate::operator::ResolvedStepSecrets::empty(),
            strip_env: crate::operator::no_strip_env(),
            scrubber: crate::operator::no_scrubber(),
            parent_inputs: crate::operator::no_parent_inputs(),
            connection: None,
        };
        let e = DucklakeWrite
            .run(&with(BASE), &ctx)
            .expect_err("refused")
            .to_string();
        assert!(e.contains("build/search/"), "{e}");
        assert!(!p.join("build/lake").exists(), "nothing was published");
    }

    #[test]
    fn a_required_publish_without_the_credential_fails_naming_only_variables() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("build/search")).unwrap();
        let mut env = HashMap::new();
        env.insert(PUBLISH_ENV.to_string(), "required".to_string());
        let mut dotenv = HashMap::new();
        dotenv.insert("A".to_string(), "account-value".to_string());
        // A dotenv file cannot make the publish required, nor stand in for arc's flag.
        dotenv.insert(PUBLISH_ENV.to_string(), "optional".to_string());
        let ctx = OpContext {
            dir: dir.path(),
            db_path: dir.path(),
            env: &env,
            dotenv: &dotenv,
            timeout: None,
            cache: None,
            packs: HashMap::new(),
            step_name: "publish",
            workspace_key: None,
            source_dir: dir.path(),
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
            rotated_secrets: None,
            secrets: crate::operator::ResolvedStepSecrets::empty(),
            strip_env: crate::operator::no_strip_env(),
            scrubber: crate::operator::no_scrubber(),
            parent_inputs: crate::operator::no_parent_inputs(),
            connection: None,
        };
        let e = DucklakeWrite
            .run(&with(BASE), &ctx)
            .expect_err("refused")
            .to_string();
        assert!(e.contains("K, S are unset"), "{e}");
        assert!(!e.contains("account-value"), "{e}");
    }

    #[test]
    fn required_secrets_and_env_name_validation() {
        let reqs = DucklakeWrite.required_secrets(&with(BASE)).unwrap();
        let got: Vec<(&str, bool, bool)> = reqs
            .iter()
            .map(|r| (r.env_var.as_str(), r.required, r.sensitive))
            .collect();
        assert_eq!(
            got,
            vec![("K", false, true), ("S", false, true), ("A", false, false)]
        );
        assert!(
            reqs.iter()
                .all(|r| r.group_kind.as_deref() == Some("s3_r2"))
        );

        // Invalid env var name in `account_id` or `key_id` is refused without echoing the value.
        let bad_acct = BASE.replace("account_id: A", "account_id: not-a-var");
        let err = DucklakeWriteConfig::parse(&with(&bad_acct))
            .unwrap_err()
            .to_string();
        assert!(!err.contains("not-a-var"), "{err}");

        let bad_key = BASE.replace("key_id: K", "key_id: 9BAD_KEY");
        let err = DucklakeWriteConfig::parse(&with(&bad_key))
            .unwrap_err()
            .to_string();
        assert!(!err.contains("9BAD_KEY"), "{err}");
    }

    #[test]
    fn reference_index_config_validates_key_and_records_config_asset() {
        let valid =
            format!("{BASE}reference_index:\n  config: ../../datasets/reference-index.yaml\n");
        let cfg = DucklakeWriteConfig::parse(&with(&valid)).unwrap();
        let ri = cfg.reference_index.as_ref().unwrap();
        assert_eq!(
            ri.resolved_key(&cfg.catalog),
            "catalog/reference-index.json.gz"
        );
        let assets = DucklakeWrite.assets(&with(&valid)).unwrap();
        assert!(
            assets
                .reads
                .iter()
                .any(|p| p == "../../datasets/reference-index.yaml"),
            "{:?}",
            assets.reads
        );

        // Unsafe or colliding reference_index.key is refused.
        for bad_key in [
            "/catalog/index.json.gz",
            "catalog/",
            "catalog//index.json.gz",
            "catalog/./index.json.gz",
            "../index.json.gz",
            "catalog/test.ducklake",
            "lake/index.json.gz",
            "runs/index.json.gz",
            "demo/codes.parquet",
            "demo/search/index.json.gz",
        ] {
            let yaml = format!("{BASE}reference_index:\n  key: {bad_key}\n");
            let msg = refusal(&yaml);
            assert!(
                msg.contains("reference_index.key") || msg.contains("collides"),
                "for {bad_key:?}: {msg}"
            );
        }
    }
}
