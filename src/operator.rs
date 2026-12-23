//! First-class typed operators — the `op:` / `with:` third step arm.
//!
//! An operator is a *packaged, typed* unit of work configured (not scripted) via a
//! `with:` block. Unlike an opaque `command:` shell string, an operator declares its
//! I/O to the **same** [`crate::asset::AssetGraph`] the SQL path uses, so lineage,
//! ordering, and stale-propagation hold at its boundary — a step that isn't in the
//! graph can silently ship a stale artifact on a green run (the exact defect the
//! `edgar_gleif` `package` step patches by hand today).
//!
//! Operators are addressed by `op: <name>@<semver-req>` and resolved from a built-in
//! [`catalog`] — a namespace deliberately *distinct* from the pipeline `registry`.
//! Config is validated by typed deserialization (a `with:`
//! block that doesn't deserialize into the operator's config is a load-time error);
//! JSON-Schema emission for Brightfield authoring forms is a later addition.

use std::collections::HashMap;
// `BTreeMap` — not `HashMap` — wherever the map's iteration order reaches an output:
// the fetch operators' `headers`, and `parquet_export`'s `metadata`, whose order is
// written verbatim into the Parquet footer and so into the file's hash.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_yaml::Value;

use crate::engine::StepOutput;
use crate::error::{Error, Result};

pub(crate) mod bound;
mod column_transform;
mod convert_charset;
pub(crate) mod descriptor_check;
mod ducklake_publish;
mod ducklake_write;
mod encrypt_column;
mod lake_descriptor;
#[cfg(debug_assertions)]
mod pack_probe;
mod parse_international_address;
mod reconcile;
mod standardise_contact;
// Only its test reads it: the generated README sections are checked, not built.
#[cfg(test)]
mod reference;
mod run_protocol;
pub(crate) use run_protocol::RunProtocolConfig;
#[cfg(test)]
pub(crate) use run_protocol::test_run_hook;

/// Assets an operator step reads and produces — merged into the [`crate::asset::AssetGraph`]
/// exactly as SQL introspection and command `produces`/`depends_on` are.
///
/// **Declared case, not lowercased.** `asset.rs` is the one place that normalizes a
/// name for graph identity (a DuckDB table identifier is case-insensitive, so two
/// spellings of the same table have to land on one node) — an operator returning an
/// already-lowercased name here would throw away the real, possibly mixed on-disk case
/// before anything downstream ever saw it, which is exactly how a produced FILE's true
/// spelling used to go missing. Return exactly what the config said.
#[derive(Debug, Clone, Default)]
pub struct OpAssets {
    pub produces: Vec<String>,
    pub reads: Vec<String>,
    /// What each name in `produces`/`reads` actually is, set by the same operator
    /// that declares the name — the one place that already knows, since it is the
    /// operator's own typed config (`dest:`, `input:`, `members:`, …) that says so,
    /// not a guess from the string or a filesystem probe made later. Populated via
    /// `record_produces`/`record_reads` so a name can never land in `produces`/
    /// `reads` without a kind alongside it.
    pub kinds: BTreeMap<String, crate::asset_kind::AssetKind>,
}

impl OpAssets {
    /// Record a produced asset with its kind, keeping `produces` and `kinds` from
    /// ever drifting apart.
    pub fn record_produces(&mut self, name: impl Into<String>, kind: crate::asset_kind::AssetKind) {
        let name = name.into();
        self.kinds.insert(name.clone(), kind);
        self.produces.push(name);
    }

    /// Record a read asset with its kind, keeping `reads` and `kinds` from ever
    /// drifting apart.
    pub fn record_reads(&mut self, name: impl Into<String>, kind: crate::asset_kind::AssetKind) {
        let name = name.into();
        self.kinds.insert(name.clone(), kind);
        self.reads.push(name);
    }
}

/// A local asset pack required by an operator step at run time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PackRequirement {
    /// Stable pack slug matching an entry in [`crate::local_assets::PackCatalogue`].
    pub pack_id: String,
    /// Short plain-language explanation of why the step needs this pack.
    pub reason: String,
}

/// A verified local asset pack resolved into [`OpContext`] before an operator runs.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedPack {
    pub pack_id: String,
    pub revision: String,
    pub pack_sha256: String,
    pub policy: crate::local_assets::PackPolicy,
    pub data_dir: PathBuf,
}

/// Resolved secret environment-variable values declared for a single operator step.
///
/// Holds only the secrets that step declared, never another step's secrets or ambient
/// process environment variables.
#[derive(Debug, Clone, Default)]
pub struct ResolvedStepSecrets {
    values: BTreeMap<String, String>,
}

impl ResolvedStepSecrets {
    /// Build a step-scoped secret map from resolved env-var pairs.
    #[allow(dead_code)]
    pub(crate) fn new(values: BTreeMap<String, String>) -> Self {
        Self { values }
    }

    /// An empty step-scoped secret map for steps or contexts with no declared secrets.
    #[cfg(test)]
    pub(crate) fn empty() -> &'static Self {
        static EMPTY: std::sync::OnceLock<ResolvedStepSecrets> = std::sync::OnceLock::new();
        EMPTY.get_or_init(ResolvedStepSecrets::default)
    }

    pub(crate) fn get(&self, env_var: &str) -> Option<&str> {
        self.values
            .get(env_var)
            .map(String::as_str)
            .filter(|v| !v.trim().is_empty())
    }
}

/// Execution context handed to an operator's [`Operator::run`].
pub struct OpContext<'a> {
    /// Manifest directory — resolve relative paths (`dest`, `out`) against this.
    pub dir: &'a Path,
    /// The pipeline's DuckDB file — operators that touch tables open this.
    pub db_path: &'a Path,
    /// The run's own variables for the step (`ARC_PARAM_*`, `ARC_DB_PATH`,
    /// `ARC_RUN_ID`, `ARC_PUBLISH`), passed through to subprocess operators.
    pub env: &'a HashMap<String, String>,
    /// The variables of the manifest's `dotenv:` files. Not passed to any subprocess:
    /// credential lookups read `secrets` (process env > explicit `--secrets-stdin` /
    /// `--secrets-file` > `dotenv:`), falling back to process env then `dotenv:` in tests.
    pub dotenv: &'a HashMap<String, String>,
    /// Step timeout, if any — enforced by `run_process` (Inherit mode).
    pub timeout: Option<Duration>,
    /// The shared fetch cache, when the environment gives the run one. Ingress
    /// operators consult it so the same URL is transferred once however many
    /// Protocols want it; `None` is a run with no cache, which every other operator
    /// is anyway.
    pub cache: Option<&'a crate::fetch_cache::FetchCache>,
    /// Resolved local asset packs available to this step, keyed by pack id.
    #[allow(dead_code)]
    pub packs: HashMap<String, ResolvedPack>,
    /// Name of the executing step (used for error reporting and subflow workspace keying).
    pub step_name: &'a str,
    /// Original source directory of the executing Protocol.
    pub source_dir: &'a Path,
    /// Whether `--force` was passed to the run.
    pub force: bool,
    /// Whether `--publish` (or target `publish: required`) is active on the run.
    pub publish: bool,
    /// Whether publishing is suppressed (`--no-publish`).
    pub no_publish: bool,
    /// Whether offline mode is active (`--offline` or `ARCFORM_OFFLINE`). Distinct from
    /// `assets.no_download` (`--no-download-assets`, packs-only).
    pub offline: bool,
    /// Local asset pack options for the run (`--download-assets`, `--no-download-assets`,
    /// `--offline`, `--verify-assets`).
    pub assets: crate::local_assets::run_plan::AssetRunOptions,
    /// Secret values forwarded by `run_protocol` so `public_record` scrubs them.
    pub forwarded_secrets: &'a std::sync::Mutex<Vec<String>>,
    /// Resolved secrets declared for this step (never another step's secrets).
    #[allow(dead_code)]
    pub secrets: &'a ResolvedStepSecrets,
    /// Every declared secret variable across the manifest, stripped from any child process
    /// spawned by [`run_process`] before `env` is applied.
    pub strip_env: &'a std::collections::BTreeSet<String>,
    /// Central run-level secret scrubber applied to child stdout/stderr in [`run_process`].
    pub scrubber: &'a crate::secrets::SecretScrubber,
    /// Declared `inputs:` of the executing Protocol's manifest (empty outside a run).
    pub parent_inputs: &'a indexmap::IndexMap<String, crate::manifest::InputSpec>,
}

/// Additional staleness digest beyond an operator's reference and serialized `with:`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtraConfigHash {
    None,
    Digest(String),
    AlwaysStale,
}

impl<'a> OpContext<'a> {
    /// Look up a resolved local asset pack by id. Fails cleanly if the pack was not
    /// resolved into the step's execution context.
    #[allow(dead_code)]
    pub fn pack(&self, pack_id: &str) -> Result<&ResolvedPack> {
        self.packs
            .get(pack_id)
            .ok_or_else(|| Error::LocalAssetNotResolved {
                pack_id: pack_id.to_string(),
            })
    }

    /// Look up a required secret declared by this step. Fails cleanly if absent or empty.
    #[allow(dead_code)]
    pub fn secret(&self, env_var: &str) -> Result<&str> {
        self.secrets
            .get(env_var)
            .ok_or_else(|| Error::MissingSecret {
                env_var: env_var.to_string(),
            })
    }

    /// Look up an optional secret declared by this step.
    #[allow(dead_code)]
    pub fn optional_secret(&self, env_var: &str) -> Option<&str> {
        self.secrets.get(env_var)
    }
}

/// An empty `dotenv:` map, for a context built outside a run.
#[cfg(test)]
pub(crate) fn no_dotenv() -> &'static HashMap<String, String> {
    static EMPTY: std::sync::OnceLock<HashMap<String, String>> = std::sync::OnceLock::new();
    EMPTY.get_or_init(HashMap::new)
}

/// An empty stripped-secret set, for a context built outside a run.
#[cfg(test)]
pub(crate) fn no_strip_env() -> &'static std::collections::BTreeSet<String> {
    static EMPTY: std::sync::OnceLock<std::collections::BTreeSet<String>> =
        std::sync::OnceLock::new();
    EMPTY.get_or_init(std::collections::BTreeSet::new)
}

/// An empty secret scrubber, for a context built outside a run.
#[cfg(test)]
pub(crate) fn no_scrubber() -> &'static crate::secrets::SecretScrubber {
    static EMPTY: std::sync::OnceLock<crate::secrets::SecretScrubber> = std::sync::OnceLock::new();
    EMPTY.get_or_init(crate::secrets::SecretScrubber::default)
}

/// An empty parent `inputs:` map, for a context built outside a run.
#[cfg(test)]
pub(crate) fn no_parent_inputs() -> &'static indexmap::IndexMap<String, crate::manifest::InputSpec>
{
    static EMPTY: std::sync::OnceLock<indexmap::IndexMap<String, crate::manifest::InputSpec>> =
        std::sync::OnceLock::new();
    EMPTY.get_or_init(indexmap::IndexMap::new)
}

/// A first-class typed operator. Registered in the [`catalog`], addressed by
/// `op: <name>@<semver>`.
pub trait Operator: Sync {
    /// Catalog name — the `<name>` in `op: <name>@<ver>`.
    fn name(&self) -> &'static str;

    /// Operator version. A Protocol pins it with a semver constraint, exactly as
    /// `engine_version` pins the engine — extending local≡cloud parity to every operator.
    fn version(&self) -> semver::Version;

    /// Validate the config and declare the assets this step reads/produces, so lineage
    /// holds at the boundary. Doubles as the config-validation gate (a `with:` that does
    /// not deserialize is an `Err` here, surfaced at manifest load).
    fn assets(&self, with: &Value) -> Result<OpAssets>;

    /// Execute the operator.
    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput>;

    /// Whether the step runs on every run, never skipped as fresh. For an operator
    /// whose effect lives outside the Protocol, where a hash of its inputs cannot
    /// tell whether the last run's effect is the one this run wants.
    fn always_runs(&self) -> bool {
        false
    }

    /// Whether the step runs on every run for the given `with:` configuration.
    fn always_runs_for(&self, _with: &Value) -> bool {
        self.always_runs()
    }

    /// Additional staleness digest beyond `op` and serialized `with:`, resolved against `source_dir`.
    fn extra_config_hash(&self, _with: &Value, _source_dir: &Path) -> ExtraConfigHash {
        ExtraConfigHash::None
    }

    /// Whether the step publishes what it reads to somewhere other people read it, so a
    /// check on that data has to come before it. See `check::refuse_publish_before_error_check`.
    fn publishes(&self) -> bool {
        false
    }

    /// Whether the step fetches data from the network, so `arc test` must give it a
    /// fixture in its place. See `protocol_test::plan_test`.
    fn ingress(&self) -> bool {
        false
    }

    /// The cargo feature this build leaves out that the operator needs to run, or
    /// `None` when this build can run it. An operator is in the [`catalog`] in every
    /// build, so its step validates and is described either way; only `run` needs
    /// the feature, and a run refuses such a step before any step runs (see
    /// [`refuse_unrunnable`]).
    fn missing_feature(&self) -> Option<&'static str> {
        None
    }

    /// Local asset packs this step requires at run time. Returns an empty list for
    /// operators that need no downloaded pack; revision pins come from top-level `packs:`.
    fn required_packs(&self, _with: &Value) -> Result<Vec<PackRequirement>> {
        Ok(Vec::new())
    }

    /// Environment-variable secrets and credential config this step reads at run time.
    /// Returns an empty list for operators that need no secrets.
    fn required_secrets(&self, _with: &Value) -> Result<Vec<crate::secrets::SecretRequirement>> {
        Ok(Vec::new())
    }
}

static PARQUET_EXPORT: ParquetExport = ParquetExport;
static HTTP_FETCH: HttpFetch = HttpFetch;
static HTML_LINK_DISCOVER: HtmlLinkDiscover = HtmlLinkDiscover;
static ARCHIVE_EXTRACT: ArchiveExtract = ArchiveExtract;
static DATAPACKAGE_DESCRIBE: DatapackageDescribe = DatapackageDescribe;
static FINETYPE_VALIDATE: FinetypeValidate = FinetypeValidate;
static FRICTIONLESS_VALIDATE: FrictionlessValidate = FrictionlessValidate;
static SPLINK: Splink = Splink;
static YDF: Ydf = Ydf;
static FORECAST: Forecast = Forecast;
static RECOMMEND: Recommend = Recommend;
static OPTIMISE: Optimise = Optimise;
static DLT: Dlt = Dlt;
static UMAP_PROJECT: UmapProject = UmapProject;
static TEXT_EMBED: TextEmbed = TextEmbed;
static UV: Uv = Uv;
static DUCKLAKE_PUBLISH: ducklake_publish::DucklakePublish = ducklake_publish::DucklakePublish;
static DUCKLAKE_WRITE: ducklake_write::DucklakeWrite = ducklake_write::DucklakeWrite;
static LAKE_DESCRIPTOR: lake_descriptor::LakeDescriptor = lake_descriptor::LakeDescriptor;
static OPENDAL_FETCH: OpendalFetch = OpendalFetch;
static RUN_PROTOCOL: run_protocol::RunProtocol = run_protocol::RunProtocol;
static CONVERT_CHARSET: convert_charset::ConvertCharset = convert_charset::ConvertCharset;
static ENCRYPT_COLUMN: encrypt_column::EncryptColumn = encrypt_column::EncryptColumn;
static STANDARDISE_CONTACT: standardise_contact::StandardiseContact =
    standardise_contact::StandardiseContact;
static PARSE_INTERNATIONAL_ADDRESS: parse_international_address::ParseInternationalAddress =
    parse_international_address::ParseInternationalAddress;
static RECONCILE: reconcile::Reconcile = reconcile::Reconcile;

/// The built-in operator catalog: every operator, in every build.
///
/// A transport feature gates only an operator's `run`, never its name, version,
/// `with:` config or the assets it declares, so a build without the transport still
/// validates and describes a manifest that names the operator. The ureq-backed ops
/// (`http_fetch`, `html_link_discover`, and the lake's `ducklake_write` and
/// `lake_descriptor`) run only under `http-fetch` (enabled via `cli`; a
/// `default-features = false` library consumer builds without ureq, see Cargo.toml),
/// and `opendal_fetch` runs only under `opendal` (off by default to keep the single
/// binary lean). Run without its feature, each fails naming the feature it needs:
/// see [`transport_missing`].
fn catalog() -> Vec<&'static dyn Operator> {
    #[allow(unused_mut)]
    let mut ops: Vec<&'static dyn Operator> = vec![
        &PARQUET_EXPORT,
        &ARCHIVE_EXTRACT,
        &DATAPACKAGE_DESCRIBE,
        &FINETYPE_VALIDATE,
        &FRICTIONLESS_VALIDATE,
        &SPLINK,
        &YDF,
        &FORECAST,
        &RECOMMEND,
        &OPTIMISE,
        &DLT,
        &UMAP_PROJECT,
        &TEXT_EMBED,
        &UV,
        &DUCKLAKE_PUBLISH,
        &HTTP_FETCH,
        &HTML_LINK_DISCOVER,
        &DUCKLAKE_WRITE,
        &LAKE_DESCRIPTOR,
        &OPENDAL_FETCH,
        &RUN_PROTOCOL,
        &CONVERT_CHARSET,
        &ENCRYPT_COLUMN,
        &STANDARDISE_CONTACT,
        &PARSE_INTERNATIONAL_ADDRESS,
        &RECONCILE,
    ];
    // A test-only operator that requires the packs its `with:` names, so the run's pack
    // handling can be tested end to end with small packs a test makes. Present only in a debug build, and only when the tests ask for it.
    #[cfg(debug_assertions)]
    if pack_probe::enabled() {
        ops.push(&pack_probe::PACK_PROBE);
    }
    ops
}

/// The error for an operator step this build cannot run, because it leaves out
/// the transport feature the operator runs on: the operator is in the catalog, so
/// its step validates and is described, but nothing in this build can carry its
/// requests. `step` is the step's name, or the operator's where the step's is not
/// known.
pub(crate) fn transport_missing(step: &str, op: &str, feature: &str) -> Error {
    Error::StepExecution {
        step: step.to_string(),
        source: std::io::Error::other(format!(
            "operator '{op}' needs arc built with the `{feature}` feature, which this build \
             leaves out: the step validates here, but only such a build can run it"
        )),
    }
}

/// Refuse a manifest naming an operator this build cannot run, before any step
/// runs, so a run never stops part-way at a step it could never have run. A build
/// without the feature once refused such a manifest at load as naming an unknown
/// operator; it now loads, validates and is described, and only running it is
/// refused.
pub(crate) fn refuse_unrunnable(manifest: &crate::manifest::Manifest) -> Result<()> {
    for step in &manifest.steps {
        let Some(op) = step.op.as_deref().and_then(|op| resolve(op).ok()) else {
            continue;
        };
        if let Some(feature) = op.missing_feature() {
            return Err(transport_missing(&step.name, op.name(), feature));
        }
    }
    Ok(())
}

/// Resolve an `op:` reference (`name` or `name@<semver-req>`) from the catalog,
/// checking the version constraint. Returns a validation error if the operator is
/// unknown or the installed version doesn't satisfy the constraint.
pub fn resolve(op_ref: &str) -> Result<&'static dyn Operator> {
    let (name, req) = match op_ref.split_once('@') {
        Some((n, r)) => (n.trim(), Some(r.trim())),
        None => (op_ref.trim(), None),
    };
    let op = catalog()
        .into_iter()
        .find(|o| o.name() == name)
        .ok_or_else(|| {
            Error::ManifestValidation(format!(
                "unknown operator '{}' (not in the operator catalog)",
                name
            ))
        })?;
    if let Some(req) = req {
        let vreq = semver::VersionReq::parse(req).map_err(|_| {
            Error::ManifestValidation(format!(
                "operator '{}': invalid version constraint '{}' (expected semver, e.g. '1' or '^1.2')",
                name, req
            ))
        })?;
        if !vreq.matches(&op.version()) {
            return Err(Error::ManifestValidation(format!(
                "operator '{}@{}' not satisfied by installed version {}",
                name,
                req,
                op.version()
            )));
        }
    }
    Ok(op)
}

/// Resolve and declare an operator step's assets in one call — used by manifest
/// validation and the asset-graph builder (which have no [`OpContext`]).
pub fn assets_for(op_ref: &str, with: Option<&Value>) -> Result<OpAssets> {
    resolve(op_ref)?.assets(with.unwrap_or(&Value::Null))
}

/// Resolve an operator step and return the local asset packs it requires.
pub(crate) fn required_packs_for(
    op_ref: &str,
    with: Option<&Value>,
) -> Result<Vec<PackRequirement>> {
    resolve(op_ref)?.required_packs(with.unwrap_or(&Value::Null))
}

/// Resolve an operator step and return the environment-variable secrets it requires.
pub(crate) fn required_secrets_for(
    op_ref: &str,
    with: Option<&Value>,
) -> Result<Vec<crate::secrets::SecretRequirement>> {
    resolve(op_ref)?.required_secrets(with.unwrap_or(&Value::Null))
}

/// Every operator in the built-in [`catalog`], by name, in catalog order.
///
/// Every build lists every operator, including one it cannot run for want of a
/// transport feature (see [`Operator::missing_feature`]). `arc operator describe`
/// and `arc mcp`'s `operator_describe` list the operators from it, and the tests
/// walk every one.
pub(crate) fn catalog_names() -> Vec<&'static str> {
    catalog().into_iter().map(|o| o.name()).collect()
}

/// The analytical stage an `op:` step of the operator `op_ref` (`name` or
/// `name@<semver-req>`) takes when its author writes no `stage:`: one of
/// [`CANONICAL_STAGES`](crate::manifest::CANONICAL_STAGES), or `None` for an
/// operator whose step could be any stage and for a name not in the catalog.
///
/// No operator defaults to `join`: joining is what a `sql:` step does, and arc does
/// not guess a SQL step's stage. `run_protocol` has none either, since the child
/// Protocol it runs can do any stage's work. `every_catalog_operator_has_a_default_stage_or_a_reason`
/// fails when an operator is added without a decision here.
pub(crate) fn default_stage(op_ref: &str) -> Option<&'static str> {
    let name = op_ref
        .split_once('@')
        .map_or(op_ref, |(name, _)| name)
        .trim();
    match name {
        "http_fetch" | "opendal_fetch" | "html_link_discover" | "dlt" => Some("acquire"),
        "archive_extract"
        | "uv"
        | "convert_charset"
        | "encrypt_column"
        | "standardise_contact"
        | "parse_international_address" => Some("shape"),
        "splink" | "ydf" | "forecast" | "recommend" | "optimise" | "umap_project"
        | "text_embed" | "reconcile" => Some("model"),
        "parquet_export"
        | "datapackage_describe"
        | "finetype_validate"
        | "frictionless_validate"
        | "ducklake_write"
        | "ducklake_publish"
        | "lake_descriptor" => Some("publish"),
        _ => None,
    }
}

/// The JSON Schema (Draft 2020-12) for an operator's `with:` block, or `None` for a
/// name not in the catalog.
///
/// This is the authoring-form emission the module doc anticipates: it describes the
/// shape a `with:` block must take so an editor or the `arc mcp` `operator_describe`
/// tool can build a form or validate a draft. It is a *description*, not the gate —
/// each operator's typed `serde` deserialize (see its `…Config::parse`) remains the
/// load-time validator, and this schema is hand-kept in step with it (the
/// `every_catalog_operator_has_a_with_schema` test fails if a new operator is added
/// without one). [`description`] reads it too, for each role's `required` and
/// `min_items` and for the `parameters` left once the roles are taken out.
///
/// It answers alike in every build: `opendal_fetch` has a schema in a build without
/// `opendal`, as it is in that build's catalog.
pub(crate) fn with_schema(op_name: &str) -> Option<serde_json::Value> {
    use serde_json::json;

    // A `with:` schema: an object of the operator's typed fields, closed to unknown
    // keys (every config is `#[serde(deny_unknown_fields)]`).
    fn object(properties: serde_json::Value, required: &[&str]) -> serde_json::Value {
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "additionalProperties": false,
            "properties": properties,
            "required": required,
        })
    }
    let str_headers = json!({
        "type": "object",
        "description": "Extra non-secret request headers (a default User-Agent is set unless overridden). Literal Authorization and Cookie headers are refused; use `headers_env` instead.",
        "additionalProperties": { "type": "string" }
    });
    let header_env_secrets_http_fetch = json!({
        "type": "object",
        "description": "Secret-backed request headers. Each value is an environment-variable name (`[A-Za-z_][A-Za-z0-9_]*`) or `{ env, prefix?, suffix? }`. Resolved values bypass the shared fetch cache and are stripped on HTTP redirects.",
        "additionalProperties": {
            "description": "An environment-variable name string or an object `{ env, prefix?, suffix? }`."
        }
    });
    let header_env_secrets_discover = json!({
        "type": "object",
        "description": "Secret-backed request headers. Each value is an environment-variable name (`[A-Za-z_][A-Za-z0-9_]*`) or `{ env, prefix?, suffix? }`. Resolved values are stripped on HTTP redirects.",
        "additionalProperties": {
            "description": "An environment-variable name string or an object `{ env, prefix?, suffix? }`."
        }
    });
    let header_env_secrets_reconcile = json!({
        "type": "object",
        "description": "Secret-backed request headers, for a service that needs a key. Each value is an environment-variable name (`[A-Za-z_][A-Za-z0-9_]*`) or `{ env, prefix?, suffix? }`.",
        "additionalProperties": {
            "description": "An environment-variable name string or an object `{ env, prefix?, suffix? }`."
        }
    });
    let header_env_secrets_opendal = json!({
        "type": "object",
        "description": "Secret-backed request headers (http/https only). Each value is an environment-variable name (`[A-Za-z_][A-Za-z0-9_]*`) or `{ env, prefix?, suffix? }`. Credentialed http/https fetches refuse redirects and fail on 3xx responses.",
        "additionalProperties": {
            "description": "An environment-variable name string or an object `{ env, prefix?, suffix? }`."
        }
    });

    let schema = match op_name {
        "parquet_export" => object(
            json!({
                "input": { "type": "string", "description": "Source table or view in the pipeline DB to export." },
                "dest": { "type": "string", "description": "Destination Parquet path, relative to the protocol directory." },
                "compression": { "type": "string", "description": "Parquet codec.", "default": "zstd" },
                "row_group_size": { "type": "integer", "minimum": 0, "description": "Optional Parquet row-group size." },
                "order_by": { "type": "string", "description": "Optional ORDER BY clause applied to the export." },
                "metadata": {
                    "type": "object",
                    "additionalProperties": { "type": "string" },
                    "description": "Key-value metadata stamped into the Parquet footer. Keys and values are strings, written as UTF-8 bytes; read them back with decode(key)/decode(value) over parquet_kv_metadata(), since Parquet stores them untyped and DuckDB returns BLOB. Entries are emitted in sorted key order. Declaring any metadata changes the file's bytes and so its hash; declaring none leaves the output unchanged."
                },
                "descriptor": { "type": "string", "description": "A Data Package descriptor (datapackage.json) to write into the footer under the key `datapackage.json`, so the file describes itself. The footer copy leaves out the package's `created` and each resource's `bytes` and `hash`, which a file cannot state about itself without changing them, so unchanged input gives the same bytes on every run." },
                "descriptor_out": { "type": "string", "description": "Where to write the finished descriptor: `descriptor` with the chosen resource's `bytes` and `hash` measured off the written file, and `created` carried over when the file is unchanged. Needs `descriptor`, and must name a different file from it." },
                "resource": { "type": "string", "description": "The resource `descriptor_out` measures, by name. Needed only when the descriptor declares more than one." },
                "carry_created_from": { "type": "string", "description": "The finished descriptor of the copy published before, read for its `created`: when its resource's `hash` equals the written file's, the finished descriptor keeps that `created`. It must declare both, as `lake_descriptor` writes for a lake table; one stripped of them carries nothing. Omitted, the step reads `descriptor_out` as the last run left it. Absent on disk, the descriptor's own `created` stands." }
            }),
            &["input", "dest"],
        ),
        "http_fetch" => object(
            json!({
                "url": { "type": "string", "description": "Source URL (http/https)." },
                "out": { "type": "string", "description": "Destination path, relative to the protocol directory. Written atomically." },
                "headers": str_headers,
                "headers_env": header_env_secrets_http_fetch,
                "sha256": { "type": "string", "pattern": "^[0-9a-fA-F]{64}$", "description": "Pin the artifact's SHA-256. Pinned bytes are taken from the shared fetch cache without asking the origin, and a transfer that does not match is refused." }
            }),
            &["url", "out"],
        ),
        "opendal_fetch" => object(
            json!({
                "from": { "type": "string", "description": "Scheme-dispatched source: https://host/key, s3://bucket/key, r2://bucket/key, gcs://bucket/key, azblob://container/key." },
                "to": { "type": "string", "description": "Destination path, relative to the protocol directory. Written atomically." },
                "headers": str_headers,
                "headers_env": header_env_secrets_opendal,
                "credential": {
                    "type": "object",
                    "description": "Explicit storage or HTTP credential referencing environment-variable names. Required at manifest load for `r2://` and `azblob://` / `az://` / `azure://` URLs; optional on `s3://` (keeps the ambient AWS environment fallback), `gcs://` / `gs://`, and `http://` / `https://`. Credentialed http/https fetches refuse redirects and fail on 3xx responses.",
                    "oneOf": [
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "type": { "type": "string", "enum": ["s3"] },
                                "region": { "type": "string" },
                                "endpoint": { "type": "string" },
                                "env": {
                                    "type": "object",
                                    "additionalProperties": false,
                                    "properties": {
                                        "key_id": { "type": "string" },
                                        "secret": { "type": "string" },
                                        "session_token": { "type": "string" },
                                        "region": { "type": "string" },
                                        "endpoint": { "type": "string" }
                                    },
                                    "required": ["key_id", "secret"]
                                }
                            },
                            "required": ["type", "env"]
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "type": { "type": "string", "enum": ["r2"] },
                                "region": { "type": "string" },
                                "endpoint": { "type": "string" },
                                "account_id": { "type": "string" },
                                "env": {
                                    "type": "object",
                                    "additionalProperties": false,
                                    "properties": {
                                        "key_id": { "type": "string" },
                                        "secret": { "type": "string" },
                                        "account_id": { "type": "string" },
                                        "endpoint": { "type": "string" },
                                        "region": { "type": "string" }
                                    },
                                    "required": ["key_id", "secret"]
                                }
                            },
                            "required": ["type", "env"]
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "type": { "type": "string", "enum": ["gcs"] },
                                "endpoint": { "type": "string" },
                                "env": {
                                    "type": "object",
                                    "additionalProperties": false,
                                    "properties": {
                                        "key_id": { "type": "string" },
                                        "secret": { "type": "string" },
                                        "credential": { "type": "string" },
                                        "credential_path": { "type": "string" },
                                        "token": { "type": "string" },
                                        "endpoint": { "type": "string" }
                                    }
                                }
                            },
                            "required": ["type", "env"]
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "type": { "type": "string", "enum": ["azure"] },
                                "endpoint": { "type": "string" },
                                "account_name": { "type": "string" },
                                "env": {
                                    "type": "object",
                                    "additionalProperties": false,
                                    "properties": {
                                        "connection_string": { "type": "string" },
                                        "account_name": { "type": "string" },
                                        "account_key": { "type": "string" },
                                        "sas_token": { "type": "string" },
                                        "endpoint": { "type": "string" }
                                    }
                                }
                            },
                            "required": ["type", "env"]
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "type": { "type": "string", "enum": ["http"] },
                                "endpoint": { "type": "string" },
                                "env": {
                                    "type": "object",
                                    "additionalProperties": false,
                                    "properties": {
                                        "token": { "type": "string" },
                                        "username": { "type": "string" },
                                        "password": { "type": "string" }
                                    }
                                }
                            },
                            "required": ["type", "env"]
                        }
                    ]
                }
            }),
            &["from", "to"],
        ),
        "html_link_discover" => object(
            json!({
                "url": { "type": "string", "description": "Index page to fetch (http/https)." },
                "pattern": { "type": "string", "description": "Regex tested (unanchored) against each raw href; matches are kept." },
                "out": { "type": "string", "description": "Destination URL-list path (newline-delimited), relative to the protocol dir." },
                "headers": str_headers,
                "headers_env": header_env_secrets_discover
            }),
            &["url", "pattern", "out"],
        ),
        "archive_extract" => object(
            json!({
                "archive": { "type": "string", "description": "Source .zip, relative to the protocol dir." },
                "members": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Explicit member names to extract (exact match). Supply this or `pattern`."
                },
                "pattern": { "type": "string", "description": "Regex tested (unanchored) against each member name; matches are extracted. Supply this or `members`." },
                "dest": { "type": "string", "description": "Destination directory, relative to the protocol dir." },
                "dates": { "type": "string", "description": "Optional JSON file path, relative to the protocol dir, recording each extracted member's zip-recorded date (local YYYY-MM-DD with no time zone) as `{\"member\", \"date\"}` rows." },
                "remove_stale": {
                    "type": "boolean",
                    "default": false,
                    "description": "After extracting, delete every file under `dest`, subdirectories included, that the archive does not hold, so a member renamed on each publish does not pile up. Anything else kept in `dest` is deleted too, apart from the `dates` file and symbolic links. The step refuses, deleting nothing, when no member is selected, or when `dest` is the protocol directory, is outside it, or holds the archive, the database or arc's run records."
                }
            }),
            &["archive", "dest"],
        ),
        "datapackage_describe" => object(
            json!({
                "parquet": { "type": "string", "description": "Built Parquet whose columns FineType types." },
                "overrides": { "type": "string", "description": "Curated descriptor sidecar (JSON) overlaid onto FineType's base." },
                "out": { "type": "string", "description": "datapackage.json to write." },
                "expect_finetype_version": { "type": "string", "description": "Pin the run to one exact finetype release. Refuses, naming both versions, unless the resolved `finetype` on PATH reports exactly this version." },
                "nominations": { "type": "string", "description": "Declared column types (conventionally `nominations.finetype.json`) passed to `finetype profile --nominations`. Needs a finetype that carries the flag; the step refuses before profiling when the one on PATH is older." },
                "references": {
                    "type": "array",
                    "description": "The Parquet file holding each resource a foreign key in the descriptor references, other than the described one. The step reads each to check the key's values exist there, and refuses a foreign key whose resource is not listed here.",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "resource": { "type": "string", "description": "The resource name a foreign key's `reference.resource` gives." },
                            "parquet": { "type": "string", "description": "The Parquet file holding that resource, relative to the protocol directory." }
                        },
                        "required": ["resource", "parquet"]
                    }
                }
            }),
            &["parquet", "overrides", "out"],
        ),
        "finetype_validate" => object(
            json!({
                "parquet": { "type": "string", "description": "Built Parquet to check." },
                "schema": { "type": "string", "description": "Self-derived JSON-Schema contract to check against." },
                "extension": { "type": "string", "description": "Optional path to a FineType DuckDB extension file, resolved relative to the protocol directory when relative (otherwise uses FINETYPE_DUCKDB_EXT or installs DuckDB's community finetype extension)." }
            }),
            &["parquet", "schema"],
        ),
        "frictionless_validate" => object(
            json!({
                "descriptor": { "type": "string", "description": "Data Package descriptor (JSON) to validate, relative to the protocol directory." },
                "rejections": { "type": "string", "description": "Optional JSON file listing expected Frictionless rejections pinned to `frictionless_version`, relative to the protocol directory." }
            }),
            &["descriptor"],
        ),
        "splink" => {
            let mut schema = object(
                json!({
                    "inputs": {
                        "type": "array",
                        "minItems": 1,
                        "description": "The Parquet files the model scores, each under a role. The role is the name the model's SQL uses for that file's rows (and what `source_dataset` carries in the output); one input is a dedupe, two or more are a link. A role given twice is refused.",
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "role": { "type": "string", "pattern": "^[a-z][a-z0-9_]*$", "description": "The input's name: a lowercase letter, then lowercase letters, digits or underscores." },
                                "path": { "type": "string", "description": "The Parquet file, relative to the protocol directory." }
                            },
                            "required": ["role", "path"]
                        }
                    },
                    "model": { "type": "string", "description": "A Splink settings file, as Splink's own JSON. Every non-null comparison level in it must carry both m_probability and u_probability: the step does not train." },
                    "threshold_match_probability": { "type": "number", "minimum": 0, "exclusiveMaximum": 1, "description": "Keep pairs at or above this match probability. Set at most one of the two thresholds; with neither, every blocked pair is written." },
                    "threshold_match_weight": { "type": "number", "description": "Keep pairs at or above this match weight. Set at most one of the two thresholds." },
                    "out": { "type": "string", "description": "The Parquet file Splink's predictions are written to, sorted so two runs on the same inputs are byte-identical." }
                }),
                &["inputs", "model", "out"],
            );
            schema["x-at-most-one-of"] =
                json!(["threshold_match_probability", "threshold_match_weight"]);
            schema
        }
        "ydf" => object(
            json!({
                "train": { "type": "string", "description": "The Parquet file the model is trained on, relative to the protocol directory." },
                "label": { "type": "string", "description": "The column the model learns to predict. A training row with a NULL label is refused: filter it out in a SQL step first." },
                "task": { "type": "string", "enum": YDF_TASKS, "default": "classification", "description": "What the label is. `classification`: a class, held as text, an integer or a boolean (a floating-point label is refused), and the prediction is the most probable class. `regression`: a number, and the prediction is a number." },
                "learner": { "type": "string", "enum": YDF_LEARNERS, "default": "gradient_boosted_trees", "description": "The decision-forest learner: a single CART tree, gradient boosted trees, or a random forest." },
                "features": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "The columns the model learns from, in order. Leave it out to learn from every column of `train` but the label, which includes an id column if the table has one; name the features to leave such a column out." },
                "num_trees": { "type": "integer", "minimum": 1, "description": "How many trees to grow. Unset, YDF's default for the learner (300). Refused with `learner: cart`, which grows one tree." },
                "seed": { "type": "integer", "minimum": 0, "default": 123456, "description": "The random seed. The same seed and data train the same model: training runs on one thread, because YDF's training is the same for a seed only at the same thread count." },
                "score": { "type": "string", "description": "The Parquet file the model is applied to, relative to the protocol directory. Unset, the training table is scored. It needs every feature, with the same types; it need not hold the label." },
                "out": { "type": "string", "description": "The Parquet file predictions are written to: every row and column of the scored table, in the file's order, plus the prediction column, and for classification `<prediction column>_probability`, the probability of the predicted class. Two runs on the same inputs and seed write the same bytes." },
                "prediction_column": { "type": "string", "default": "prediction", "description": "The name of the prediction column in `out`. The prediction has the label's type for classification and is DOUBLE for regression. Refused when the scored table already has the column." },
                "model": { "type": "string", "description": "A directory the trained model is saved to, in YDF's own format, which YDF's tools read. Replaced on every run, so it must be absent, empty or a YDF model already; the step refuses to replace any other directory. YDF's saved files differ in their bytes from run to run even when the model is the same, so a step reading the directory re-runs after every training." }
            }),
            &["train", "label", "out"],
        ),
        "forecast" => object(
            json!({
                "input": { "type": "string", "description": "The Parquet file of known values, one row for each series and period, relative to the protocol directory. The periods of a series must be evenly spaced, with none missing or repeated, and every series must have the same step." },
                "series": { "type": "string", "description": "The column that says which series a row belongs to: text, an integer or another type that is not a floating-point number. Leave it out when the whole table is one series." },
                "time": { "type": "string", "description": "The column that orders a series: a date, a timestamp or an integer. The step between periods is read from it, by calendar months where every date falls on the same day of the month (or on its last day), and otherwise as a fixed length." },
                "value": { "type": "string", "description": "The numeric column to forecast. A NULL, NaN or infinite value is refused: filter or fill it in a SQL step first." },
                "horizon": { "type": "integer", "minimum": 1, "description": "How many periods to forecast after each series' last one." },
                "model": { "type": "string", "enum": FORECAST_MODELS, "default": "auto", "description": "The model. `arima`, `ets` and `theta` each select their own form for a series. `naive` repeats the last value, `seasonal_naive` the last season, `mean` the average, and `drift` carries on the line from the first value to the last. `auto` chooses for each series between `arima` (with a season of 12 or less, since it is slow on a longer one), `ets`, `theta`, `seasonal_naive` (with a season) and `naive`, by the smallest mean absolute error over up to three of the series' own last horizons; a series too short to test on gets `seasonal_naive`, or `naive` when it has no season or too few rows for one." },
                "season_length": { "type": "integer", "minimum": 1, "description": "How many periods make a season; 1 is no season. Unset, it follows the time step: 12 for months, 4 for quarters, 7 for days, 24 for hours, and 1 for any other step or an integer time." },
                "levels": { "type": "array", "items": { "type": "integer", "minimum": 1, "exclusiveMaximum": 100 }, "minItems": 1, "description": "The prediction intervals to write, as percentages. Unset, 80 and 95. `95` writes `lower_95` and `upper_95`, the range the model expects to hold the value 95 times in 100." },
                "out": { "type": "string", "description": "The Parquet file forecasts are written to: one row for each series and future period, sorted by both, with the series and time columns under their own names and types, `model` (the model used), `forecast`, and `lower_<level>` and `upper_<level>` for each level. Two runs on the same input write the same bytes; no model draws on a random seed the step could set." }
            }),
            &["input", "time", "value", "horizon", "out"],
        ),
        "recommend" => object(
            json!({
                "ratings": { "type": "string", "description": "The Parquet file of known ratings, one row for each user and item, relative to the protocol directory. A NULL, or a second rating of one item by one user, is refused: filter or aggregate it in a SQL step first." },
                "user": { "type": "string", "description": "The column that names the user: text, an integer or another type that is not a floating-point number." },
                "item": { "type": "string", "description": "The column that names the item, of a type `user` could have." },
                "rating": { "type": "string", "description": "The numeric column holding the rating. Predicted ratings are held between the lowest and highest rating in the table." },
                "algorithm": { "type": "string", "enum": RECOMMEND_ALGORITHMS, "default": "svd", "description": "How to learn from the ratings. `svd`: matrix factorisation with a bias for each user and item. `nmf`: matrix factorisation with factors that are never negative, which refuses a negative rating. `knn`: a weighted average of the user's ratings of the 40 most similar items, the slowest of the three on a large table." },
                "factors": { "type": "integer", "minimum": 1, "description": "How many factors describe each user and item. Unset, Surprise's default (100 for `svd`, 15 for `nmf`). Refused with `knn`." },
                "epochs": { "type": "integer", "minimum": 1, "description": "How many passes training makes over the ratings. Unset, Surprise's default (20 for `svd`, 50 for `nmf`). Refused with `knn`." },
                "seed": { "type": "integer", "minimum": 0, "exclusiveMaximum": 4294967296u64, "default": 123456, "description": "The random seed the factors start from. The same seed and ratings write the same bytes, whatever order the ratings are in. `knn` draws nothing at random, so the seed does not change it." },
                "top_n": { "type": "integer", "minimum": 1, "default": 10, "description": "How many items to recommend to each user. A user with fewer unrated items gets those." },
                "out": { "type": "string", "description": "The Parquet file recommendations are written to: for each user, the items they have not rated that the model rates highest, as the user and item columns, `rank` (1 is the best) and `predicted_rating`. Items are ranked before a rating is held to the scale, so two that both show the highest rating are still in the model's order." },
                "pairs": { "type": "string", "description": "A Parquet file of users and items to predict ratings for, with the same user and item columns as `ratings`. A user or item with no known rating gets a prediction from what is known of the other, or the mean rating. Needs `predictions`." },
                "predictions": { "type": "string", "description": "A Parquet file to write predicted ratings to: the rows and columns of `pairs` plus `predicted_rating`, or, without `pairs`, every user and item in the table that have no rating together, which is close to users times items rows." }
            }),
            &["ratings", "user", "item", "rating", "out"],
        ),
        "optimise" => object(
            json!({
                "variables": { "type": "string", "description": "The Parquet file of the problem's variables, the quantities to decide, one row for each, relative to the protocol directory." },
                "variable": { "type": "string", "description": "The column that names a variable, text or an integer. `coefficients` and `quadratic` name variables in a column of the same name." },
                "sense": { "type": "string", "enum": OPTIMISE_SENSES, "description": "Whether to `maximise` or `minimise` the objective." },
                "objective": { "type": "string", "description": "The numeric column of `variables` holding what one unit of each variable adds to the objective. Left out, only `quadratic` counts, or, without it, any solution that meets the constraints will do." },
                "lower": { "type": "string", "description": "The numeric column of `variables` holding each variable's least value, where NULL is no limit. Left out, no variable goes below 0." },
                "upper": { "type": "string", "description": "The numeric column of `variables` holding each variable's greatest value, where NULL is no limit. Left out, there is none." },
                "type": { "type": "string", "description": "The text column of `variables` holding each variable's type: `continuous`, `integer` or `binary` (0 or 1). Left out, every variable is continuous." },
                "constraints": { "type": "string", "description": "A Parquet file of constraints, one row for each. Each holds the sum of its variables times their `coefficients` between two bounds. Needs `constraint`, `coefficients`, `coefficient`, and `constraint_lower` or `constraint_upper`." },
                "constraint": { "type": "string", "description": "The column that names a constraint, text or an integer, in both `constraints` and `coefficients`." },
                "constraint_lower": { "type": "string", "description": "The numeric column of `constraints` holding the least the sum may be, where NULL is no limit. The same number in both bounds makes the constraint an equality." },
                "constraint_upper": { "type": "string", "description": "The numeric column of `constraints` holding the most the sum may be, where NULL is no limit." },
                "coefficients": { "type": "string", "description": "The Parquet file of coefficients: a row for each constraint and variable that appear together. A pair with no row has a coefficient of 0." },
                "coefficient": { "type": "string", "description": "The numeric column holding the coefficient, in `coefficients` and in `quadratic`." },
                "quadratic": { "type": "string", "description": "A Parquet file of quadratic terms: each row adds its `coefficient` times its two variables to the objective, so a covariance matrix with both its halves gives a portfolio's variance. The terms must be convex to minimise and concave to maximise, and every variable continuous. Needs `other_variable` and `coefficient`." },
                "other_variable": { "type": "string", "description": "The column of `quadratic` naming a term's second variable; the same variable as the first makes a square." },
                "time_limit": { "type": "integer", "minimum": 1, "description": "Seconds after which to stop, writing the best solution found so far, if any, with the status `time_limit`. What is found by then can differ from run to run. Unset, the solver runs until it is done." },
                "mip_gap": { "type": "number", "minimum": 0, "exclusiveMaximum": 1, "description": "How far from the best possible, as a fraction of the objective, a solution with integer or binary variables may be and still count as `optimal`. Unset, HiGHS's default of 0.0001." },
                "out": { "type": "string", "description": "The Parquet file the solution is written to: a row for each variable, sorted, with its name and `value`. Every `value` is NULL when there is no solution." },
                "summary": { "type": "string", "description": "The Parquet file of one row saying how it went: `status` (`optimal`, `infeasible`, `unbounded` or `time_limit`), `objective` (NULL when there is no solution), `sense`, `problem` (`linear`, `mixed_integer` or `quadratic`), the number of `variables` and `constraints`, and, for a mixed-integer problem, `mip_gap` and `best_bound`. An infeasible or unbounded problem does not fail the step, so check `status` in a later one." }
            }),
            &["variables", "variable", "sense", "out", "summary"],
        ),
        "dlt" => object(
            json!({
                "source": { "type": "object", "description": "dlt's own `rest_api` source configuration, as dlt's documentation describes it: the client's base URL, headers and paginator, and exactly one resource with its endpoint, query parameters and data selector. Passed to dlt as JSON, so a bracketed query key stays as written and an integer stays an integer. Refused, before any request: no `client.base_url`; other than one resource; a key named `incremental`, `auth` or `processing_steps` anywhere except inside a request's own `params`, `headers`, `json` or `data`, where such a name is the API's business; a literal `Authorization` or `Cookie` header under `headers:` (declare credentials under `with.auth:` instead); a parameter of `type: resolve` or `type: incremental`; a `write_disposition` other than `replace`." },
                "auth": {
                    "type": "object",
                    "description": "Optional authentication configuration (`bearer`, `api_key`, `http_basic`, or `oauth2_client_credentials`). Secret fields name environment variables (`[A-Za-z_][A-Za-z0-9_]*`), never literal values; resolved credentials are passed to dlt via a mode-0600 temporary file (`--auth-file`), never in argv.",
                    "oneOf": [
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "type": { "type": "string", "enum": ["bearer"] },
                                "token_env": { "type": "string" }
                            },
                            "required": ["type", "token_env"]
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "type": { "type": "string", "enum": ["api_key"] },
                                "api_key_env": { "type": "string" },
                                "name": { "type": "string" },
                                "location": { "type": "string", "enum": ["header", "query"], "default": "header" }
                            },
                            "required": ["type", "api_key_env", "name"]
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "type": { "type": "string", "enum": ["http_basic"] },
                                "username_env": { "type": "string" },
                                "password_env": { "type": "string" }
                            },
                            "required": ["type", "username_env", "password_env"]
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "type": { "type": "string", "enum": ["oauth2_client_credentials"] },
                                "access_token_url": { "type": "string" },
                                "client_id_env": { "type": "string" },
                                "client_secret_env": { "type": "string" },
                                "scope": { "type": "string" }
                            },
                            "required": ["type", "access_token_url", "client_id_env", "client_secret_env"]
                        }
                    ]
                },
                "expect_total": {
                    "type": "object",
                    "additionalProperties": false,
                    "description": "Optional guard against a fetch that stops early. `path` is a dotted path into the first response's JSON body where the API reports its record count; the fetch is refused, and nothing written, when it returns fewer records than that count minus `tolerance` (an integer, 0 or more, default 0).",
                    "properties": {
                        "path": { "type": "string", "description": "Dotted path into the first response's JSON body to the record count." },
                        "tolerance": { "type": "integer", "minimum": 0, "default": 0, "description": "How many records short of the count a fetch may come." }
                    },
                    "required": ["path"]
                },
                "page_delay_seconds": { "type": "number", "minimum": 0, "default": 0.0, "description": "Seconds to pause before each request after the first, for an API that throttles. dlt retries failed requests but has no pacing of its own." },
                "out": { "type": "string", "description": "The JSON Lines file the records are written to, relative to the protocol directory." }
            }),
            &["source", "out"],
        ),
        "umap_project" => object(
            json!({
                "input": { "type": "string", "description": "Parquet holding the columns to project." },
                "columns": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "The numeric columns to reduce, in order. A numeric scalar contributes one feature; a list/array of numerics — a vector column — contributes one per element. There is no text column and no model: to map text, write a vector column from it first (text_embed, or a SQL step calling the DuckDB embedding extension)." },
                "out": { "type": "string", "description": "Parquet to write — every input column plus projection_x and projection_y as DOUBLE, and projection_fit_id (VARCHAR, same value on every row) fingerprinting the exact numbers and knobs this fit consumed." },
                "fit": { "type": "string", "description": "Where the fitted projection is kept between runs, and the field that makes the map hold still when rows are appended. Declared as an asset this step both READS and PRODUCES: the first run writes it, every later run reads it back, and rows the fit already holds come back with the same coordinates while appended rows are placed into that layout instead of starting a new one. Omit it and every run refits the whole input, so appending one row moves every point. Two consequences worth knowing before you set it: deleting the file marks the step stale and refits, which is how you ask for a new layout on purpose; and moving neighbors, min_dist or metric while a fit exists is REFUSED naming the mismatch, because those knobs are part of what the fit is." },
                "neighbors": { "type": "integer", "minimum": 2, "default": 15, "x-at-most": { "rows_of": "input", "minus": 1, "bounds_default": true }, "x-ends": ["local", "global"], "description": "UMAP n_neighbors: low reads local structure, high reads global. At most one below the input's row count: arc run counts the rows of the Parquet `input` names when the step runs, and refuses a value above that bound before the script starts, naming the value and the row count. An unset value takes 15 or that bound, whichever is smaller. x-at-most states the bound for a program: rows_of names the with: key whose Parquet is counted, minus what is taken off its row count, and bounds_default that the bound applies to the default as well. The bound is arcform's, not umap-learn's, so umap-learn's documentation for n_neighbors does not describe it." },
                "min_dist": { "type": "number", "minimum": 0, "exclusiveMaximum": 1, "default": 0.1, "x-ends": ["packed", "spread"], "description": "UMAP min_dist: how tightly points may pack." },
                "metric": { "type": "string", "enum": UMAP_METRICS, "default": "euclidean", "description": "How the distance between two rows is measured. The default is the reading an arbitrary feature matrix wants; cosine is the reading an L2-normalised vector column wants. Nothing here scales your columns — under euclidean a wider-spread column dominates the layout, which is a decision for the SQL step that selects them." }
            }),
            &["input", "columns", "out"],
        ),
        "text_embed" => object(
            json!({
                "input": { "type": "string", "description": "Parquet holding the corpus." },
                "text_column": { "type": "string", "description": "Column to embed." },
                "extension": { "type": "string", "description": "The loadable embedding-extension artifact. A declared input: the Protocol puts it there, the operator never downloads or installs one." },
                "out": { "type": "string", "description": "Parquet to write — every input column plus the vector column as FLOAT[]." },
                "vector_column": { "type": "string", "default": "embedding", "description": "Column the vectors are written into. Name another to embed a second column of the same corpus in a later step." },
                "model": { "type": "string", "description": "Optional. A model directory (tokenizer.json + model.safetensors + config.json) to CHECK the extension against — never read for weights, which live inside the extension. Set with model_release." },
                "model_release": { "type": "string", "description": "Optional. `<model-id>@<revision>` naming the release the `model` directory was taken from. Both go into the content address the extension publishes, so the check cannot be made from the directory alone. Set with model." }
            }),
            &["input", "text_column", "extension", "out"],
        ),
        "uv" => object(
            json!({
                "script": { "type": "string", "description": "The Python script to run, relative to the protocol directory. The Protocol carries it; this operator never fetches one." },
                "sha256": { "type": "string", "pattern": "^[0-9a-f]{64}$", "description": "The script's SHA-256, lowercase hex. Checked against the bytes on disk before uv is spawned, so `op: uv@1` addresses exact bytes the way a frozen-script operator does. Editing the script is therefore a manifest edit too; the refusal prints the digest it found." },
                "deps": { "type": "array", "items": { "type": "string", "pattern": "^[A-Za-z0-9._-]+(\\[[A-Za-z0-9._,-]+\\])?==[A-Za-z0-9._+-]+$" }, "description": "Third-party requirements, each pinned `package==version`, passed to uv as --with. A range, a wildcard, an environment marker or a direct reference is refused at manifest load: any of them lets two Runs a month apart install different code while the manifest reads as unchanged." },
                "args": { "type": "array", "items": { "type": "string" }, "description": "Arguments appended after the script path, verbatim and in order." },
                "reads": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "What the step consumes. Required and non-empty — this is what puts the step in the asset graph, so a changed input marks it stale instead of being silently skipped. Names follow the same rule as a manifest `depends_on:`: a trailing separator is a directory, a glob metacharacter is a pattern." },
                "produces": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "What the step writes. Required and non-empty, so a step downstream of this one can go stale in turn." }
            }),
            &["script", "sha256", "reads", "produces"],
        ),
        "ducklake_publish" => object(
            json!({
                "file": { "type": "string", "description": "The built Parquet to publish, relative to the protocol directory. Declared as a read, so the step runs after whatever produces it and re-runs only when it was rebuilt. A byte-for-byte copy is registered, never the file itself: a build rewrites its output in place, and a registered file must never change." },
                "catalog": { "type": "string", "description": "The DuckLake catalog: a local catalog file, relative to the protocol directory, or a DuckLake connection string such as `postgres:dbname=lake`. A leading `ducklake:` is accepted." },
                "data_path": { "type": "string", "description": "Optional DATA_PATH for the attach. Omitted, DuckLake uses the path the catalog records, or `<catalog>.files/` for a new file catalog. Must be local in this version." },
                "table": { "type": "string", "description": "`table` (schema main) or `schema.table`. Created from the file's schema if it does not exist. Each publish replaces the table's rows with the file's, as one snapshot; an unchanged file is a no-op that reports the snapshot already holding it." },
                "credential": {
                    "type": "object",
                    "additionalProperties": false,
                    "description": "Optional. A DuckDB secret whose values come from the environment; the step refuses, naming the variables, when any is unset.",
                    "properties": {
                        "type": { "type": "string", "description": "The DuckDB secret TYPE: s3, r2, gcs, postgres, …" },
                        "env": { "type": "object", "minProperties": 1, "additionalProperties": { "type": "string" }, "description": "Secret parameter → the environment variable holding its value, e.g. `key_id: R2_ACCESS_KEY_ID`." }
                    },
                    "required": ["type", "env"]
                }
            }),
            &["file", "catalog", "table"],
        ),
        "lake_descriptor" => object(
            json!({
                "catalog": { "type": "string", "description": "The lake's DuckLake catalogue: an http(s) address, or a file relative to the protocol directory, with or without `ducklake:`. Attached read-only, so no credential is needed." },
                "table": { "type": "string", "pattern": "^[^.]+\\.[^.]+$", "description": "The table whose finished descriptor `out` takes, as `schema.table`. A table the lake does not hold is a first publish: the step writes nothing to `out`, removing a copy an earlier run left, so `parquet_export`'s `carry_created_from` carries nothing and the descriptor's own `created` stands." },
                "out": { "type": "string", "description": "Where `table`'s finished descriptor is written, relative to the protocol directory. Needs `table`." },
                "all": { "type": "string", "description": "Where every table the lake holds is written, relative to the protocol directory, as one JSON object mapping each table name to its finished descriptor." }
            }),
            &["catalog"],
        ),
        "ducklake_write" => object(
            json!({
                "public_base": { "type": "string", "pattern": "^https?://[^/?#]+/([^?#]*/)?$", "description": "The bucket's public base address, ending in `/`, e.g. `https://openlake.meridian.online/`. Readers resolve the catalogue and its data under it. Must be https; plain http is admitted only for 127.0.0.1 and localhost, for tests." },
                "catalog": { "type": "string", "description": "The catalogue's key under `public_base`, e.g. `catalog/open.ducklake`. Its immutable pinned copies go beside it, as `catalog/open-<sha16>.ducklake`. Relative, without `..`." },
                "data_path": { "type": "string", "description": "The key prefix DuckLake writes the lake's data files under, e.g. `lake/`; the catalogue's persisted data path is `public_base` followed by it. Relative, without `..`." },
                "local_catalog": { "type": "string", "description": "The catalogue a run without the write credential publishes into instead, relative to the protocol directory, e.g. `build/lake/open.ducklake`. Its data goes in the folder beside it, `<local_catalog>.files/`, so the local lake attaches and reads back offline." },
                "tables": {
                    "type": "array",
                    "minItems": 1,
                    "description": "The tables to publish, committed together as one snapshot. Each is upserted on its key, so the snapshot records only the rows that changed, and an unchanged publish commits nothing.",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "table": { "type": "string", "description": "`table` (schema main) or `schema.table`. The schema `meta` is reserved for the lake's descriptors." },
                            "from": { "type": "string", "description": "The Parquet file whose rows the table takes, relative to the protocol directory. Declared as a read, so the step runs after whatever produces it." },
                            "key": { "type": "array", "items": { "type": "string" }, "description": "The columns rows are matched on. Omitted, the descriptor's primaryKey; empty, the table is replaced whole when it differs." },
                            "descriptor": { "type": "string", "description": "The table's Frictionless descriptor, one resource, relative to the protocol directory. Written into the lake's meta.descriptors and meta.fields in the same snapshot; its fields must name exactly the file's columns." },
                            "readable_copy": { "type": "string", "description": "The key the file itself is uploaded to, byte for byte, for readers who download rather than attach, e.g. `bls/soc_2018.parquet`. Uploaded only once the catalogue holds the snapshot." },
                            "on_schema_change": { "type": "string", "enum": ["fail", "replace"], "default": "fail", "description": "What a change to the table's columns, other than a column added at the end, does: fail the step naming the difference, or drop and recreate the table in the same snapshot." },
                            "on_descriptor_change": { "type": "string", "enum": ["report", "fail"], "default": "report", "description": "What a difference between the table's descriptor and the one the lake holds does, ignoring the package's created, the resource's bytes and hash and each field's x-finetype-confidence. report: print each changed value by JSON Pointer, old and new, and list them in the step's report under the table's descriptor_changes. fail: report them too, but refuse the publish, writing nothing, when a field's x-finetype-label changed and the new field is not marked \"x-finetype-nominated\": true, or when a constraint the held descriptor's field lists under x-curated-constraints (a value a person set in the overrides, as datapackage_describe marks it) is not listed by the new field, whatever its value; publish once with report to remove one on purpose. A table the lake does not hold yet reports nothing." }
                        },
                        "required": ["table", "from", "descriptor"]
                    }
                },
                "files": {
                    "type": "array",
                    "description": "Extra files uploaded as they are, once the catalogue holds the snapshot.",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "from": { "type": "string", "description": "A file, or a directory ending in `/`, relative to the protocol directory." },
                            "to": { "type": "string", "description": "The key, or for a directory a key prefix ending in `/`." }
                        },
                        "required": ["from", "to"]
                    }
                },
                "runs": { "type": "string", "default": "runs/", "pattern": "^[^/:][^:]*/$", "description": "The key prefix, ending in `/`, the run log is uploaded under as `<runs><run_id>.json`; the snapshot's commit metadata names it under `public_base`. Relative, without `..`. A lake under a prefix keeps its records there, e.g. `lake-test/runs/`." },
                "credential": {
                    "type": "object",
                    "additionalProperties": false,
                    "description": "The write credential, its values read from the environment: process environment, explicit --secrets-stdin/--secrets-file, then the manifest's dotenv files. With any variable unset the step publishes into `local_catalog` and succeeds, unless the run is `arc run --publish`.",
                    "properties": {
                        "type": { "type": "string", "enum": ["r2", "s3"], "description": "`r2` for Cloudflare R2, `s3` for another S3-compatible store." },
                        "bucket": { "type": "string", "description": "The bucket the lake lives in." },
                        "env": {
                            "type": "object",
                            "additionalProperties": false,
                            "description": "Each secret parameter's environment variable. The manifest names variables and never holds a value.",
                            "properties": {
                                "key_id": { "type": "string", "description": "The variable holding the access key id." },
                                "secret": { "type": "string", "description": "The variable holding the secret access key." },
                                "account_id": { "type": "string", "x-required-for": "r2", "description": "`r2` only, and required for it: the variable holding the Cloudflare account id." },
                                "endpoint": { "type": "string", "x-required-for": "s3", "description": "`s3` only, and required for it: the variable holding the endpoint's URL." },
                                "region": { "type": "string", "x-required-for": "s3", "description": "`s3` only, and required for it: the variable holding the region." }
                            },
                            "required": ["key_id", "secret"]
                        }
                    },
                    "required": ["type", "bucket", "env"]
                }
            }),
            &[
                "public_base",
                "catalog",
                "data_path",
                "local_catalog",
                "tables",
                "credential",
            ],
        ),
        "run_protocol" => object(
            json!({
                "protocol": {
                    "type": "string",
                    "pattern": "^(\\.\\.?/\\S.*|[a-z][a-z0-9_]*/[a-z][a-z0-9_]*(@.+)?)$",
                    "description": "Child Protocol reference: a relative path (`./sub/` or `../other/`) or a registry identifier (`namespace/name` or `namespace/name@revision`)."
                },
                "params": {
                    "type": "object",
                    "additionalProperties": { "type": "string" },
                    "description": "Parameters passed to the child Protocol via `--param=key=value`. Each key must be declared in the child's `params:` block."
                },
                "inputs": {
                    "type": "object",
                    "additionalProperties": { "type": "string" },
                    "description": "Mapping from child `inputs:` slot names to relative paths in the parent workspace (with trailing `/` for directory slots)."
                },
                "outputs": {
                    "type": "object",
                    "additionalProperties": { "type": "string" },
                    "description": "Mapping from child `outputs:` paths to destination relative paths in the parent workspace (with trailing `/` for directories). Omitted, the step runs every time."
                },
                "secrets": {
                    "type": "array",
                    "items": { "type": "string", "pattern": "^[A-Za-z_][A-Za-z0-9_]*$" },
                    "description": "Secret names resolved from the parent's environment, forwarded secrets, or `dotenv:` files and delivered to the child over `--secrets-stdin` (never as child process environment variables). Values are available only to child steps, connections, or preludes that declare or request those secrets, and are scrubbed from the child's run records. Names starting with `ARC_` or reserved runtime variables are refused, and missing or empty values fail before spawning."
                },
                "allow_publish": {
                    "type": "boolean",
                    "default": false,
                    "description": "Allow publish steps inside the child Protocol when the parent runs with `--publish`. When false, the child runs with `--no-publish`. Setting true makes the step run every time."
                }
            }),
            &["protocol"],
        ),
        "convert_charset" => object(
            json!({
                "input": {
                    "type": "string",
                    "description": "Source table or view in the pipeline database (`table` or `schema.table`)."
                },
                "output": {
                    "type": "string",
                    "description": "Destination table created or replaced in the pipeline database (`table` or `schema.table`; must name a different table from `input`)."
                },
                "column": {
                    "type": "string",
                    "description": "Column of `input` to transcode."
                },
                "as": {
                    "type": "string",
                    "description": "Optional output column name. Omitted, replaces `column` in place."
                },
                "from": {
                    "type": "string",
                    "enum": convert_charset::CANONICAL_CHARSETS,
                    "default": "utf-8",
                    "description": "Source character set (canonical lowercase WHATWG Encoding Standard name, e.g. `utf-8`, `windows-1252`, `shift_jis`, `utf-16le`). Non-UTF-8 inputs must be `BLOB`; `utf-8` accepts `VARCHAR` or `BLOB`."
                },
                "to": {
                    "type": "string",
                    "enum": convert_charset::CANONICAL_CHARSETS,
                    "default": "utf-8",
                    "description": "Target character set (canonical lowercase WHATWG Encoding Standard name). `utf-8` writes `VARCHAR`; any other character set writes `BLOB`."
                },
                "on_error": {
                    "type": "string",
                    "enum": ["replace", "fail"],
                    "default": "replace",
                    "description": "How to handle malformed input bytes or characters unrepresentable in `to`: `replace` substitutes U+FFFD on decode and `?` on encode; `fail` aborts the step naming the first failing row."
                }
            }),
            &["input", "output", "column"],
        ),
        "encrypt_column" => object(
            json!({
                "input": {
                    "type": "string",
                    "description": "Source table or view in the pipeline database (`table` or `schema.table`)."
                },
                "output": {
                    "type": "string",
                    "description": "Destination table created or replaced in the pipeline database (`table` or `schema.table`; must name a different table from `input`)."
                },
                "column": {
                    "type": "string",
                    "description": "Column of `input` to encrypt or decrypt."
                },
                "as": {
                    "type": "string",
                    "description": "Optional output column name. Omitted, replaces `column` in place."
                },
                "key_env": {
                    "type": "string",
                    "pattern": "^[A-Za-z_][A-Za-z0-9_]*$",
                    "description": "Logical environment-variable name supplying the encryption key through local secrets management (at least 16 bytes; never stored in `arcform.yaml`)."
                },
                "mode": {
                    "type": "string",
                    "enum": ["encrypt", "decrypt"],
                    "default": "encrypt",
                    "description": "Whether to encrypt plaintext values or decrypt ciphertext values using deterministic AES-256-SIV."
                },
                "encoding": {
                    "type": "string",
                    "enum": ["base64", "hex", "blob"],
                    "default": "base64",
                    "description": "Ciphertext representation: `base64` (`VARCHAR`), `hex` (lowercase `VARCHAR`), or `blob` (raw `BLOB` bytes)."
                },
                "plaintext_type": {
                    "type": "string",
                    "enum": ["varchar", "blob"],
                    "default": "varchar",
                    "description": "Output column type when `mode` is `decrypt`: `varchar` (validates UTF-8) or `blob` (raw bytes). Ignored when `mode` is `encrypt`, which reads either `VARCHAR` or `BLOB`."
                }
            }),
            &["input", "output", "column", "key_env"],
        ),
        "standardise_contact" => object(
            json!({
                "input": {
                    "type": "string",
                    "description": "Source table or view in the pipeline database (`table` or `schema.table`)."
                },
                "output": {
                    "type": "string",
                    "description": "Destination table created or replaced in the pipeline database (`table` or `schema.table`; must name a different table from `input`)."
                },
                "name_column": {
                    "type": "string",
                    "description": "Column of `input` holding people's names. Give this, `phone_column` or both."
                },
                "phone_column": {
                    "type": "string",
                    "description": "Column of `input` holding phone numbers. Give this, `name_column` or both."
                },
                "phone_region": {
                    "type": "string",
                    "enum": standardise_contact::PHONE_REGIONS,
                    "description": "Country a phone number written without `+` and a country code is read in, as a two-letter ISO 3166-1 code such as `AU`. Omitted, only numbers in international form can be read, and any other is marked not valid."
                },
                "name_prefix": {
                    "type": "string",
                    "default": "name_",
                    "description": "Text put before the name columns `title`, `given`, `middle`, `family`, `suffix` and `full`. A name already in `input` is refused."
                },
                "phone_prefix": {
                    "type": "string",
                    "default": "phone_",
                    "description": "Text put before the phone columns `e164`, `national`, `extension`, `region` and `valid`. A name already in `input` is refused."
                }
            }),
            &["input", "output"],
        ),
        "parse_international_address" => object(
            json!({
                "input": {
                    "type": "string",
                    "description": "Source table or view in the pipeline database (`table` or `schema.table`)."
                },
                "output": {
                    "type": "string",
                    "description": "Destination table created or replaced in the pipeline database (`table` or `schema.table`; must name a different table from `input`)."
                },
                "column": {
                    "type": "string",
                    "description": "Column of `input` holding addresses, each written on one line."
                },
                "prefix": {
                    "type": "string",
                    "default": "address_",
                    "description": "Text put before each new column's name: `house`, `category`, `near`, `house_number`, `road`, `unit`, `level`, `staircase`, `entrance`, `po_box`, `postcode`, `suburb`, `city_district`, `city`, `island`, `state_district`, `state`, `country_region`, `country` and `world_region`. A name already in `input` is refused."
                }
            }),
            &["input", "output", "column"],
        ),
        "reconcile" => object(
            json!({
                "input": {
                    "type": "string",
                    "description": "Source table or view in the pipeline database (`table` or `schema.table`)."
                },
                "output": {
                    "type": "string",
                    "description": "Destination table created or replaced in the pipeline database (`table` or `schema.table`; must name a different table from `input`)."
                },
                "column": {
                    "type": "string",
                    "description": "Column of `input` whose values are matched. Each distinct value is sent to `service` once, with the spaces around it removed."
                },
                "service": {
                    "type": "string",
                    "pattern": "^https?://",
                    "description": "Address of a service that answers the reconciliation API, such as `https://wikidata-reconciliation.wmcloud.org/en/api`. It receives the column's values. A redirect is refused, not followed."
                },
                "threshold": {
                    "type": "number",
                    "description": "Lowest score at which the best candidate counts as `matched`. Each service sets its own scale, often 0 to 100, so this has no default."
                },
                "candidates": {
                    "type": "string",
                    "description": "Optional table (`table` or `schema.table`) every candidate is written to: `value`, `rank`, `id`, `name`, `description`, `types`, `score` and `service_match`."
                },
                "type": {
                    "type": "string",
                    "description": "Optional id of the entity type to limit candidates to, as the service names it (`Q43229` is an organisation in Wikidata)."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "default": 5,
                    "description": "Most candidates asked for each value."
                },
                "batch_size": {
                    "type": "integer",
                    "minimum": 1,
                    "default": 10,
                    "description": "Values sent in one request. Lower it for a service that refuses large batches."
                },
                "prefix": {
                    "type": "string",
                    "default": "match_",
                    "description": "Text put before the columns `status`, `id`, `name` and `score`. A name already in `input` is refused."
                },
                "headers": str_headers,
                "headers_env": header_env_secrets_reconcile
            }),
            &["input", "output", "column", "service", "threshold"],
        ),
        _ => return None,
    };
    // Name the schema after the operator so an authoring form can title it.
    let mut schema = schema;
    if let Some(map) = schema.as_object_mut() {
        map.insert("title".to_string(), json!(op_name));
    }
    Some(schema)
}

use serde_json::Value as Json;

/// Check `with` against the JSON Schema [`with_schema`] gives `op_name`, and say
/// each way it falls short, or `None` for a name not in the catalog.
///
/// This is not a general JSON Schema validator. It reads the keywords the
/// operator schemas use and no others: `type` (`object`, `array`, `string`,
/// `integer`, `number`), `enum`, `properties`, `required`, `additionalProperties`
/// (`false` or a schema), `items`, `minItems`, `minProperties`, `minimum`,
/// `exclusiveMaximum` and `pattern`. A keyword it does not read (`default`,
/// `description`, `x-at-most`) is not checked here; the operator's own typed
/// parse at load stays the gate for those, as the schema's own doc says.
/// `every_keyword_a_with_schema_uses_is_one_the_check_reads` fails when a schema
/// gains a keyword this does not read.
///
/// Each fault names where it is, `with` for the block itself and `with.key` or
/// `with.key[2]` below it. An empty list means the schema admits the block.
#[cfg(test)]
pub(crate) fn check_with(op_name: &str, with: &Json) -> Option<Vec<String>> {
    check_with_faults(op_name, with).map(|faults| faults.into_iter().map(|f| f.message).collect())
}

/// Structural JSON Schema check returning structured [`crate::protocol_reading::WithFault`]
/// items carrying each fault's field path alongside its message.
pub(crate) fn check_with_faults(
    op_name: &str,
    with: &Json,
) -> Option<Vec<crate::protocol_reading::WithFault>> {
    let schema = with_schema(op_name)?;
    let mut faults = Vec::new();
    check_against(&schema, with, "with", &mut faults);
    Some(faults)
}

/// Two-stage in-memory validation for an operator step's `with:` block:
///
/// 1. Resolve `op_ref` (`name` or `name@<semver-req>`) against the catalog, returning
///    `Err` for unknown operators or invalid/unsatisfied version constraints.
/// 2. Run [`check_with_faults`] to collect all structural JSON Schema faults at once.
/// 3. When structurally valid, convert `with` to YAML and call `op.assets(&yaml)` to
///    run the operator's real `Config::parse`/`validate()` with zero disk I/O and
///    return resolved typed assets on success.
pub(crate) fn check_with_full(
    op_ref: &str,
    with: &Json,
) -> Result<crate::protocol_reading::CheckWithResult> {
    use crate::protocol_reading::{
        CheckWithResult, OperatorStepAsset, OperatorStepAssets, WithFault,
    };

    let op = resolve(op_ref)?;
    let faults = check_with_faults(op.name(), with).unwrap_or_default();
    if !faults.is_empty() {
        return Ok(CheckWithResult {
            valid: false,
            faults,
            assets: None,
        });
    }

    let yaml = match serde_yaml::to_value(with) {
        Ok(yaml) => yaml,
        Err(err) => {
            return Ok(CheckWithResult {
                valid: false,
                faults: vec![WithFault {
                    path: None,
                    message: format!("cannot convert `with:` to YAML: {err}"),
                }],
                assets: None,
            });
        }
    };

    match op.assets(&yaml) {
        Ok(op_assets) => {
            let kind_of = |name: &str| -> String {
                let kind = op_assets
                    .kinds
                    .get(name)
                    .copied()
                    .unwrap_or_else(|| crate::asset_kind::default_kind_for_declared_name(name));
                kind.as_str().to_string()
            };
            let reads = op_assets
                .reads
                .iter()
                .map(|name| OperatorStepAsset {
                    name: name.clone(),
                    kind: kind_of(name),
                })
                .collect();
            let produces = op_assets
                .produces
                .iter()
                .map(|name| OperatorStepAsset {
                    name: name.clone(),
                    kind: kind_of(name),
                })
                .collect();
            Ok(CheckWithResult {
                valid: true,
                faults: Vec::new(),
                assets: Some(OperatorStepAssets { reads, produces }),
            })
        }
        Err(err) => {
            let message = match err {
                Error::ManifestValidation(msg) => msg,
                other => other.to_string(),
            };
            Ok(CheckWithResult {
                valid: false,
                faults: vec![WithFault {
                    path: None,
                    message,
                }],
                assets: None,
            })
        }
    }
}

/// The keywords [`check_against`] reads, and the ones a schema carries that
/// say nothing about the value's shape.
#[cfg(test)]
const READ_KEYWORDS: &[&str] = &[
    "type",
    "enum",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "minItems",
    "minProperties",
    "minimum",
    "exclusiveMaximum",
    "pattern",
    "oneOf",
];
#[cfg(test)]
const IGNORED_KEYWORDS: &[&str] = &[
    "$schema",
    "title",
    "description",
    "default",
    "x-at-most",
    "x-at-most-one-of",
    "x-ends",
    "x-kind",
    "x-required-for",
];

fn check_against(
    schema: &Json,
    value: &Json,
    at: &str,
    faults: &mut Vec<crate::protocol_reading::WithFault>,
) {
    let push_fault =
        |faults: &mut Vec<crate::protocol_reading::WithFault>, path: String, message: String| {
            faults.push(crate::protocol_reading::WithFault {
                path: Some(path),
                message,
            });
        };
    let kind = |v: &Json| match v {
        Json::Null => "null",
        Json::Bool(_) => "a boolean",
        Json::Number(n) if n.is_i64() || n.is_u64() => "an integer",
        Json::Number(_) => "a number",
        Json::String(_) => "a string",
        Json::Array(_) => "an array",
        Json::Object(_) => "an object",
    };
    if let Some(ty) = schema.get("type").and_then(Json::as_str) {
        let fits = match ty {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "integer" => value.is_i64() || value.is_u64(),
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            _ => true,
        };
        if !fits {
            let article = match ty {
                "object" | "array" | "integer" => "an",
                _ => "a",
            };
            push_fault(
                faults,
                at.to_string(),
                format!("`{at}` must be {article} {ty}, not {}", kind(value)),
            );
            return;
        }
    }
    if let Some(allowed) = schema.get("enum").and_then(Json::as_array)
        && !allowed.contains(value)
    {
        let held: Vec<String> = allowed.iter().map(Json::to_string).collect();
        push_fault(
            faults,
            at.to_string(),
            format!("`{at}` is {value}, which is not one of {}", held.join(", ")),
        );
    }
    if let Some(number) = value.as_f64() {
        if let Some(least) = schema.get("minimum").and_then(Json::as_f64)
            && number < least
        {
            push_fault(
                faults,
                at.to_string(),
                format!("`{at}` is {value}, below the least, {least}"),
            );
        }
        if let Some(bound) = schema.get("exclusiveMaximum").and_then(Json::as_f64)
            && number >= bound
        {
            push_fault(
                faults,
                at.to_string(),
                format!("`{at}` is {value}, which must be below {bound}"),
            );
        }
    }
    if let (Some(text), Some(pattern)) =
        (value.as_str(), schema.get("pattern").and_then(Json::as_str))
        && regex::Regex::new(pattern).is_ok_and(|re| !re.is_match(text))
    {
        push_fault(
            faults,
            at.to_string(),
            format!("`{at}` is {value}, which does not match {pattern}"),
        );
    }
    if let Some(items) = value.as_array() {
        if let Some(least) = schema.get("minItems").and_then(Json::as_u64)
            && (items.len() as u64) < least
        {
            push_fault(
                faults,
                at.to_string(),
                format!(
                    "`{at}` has {} item(s), and needs at least {least}",
                    items.len()
                ),
            );
        }
        if let Some(item_schema) = schema.get("items") {
            for (i, item) in items.iter().enumerate() {
                check_against(item_schema, item, &format!("{at}[{i}]"), faults);
            }
        }
    }
    if let Some(map) = value.as_object() {
        if let Some(least) = schema.get("minProperties").and_then(Json::as_u64)
            && (map.len() as u64) < least
        {
            push_fault(
                faults,
                at.to_string(),
                format!(
                    "`{at}` has {} key(s), and needs at least {least}",
                    map.len()
                ),
            );
        }
        if let Some(required) = schema.get("required").and_then(Json::as_array) {
            for key in required.iter().filter_map(Json::as_str) {
                if !map.contains_key(key) {
                    push_fault(
                        faults,
                        format!("{at}.{key}"),
                        format!("`{at}` is missing the required field `{key}`"),
                    );
                }
            }
        }
        let properties = schema.get("properties").and_then(Json::as_object);
        for (key, member) in map {
            let here = format!("{at}.{key}");
            match properties.and_then(|p| p.get(key)) {
                Some(property) => check_against(property, member, &here, faults),
                None => match schema.get("additionalProperties") {
                    Some(Json::Bool(false)) => {
                        push_fault(
                            faults,
                            here.clone(),
                            format!("`{here}` is not a field this takes"),
                        );
                    }
                    Some(extra @ Json::Object(_)) => check_against(extra, member, &here, faults),
                    _ => {}
                },
            }
        }
    }
    if let Some(branches) = schema.get("oneOf").and_then(Json::as_array) {
        // When the value is an object carrying a `type` discriminator that matches a single
        // branch's `properties.type.enum`, validate directly against that branch for clear
        // field-level faults; otherwise require exactly one branch to accept it.
        let matched_branch = value
            .as_object()
            .and_then(|m| m.get("type"))
            .and_then(|ty| {
                let hits: Vec<&Json> = branches
                    .iter()
                    .filter(|b| {
                        b["properties"]["type"]["enum"]
                            .as_array()
                            .is_some_and(|e| e.contains(ty))
                    })
                    .collect();
                (hits.len() == 1).then(|| hits[0])
            });
        if let Some(branch) = matched_branch {
            check_against(branch, value, at, faults);
        } else {
            let valid_count = branches
                .iter()
                .filter(|b| {
                    let mut sub = Vec::new();
                    check_against(b, value, at, &mut sub);
                    sub.is_empty()
                })
                .count();
            if valid_count != 1 {
                push_fault(
                    faults,
                    at.to_string(),
                    format!("`{at}` does not match any supported variant"),
                );
            }
        }
    }
}

/// One `with:` key an operator's step reads or writes through: the key, what kind of
/// thing its value names, the key of the read a column belongs to, and one sentence.
/// Whether it is a list, whether it is required and a list's fewest values are read
/// from the key's entry in [`with_schema`], so they are stated once.
struct RoleKey {
    key: &'static str,
    kind: &'static str,
    of: Option<&'static str>,
    description: &'static str,
}

/// A project an operator stands on: a stable `id` a page can bind a mark to, the
/// project's name and address, and one sentence on what the operator uses it for.
pub(crate) struct Wraps {
    pub(crate) id: &'static str,
    pub(crate) name: &'static str,
    pub(crate) url: &'static str,
    pub(crate) use_: &'static str,
}

/// What an operator's description says beyond its `with:` schema: one sentence
/// saying what it does, the projects it stands on (none when arc does the work
/// itself), an example step as manifest YAML, and the keys its step reads and
/// writes through.
struct Described {
    name: &'static str,
    stage: crate::words::Stage,
    explorer_facing: bool,
    summary: &'static str,
    wraps: &'static [Wraps],
    example: &'static str,
    reads: &'static [RoleKey],
    writes: &'static [RoleKey],
    /// `with:` keys (or dotted paths such as `source.client.base_url`) that name
    /// remote web origins (URLs) the operator fetches from. Empty for operators
    /// that do not fetch from a remote address.
    sources: &'static [&'static str],
}

/// A role whose value names an asset of `kind`, the way the operator's `assets()`
/// records it.
const fn role(key: &'static str, kind: &'static str, description: &'static str) -> RoleKey {
    RoleKey {
        key,
        kind,
        of: None,
        description,
    }
}

/// A role whose value names a column, or a list of columns, of the read `of`.
const fn column_of(key: &'static str, of: &'static str, description: &'static str) -> RoleKey {
    RoleKey {
        key,
        kind: "column",
        of: Some(of),
        description,
    }
}

/// The summary and the roles of each operator in the catalog. A role is a `with:` key its `assets()` records a read or a
/// produced asset from, with that asset's kind, or a key naming columns of one; a
/// path the step uses that `assets()` does not record stays in `parameters`:
/// `finetype_validate`'s `extension`, `uv`'s `script` and `ducklake_publish`'s
/// `catalog`. `archive_extract` records `dest` as the directory when `members` is
/// empty and as each file under it when `members` names them, so `dest` is one
/// `directory` role. `uv` takes each name's kind from how it is written, so its roles
/// are `any`.
const DESCRIBED: &[Described] = &[
    Described {
        name: "parquet_export",
        stage: crate::words::Stage::Publish,
        explorer_facing: true,
        summary: "Writes a table of the pipeline's database to a Parquet file.",
        wraps: &[Wraps {
            id: "duckdb",
            name: "DuckDB",
            url: "https://duckdb.org",
            use_: "Its `COPY … TO … (FORMAT parquet)` statement writes the file, with the codec, row-group size, order and footer metadata the step sets.",
        }],
        example: r#"- name: export
  op: parquet_export@1
  with:
    input: brewery_trend
    dest: build/brewery_trend.parquet
    order_by: year, state
"#,
        reads: &[
            role(
                "input",
                "table",
                "The table or view in the pipeline's database to export.",
            ),
            role(
                "descriptor",
                "file",
                "The Data Package descriptor written into the file's footer.",
            ),
            role(
                "carry_created_from",
                "file",
                "A descriptor of the copy published before, whose `created` is kept when the file is unchanged.",
            ),
        ],
        writes: &[
            role(
                "dest",
                "file",
                "The Parquet file written, relative to the protocol directory.",
            ),
            role(
                "descriptor_out",
                "file",
                "The finished descriptor, with the file's measured `bytes` and `hash`.",
            ),
        ],
        sources: &[],
    },
    Described {
        name: "http_fetch",
        stage: crate::words::Stage::Connect,
        explorer_facing: true,
        summary: "Downloads the file at one HTTP or HTTPS address.",
        wraps: &[Wraps {
            id: "ureq",
            name: "ureq",
            url: "https://github.com/algesten/ureq",
            use_: "The HTTP client that makes the request; arc writes the body atomically and, with `sha256` set, checks it against the pin.",
        }],
        example: r#"- name: fetch_tickers
  op: http_fetch@1
  with:
    url: https://openlake.meridian.online/sec/company_tickers_exchange.parquet
    out: raw/company_tickers_exchange.parquet
"#,
        reads: &[],
        writes: &[role(
            "out",
            "file",
            "The file the download is written to, relative to the protocol directory.",
        )],
        sources: &["url"],
    },
    Described {
        name: "opendal_fetch",
        stage: crate::words::Stage::Connect,
        explorer_facing: true,
        summary: "Copies one object from a storage backend, such as S3 or HTTPS, to a file.",
        wraps: &[Wraps {
            id: "opendal",
            name: "Apache OpenDAL",
            url: "https://opendal.apache.org",
            use_: "Reads the object through the storage service its address names, such as S3 or HTTP.",
        }],
        example: r#"- name: fetch_breweries
  op: opendal_fetch@1
  with:
    from: s3://example-bucket/raw/breweries.csv
    to: raw/breweries.csv
"#,
        reads: &[],
        writes: &[role(
            "to",
            "file",
            "The file the object is written to, relative to the protocol directory.",
        )],
        sources: &["from"],
    },
    Described {
        name: "html_link_discover",
        stage: crate::words::Stage::Connect,
        explorer_facing: false,
        summary: "Fetches an index page and lists the links on it that match a pattern, one address per line.",
        wraps: &[
            Wraps {
                id: "ureq",
                name: "ureq",
                url: "https://github.com/algesten/ureq",
                use_: "The HTTP client that fetches the index page.",
            },
            Wraps {
                id: "regex",
                name: "regex",
                url: "https://github.com/rust-lang/regex",
                use_: "Tests each link on the page against `pattern`.",
            },
        ],
        example: r#"- name: discover
  op: html_link_discover@1
  with:
    url: https://example.org/downloads/
    pattern: '\.zip$'
    out: build/zip_urls.txt
"#,
        reads: &[],
        writes: &[role(
            "out",
            "file",
            "The file the matching addresses are written to, one per line.",
        )],
        sources: &["url"],
    },
    Described {
        name: "archive_extract",
        stage: crate::words::Stage::Connect,
        explorer_facing: true,
        summary: "Extracts members of a zip archive into a directory.",
        wraps: &[Wraps {
            id: "zip",
            name: "zip",
            url: "https://github.com/zip-rs/zip2",
            use_: "Reads the zip archive and inflates the members the step names or matches.",
        }],
        example: r#"- name: unzip
  op: archive_extract@1
  with:
    archive: raw/breweries.zip
    pattern: '\.csv$'
    dest: raw/breweries/
"#,
        reads: &[role(
            "archive",
            "file",
            "The zip archive to extract, relative to the protocol directory.",
        )],
        writes: &[
            role(
                "dest",
                "directory",
                "The directory the members are extracted into, recorded as each file under it when `members` names them.",
            ),
            role(
                "dates",
                "file",
                "Optional JSON file recording each extracted member's zip-recorded date (local `YYYY-MM-DD`, no time zone) as `{\"member\", \"date\"}` rows for a `sql:` step to read.",
            ),
        ],
        sources: &[],
    },
    Described {
        name: "datapackage_describe",
        stage: crate::words::Stage::Publish,
        explorer_facing: true,
        summary: "Writes a Data Package descriptor for a Parquet file, its columns typed by FineType and overlaid with curated overrides.",
        wraps: &[Wraps {
            id: "finetype",
            name: "FineType",
            url: "https://github.com/meridian-online/finetype",
            use_: "Its `finetype profile` command types each column and writes the base descriptor that the overrides are laid onto.",
        }],
        example: r#"- name: describe
  op: datapackage_describe@1
  with:
    parquet: build/breweries.parquet
    overrides: datapackage.overrides.json
    out: datapackage.json
"#,
        reads: &[
            role(
                "parquet",
                "file",
                "The Parquet file whose columns FineType types.",
            ),
            role(
                "overrides",
                "file",
                "The curated descriptor sidecar, in JSON, overlaid onto FineType's descriptor.",
            ),
            role(
                "nominations",
                "file",
                "The declared column types FineType takes as given instead of inferring them.",
            ),
            role(
                "references.parquet",
                "file",
                "The Parquet file holding a resource the descriptor's foreign keys reference.",
            ),
        ],
        writes: &[role(
            "out",
            "file",
            "The Data Package descriptor written, in JSON.",
        )],
        sources: &[],
    },
    Described {
        name: "finetype_validate",
        stage: crate::words::Stage::Shape,
        explorer_facing: true,
        summary: "Checks a Parquet file against a JSON Schema contract with FineType, failing the step on any rejected row.",
        wraps: &[
            Wraps {
                id: "finetype",
                name: "FineType",
                url: "https://github.com/meridian-online/finetype",
                use_: "Its DuckDB extension's `finetype_validate_text` verifies check digits, non-RE2 patterns and combinators; arc evaluates types, numeric bounds, enums, lengths and RE2 patterns directly in DuckDB SQL.",
            },
            Wraps {
                id: "duckdb",
                name: "DuckDB",
                url: "https://duckdb.org",
                use_: "Runs the extension in-process, so no `finetype` or `duckdb` command is needed.",
            },
        ],
        example: r#"- name: validate
  op: finetype_validate@1
  with:
    parquet: build/breweries.parquet
    schema: schema.finetype.json
"#,
        reads: &[
            role("parquet", "file", "The Parquet file to check."),
            role(
                "schema",
                "file",
                "The JSON Schema contract the file is checked against.",
            ),
        ],
        writes: &[],
        sources: &[],
    },
    Described {
        name: "frictionless_validate",
        stage: crate::words::Stage::Shape,
        explorer_facing: true,
        summary: "Checks a Data Package descriptor with the Frictionless reference implementation, failing the step on any unaccounted refusal or mismatched rejections list.",
        wraps: &[Wraps {
            id: "frictionless",
            name: "Frictionless",
            url: "https://framework.frictionlessdata.io/",
            use_: "Loads the descriptor through the Frictionless reference implementation in Python, pinning expected rejections to the installed Frictionless version.",
        }],
        example: r#"- name: validate_descriptor
  op: frictionless_validate@1
  with:
    descriptor: datapackage.json
"#,
        reads: &[
            role(
                "descriptor",
                "file",
                "The Data Package descriptor JSON file to validate, relative to the protocol directory.",
            ),
            role(
                "rejections",
                "file",
                "Optional JSON file listing expected Frictionless rejections pinned to `frictionless_version`.",
            ),
        ],
        writes: &[],
        sources: &[],
    },
    Described {
        name: "splink",
        stage: crate::words::Stage::Model,
        explorer_facing: true,
        summary: "Scores record pairs with a Splink model you supply and writes the predictions to a Parquet file.",
        wraps: &[
            Wraps {
                id: "splink",
                name: "Splink",
                url: "https://moj-analytical-services.github.io/splink/",
                use_: "Scores each blocked pair with the model's Fellegi-Sunter weights, which the step takes as given and never trains.",
            },
            Wraps {
                id: "duckdb",
                name: "DuckDB",
                url: "https://duckdb.org",
                use_: "The backend Splink runs its comparisons on.",
            },
        ],
        example: r#"- name: match
  op: splink@1
  with:
    inputs:
      - role: left
        path: build/left.parquet
      - role: right
        path: build/right.parquet
    model: models/match.json
    threshold_match_probability: 0.9
    out: build/matches.parquet
"#,
        reads: &[
            role(
                "inputs.path",
                "file",
                "A Parquet file the model scores, one per entry of `inputs`.",
            ),
            role(
                "model",
                "file",
                "The Splink settings file, as Splink's own JSON.",
            ),
        ],
        writes: &[role(
            "out",
            "file",
            "The Parquet file Splink's predictions are written to.",
        )],
        sources: &[],
    },
    Described {
        name: "ydf",
        stage: crate::words::Stage::Model,
        explorer_facing: true,
        summary: "Trains a decision forest with YDF on a Parquet file and writes its predictions, and the model when asked.",
        wraps: &[
            Wraps {
                id: "ydf",
                name: "YDF (Yggdrasil Decision Forests)",
                url: "https://ydf.readthedocs.io",
                use_: "Trains the gradient boosted trees, random forest or CART model, applies it, and saves it in its own format.",
            },
            Wraps {
                id: "pyarrow",
                name: "Apache Arrow (pyarrow)",
                url: "https://arrow.apache.org/docs/python/",
                use_: "Reads the Parquet inputs and writes the predictions.",
            },
        ],
        example: r#"- name: predict_churn
  op: ydf@1
  with:
    train: build/customers_train.parquet
    label: churned
    features: [tenure_months, plan, monthly_spend]
    score: build/customers_current.parquet
    out: build/churn_predictions.parquet
    model: build/churn_model
"#,
        reads: &[
            role("train", "file", "The Parquet file the model is trained on."),
            column_of("label", "train", "The column the model learns to predict."),
            column_of("features", "train", "The columns the model learns from."),
            role(
                "score",
                "file",
                "The Parquet file the model is applied to; the training table when unset.",
            ),
        ],
        writes: &[
            role(
                "out",
                "file",
                "The Parquet file of predictions: the scored rows plus the prediction column.",
            ),
            role(
                "model",
                "directory",
                "The trained model, in YDF's own format.",
            ),
        ],
        sources: &[],
    },
    Described {
        name: "forecast",
        stage: crate::words::Stage::Model,
        explorer_facing: true,
        summary: "Forecasts the next periods of each time series in a Parquet file with statsforecast, with prediction intervals.",
        wraps: &[
            Wraps {
                id: "statsforecast",
                name: "statsforecast",
                url: "https://nixtlaverse.nixtla.io/statsforecast/",
                use_: "Fits the ARIMA, ETS, Theta and baseline models and gives their forecasts and intervals.",
            },
            Wraps {
                id: "pyarrow",
                name: "Apache Arrow (pyarrow)",
                url: "https://arrow.apache.org/docs/python/",
                use_: "Reads the Parquet input and writes the forecasts.",
            },
        ],
        example: r#"- name: forecast_sales
  op: forecast@1
  with:
    input: build/monthly_sales.parquet
    series: shop
    time: month
    value: sales
    horizon: 12
    out: build/sales_forecast.parquet
"#,
        reads: &[
            role("input", "file", "The Parquet file of known values."),
            column_of(
                "series",
                "input",
                "The column that says which series a row belongs to.",
            ),
            column_of("time", "input", "The column that orders a series."),
            column_of("value", "input", "The numeric column to forecast."),
        ],
        writes: &[role(
            "out",
            "file",
            "The Parquet file of forecasts: one row for each series and future period.",
        )],
        sources: &[],
    },
    Described {
        name: "recommend",
        stage: crate::words::Stage::Model,
        explorer_facing: true,
        summary: "Learns from users' ratings of items in a Parquet file with Surprise and writes the top items for each user, and predicted ratings when asked.",
        wraps: &[
            Wraps {
                id: "scikit-surprise",
                name: "Surprise",
                url: "https://surpriselib.com",
                use_: "Fits the matrix factorisation or nearest-neighbour model and predicts ratings.",
            },
            Wraps {
                id: "pyarrow",
                name: "Apache Arrow (pyarrow)",
                url: "https://arrow.apache.org/docs/python/",
                use_: "Reads the Parquet inputs and writes the recommendations.",
            },
        ],
        example: r#"- name: recommend_films
  op: recommend@1
  with:
    ratings: build/film_ratings.parquet
    user: viewer
    item: film
    rating: stars
    top_n: 5
    out: build/films_to_watch.parquet
"#,
        reads: &[
            role("ratings", "file", "The Parquet file of known ratings."),
            column_of("user", "ratings", "The column that names the user."),
            column_of("item", "ratings", "The column that names the item."),
            column_of(
                "rating",
                "ratings",
                "The numeric column holding the rating.",
            ),
            role(
                "pairs",
                "file",
                "The users and items to predict ratings for; every unrated pair when unset.",
            ),
        ],
        writes: &[
            role(
                "out",
                "file",
                "The Parquet file of the top items for each user.",
            ),
            role(
                "predictions",
                "file",
                "The Parquet file of predicted ratings.",
            ),
        ],
        sources: &[],
    },
    Described {
        name: "optimise",
        stage: crate::words::Stage::Model,
        explorer_facing: true,
        summary: "Solves a linear, mixed-integer or quadratic optimisation problem stated in Parquet files with HiGHS and writes the solution and the solver's status.",
        wraps: &[
            Wraps {
                id: "highs",
                name: "HiGHS",
                url: "https://highs.dev",
                use_: "Solves the problem and says whether it is optimal, infeasible or unbounded.",
            },
            Wraps {
                id: "pyarrow",
                name: "Apache Arrow (pyarrow)",
                url: "https://arrow.apache.org/docs/python/",
                use_: "Reads the Parquet inputs and writes the solution.",
            },
        ],
        example: r#"- name: plan_production
  op: optimise@1
  with:
    variables: build/products.parquet
    variable: product
    objective: profit_per_batch
    sense: maximise
    constraints: build/plants.parquet
    constraint: plant
    constraint_upper: hours_free
    coefficients: build/hours_per_batch.parquet
    coefficient: hours
    out: build/plan.parquet
    summary: build/plan_status.parquet
"#,
        reads: &[
            role(
                "variables",
                "file",
                "The Parquet file of variables to decide.",
            ),
            column_of("variable", "variables", "The column that names a variable."),
            column_of(
                "objective",
                "variables",
                "What one unit of each variable adds to the objective.",
            ),
            column_of("lower", "variables", "Each variable's least value."),
            column_of("upper", "variables", "Each variable's greatest value."),
            column_of("type", "variables", "Each variable's type."),
            role("constraints", "file", "The Parquet file of constraints."),
            column_of(
                "constraint",
                "constraints",
                "The column that names a constraint.",
            ),
            column_of(
                "constraint_lower",
                "constraints",
                "The least each constraint's sum may be.",
            ),
            column_of(
                "constraint_upper",
                "constraints",
                "The most each constraint's sum may be.",
            ),
            role(
                "coefficients",
                "file",
                "The Parquet file of each variable's coefficient in each constraint.",
            ),
            column_of(
                "coefficient",
                "coefficients",
                "The column holding the coefficient.",
            ),
            role(
                "quadratic",
                "file",
                "The Parquet file of the objective's quadratic terms.",
            ),
            column_of(
                "other_variable",
                "quadratic",
                "The column naming a quadratic term's second variable.",
            ),
        ],
        writes: &[
            role(
                "out",
                "file",
                "The Parquet file of each variable's value in the solution.",
            ),
            role(
                "summary",
                "file",
                "The Parquet file of one row with the solver's status and the objective.",
            ),
        ],
        sources: &[],
    },
    Described {
        name: "dlt",
        stage: crate::words::Stage::Connect,
        explorer_facing: true,
        summary: "Pages one resource of a REST API with dlt and writes its records to a sorted JSON Lines file.",
        wraps: &[Wraps {
            id: "dlt",
            name: "dlt",
            url: "https://dlthub.com",
            use_: "Pages a REST API from a `rest_api` source configuration and yields its records.",
        }],
        example: r#"- name: fetch_gleif_sec_registrations
  op: dlt@1
  with:
    source:                                  # dlt's rest_api configuration
      client:
        base_url: https://api.gleif.org/api/v1/
        headers:
          User-Agent: "Meridian Protocol (open-analytics; research@meridian.online)"
        paginator: { type: json_link, next_url_path: links.next }
      resources:
        - name: lei_records
          endpoint:
            path: lei-records
            data_selector: data
            params:
              "filter[entity.registeredAt]": RA000665
              "page[size]": 200
              "page[cursor]": "*"
    expect_total: { path: meta.pagination.total, tolerance: 200 }   # optional
    page_delay_seconds: 0.3                                          # optional, default 0
    out: build/gleif_ra_sec.jsonl
"#,
        reads: &[],
        writes: &[role(
            "out",
            "file",
            "The JSON Lines file the records are written to, relative to the protocol directory, replaced only by a fetch that succeeds in full.",
        )],
        sources: &["source.client.base_url"],
    },
    Described {
        name: "umap_project",
        stage: crate::words::Stage::Model,
        explorer_facing: true,
        summary: "Places each row of a Parquet file on a two-dimensional map with UMAP, from the numeric columns it names.",
        wraps: &[
            Wraps {
                id: "umap-learn",
                name: "umap-learn",
                url: "https://umap-learn.readthedocs.io",
                use_: "Fits the UMAP projection and places each row on the map, keeping the fit so appended rows land in the same layout.",
            },
            Wraps {
                id: "duckdb",
                name: "DuckDB",
                url: "https://duckdb.org",
                use_: "Reads the input Parquet and writes the output.",
            },
        ],
        example: r#"- name: project
  op: umap_project@1
  with:
    input: build/corpus_embedded.parquet
    columns: [embedding]
    out: build/corpus_mapped.parquet
    fit: build/corpus.umap
    metric: cosine
"#,
        reads: &[
            role(
                "input",
                "file",
                "The Parquet file holding the columns to project.",
            ),
            column_of(
                "columns",
                "input",
                "The numeric columns of `input` to reduce, in order.",
            ),
            role(
                "fit",
                "file",
                "The fit an earlier run kept, read back so the rows it holds keep their places.",
            ),
        ],
        writes: &[
            role(
                "out",
                "file",
                "The Parquet file written, every input column plus each row's place on the map.",
            ),
            role(
                "fit",
                "file",
                "The fit this run keeps, so a later run places appended rows into the same layout.",
            ),
        ],
        sources: &[],
    },
    Described {
        name: "text_embed",
        stage: crate::words::Stage::Model,
        explorer_facing: true,
        summary: "Writes a vector for the text in one column of a Parquet file, with a DuckDB embedding extension.",
        wraps: &[
            Wraps {
                id: "subtoken",
                name: "subtoken",
                url: "https://github.com/meridian-online/subtoken",
                use_: "The DuckDB embedding extension whose `subtoken_embed()` returns each vector; it carries the model's weights.",
            },
            Wraps {
                id: "duckdb",
                name: "DuckDB",
                url: "https://duckdb.org",
                use_: "Loads the extension and runs the one statement that embeds the column.",
            },
        ],
        example: r#"- name: embed
  op: text_embed@1
  with:
    input: build/corpus.parquet
    text_column: description
    extension: vendor/subtoken.duckdb_extension
    out: build/corpus_embedded.parquet
"#,
        reads: &[
            role("input", "file", "The Parquet file holding the corpus."),
            column_of(
                "text_column",
                "input",
                "The column of `input` whose text is embedded.",
            ),
            role(
                "extension",
                "file",
                "The loadable embedding extension, which holds the model's weights.",
            ),
            role(
                "model",
                "directory",
                "A model directory the extension is checked against, never read for weights.",
            ),
        ],
        writes: &[role(
            "out",
            "file",
            "The Parquet file written, every input column plus the vector column.",
        )],
        sources: &[],
    },
    Described {
        name: "uv",
        stage: crate::words::Stage::Shape,
        explorer_facing: true,
        summary: "Runs a Python script pinned by its digest with uv.",
        wraps: &[Wraps {
            id: "uv",
            name: "uv",
            url: "https://docs.astral.sh/uv/",
            use_: "Runs the script with the pinned requirements it is given, in an environment uv builds and caches.",
        }],
        example: r#"- name: summarise
  op: uv@1
  with:
    script: scripts/summarise.py
    sha256: 9f2c4e8b1a7d3f6e0c5b8a2d4f1e7c9b3a6d0f8e2c5b7a1d4f9e3c6b0a8d2f5e
    deps: ["polars==1.12.0"]
    reads: [build/breweries.parquet]
    produces: [build/summary.parquet]
"#,
        reads: &[role(
            "reads",
            "any",
            "What the script consumes, each name's kind read from how it is written.",
        )],
        writes: &[role(
            "produces",
            "any",
            "What the script writes, each name's kind read from how it is written.",
        )],
        sources: &[],
    },
    Described {
        name: "ducklake_publish",
        stage: crate::words::Stage::Publish,
        explorer_facing: true,
        summary: "Publishes a Parquet file as the rows of a table in a DuckLake catalog, as one snapshot.",
        wraps: &[
            Wraps {
                id: "ducklake",
                name: "DuckLake",
                url: "https://ducklake.select",
                use_: "Registers a copy of the file with `ducklake_add_data_files` and replaces the table's rows in one snapshot.",
            },
            Wraps {
                id: "duckdb",
                name: "DuckDB",
                url: "https://duckdb.org",
                use_: "Attaches the DuckLake catalog through its `ducklake` extension.",
            },
        ],
        example: r#"- name: publish
  op: ducklake_publish@1
  with:
    file: build/breweries.parquet
    catalog: lake.ducklake
    table: breweries
"#,
        reads: &[role(
            "file",
            "file",
            "The built Parquet file to publish, of which a byte-for-byte copy is registered.",
        )],
        writes: &[],
        sources: &[],
    },
    Described {
        name: "ducklake_write",
        stage: crate::words::Stage::Publish,
        explorer_facing: false,
        summary: "Publishes tables into a DuckLake catalogue on object storage, as one snapshot, upserting each on its key, and uploads the run log under `runs`, or publishes into a local lake when the write credential is not set.",
        wraps: &[
            Wraps {
                id: "ducklake",
                name: "DuckLake",
                url: "https://ducklake.select",
                use_: "Writes the tables' data files and records each publish as a snapshot readers can time-travel through, with a row-level change feed between snapshots.",
            },
            Wraps {
                id: "duckdb",
                name: "DuckDB",
                url: "https://duckdb.org",
                use_: "Runs the upsert, an `UPDATE`, `DELETE` and `INSERT` in one transaction, against the catalogue attached through its `ducklake` extension.",
            },
            Wraps {
                id: "cloudflare-r2",
                name: "Cloudflare R2",
                url: "https://developers.cloudflare.com/r2/",
                use_: "Holds the catalogue and its data; the catalogue is written conditionally on the version fetched, so two publishes never overwrite each other.",
            },
        ],
        example: r#"- name: publish
  op: ducklake_write@1
  with:
    public_base: https://openlake.meridian.online/
    catalog: catalog/open.ducklake
    data_path: lake/
    local_catalog: build/lake/open.ducklake
    tables:
      - table: bls.soc_2018
        from: build/soc_2018.parquet
        descriptor: soc_2018.datapackage.json
        readable_copy: bls/soc_2018.parquet
    credential:
      type: r2
      bucket: meridian-open
      env:
        key_id: R2_ACCESS_KEY_ID
        secret: R2_SECRET_ACCESS_KEY
        account_id: R2_ACCOUNT_ID
"#,
        reads: &[
            role(
                "tables.from",
                "file",
                "Each table's Parquet file, whose rows the table takes.",
            ),
            role(
                "tables.descriptor",
                "file",
                "Each table's Frictionless descriptor, written into the lake's `meta` schema.",
            ),
            role(
                "files.from",
                "any",
                "Each extra file, or a directory ending in `/`, uploaded as it is.",
            ),
        ],
        writes: &[],
        sources: &[],
    },
    Described {
        name: "lake_descriptor",
        stage: crate::words::Stage::Publish,
        explorer_facing: false,
        summary: "Writes a table's finished Data Package descriptor, or every table's, from a DuckLake catalogue, treating a table the lake does not hold as a first publish.",
        wraps: &[Wraps {
            id: "ducklake",
            name: "DuckLake",
            url: "https://ducklake.select",
            use_: "Attaches the catalogue read-only, over https or from a file, to read each table's stored descriptor from its `meta.descriptors` and each publish from its snapshots.",
        }],
        example: r#"- name: lake_descriptors
  op: lake_descriptor@1
  with:
    catalog: https://openlake.meridian.online/catalog/open.ducklake
    table: census.fips
    out: build/lake/fips.datapackage.json
    all: build/lake/descriptors.json
"#,
        reads: &[],
        writes: &[
            role(
                "out",
                "file",
                "The finished descriptor of `table`, with `created` from the snapshot that published its readable copy, `hash` from that publish's run log (or its snapshot's commit info, for a publish that failed after the snapshot landed) and `bytes` from the copy itself, left unwritten when the lake does not hold the table.",
            ),
            role(
                "all",
                "file",
                "Every table's finished descriptor, as one object keyed by table name.",
            ),
        ],
        sources: &["catalog"],
    },
    Described {
        name: "run_protocol",
        stage: crate::words::Stage::Shape,
        explorer_facing: true,
        summary: "Runs another Protocol in an isolated workspace and takes back its declared outputs and check outcomes.",
        wraps: &[],
        example: r#"- name: subflow
  op: run_protocol@1
  with:
    protocol: ./subflow
    params:
      year: "2026"
    inputs:
      raw_data: data/raw.csv
    outputs:
      build/clean.parquet: build/clean.parquet
"#,
        reads: &[role(
            "inputs",
            "any",
            "Parent workspace paths passed into the child Protocol's declared `inputs:` slots, each name's kind read from whether it ends with `/`.",
        )],
        writes: &[role(
            "outputs",
            "any",
            "Child declared `outputs:` paths handed back into the parent workspace, each destination's kind read from whether it ends with `/`.",
        )],
        sources: &[],
    },
    Described {
        name: "convert_charset",
        stage: crate::words::Stage::Shape,
        explorer_facing: true,
        summary: "Transcodes one column of a table between named character sets while keeping untouched columns intact.",
        wraps: &[
            Wraps {
                id: "encoding-rs",
                name: "encoding_rs",
                url: "https://github.com/hsivonen/encoding_rs",
                use_: "Decodes and encodes text across WHATWG Encoding Standard character sets; UTF-16 output is encoded with Rust's standard library.",
            },
            Wraps {
                id: "duckdb",
                name: "DuckDB",
                url: "https://duckdb.org",
                use_: "Reads the source table and writes the converted table inside a single transaction while keeping untouched columns intact.",
            },
        ],
        example: r#"- name: decode_notes
  op: convert_charset@1
  with:
    input: raw_records
    output: decoded_records
    column: raw_note
    as: note
    from: windows-1252
    to: utf-8
"#,
        reads: &[
            role(
                "input",
                "table",
                "The table or view in the pipeline's database holding the column to convert.",
            ),
            column_of("column", "input", "The column of `input` to transcode."),
        ],
        writes: &[role(
            "output",
            "table",
            "The table written in the pipeline's database with the transcoded column.",
        )],
        sources: &[],
    },
    Described {
        name: "encrypt_column",
        stage: crate::words::Stage::Shape,
        explorer_facing: true,
        summary: "Deterministically encrypts or decrypts one column of a table with AES-256-SIV using a key supplied through local secrets management.",
        wraps: &[
            Wraps {
                id: "aes-siv",
                name: "aes-siv",
                url: "https://github.com/RustCrypto/AEADs",
                use_: "Encrypts and decrypts each value deterministically with RFC 5297 AES-256-SIV authenticated encryption.",
            },
            Wraps {
                id: "duckdb",
                name: "DuckDB",
                url: "https://duckdb.org",
                use_: "Reads the source table and writes the encrypted or decrypted table inside a single transaction while keeping untouched columns intact.",
            },
        ],
        example: r#"- name: encrypt_emails
  op: encrypt_column@1
  with:
    input: customers
    output: customers_encrypted
    column: email
    as: email_enc
    key_env: PII_ENCRYPTION_KEY
    mode: encrypt
    encoding: base64
"#,
        reads: &[
            role(
                "input",
                "table",
                "The table or view in the pipeline's database holding the column to encrypt or decrypt.",
            ),
            column_of(
                "column",
                "input",
                "The column of `input` to encrypt or decrypt.",
            ),
        ],
        writes: &[role(
            "output",
            "table",
            "The table written in the pipeline's database with the encrypted or decrypted column.",
        )],
        sources: &[],
    },
    Described {
        name: "standardise_contact",
        stage: crate::words::Stage::Shape,
        explorer_facing: true,
        summary: "Splits people's names into their parts and writes phone numbers in one form, marking each number valid or not.",
        wraps: &[
            Wraps {
                id: "human-name",
                name: "human_name",
                url: "https://github.com/djudd/human-name",
                use_: "Splits a person's name into its parts, whatever its order and capitals.",
            },
            Wraps {
                id: "phonenumber",
                name: "phonenumber",
                url: "https://github.com/whisperfish/rust-phonenumber",
                use_: "Reads and writes phone numbers by each country's numbering plan, from libphonenumber's data.",
            },
            Wraps {
                id: "duckdb",
                name: "DuckDB",
                url: "https://duckdb.org",
                use_: "Reads the source table and writes it with the new columns inside a single transaction.",
            },
        ],
        example: r#"- name: tidy_contacts
  op: standardise_contact@1
  with:
    input: contacts
    output: contacts_tidy
    name_column: full_name
    phone_column: phone
    phone_region: AU
"#,
        reads: &[
            role(
                "input",
                "table",
                "The table or view in the pipeline's database holding names, phone numbers or both.",
            ),
            column_of(
                "name_column",
                "input",
                "The column of `input` holding people's names.",
            ),
            column_of(
                "phone_column",
                "input",
                "The column of `input` holding phone numbers.",
            ),
        ],
        writes: &[role(
            "output",
            "table",
            "The table written in the pipeline's database: every column of `input`, then the parts of each name and phone number.",
        )],
        sources: &[],
    },
    Described {
        name: "parse_international_address",
        stage: crate::words::Stage::Shape,
        explorer_facing: true,
        summary: "Splits addresses from any country into house number, road, city, postcode and other parts with libpostal.",
        wraps: &[
            Wraps {
                id: "libpostal",
                name: "libpostal",
                url: "https://github.com/openvenues/libpostal",
                use_: "Labels each part of an address with a model trained on OpenStreetMap and OpenAddresses data, downloaded once for the machine.",
            },
            Wraps {
                id: "duckdb",
                name: "DuckDB",
                url: "https://duckdb.org",
                use_: "Reads the source table and writes it with the new columns inside a single transaction.",
            },
        ],
        example: r#"- name: split_addresses
  op: parse_international_address@1
  with:
    input: suppliers
    output: suppliers_addressed
    column: address
"#,
        reads: &[
            role(
                "input",
                "table",
                "The table or view in the pipeline's database holding the addresses.",
            ),
            column_of(
                "column",
                "input",
                "The column of `input` holding addresses, each written on one line.",
            ),
        ],
        writes: &[role(
            "output",
            "table",
            "The table written in the pipeline's database: every column of `input`, then one column for each part of an address.",
        )],
        sources: &[],
    },
    Described {
        name: "reconcile",
        stage: crate::words::Stage::Model,
        explorer_facing: true,
        summary: "Matches a column's values to entities held by a reference service, keeping the best match, its score and whether it needs review.",
        wraps: &[
            Wraps {
                id: "reconciliation-api",
                name: "Reconciliation Service API",
                url: "https://www.w3.org/community/reports/reconciliation/CG-FINAL-specs-0.2-20230410/",
                use_: "The interface each batch of values is sent to, which OpenRefine, Wikidata and other services share.",
            },
            Wraps {
                id: "duckdb",
                name: "DuckDB",
                url: "https://duckdb.org",
                use_: "Reads the source table and writes it with the new columns inside a single transaction.",
            },
        ],
        example: r#"- name: match_banks
  op: reconcile@1
  with:
    input: banks
    output: banks_matched
    candidates: bank_candidates
    column: bank_name
    service: https://wikidata-reconciliation.wmcloud.org/en/api
    type: Q43229
    threshold: 90
"#,
        reads: &[
            role(
                "input",
                "table",
                "The table or view in the pipeline's database holding the values to match.",
            ),
            column_of(
                "column",
                "input",
                "The column of `input` whose values are matched.",
            ),
        ],
        writes: &[
            role(
                "output",
                "table",
                "The table written in the pipeline's database: every column of `input`, then the best match's id, name and score, and its status: `matched`, `review` or `none`.",
            ),
            role(
                "candidates",
                "table",
                "The table every candidate is written to, ranked within its value.",
            ),
        ],
        sources: &["service"],
    },
];

/// The summary and the roles of the operator called `op_name`, or `None` for a name
/// [`DESCRIBED`] does not hold.
fn described(op_name: &str) -> Option<&'static Described> {
    DESCRIBED.iter().find(|d| d.name == op_name)
}

/// The stage of the operator called `op_name`, or `None` when [`DESCRIBED`] does not hold it.
pub(crate) fn stage(op_name: &str) -> Option<crate::words::Stage> {
    described(op_name).map(|d| d.stage)
}

/// Whether the operator called `op_name` appears in the default explorer-facing catalogue
/// (`src/operations.json`, `arc operation list`, and `arc operation search`).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn explorer_facing(op_name: &str) -> bool {
    described(op_name).is_some_and(|d| d.explorer_facing)
}

/// Every operator in [`DESCRIBED`] marked `explorer_facing`, in table order.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn explorer_facing_names() -> Vec<&'static str> {
    DESCRIBED
        .iter()
        .filter(|d| d.explorer_facing)
        .map(|d| d.name)
        .collect()
}

/// Explorer-facing operators as `(long_name, summary)` pairs, in [`DESCRIBED`] order,
/// for `arc operation list` text output.
#[cfg(any(feature = "cli", test))]
pub(crate) fn explorer_facing_listings() -> Vec<(&'static str, &'static str)> {
    DESCRIBED
        .iter()
        .filter(|d| d.explorer_facing)
        .map(|d| (d.name, d.summary))
        .collect()
}

/// Explorer-facing operators as unified listing JSON objects matching
/// [`crate::record::Operation::listing`], with `"kind": "operator"`, for
/// `arc operation list --json` and `arc mcp`'s `operation_describe`.
#[cfg(any(feature = "cli", feature = "mcp", test))]
pub(crate) fn explorer_facing_listings_json() -> Vec<serde_json::Value> {
    DESCRIBED
        .iter()
        .filter(|d| d.explorer_facing)
        .map(|d| {
            let words = crate::words::of(d.name)
                .unwrap_or_else(|| panic!("operations.json has no entry for {}", d.name));
            let mut entry = serde_json::json!({
                "long_name": d.name,
                "kind": crate::words::OperationKind::Operator.name(),
                "summary": d.summary,
                "stage": d.stage.name(),
            });
            for (key, value) in words.fields() {
                entry[key] = value;
            }
            entry
        })
        .collect()
}

/// The description `arc operation describe` prints for the operator called
/// `op_name`, in the shape it prints for an operation, or `None` when the catalog
/// does not hold it. A build describes an operator it cannot run as well.
///
/// Its roles are the `with:` keys [`described`] names; `parameters` is the operator's
/// [`with_schema`] with those keys taken out of `properties` and `required` and
/// nothing else changed. An operator's description adds `kind: "operator"`, `stage`,
/// `version` (installed semver major), `with_schema` (the complete `with:` JSON Schema),
/// catalogue words (`title`, `sentence`, `aliases`) when explorer-facing, `wraps`, and
/// `example`. `arc mcp`'s `operator_describe` returns the schema whole, the form a
/// `with:` block is written from.
pub(crate) fn description(op_name: &str) -> Option<serde_json::Value> {
    catalog().into_iter().find(|op| op.name() == op_name)?;
    description_in_any_build(op_name)
}

/// [`description`] for any operator [`DESCRIBED`] holds, whether or not this
/// build's catalog does, so a README is generated alike in every build.
fn description_in_any_build(op_name: &str) -> Option<serde_json::Value> {
    // Both tables answer for every catalog operator, as the tests below hold them to.
    let (described, schema) = described(op_name).zip(with_schema(op_name))?;
    let roles = |keys: &[RoleKey]| -> Vec<crate::record::Role> {
        keys.iter().map(|k| resolved_role(k, &schema)).collect()
    };
    let reads = roles(described.reads);
    let writes = roles(described.writes);

    let mut parameters = schema.clone();
    let is_role = |key: &str| {
        described
            .reads
            .iter()
            .chain(described.writes)
            .any(|r| r.key == key)
    };
    if let Some(properties) = parameters["properties"].as_object_mut() {
        properties.retain(|key, _| !is_role(key));
    }
    if let Some(required) = parameters["required"].as_array_mut() {
        required.retain(|key| !key.as_str().is_some_and(is_role));
    }
    let mut description =
        crate::record::description(op_name, described.summary, &reads, &writes, parameters);
    description["kind"] = crate::words::OperationKind::Operator.name().into();
    description["stage"] = described.stage.name().into();
    if let Some(op) = catalog().into_iter().find(|o| o.name() == op_name) {
        description["version"] = op.version().major.to_string().into();
    }
    description["with_schema"] = schema;
    if described.explorer_facing {
        let words = crate::words::of(op_name)
            .unwrap_or_else(|| panic!("operations.json has no entry for {op_name}"));
        for (key, value) in words.fields() {
            description[key] = value;
        }
    }
    description["wraps"] = described
        .wraps
        .iter()
        .map(|w| serde_json::json!({ "id": w.id, "name": w.name, "url": w.url, "use": w.use_ }))
        .collect::<Vec<_>>()
        .into();
    description["example"] = described.example.into();
    Some(description)
}

/// `key` as a role, its `list`, `required` and `min_items` read from its entry in
/// the operator's `with:` schema.
///
/// A key with dots, such as `tables.from`, names a key inside each item of a list
/// (or inside an object): the role is a list when any step of the path is, takes its
/// `min_items` from the first list on the path, and is required when every step is.
fn resolved_role(key: &RoleKey, schema: &serde_json::Value) -> crate::record::Role {
    let mut object = schema;
    let mut list = false;
    let mut required = true;
    let mut min_items = None;
    for part in key.key.split('.') {
        required &= object["required"]
            .as_array()
            .is_some_and(|keys| keys.iter().any(|k| k == part));
        let entry = &object["properties"][part];
        if entry["type"] == "array" {
            if !list {
                min_items = Some(entry["minItems"].as_u64().unwrap_or(0));
            }
            list = true;
            object = &entry["items"];
        } else {
            object = entry;
        }
    }
    crate::record::Role {
        name: key.key,
        kind: key.kind,
        list,
        required,
        of: key.of,
        min_items,
        description: key.description,
    }
}

/// The bare operator name from an `op:` reference (`name` or `name@<constraint>`).
fn bare_name(op_ref: &str) -> &str {
    op_ref
        .split_once('@')
        .map_or(op_ref.trim(), |(name, _)| name.trim())
}

/// Resolved roles and web source keys for a described operator.
pub(crate) struct ResolvedOperatorRoles {
    pub(crate) name: &'static str,
    pub(crate) reads: Vec<crate::record::Role>,
    pub(crate) writes: Vec<crate::record::Role>,
    pub(crate) sources: &'static [&'static str],
}

/// Resolved roles and web source keys for any operator [`DESCRIBED`] holds,
/// whether or not this build can run it.
pub(crate) fn roles_in_any_build(op_ref: &str) -> Option<ResolvedOperatorRoles> {
    let name = bare_name(op_ref);
    let (described, schema) = described(name).zip(with_schema(name))?;
    let reads = described
        .reads
        .iter()
        .map(|k| resolved_role(k, &schema))
        .collect();
    let writes = described
        .writes
        .iter()
        .map(|k| resolved_role(k, &schema))
        .collect();
    Some(ResolvedOperatorRoles {
        name: described.name,
        reads,
        writes,
        sources: described.sources,
    })
}

/// Collect every string value reached by walking the dotted `path` through YAML
/// mappings and sequences.
fn yaml_strings_at(value: &Value, path: &[&str], out: &mut Vec<String>) {
    match (path.first(), value) {
        (None, Value::String(s)) => out.push(s.clone()),
        (None, Value::Sequence(items)) => {
            for item in items {
                if let Value::String(s) = item {
                    out.push(s.clone());
                }
            }
        }
        (Some(part), Value::Mapping(map)) => {
            if let Some(next) = map.get(Value::String((*part).to_string())) {
                yaml_strings_at(next, &path[1..], out);
            }
        }
        (Some(_), Value::Sequence(items)) => {
            for item in items {
                yaml_strings_at(item, path, out);
            }
        }
        _ => {}
    }
}

/// Remote web origins (URLs) declared in an operator step's `with:` block at
/// the keys [`DESCRIBED`] marks as `sources`, sorted and deduplicated.
///
/// Only values matching [`crate::asset_kind::is_remote`] are returned, so a key
/// that accepts either a URL or a local path (such as `lake_descriptor`'s
/// `catalog`) reports only remote origins.
pub(crate) fn remote_sources_for(op_ref: &str, with: Option<&Value>) -> Vec<String> {
    let Some(described) = described(bare_name(op_ref)) else {
        return Vec::new();
    };
    let Some(with) = with else {
        return Vec::new();
    };
    let mut found = std::collections::BTreeSet::new();
    for key in described.sources {
        let parts: Vec<&str> = key.split('.').collect();
        let mut values = Vec::new();
        yaml_strings_at(with, &parts, &mut values);
        for value in values {
            // `lake_descriptor` accepts an optional `ducklake:` prefix on its
            // addresses (matching `lake_descriptor::resolve`), so strip it before
            // deciding whether the address is remote.
            let candidate = if described.name == "lake_descriptor" {
                value.strip_prefix("ducklake:").unwrap_or(value.as_str())
            } else {
                value.as_str()
            };
            if crate::asset_kind::is_remote(candidate) {
                found.insert(candidate.to_string());
            }
        }
    }
    found.into_iter().collect()
}

#[cfg(test)]
mod with_schema_tests {
    use super::*;

    /// Every keyword at a schema position, walking `properties`, `items` and an
    /// `additionalProperties` schema.
    fn keywords_in(schema: &serde_json::Value, found: &mut std::collections::BTreeSet<String>) {
        let Some(map) = schema.as_object() else {
            return;
        };
        found.extend(map.keys().cloned());
        if let Some(properties) = map.get("properties").and_then(|p| p.as_object()) {
            for property in properties.values() {
                keywords_in(property, found);
            }
        }
        for key in ["items", "additionalProperties"] {
            if let Some(inner) = map.get(key) {
                keywords_in(inner, found);
            }
        }
        if let Some(branches) = map.get("oneOf").and_then(|b| b.as_array()) {
            for branch in branches {
                keywords_in(branch, found);
            }
        }
    }

    #[test]
    fn every_keyword_a_with_schema_uses_is_one_the_check_reads() {
        let mut found = std::collections::BTreeSet::new();
        for name in catalog_names() {
            keywords_in(&with_schema(name).unwrap(), &mut found);
        }
        for keyword in &found {
            assert!(
                READ_KEYWORDS.contains(&keyword.as_str())
                    || IGNORED_KEYWORDS.contains(&keyword.as_str()),
                "a `with:` schema uses `{keyword}`, which `check_with` neither reads nor \
                 lists as ignored — teach it, or list it"
            );
        }
    }

    #[test]
    fn check_with_names_each_way_a_block_falls_short() {
        use serde_json::json;
        let faults = |op: &str, with: serde_json::Value| check_with(op, &with).unwrap();
        assert!(faults("http_fetch", json!({"url": "u", "out": "o"})).is_empty());
        assert!(check_with("no_such", &json!({})).is_none());

        let missing = faults("http_fetch", json!({"url": "u"}));
        assert_eq!(missing.len(), 1);
        assert!(missing[0].contains("`out`"), "{missing:?}");

        let wrong = faults("http_fetch", json!({"url": 3, "out": "o"}));
        assert!(wrong[0].contains("`with.url`") && wrong[0].contains("string"));

        let extra = faults("http_fetch", json!({"url": "u", "out": "o", "x": 1}));
        assert!(extra[0].contains("`with.x`"));

        let nested = faults(
            "http_fetch",
            json!({"url": "u", "out": "o", "headers": {"A": 1}}),
        );
        assert!(nested[0].contains("`with.headers.A`"));

        let not_object = faults("http_fetch", json!("text"));
        assert!(not_object[0].contains("must be an object"));

        let enumerated = faults(
            "umap_project",
            json!({"input": "i", "columns": ["a"], "out": "o", "metric": "taxicab"}),
        );
        assert!(enumerated[0].contains("not one of"), "{enumerated:?}");

        let bounded = faults(
            "umap_project",
            json!({"input": "i", "columns": [], "out": "o", "neighbors": 1, "min_dist": 1}),
        );
        assert_eq!(bounded.len(), 3, "{bounded:?}");

        let pattern = faults(
            "uv",
            json!({"script": "s", "sha256": "xyz", "reads": ["a"], "produces": ["b"], "deps": ["numpy>=1"]}),
        );
        assert_eq!(pattern.len(), 2, "{pattern:?}");
        assert!(pattern[1].contains("`with.deps[0]`") || pattern[0].contains("`with.deps[0]`"));
    }

    #[test]
    fn operator_check_resolves_assets_catches_semantic_rules_and_enforces_semver() {
        use crate::spec::{OperatorStepAsset, check_operator_with, operator_catalog_names};
        use serde_json::json;

        assert!(operator_catalog_names().contains(&"parquet_export"));
        assert!(operator_catalog_names().contains(&"ducklake_write"));

        let ok = check_operator_with(
            "parquet_export@1",
            &json!({"input": "orders", "dest": "build/orders.parquet"}),
        )
        .expect("parquet_export@1 resolves");
        assert!(ok.valid, "{ok:?}");
        assert!(ok.faults.is_empty(), "{ok:?}");
        let assets = ok.assets.expect("valid check populates assets");
        assert_eq!(
            assets.reads,
            vec![OperatorStepAsset {
                name: "orders".to_string(),
                kind: "table".to_string(),
            }]
        );
        assert_eq!(
            assets.produces,
            vec![OperatorStepAsset {
                name: "build/orders.parquet".to_string(),
                kind: "file".to_string(),
            }]
        );

        // Structural faults report exact field paths, including missing required keys.
        let missing =
            check_operator_with("parquet_export@1", &json!({"input": "orders"})).expect("resolves");
        assert!(!missing.valid);
        assert!(missing.assets.is_none());
        assert_eq!(missing.faults.len(), 1);
        assert_eq!(missing.faults[0].path.as_deref(), Some("with.dest"));

        let nested_missing = check_operator_with(
            "splink@1",
            &json!({
                "inputs": [{"path": "a.parquet"}],
                "model": "m.json",
                "out": "o.parquet"
            }),
        )
        .expect("resolves");
        assert!(!nested_missing.valid);
        assert_eq!(
            nested_missing.faults[0].path.as_deref(),
            Some("with.inputs[0].role")
        );

        // Semantic rule caught by op.assets() even when JSON Schema keywords pass.
        let splink_conflict = check_operator_with(
            "splink@1",
            &json!({
                "inputs": [{"role": "a", "path": "a.parquet"}],
                "model": "m.json",
                "out": "o.parquet",
                "threshold_match_probability": 0.9,
                "threshold_match_weight": 5.0
            }),
        )
        .expect("splink@1 resolves");
        assert!(!splink_conflict.valid, "{splink_conflict:?}");
        assert!(splink_conflict.assets.is_none());
        assert_eq!(splink_conflict.faults.len(), 1);
        assert!(
            splink_conflict.faults[0]
                .message
                .contains("threshold_match_probability"),
            "{:?}",
            splink_conflict.faults
        );

        // Semantic dlt source validation caught by op.assets().
        let dlt_missing_base_url =
            check_operator_with("dlt@1", &json!({"source": {}, "out": "out.jsonl"}))
                .expect("dlt@1 resolves");
        assert!(!dlt_missing_base_url.valid, "{dlt_missing_base_url:?}");
        assert!(dlt_missing_base_url.assets.is_none());
        assert!(
            dlt_missing_base_url.faults[0].message.contains("base_url"),
            "{:?}",
            dlt_missing_base_url.faults
        );

        // Unsatisfied semver returns Err(Error::ManifestValidation(_)).
        let err = check_operator_with("parquet_export@99", &json!({})).unwrap_err();
        assert!(
            matches!(err, Error::ManifestValidation(_)),
            "expected ManifestValidation, got {err:?}"
        );
        assert!(err.to_string().contains("not satisfied"), "{err}");
    }

    #[test]
    fn operation_describe_for_operator_carries_kind_stage_version_with_schema_and_words() {
        let export = description("parquet_export").expect("parquet_export described");
        assert_eq!(export["kind"], "operator");
        assert_eq!(export["stage"], "publish");
        assert_eq!(export["version"], "1");
        assert!(export["with_schema"]["properties"]["input"].is_object());
        assert!(export["with_schema"]["properties"]["dest"].is_object());
        assert!(export["parameters"]["properties"].get("input").is_none());
        assert!(export["parameters"]["properties"].get("dest").is_none());
        assert_eq!(export["title"], "Export to Parquet");
        assert!(export["sentence"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(export["aliases"].is_array());

        // Internal operators carry kind, stage, version, and with_schema, without catalogue words.
        let internal = description("ducklake_write").expect("ducklake_write described");
        assert_eq!(internal["kind"], "operator");
        assert_eq!(internal["stage"], "publish");
        assert_eq!(internal["version"], "1");
        assert!(internal["with_schema"]["properties"]["catalog"].is_object());
        assert!(internal.get("title").is_none());
        assert!(internal.get("sentence").is_none());
        assert!(internal.get("aliases").is_none());
    }

    #[test]
    fn every_catalog_operator_has_a_default_stage_or_a_reason() {
        // An operator whose step could be any stage, so arc gives it none, and the
        // test-only probe a debug build lists when a test asks for it.
        const NO_STAGE: [&str; 2] = ["run_protocol", "pack_probe"];
        for name in catalog_names() {
            if NO_STAGE.contains(&name) {
                assert_eq!(default_stage(name), None, "`{name}` takes no stage");
                continue;
            }
            let stage = default_stage(name).unwrap_or_else(|| {
                panic!(
                    "operator `{name}` is in the catalog with no default stage — add it to \
                     `default_stage`, or to NO_STAGE with the reason its step could be any stage"
                )
            });
            assert!(
                crate::manifest::CANONICAL_STAGES.contains(&stage),
                "`{name}` defaults to `{stage}`, which is not one of the five stages"
            );
            assert_ne!(stage, "join", "no operator joins: a `sql:` step does");
        }
    }

    #[test]
    fn a_default_stage_reads_a_versioned_reference_and_knows_no_unknown_operator() {
        assert_eq!(default_stage("http_fetch@1"), Some("acquire"));
        assert_eq!(default_stage("parquet_export@^1.0"), Some("publish"));
        assert_eq!(default_stage("splink"), Some("model"));
        assert_eq!(default_stage("archive_extract"), Some("shape"));
        assert_eq!(default_stage("no_such_operator"), None);
    }

    #[test]
    fn every_catalog_operator_has_a_with_schema() {
        for name in catalog_names() {
            let schema = with_schema(name)
                .unwrap_or_else(|| panic!("operator `{name}` is in the catalog but has no `with:` schema — add one in `with_schema`"));
            assert_eq!(
                schema["type"], "object",
                "`{name}` schema must be an object"
            );
            assert!(
                schema["properties"].is_object(),
                "`{name}` schema must carry `properties`"
            );
        }
    }

    #[test]
    fn every_example_step_loads() {
        for d in DESCRIBED {
            let steps: Vec<serde_yaml::Value> = serde_yaml::from_str(d.example)
                .unwrap_or_else(|e| panic!("`{}`'s example is not YAML: {e}", d.name));
            assert_eq!(steps.len(), 1, "`{}`'s example holds one step", d.name);
            let step = &steps[0];
            let op = step["op"].as_str().expect("the example names its `op`");
            assert_eq!(
                op.split('@').next(),
                Some(d.name),
                "`{}`'s example runs another operator",
                d.name
            );
            assert!(
                step["name"].is_string(),
                "`{}`'s example step has no name",
                d.name
            );
            let with = &step["with"];
            let as_json = serde_json::to_value(with).expect("YAML a JSON value can hold");
            let faults = check_with(d.name, &as_json).expect("a schema");
            assert!(faults.is_empty(), "`{}`'s example: {faults:?}", d.name);
            if catalog_names().contains(&d.name) {
                assets_for(op, Some(with))
                    .unwrap_or_else(|e| panic!("`{}`'s example does not load: {e}", d.name));
            }
        }
    }

    #[test]
    fn every_wrapped_project_is_named_and_linked() {
        for d in DESCRIBED {
            for w in d.wraps {
                assert!(
                    !w.id.is_empty()
                        && w.id
                            .chars()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                    "`{}`: `{}` is not a kebab-case id",
                    d.name,
                    w.id
                );
                assert!(
                    w.url.starts_with("https://"),
                    "`{}`: {} has no https address",
                    d.name,
                    w.id
                );
                assert!(
                    !w.name.is_empty() && w.use_.ends_with('.'),
                    "`{}`: {} needs a name and one sentence",
                    d.name,
                    w.id
                );
            }
        }
    }

    #[test]
    fn unknown_operator_has_no_schema() {
        assert!(with_schema("does_not_exist").is_none());
    }

    #[test]
    fn ducklake_publish_schema_shape() {
        let schema = with_schema("ducklake_publish").expect("ducklake_publish has a schema");
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(required, ["file", "catalog", "table"]);
        // The credential is typed config like the rest: an authoring form offering a
        // key the operator's `deny_unknown_fields` would refuse builds a `with:` block
        // that will not load.
        let credential = &schema["properties"]["credential"];
        assert_eq!(credential["additionalProperties"], false);
        assert_eq!(credential["required"], serde_json::json!(["type", "env"]));
        assert_eq!(
            credential["properties"]["env"]["additionalProperties"]["type"],
            "string"
        );
    }

    #[test]
    fn parquet_export_schema_shape() {
        let schema = with_schema("parquet_export").expect("parquet_export has a schema");
        assert_eq!(schema["type"], "object");
        assert!(schema["properties"]["input"].is_object());
        assert!(schema["properties"]["dest"].is_object());
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(required.contains(&"input") && required.contains(&"dest"));

        // `metadata` is optional, and an authoring form has to know it is a
        // string→string mapping: the config is `BTreeMap<String, String>`, so a
        // form offering any other value type builds a `with:` block that will not
        // deserialize.
        let metadata = &schema["properties"]["metadata"];
        assert_eq!(metadata["type"], "object", "`metadata` must be an object");
        assert_eq!(
            metadata["additionalProperties"]["type"], "string",
            "`metadata` values must be declared as strings"
        );
        assert!(
            !required.contains(&"metadata"),
            "`metadata` must stay optional — an export declaring none must remain valid"
        );
    }

    // ── Each schema holds to what its operator reads ──────────────────────────────
    //
    // `with_schema` is written by hand, and the typed deserialize stays the gate, so
    // nothing but these tests keeps the two in step. Each one reads the configuration
    // by running it: the fields a derive asks serde for, and whether `assets_for` — the
    // `parse`, then `validate()`, then pattern compile that manifest load runs — admits
    // a manifest built from the schema's own values. The four frozen-script operators
    // are held to the script as well, read out of the file their argv names.

    use std::cell::RefCell;
    use std::collections::BTreeSet;

    use serde::de::{DeserializeSeed, MapAccess, Visitor};
    use serde_json::{Value as Json, json};

    /// The fields a configuration's derive asks serde for, at each struct it
    /// deserializes, by path: `""` for the `with:` block, `"credential"` for a struct
    /// inside it.
    ///
    /// Read from the derive rather than the source: a derived `Deserialize` hands
    /// `deserialize_struct` the names it accepts, renames applied, which are the keys
    /// `deny_unknown_fields` admits. The recorder answers every field with a
    /// placeholder of the type asked for, so the derive carries on into a nested struct
    /// and names its fields too. A sequence is answered with one element, recorded at
    /// the path `<key>.0`, so a struct inside a list is named as [`schema_objects`]
    /// names the object a list's `items` describe; an enum takes its first variant. A
    /// struct inside a map is not reached, because no entry is produced; no
    /// configuration has one, and [`schema_objects`] refuses a schema that would need it.
    fn configuration_fields<T: serde::de::DeserializeOwned>() -> BTreeMap<String, BTreeSet<String>>
    {
        let found = RefCell::new(BTreeMap::new());
        let recorder = FieldRecorder {
            path: String::new(),
            found: &found,
        };
        if let Err(e) = T::deserialize(recorder) {
            panic!(
                "recording the fields of {}: {e}",
                std::any::type_name::<T>()
            );
        }
        found.into_inner()
    }

    /// Each catalogue operator's configuration struct, recorded. An operator missing
    /// here fails the test that asks for it, so a new one cannot pass unread.
    fn configuration_fields_of(op: &str) -> BTreeMap<String, BTreeSet<String>> {
        match op {
            "parquet_export" => configuration_fields::<ParquetExportConfig>(),
            "http_fetch" => configuration_fields::<HttpFetchConfig>(),
            "opendal_fetch" => configuration_fields::<OpendalFetchConfig>(),
            "html_link_discover" => configuration_fields::<HtmlLinkDiscoverConfig>(),
            "archive_extract" => configuration_fields::<ArchiveExtractConfig>(),
            "datapackage_describe" => configuration_fields::<DatapackageDescribeConfig>(),
            "finetype_validate" => configuration_fields::<FinetypeValidateConfig>(),
            "frictionless_validate" => configuration_fields::<FrictionlessValidateConfig>(),
            "splink" => configuration_fields::<SplinkConfig>(),
            "ydf" => configuration_fields::<YdfConfig>(),
            "forecast" => configuration_fields::<ForecastConfig>(),
            "recommend" => configuration_fields::<RecommendConfig>(),
            "optimise" => configuration_fields::<OptimiseConfig>(),
            "dlt" => configuration_fields::<DltConfig>(),
            "umap_project" => configuration_fields::<UmapProjectConfig>(),
            "text_embed" => configuration_fields::<TextEmbedConfig>(),
            "uv" => configuration_fields::<UvConfig>(),
            "ducklake_publish" => configuration_fields::<ducklake_publish::DucklakePublishConfig>(),
            "ducklake_write" => configuration_fields::<ducklake_write::DucklakeWriteConfig>(),
            "lake_descriptor" => configuration_fields::<lake_descriptor::LakeDescriptorConfig>(),
            "run_protocol" => configuration_fields::<run_protocol::RunProtocolConfig>(),
            "convert_charset" => configuration_fields::<convert_charset::ConvertCharsetConfig>(),
            "encrypt_column" => configuration_fields::<encrypt_column::EncryptColumnConfig>(),
            "standardise_contact" => {
                configuration_fields::<standardise_contact::StandardiseContactConfig>()
            }
            "parse_international_address" => configuration_fields::<
                parse_international_address::ParseInternationalAddressConfig,
            >(),
            "reconcile" => configuration_fields::<reconcile::ReconcileConfig>(),
            other => panic!(
                "operator `{other}` is in the catalogue, but configuration_fields_of does \
                 not name its configuration struct — add it there"
            ),
        }
    }

    struct FieldRecorder<'a> {
        path: String,
        found: &'a RefCell<BTreeMap<String, BTreeSet<String>>>,
    }

    macro_rules! placeholder {
        ($($method:ident => $visit:ident($($value:expr)?)),* $(,)?) => {$(
            fn $method<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
                visitor.$visit($($value)?)
            }
        )*};
    }

    impl<'de> serde::Deserializer<'de> for FieldRecorder<'_> {
        type Error = serde::de::value::Error;

        fn deserialize_any<V: Visitor<'de>>(
            self,
            visitor: V,
        ) -> std::result::Result<V::Value, Self::Error> {
            // Internally tagged enums (`dlt`'s `auth`) buffer via `deserialize_any`.
            // Feed a minimal valid variant map so `DltConfig` finishes deserializing;
            // each `oneOf` variant's keys and closure are verified below against `admits`.
            if self.path == "auth" {
                let mut map = BTreeMap::new();
                map.insert("type", "bearer");
                map.insert("token_env", "");
                return visitor.visit_map(serde::de::value::MapDeserializer::new(map.into_iter()));
            }
            Err(serde::de::Error::custom(format!(
                "`{}` has a type the field recorder has no placeholder for",
                self.path
            )))
        }

        placeholder! {
            deserialize_bool => visit_bool(false),
            deserialize_u8 => visit_u64(0),
            deserialize_u16 => visit_u64(0),
            deserialize_u32 => visit_u64(0),
            deserialize_u64 => visit_u64(0),
            deserialize_i8 => visit_u64(0),
            deserialize_i16 => visit_u64(0),
            deserialize_i32 => visit_u64(0),
            deserialize_i64 => visit_u64(0),
            deserialize_f32 => visit_f64(0.0),
            deserialize_f64 => visit_f64(0.0),
            deserialize_str => visit_str(""),
            deserialize_string => visit_str(""),
            deserialize_unit => visit_unit(),
            deserialize_map => visit_map(serde::de::value::MapDeserializer::new(std::iter::empty::<(u8, u8)>())),
        }

        fn deserialize_option<V: Visitor<'de>>(
            self,
            visitor: V,
        ) -> std::result::Result<V::Value, Self::Error> {
            visitor.visit_some(self)
        }

        fn deserialize_newtype_struct<V: Visitor<'de>>(
            self,
            _name: &'static str,
            visitor: V,
        ) -> std::result::Result<V::Value, Self::Error> {
            visitor.visit_newtype_struct(self)
        }

        fn deserialize_struct<V: Visitor<'de>>(
            self,
            _name: &'static str,
            fields: &'static [&'static str],
            visitor: V,
        ) -> std::result::Result<V::Value, Self::Error> {
            self.found.borrow_mut().insert(
                self.path.clone(),
                fields.iter().map(|f| f.to_string()).collect(),
            );
            visitor.visit_map(StructFields {
                path: self.path,
                fields: fields.iter(),
                current: "",
                found: self.found,
            })
        }

        fn deserialize_seq<V: Visitor<'de>>(
            self,
            visitor: V,
        ) -> std::result::Result<V::Value, Self::Error> {
            visitor.visit_seq(OneElement(Some(FieldRecorder {
                path: joined(&self.path, "0"),
                found: self.found,
            })))
        }

        fn deserialize_enum<V: Visitor<'de>>(
            self,
            _name: &'static str,
            variants: &'static [&'static str],
            visitor: V,
        ) -> std::result::Result<V::Value, Self::Error> {
            let first = variants.first().copied().unwrap_or_default();
            visitor.visit_enum(serde::de::value::StrDeserializer::<Self::Error>::new(first))
        }

        serde::forward_to_deserialize_any! {
            i128 u128 char bytes byte_buf unit_struct tuple tuple_struct identifier ignored_any
        }
    }

    /// A sequence of one element, recorded by the recorder it holds.
    struct OneElement<'a>(Option<FieldRecorder<'a>>);

    impl<'de> serde::de::SeqAccess<'de> for OneElement<'_> {
        type Error = serde::de::value::Error;

        fn next_element_seed<T: DeserializeSeed<'de>>(
            &mut self,
            seed: T,
        ) -> std::result::Result<Option<T::Value>, Self::Error> {
            self.0.take().map(|r| seed.deserialize(r)).transpose()
        }
    }

    struct StructFields<'a> {
        path: String,
        fields: std::slice::Iter<'static, &'static str>,
        current: &'static str,
        found: &'a RefCell<BTreeMap<String, BTreeSet<String>>>,
    }

    impl<'de> MapAccess<'de> for StructFields<'_> {
        type Error = serde::de::value::Error;

        fn next_key_seed<K: DeserializeSeed<'de>>(
            &mut self,
            seed: K,
        ) -> std::result::Result<Option<K::Value>, Self::Error> {
            let Some(field) = self.fields.next() else {
                return Ok(None);
            };
            self.current = field;
            seed.deserialize(serde::de::value::BorrowedStrDeserializer::new(field))
                .map(Some)
        }

        fn next_value_seed<V: DeserializeSeed<'de>>(
            &mut self,
            seed: V,
        ) -> std::result::Result<V::Value, Self::Error> {
            seed.deserialize(FieldRecorder {
                path: joined(&self.path, self.current),
                found: self.found,
            })
        }
    }

    fn joined(path: &str, key: &str) -> String {
        if path.is_empty() {
            key.to_string()
        } else {
            format!("{path}.{key}")
        }
    }

    /// Each object a `with:` schema describes, by the path its keys are read at: `""`
    /// for the block, the path of every property that is an object with `properties`
    /// of its own, and `<key>.0` for the object a list's `items` describe (its first
    /// item, as the probe and the field recorder build it).
    fn schema_objects(schema: &Json) -> BTreeMap<String, &Json> {
        fn walk<'s>(path: String, object: &'s Json, out: &mut BTreeMap<String, &'s Json>) {
            for (key, prop) in properties(object) {
                if prop["type"] == "array" && prop["items"].get("properties").is_some() {
                    walk(joined(&joined(&path, key), "0"), &prop["items"], out);
                }
                assert!(
                    prop["additionalProperties"].get("properties").is_none(),
                    "`{}` describes an object inside its `additionalProperties`, which the \
                     field recorder does not reach — extend it before relying on this check \
                     there",
                    joined(&path, key)
                );
                if prop.get("properties").is_some() {
                    walk(joined(&path, key), prop, out);
                }
            }
            out.insert(path, object);
        }
        let mut out = BTreeMap::new();
        walk(String::new(), schema, &mut out);
        out
    }

    fn properties(object: &Json) -> Vec<(&String, &Json)> {
        object["properties"]
            .as_object()
            .map(|p| p.iter().collect())
            .unwrap_or_default()
    }

    fn required(object: &Json) -> BTreeSet<String> {
        object["required"]
            .as_array()
            .map(|r| {
                r.iter()
                    .filter_map(|k| k.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A value `prop` admits, built from the schema alone: the last `enum` entry, a
    /// number inside its bounds, two items for an array, every property for an object.
    /// Each string carries `key`, so the script check can find in the argv where a
    /// key's value went, and is an identifier, which the configurations that check a
    /// name (`credential.type`, `table`) admit. A string with a `pattern` takes the
    /// first candidate the pattern matches.
    fn probe(key: &str, prop: &Json) -> Json {
        if let Some(branches) = prop["oneOf"].as_array() {
            return probe(
                key,
                branches.first().expect("an empty oneOf admits nothing"),
            );
        }
        if let Some(values) = prop["enum"].as_array() {
            return values
                .last()
                .cloned()
                .expect("an empty enum admits nothing");
        }
        match prop["type"].as_str() {
            Some("string") => {
                let candidates = [
                    format!("probe_{key}"),
                    format!("probe_{key}/"),
                    "a".repeat(64),
                    format!("probe_{key}==1.0"),
                    "https://probe.example/".to_string(),
                    format!("probe.{key}"),
                    format!("./probe_{key}"),
                ];
                let Some(pattern) = prop["pattern"].as_str() else {
                    return json!(candidates[0]);
                };
                let pattern = regex::Regex::new(pattern).expect("a schema pattern compiles");
                let hit = candidates.iter().find(|c| pattern.is_match(c));
                json!(hit.unwrap_or_else(|| panic!(
                    "no probe value for `{key}` matches its pattern {pattern} — add a candidate to probe()"
                )))
            }
            Some("integer") => json!(prop["minimum"].as_i64().map_or(1, |m| m + 1)),
            Some("number") => {
                let low = prop["minimum"].as_f64().unwrap_or(0.0);
                let high = prop["exclusiveMaximum"]
                    .as_f64()
                    .or(prop["maximum"].as_f64())
                    .unwrap_or(low + 1.0);
                json!((low + high) / 2.0)
            }
            Some("boolean") => json!(true),
            Some("array") => {
                let first = probe(&format!("{key}_0"), &prop["items"]);
                let mut second = probe(&format!("{key}_1"), &prop["items"]);
                // Two equal numbers would be refused where a list may not repeat one.
                if let Some(n) = first.as_i64().filter(|_| first == second) {
                    second = json!(n + 1);
                }
                // Two items built from one object schema would carry equal strings,
                // which a configuration that keys a list by a field (`inputs`' roles)
                // refuses as a repeat. The second takes a `_1` suffix wherever its
                // property's pattern still admits it.
                if let (Some(props), Some(item)) = (
                    prop["items"]["properties"].as_object(),
                    second.as_object_mut(),
                ) {
                    for (k, v) in item.iter_mut() {
                        let Some(s) = v.as_str() else { continue };
                        let suffixed = format!("{s}_1");
                        let admitted = props[k].get("enum").is_none()
                            && props[k]["pattern"].as_str().is_none_or(|p| {
                                regex::Regex::new(p).is_ok_and(|re| re.is_match(&suffixed))
                            });
                        if admitted {
                            *v = json!(suffixed);
                        }
                    }
                }
                json!([first, second])
            }
            Some("object") => match prop.get("properties") {
                Some(_) => {
                    // `x-at-most-one-of` names keys a manifest may not set together;
                    // the probe sets the first and leaves the rest out, since a
                    // manifest of every key would be refused.
                    let excluded: Vec<&str> = prop["x-at-most-one-of"]
                        .as_array()
                        .map(|keys| keys.iter().skip(1).filter_map(Json::as_str).collect())
                        .unwrap_or_default();
                    let mut held: serde_json::Map<_, _> = properties(prop)
                        .into_iter()
                        .filter(|(k, _)| !excluded.contains(&k.as_str()))
                        .map(|(k, p)| (k.clone(), probe(k, p)))
                        .collect();
                    // Two keys at one whole number could not be told apart in an argv,
                    // so a repeat counts up to the next number no key holds.
                    let mut taken = BTreeSet::new();
                    for value in held.values_mut() {
                        let numbers = match value {
                            Json::Array(items) => items.iter_mut().collect(),
                            other => vec![other],
                        };
                        for number in numbers {
                            let Some(mut n) = number.as_i64() else {
                                continue;
                            };
                            while !taken.insert(n) {
                                n += 1;
                            }
                            *number = json!(n);
                        }
                    }
                    held.into()
                }
                None if key == "source" && prop.get("additionalProperties").is_none() => json!({
                    "client": { "base_url": "https://probe.example/" },
                    "resources": ["probe_resource"],
                }),
                None => json!({
                    format!("probe_{key}"): probe(&format!("{key}_value"), &prop["additionalProperties"])
                }),
            },
            // A schema with no type and nothing else that constrains a value admits any.
            None if prop.get("type").is_none() && prop.get("enum").is_none() => {
                json!(format!("probe_{key}"))
            }
            other => panic!("`{key}` has schema type {other:?}, which probe() cannot build"),
        }
    }

    /// `full` with the object at `path` replaced by `object`.
    fn with_object_at(full: &Json, path: &str, object: Json) -> Json {
        if path.is_empty() {
            return object;
        }
        let mut out = full.clone();
        let pointer = format!("/{}", path.replace('.', "/"));
        *out.pointer_mut(&pointer)
            .expect("the path is in the manifest") = object;
        out
    }

    /// `full` with the key `key` of the object at `path` set to `value`.
    fn with_key_at(full: &Json, path: &str, key: &str, value: Json) -> Json {
        let mut object = if path.is_empty() {
            full.clone()
        } else {
            full.pointer(&format!("/{}", path.replace('.', "/")))
                .expect("the path is in the manifest")
                .clone()
        };
        object[key] = value;
        with_object_at(full, path, object)
    }

    /// Whether manifest load admits `with` for `op`: the typed deserialize, then
    /// `validate()` where there is one, then the pattern compile, as `assets_for` runs
    /// them.
    fn admits(op: &str, with: &Json) -> std::result::Result<(), String> {
        let with: Value = serde_yaml::to_value(with).expect("a JSON value converts to YAML");
        assets_for(op, Some(&with))
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn fail_on(faults: &[String], what: &str) {
        assert!(faults.is_empty(), "{what}:\n  {}", faults.join("\n  "));
    }

    /// A key the schema names is one the configuration reads, and the reverse, at
    /// every object the schema describes; and a schema closed with
    /// `additionalProperties: false` is closed in the configuration too.
    #[test]
    fn every_operators_schema_names_the_keys_its_configuration_reads() {
        let mut faults = Vec::new();
        for op in catalog_names() {
            let schema = with_schema(op).expect("every catalogue operator has a schema");
            let objects = schema_objects(&schema);
            let mut one_of_unions: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for (path, object) in &objects {
                for (key, prop) in properties(object) {
                    if let Some(branches) = prop.get("oneOf").and_then(Json::as_array) {
                        let mut union = BTreeSet::new();
                        for branch in branches {
                            for (bk, _) in properties(branch) {
                                union.insert(bk.clone());
                            }
                        }
                        one_of_unions.insert(joined(path, key), union);
                    }
                }
            }
            let fields = configuration_fields_of(op);
            let paths: BTreeSet<&String> = objects.keys().chain(fields.keys()).collect();
            for path in paths {
                let named: BTreeSet<String> = objects
                    .get(path)
                    .map(|o| properties(o).into_iter().map(|(k, _)| k.clone()).collect())
                    .or_else(|| one_of_unions.get(path).cloned())
                    .unwrap_or_default();
                let read = fields.get(path).cloned().unwrap_or_default();
                for key in named.difference(&read) {
                    faults.push(format!(
                        "{op}: the schema names `{}`, which the configuration refuses as an unknown key",
                        joined(path, key)
                    ));
                }
                for key in read.difference(&named) {
                    faults.push(format!(
                        "{op}: the configuration reads `{}`, which the schema does not name",
                        joined(path, key)
                    ));
                }
            }

            let full = probe("", &schema);
            if admits(op, &full).is_err() {
                // Every probe would be refused whatever it held, so there is nothing to
                // read closure from; the type test says why the manifest is refused.
                continue;
            }
            for (path, object) in &objects {
                let closed = object["additionalProperties"] == json!(false);
                let stray = with_key_at(&full, path, "probe_unknown_key", json!("probe"));
                let refused = admits(op, &stray).is_err();
                if closed != refused {
                    faults.push(format!(
                        "{op}: the schema's object at `{path}` is {}, but the configuration {} a key it does not read",
                        if closed { "closed" } else { "open" },
                        if refused { "refuses" } else { "admits" },
                    ));
                }
            }
        }
        fail_on(
            &faults,
            "a schema names a key its configuration does not read, or the reverse",
        );
    }

    /// A key is in the schema's `required` exactly when every manifest the
    /// configuration admits holds it. Read by building every subset of an object's
    /// keys at their probe values and asking manifest load which it admits: removing
    /// one key from a full manifest is not the same question, since `text_embed`
    /// refuses `model` without `model_release`, and neither is the required keys
    /// alone, since `archive_extract` wants `members` or `pattern`. An object of 16 keys
    /// or more has too many subsets, so there it is every one within three keys of the
    /// full manifest or of the required keys alone.
    #[test]
    fn every_operators_schema_requires_the_keys_every_admitted_manifest_holds() {
        let mut faults = Vec::new();
        for op in catalog_names() {
            let schema = with_schema(op).expect("every catalogue operator has a schema");
            let full = probe("", &schema);
            for (path, object) in schema_objects(&schema) {
                let keys = properties(object);
                assert!(
                    keys.len() < 32,
                    "{op}: `{path}` has more keys than a mask holds"
                );
                let declared = required(object);
                for key in &declared {
                    if !keys.iter().any(|(k, _)| *k == key) {
                        faults.push(format!(
                            "{op}: the schema requires `{}`, which it does not describe",
                            joined(&path, key)
                        ));
                    }
                }
                let subset = |mask: u32| -> Json {
                    keys.iter()
                        .enumerate()
                        .filter(|(i, _)| mask & (1 << i) != 0)
                        .map(|(_, (k, p))| ((*k).clone(), probe(k, p)))
                        .collect::<serde_json::Map<_, _>>()
                        .into()
                };
                let every = (1u32 << keys.len()) - 1;
                let masks: Vec<u32> = if keys.len() < 16 {
                    (0..=every).collect()
                } else {
                    let needed = keys
                        .iter()
                        .enumerate()
                        .filter(|(_, (k, _))| declared.contains(*k))
                        .fold(0, |mask, (i, _)| mask | 1 << i);
                    (0..=every)
                        .filter(|mask| {
                            [every, needed]
                                .iter()
                                .any(|from| (mask ^ from).count_ones() <= 3)
                        })
                        .collect()
                };
                let admitted: Vec<u32> = masks
                    .into_iter()
                    .filter(|&mask| admits(op, &with_object_at(&full, &path, subset(mask))).is_ok())
                    .collect();
                if admitted.is_empty() {
                    faults.push(format!(
                        "{op}: no manifest built from the schema's keys at `{path}` is admitted, so \
                         which keys are required cannot be read; the full manifest is refused: {}",
                        admits(op, &full).err().unwrap_or_default()
                    ));
                    continue;
                }
                for (i, (key, _)) in keys.iter().enumerate() {
                    let omitted_by = admitted.iter().find(|&&mask| mask & (1 << i) == 0);
                    // `x-required-for` states a key is required when another key holds a
                    // given value, which the probe fixes at one of them: the subsets
                    // cannot read it, and `required` cannot say it.
                    let conditional = object["properties"][key.as_str()]
                        .get("x-required-for")
                        .is_some();
                    match (omitted_by, declared.contains(*key)) {
                        (None, false) if conditional => {}
                        (None, false) => faults.push(format!(
                            "{op}: every manifest the configuration admits holds `{}`, but the \
                             schema does not list it in `required`",
                            joined(&path, key)
                        )),
                        (Some(&mask), true) => faults.push(format!(
                            "{op}: the schema requires `{}`, but the configuration admits a manifest \
                             without it: {}",
                            joined(&path, key),
                            subset(mask)
                        )),
                        _ => {}
                    }
                }
            }
        }
        fail_on(
            &faults,
            "a schema's `required` disagrees with what its configuration admits",
        );
    }

    // ── Each description holds to its schema and to what its step records ─────────
    //
    // An operator's description names the `with:` keys its step reads and writes
    // through, and takes them out of its `with:` schema to leave `parameters`. The
    // roles are written by hand beside `with_schema`, so these tests read them against
    // the two things that know: the schema, and `assets()` run on manifests the
    // configuration admits.

    /// The word a description uses for an asset of `kind`.
    fn kind_word(kind: crate::asset_kind::AssetKind) -> &'static str {
        use crate::asset_kind::AssetKind;
        match kind {
            AssetKind::File => "file",
            AssetKind::Directory => "directory",
            AssetKind::Pattern => "pattern",
            AssetKind::Table => "table",
            AssetKind::Remote => "remote",
        }
    }

    /// The names of the roles in `description[direction]`, with each role's kind.
    fn roles_of<'d>(description: &'d Json, direction: &str) -> Vec<(&'d str, &'d str)> {
        description[direction]
            .as_array()
            .unwrap_or_else(|| panic!("`{direction}` is not a list: {description}"))
            .iter()
            .map(|r| {
                (
                    r["name"].as_str().expect("a role has a name"),
                    r["kind"].as_str().expect("a role has a kind"),
                )
            })
            .collect()
    }

    #[test]
    fn every_catalog_operator_is_described_and_every_description_names_one() {
        for op in catalog_names() {
            assert!(
                description(op).is_some(),
                "operator `{op}` is in the catalogue but has no description — add it to DESCRIBED"
            );
        }
        for described in DESCRIBED {
            assert!(
                with_schema(described.name).is_some(),
                "DESCRIBED holds `{}`, which is no operator",
                described.name
            );
        }
        assert!(
            description("does_not_exist").is_none(),
            "a name no operator has is described"
        );
    }

    #[test]
    fn every_ingress_operator_names_its_web_source_and_resolves_a_url_from_its_example() {
        for op in catalog() {
            if op.ingress() {
                let d = described(op.name()).expect("ingress operator is described");
                assert!(
                    !d.sources.is_empty(),
                    "ingress operator `{}` must declare its web source key(s)",
                    op.name()
                );
            }
        }
        for d in DESCRIBED {
            if d.sources.is_empty() {
                continue;
            }
            let steps: Vec<serde_yaml::Value> = serde_yaml::from_str(d.example)
                .unwrap_or_else(|e| panic!("{}: example did not parse: {e}", d.name));
            let with = steps[0].get("with");
            let found = remote_sources_for(d.name, with);
            assert!(
                !found.is_empty(),
                "{}: `sources` {:?} resolved no remote URL on its example",
                d.name,
                d.sources
            );
        }
    }

    #[test]
    fn roles_in_any_build_describes_feature_gated_opendal_fetch_and_uv() {
        let opendal =
            roles_in_any_build("opendal_fetch@1").expect("opendal_fetch is described in any build");
        assert_eq!(opendal.name, "opendal_fetch");
        assert!(opendal.reads.is_empty());
        assert_eq!(opendal.writes.len(), 1);
        assert_eq!(opendal.writes[0].name, "to");
        assert_eq!(opendal.writes[0].kind, "file");
        assert_eq!(opendal.sources, &["from"]);

        let uv = roles_in_any_build("uv@1").expect("uv is described in any build");
        assert_eq!(uv.name, "uv");
        assert_eq!(uv.reads.len(), 1);
        assert_eq!(uv.reads[0].name, "reads");
        assert_eq!(uv.reads[0].kind, "any");
        assert!(uv.reads[0].list);
        assert_eq!(uv.writes.len(), 1);
        assert_eq!(uv.writes[0].name, "produces");
        assert_eq!(uv.writes[0].kind, "any");
        assert!(uv.writes[0].list);
        assert!(uv.sources.is_empty());

        assert!(roles_in_any_build("not_an_operator@1").is_none());
    }

    /// `parameters` is the `with:` schema with the role keys taken out of
    /// `properties` and `required`, and nothing else changed; each role is a key the
    /// schema describes, and its `list`, `required` and `min_items` are what the
    /// schema says of that key.
    #[test]
    fn every_operators_parameters_are_its_with_schema_less_its_roles() {
        let mut faults = Vec::new();
        for op in catalog_names() {
            let schema = with_schema(op).expect("every catalogue operator has a schema");
            let described = description(op).expect("every catalogue operator is described");
            let parameters = &described["parameters"];
            let roles: BTreeSet<&str> = roles_of(&described, "reads")
                .into_iter()
                .chain(roles_of(&described, "writes"))
                .map(|(name, _)| name)
                .collect();

            for direction in ["reads", "writes"] {
                for role in described[direction].as_array().expect("a list") {
                    let name = role["name"].as_str().expect("a name");
                    // A dotted name is a key inside each item of a list: walk to it.
                    let mut object = &schema;
                    let mut found = true;
                    let mut list = false;
                    let mut required_all = true;
                    let mut min_items = None;
                    for part in name.split('.') {
                        let Some(entry) = object["properties"].get(part) else {
                            found = false;
                            break;
                        };
                        required_all &= required(object).contains(part);
                        if entry["type"] == "array" {
                            if !list {
                                min_items = Some(entry["minItems"].as_u64().unwrap_or(0));
                            }
                            list = true;
                            object = &entry["items"];
                        } else {
                            object = entry;
                        }
                    }
                    if !found {
                        faults.push(format!(
                            "{op}: {direction} `{name}`, which its `with:` schema does not describe"
                        ));
                        continue;
                    }
                    let expected = (list, required_all, min_items);
                    let stated = (
                        role["list"].as_bool().unwrap_or(!list),
                        role["required"].as_bool().unwrap_or(!expected.1),
                        role["min_items"].as_u64(),
                    );
                    if stated != expected {
                        faults.push(format!(
                            "{op}: {direction} `{name}` states (list, required, min_items) \
                             {stated:?}, and its `with:` schema says {expected:?}"
                        ));
                    }
                }
            }

            let mut rebuilt = schema.clone();
            rebuilt["properties"]
                .as_object_mut()
                .expect("a schema has properties")
                .retain(|key, _| !roles.contains(key.as_str()));
            rebuilt["required"]
                .as_array_mut()
                .expect("a schema has required")
                .retain(|key| !roles.contains(key.as_str().unwrap_or_default()));
            if *parameters != rebuilt {
                faults.push(format!(
                    "{op}: `parameters` is not its `with:` schema less the roles {roles:?}:\n  \
                     parameters: {parameters}\n  expected:   {rebuilt}"
                ));
            }
        }
        fail_on(
            &faults,
            "an operator's `parameters` or roles disagree with its `with:` schema",
        );
    }

    #[test]
    fn umap_projects_parameters_keep_neighbors_whole_and_its_bound_names_a_read() {
        let described = description("umap_project").expect("umap_project is described");
        let properties = described["parameters"]["properties"]
            .as_object()
            .expect("`parameters` has properties");
        for role in ["input", "columns", "out", "fit"] {
            assert!(
                !properties.contains_key(role),
                "`{role}` is a role and stays in `parameters`: {properties:?}"
            );
        }
        let schema = with_schema("umap_project").expect("umap_project has a schema");
        assert_eq!(
            properties["neighbors"], schema["properties"]["neighbors"],
            "`neighbors` must reach `parameters` whole, its `default` and `x-at-most` with it"
        );
        let rows_of = properties["neighbors"]["x-at-most"]["rows_of"]
            .as_str()
            .expect("`x-at-most` names the key whose rows bound it");
        assert!(
            roles_of(&described, "reads").contains(&(rows_of, "file")),
            "`x-at-most` counts the rows of `{rows_of}`, which is no file the step reads"
        );

        let described = description("splink").expect("splink is described");
        for role in ["model", "out"] {
            assert!(
                described["parameters"]["properties"].get(role).is_none()
                    && !described["parameters"]["required"]
                        .as_array()
                        .expect("`required` is a list")
                        .contains(&json!(role)),
                "`{role}` is a role and stays in splink's `parameters`: {described}"
            );
        }
    }

    /// `x-ends` gives a number's range two words, for its low end and its high end,
    /// so a client can label a bar drawn over the range in arc's words rather than its
    /// own. The words follow each value's description: few neighbors read local
    /// structure and many global, and a small `min_dist` packs points where a large one
    /// spreads them.
    #[test]
    fn umap_projects_numbers_say_what_their_ends_mean() {
        let described = description("umap_project").expect("umap_project is described");
        let properties = &described["parameters"]["properties"];
        assert_eq!(
            properties["neighbors"]["x-ends"],
            json!(["local", "global"]),
            "{}",
            properties["neighbors"]
        );
        assert_eq!(
            properties["min_dist"]["x-ends"],
            json!(["packed", "spread"]),
            "{}",
            properties["min_dist"]
        );
    }

    /// `x-ends` is a label and says nothing about the value, so the `with:` check
    /// passes over it: a block that fits umap_project's schema, `x-ends` and all, has
    /// no fault.
    #[test]
    fn x_ends_is_an_annotation_the_checker_ignores() {
        assert!(IGNORED_KEYWORDS.contains(&"x-ends"));
        let schema = with_schema("umap_project").expect("umap_project has a with: schema");
        assert!(schema["properties"]["neighbors"].get("x-ends").is_some());
        let faults = check_with(
            "umap_project",
            &json!({"input": "i", "columns": ["a"], "out": "o", "neighbors": 5, "min_dist": 0.5}),
        )
        .expect("umap_project has a with: schema");
        assert!(faults.is_empty(), "{faults:?}");
    }

    /// Every name `assets()` records comes from a key the description lists in the
    /// same direction, with the kind the role states or any kind for `any`; and every
    /// role other than a column is one `assets()` records from when it is set. Read on
    /// every manifest built from the schema's keys at their probe values that manifest
    /// load admits, so each optional role is read set and unset, and `archive_extract`
    /// with `members` and with `pattern`. A file recorded under the directory a
    /// `directory` role names counts as that role: `archive_extract`'s `dest` with
    /// `members` set.
    #[test]
    fn every_operators_roles_are_the_keys_its_assets_record_from() {
        let mut faults = Vec::new();
        for op in catalog_names() {
            let schema = with_schema(op).expect("every catalogue operator has a schema");
            let described = description(op).expect("every catalogue operator is described");
            let keys = properties(&schema);
            let role_keys: BTreeSet<&str> = roles_of(&described, "reads")
                .into_iter()
                .chain(roles_of(&described, "writes"))
                .map(|(name, _)| name)
                .collect();
            let manifest = |mask: u32| -> Json {
                keys.iter()
                    .enumerate()
                    .filter(|(i, _)| mask & (1 << i) != 0)
                    .map(|(_, (k, p))| ((*k).clone(), probe(k, p)))
                    .collect::<serde_json::Map<_, _>>()
                    .into()
            };
            let mut every_role_set = false;
            for mask in 0..1u32 << keys.len() {
                let with = manifest(mask);
                let yaml: Value = serde_yaml::to_value(&with).expect("JSON converts to YAML");
                let Ok(assets) = resolve(op).expect("in the catalogue").assets(&yaml) else {
                    continue;
                };
                every_role_set |= role_keys.iter().all(|k| !values_at(&with, k).is_empty());
                for (direction, recorded) in
                    [("reads", &assets.reads), ("writes", &assets.produces)]
                {
                    let roles = roles_of(&described, direction);
                    let from = |name: &str, role: &str, role_kind: &str| -> bool {
                        let kind = kind_word(assets.kinds[name]);
                        let kind_holds = role_kind == "any" || role_kind == kind;
                        values_at(&with, role).into_iter().any(|at| match at {
                            Json::String(value) => {
                                (name == value && kind_holds)
                                    || (role_kind == "directory"
                                        && kind == "file"
                                        && name.starts_with(&format!(
                                            "{}/",
                                            value.trim_end_matches('/')
                                        )))
                            }
                            Json::Array(values) => kind_holds && values.iter().any(|v| v == name),
                            Json::Object(map) => kind_holds && map.values().any(|v| v == name),
                            _ => false,
                        })
                    };
                    for name in recorded {
                        if !roles.iter().any(|(role, kind)| from(name, role, kind)) {
                            faults.push(format!(
                                "{op}: `assets()` records `{name}` ({}) as {direction}, from no \
                                 key the description lists in `{direction}` with that kind; \
                                 manifest {with}",
                                kind_word(assets.kinds[name])
                            ));
                        }
                    }
                    for (role, kind) in &roles {
                        if *kind == "column" || values_at(&with, role).is_empty() {
                            continue;
                        }
                        if !recorded.iter().any(|name| from(name, role, kind)) {
                            faults.push(format!(
                                "{op}: `{role}` is listed in `{direction}`, and `assets()` \
                                 records nothing from it as {direction}; manifest {with}"
                            ));
                        }
                    }
                }
            }
            if !every_role_set {
                faults.push(format!(
                    "{op}: no manifest the configuration admits sets every role {role_keys:?}, \
                     so an optional role was never read against `assets()`"
                ));
            }
        }
        fail_on(
            &faults,
            "an operator's roles disagree with what its `assets()` records",
        );
    }

    /// The values a role's key names in `with`: the key's own value, or for a dotted
    /// key such as `tables.from`, the value at `from` in each item of `tables`.
    fn values_at<'w>(with: &'w Json, key: &str) -> Vec<&'w Json> {
        let mut at = vec![with];
        for part in key.split('.') {
            at = at
                .into_iter()
                .flat_map(|v| match v {
                    Json::Array(items) => items.iter().collect(),
                    other => vec![other],
                })
                .filter_map(|v| v.get(part))
                .collect();
        }
        at
    }

    const JSON_TYPES: [&str; 6] = ["string", "integer", "number", "boolean", "array", "object"];

    fn generic_value(json_type: &str) -> Json {
        match json_type {
            "string" => json!("probe"),
            "integer" => json!(3),
            "number" => json!(0.5),
            "boolean" => json!(true),
            "array" => json!(["probe"]),
            _ => json!({ "probe": "probe" }),
        }
    }

    /// Whether a schema typed `declared` admits a value of `json_type`: an integer is a
    /// number too.
    fn schema_admits(declared: &str, json_type: &str) -> bool {
        declared == json_type || (declared == "number" && json_type == "integer")
    }

    /// A key's schema type is the type its configuration admits it as. A manifest of
    /// every key at a value of its schema type is admitted; when it is not, the key at
    /// fault is found by giving it a value of each other type in turn. And a value of a
    /// type the schema does not admit is refused, inside a manifest that is otherwise
    /// admitted. A `null` is not probed: YAML writes an unset optional value that way,
    /// and serde reads it as unset.
    #[test]
    fn every_operators_schema_types_agree_with_what_its_configuration_admits() {
        let mut faults = Vec::new();
        for op in catalog_names() {
            let schema = with_schema(op).expect("every catalogue operator has a schema");
            let full = probe("", &schema);
            let full_admitted = admits(op, &full);
            if let Err(e) = &full_admitted {
                faults.push(format!(
                    "{op}: a manifest holding every key the schema names, each at a value of its \
                     schema type, is refused: {e}"
                ));
            }
            for (path, object) in schema_objects(&schema) {
                for (key, prop) in properties(object) {
                    let declared = prop["type"].as_str().unwrap_or_else(|| {
                        panic!("{op}: `{}` has no schema type", joined(&path, key))
                    });
                    let at = |value: Json| with_key_at(&full, &path, key, value);
                    if full_admitted.is_ok() {
                        for json_type in JSON_TYPES.iter().filter(|t| !schema_admits(declared, t)) {
                            if admits(op, &at(generic_value(json_type))).is_ok() {
                                faults.push(format!(
                                    "{op}: the schema types `{}` as {declared}, but the configuration \
                                     also admits it as {json_type} ({})",
                                    joined(&path, key),
                                    generic_value(json_type)
                                ));
                            }
                        }
                    } else {
                        let admitted_as: Vec<&str> = JSON_TYPES
                            .into_iter()
                            .filter(|t| admits(op, &at(generic_value(t))).is_ok())
                            .collect();
                        if !admitted_as.is_empty() {
                            faults.push(format!(
                                "{op}: the configuration refuses `{}` as the schema's {declared} ({}) \
                                 and admits it as {}",
                                joined(&path, key),
                                probe(key, prop),
                                admitted_as.join(" or ")
                            ));
                        }
                    }
                }
            }
        }
        fail_on(
            &faults,
            "a schema's type for a key disagrees with what its configuration admits",
        );
    }

    /// The operators that run a frozen Python script.
    const SCRIPT_OPERATORS: [&str; 9] = [
        "frictionless_validate",
        "splink",
        "ydf",
        "forecast",
        "recommend",
        "optimise",
        "dlt",
        "umap_project",
        "text_embed",
    ];

    /// Options a frozen script declares that no `with:` key reaches, each with the
    /// reason arc never passes it. Every run through arc takes the script's default for
    /// these, so none is a value an analyst could set and not see. None at present.
    const OPTIONS_ARC_NEVER_PASSES: &[(&str, &str, &str)] = &[];

    /// The argv a frozen-script operator's `run` hands `uv` for `with`, built by the
    /// function `run` calls, without spawning `uv`.
    fn script_invocation(op: &str, with: &Value, dir: &Path) -> Result<Vec<String>> {
        match op {
            "frictionless_validate" => {
                frictionless_validate_invocation(&FrictionlessValidateConfig::parse(with)?, dir)
            }
            "splink" => {
                let cfg = SplinkConfig::parse(with)?;
                cfg.validate()?;
                splink_invocation(&cfg, dir)
            }
            "ydf" => {
                let cfg = YdfConfig::parse(with)?;
                cfg.validate()?;
                ydf_invocation(&cfg, dir)
            }
            "forecast" => {
                let cfg = ForecastConfig::parse(with)?;
                cfg.validate()?;
                forecast_invocation(&cfg, dir)
            }
            "recommend" => {
                let cfg = RecommendConfig::parse(with)?;
                cfg.validate()?;
                recommend_invocation(&cfg, dir)
            }
            "optimise" => {
                let cfg = OptimiseConfig::parse(with)?;
                cfg.validate()?;
                optimise_invocation(&cfg, dir)
            }
            "dlt" => {
                let cfg = DltConfig::parse(with)?;
                let auth_file = cfg.auth.as_ref().map(|_| dir.join("probe_auth.json"));
                dlt_invocation(&cfg, dir, auth_file.as_deref())
            }
            "umap_project" => {
                let cfg = UmapProjectConfig::parse(with)?;
                cfg.validate()?;
                umap_project_invocation(&cfg, dir)
            }
            "text_embed" => {
                let cfg = TextEmbedConfig::parse(with)?;
                cfg.validate()?;
                // The extension and the model are declared inputs the invocation
                // refuses to go without, so put them where the manifest says.
                std::fs::write(dir.join(&cfg.extension), b"").unwrap();
                if let Some(model) = &cfg.model {
                    let model = dir.join(model);
                    std::fs::create_dir_all(&model).unwrap();
                    for part in MODEL_PARTS {
                        std::fs::write(model.join(part), b"").unwrap();
                    }
                }
                text_embed_invocation(&cfg, dir)
            }
            other => panic!("`{other}` is not a frozen-script operator"),
        }
    }

    /// One `add_argument(...)` call in a Python source.
    #[derive(Debug)]
    struct ScriptOption {
        flags: Vec<String>,
        required: bool,
        type_name: Option<String>,
        action: Option<String>,
        /// The text of its `default=`, as written.
        default: Option<String>,
        /// Its `dest=`, when it names one.
        dest: Option<String>,
    }

    /// Every `add_argument(...)` call in a Python source, found past comments and
    /// string literals, so a call that is only mentioned is not read as one.
    fn script_options(source: &str) -> Vec<ScriptOption> {
        let s = source.as_bytes();
        let mut options = Vec::new();
        let mut i = 0;
        while i < s.len() {
            match s[i] {
                b'#' => i = skip_comment(s, i),
                b'"' | b'\'' => i = skip_string(s, i),
                c if c.is_ascii_alphabetic() || c == b'_' => {
                    let start = i;
                    while i < s.len() && (s[i].is_ascii_alphanumeric() || s[i] == b'_') {
                        i += 1;
                    }
                    let mut open = i;
                    while open < s.len() && s[open].is_ascii_whitespace() {
                        open += 1;
                    }
                    if &source[start..i] == "add_argument" && s.get(open) == Some(&b'(') {
                        let (arguments, end) = call_arguments(source, open);
                        options.push(script_option(&arguments));
                        i = end;
                    }
                }
                _ => i += 1,
            }
        }
        options
    }

    fn skip_comment(s: &[u8], mut i: usize) -> usize {
        while i < s.len() && s[i] != b'\n' {
            i += 1;
        }
        i
    }

    /// The index just past the string literal whose opening quote is at `i`.
    fn skip_string(s: &[u8], i: usize) -> usize {
        let quote = s[i];
        let triple = s.get(i..i + 3) == Some(&[quote; 3][..]);
        let mut j = if triple { i + 3 } else { i + 1 };
        while j < s.len() {
            if s[j] == b'\\' {
                j += 2;
            } else if triple && s.get(j..j + 3) == Some(&[quote; 3][..]) {
                return j + 3;
            } else if !triple && s[j] == quote {
                return j + 1;
            } else {
                j += 1;
            }
        }
        s.len()
    }

    /// The top-level arguments of the call whose `(` is at `open`, and the index just
    /// past its `)`.
    fn call_arguments(source: &str, open: usize) -> (Vec<&str>, usize) {
        let s = source.as_bytes();
        let mut arguments = Vec::new();
        let mut depth = 0;
        let mut start = open + 1;
        let mut i = open + 1;
        while i < s.len() {
            match s[i] {
                b'#' => i = skip_comment(s, i),
                b'"' | b'\'' => i = skip_string(s, i),
                b'(' | b'[' | b'{' => {
                    depth += 1;
                    i += 1;
                }
                b')' if depth == 0 => {
                    arguments.push(source[start..i].trim());
                    arguments.retain(|a| !a.is_empty());
                    return (arguments, i + 1);
                }
                b')' | b']' | b'}' => {
                    depth -= 1;
                    i += 1;
                }
                b',' if depth == 0 => {
                    arguments.push(source[start..i].trim());
                    start = i + 1;
                    i += 1;
                }
                _ => i += 1,
            }
        }
        panic!("an add_argument call at byte {open} never closes")
    }

    fn script_option(arguments: &[&str]) -> ScriptOption {
        let mut option = ScriptOption {
            flags: Vec::new(),
            required: false,
            type_name: None,
            action: None,
            default: None,
            dest: None,
        };
        for argument in arguments {
            let keyword = argument.find('=').filter(|&at| {
                let name = argument[..at].trim();
                !name.is_empty()
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    && !argument[at + 1..].starts_with('=')
            });
            match keyword {
                None => option
                    .flags
                    .push(string_literal(argument).unwrap_or_else(|| argument.to_string())),
                Some(at) => {
                    let value = argument[at + 1..].trim();
                    match argument[..at].trim() {
                        "required" => option.required = value == "True",
                        "type" => option.type_name = Some(value.to_string()),
                        "action" => option.action = string_literal(value),
                        "default" => option.default = Some(value.to_string()),
                        "dest" => option.dest = string_literal(value),
                        _ => {}
                    }
                }
            }
        }
        option
    }

    fn string_literal(text: &str) -> Option<String> {
        let text = text
            .trim()
            .trim_start_matches(|c: char| "rRbBuUfF".contains(c));
        ["\"\"\"", "'''", "\"", "'"].iter().find_map(|quote| {
            text.strip_prefix(quote)
                .and_then(|t| t.strip_suffix(quote))
                .map(String::from)
        })
    }

    /// The schema type an option's values arrive as, and its items' type for an
    /// option that collects a list.
    fn argparse_schema_type(
        option: &ScriptOption,
    ) -> std::result::Result<(&'static str, Option<&'static str>), String> {
        let scalar = match option.type_name.as_deref() {
            None | Some("str") => "string",
            Some("int") => "integer",
            Some("float") => "number",
            Some(other) => return Err(format!("argparse type `{other}`")),
        };
        match option.action.as_deref() {
            None | Some("store") => Ok((scalar, None)),
            Some("append") | Some("extend") => Ok(("array", Some(scalar))),
            Some("store_true") | Some("store_false") => Ok(("boolean", None)),
            Some(other) => Err(format!("argparse action `{other}`")),
        }
    }

    /// The strings a key's probe value reaches the argv as.
    fn rendered(value: &Json) -> Vec<String> {
        match value {
            Json::String(s) => vec![s.clone()],
            Json::Number(n) => vec![n.to_string()],
            Json::Bool(b) => vec![b.to_string()],
            Json::Array(items) => items.iter().flat_map(rendered).collect(),
            Json::Object(fields) => fields.values().flat_map(rendered).collect(),
            _ => Vec::new(),
        }
    }

    /// Whether an argv value carries a probe: as given, or as a path under the
    /// protocol directory.
    fn carries(argument: &str, probe: &str) -> bool {
        // `ROLE=PATH` carries the role and the path it joins.
        let part_carries = |a: &str| a == probe || Path::new(a).ends_with(probe);
        part_carries(argument)
            || argument
                .split_once('=')
                .is_some_and(|(left, right)| part_carries(left) || part_carries(right))
    }

    /// A frozen-script operator's step, built as far as the argv its `run` hands `uv`:
    /// the source of the script that argv names, and each option the argv passes with
    /// every value that follows it.
    struct ScriptCall {
        source: String,
        passed: BTreeMap<String, Vec<String>>,
    }

    fn script_call(op: &str, with: &Json) -> std::result::Result<ScriptCall, String> {
        let with: Value = serde_yaml::to_value(with).expect("a JSON value converts to YAML");
        let dir = tempfile::tempdir().unwrap();
        let argv = script_invocation(op, &with, dir.path())
            .map_err(|e| format!("the manifest is refused: {e}"))?;
        let [run, script_flag, script, tail @ ..] = argv.as_slice() else {
            return Err(format!("the argv is too short to name a script: {argv:?}"));
        };
        if (run.as_str(), script_flag.as_str()) != ("run", "--script") {
            return Err(format!("the argv does not run a script: {argv:?}"));
        }
        let source = std::fs::read_to_string(script)
            .unwrap_or_else(|e| panic!("{op}: reading the script the argv names, {script}: {e}"));
        let mut passed: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut current = None;
        for argument in tail {
            if argument.starts_with("--") {
                // `--flag=value` carries its one value with it.
                let (flag, value) = match argument.split_once('=') {
                    Some((flag, value)) => (flag, Some(value.to_string())),
                    None => (argument.as_str(), None),
                };
                passed.entry(flag.to_string()).or_default().extend(value);
                current = Some(flag);
            } else if let Some(option) = current {
                passed.get_mut(option).unwrap().push(argument.clone());
            } else {
                return Err(format!("the argv passes {argument:?} ahead of any option"));
            }
        }
        Ok(ScriptCall { source, passed })
    }

    /// The manifests that together carry every key of `schema`. One manifest of every
    /// key, unless the schema names keys a manifest may not set together
    /// (`x-at-most-one-of`): then each such key gets a manifest of its own, the others
    /// left out.
    fn manifests_covering_every_key(schema: &Json) -> Vec<Json> {
        let first = probe("", schema);
        let mut manifests = vec![first.clone()];
        let exclusive: Vec<&str> = schema["x-at-most-one-of"]
            .as_array()
            .map(|keys| keys.iter().filter_map(Json::as_str).collect())
            .unwrap_or_default();
        for other in exclusive.iter().skip(1) {
            let mut manifest = first.clone();
            manifest
                .as_object_mut()
                .unwrap()
                .remove(*exclusive.first().unwrap());
            manifest[*other] = probe(other, &schema["properties"][*other]);
            manifests.push(manifest);
        }
        manifests
    }

    /// A key a frozen script's options are read against.
    struct ScriptKey<'s> {
        /// The key, dotted when it is inside an object (`expect_total.path`).
        name: String,
        schema: &'s Json,
        /// Whether the object holding it requires it.
        required_here: bool,
        /// Whether every step's `with:` holds it: required at every level.
        required: bool,
    }

    /// The keys a frozen script's options are read against: each top-level key, and in
    /// place of a key whose value is an object of named keys (`dlt`'s `expect_total`,
    /// which reaches the script as one option per key), each of its keys, dotted.
    fn script_keys(schema: &Json) -> Vec<ScriptKey<'_>> {
        let top = required(schema);
        let mut keys = Vec::new();
        for (key, prop) in properties(schema) {
            if prop.get("properties").is_some() {
                let inner = required(prop);
                for (k, p) in properties(prop) {
                    keys.push(ScriptKey {
                        name: joined(key, k),
                        schema: p,
                        required_here: inner.contains(k),
                        required: top.contains(key) && inner.contains(k),
                    });
                }
            } else {
                keys.push(ScriptKey {
                    name: key.clone(),
                    schema: prop,
                    required_here: top.contains(key),
                    required: top.contains(key),
                });
            }
        }
        keys
    }

    /// The value at a dotted key of `with`, if `with` holds it.
    fn value_at_key<'w>(with: &'w Json, key: &str) -> Option<&'w Json> {
        with.pointer(&format!("/{}", key.replace('.', "/")))
    }

    /// Which option each schema key reaches in `call`, the step built from `full`, by
    /// option: the one whose values carry the key's probe value, or, for an object
    /// passed whole, the one whose single value is that object as JSON (`dlt`'s
    /// `source` as `--source-json`). A key is found by the value it carries, so a flag
    /// that carries none would need this extended; no key reaches one. The faults name
    /// each key that cannot be found.
    fn options_keys_reach(
        schema: &Json,
        full: &Json,
        call: &ScriptCall,
    ) -> (BTreeMap<String, String>, Vec<String>) {
        let mut key_of = BTreeMap::new();
        let mut faults = Vec::new();
        let mut seen = BTreeSet::new();
        for ScriptKey { name: key, .. } in script_keys(schema) {
            // A key the manifest leaves out (one of `x-at-most-one-of`'s others) reaches
            // nothing in this call; another call carries it.
            let Some(value) = value_at_key(full, &key) else {
                continue;
            };
            // `dlt`'s `auth` intentionally never puts its fields or resolved secrets in argv;
            // it hands the script a mode-0600 file via `--auth-file`.
            if key == "auth" && call.passed.contains_key("--auth-file") {
                key_of.insert("--auth-file".to_string(), key.clone());
                continue;
            }
            let values = rendered(value);
            if values.is_empty() || !values.iter().all(|v| seen.insert(v.clone())) {
                faults.push(format!(
                    "`{key}`'s probe value {value} cannot be told apart in the argv"
                ));
                continue;
            }
            let as_json = |given: &[String]| {
                value.is_object()
                    && matches!(given, [one] if serde_json::from_str::<Json>(one).ok().as_ref() == Some(value))
            };
            let reached = call.passed.iter().find(|(_, given)| {
                values.iter().all(|v| given.iter().any(|a| carries(a, v))) || as_json(given)
            });
            match reached {
                Some((option, _)) => {
                    key_of.insert(option.clone(), key.clone());
                }
                None => faults.push(format!(
                    "the schema's `{key}` reaches the script as no option — a manifest setting it \
                     to {value} passes {:?}",
                    call.passed
                )),
            }
        }
        (key_of, faults)
    }

    /// The value an option takes when the argv leaves it out, as JSON, `null` for none:
    /// its `default=`, or argparse's own without one — `False` for `store_true`, `True`
    /// for `store_false`. `Err` names a `default=` this reader cannot evaluate.
    fn script_default(option: &ScriptOption, source: &str) -> std::result::Result<Json, String> {
        match option.default.as_deref() {
            Some(text) => python_value(text, source, 0),
            None => Ok(match option.action.as_deref() {
                Some("store_true") => json!(false),
                Some("store_false") => json!(true),
                _ => Json::Null,
            }),
        }
    }

    /// A Python literal as JSON — `None`, `True`, `False`, a number or a string — or a
    /// name `source` assigns once at module level, read through to the literal it holds.
    fn python_value(text: &str, source: &str, depth: usize) -> std::result::Result<Json, String> {
        let text = text.trim();
        match text {
            "None" => return Ok(Json::Null),
            "True" => return Ok(json!(true)),
            "False" => return Ok(json!(false)),
            _ => {}
        }
        if let Some(literal) = string_literal(text) {
            return Ok(Json::String(literal));
        }
        if let Ok(number) = serde_json::from_str::<serde_json::Number>(&text.replace('_', "")) {
            return Ok(Json::Number(number));
        }
        let is_name = text.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !is_name || depth > 8 {
            return Err(format!(
                "`{text}` is not a literal or a name this check can read"
            ));
        }
        let assigned: Vec<&str> = source
            .lines()
            .filter_map(|line| module_assignment(line, text))
            .collect();
        match assigned.as_slice() {
            [value] => python_value(value, source, depth + 1),
            [] => Err(format!(
                "the script assigns `{text}` nowhere at module level"
            )),
            _ => Err(format!(
                "the script assigns `{text}` {} times at module level",
                assigned.len()
            )),
        }
    }

    /// The value `line` assigns to `name` at module level — at column 0, annotated or
    /// not — less any trailing comment.
    fn module_assignment<'s>(line: &'s str, name: &str) -> Option<&'s str> {
        let rest = line.strip_prefix(name)?.trim_start();
        let rest = match rest.strip_prefix(':') {
            Some(annotated) => &annotated[annotated.find('=')?..],
            None => rest,
        };
        let value = rest.strip_prefix('=').filter(|v| !v.starts_with('='))?;
        let s = value.as_bytes();
        let mut i = 0;
        while i < s.len() && s[i] != b'#' {
            i = if s[i] == b'"' || s[i] == b'\'' {
                skip_string(s, i)
            } else {
                i + 1
            };
        }
        Some(value[..i].trim())
    }

    /// The value an option takes from the argv, as JSON of its argparse type.
    fn argv_value(option: Option<&ScriptOption>, values: &[String]) -> Json {
        let scalar = |v: &String| match option.and_then(|o| o.type_name.as_deref()) {
            Some("int") | Some("float") => serde_json::from_str(v).unwrap_or(json!(v)),
            _ => json!(v),
        };
        match values {
            [] => json!(true),
            [one] => scalar(one),
            many => many.iter().map(scalar).collect(),
        }
    }

    /// The attribute an option's parsed value is held under: its `dest=`, or else its
    /// first long flag less the leading `--`, with each `-` turned to `_`.
    fn option_dest(option: &ScriptOption) -> Option<String> {
        option.dest.clone().or_else(|| {
            option
                .flags
                .iter()
                .find_map(|flag| flag.strip_prefix("--"))
                .map(|flag| flag.replace('-', "_"))
        })
    }

    /// `source` with each comment and string literal blanked to spaces, its newlines
    /// kept, so an offset into it is the same offset into `source`.
    fn code_only(source: &str) -> String {
        let s = source.as_bytes();
        let mut out = s.to_vec();
        let mut i = 0;
        while i < s.len() {
            let end = match s[i] {
                b'#' => skip_comment(s, i),
                b'"' | b'\'' => skip_string(s, i),
                _ => {
                    i += 1;
                    continue;
                }
            };
            for byte in &mut out[i..end] {
                if *byte != b'\n' {
                    *byte = b' ';
                }
            }
            i = end;
        }
        String::from_utf8(out).expect("blanking whole literals and comments keeps UTF-8")
    }

    fn is_ident(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || byte == b'_'
    }

    /// Where the word `word` starts in `text`, each time it stands alone.
    fn word_at(text: &str, word: &str) -> Vec<usize> {
        let s = text.as_bytes();
        text.match_indices(word)
            .map(|(at, _)| at)
            .filter(|&at| {
                (at == 0 || !is_ident(s[at - 1]))
                    && s.get(at + word.len()).is_none_or(|&b| !is_ident(b))
            })
            .collect()
    }

    /// The end of the operand that starts at `from` in `code`, before `limit`: the
    /// first `,`, `:` or closing bracket outside the brackets it opens, or a following
    /// `if`, `else`, `and` or `or`. Line breaks inside a logical line are spaces.
    fn operand_end(code: &str, from: usize, limit: usize) -> usize {
        let s = code.as_bytes();
        let mut depth = 0;
        let mut i = from;
        while i < limit {
            match s[i] {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' if depth == 0 => return i,
                b')' | b']' | b'}' => depth -= 1,
                b',' | b':' if depth == 0 => return i,
                b if depth == 0 && is_ident(b) && (i == 0 || !is_ident(s[i - 1])) => {
                    let len = s[i..].iter().take_while(|&&b| is_ident(b)).count();
                    if ["if", "else", "and", "or"].contains(&&code[i..i + len]) {
                        return i;
                    }
                    i += len;
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
        limit
    }

    /// Each logical line of `code` as a span: one ends at a line break outside
    /// brackets that no `\` continues.
    fn logical_lines(code: &str) -> Vec<(usize, usize)> {
        let s = code.as_bytes();
        let (mut lines, mut start, mut depth) = (Vec::new(), 0, 0i32);
        for (i, &b) in s.iter().enumerate() {
            match b {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth = (depth - 1).max(0),
                b'\n' if depth == 0 && (i == 0 || s[i - 1] != b'\\') => {
                    lines.push((start, i));
                    start = i + 1;
                }
                _ => {}
            }
        }
        lines.push((start, s.len()));
        lines
    }

    /// The offset of the first `:` in `text` outside brackets.
    fn top_level_colon(text: &str) -> Option<usize> {
        let mut depth = 0;
        for (i, b) in text.bytes().enumerate() {
            match b {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth -= 1,
                b':' if depth == 0 => return Some(i),
                _ => {}
            }
        }
        None
    }

    /// The names a script binds to the namespace `parse_args` returns: each name
    /// assigned from a call of a function whose name ends in `parse_args`, so a helper
    /// such as `_parse_args(argv)` that returns the namespace counts.
    fn parsed_namespaces(code: &str) -> Vec<String> {
        let assignment = regex::Regex::new(
            r"(?m)^[ \t]*([A-Za-z_][A-Za-z0-9_]*)[ \t]*(?::[^=\n]*)?=[ \t]*[A-Za-z0-9_.]*parse_args[ \t]*\(",
        )
        .expect("the pattern compiles");
        let mut names: Vec<String> = assignment
            .captures_iter(code)
            .map(|c| c[1].to_string())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// One place a script's body reads an option's parsed value.
    #[derive(Debug, PartialEq)]
    enum ParsedRead {
        /// The value as parsed.
        AsParsed,
        /// `ns.dest or <fallback>`: the fallback, whenever the parsed value is falsy.
        Or(String),
        /// `<present> if ns.dest else <absent>` (`when_falsy`), or
        /// `<present> if ns.dest is not None else <absent>`: `absent` when the parsed
        /// value is falsy, or `None`.
        Conditional { absent: String, when_falsy: bool },
        /// A read whose value when the option is absent this check cannot work out,
        /// with the line that makes it.
        Unread(String),
    }

    /// Each place `source`'s body reads the parsed value held as `dest`, past comments
    /// and strings, and through a name the value is bound to (`delay =
    /// args.page_delay_seconds`) within that name's block. A fallback is any read that
    /// takes a value of its own where the parsed one is absent or falsy: `or`, a
    /// conditional expression, or an `if` that branches on it, with an `else`, or on
    /// the value being absent. Those this check cannot place are faults: an `if` that
    /// branches on it, an assignment to it or its name, the namespace read by name
    /// (`getattr`, `setattr`, `vars`) or handed whole to other code, and a
    /// `set_defaults` call. A read in any other form is a read of the value as parsed.
    fn parsed_reads(source: &str, dest: &str) -> Vec<ParsedRead> {
        let code = code_only(source);
        let lines = logical_lines(&code);
        let shown = |at: usize| {
            let (start, end) = lines[lines.partition_point(|&(_, end)| end < at)];
            source[start..end]
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        let mut reads = Vec::new();
        let namespaces = parsed_namespaces(&code);
        if namespaces.is_empty() {
            reads.push(ParsedRead::Unread(
                "the script binds no name to what parse_args returns".to_string(),
            ));
        }
        if let Some(&at) = word_at(&code, "set_defaults").first() {
            reads.push(ParsedRead::Unread(shown(at)));
        }
        // Reads are found across the whole script: a binding may sit in an `if` or `try`
        // block, or at module level under a `main()` that reads it.
        let by_name_call = regex::Regex::new(r"\b(?:getattr|setattr|delattr|vars)\s*\($")
            .expect("the pattern compiles");
        for ns in &namespaces {
            let by_name = regex::Regex::new(&format!(
                r"\b(?:getattr|setattr|delattr|vars)\s*\(\s*{}\b",
                regex::escape(ns)
            ))
            .expect("the pattern compiles");
            if let Some(found) = by_name.find(&code) {
                reads.push(ParsedRead::Unread(shown(found.start())));
            }
            // The namespace handed whole to other code, which may read any value. A
            // binding of it, a keyword argument, a `*args` parameter and a parameter
            // of a `def` that shares its name are not.
            for at in word_at(&code, ns) {
                let before = code[..at].trim_end();
                let after = code[at + ns.len()..].trim_start();
                let k = lines.partition_point(|&(_, end)| end < at);
                let statement = code[lines[k].0..lines[k].1].trim_start();
                let assigned = after.starts_with('=') && !after.starts_with("==");
                let binding = assigned && code[lines[k].0..at].trim().is_empty();
                let keyword = assigned && (before.ends_with('(') || before.ends_with(','));
                let parameter = before.ends_with('*')
                    || ((statement.starts_with("def ") || statement.starts_with("async def "))
                        && at < lines[k].0 + code[lines[k].0..lines[k].1].rfind(')').unwrap_or(0));
                if !before.ends_with('.')
                    && !after.starts_with('.')
                    && !binding
                    && !keyword
                    && !parameter
                    && !by_name_call.is_match(before)
                {
                    reads.push(ParsedRead::Unread(shown(at)));
                }
            }
            let read = regex::Regex::new(&format!(
                r"\b{}[ \t]*\.[ \t]*{}\b",
                regex::escape(ns),
                regex::escape(dest)
            ))
            .expect("the pattern compiles");
            let found = read
                .find_iter(&code)
                .map(|m| (m.start(), m.end()))
                .collect();
            let read_text = format!("{ns}.{dest}");
            reads_at(&code, source, &lines, &read_text, found, 0, &mut reads);
        }
        reads
    }

    /// `text` less a trailing `#` comment, read past string literals.
    fn without_comment(text: &str) -> &str {
        let s = text.as_bytes();
        let mut i = 0;
        while i < s.len() && s[i] != b'#' {
            i = if s[i] == b'"' || s[i] == b'\'' {
                skip_string(s, i)
            } else {
                i + 1
            };
        }
        text[..i.min(s.len())].trim_end()
    }

    /// Whether `between`, the code from the end of a read to a following `if`, keeps
    /// the read inside that conditional's first branch: it never leaves for a bracket
    /// the `if` is outside of, and has no `,` or `:` at the `if`'s own level.
    fn in_first_branch(between: &str) -> bool {
        let mut depth = 0i32;
        let mut lowest = 0;
        let mut separated_at = Vec::new();
        for b in between.bytes() {
            match b {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    depth -= 1;
                    lowest = lowest.min(depth);
                }
                b',' | b':' => separated_at.push(depth),
                _ => {}
            }
        }
        depth == lowest && !separated_at.contains(&depth)
    }

    /// The logical line of the `def` whose body holds line `k`, if any.
    fn enclosing_def(code: &str, lines: &[(usize, usize)], k: usize) -> Option<usize> {
        let mut level = indent(code, lines[k]);
        for j in (0..k).rev() {
            let text = code[lines[j].0..lines[j].1].trim_start();
            if text.is_empty() || indent(code, lines[j]) >= level {
                continue;
            }
            if text.starts_with("def ") || text.starts_with("async def ") {
                return Some(j);
            }
            level = indent(code, lines[j]);
        }
        None
    }

    /// The indent of the logical line `line`.
    fn indent(code: &str, line: (usize, usize)) -> usize {
        code[line.0..line.1]
            .bytes()
            .take_while(|b| *b == b' ' || *b == b'\t')
            .count()
    }

    /// Each read in `found`, spans of `code` reading `read_text`, classified into
    /// `reads`; a read that binds the value to a name is followed through that name.
    fn reads_at(
        code: &str,
        source: &str,
        lines: &[(usize, usize)],
        read_text: &str,
        found: Vec<(usize, usize)>,
        depth: usize,
        reads: &mut Vec<ParsedRead>,
    ) {
        let squashed = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let assigns = regex::Regex::new(r"^(?:[-+*/%|&^@]|//|\*\*|<<|>>)?=(?:[^=]|$)")
            .expect("the pattern compiles");
        let alias = regex::Regex::new(&format!(
            r"^([A-Za-z_][A-Za-z0-9_]*) ?(?::[^=]*)?= ?{}$",
            regex::escape(read_text)
        ))
        .expect("the pattern compiles");
        for (start, end) in found {
            let k = lines.partition_point(|&(_, line_end)| line_end < start);
            let (ls, le) = lines[k];
            let line = &code[ls..le];
            let shown = squashed(&source[ls..le]);
            let after = code[end..le].trim_start_matches(|c: char| c.is_whitespace() || c == '\\');
            let after_at = le - after.len();
            if assigns.is_match(after) {
                let before = code[ls..start].trim_end();
                // A keyword argument named as the bound name is no read of it.
                if !(depth > 0 && (before.ends_with('(') || before.ends_with(','))) {
                    reads.push(ParsedRead::Unread(shown));
                }
                continue;
            }
            if word_at(after, "or").first() == Some(&0) {
                let from = after_at + 2;
                let to = operand_end(code, from, le);
                reads.push(ParsedRead::Or(squashed(without_comment(&source[from..to]))));
                continue;
            }
            // The value bound to a name: follow the name through the function it is
            // bound in, or the rest of the module when it is bound at module level.
            if let Some(name) = alias.captures(&squashed(line)).map(|c| c[1].to_string()) {
                if depth >= 3 {
                    reads.push(ParsedRead::Unread(shown));
                    continue;
                }
                let scope_end = enclosing_def(code, lines, k).map_or(code.len(), |def| {
                    let block = indent(code, lines[def]);
                    lines[def + 1..]
                        .iter()
                        .find(|&&l| !code[l.0..l.1].trim().is_empty() && indent(code, l) <= block)
                        .map_or(code.len(), |l| l.0)
                });
                let named = word_at(&code[le..scope_end], &name)
                    .into_iter()
                    .map(|at| le + at)
                    .filter(|&at| !code[..at].ends_with('.'))
                    .map(|at| (at, at + name.len()))
                    .collect();
                reads_at(code, source, lines, &name, named, depth + 1, reads);
                continue;
            }
            let statement = line.trim_start();
            let head = ["if ", "elif ", "while "]
                .iter()
                .find(|head| statement.starts_with(*head));
            let mut expression_from = ls;
            if let Some(head) = head {
                let test_from = le - statement.len() + head.len();
                let colon = top_level_colon(&code[test_from..le]).map(|c| test_from + c);
                if colon.is_none_or(|colon| start < colon) {
                    let mut test = squashed(&code[test_from..colon.unwrap_or(le)]);
                    while test.starts_with('(') && test.ends_with(')') {
                        test = test[1..test.len() - 1].trim().to_string();
                    }
                    let absent = [format!("{read_text} is None"), format!("not {read_text}")];
                    let present = [read_text.to_string(), format!("{read_text} is not None")];
                    let block = indent(code, (ls, le));
                    let has_else = lines[k + 1..]
                        .iter()
                        .find(|&&l| !code[l.0..l.1].trim().is_empty() && indent(code, l) <= block)
                        .is_some_and(|&l| {
                            indent(code, l) == block && {
                                let next = code[l.0..l.1].trim_start();
                                word_at(next, "else").first() == Some(&0)
                                    || word_at(next, "elif").first() == Some(&0)
                            }
                        });
                    // A presence test whose body assigns from the value, after a default
                    // was set before it, is an if/else in another spelling.
                    let body_assigns = {
                        let from_value = regex::Regex::new(&format!(
                            r"^[A-Za-z_][A-Za-z0-9_.]* ?(?::[^=]*)?= ?[^=].*\b{}\b",
                            regex::escape(read_text)
                        ))
                        .expect("the pattern compiles");
                        let one_line = colon.map(|c| &code[c + 1..le]);
                        let body = lines[k + 1..]
                            .iter()
                            .take_while(|&&l| {
                                code[l.0..l.1].trim().is_empty() || indent(code, l) > block
                            })
                            .map(|&l| &code[l.0..l.1]);
                        one_line
                            .into_iter()
                            .chain(body)
                            .any(|text| from_value.is_match(&squashed(text)))
                    };
                    if absent.contains(&test)
                        || (present.contains(&test) && (has_else || body_assigns))
                    {
                        reads.push(ParsedRead::Unread(shown));
                    } else {
                        reads.push(ParsedRead::AsParsed);
                    }
                    continue;
                }
                expression_from = colon.map_or(le, |c| c + 1);
            }
            let guards = |test: &str| {
                let test = squashed(test);
                if test == read_text {
                    Some(true)
                } else if test == format!("{read_text} is not None") {
                    Some(false)
                } else {
                    None
                }
            };
            // A read in a conditional's test: its `else` is the value taken when absent.
            let if_before = word_at(&code[expression_from..start], "if").last().copied();
            let else_after = word_at(&code[end..le], "else").first().copied();
            if let (Some(if_at), Some(else_at)) = (if_before, else_after) {
                let from = end + else_at + 4;
                let to = operand_end(code, from, le);
                let absent = squashed(without_comment(&source[from..to]));
                match guards(&code[expression_from + if_at + 2..end + else_at]) {
                    Some(when_falsy) => reads.push(ParsedRead::Conditional { absent, when_falsy }),
                    None => reads.push(ParsedRead::Unread(shown)),
                }
                continue;
            }
            // A read in a conditional's first branch, guarded by a test of the value: the
            // read in the test stands for it.
            let if_after = word_at(&code[end..le], "if").first().map(|at| end + at);
            if let Some(if_at) = if_after {
                let else_at = word_at(&code[if_at..le], "else")
                    .first()
                    .map(|at| if_at + at);
                if in_first_branch(&code[end..if_at])
                    && else_at.is_some_and(|else_at| guards(&code[if_at + 2..else_at]).is_some())
                {
                    continue;
                }
            }
            reads.push(ParsedRead::AsParsed);
        }
    }

    /// Whether Python reads `value` as false.
    fn python_falsy(value: &Json) -> bool {
        match value {
            Json::Null => true,
            Json::Bool(b) => !b,
            Json::Number(n) => n.as_f64() == Some(0.0),
            Json::String(s) => s.is_empty(),
            Json::Array(items) => items.is_empty(),
            Json::Object(fields) => fields.is_empty(),
        }
    }

    /// The value `read` takes where the option's parsed value is `parsed`, and how;
    /// `Err` says why it cannot be worked out.
    fn value_read(
        read: &ParsedRead,
        parsed: &Json,
        source: &str,
    ) -> std::result::Result<Option<(Json, String)>, String> {
        let fallback = |text: &str, how: String| {
            python_value(text, source, 0)
                .map(|value| Some((value, how)))
                .map_err(|e| format!("its fallback {text} cannot be read: {e}"))
        };
        match read {
            ParsedRead::AsParsed => Ok(None),
            ParsedRead::Or(text) if python_falsy(parsed) => {
                fallback(text, format!("the script's `or {text}`"))
            }
            ParsedRead::Conditional { absent, when_falsy }
                if (*when_falsy && python_falsy(parsed)) || parsed.is_null() =>
            {
                fallback(absent, format!("the script's `else {absent}`"))
            }
            ParsedRead::Or(_) | ParsedRead::Conditional { .. } => Ok(None),
            ParsedRead::Unread(line) => Err(format!(
                "the script reads it in `{line}`, which takes a value this check cannot work out"
            )),
        }
    }

    /// A fallback a script's body takes for an absent value is read as the value the
    /// step takes, and a read whose value cannot be worked out is named.
    #[test]
    fn parsed_reads_find_each_fallback_a_script_body_takes() {
        let source = r#"
SAMPLE = 5
def _parse_args(argv):
    p = argparse.ArgumentParser()
    p.add_argument("--sample", type=int, default=0)
    return p.parse_args(argv)

def main(argv=None):
    a = _parse_args(argv)
    # a.sample or 9 in a comment is no read
    print("a.sample or 9 in a string is no read")
    run(a.sample or 5)  # a trailing comment
    run(a.sample or SAMPLE, a.other or 7)
    fit = Path(a.sample) if a.sample else None
    fit = Path(a.sample) if a.sample is not None else 3
    fit = 1 if a.sample > 2 else 2
    if a.sample is None:
        a.sample = 5
    if a.sample:
        pass
    if (not a.sample): n = 5
    if a.sample is not None:
        n = a.sample
    else:
        n = 5
    wrapped = (
        a.sample
        or 6
    )
    held = (
        Path(a.sample)
        if a.sample
        else 4
    )
    size = a.sample
    run(size, size=1)
    if size > 3:
        pass
    total = size or 8
    named = a.sample or "a#b"  # a comment
    named = a.sample if a.sample else r"c"
    run(a.sample, Path(a.sample) if a.sample is not None else 9)
    getattr(a, "sample", 5)
    helper(a)
    m = 5
    if a.sample:
        m = a.sample
    try:
        kept = a.sample
    finally:
        pass
    total = kept or 11

def later(*a, **kwargs):
    return a

if __name__ == "__main__":
    if sys.argv:
        a = _parse_args(None)
    else:
        a = _parse_args([])
    run(a.sample or 12)
"#;
        assert_eq!(
            parsed_reads(source, "sample"),
            [
                ParsedRead::Unread(r#"getattr(a, "sample", 5)"#.to_string()),
                ParsedRead::Unread("helper(a)".to_string()),
                // Another function's parameter that shares the name fails closed.
                ParsedRead::Unread("return a".to_string()),
                ParsedRead::Or("5".to_string()),
                ParsedRead::Or("SAMPLE".to_string()),
                ParsedRead::Conditional {
                    absent: "None".to_string(),
                    when_falsy: true
                },
                ParsedRead::Conditional {
                    absent: "3".to_string(),
                    when_falsy: false
                },
                ParsedRead::Unread("fit = 1 if a.sample > 2 else 2".to_string()),
                ParsedRead::Unread("if a.sample is None:".to_string()),
                ParsedRead::Unread("a.sample = 5".to_string()),
                ParsedRead::AsParsed,
                ParsedRead::Unread("if (not a.sample): n = 5".to_string()),
                ParsedRead::Unread("if a.sample is not None:".to_string()),
                // `n`, bound to the value, is set again in the `else`.
                ParsedRead::Unread("n = 5".to_string()),
                ParsedRead::Or("6".to_string()),
                ParsedRead::Conditional {
                    absent: "4".to_string(),
                    when_falsy: true
                },
                ParsedRead::AsParsed,
                ParsedRead::AsParsed,
                ParsedRead::Or("8".to_string()),
                ParsedRead::Or(r#""a#b""#.to_string()),
                ParsedRead::Conditional {
                    absent: r#"r"c""#.to_string(),
                    when_falsy: true
                },
                ParsedRead::AsParsed,
                ParsedRead::Conditional {
                    absent: "9".to_string(),
                    when_falsy: false
                },
                ParsedRead::Unread("if a.sample:".to_string()),
                ParsedRead::Or("11".to_string()),
                ParsedRead::Or("12".to_string()),
            ]
        );
        // A step that leaves `sample` out parses 0, which `a.sample or 5` turns to 5.
        let taken = |read: &ParsedRead, parsed: Json| {
            value_read(read, &parsed, source).map(|v| v.map(|(value, _)| value))
        };
        assert_eq!(
            taken(&ParsedRead::Or("5".into()), json!(0)),
            Ok(Some(json!(5)))
        );
        assert_eq!(
            taken(&ParsedRead::Or("SAMPLE".into()), json!(0)),
            Ok(Some(json!(5)))
        );
        assert_eq!(taken(&ParsedRead::Or("5".into()), json!(2)), Ok(None));
        let none_on_falsy = ParsedRead::Conditional {
            absent: "None".into(),
            when_falsy: true,
        };
        assert_eq!(taken(&none_on_falsy, json!("")), Ok(Some(Json::Null)));
        let three_on_none = ParsedRead::Conditional {
            absent: "3".into(),
            when_falsy: false,
        };
        assert_eq!(taken(&three_on_none, json!(0)), Ok(None));
        assert_eq!(taken(&three_on_none, Json::Null), Ok(Some(json!(3))));
        assert!(taken(&ParsedRead::Or("compute()".into()), json!(0)).is_err());
        assert!(taken(&ParsedRead::Unread("a.sample = 5".into()), json!(0)).is_err());
    }

    /// `add_argument` calls are read past comments and strings: a call that is only
    /// mentioned is not an option.
    #[test]
    fn script_options_reads_calls_not_mentions() {
        let source = r#"
"""Mentions ap.add_argument("--in-docstring") in prose."""
# ap.add_argument("--commented-out")
HELP = 'ap.add_argument("--in-a-string")'
ap.add_argument("--real", required=True, type=int, help="a (parenthesised) note, with commas")
ap.add_argument(
    "--listed",
    action="append",
    help=("two " "parts"),
)
"#;
        let options = script_options(source);
        let flags: Vec<&str> = options.iter().map(|o| o.flags[0].as_str()).collect();
        assert_eq!(flags, ["--real", "--listed"]);
        assert!(options[0].required && options[0].type_name.as_deref() == Some("int"));
        assert_eq!(options[1].action.as_deref(), Some("append"));
    }

    /// Each frozen script reads the options its operator's schema reaches, and no
    /// other: every option the script declares is reached by a key, or is on
    /// [`OPTIONS_ARC_NEVER_PASSES`]; every key reaches the script as an option in the
    /// argv `run` builds; an option the script marks `required=True` comes from a key
    /// the schema requires; and an option's argparse type is its key's schema type.
    ///
    /// The options are read from the script file the argv names, which is the one `uv`
    /// runs. A key is matched to its option by where its probe value lands in that
    /// argv, so a key renamed on its way to the script (`columns` reaches
    /// `umap_project.py` as one `--column` per entry) needs no table here. A key is
    /// found by the value it carries, so a flag that carries none would need this
    /// check extended; no key reaches one.
    #[test]
    fn every_frozen_scripts_options_agree_with_its_operators_schema() {
        let catalogue = catalog_names();
        let mut faults = Vec::new();
        for (op, flag, _) in OPTIONS_ARC_NEVER_PASSES {
            if !SCRIPT_OPERATORS.contains(op) {
                faults.push(format!("the list of options arc never passes names {op}'s {flag}, and {op} runs no frozen script"));
            }
        }
        for op in SCRIPT_OPERATORS {
            assert!(catalogue.contains(&op), "`{op}` is not in the catalogue");
            let schema = with_schema(op).expect("every catalogue operator has a schema");
            let keys = script_keys(&schema);
            let manifests = manifests_covering_every_key(&schema);
            let mut passed: BTreeMap<String, Vec<String>> = BTreeMap::new();
            let mut key_of = BTreeMap::new();
            let mut source = String::new();
            for full in &manifests {
                let call = match script_call(op, full) {
                    Ok(call) => call,
                    Err(e) => {
                        faults.push(format!("{op}, from a manifest of every schema key: {e}"));
                        continue;
                    }
                };
                let (reached, unreached) = options_keys_reach(&schema, full, &call);
                faults.extend(unreached.into_iter().map(|f| format!("{op}: {f}")));
                key_of.extend(reached);
                passed.extend(call.passed);
                source = call.source;
            }
            if source.is_empty() {
                continue;
            }
            let (source, passed) = (&source, &passed);

            let never: BTreeSet<&str> = OPTIONS_ARC_NEVER_PASSES
                .iter()
                .filter(|(o, _, _)| *o == op)
                .map(|(_, flag, _)| *flag)
                .collect();
            let declared = script_options(source);
            for option in &declared {
                let name = option.flags.join("/");
                let passed_as = option
                    .flags
                    .iter()
                    .find(|f| passed.contains_key(f.as_str()));
                let Some(flag) = passed_as else {
                    if !option.flags.iter().any(|f| never.contains(f.as_str())) {
                        faults.push(format!(
                            "{op}: the script reads {name}, which no schema key reaches and which \
                             is not on the list of options arc never passes"
                        ));
                    }
                    continue;
                };
                if never.contains(flag.as_str()) {
                    faults.push(format!(
                        "{op}: {flag} is on the list of options arc never passes, but arc passes it"
                    ));
                }
                let Some(key) = key_of.get(flag.as_str()) else {
                    continue;
                };
                let key = keys
                    .iter()
                    .find(|k| k.name == *key)
                    .expect("an option is reached from a script key");
                let (prop, key) = (key.schema, &key.name);
                if option.required && !keys.iter().any(|k| k.name == *key && k.required) {
                    faults.push(format!(
                        "{op}: the script marks {flag} required=True, but the schema does not require `{key}`"
                    ));
                }
                let schema_type = (prop["type"].as_str(), prop["items"]["type"].as_str());
                match argparse_schema_type(option) {
                    Ok((t, items)) if (Some(t), items) == schema_type => {}
                    // An object per item reaches the script folded into one string
                    // (`inputs`' role and path as `--input ROLE=PATH`).
                    Ok(("array", Some("string")))
                        if schema_type == (Some("array"), Some("object")) => {}
                    // An object of no named keys reaches the script whole, as one JSON
                    // string (`dlt`'s `source` as `--source-json`).
                    Ok(("string", None)) if schema_type == (Some("object"), None) => {}
                    Ok((t, items)) => faults.push(format!(
                        "{op}: the script reads {flag} as {t}{}, but the schema types `{key}` as {}{}",
                        items.map(|i| format!(" of {i}")).unwrap_or_default(),
                        schema_type.0.unwrap_or("nothing"),
                        schema_type.1.map(|i| format!(" of {i}")).unwrap_or_default(),
                    )),
                    Err(what) => faults.push(format!(
                        "{op}: the script reads {flag} with {what}, which this check cannot match to a schema type"
                    )),
                }
            }
            for flag in passed.keys() {
                if !declared.iter().any(|o| o.flags.iter().any(|f| f == flag)) {
                    faults.push(format!(
                        "{op}: arc passes {flag}, which the script does not declare"
                    ));
                }
            }
            for flag in &never {
                if !declared.iter().any(|o| o.flags.iter().any(|f| f == flag)) {
                    faults.push(format!(
                        "{op}: the list of options arc never passes names {flag}, which the script does not declare"
                    ));
                }
            }
        }
        fail_on(
            &faults,
            "a frozen script and its operator's schema disagree",
        );
    }

    /// A `default=` is read through the name it gives to the literal that name is
    /// assigned at module level, past a comment; a name assigned twice, or nowhere, is
    /// not read.
    #[test]
    fn script_defaults_are_read_through_module_names() {
        let source = r#"
LIMIT = 15  # the fallback
RATE: float = 0.1
AGENT = "a (b; c)"
TWICE = 1
TWICE = 2
ap.add_argument("--limit", type=int, default=LIMIT)
ap.add_argument("--rate", type=float, default=RATE)
ap.add_argument("--agent", default=AGENT)
ap.add_argument("--size", type=int, default=200)
ap.add_argument("--flag", action="store_true")
ap.add_argument("--given")
ap.add_argument("--twice", default=TWICE)
ap.add_argument("--nowhere", default=NOWHERE)
"#;
        let read: Vec<std::result::Result<Json, String>> = script_options(source)
            .iter()
            .map(|option| script_default(option, source))
            .collect();
        assert_eq!(
            read[..6],
            [
                Ok(json!(15)),
                Ok(json!(0.1)),
                Ok(json!("a (b; c)")),
                Ok(json!(200)),
                Ok(json!(false)),
                Ok(Json::Null),
            ]
        );
        assert!(
            read[6].as_ref().is_err_and(|e| e.contains("2 times")),
            "{:?}",
            read[6]
        );
        assert!(
            read[7].as_ref().is_err_and(|e| e.contains("nowhere")),
            "{:?}",
            read[7]
        );
    }

    /// Each value a frozen-script operator's step takes when its key is left out is the
    /// `default` its schema states for the key, and a key whose step takes none states
    /// none. Each optional key is left out in turn, from a manifest of every other key,
    /// and again with every optional key left out at once, from a manifest of the
    /// required keys. What the step takes is read where it is decided: the value the argv
    /// passes for the key's option, or else the script's own default for that option,
    /// read through a module-level name when the `default=` gives one; and then each
    /// place the script's body reads the parsed value, where a fallback such as
    /// `a.sample or 5` or `x if a.fit else None` takes a value of its own. A read whose
    /// value this check cannot work out (an `if` that branches on the value being
    /// absent, an assignment to it, a read of the namespace by name) is a fault. A
    /// required key is always set, so a `default` stated for one is a fault as well. A
    /// key inside an object of named keys (`expect_total.tolerance`) is left out with
    /// the object kept, since its default is the one a step setting the object takes.
    #[test]
    fn every_default_a_frozen_script_takes_is_the_default_its_schema_states() {
        let mut faults = Vec::new();
        for op in SCRIPT_OPERATORS {
            let schema = with_schema(op).expect("every catalogue operator has a schema");
            let schema_required = required(&schema);
            let full = probe("", &schema);
            let required_only: Json = full
                .as_object()
                .expect("a probe of a schema object is an object")
                .iter()
                .filter_map(|(key, value)| {
                    let prop = &schema["properties"][key];
                    if prop.get("properties").is_some() {
                        let inner = required(prop);
                        let held: serde_json::Map<_, _> = value
                            .as_object()
                            .expect("a probe of a schema object is an object")
                            .iter()
                            .filter(|(k, _)| inner.contains(*k))
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect();
                        Some((key.clone(), held.into()))
                    } else {
                        schema_required
                            .contains(key)
                            .then(|| (key.clone(), value.clone()))
                    }
                })
                .collect::<serde_json::Map<_, _>>()
                .into();
            let every_key = match script_call(op, &full) {
                Ok(every_key) => every_key,
                Err(e) => {
                    faults.push(format!("{op}, from a manifest of every schema key: {e}"));
                    continue;
                }
            };
            let covering = manifests_covering_every_key(&schema);
            let mut key_of = options_keys_reach(&schema, &full, &every_key).0;
            for other in covering.iter().skip(1) {
                if let Ok(call) = script_call(op, other) {
                    key_of.extend(options_keys_reach(&schema, other, &call).0);
                }
            }
            if let Err(e) = script_call(op, &required_only) {
                faults.push(format!("{op}, from a manifest of the required keys: {e}"));
            }
            let source = &every_key.source;
            let declared = script_options(source);
            for script_key in script_keys(&schema) {
                let (key, prop) = (&script_key.name, script_key.schema);
                let stated = prop.get("default");
                if script_key.required_here {
                    if let Some(stated) = stated {
                        faults.push(format!(
                            "{op}: the schema requires `{key}` and states {stated} as its default"
                        ));
                    }
                    continue;
                }
                let Some(option) = key_of.iter().find(|(_, k)| *k == key).map(|(o, _)| o) else {
                    faults.push(format!(
                        "{op}: `{key}` reaches no option this check can find, so the value a \
                         step takes when it is left out is unread"
                    ));
                    continue;
                };
                let Some(script_option) = declared.iter().find(|o| o.flags.contains(option)) else {
                    faults.push(format!(
                        "{op}: the script does not declare {option}, which `{key}` reaches"
                    ));
                    continue;
                };
                let Some(dest) = option_dest(script_option) else {
                    faults.push(format!(
                        "{op}: {option} names no attribute its value is held as"
                    ));
                    continue;
                };
                let reads = parsed_reads(source, &dest);
                let (path, leaf) = key.rsplit_once('.').unwrap_or(("", key.as_str()));
                let Some(with_key) = covering.iter().find(|m| value_at_key(m, key).is_some())
                else {
                    faults.push(format!("{op}: no manifest this check builds sets `{key}`"));
                    continue;
                };
                let left_out = [
                    ("every other key", without_key_at(with_key, path, leaf)),
                    ("the required keys", required_only.clone()),
                ];
                for (manifest, with) in left_out {
                    let call = match script_call(op, &with) {
                        Ok(call) => call,
                        // Leaving a key with no default out may leave a step arc refuses,
                        // as an optional key that needs another does.
                        Err(_) if stated.is_none() && manifest == "every other key" => continue,
                        // A refused manifest of the required keys is a fault of its own,
                        // reported once above.
                        Err(_) if manifest == "the required keys" => continue,
                        Err(e) => {
                            faults.push(format!(
                                "{op}: the schema states {} as `{key}`'s default, and a step \
                                 from a manifest of {manifest} that leaves it out is refused: {e}",
                                stated.unwrap()
                            ));
                            continue;
                        }
                    };
                    let (parsed, from) = match call.passed.get(option) {
                        Some(values) => (
                            argv_value(Some(script_option), values),
                            format!("arc passing {option} {values:?}"),
                        ),
                        None => match script_default(script_option, &call.source) {
                            Ok(parsed) => (
                                parsed,
                                match &script_option.default {
                                    Some(text) => format!("the script's {option} default={text}"),
                                    None => {
                                        format!("the script's {option}, which gives no default=")
                                    }
                                },
                            ),
                            Err(e) => {
                                faults.push(format!(
                                    "{op}: the default of `{key}`'s option {option} cannot be read: {e}"
                                ));
                                continue;
                            }
                        },
                    };
                    // The values the step takes: the parsed one wherever the body reads it
                    // as parsed (or reads it nowhere), and each fallback's where one is
                    // taken.
                    let mut taken = Vec::new();
                    if reads.is_empty() {
                        taken.push((parsed.clone(), from.clone()));
                    }
                    for read in &reads {
                        match value_read(read, &parsed, &call.source) {
                            Ok(Some((value, how))) => taken.push((value, format!("{from}, then {how}"))),
                            Ok(None) => taken.push((parsed.clone(), from.clone())),
                            Err(e) => faults.push(format!(
                                "{op}: a step that leaves `{key}` out parses {parsed}, from {from}; {e}"
                            )),
                        }
                    }
                    taken.dedup();
                    for (taken, from) in taken {
                        match stated {
                            None if taken.is_null() => {}
                            None => faults.push(format!(
                                "{op}: a step from a manifest of {manifest} that leaves `{key}` \
                                 out takes {taken}, from {from}, and the schema states no \
                                 default for `{key}`"
                            )),
                            Some(stated) if *stated == taken => {}
                            Some(stated) => faults.push(format!(
                                "{op}: the schema states {stated} as `{key}`'s default, and a \
                                 step from a manifest of {manifest} that leaves `{key}` out \
                                 takes {taken}, from {from}"
                            )),
                        }
                    }
                }
            }
        }
        faults.sort();
        faults.dedup();
        fail_on(
            &faults,
            "a value a frozen script takes when its key is left out differs from the default \
             its schema states",
        );
    }

    /// The configuration a `with:` block is read into, written out, or why it is
    /// refused: the typed deserialize a manifest passes.
    fn configured(op: &str, with: &Json) -> std::result::Result<String, String> {
        fn read_as<T: serde::de::DeserializeOwned + std::fmt::Debug>(
            with: &Json,
        ) -> std::result::Result<String, String> {
            let with: Value = serde_yaml::to_value(with).expect("a JSON value converts to YAML");
            serde_yaml::from_value::<T>(with)
                .map(|configuration| format!("{configuration:?}"))
                .map_err(|e| e.to_string())
        }
        match op {
            "parquet_export" => read_as::<ParquetExportConfig>(with),
            "http_fetch" => read_as::<HttpFetchConfig>(with),
            "opendal_fetch" => read_as::<OpendalFetchConfig>(with),
            "html_link_discover" => read_as::<HtmlLinkDiscoverConfig>(with),
            "archive_extract" => read_as::<ArchiveExtractConfig>(with),
            "datapackage_describe" => read_as::<DatapackageDescribeConfig>(with),
            "finetype_validate" => read_as::<FinetypeValidateConfig>(with),
            "frictionless_validate" => read_as::<FrictionlessValidateConfig>(with),
            "splink" => read_as::<SplinkConfig>(with),
            "ydf" => read_as::<YdfConfig>(with),
            "forecast" => read_as::<ForecastConfig>(with),
            "recommend" => read_as::<RecommendConfig>(with),
            "optimise" => read_as::<OptimiseConfig>(with),
            "dlt" => read_as::<DltConfig>(with),
            "umap_project" => read_as::<UmapProjectConfig>(with),
            "text_embed" => read_as::<TextEmbedConfig>(with),
            "uv" => read_as::<UvConfig>(with),
            "ducklake_publish" => read_as::<ducklake_publish::DucklakePublishConfig>(with),
            "ducklake_write" => read_as::<ducklake_write::DucklakeWriteConfig>(with),
            "lake_descriptor" => read_as::<lake_descriptor::LakeDescriptorConfig>(with),
            "run_protocol" => read_as::<run_protocol::RunProtocolConfig>(with),
            "convert_charset" => read_as::<convert_charset::ConvertCharsetConfig>(with),
            "encrypt_column" => read_as::<encrypt_column::EncryptColumnConfig>(with),
            "standardise_contact" => read_as::<standardise_contact::StandardiseContactConfig>(with),
            "parse_international_address" => {
                read_as::<parse_international_address::ParseInternationalAddressConfig>(with)
            }
            "reconcile" => read_as::<reconcile::ReconcileConfig>(with),
            other => panic!(
                "operator `{other}` is in the catalogue, but configured does not name its \
                 configuration struct — add it there"
            ),
        }
    }

    /// `full` with the key `key` of the object at `path` left out.
    fn without_key_at(full: &Json, path: &str, key: &str) -> Json {
        let mut object = if path.is_empty() {
            full.clone()
        } else {
            full.pointer(&format!("/{}", path.replace('.', "/")))
                .expect("the path is in the manifest")
                .clone()
        };
        object
            .as_object_mut()
            .expect("a schema object's probe is an object")
            .remove(key);
        with_object_at(full, path, object)
    }

    /// Each value an operator's configuration takes when its key is left out is the
    /// `default` its schema states for the key, and a key whose configuration takes
    /// none states none. It is read by running the typed deserialize a manifest passes:
    /// a manifest that leaves a key out is read into the configuration a manifest
    /// setting it to its stated default is read into. With no default stated, it is
    /// read into the configuration a manifest setting it to null is, or, for a list or
    /// a map, an empty one: an unset value, and an empty list or map, is no value
    /// taken. A frozen-script operator's values are taken by its script, and the test
    /// above holds them.
    #[test]
    fn every_default_a_configuration_takes_is_the_default_its_schema_states() {
        let mut faults = Vec::new();
        for op in catalog_names() {
            if SCRIPT_OPERATORS.contains(&op) {
                continue;
            }
            let schema = with_schema(op).expect("every catalogue operator has a schema");
            let full = probe("", &schema);
            for (path, object) in schema_objects(&schema) {
                let object_required = required(object);
                for (key, prop) in properties(object) {
                    let name = joined(&path, key);
                    let stated = prop.get("default");
                    if object_required.contains(key) {
                        if let Some(stated) = stated {
                            faults.push(format!(
                                "{op}: the schema requires `{name}` and states {stated} as its default"
                            ));
                        }
                        continue;
                    }
                    let left_out = configured(op, &without_key_at(&full, &path, key));
                    let set_to =
                        |value: Json| configured(op, &with_key_at(&full, &path, key, value));
                    match (stated, &left_out) {
                        (Some(stated), Err(e)) => faults.push(format!(
                            "{op}: the schema states {stated} as `{name}`'s default, and a manifest \
                             that leaves `{name}` out is refused: {e}"
                        )),
                        (Some(stated), Ok(read)) => {
                            let set = set_to(stated.clone());
                            if set != left_out {
                                faults.push(format!(
                                    "{op}: the schema states {stated} as `{name}`'s default, and a \
                                     manifest that leaves `{name}` out is read as {read}, where one \
                                     setting it to {stated} is read as {}",
                                    set.unwrap_or_else(|e| format!("refused: {e}"))
                                ));
                            }
                        }
                        (None, Err(_)) => {}
                        (None, Ok(read)) => {
                            let unset = [
                                Some(Json::Null),
                                (prop["type"] == "array").then(|| json!([])),
                                (prop["type"] == "object").then(|| json!({})),
                            ];
                            if !unset.into_iter().flatten().any(|u| set_to(u) == left_out) {
                                faults.push(format!(
                                    "{op}: a manifest that leaves `{name}` out is read as {read}, \
                                     which no manifest setting it to null or to nothing is, so it \
                                     takes a value when left out, and the schema states no default \
                                     for `{name}`"
                                ));
                            }
                        }
                    }
                }
            }
        }
        fail_on(
            &faults,
            "a value a configuration takes when its key is left out differs from the default its \
             schema states",
        );
    }

    /// What a step from `with` acts on for each of its keys, built by the functions
    /// its `run` builds it with: the SQL it runs, the argv it spawns, the headers it
    /// sends, and the paths it reads and writes. `Err` when the operator refuses
    /// the manifest. Environment variables read as `value_of_<name>`, a descriptor's
    /// primary key as `primary_key`, and no `FINETYPE_DUCKDB_EXT` is set.
    fn plan_of(op: &str, with: &Json, dir: &Path) -> std::result::Result<Json, String> {
        let mut with = with.clone();
        if op == "uv" {
            // The argv is built only once the script's bytes match the pin.
            let script = dir.join(with["script"].as_str().expect("uv names its script"));
            std::fs::write(&script, b"print('probe')\n").expect("write the probe script");
            with["sha256"] = json!(crate::state::content_hash(b"print('probe')\n"));
        }
        let with: Value = serde_yaml::to_value(&with).expect("a JSON value converts to YAML");
        let refused = |e: Error| e.to_string();
        let lookup = |var: &str| Some(format!("value_of_{var}"));
        Ok(match op {
            "parquet_export" => {
                let cfg = ParquetExportConfig::parse(&with).map_err(refused)?;
                let files = cfg.descriptor_files(dir);
                json!({
                    "sql": parquet_export_sql(&cfg, &cfg.metadata, &dir.join(&cfg.dest)),
                    "descriptor": files.descriptor,
                    "out": files.out,
                    "resource": files.resource,
                    "previous": files.previous,
                })
            }
            "http_fetch" => {
                let cfg = HttpFetchConfig::parse(&with).map_err(refused)?;
                let secret_headers: Vec<(String, String)> = cfg
                    .headers_env
                    .iter()
                    .map(|(k, s)| (k.clone(), s.format_value(s.env_var())))
                    .collect();
                json!({
                    "headers": request_headers(&cfg.headers, &[], true),
                    "headers_env": secret_headers,
                    "headers_after_a_redirect": request_headers(&cfg.headers, &secret_headers, false),
                    "pin": cfg.pinned_digest().map_err(refused)?,
                })
            }
            "opendal_fetch" => {
                let cfg = OpendalFetchConfig::parse(&with).map_err(refused)?;
                let secret_headers: Vec<(String, String)> = cfg
                    .headers_env
                    .iter()
                    .map(|(k, s)| (k.clone(), s.format_value(s.env_var())))
                    .collect();
                let credential = cfg.credential.as_ref().map(|c| {
                    json!({
                        "type": c.kind.as_str(),
                        "region": c.region,
                        "endpoint": c.endpoint,
                        "account_id": c.account_id,
                        "account_name": c.account_name,
                        "env": c.env,
                    })
                });
                json!({
                    "headers": cfg.request_headers(),
                    "headers_env": secret_headers,
                    "credential": credential,
                })
            }
            "html_link_discover" => {
                let cfg = HtmlLinkDiscoverConfig::parse(&with).map_err(refused)?;
                cfg.compiled_pattern().map_err(refused)?;
                let secret_headers: Vec<(String, String)> = cfg
                    .headers_env
                    .iter()
                    .map(|(k, s)| (k.clone(), s.format_value(s.env_var())))
                    .collect();
                json!({
                    "headers": request_headers(&cfg.headers, &[], true),
                    "headers_env": secret_headers,
                    "headers_after_a_redirect": request_headers(&cfg.headers, &secret_headers, false),
                })
            }
            "archive_extract" => {
                let plan = ArchiveExtractConfig::parse(&with)
                    .and_then(|cfg| cfg.extraction(dir))
                    .map_err(refused)?;
                json!({
                    "archive": plan.archive,
                    "dest": plan.dest,
                    "members": plan.members,
                    "pattern": plan.pattern.map(|p| p.as_str().to_string()),
                    "dates": plan.dates,
                    "remove_stale": plan.remove_stale,
                })
            }
            "datapackage_describe" => {
                let inputs = DatapackageDescribeConfig::parse(&with)
                    .map_err(refused)?
                    .finetype_inputs(dir);
                json!({
                    "nominations": inputs.nominations,
                    "expect_version": inputs.expect_version,
                    "references": inputs.references,
                })
            }
            "finetype_validate" => {
                let cfg = FinetypeValidateConfig::parse(&with).map_err(refused)?;
                match resolve_finetype_ext_from(cfg.extension.as_deref(), Some(dir), None)
                    .map_err(|(_, e)| e)?
                {
                    FinetypeExtension::File(path) => json!({ "extension": path }),
                    FinetypeExtension::Community => json!({ "extension": "community" }),
                }
            }
            "uv" => {
                let cfg = UvConfig::parse(&with).map_err(refused)?;
                json!({ "argv": uv_invocation(&cfg, dir).map_err(refused)? })
            }
            "ducklake_publish" => ducklake_publish::plan(&with, dir, lookup).map_err(refused)?,
            "ducklake_write" => {
                ducklake_write::plan(&with, dir, &["primary_key".to_string()], lookup)
                    .map_err(refused)?
            }
            "lake_descriptor" => lake_descriptor::plan(&with, dir).map_err(refused)?,
            "run_protocol" => run_protocol::plan(&with, dir).map_err(refused)?,
            "convert_charset" => convert_charset::plan(&with).map_err(refused)?,
            "encrypt_column" => encrypt_column::plan(&with).map_err(refused)?,
            "standardise_contact" => standardise_contact::plan(&with).map_err(refused)?,
            "parse_international_address" => {
                parse_international_address::plan(&with).map_err(refused)?
            }
            "reconcile" => reconcile::plan(&with).map_err(refused)?,
            other => panic!(
                "operator `{other}` is in the catalogue, but plan_of does not build its plan \
                 — add it there"
            ),
        })
    }

    /// Keys with no stated default whose step, left without them, takes a value the
    /// schema describes in words: one read from another key, a file or the
    /// environment, which no `default` could state. Each is listed with that reason.
    const DESCRIBED_FALLBACKS: &[(&str, &str, &str)] = &[
        (
            "parquet_export",
            "carry_created_from",
            "omitted, the step reads `descriptor_out` as the last run left it",
        ),
        (
            "finetype_validate",
            "extension",
            "omitted, FINETYPE_DUCKDB_EXT, else DuckDB's community finetype extension",
        ),
        (
            "ducklake_write",
            "tables.0.key",
            "omitted, the descriptor's primaryKey",
        ),
    ];

    /// Keys with no stated default that a step from the probe manifest sets and its
    /// plan does not show, each with the reason.
    const NOT_IN_THE_PLAN: &[(&str, &str, &str)] = &[(
        "ducklake_write",
        "credential.env.account_id",
        "read only for a credential of type r2, and the probe's type is s3",
    )];

    /// A value `prop` admits that is easy to find in a plan: the probe, with an
    /// integer moved well away from the small numbers a statement carries anyway.
    fn marked(key: &str, prop: &Json) -> Json {
        match prop["type"].as_str() {
            Some("integer") if prop.get("enum").is_none() => {
                json!(prop["minimum"].as_i64().unwrap_or(0) + 7919)
            }
            _ => probe(key, prop),
        }
    }

    /// Each string, number and object key in `value`: the text a plan carries
    /// where the value lands.
    fn markers(value: &Json, out: &mut Vec<String>) {
        match value {
            Json::String(s) if !s.is_empty() => out.push(s.clone()),
            Json::Number(n) => out.push(n.to_string()),
            Json::Array(items) => items.iter().for_each(|v| markers(v, out)),
            Json::Object(map) => {
                for (k, v) in map {
                    out.push(k.clone());
                    markers(v, out);
                }
            }
            _ => {}
        }
    }

    /// A plan as one line of text per place in it, by JSON pointer. A null, an empty
    /// list and an empty object hold no value, so give no line; a list of plain
    /// values (an argv, a key's columns) is one line, its items apart.
    fn flattened(plan: &Json) -> BTreeMap<String, String> {
        fn scalar(v: &Json) -> Option<String> {
            match v {
                Json::String(s) => Some(s.clone()),
                Json::Number(n) => Some(n.to_string()),
                Json::Bool(b) => Some(b.to_string()),
                _ => None,
            }
        }
        fn walk(at: String, v: &Json, out: &mut BTreeMap<String, String>) {
            match v {
                Json::Null => {}
                Json::Array(items) if items.is_empty() => {}
                Json::Object(map) if map.is_empty() => {}
                Json::Array(items) if items.iter().all(|i| scalar(i).is_some()) => {
                    let texts: Vec<String> = items.iter().filter_map(scalar).collect();
                    out.insert(at, texts.join(" \u{1f} "));
                }
                Json::Array(items) => {
                    for (i, item) in items.iter().enumerate() {
                        walk(format!("{at}/{i}"), item, out);
                    }
                }
                Json::Object(map) => {
                    for (k, item) in map {
                        walk(format!("{at}/{k}"), item, out);
                    }
                }
                other => {
                    out.insert(at, scalar(other).expect("a plain value"));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(String::new(), plan, &mut out);
        out
    }

    /// Whether `left` is `set` with only text deleted, each run of it deleted
    /// carrying one of `markers`: the clause, flag or entry the value brought, and
    /// nothing put in its place. Read by words and single marks.
    fn only_the_value_removed(set: &str, left: &str, markers: &[String]) -> bool {
        let words = regex::Regex::new(r"[A-Za-z0-9_]+|\S").expect("the word pattern compiles");
        let marked: Vec<(usize, usize)> = markers
            .iter()
            .flat_map(|m| {
                set.match_indices(m.as_str())
                    .map(|(at, s)| (at, at + s.len()))
            })
            .collect();
        let set: Vec<(&str, bool)> = words
            .find_iter(set)
            .map(|w| {
                let hit = marked.iter().any(|&(a, b)| w.start() < b && a < w.end());
                (w.as_str(), hit)
            })
            .collect();
        let left: Vec<&str> = words.find_iter(left).map(|w| w.as_str()).collect();
        // reach[i][j][run]: the first i words of `set` read against the first j of
        // `left`, with no deleted run open (0), one open that carries no marker yet
        // (1), or one open that does (2).
        let (n, m) = (set.len(), left.len());
        let mut reach = vec![vec![[false; 3]; m + 1]; n + 1];
        reach[0][0][0] = true;
        for i in 0..=n {
            for j in 0..=m {
                for run in 0..3 {
                    if !reach[i][j][run] {
                        continue;
                    }
                    if i < n {
                        let next = if run == 2 || set[i].1 { 2 } else { 1 };
                        reach[i + 1][j][next] = true;
                        if j < m && run != 1 && set[i].0 == left[j] {
                            reach[i + 1][j + 1][0] = true;
                        }
                    }
                }
            }
        }
        reach[n][m][0] || reach[n][m][2]
    }

    /// The plans of a manifest with `key` and one without it, and the other keys
    /// left out of the one without it only. `full` sets every key, and a step may
    /// refuse it without `key` alone, since another key needs it (`descriptor_out`
    /// needs `descriptor`). The fewest other optional keys are left out of both
    /// manifests that let the step take each, and none is returned; when the key is
    /// admitted only with another that needs it (`table` and `out`), the manifest
    /// with it is `full` and those left out of the other are returned. `None` when
    /// the step refuses every manifest without the key.
    fn left_out_pair(
        op: &str,
        full: &Json,
        path: &str,
        key: &str,
        others: &[&String],
        dir: &Path,
    ) -> Option<(Json, Json, Vec<String>)> {
        let without = |manifest: &Json, keys: &[&String]| {
            keys.iter()
                .fold(manifest.clone(), |m, k| without_key_at(&m, path, k))
        };
        let mut subsets: Vec<Vec<&String>> = (0u32..1 << others.len())
            .map(|bits| {
                (0..others.len())
                    .filter(|i| bits & (1 << i) != 0)
                    .map(|i| others[i])
                    .collect()
            })
            .collect();
        subsets.sort_by_key(Vec::len);
        let mut left_only = None;
        for dropped in subsets {
            let base = without(full, &dropped);
            let Ok(left) = plan_of(op, &without_key_at(&base, path, key), dir) else {
                continue;
            };
            if let Ok(set) = plan_of(op, &base, dir) {
                return Some((set, left, Vec::new()));
            }
            if left_only.is_none() {
                left_only = Some((left, dropped.iter().map(|k| k.to_string()).collect()));
            }
        }
        let (left, dropped) = left_only?;
        let set = plan_of(op, full, dir).expect("the manifest setting the key is admitted");
        Some((set, left, dropped))
    }

    /// A key with no stated default takes no value when it is left out: wherever
    /// the value a manifest sets lands in the step's plan (the SQL, argv, request or
    /// paths its `run` builds), a manifest that leaves the key out has nothing
    /// there. A fallback such as `row_group_size.unwrap_or(100_000)` puts a value
    /// where the set one stood. The configuration test above cannot see it, since
    /// the configuration reads the key as unset either way. A key whose fallback
    /// the schema describes in words is listed in [`DESCRIBED_FALLBACKS`]. A
    /// frozen-script operator's values are its script's, held by the tests above.
    #[test]
    fn a_key_with_no_stated_default_left_out_puts_nothing_in_the_plan() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let dir = dir.path();
        // `extension` names a file the step refuses unless it is there.
        std::fs::write(dir.join("probe_extension"), b"").expect("write the probe extension");
        let mut faults = Vec::new();
        let mut used = BTreeSet::new();
        for op in catalog_names() {
            if SCRIPT_OPERATORS.contains(&op) {
                continue;
            }
            let schema = with_schema(op).expect("every catalogue operator has a schema");
            let full = probe("", &schema);
            if let Err(e) = plan_of(op, &full, dir) {
                faults.push(format!("{op}: the probe manifest is refused: {e}"));
                continue;
            }
            for (path, object) in schema_objects(&schema) {
                let object_required = required(object);
                for (key, prop) in properties(object) {
                    if object_required.contains(key) || prop.get("default").is_some() {
                        continue;
                    }
                    let name = joined(&path, key);
                    let value = marked(key, prop);
                    let set_full = with_key_at(&full, &path, key, value.clone());
                    if let Err(e) = plan_of(op, &set_full, dir) {
                        faults.push(format!(
                            "{op}: a manifest setting `{name}` to {value} is refused: {e}"
                        ));
                        continue;
                    }
                    let others: Vec<&String> = properties(object)
                        .into_iter()
                        .filter(|(k, _)| *k != key && !object_required.contains(*k))
                        .map(|(k, _)| k)
                        .collect();
                    // A manifest the step refuses without the key takes no value: the
                    // key is skipped only when no admitted manifest leaves it out.
                    let Some((set, left, dropped)) =
                        left_out_pair(op, &set_full, &path, key, &others, dir)
                    else {
                        continue;
                    };
                    let (set, left) = (flattened(&set), flattened(&left));
                    // Where the key's own value lands; and, for what a manifest
                    // without it may lose, that value and those of the keys left out
                    // with it.
                    let mut own = Vec::new();
                    markers(&value, &mut own);
                    let mut marks = own.clone();
                    for other in &dropped {
                        let at = joined(&path, other);
                        let pointer = format!("/{}", at.replace('.', "/"));
                        markers(
                            &full.pointer(&pointer).cloned().unwrap_or(Json::Null),
                            &mut marks,
                        );
                    }
                    let carries = |text: &str| marks.iter().any(|m| text.contains(m.as_str()));
                    let holds_own = |text: &str| own.iter().any(|m| text.contains(m.as_str()));

                    let lands: Vec<&String> = set
                        .iter()
                        .filter(|(at, text)| holds_own(text) && left.get(*at) != Some(*text))
                        .map(|(at, _)| at)
                        .collect();
                    let mut taken = Vec::new();
                    for (at, text) in &left {
                        match set.get(at) {
                            None => taken.push(format!("{at} holds {text:?}")),
                            Some(s) if s == text => {}
                            Some(s) if carries(s) && only_the_value_removed(s, text, &marks) => {}
                            Some(s) => taken.push(format!(
                                "{at} holds {text:?} where the set value gives {s:?}"
                            )),
                        }
                    }

                    let listed = |list: &[(&str, &str, &str)]| {
                        list.iter().any(|(o, k, _)| *o == op && *k == name)
                    };
                    if listed(DESCRIBED_FALLBACKS) {
                        used.insert((op, name.clone()));
                        if taken.is_empty() {
                            faults.push(format!(
                                "{op}: `{name}` is listed as taking a described fallback, and a \
                                 step that leaves it out takes nothing — take it off the list"
                            ));
                        }
                    } else if !taken.is_empty() {
                        faults.push(format!(
                            "{op}: a step that leaves `{name}` out takes a value, and the schema \
                             states no default for it: {}",
                            taken.join("; ")
                        ));
                    }
                    if listed(NOT_IN_THE_PLAN) {
                        used.insert((op, name.clone()));
                        if !lands.is_empty() {
                            faults.push(format!(
                                "{op}: `{name}` is listed as not in the plan, and its value lands \
                                 at {lands:?} — take it off the list"
                            ));
                        }
                    } else if lands.is_empty() {
                        faults.push(format!(
                            "{op}: a step that sets `{name}` to {value} shows it nowhere in its \
                             plan, so the plan cannot show it left out — build the plan from \
                             what `run` acts on, or list it in NOT_IN_THE_PLAN with the reason"
                        ));
                    }
                }
            }
        }
        for (op, name, _) in DESCRIBED_FALLBACKS.iter().chain(NOT_IN_THE_PLAN) {
            if !used.contains(&(*op, name.to_string())) {
                faults.push(format!(
                    "{op}: `{name}` is listed, and is no optional key without a stated default \
                     there — take it off the list"
                ));
            }
        }
        fail_on(
            &faults,
            "a step that leaves out a key with no stated default takes a value for it",
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Subprocess substrate — the shared spawn/wait/error-map for operators that wrap
// an external process: a `uv run` Python script (splink)
// or a CLI (datapackage_describe → finetype). One place for the retry taxonomy so
// each op doesn't hand-roll a Command block with divergent error handling.
// (Wired by those operators in later increments — allow(dead_code) until then.)
// ─────────────────────────────────────────────────────────────────────────────

/// How a subprocess operator handles its child's output.
enum OutputMode {
    /// Stream child stdout/stderr live (e.g. `splink`'s refusals), keeping
    /// the end of stderr for a failure's error. Honours the step timeout via
    /// `wait_with_timeout`.
    Inherit,
    /// Capture stdout+stderr into `StepOutput` — for ops that parse stdout
    /// (`datapackage_describe`) or surface child stderr. `output()` drains the pipes
    /// (no fill-up deadlock); the timeout is not enforced here (parity with the
    /// capturing command path today).
    Capture,
}

/// Spawn `program args…` in `ctx.dir` with `ctx.env`, mapping failures to the engine's
/// retry taxonomy: a **spawn** failure (missing binary — deterministic) is a
/// NON-retryable [`Error::StepExecution`] so a bad binary never burns 3 attempts of a
/// 4 h job; a **non-zero exit** is a retryable [`Error::StepFailed`]; a **deadline** is
/// [`Error::StepTimeout`] (retryable). `name` labels timeout/exec errors (the runner
/// rewrites only `StepFailed.step`).
fn run_process(
    program: &str,
    args: &[String],
    ctx: &OpContext,
    mode: OutputMode,
    name: &str,
) -> Result<StepOutput> {
    use std::process::{Command, Stdio};

    let mut cmd = Command::new(program);
    crate::secrets::strip_secret_vars(&mut cmd, ctx.strip_env);
    cmd.args(args).current_dir(ctx.dir).envs(ctx.env);

    match mode {
        OutputMode::Inherit => {
            // Stderr streams to the terminal through arc, which scrubs any sensitive values
            // and keeps its last lines for the error of a process that fails, as a `command:`
            // step's are. Whenever the run carries sensitive secrets, stdout also streams
            // through a line-buffered scrubbing pipe.
            let active_scrubber = (!ctx.scrubber.is_empty()).then_some(ctx.scrubber);
            let pipe_scrubbed_stdout = active_scrubber.is_some();
            if pipe_scrubbed_stdout
                && !ctx.env.contains_key("PYTHONUNBUFFERED")
                && std::env::var_os("PYTHONUNBUFFERED").is_none()
            {
                cmd.env("PYTHONUNBUFFERED", "1");
            }
            cmd.stdout(if pipe_scrubbed_stdout {
                Stdio::piped()
            } else {
                Stdio::inherit()
            })
            .stderr(Stdio::piped());
            let mut child = cmd.spawn().map_err(|e| Error::StepExecution {
                step: name.to_string(),
                source: e,
            })?;
            let scrubbed_stdout = active_scrubber
                .map(|s| crate::secrets::ScrubbedStdout::start(&mut child, s.clone()));
            let stderr = crate::engine::StderrTail::start_scrubbed(&mut child, active_scrubber);
            let status = crate::engine::wait_with_timeout(&mut child, ctx.timeout, name)?;
            if !status.success() {
                if let Some(out) = scrubbed_stdout {
                    out.wait(crate::engine::STDERR_GRACE);
                }
                return Err(Error::StepFailed {
                    step: String::new(), // runner rewrites with the step name
                    code: status.code().unwrap_or(1),
                    stderr: stderr.finish(),
                });
            }
            if let Some(out) = scrubbed_stdout {
                out.wait(crate::engine::STDERR_SETTLE);
            }
            stderr.settle();
            Ok(StepOutput {
                stderr: String::new(),
                stdout: None,
                report: None,
                child_run: None,
            })
        }
        OutputMode::Capture => {
            let out = cmd.output().map_err(|e| Error::StepExecution {
                step: name.to_string(),
                source: e,
            })?;
            let stderr = ctx.scrubber.scrub(&String::from_utf8_lossy(&out.stderr));
            if !out.status.success() {
                return Err(Error::StepFailed {
                    step: String::new(),
                    code: out.status.code().unwrap_or(1),
                    stderr,
                });
            }
            Ok(StepOutput {
                stderr,
                stdout: Some(String::from_utf8_lossy(&out.stdout).to_string()),
                report: None,
                child_run: None,
            })
        }
    }
}

/// `["run", "--script", <script>, <extra…>]` — the shared `uv run --script` invocation
/// for the uv-backed Python operators. Factored out so its arg order is unit-testable.
fn uv_run_args(script: &str, extra: &[String]) -> Vec<String> {
    let mut a = vec![
        "run".to_string(),
        "--script".to_string(),
        script.to_string(),
    ];
    a.extend_from_slice(extra);
    a
}

/// Materialize an `include_str!`-embedded operator script to a version-stamped cache
/// under the temp dir (write-if-changed), returning the path to run. Pinning the
/// script into the binary means `op@<ver>` addresses **exact** bytes — a script change
/// is a version bump + rebuild, never a silent edit. This is the reproducibility
/// contract the old "call the script by relative path" step lacked.
fn materialize_frozen_script(name: &str, version: &str, bytes: &str) -> Result<PathBuf> {
    materialize_frozen_script_as(name, version, &format!("{}.py", name), bytes)
}

/// [`materialize_frozen_script`], with the script written as `file` rather than
/// `<name>.py`. For an operator named after the package its script imports (`dlt`):
/// `uv run --script` puts the script's own directory first on `sys.path`, so a
/// `dlt.py` there would be what `import dlt` finds.
fn materialize_frozen_script_as(
    name: &str,
    version: &str,
    file: &str,
    bytes: &str,
) -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("arcform-op-{}-{}", name, version));
    std::fs::create_dir_all(&dir)
        .map_err(|e| fetch_failed(format!("{}: cache dir {}: {}", name, dir.display(), e)))?;
    let path = dir.join(file);
    write_script_if_changed(&path, bytes)
        .map_err(|e| fetch_failed(format!("{}: write {}: {}", name, path.display(), e)))?;
    Ok(path)
}

/// Put `bytes` at `path` unless the file there already holds exactly them.
///
/// The cache directory is shared — by every run of `arc` on the machine that uses the
/// operator, and by the threads of one test binary — and a caller that finds the
/// script already there reads it without taking any lock. So the write goes through
/// [`crate::edit::write_atomic`]: a temp file named for the writer, beside the target,
/// renamed over it. A reader then opens the whole old script or the whole new one. It
/// cannot open the file empty, as it could between the truncate and the write of
/// `std::fs::write`, and a reader that already has the old script open keeps reading
/// the old bytes, since the rename gives the path a new file instead of changing the
/// one it had.
fn write_script_if_changed(path: &Path, bytes: &str) -> Result<()> {
    let up_to_date = std::fs::read_to_string(path)
        .map(|on_disk| on_disk == bytes)
        .unwrap_or(false);
    if !up_to_date {
        crate::edit::write_atomic(path, bytes.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod frozen_script_write_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Two scripts of different bytes and the same length, each big enough that a write
    /// in place is a window a reader can land in rather than a single instruction.
    fn script(fill: u8) -> String {
        format!("# {}\n", char::from(fill)).repeat(128 * 1024)
    }

    /// The directory `materialize_frozen_script` made for a test's own operator name,
    /// removed when the test ends. The two tests that go through `materialize_frozen_script`
    /// itself, and so through the real temp directory, use a name of their own so that
    /// no other test's cache is written.
    struct CacheDir(PathBuf);

    impl Drop for CacheDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A reader that opens the script's path while a writer is replacing it reads the
    /// whole script — the one before the write or the one after — and reads neither an
    /// empty file nor part of one.
    ///
    /// The reader spins on `std::fs::read` for as long as the writer swaps between two
    /// scripts, and every read has to be one of the two in full. With the write made in
    /// place (`std::fs::write`), a read that lands between the truncate and the write
    /// returns `""`, and one that lands inside the write returns part of the script.
    ///
    /// The writer is `materialize_frozen_script`, not the function under it, so the write
    /// made in place is caught wherever in the two it is made.
    #[test]
    fn a_reader_of_a_script_being_replaced_reads_the_whole_of_one_version() {
        let name = format!("frozen_write_probe_reader_{}", std::process::id());
        let (a, b) = (script(b'a'), script(b'b'));
        let path = materialize_frozen_script(&name, "0", &a).unwrap();
        let _cleanup = CacheDir(path.parent().unwrap().to_path_buf());

        let writing = AtomicBool::new(true);
        let torn = std::thread::scope(|s| {
            let reader = s.spawn(|| {
                let mut torn = Vec::new();
                while writing.load(Ordering::Acquire) {
                    let seen = std::fs::read(&path).expect("the script is there to read");
                    if seen != a.as_bytes() && seen != b.as_bytes() {
                        torn.push(seen.len());
                    }
                }
                torn
            });
            for i in 0..200 {
                let written =
                    materialize_frozen_script(&name, "0", if i % 2 == 0 { &b } else { &a })
                        .unwrap();
                assert_eq!(
                    written, path,
                    "the path handed back is the same one each time"
                );
            }
            writing.store(false, Ordering::Release);
            reader.join().unwrap()
        });
        assert!(
            torn.is_empty(),
            "a reader read {} times a script that was neither version in full; lengths \
             seen: {:?}, against {} in each version",
            torn.len(),
            &torn[..torn.len().min(8)],
            a.len()
        );
    }

    /// A write of different bytes gives the path a different file. A reader that had the
    /// old file open still reads the old bytes whole, and a reader that opens the path
    /// after reads the new ones.
    #[cfg(unix)]
    #[test]
    fn a_write_of_different_bytes_gives_the_path_a_new_file_and_leaves_the_old_one_whole() {
        use std::io::Read;
        use std::os::unix::fs::MetadataExt;

        let name = format!("frozen_write_probe_inode_{}", std::process::id());
        let (old, new) = (script(b'o'), script(b'n'));
        let path = materialize_frozen_script(&name, "0", &old).unwrap();
        let _cleanup = CacheDir(path.parent().unwrap().to_path_buf());
        let mut held = std::fs::File::open(&path).unwrap();
        let old_inode = held.metadata().unwrap().ino();

        materialize_frozen_script(&name, "0", &new).unwrap();

        assert_ne!(
            std::fs::metadata(&path).unwrap().ino(),
            old_inode,
            "the path names a different file after a write of different bytes"
        );
        let mut still_old = String::new();
        held.read_to_string(&mut still_old).unwrap();
        assert_eq!(
            still_old, old,
            "a reader that had the old file open reads the old bytes whole"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), new);
    }

    /// A script whose bytes on disk are those asked for is left as it is: not written
    /// again, so its modification time and its file are the ones it had.
    #[test]
    fn a_script_already_holding_the_bytes_is_not_written_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("op.py");
        write_script_if_changed(&path, "print('x')\n").unwrap();
        // An hour back, so a rewrite is a visible change and not a tie on the clock's grain.
        let hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
        filetime::set_file_mtime(&path, filetime::FileTime::from_system_time(hour_ago)).unwrap();
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();

        write_script_if_changed(&path, "print('x')\n").unwrap();

        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            before,
            "a script already holding the bytes keeps its modification time"
        );
    }

    /// After a write the directory holds the script and no other file — none left
    /// under the name the write went through. Checked after the first write and after a
    /// write over a script of other bytes.
    #[test]
    fn a_write_leaves_the_script_and_no_file_under_another_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("op.py");
        for bytes in ["print(1)\n", "print(2)\n"] {
            write_script_if_changed(&path, bytes).unwrap();
            let names: Vec<_> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(
                names,
                ["op.py"],
                "the directory holds the script and no file under another name"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// parquet_export (activate) — the terminal Parquet output as a first-class asset.
//
// Replaces the opaque `COPY … (COMPRESSION zstd)` step whose SQL the engine can't
// introspect, so it becomes a graph island that can silently skip and ship a stale
// artifact. By declaring `reads: [input]`, the export sits *in* the graph downstream
// of the table it exports — no manual `depends_on`, no silent stale-ship.
// ─────────────────────────────────────────────────────────────────────────────

struct ParquetExport;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct ParquetExportConfig {
    /// Source table or view in the pipeline DB to export.
    input: String,
    /// Destination Parquet path, relative to the manifest directory.
    dest: String,
    /// Parquet codec. Defaults to `zstd`.
    #[serde(default = "default_zstd")]
    compression: String,
    /// Optional Parquet row-group size.
    #[serde(default)]
    row_group_size: Option<u64>,
    /// Optional `ORDER BY` clause applied to the export.
    #[serde(default)]
    order_by: Option<String>,
    /// Optional Parquet **key-value metadata**, written into the file's footer.
    ///
    /// Keys and values are both strings and are written as their **UTF-8 bytes**.
    /// Parquet's footer map is untyped bytes, so DuckDB reads them back as `BLOB`:
    /// `SELECT decode(key), decode(value) FROM parquet_kv_metadata('f.parquet')`
    /// recovers the strings. **`value::VARCHAR` does not** — casting a `BLOB` to
    /// `VARCHAR` yields DuckDB's escaped rendering (`"` becomes `\x22`), not the
    /// text that was written. `decode()` is the read-back.
    ///
    /// Deliberately untyped: this operator carries whatever a protocol wants
    /// stamped and takes no view on what the keys mean.
    ///
    /// A `BTreeMap`, so the entries are emitted in sorted key order however the
    /// `with:` block lists them. Parquet stores the map as an ordered list and
    /// DuckDB writes it in the order given, so an unordered map here would move
    /// the output bytes between runs. See [`parquet_export_sql`].
    #[serde(default)]
    metadata: BTreeMap<String, String>,
    /// A Data Package descriptor to write into the footer under
    /// [`DESCRIPTOR_KEY`], in its [`embedded_descriptor`] form, so the file
    /// describes itself from its own address.
    #[serde(default)]
    descriptor: Option<String>,
    /// Where the finished descriptor goes: `descriptor` with the chosen
    /// resource's `bytes` and `hash` measured off the written file, and `created`
    /// carried over when the file is the one published before.
    #[serde(default)]
    descriptor_out: Option<String>,
    /// The resource `descriptor_out` measures, by name; needed only when the
    /// descriptor declares more than one.
    #[serde(default)]
    resource: Option<String>,
    /// A descriptor of the copy published before, read for its `created`.
    /// Omitted: `descriptor_out` as the last run left it.
    #[serde(default)]
    carry_created_from: Option<String>,
}

/// The footer key a self-describing Parquet carries its descriptor under: the
/// filename the Data Package standard gives it, so a reader looking for it
/// needs nothing else to know.
pub(crate) const DESCRIPTOR_KEY: &str = "datapackage.json";

fn default_zstd() -> String {
    "zstd".to_string()
}

/// The files the descriptor half of an export reads and writes, resolved against
/// the Protocol's directory: what `run` acts on for those keys.
struct DescriptorFiles {
    /// The descriptor written into the footer.
    descriptor: Option<PathBuf>,
    /// Where the finished descriptor goes.
    out: Option<PathBuf>,
    /// The resource `out` measures, by name.
    resource: Option<String>,
    /// The finished descriptor of the copy published before, read for its
    /// `created`, with the key that names it.
    previous: Option<(&'static str, PathBuf)>,
}

impl ParquetExportConfig {
    /// The descriptor files this export reads and writes. With `descriptor_out`
    /// set and `carry_created_from` left out, the previous copy is `descriptor_out`
    /// as the last run left it, as the schema says.
    fn descriptor_files(&self, dir: &Path) -> DescriptorFiles {
        DescriptorFiles {
            descriptor: self.descriptor.as_ref().map(|p| dir.join(p)),
            out: self.descriptor_out.as_ref().map(|p| dir.join(p)),
            resource: self.resource.clone(),
            previous: self
                .descriptor_out
                .as_ref()
                .map(|out| match &self.carry_created_from {
                    Some(from) => ("carry_created_from", dir.join(from)),
                    None => ("descriptor_out", dir.join(out)),
                }),
        }
    }

    fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("parquet_export: invalid `with:` config: {}", e))
        })?;
        cfg.check_descriptor_keys()?;
        Ok(cfg)
    }

    /// The descriptor keys hang together: each of the others needs the one it
    /// serves, no key names a file another key writes, and `metadata` leaves the
    /// descriptor's footer key to `descriptor`.
    fn check_descriptor_keys(&self) -> Result<()> {
        let invalid =
            |msg: String| Err(Error::ManifestValidation(format!("parquet_export: {msg}")));
        if self.descriptor.is_none() {
            for (key, set) in [
                ("descriptor_out", self.descriptor_out.is_some()),
                ("resource", self.resource.is_some()),
                ("carry_created_from", self.carry_created_from.is_some()),
            ] {
                if set {
                    return invalid(format!(
                        "`{key}` needs `descriptor`, the descriptor it finishes"
                    ));
                }
            }
        }
        if self.descriptor_out.is_none() {
            for (key, set) in [
                ("resource", self.resource.is_some()),
                ("carry_created_from", self.carry_created_from.is_some()),
            ] {
                if set {
                    return invalid(format!(
                        "`{key}` needs `descriptor_out`, the finished descriptor it goes into"
                    ));
                }
            }
        }
        if let Some(out) = &self.descriptor_out {
            if Some(out) == self.descriptor.as_ref() {
                return invalid(format!(
                    "`descriptor_out` names `descriptor`'s own file ({out}); a step that \
                     writes what it reads rewrites its own input, so name another file"
                ));
            }
            if out == &self.dest {
                return invalid(format!("`descriptor_out` and `dest` both name {out}"));
            }
        }
        if self.descriptor.is_some() && self.metadata.contains_key(DESCRIPTOR_KEY) {
            return invalid(format!(
                "`metadata` declares `{DESCRIPTOR_KEY}`, the key `descriptor` writes; \
                 drop one of them"
            ));
        }
        Ok(())
    }
}

/// A JSON value that keeps each object's keys in the order they were read.
///
/// arc's `serde_json` sorts object keys, so a descriptor round-tripped through
/// `serde_json::Value` would come back reordered: `name` and `title` after
/// `resources`, and the finished descriptor no longer diffing line by line against
/// the one describe wrote. This keeps the author's order, and so the footer's
/// bytes, without changing how the rest of arc writes JSON.
#[derive(Deserialize, serde::Serialize, Clone, Debug, PartialEq)]
#[serde(untagged)]
enum OrderedJson {
    Object(Descriptor),
    Array(Vec<OrderedJson>),
    Scalar(serde_json::Value),
}

/// A descriptor document: a JSON object, its keys in their written order.
type Descriptor = indexmap::IndexMap<String, OrderedJson>;

impl OrderedJson {
    fn as_str(&self) -> Option<&str> {
        match self {
            OrderedJson::Scalar(value) => value.as_str(),
            _ => None,
        }
    }
}

/// The objects of a descriptor's `resources` list; empty when it has none.
fn resources(descriptor: &Descriptor) -> Vec<&Descriptor> {
    match descriptor.get("resources") {
        Some(OrderedJson::Array(list)) => list
            .iter()
            .filter_map(|r| match r {
                OrderedJson::Object(o) => Some(o),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn resource_mut(descriptor: &mut Descriptor, index: usize) -> Option<&mut Descriptor> {
    match descriptor.get_mut("resources") {
        Some(OrderedJson::Array(list)) => match list.get_mut(index) {
            Some(OrderedJson::Object(o)) => Some(o),
            _ => None,
        },
        _ => None,
    }
}

fn resource_name(resource: &Descriptor) -> Option<&str> {
    resource.get("name").and_then(OrderedJson::as_str)
}

/// The descriptor as it travels inside the file it describes: the package less
/// its `created`, and each resource less its `bytes` and `hash`.
///
/// A file cannot state its own size or digest, because stating them changes
/// them, and `created` is the wall-clock time the descriptor was written, which
/// would make a rerun over unchanged data a different file. All three stay in the
/// finished descriptor beside the file. The lake's stored descriptor drops the
/// same three ([`crate::lake::meta`]).
fn embedded_descriptor(descriptor: &Descriptor) -> Descriptor {
    let mut copy = descriptor.clone();
    copy.shift_remove("created");
    if let Some(OrderedJson::Array(list)) = copy.get_mut("resources") {
        for resource in list.iter_mut() {
            if let OrderedJson::Object(o) = resource {
                o.shift_remove("bytes");
                o.shift_remove("hash");
            }
        }
    }
    copy
}

/// A descriptor as text: two-space indent, non-ASCII written as itself, and a
/// trailing newline, the layout `datapackage_describe` writes, so a copy read back
/// out of a footer diffs against the file beside it line by line.
fn descriptor_text(descriptor: &Descriptor) -> String {
    let mut text =
        serde_json::to_string_pretty(descriptor).expect("a JSON value always serialises");
    text.push('\n');
    text
}

/// A descriptor file: a JSON object declaring at least one resource, each an object.
fn read_descriptor(path: &Path, key: &str) -> Result<Descriptor> {
    let failed = |msg: String| Error::StepFailed {
        step: String::new(),
        code: 1,
        stderr: format!("parquet_export: `{key}` {}: {msg}", path.display()),
    };
    let text = std::fs::read_to_string(path).map_err(|e| failed(e.to_string()))?;
    let document: OrderedJson =
        serde_json::from_str(&text).map_err(|e| failed(format!("not JSON: {e}")))?;
    let OrderedJson::Object(document) = document else {
        return Err(failed("is not a JSON object".into()));
    };
    match document.get("resources") {
        Some(OrderedJson::Array(list))
            if !list.is_empty() && list.iter().all(|r| matches!(r, OrderedJson::Object(_))) =>
        {
            Ok(document)
        }
        _ => Err(failed(
            "must declare `resources`, a non-empty list of objects".into(),
        )),
    }
}

/// Which resource of `descriptor` is the written file: the one named `name`, or
/// the only one when no name is given.
fn chosen_resource(
    descriptor: &Descriptor,
    name: Option<&str>,
) -> std::result::Result<usize, String> {
    let resources = resources(descriptor);
    match name {
        Some(name) => resources
            .iter()
            .position(|r| resource_name(r) == Some(name))
            .ok_or_else(|| format!("declares no resource named `{name}`")),
        None if resources.len() == 1 => Ok(0),
        None => {
            let names: Vec<&str> = resources
                .iter()
                .map(|r| resource_name(r).unwrap_or("?"))
                .collect();
            Err(format!(
                "declares {} resources ({}); name the one `dest` is with `resource`",
                resources.len(),
                names.join(", ")
            ))
        }
    }
}

/// The `created` a descriptor of an earlier copy vouches for: its own, when its
/// resource (by `name`, or its only one) declares `hash`. `None` when it declares
/// neither, or when the hashes differ, in which case the fresh `created` is the
/// truthful one.
fn carried_created(previous: &Descriptor, name: Option<&str>, hash: &str) -> Option<String> {
    let resources = resources(previous);
    let resource = match name {
        Some(name) => *resources.iter().find(|r| resource_name(r) == Some(name))?,
        None if resources.len() == 1 => resources[0],
        None => return None,
    };
    if resource.get("hash").and_then(OrderedJson::as_str) != Some(hash) {
        return None;
    }
    previous
        .get("created")
        .and_then(OrderedJson::as_str)
        .filter(|created| !created.is_empty())
        .map(str::to_string)
}

/// `(size, "sha256:<hex>")` of a whole file, the form a Data Package resource
/// declares its `bytes` and `hash` in.
fn measure_file(path: &Path) -> std::io::Result<(u64, String)> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    let mut size = 0u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
        size += read as u64;
    }
    Ok((size, format!("sha256:{:x}", digest.finalize())))
}

/// A DuckDB single-quoted string literal: wrap in `'` and double any interior `'`.
///
/// That is the whole escape — a plain `'…'` literal in DuckDB processes no backslash
/// escapes (unlike `E'…'`), so a backslash, a newline and a `"` all pass through as
/// themselves. Verified against DuckDB 1.5.4 for `\`, LF and `"`.
pub(crate) fn sql_string_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Build the `COPY … TO … (…)` statement a `parquet_export` step executes, with
/// `metadata` as the footer's key-value map: the step's `metadata`, plus its
/// descriptor under [`DESCRIPTOR_KEY`] when it embeds one.
///
/// Split out of [`Operator::run`] so the statement — and above all its option list,
/// which is where the output bytes are decided — is testable without a DuckDB
/// connection or a written file.
///
/// **Byte-reproducibility.** An export declaring no `metadata` emits no
/// `KV_METADATA` option at all, so its statement is character-identical to the one
/// this operator built before key-value metadata existed and its output bytes do not
/// move. An export that does declare metadata necessarily changes the footer and so
/// the file's hash; the `order_by` clause that makes an export reproducible still
/// does, because the entries are emitted in sorted key order. An empty map takes the
/// no-metadata path for the same reason it must: DuckDB rejects `KV_METADATA {}` as a
/// syntax error.
fn parquet_export_sql(
    cfg: &ParquetExportConfig,
    metadata: &BTreeMap<String, String>,
    dest: &Path,
) -> String {
    let order = cfg
        .order_by
        .as_deref()
        .map(|o| format!(" ORDER BY {}", o))
        .unwrap_or_default();
    let mut opts = format!("FORMAT parquet, COMPRESSION {}", cfg.compression);
    if let Some(rg) = cfg.row_group_size {
        opts.push_str(&format!(", ROW_GROUP_SIZE {}", rg));
    }
    if !metadata.is_empty() {
        let entries: Vec<String> = metadata
            .iter()
            .map(|(k, v)| format!("{}: {}", sql_string_literal(k), sql_string_literal(v)))
            .collect();
        opts.push_str(&format!(", KV_METADATA {{{}}}", entries.join(", ")));
    }
    format!(
        "COPY (SELECT * FROM {input}{order}) TO '{dest}' ({opts});",
        input = cfg.input,
        order = order,
        dest = dest.display(),
        opts = opts,
    )
}

impl Operator for ParquetExport {
    fn name(&self) -> &'static str {
        "parquet_export"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 1, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = ParquetExportConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input.clone(), crate::asset_kind::AssetKind::Table);
        if let Some(descriptor) = &cfg.descriptor {
            assets.record_reads(descriptor.clone(), crate::asset_kind::AssetKind::File);
        }
        if let Some(previous) = &cfg.carry_created_from {
            assets.record_reads(previous.clone(), crate::asset_kind::AssetKind::File);
        }
        assets.record_produces(cfg.dest.clone(), crate::asset_kind::AssetKind::File);
        if let Some(out) = &cfg.descriptor_out {
            assets.record_produces(out.clone(), crate::asset_kind::AssetKind::File);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = ParquetExportConfig::parse(with)?;
        let dest = ctx.dir.join(&cfg.dest);
        if let Some(parent) = dest.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let failed = |msg: String| Error::StepFailed {
            step: String::new(),
            code: 1,
            stderr: format!("parquet_export: {msg}"),
        };

        let files = cfg.descriptor_files(ctx.dir);
        let descriptor = match &files.descriptor {
            Some(path) => Some(read_descriptor(path, "descriptor")?),
            None => None,
        };
        let resource = match (&descriptor, &files.out) {
            (Some(descriptor), Some(_)) => Some(
                chosen_resource(descriptor, files.resource.as_deref())
                    .map_err(|e| failed(format!("`descriptor` {e}")))?,
            ),
            _ => None,
        };
        // Read before the export, since by default it is the finished descriptor
        // this step is about to replace.
        let previous = match &files.previous {
            Some((key, path)) if path.exists() => Some(read_descriptor(path, key)?),
            _ => None,
        };

        let mut metadata = cfg.metadata.clone();
        if let Some(descriptor) = &descriptor {
            metadata.insert(
                DESCRIPTOR_KEY.to_string(),
                descriptor_text(&embedded_descriptor(descriptor)),
            );
        }
        let sql = parquet_export_sql(&cfg, &metadata, &dest);

        let conn = crate::scratch_duckdb::open(ctx.db_path).map_err(|e| Error::StepFailed {
            step: String::new(),
            code: 1,
            stderr: format!("parquet_export: open db {}: {}", ctx.db_path.display(), e),
        })?;
        conn.execute_batch(&sql).map_err(|e| Error::StepFailed {
            step: String::new(),
            code: 1,
            stderr: format!("parquet_export: {}", e),
        })?;

        let mut said = String::new();
        if let (Some(mut finished), Some(out), Some(index)) =
            (descriptor, &cfg.descriptor_out, resource)
        {
            let (size, hash) = measure_file(&dest)
                .map_err(|e| failed(format!("measure {}: {e}", dest.display())))?;
            let name = resources(&finished)[index]
                .get("name")
                .and_then(OrderedJson::as_str)
                .map(str::to_string);
            if let Some(created) = previous
                .as_ref()
                .and_then(|previous| carried_created(previous, name.as_deref(), &hash))
            {
                said = format!("{} is unchanged; {out} keeps created {created}\n", cfg.dest);
                finished.insert("created".into(), OrderedJson::Scalar(created.into()));
            }
            let entry = resource_mut(&mut finished, index)
                .expect("read_descriptor admits only object resources");
            entry.insert("bytes".into(), OrderedJson::Scalar(size.into()));
            entry.insert("hash".into(), OrderedJson::Scalar(hash.into()));
            let out_path = files.out.as_ref().expect("`descriptor_out` is set");
            if let Some(parent) = out_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            crate::edit::write_atomic(out_path, descriptor_text(&finished).as_bytes())
                .map_err(|e| failed(format!("write `descriptor_out` {out}: {e}")))?;
        }

        Ok(StepOutput {
            stderr: said,
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// http_fetch (ingress) — the curl/wget of the catalog: an authenticated GET
// streamed atomically to `out`, with a **content-freshness contract**.
//
// Built on **ureq** — already an arcform dependency, blocking, ~0 transitive
// weight, http/https only. Resilience (retry + backoff) comes from the ENGINE's
// step-retry loop, which already wraps every op run via `defaults.retry`. A
// default User-Agent is always set (gov registries — SEC — 403 a missing UA) and
// any `headers` the Protocol supplies are layered on top.
//
// The one thing `command: curl` can't give cleanly, and the reason this operator
// is worth owning: the **freshness contract** ([`crate::ingress_meta`]). Every
// fetch records the remote identity (ETag / Last-Modified / sha256) in a sidecar
// `<out>.arcmeta`; the next run replays it as an `If-None-Match` conditional
// request, so an unchanged 127 MB remote answers `304` and is not re-downloaded.
// The validator recorded is the first hop's where that hop offers one, and the
// last hop's otherwise — see the redirect loop in `run`.
// Paired with the `fresh` precondition (which HEAD-probes the same sidecar), a
// step re-runs — and propagates downstream — only when the remote actually
// changed: content-addressed ingress, not the clock-based mtime `modified_after`.
// This is the workhorse that retires `fetch_edgar`/`fetch_gleif` and the SEC fetch.
//
// REACHABILITY (2026-07-24). This operator, `html_link_discover`, and the `fresh`
// precondition are the crate's only ureq users, and ureq is the only runtime-linked
// consumer of the rustls/ring TLS stack. None of them is reachable through the
// published library surface — `arcform::spec` exports the spec loader alone (src/lib.rs);
// the engine, the operator catalog, and this operator are all private. A pipeline is
// only ever run through the `arc` CLI. So a crate linking arc with
// `default-features = false` — brightfield's desktop shell, which wants only the spec
// loader — cannot call this path, yet before this gating still compiled ureq (and
// rustls + ring) into its binary as dead weight. The path is therefore gated behind
// `http-fetch` (Cargo.toml), which `cli` pulls in; a no-CLI consumer drops ureq and
// its whole TLS stack from the build. (DuckDB still links in via the private engine,
// which is a separate, larger surface — out of scope here.)
// ─────────────────────────────────────────────────────────────────────────────

/// One secret-backed HTTP header declaration under `headers_env:`.
///
/// Either a bare environment-variable name (`X-API-Key: MY_KEY`) or a mapping with optional
/// header-safe ASCII prefix/suffix (`Authorization: { env: API_TOK, prefix: "Bearer " }`).
#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug, Clone, PartialEq, Eq))]
#[serde(untagged)]
enum HeaderSecret {
    Bare(String),
    Detailed(HeaderSecretDetail),
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug, Clone, PartialEq, Eq))]
#[serde(deny_unknown_fields)]
struct HeaderSecretDetail {
    env: String,
    #[serde(default)]
    prefix: Option<String>,
    #[serde(default)]
    suffix: Option<String>,
}

impl HeaderSecret {
    fn env_var(&self) -> &str {
        match self {
            HeaderSecret::Bare(var) => var.as_str(),
            HeaderSecret::Detailed(d) => d.env.as_str(),
        }
    }

    #[cfg(any(feature = "http-fetch", feature = "opendal", test))]
    fn format_value(&self, resolved: &str) -> String {
        match self {
            HeaderSecret::Bare(_) => resolved.to_string(),
            HeaderSecret::Detailed(d) => format!(
                "{}{}{}",
                d.prefix.as_deref().unwrap_or(""),
                resolved,
                d.suffix.as_deref().unwrap_or("")
            ),
        }
    }

    fn validate(&self, op: &str, header_name: &str) -> Result<()> {
        if !crate::secrets::is_env_var_name(self.env_var()) {
            // Never echo the rejected value: authors occasionally paste a live token here.
            return Err(Error::ManifestValidation(format!(
                "{op}: `headers_env.{header_name}` must reference an environment-variable name \
                 matching [A-Za-z_][A-Za-z0-9_]*"
            )));
        }
        if let HeaderSecret::Detailed(d) = self {
            for (field, val) in [("prefix", &d.prefix), ("suffix", &d.suffix)] {
                if let Some(text) = val {
                    let safe = !text.is_empty()
                        && text
                            .bytes()
                            .all(|b| b == b'\t' || (0x20..=0x7E).contains(&b));
                    if !safe {
                        return Err(Error::ManifestValidation(format!(
                            "{op}: `headers_env.{header_name}.{field}` must be non-empty ASCII \
                             header-safe text"
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Validate `headers:` and `headers_env:` on an HTTP ingress operator:
/// - refuses literal `Authorization` and `Cookie` in `headers:` (directing to `headers_env:`),
/// - refuses case-insensitive duplicate header names across `headers:` and `headers_env:`,
/// - validates every `headers_env:` name and env-var reference without echoing secret values.
fn validate_headers_and_env(
    op: &str,
    headers: &BTreeMap<String, String>,
    headers_env: &BTreeMap<String, HeaderSecret>,
) -> Result<()> {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for k in headers.keys() {
        if k.eq_ignore_ascii_case("authorization") || k.eq_ignore_ascii_case("cookie") {
            return Err(Error::ManifestValidation(format!(
                "{op}: literal `{k}` header is refused in `headers:`; declare it under \
                 `headers_env:` referencing an environment variable instead"
            )));
        }
        let lower = k.to_ascii_lowercase();
        if !seen.insert(lower) {
            return Err(Error::ManifestValidation(format!(
                "{op}: duplicate header `{k}` (header names are case-insensitive)"
            )));
        }
    }
    for (k, secret) in headers_env {
        if !crate::secrets::is_http_header_name(k) {
            return Err(Error::ManifestValidation(format!(
                "{op}: `headers_env` key `{k}` is not a valid HTTP header name"
            )));
        }
        let lower = k.to_ascii_lowercase();
        if !seen.insert(lower) {
            return Err(Error::ManifestValidation(format!(
                "{op}: duplicate header `{k}` across `headers:` and `headers_env:` \
                 (header names are case-insensitive)"
            )));
        }
        secret.validate(op, k)?;
    }
    Ok(())
}

fn headers_env_requirements(
    headers_env: &BTreeMap<String, HeaderSecret>,
) -> Vec<crate::secrets::SecretRequirement> {
    headers_env
        .iter()
        .map(|(header, secret)| crate::secrets::SecretRequirement {
            env_var: secret.env_var().to_string(),
            slot: format!("header:{}", header.to_ascii_lowercase()),
            group_kind: None,
            required: true,
            sensitive: true,
        })
        .collect()
}

#[cfg(any(feature = "http-fetch", feature = "opendal", test))]
fn resolve_headers_env(
    headers_env: &BTreeMap<String, HeaderSecret>,
    ctx: &OpContext,
) -> Result<Vec<(String, String)>> {
    let mut resolved = Vec::with_capacity(headers_env.len());
    for (header, secret) in headers_env {
        let val = ctx.secret(secret.env_var())?;
        resolved.push((header.clone(), secret.format_value(val)));
    }
    Ok(resolved)
}

struct HttpFetch;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct HttpFetchConfig {
    /// Source URL (http/https).
    url: String,
    /// Destination path, relative to the manifest directory. Written atomically.
    out: String,
    /// Extra non-secret request headers. A default `User-Agent` is set unless overridden here.
    #[serde(default)]
    headers: BTreeMap<String, String>,
    /// Secret-backed request headers resolved at run time from declared environment variables.
    #[serde(default)]
    headers_env: BTreeMap<String, HeaderSecret>,
    /// The artifact's SHA-256, pinned by the Protocol. Naming the bytes is the one
    /// thing that lets the fetch skip revalidation: a run cannot disagree with an
    /// origin it never asks, and the manifest has said which bytes it wants.
    #[serde(default)]
    sha256: Option<String>,
}

impl HttpFetchConfig {
    fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("http_fetch: invalid `with:` config: {}", e))
        })?;
        validate_headers_and_env("http_fetch", &cfg.headers, &cfg.headers_env)?;
        Ok(cfg)
    }

    /// The pinned digest, normalised, or a manifest error naming the bad value — a
    /// pin that cannot match anything is a typo, and a typo that reads as "always
    /// re-download" would be the worst of both.
    fn pinned_digest(&self) -> Result<Option<String>> {
        match self.sha256.as_deref() {
            None => Ok(None),
            Some(raw) => crate::fetch_cache::parse_digest(raw)
                .map(Some)
                .ok_or_else(|| {
                    Error::ManifestValidation(format!(
                        "http_fetch: `sha256: {raw}` is not a SHA-256 (expected 64 hex characters)"
                    ))
                }),
        }
    }

    /// Whether the request carries a credential. The shared cache is keyed by URL, so
    /// it cannot tell one credential's bytes from another's — a credentialed fetch
    /// therefore neither reads from it nor writes to it. Literal `Authorization` and
    /// `Cookie` headers are refused at parse time, so any `headers_env` entry marks
    /// the fetch credentialed.
    fn is_credentialed(&self) -> bool {
        !self.headers_env.is_empty()
    }
}

/// The headers a request from `http_fetch` or `html_link_discover` carries, in the
/// order they are set: arc's User-Agent first, then the Protocol's literal `headers`,
/// then (when `credentials` is true) every secret-backed `headers_env` header. With
/// `credentials` false — on any HTTP redirect hop — every secret-backed header (as well
/// as `Authorization` and `Cookie` defensively) is left out so credentials never leak
/// across a redirect.
#[cfg(any(feature = "http-fetch", test))]
fn request_headers(
    headers: &BTreeMap<String, String>,
    secret_headers: &[(String, String)],
    credentials: bool,
) -> Vec<(String, String)> {
    let user_agent = crate::user_agent::naming_caller(crate::ingress_meta::DEFAULT_UA);
    let mut out = vec![("User-Agent".to_string(), user_agent)];
    for (k, v) in headers {
        let credential =
            k.eq_ignore_ascii_case("authorization") || k.eq_ignore_ascii_case("cookie");
        if credential && !credentials {
            continue;
        }
        out.push((k.clone(), v.clone()));
    }
    if credentials {
        for (k, v) in secret_headers {
            out.push((k.clone(), v.clone()));
        }
    }
    out
}

/// Header carrying the validator of the content a redirect points at, as opposed to
/// the validator of the redirect response itself.
#[cfg(feature = "http-fetch")]
const LINKED_ETAG: &str = "X-Linked-ETag";

/// Redirect hops followed before the fetch gives up. Matches ureq's own default.
#[cfg(feature = "http-fetch")]
const MAX_REDIRECTS: u32 = 5;

/// What a hop of the redirect chain said about the artifact. The fetch keeps the
/// first hop's where that hop offers a validator, because that is the hop `url`
/// addresses; where it offers none, the last hop's, and the conditional request is
/// forwarded down the chain to reach it.
#[cfg(feature = "http-fetch")]
#[derive(Default)]
struct RemoteIdentity {
    etag: Option<String>,
    last_modified: Option<String>,
    content_sha256: Option<String>,
}

#[cfg(feature = "http-fetch")]
impl RemoteIdentity {
    /// True when the hop offered nothing a conditional request could be built from.
    fn offers_nothing(&self) -> bool {
        self.etag.is_none() && self.last_modified.is_none() && self.content_sha256.is_none()
    }

    fn read(resp: &ureq::Response) -> Self {
        let linked = resp.header(LINKED_ETAG).map(str::to_string);
        Self {
            content_sha256: linked.as_deref().and_then(sha256_validator),
            // `ETag` is the response's own validator and is preferred where the
            // origin sends one; a redirect that sends only `LINKED_ETAG` has that
            // header as its sole offered validator.
            etag: resp
                .header("ETag")
                .map(str::to_string)
                .or_else(|| linked.clone()),
            last_modified: resp.header("Last-Modified").map(str::to_string),
        }
    }
}

/// The digest inside a validator that is a bare 64-character hex string, unquoted
/// and lowercased. `None` for any other shape.
#[cfg(feature = "http-fetch")]
fn sha256_validator(validator: &str) -> Option<String> {
    let v = validator.trim().trim_start_matches("W/").trim_matches('"');
    (v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit())).then(|| v.to_ascii_lowercase())
}

/// Resolve a `Location` against the URL that issued it, so a relative redirect
/// target is followed the way ureq would have followed it.
#[cfg(feature = "http-fetch")]
fn join_location(base: &str, location: &str) -> Option<String> {
    Some(url::Url::parse(base).ok()?.join(location).ok()?.to_string())
}

/// The remote is unchanged: the artifact and its sidecar stay as they are.
#[cfg(feature = "http-fetch")]
fn unchanged() -> StepOutput {
    StepOutput {
        stderr: String::new(),
        stdout: None,
        report: None,
        child_run: None,
    }
}

/// Map any fetch/IO failure to the retryable `StepFailed` so the engine's
/// step-retry loop re-attempts it with backoff.
fn fetch_failed(msg: String) -> Error {
    Error::StepFailed {
        step: String::new(), // runner overwrites with the step name
        code: 1,
        stderr: msg,
    }
}

/// Best-effort wall-clock stamp on a sidecar — audit only, and the one field a
/// cached run cannot reproduce from an uncached one.
#[cfg(feature = "http-fetch")]
fn now_unix() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

/// A record pairing **this step's** addressing (its `url` and request headers) with
/// `entry`'s content identity, which is the half the shared cache verified against bytes.
///
/// It is the sidecar this Protocol writes for bytes the shared cache supplied, and the
/// equality is the whole of local≡cached parity: the record a cached run leaves behind is
/// the record the transfer would have left, field for field, down to `fetched_unix`,
/// which is a clock and differs between any two runs.
#[cfg(feature = "http-fetch")]
fn adopt(
    cfg: &HttpFetchConfig,
    entry: &crate::ingress_meta::FetchMeta,
) -> crate::ingress_meta::FetchMeta {
    crate::ingress_meta::FetchMeta {
        url: cfg.url.clone(),
        request_headers: cfg.headers.clone(),
        etag: entry.etag.clone(),
        last_modified: entry.last_modified.clone(),
        sha256: entry.sha256.clone(),
        content_sha256: entry.content_sha256.clone(),
        fetched_unix: now_unix(),
    }
}

/// The sidecar for a **pinned** artifact the fetch did not transfer. Where the shared
/// entry is the pinned bytes it also carries the validators, so a later run of the
/// same Protocol *without* the pin still has something to revalidate with; where it
/// is not, the digest is all that is known and the sidecar says so.
#[cfg(feature = "http-fetch")]
fn pinned_meta(
    cfg: &HttpFetchConfig,
    digest: &str,
    entry: Option<&crate::ingress_meta::FetchMeta>,
) -> crate::ingress_meta::FetchMeta {
    match entry.filter(|e| e.sha256.eq_ignore_ascii_case(digest)) {
        Some(e) => adopt(cfg, e),
        None => crate::ingress_meta::FetchMeta {
            url: cfg.url.clone(),
            request_headers: cfg.headers.clone(),
            sha256: digest.to_string(),
            fetched_unix: now_unix(),
            ..Default::default()
        },
    }
}

/// Copy a cache entry into the Protocol and leave the sidecar an uncached fetch would
/// have left. The one line of output is the point of the feature being visible: a run
/// that says nothing is indistinguishable from one that downloaded 127 MB again.
#[cfg(feature = "http-fetch")]
fn serve_from_cache(
    cache: &crate::fetch_cache::FetchCache,
    cfg: &HttpFetchConfig,
    meta: &crate::ingress_meta::FetchMeta,
    out: &Path,
) -> Result<StepOutput> {
    cache.materialise(meta, out).map_err(|e| {
        fetch_failed(format!(
            "http_fetch: {} from the shared cache: {}",
            cfg.url, e
        ))
    })?;
    let _ = crate::ingress_meta::write(out, meta);
    {
        let style = crate::terminal::Style::stderr();
        eprintln!(
            "{} {} from the shared fetch cache — no transfer",
            style.dimmed("cached:"),
            cfg.out
        );
    }
    Ok(unchanged())
}

/// Non-retryable refusal when the bytes a fetch would land, keep or materialise
/// do not match the Protocol's `sha256:` pin.
#[cfg(feature = "http-fetch")]
fn pin_mismatch(url: &str, got: &str, want: &str) -> Error {
    Error::StepExecution {
        step: "http_fetch".to_string(),
        source: std::io::Error::other(format!(
            "{url} served bytes hashing to {got}, but the Protocol pinned {want}"
        )),
    }
}

/// The remote is unchanged. Either the Protocol already holds the bytes (so `shared` is
/// `None` and its artifact and sidecar stay as they are; the shared cache is seeded only
/// from a transfer the run made, never from files already in a Protocol directory), or
/// the cache holds them and the Protocol does not, in which case they are copied in.
///
/// When `pin` is set, the kept or cached bytes must match the pin; otherwise the fetch
/// fails naming both digests without writing `out`. For an unpinned fetch, a `304` with
/// neither is a remote answering "unchanged" about bytes nobody has: nothing was
/// downloaded, so nothing changes here either. A pinned fetch cannot succeed with no
/// bytes at all.
#[cfg(feature = "http-fetch")]
fn keep_or_materialise(
    cfg: &HttpFetchConfig,
    out: &Path,
    pin: Option<&str>,
    prior: Option<&crate::ingress_meta::FetchMeta>,
    shared: Option<&crate::ingress_meta::FetchMeta>,
    cache: Option<&crate::fetch_cache::FetchCache>,
) -> Result<StepOutput> {
    if let Some(want) = pin {
        if let Some(held) = prior.or(shared) {
            let got = held.sha256.trim().to_ascii_lowercase();
            if !got.eq_ignore_ascii_case(want) {
                return Err(pin_mismatch(&cfg.url, &got, want));
            }
        } else {
            return Err(Error::StepExecution {
                step: "http_fetch".to_string(),
                source: std::io::Error::other(format!(
                    "{} answered 304 Not Modified with no local or cached bytes to satisfy pin {want}",
                    cfg.url
                )),
            });
        }
    }
    match (cache, shared) {
        (Some(c), Some(entry)) => serve_from_cache(c, cfg, &adopt(cfg, entry), out),
        _ => Ok(unchanged()),
    }
}

impl Operator for HttpFetch {
    fn name(&self) -> &'static str {
        "http_fetch"
    }

    fn ingress(&self) -> bool {
        true
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = HttpFetchConfig::parse(with)?;
        // A pin that cannot be a digest is a manifest error, and this is the
        // load-time gate — refusing it here means a run never starts on a pin that
        // could not have matched.
        cfg.pinned_digest()?;
        // The network source is not a graph node; only the local artifact is.
        let mut assets = OpAssets::default();
        assets.record_produces(cfg.out.clone(), crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn required_secrets(&self, with: &Value) -> Result<Vec<crate::secrets::SecretRequirement>> {
        let cfg = HttpFetchConfig::parse(with)?;
        Ok(headers_env_requirements(&cfg.headers_env))
    }

    #[cfg(not(feature = "http-fetch"))]
    fn missing_feature(&self) -> Option<&'static str> {
        Some("http-fetch")
    }

    #[cfg(not(feature = "http-fetch"))]
    fn run(&self, _with: &Value, _ctx: &OpContext) -> Result<StepOutput> {
        Err(transport_missing("http_fetch", "http_fetch", "http-fetch"))
    }

    #[cfg(feature = "http-fetch")]
    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        use std::io::{Read, Write};

        use sha2::{Digest, Sha256};

        use crate::ingress_meta::{self, FetchMeta};

        let cfg = HttpFetchConfig::parse(with)?;
        let pin = cfg.pinned_digest()?;
        let secret_headers = resolve_headers_env(&cfg.headers_env, ctx)?;
        let out = ctx.dir.join(&cfg.out);
        if let Some(parent) = out.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        // The shared cache, unless this fetch carries a credential — see
        // `is_credentialed`. Every use below is `Option`-guarded, so a run without one
        // takes exactly the path this operator took before the cache existed.
        let cache = ctx.cache.filter(|_| !cfg.is_credentialed());

        let prior = ingress_meta::read(&out).filter(|_| out.exists());
        let on_disk_hash = pin
            .as_ref()
            .and_then(|_| crate::fetch_cache::hash_file(&out).ok());

        // ── Pinned ───────────────────────────────────────────────────────────────
        // A pinned digest names the bytes, and bytes that are already named have
        // nothing to revalidate: the origin cannot tell this Protocol anything it did
        // not already say it wanted. This is the ONLY route that skips the origin, and
        // it is the reason the default route can afford not to.
        if let Some(ref want) = pin {
            if on_disk_hash.as_deref() == Some(want.as_str()) {
                return Ok(unchanged());
            }
            if let Some(c) = cache {
                // The URL first, then the digest on its own: an object filed by
                // another URL is still the artifact this manifest asked for, because
                // the manifest asked for it by hash.
                let entry = c.lookup(&cfg.url);
                let hit = entry
                    .as_ref()
                    .is_some_and(|e| e.sha256.eq_ignore_ascii_case(want))
                    || c.pinned_object(want).is_some();
                if hit {
                    let meta = pinned_meta(&cfg, want, entry.as_ref());
                    return serve_from_cache(c, &cfg, &meta, &out);
                }
            }
        }

        // ── Revalidated ──────────────────────────────────────────────────────────
        // What is known about these bytes already: the Protocol's own sidecar, which
        // describes the copy in `out`, or — when it has none — the shared cache's
        // entry for the same URL, verified on the way out of the store. Either way the
        // request below carries a validator, so an unchanged remote answers `304` and
        // the payload is not transferred a second time.
        //
        // When a pin is set and the bytes on disk no longer hash to the sidecar's
        // `sha256`, the sidecar's validators do not describe the file on disk. Dropping
        // `prior` avoids sending validators for bytes we no longer hold, so the origin
        // can re-send the pinned bytes (or fail the pin check if it serves other bytes)
        // instead of answering `304` forever.
        let prior = if pin.is_some() {
            prior.filter(|p| {
                on_disk_hash
                    .as_deref()
                    .is_some_and(|h| h.eq_ignore_ascii_case(p.sha256.trim()))
            })
        } else {
            prior
        };
        let shared = match (&prior, cache) {
            (None, Some(c)) => c.lookup(&cfg.url),
            _ => None,
        };
        let known = prior.as_ref().or(shared.as_ref());

        // Redirects are followed here rather than by ureq. ureq follows them itself by
        // default, and by the time it returns, the only headers left on the `Response`
        // are the last hop's — for a resolve URL that redirects to a signed, expiring
        // storage URL, that is the storage object's validator, which the origin does
        // not accept in a later `If-None-Match`.
        let agent = ureq::builder().redirects(0).build();
        let mut url = cfg.url.clone();
        let mut hop = 0u32;
        let mut identity = RemoteIdentity::default();

        let resp = loop {
            // Drop every secret-backed header (and `Authorization`/`Cookie`) on redirect
            // hops so a Protocol's credential never reaches whichever host the origin
            // points at.
            let mut req = agent.get(&url);
            for (k, v) in request_headers(&cfg.headers, &secret_headers, hop == 0) {
                req = req.set(&k, &v);
            }
            // The freshness contract: where this artifact has been fetched before —
            // by this Protocol, or by any Protocol, into the shared cache — replay the
            // stored ETag / Last-Modified as a conditional request. Sent on every hop,
            // because the stored validator belongs to whichever hop offered one — for
            // a redirect that carries no validator of its own that is the redirect
            // target, which is only asked if the header travels with the fetch. An
            // unchanged remote answers `304` and we keep the bytes.
            if let Some(p) = known {
                if let Some(ref etag) = p.etag {
                    req = req.set("If-None-Match", etag);
                }
                if let Some(ref lm) = p.last_modified {
                    req = req.set("If-Modified-Since", lm);
                }
            }

            let resp = match req.call() {
                Ok(resp) => resp,
                // 304 Not Modified — the remote is byte-unchanged. The Protocol's own
                // copy (and its sidecar) stay as they are, so its content identity —
                // hence downstream staleness — is stable; a Protocol with no copy of
                // its own takes the confirmed bytes from the shared cache.
                Err(ureq::Error::Status(304, _)) => {
                    return keep_or_materialise(
                        &cfg,
                        &out,
                        pin.as_deref(),
                        prior.as_ref(),
                        shared.as_ref(),
                        cache,
                    );
                }
                Err(e) => return Err(fetch_failed(format!("http_fetch: GET {}: {}", cfg.url, e))),
            };
            if resp.status() == 304 {
                return keep_or_materialise(
                    &cfg,
                    &out,
                    pin.as_deref(),
                    prior.as_ref(),
                    shared.as_ref(),
                    cache,
                );
            }

            if hop == 0 {
                identity = RemoteIdentity::read(&resp);
                // The origin declared the artifact's content hash in the response head.
                // Where it is the hash of bytes we already hold — in this Protocol or
                // in the shared cache — the body is not read at all, and the
                // declaration is recorded even if the sidecar predates the field, which
                // costs no transfer.
                //
                // The comparison is against `sha256` and nothing else, because `sha256`
                // is the one field of a record that has been hashed against the bytes
                // it describes: `FetchCache::store` refuses bytes that do not match it
                // and `FetchCache::lookup` re-hashes the object before returning it.
                // `content_sha256` is the origin's word carried verbatim from a response
                // head into the record, so a declaration matched against *it* is a
                // record confirming itself — and the case it would decide is the one
                // where the verified hash says these are other bytes.
                if let Some(declared) = identity.content_sha256.as_deref()
                    && let Some(p) = known
                    && p.sha256 == declared
                {
                    let step_out = keep_or_materialise(
                        &cfg,
                        &out,
                        pin.as_deref(),
                        prior.as_ref(),
                        shared.as_ref(),
                        cache,
                    )?;
                    if prior.is_some() && p.content_sha256.as_deref() != Some(declared) {
                        let mut refreshed = p.clone();
                        refreshed.content_sha256 = Some(declared.to_string());
                        let _ = ingress_meta::write(&out, &refreshed);
                    }
                    return Ok(step_out);
                }
            }

            let location = resp.header("Location").map(str::to_string);
            match location {
                Some(loc) if (300..400).contains(&resp.status()) => {
                    hop += 1;
                    if hop > MAX_REDIRECTS {
                        return Err(fetch_failed(format!(
                            "http_fetch: GET {}: more than {} redirects",
                            cfg.url, MAX_REDIRECTS
                        )));
                    }
                    url = join_location(&url, &loc).ok_or_else(|| {
                        fetch_failed(format!(
                            "http_fetch: GET {}: unresolvable redirect to {}",
                            cfg.url, loc
                        ))
                    })?;
                }
                _ => break resp,
            }
        };

        // An origin whose 3xx carries no `ETag`, `Last-Modified` or `X-Linked-ETag` —
        // the shape of an http→https upgrade or a release redirect — leaves nothing to
        // record, and a sidecar with no validator forfeits the next `304`. Take the
        // final hop's instead; the conditional above is sent to every hop, so it
        // reaches the hop that issued it.
        if identity.offers_nothing() {
            identity = RemoteIdentity::read(&resp);
        }

        // Stream to a sibling `.part` file, hashing as we go, then atomically rename —
        // a killed run never leaves a truncated artifact that looks complete.
        let tmp = out.with_extension("part");
        let mut reader = resp.into_reader();
        let mut file = std::fs::File::create(&tmp)
            .map_err(|e| fetch_failed(format!("http_fetch: create {}: {}", tmp.display(), e)))?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 65536];
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| fetch_failed(format!("http_fetch: read body {}: {}", cfg.url, e)))?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])
                .map_err(|e| fetch_failed(format!("http_fetch: write {}: {}", tmp.display(), e)))?;
            hasher.update(&buf[..n]);
        }
        let _ = file.sync_all();
        drop(file);
        let digest = format!("{:x}", hasher.finalize());

        // A pin the transfer does not satisfy is refused before the bytes land: the
        // manifest said which artifact it wanted and this is not it. Non-retryable —
        // the same URL will serve the same bytes on the next attempt — and the partial
        // file goes, so nothing downstream can read what was rejected.
        if let Some(ref want) = pin
            && !digest.eq_ignore_ascii_case(want)
        {
            let _ = std::fs::remove_file(&tmp);
            return Err(pin_mismatch(&cfg.url, &digest, want));
        }

        std::fs::rename(&tmp, &out)
            .map_err(|e| fetch_failed(format!("http_fetch: rename {}: {}", out.display(), e)))?;

        // Persist the content identity for next run's conditional request + the
        // `fresh` precondition's HEAD probe. Best-effort: a failed sidecar write
        // doesn't fail the fetch (it just forfeits the next conditional/skip).
        let meta = FetchMeta {
            url: cfg.url.clone(),
            request_headers: cfg.headers.clone(),
            etag: identity.etag,
            last_modified: identity.last_modified,
            sha256: digest,
            content_sha256: identity.content_sha256,
            fetched_unix: now_unix(),
        };
        let _ = ingress_meta::write(&out, &meta);
        // And file the bytes so the next Protocol to name this URL revalidates rather
        // than transfers. Best-effort for the same reason: a cache that will not take
        // a write costs a future transfer, not this one.
        if let Some(c) = cache {
            let _ = c.store(&meta, &out);
        }

        Ok(StepOutput {
            stderr: String::new(),
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// opendal_fetch (ingress) — the same fetch over **Apache OpenDAL**, a single
// operator that reads a scheme-dispatched `from` URL across 40+ backends
// (http/https, s3, gcs, azblob, …) with a built-in `RetryLayer` (per-request
// backoff, *on top of* the engine step-retry).
//
// MEASURED TRADE-OFF (2026-07-14 spike): OpenDAL's Http *builder* exposes only
// basic-auth / bearer — no header setter — but arbitrary request headers (a SEC
// User-Agent) ARE reachable by injecting a reqwest client (`default_headers`)
// through a custom `ReqwestTransport` (wired below; proven on the live SEC
// UA-gated fetch). The cost is +2 deps and ~25 lines of transport plumbing vs
// ureq's one `.set(k, v)`. OpenDAL also buffers the whole object in memory
// (blocking `read`) and needs a tokio runtime, where ureq streams with zero
// runtime. OpenDAL's genuine win is **s3://securelake** and multi-backend
// portability — one operator, many stores. Feature-gated behind `opendal`
// (Cargo.toml) so the default binary stays lean.
// ─────────────────────────────────────────────────────────────────────────────

struct OpendalFetch;

use crate::storage::OpendalCredential;
#[cfg(test)]
use crate::storage::OpendalCredentialKind;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[cfg_attr(not(feature = "opendal"), allow(dead_code))]
#[serde(deny_unknown_fields)]
struct OpendalFetchConfig {
    /// Scheme-dispatched source: `https://host/key`, `s3://bucket/key`, `r2://…`, `gcs://…`, `azblob://…`
    from: String,
    /// Destination path, relative to the manifest directory. Written atomically.
    to: String,
    /// Extra non-secret request headers (http/https only).
    #[serde(default)]
    headers: BTreeMap<String, String>,
    /// Secret-backed request headers resolved from declared environment variables (http/https only).
    #[serde(default)]
    headers_env: BTreeMap<String, HeaderSecret>,
    /// Optional explicit credential referencing environment-variable names.
    #[serde(default)]
    credential: Option<OpendalCredential>,
}

impl OpendalFetchConfig {
    fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("opendal_fetch: invalid `with:` config: {}", e))
        })?;
        validate_headers_and_env("opendal_fetch", &cfg.headers, &cfg.headers_env)?;
        if let Some(ref cred) = cfg.credential {
            cred.validate("opendal_fetch")?;
        }
        if let Some((scheme, _)) = cfg.from.split_once("://") {
            if !cfg.headers_env.is_empty() && !matches!(scheme, "http" | "https") {
                return Err(Error::ManifestValidation(format!(
                    "opendal_fetch: `headers_env` is only supported for http/https URLs, not '{scheme}://'"
                )));
            }
            if let Some(ref cred) = cfg.credential {
                if !cred.scheme_matches(scheme) {
                    return Err(Error::ManifestValidation(format!(
                        "opendal_fetch: `credential.type: {}` does not match URL scheme '{scheme}://'",
                        cred.kind.as_str()
                    )));
                }
            } else if scheme == "r2" {
                return Err(Error::ManifestValidation(
                    "opendal_fetch: `r2://` URLs require a `credential:` block".to_string(),
                ));
            } else if matches!(scheme, "azblob" | "az" | "azure") {
                return Err(Error::ManifestValidation(format!(
                    "opendal_fetch: `{scheme}://` URLs require a `credential:` block (type `azure`)"
                )));
            }
        }
        Ok(cfg)
    }

    /// The non-secret headers the http(s) backend's client sends with every request.
    #[cfg(any(feature = "opendal", test))]
    fn request_headers(&self) -> Vec<(String, String)> {
        self.headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

impl Operator for OpendalFetch {
    fn name(&self) -> &'static str {
        "opendal_fetch"
    }

    fn ingress(&self) -> bool {
        true
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = OpendalFetchConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_produces(cfg.to.clone(), crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn required_secrets(&self, with: &Value) -> Result<Vec<crate::secrets::SecretRequirement>> {
        let cfg = OpendalFetchConfig::parse(with)?;
        let mut reqs = Vec::new();
        if let Some(ref cred) = cfg.credential {
            reqs.extend(cred.requirements());
        }
        reqs.extend(headers_env_requirements(&cfg.headers_env));
        Ok(reqs)
    }

    #[cfg(not(feature = "opendal"))]
    fn missing_feature(&self) -> Option<&'static str> {
        Some("opendal")
    }

    #[cfg(not(feature = "opendal"))]
    fn run(&self, _with: &Value, _ctx: &OpContext) -> Result<StepOutput> {
        Err(transport_missing(
            "opendal_fetch",
            "opendal_fetch",
            "opendal",
        ))
    }

    #[cfg(feature = "opendal")]
    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        use opendal::layers::RetryLayer;

        let cfg = OpendalFetchConfig::parse(with)?;
        let out = ctx.dir.join(&cfg.to);
        if let Some(parent) = out.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        let (scheme, rest) = cfg.from.split_once("://").ok_or_else(|| {
            Error::ManifestValidation(format!(
                "opendal_fetch: `from` must be a scheme URL (https://…, s3://…, r2://…, gcs://…, azblob://…), got '{}'",
                cfg.from
            ))
        })?;
        // authority = host or bucket/container; path = the object key relative to backend root.
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));

        let http_opts = if matches!(scheme, "http" | "https") {
            let secret_headers = resolve_headers_env(&cfg.headers_env, ctx)?;
            let credentialed = !secret_headers.is_empty() || cfg.credential.is_some();
            let headers = cfg
                .request_headers()
                .into_iter()
                .chain(secret_headers)
                .collect();
            Some(crate::storage::HttpOperatorOptions {
                headers,
                credentialed,
            })
        } else {
            None
        };

        let op = crate::storage::build_operator(
            "opendal_fetch",
            scheme,
            authority,
            cfg.credential.as_ref(),
            http_opts,
            None,
            |var| ctx.secret(var).map(str::to_string),
            |var| ctx.optional_secret(var).map(str::to_string),
            fetch_failed,
        )?;
        let op = op.layer(RetryLayer::new());

        // OpenDAL's blocking bridge requires an entered tokio runtime.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| fetch_failed(format!("opendal_fetch: tokio runtime: {}", e)))?;
        let _guard = rt.enter();
        let bop = opendal::blocking::Operator::new(op)
            .map_err(|e| fetch_failed(format!("opendal_fetch: blocking bridge: {}", e)))?;
        let buf = bop
            .read(path)
            .map_err(|e| fetch_failed(format!("opendal_fetch: read {}: {}", cfg.from, e)))?;

        let tmp = out.with_extension("part");
        std::fs::write(&tmp, buf.to_vec())
            .map_err(|e| fetch_failed(format!("opendal_fetch: write {}: {}", tmp.display(), e)))?;
        std::fs::rename(&tmp, &out)
            .map_err(|e| fetch_failed(format!("opendal_fetch: rename {}: {}", out.display(), e)))?;

        Ok(StepOutput {
            stderr: String::new(),
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// datapackage_describe (activate) — emit the Frictionless datapackage.json from the
// built Parquet: finetype types every column (the machine half) overlaid with the
// curated descriptor.overrides.json (the hand half; overrides win, relational keys
// hard-checked against the Parquet).
//
// NATIVE RUST — no Python, no `uv`. This operator used to wrap an arcform-embedded
// copy of describe.py via the uv-run substrate (see CHANGELOG); the JSON merge is
// now `merge_datapackage` below, over `serde_json::Value`. A Frictionless Data
// Package is a specification, not a runtime, and merging two JSON objects needs
// nothing Python provided — so the machine-decidable half still comes from
// shelling the `finetype` CLI (`finetype profile … -o datapackage`, must be on
// PATH, exactly as before) via the shared [`run_process`] substrate, and only the
// merge that used to run inside describe.py moved into this process. The typing
// boundary is untouched: finetype decides what it decides, this operator still
// forms no opinion about column types, it only plumbs the two halves together.
//
// Verified byte-identical to the retired uv/Python path against the real Parquet +
// descriptor.overrides.json for all four published datasets, save the one field
// that was ALREADY non-deterministic before this change: `created`, the per-run
// timestamp `finetype profile` stamps into its own output on every invocation.
// `x-finetype-version` — stamped by this operator, not by finetype — matches
// exactly, because both runs resolve and shell the same `finetype` on PATH.
//
// Version deliberately NOT bumped (`1.0.0`, unchanged): the `with:` contract and
// the produced bytes are identical, matching the precedent set when
// `x-finetype-version` was added (also not a version bump — see CHANGELOG). The
// reproducibility guarantee `materialize_frozen_script`'s write-if-changed cache
// gave the embedded script — `op@<version>` addresses exact bytes, so a behaviour
// change is a version bump and a rebuild, never a silent edit — still holds, by a
// different and simpler mechanism: there is no separate script materialized at
// runtime anymore, so the operator's behaviour is entirely the compiled binary,
// exactly like every other in-process operator in this catalog
// (`parquet_export`, `archive_extract`, `finetype_validate`) that never needed
// `materialize_frozen_script` to make that same claim.
// ─────────────────────────────────────────────────────────────────────────────

/// The floor finetype version whose taxonomy types these datasets correctly. A
/// drifted, older binary on PATH once silently shipped wrong labels — the guard
/// below turns that into a stopped run. Bump this when a newer finetype is needed
/// for correct labels; a Protocol may override it with `expect_finetype_version`.
///
/// 0.6.54 is the release that stopped eight-digit numbers typing as confident
/// dates. Up to and including 0.6.53 the year-first and day-first compact date
/// leaves both validated on `^\d{8}$`, so any eight-digit token — a financial
/// figure, a surrogate key — came back as a high-confidence date WITH A `strptime`
/// TRANSFORM ATTACHED. That is worse than a wrong label: a consumer that follows
/// the transform gets a corrupted column, not a mislabelled one. 0.6.53 therefore
/// has to be refused as firmly as 0.6.52 was.
const MIN_FINETYPE_VERSION: &str = "0.6.54";

/// The first finetype release whose `profile` subcommand takes `--nominations <FILE>`.
/// A step that sets `nominations:` is held to this floor instead of
/// `MIN_FINETYPE_VERSION`, because an older binary does not refuse the declaration
/// politely: clap rejects the unknown flag inside the subprocess, and the run dies on
/// a usage error that says nothing about which release to install. 0.6.59 has no such
/// flag and 0.6.60 is the tag that added it.
const MIN_FINETYPE_NOMINATIONS_VERSION: &str = "0.6.60";

/// Pull the first dotted numeric version out of `text` (e.g. `"finetype 0.6.53"`).
fn parse_finetype_version(text: &str) -> Option<(u64, u64, u64)> {
    let re = regex::Regex::new(r"(\d+)\.(\d+)\.(\d+)").ok()?;
    let caps = re.captures(text)?;
    Some((
        caps.get(1)?.as_str().parse().ok()?,
        caps.get(2)?.as_str().parse().ok()?,
        caps.get(3)?.as_str().parse().ok()?,
    ))
}

/// Fail closed unless the `finetype` on PATH is `>= min_version`.
///
/// Column typing is only as good as the installed binary, and a stale one is
/// invisible here — its output is still valid JSON. So assert the version before
/// profiling rather than trust whatever PATH resolves to.
///
/// Returns the resolved dotted version string (e.g. `"0.6.60"`) on success — the
/// SAME string this call already parsed to check the floor, reused by the caller
/// both to stamp `x-finetype-version` and to check `expect_finetype_version`.
/// Resolving the version once and threading it through means the stamp can only
/// ever name the binary this run actually asserted and ran, never a second,
/// independent lookup that could in principle disagree with the first.
///
/// `nominations` is whether this step passes `--nominations`. When it does, the
/// nominations floor is checked FIRST: it sits above `MIN_FINETYPE_VERSION`, so a
/// binary below both is refused with the reason that actually applies to this step
/// rather than with the general one.
fn require_finetype(min_version: &str, nominations: bool, ctx: &OpContext) -> Result<String> {
    let out = run_process(
        "finetype",
        &["--version".to_string()],
        ctx,
        OutputMode::Capture,
        "datapackage_describe",
    )?;
    let stdout = out.stdout.unwrap_or_default();
    let got = resolve_finetype_version(&stdout)?;
    if nominations {
        check_nominations_floor(got, MIN_FINETYPE_NOMINATIONS_VERSION)?;
    }
    check_finetype_floor(got, min_version)?;
    Ok(format!("{}.{}.{}", got.0, got.1, got.2))
}

/// Parse `finetype --version`'s stdout into the resolved dotted version, or the
/// refusal for output that does not contain one — PURE, no subprocess. Split out
/// of `require_finetype` so the unparseable-output refusal is testable without
/// spawning anything: a test pinning "output with no dotted triple is refused"
/// has no business depending on whether a fork/exec succeeds, and coupling it to
/// one made the test vulnerable to transient spawn flakiness under a loaded
/// machine that has nothing to do with the behaviour being pinned.
fn resolve_finetype_version(stdout: &str) -> Result<(u64, u64, u64)> {
    parse_finetype_version(stdout).ok_or_else(|| {
        fetch_failed(format!(
            "datapackage_describe: could not parse a version from `finetype --version` ({:?}).",
            stdout
        ))
    })
}

/// Fail closed unless `got` is `>= min_version` — PURE, no subprocess. Split out of
/// `require_finetype` for the same reason `resolve_finetype_version` is: the floor
/// is a boundary condition (an EXACT match must pass), and a test for it should
/// exercise only the comparison, not a real `finetype` spawn.
fn check_finetype_floor(got: (u64, u64, u64), min_version: &str) -> Result<()> {
    let want = parse_finetype_version(min_version)
        .expect("MIN_FINETYPE_VERSION must itself parse as a dotted version");
    if got < want {
        return Err(fetch_failed(format!(
            "datapackage_describe: finetype {}.{}.{} on PATH is older than the required {}; \
             its labels are not trustworthy for these datasets. Update it \
             (e.g. `cargo install --path crates/finetype-cli --force`) and re-run.",
            got.0, got.1, got.2, min_version
        )));
    }
    Ok(())
}

/// Fail closed unless `got` is `>= min_version`, for a step that declares
/// `nominations:` — PURE, no subprocess, and split from `check_finetype_floor` for
/// its message: that one says the labels are untrustworthy, and a binary that merely
/// predates `--nominations` is refused for a different reason, which is the one a
/// maintainer needs to read. The message names both versions.
fn check_nominations_floor(got: (u64, u64, u64), min_version: &str) -> Result<()> {
    let want = parse_finetype_version(min_version)
        .expect("MIN_FINETYPE_NOMINATIONS_VERSION must itself parse as a dotted version");
    if got < want {
        return Err(fetch_failed(format!(
            "datapackage_describe: this step declares `nominations:`, which needs finetype \
             {} or newer — the first release whose `profile` takes `--nominations` — but \
             finetype {}.{}.{} on PATH is older and would reject the flag. Update it \
             (e.g. `cargo install --path crates/finetype-cli --force`) or remove \
             `nominations:` from the step.",
            min_version, got.0, got.1, got.2
        )));
    }
    Ok(())
}

/// Fail closed unless the already-resolved `resolved` version equals `expect` — the
/// manifest's `expect_finetype_version` pin.
///
/// `MIN_FINETYPE_VERSION` is a floor: anything newer passes, because a newer
/// finetype only ever has a taxonomy at least as good. `expect_finetype_version`
/// is a pin: a caller that wants THIS EXACT release run (reproducing a prior
/// descriptor, or holding a pipeline to a release under evaluation) asks for that
/// directly, since "newer is fine" is not always true for a pinned pipeline — the
/// engine that describes a dataset changing out from under it, silently, is
/// exactly the failure `x-finetype-version` exists to make visible, and refusing
/// up front is cheaper than discovering it by reading the stamp after the fact.
fn require_exact_finetype_version(resolved: &str, expect: &str) -> Result<()> {
    if resolved != expect {
        return Err(fetch_failed(format!(
            "datapackage_describe: finetype on PATH reports {}, but the manifest's \
             `expect_finetype_version` requested exactly {}. Resolve which binary should \
             produce this descriptor before running (e.g. `cargo install --path \
             crates/finetype-cli --force` for a specific tag, or adjust \
             `expect_finetype_version` if a newer release is intended).",
            resolved, expect
        )));
    }
    Ok(())
}

/// Run `finetype profile -f <parquet> -o datapackage` and parse its stdout as the
/// Frictionless Data Package finetype computed from the built Parquet directly
/// (including the resource `bytes` / `hash` / `format` / `mediatype`).
///
/// `nominations`, when present, is appended as `--nominations <FILE>`, resolved
/// against the manifest directory by the caller exactly as `parquet` is, so the argv
/// names one file on its own rather than one that depends on `run_process` also
/// setting the child's working directory, and so an error finetype prints about the
/// file names the path that was actually opened.
fn finetype_datapackage(
    parquet: &Path,
    nominations: Option<&Path>,
    ctx: &OpContext,
) -> Result<serde_json::Value> {
    let mut args = vec![
        "profile".to_string(),
        "-f".to_string(),
        parquet.display().to_string(),
        "-o".to_string(),
        "datapackage".to_string(),
    ];
    if let Some(nominations) = nominations {
        args.push("--nominations".to_string());
        args.push(nominations.display().to_string());
    }
    let out = run_process(
        "finetype",
        &args,
        ctx,
        OutputMode::Capture,
        "datapackage_describe",
    )?;
    let stdout = out.stdout.unwrap_or_default();
    serde_json::from_str(&stdout).map_err(|e| {
        fetch_failed(format!(
            "datapackage_describe: could not parse finetype output as JSON: {}",
            e
        ))
    })
}

/// Top-level override keys handled structurally — everything else is copied to the
/// package root as-is (title / description / homepage / licenses / sources / …).
const MERGE_STRUCTURAL: &[&str] = &["resource", "fields", "primaryKey", "foreignKeys"];

/// The per-field key finetype stamps on a column whose type was DECLARED in
/// `nominations.finetype.json` rather than inferred from the data. A sidecar that
/// could set it would make a hand-typed field indistinguishable from a declared one,
/// which is the exact distinction the mark exists to carry.
///
/// [`check_field_claims`] refuses it in a curated `fields` block, which is the block
/// the four published sidecars use. It does NOT see a `resource.schema` or a top-level
/// `resources` override, both of which replace the field array wholesale and can carry
/// the mark through — see the CHANGELOG entry, which names that hole rather than
/// leaving a reader to infer from this guard that the whole class is closed.
const NOMINATED_KEY: &str = "x-finetype-nominated";

/// The per-field key describe writes on a field whose `constraints` came from the curated
/// sidecar: the constraint keys the sidecar set on it, sorted. A later publish reads it
/// from the descriptor the lake holds, so a constraint a person set cannot be dropped
/// from the next descriptor without the publish noticing, whether or not the sidecar
/// that set it, or its history, is still to hand. Like [`NOMINATED_KEY`], it is the
/// step's to write and never the sidecar's.
const CURATED_KEY: &str = "x-curated-constraints";

/// The per-field key finetype writes when it widens or omits a type's canonical
/// `pattern` to fit observed values (`{"canonical": ..., "outcome": "widened"|"omitted"}`).
/// When `descriptor.overrides.json` replaces a field's `constraints`, finetype's pattern
/// decision no longer describes the field, so describe drops this key; a sidecar may not
/// set it either.
const PATTERN_FIT_KEY: &str = "x-finetype-pattern-fit";

/// The per-field keys that state a typing verdict: the type itself, the taxonomy
/// label behind it and the engine's confidence in it. On a nominated field these are
/// the nomination's to set; on any field the sidecar setting one is pre-empting
/// finetype's typing rather than curating around it.
const NOMINATION_CLAIM_KEYS: &[&str] = &["type", "x-finetype-label", "x-finetype-confidence"];

/// Where a declared type belongs instead of the curated sidecar. Named in every
/// refusal and every warning below, because "this is wrong" without "put it here"
/// leaves the maintainer to guess.
const NOMINATIONS_FILE: &str = "nominations.finetype.json";

/// Overlay the curated `descriptor.overrides.json` sidecar onto finetype's base
/// descriptor — overrides win, finetype supplies everything the sidecar does not
/// mention. Mirrors the retired describe.py's `_merge` + `_check_relations` for the
/// four structural keys, the per-field shallow-replace semantics (an override
/// supplies a key, finetype's value for every OTHER key on that field survives) and
/// the primaryKey/foreignKey drift hard-fail, and adds one thing describe.py never
/// had: [`check_field_claims`], which refuses a sidecar that forges or contradicts a
/// finetype NOMINATION before any of that copying happens.
fn merge_datapackage(
    mut base: serde_json::Value,
    overrides: &serde_json::Value,
) -> Result<serde_json::Value> {
    let overrides_obj = overrides.as_object().ok_or_else(|| {
        fetch_failed(
            "datapackage_describe: descriptor.overrides.json must be a JSON object".to_string(),
        )
    })?;

    // 1) Package-level curated keys (title, description, homepage, licenses, sources, …).
    {
        let base_obj = base.as_object_mut().ok_or_else(|| {
            fetch_failed(
                "datapackage_describe: finetype's profile output must be a JSON object".to_string(),
            )
        })?;
        for (key, value) in overrides_obj {
            if !MERGE_STRUCTURAL.contains(&key.as_str()) {
                base_obj.insert(key.clone(), value.clone());
            }
        }
    }

    // 2) Resource-level overrides (e.g. the published `path`; finetype writes the
    //    local build path, which is not where consumers fetch the resource).
    let resource_obj = base
        .get_mut("resources")
        .and_then(|r| r.as_array_mut())
        .and_then(|arr| arr.first_mut())
        .and_then(|r| r.as_object_mut())
        .ok_or_else(|| {
            fetch_failed("datapackage_describe: finetype's output has no resources[0]".to_string())
        })?;
    if let Some(res_overrides) = overrides_obj.get("resource") {
        let res_overrides = res_overrides.as_object().ok_or_else(|| {
            fetch_failed(
                "datapackage_describe: descriptor.overrides.json's `resource` must be a JSON \
                 object; nothing in it was applied"
                    .to_string(),
            )
        })?;
        for (key, value) in res_overrides {
            resource_obj.insert(key.clone(), value.clone());
        }
    }

    let schema = resource_obj
        .get_mut("schema")
        .and_then(|s| s.as_object_mut())
        .ok_or_else(|| fetch_failed("datapackage_describe: resource has no schema".to_string()))?;
    let fields = schema
        .get_mut("fields")
        .and_then(|f| f.as_array_mut())
        .ok_or_else(|| fetch_failed("datapackage_describe: schema has no fields".to_string()))?;

    // The columns the built Parquet actually has, per finetype — computed BEFORE
    // the per-field override loop below mutates field contents (it never touches
    // `name`), so this set stays valid for both `check_field_entries`, which refuses
    // an entry naming no column, and the relational drift check after it.
    let present: std::collections::BTreeSet<String> = fields
        .iter()
        .filter_map(|f| f.get("name").and_then(|n| n.as_str()).map(str::to_string))
        .collect();

    // The columns finetype marked NOMINATED, each with the `constraints` object the
    // engine carried for it. Captured here for the same reason as `present` and one
    // more: the per-field loop below overwrites both the mark and the constraints, so
    // a guard reading them afterwards would be comparing the sidecar's claim against
    // the sidecar's own value. It has to compare against what the ENGINE declared.
    let nominated: std::collections::BTreeMap<String, serde_json::Value> = fields
        .iter()
        .filter(|f| f.get(NOMINATED_KEY).and_then(|v| v.as_bool()) == Some(true))
        .filter_map(|f| {
            let name = f.get("name").and_then(|n| n.as_str())?.to_string();
            let constraints = f
                .get("constraints")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            Some((name, constraints))
        })
        .collect();

    // 3) Per-field overrides, matched by column name (adds `description`, or
    //    corrects a `x-finetype-label`, etc.). A sidecar field that does not exist
    //    in the Parquet is a stale or renamed entry, which `check_field_entries` refuses.
    if let Some(field_overrides) = overrides_obj.get("fields") {
        let field_overrides = field_overrides.as_object().ok_or_else(|| {
            fetch_failed(
                "datapackage_describe: descriptor.overrides.json's `fields` must be a JSON \
                 object keyed by column name; nothing in it was applied"
                    .to_string(),
            )
        })?;
        // Every entry must land: an entry that names no column, or is not an object,
        // is one the step would not apply, and a constraint a person set there would
        // silently be finetype's again. Refused before anything else, so it is named
        // even when the sidecar has other problems.
        check_field_entries(field_overrides, &present)?;
        // Before any copying: a sidecar may curate around finetype's typing, never
        // over it. Refuses on a forged or contradicted nomination; warns on a claim
        // that merely pre-empts one.
        for line in check_field_claims(field_overrides, &nominated)? {
            eprintln!("{line}");
        }
        for field in fields.iter_mut() {
            let name = field
                .get("name")
                .and_then(|n| n.as_str())
                .map(str::to_string);
            let Some(name) = name else { continue };
            if let Some(field_over) = field_overrides.get(&name).and_then(|v| v.as_object()) {
                let field_obj = field
                    .as_object_mut()
                    .expect("finetype's field entries are JSON objects");
                for (key, value) in field_over {
                    field_obj.insert(key.clone(), value.clone());
                }
                // Shallow-replacing `constraints` replaces finetype's pattern (or omission)
                // wholesale, so finetype's pattern-fit record no longer describes this field.
                if field_over.contains_key("constraints") {
                    field_obj.remove(PATTERN_FIT_KEY);
                }
                // Mark the constraint keys the sidecar set, so a publish can hold the
                // next descriptor to them from the lake's copy alone.
                let curated: Vec<serde_json::Value> = field_over
                    .get("constraints")
                    .and_then(|c| c.as_object())
                    .map(|c| c.keys().cloned().map(serde_json::Value::String).collect())
                    .unwrap_or_default();
                if !curated.is_empty() {
                    field_obj.insert(CURATED_KEY.to_string(), serde_json::Value::Array(curated));
                }
            }
        }
        check_fields_applied(fields, field_overrides)?;
    }

    // 4) Relational metadata. These are hand-curated and cannot be inferred, but
    //    they MUST reference real columns — hard-fail on drift.
    for rel_key in ["primaryKey", "foreignKeys"] {
        if let Some(value) = overrides_obj.get(rel_key) {
            schema.insert(rel_key.to_string(), value.clone());
        }
    }
    check_relations(schema, &present)?;

    Ok(base)
}

/// Refuse a curated `fields` block the merge would not apply: one naming a column the
/// Parquet does not have (a column renamed past its entry, or a stale one), one that is
/// not a JSON object, one that writes [`CURATED_KEY`], which only this step writes, or
/// one that writes [`PATTERN_FIT_KEY`], which finetype writes from its own pattern fit
/// and this step drops when the sidecar replaces constraints.
fn check_field_entries(
    field_overrides: &serde_json::Map<String, serde_json::Value>,
    present: &std::collections::BTreeSet<String>,
) -> Result<()> {
    let mut found = Vec::new();
    for (name, block) in field_overrides {
        if !present.contains(name) {
            found.push(format!(
                "'{name}' names no column of the Parquet (renamed, or a stale entry?)"
            ));
        } else if !block.is_object() {
            found.push(format!("'{name}' is not a JSON object"));
        } else {
            if block.get(CURATED_KEY).is_some() {
                found.push(format!(
                    "'{name}' sets '{CURATED_KEY}', which describe writes itself from the \
                     constraints the entry sets"
                ));
            }
            if block.get(PATTERN_FIT_KEY).is_some() {
                found.push(format!(
                    "'{name}' sets '{PATTERN_FIT_KEY}', which finetype writes from its own \
                     pattern fit and describe drops when the sidecar replaces constraints"
                ));
            }
        }
    }
    if found.is_empty() {
        return Ok(());
    }
    let cols = present.iter().cloned().collect::<Vec<_>>().join(", ");
    Err(fetch_failed(format!(
        "datapackage_describe: descriptor.overrides.json has field entries the step would \
         not apply; a constraint set in one would silently be finetype's again. Rename or \
         remove each entry.\n  {}\n  columns: {cols}",
        found.join("\n  ")
    )))
}

/// After the merge, every key of every curated field entry holds the value the entry
/// gave it. The merge above writes each one, so this refuses only a merge whose output
/// lacks a value an entry set, such as one broken by a later change to the merge. (A
/// column listed twice gets the entry on both; `descriptor_check` refuses the repeat.)
/// It is the check that
/// the sidecar's entries were all applied, stated on the output rather than trusted
/// from the code that produced it.
fn check_fields_applied(
    fields: &[serde_json::Value],
    field_overrides: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let mut dropped = Vec::new();
    for (name, block) in field_overrides {
        let Some(block) = block.as_object() else {
            continue;
        };
        let matching: Vec<&serde_json::Value> = fields
            .iter()
            .filter(|f| f.get("name").and_then(|n| n.as_str()) == Some(name.as_str()))
            .collect();
        for (key, value) in block {
            if matching.is_empty() || matching.iter().any(|f| f.get(key) != Some(value)) {
                dropped.push(format!("'{name}' → '{key}'"));
            }
        }
    }
    if dropped.is_empty() {
        return Ok(());
    }
    Err(fetch_failed(format!(
        "datapackage_describe: the merge did not apply these descriptor.overrides.json \
         entries, so the descriptor would not say what the sidecar says: {}",
        dropped.join(", ")
    )))
}

/// Decide, for every field block in the curated sidecar, whether it is curating
/// around finetype's typing or over it.
///
/// Three outcomes partition the input space, and the refusal outranks both warnings
/// wherever their givens also match:
///
/// * **Refuse — forgery.** The block sets `x-finetype-nominated` itself. That mark is
///   finetype's statement that a human declared this column's type in
///   `nominations.finetype.json`; a sidecar that can write it can make a hand-typed
///   field claim to be a declared one, and the mark stops meaning anything.
/// * **Refuse — contradiction.** The block sets `type`, `x-finetype-label` or
///   `x-finetype-confidence` on a column finetype already marked nominated. A
///   nomination is taken as given, so nothing downstream may overturn it — least of
///   all a file with no contract on the far side of the pipeline.
/// * **Warn — pre-emption.** The same three keys on a column nobody nominated. Nine
///   live fields across three published sidecars do exactly this today, and open-analytics
///   CI never runs `arc`, so a refusal here would not redden that repo's own gates — it
///   would fail the next rebuild of three published datasets instead. The warning is the
///   deprecation notice; the refusal follows when the last sidecar is clean.
/// * **Warn — lost bounds.** A nominated column whose `constraints` the sidecar
///   replaces, and which claims none of the three keys above. Tightening bounds under a
///   nominated label is legitimate curation, so this is not a refusal; losing the
///   nominated bounds without noticing is what the warning exists to stop, which is why
///   it prints both sets.
///
/// `nominated` maps each column finetype marked nominated to the `constraints` the
/// ENGINE carried for it, read before the merge overwrote anything.
///
/// Warnings are RETURNED rather than printed, for two reasons. A refusal aborts the
/// step, so advice about a field in a descriptor that will never be written is noise
/// and is discarded. And a returned value can be compared exactly by a test, while a
/// side effect can only be searched: every assertion on this function's output was
/// once `stderr.contains(<substring>)`, which is monotone — adding a line or swapping
/// one rendering for another leaves every substring present — so no branch whose only
/// effect is on message CONTENT could be pinned at all. Three such branches shipped
/// unpinned and the mutation gate caught all three.
fn check_field_claims(
    field_overrides: &serde_json::Map<String, serde_json::Value>,
    nominated: &std::collections::BTreeMap<String, serde_json::Value>,
) -> Result<Vec<String>> {
    let mut forged: Vec<String> = Vec::new();
    let mut contradicted: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    for (name, block) in field_overrides {
        let Some(block) = block.as_object() else {
            continue;
        };
        let base_constraints = nominated.get(name);
        let claims: Vec<&str> = NOMINATION_CLAIM_KEYS
            .iter()
            .copied()
            .filter(|key| block.contains_key(*key))
            .collect();

        if block.contains_key(NOMINATED_KEY) {
            // Checked before the contradiction arm and before both warnings, so a
            // block that forges the mark AND claims a label is refused for the
            // forgery rather than warned about for the label.
            forged.push(format!("'{name}' → '{NOMINATED_KEY}'"));
            continue;
        }

        let Some(base_constraints) = base_constraints else {
            for key in &claims {
                warnings.push(format!(
                    "datapackage_describe: WARNING field '{name}' sets '{key}' in \
                     descriptor.overrides.json, pre-empting finetype's typing. Declare \
                     the type in {NOMINATIONS_FILE} instead — this override will be \
                     refused once the published sidecars are clean."
                ));
            }
            continue;
        };

        if !claims.is_empty() {
            for key in &claims {
                contradicted.push(format!("'{name}' → '{key}'"));
            }
            continue;
        }

        if let Some(sidecar_constraints) = block.get("constraints") {
            warnings.push(format!(
                "datapackage_describe: WARNING field '{name}' is nominated and \
                 descriptor.overrides.json replaces its constraints — the bounds that \
                 came with the nomination in {NOMINATIONS_FILE} are gone unless the \
                 sidecar restates them.\n  nominated: {}\n  sidecar:   {}",
                render_constraints(base_constraints),
                render_constraints(sidecar_constraints),
            ));
        }
    }

    if forged.is_empty() && contradicted.is_empty() {
        return Ok(warnings);
    }

    let mut detail = Vec::new();
    if !forged.is_empty() {
        detail.push(format!(
            "  forges the nomination mark: {}",
            forged.join(", ")
        ));
    }
    if !contradicted.is_empty() {
        detail.push(format!(
            "  contradicts a field finetype already nominated: {}",
            contradicted.join(", ")
        ));
    }
    Err(fetch_failed(format!(
        "datapackage_describe: descriptor.overrides.json states a type claim that is \
         not its to state — a declared type, its label and its confidence belong in \
         {NOMINATIONS_FILE}, which finetype reads, not in the curated sidecar, which \
         nothing reads back.\n{}",
        detail.join("\n")
    )))
}

/// Render a field's `constraints` for a warning. A field finetype gave no constraints
/// at all reads as `(none)` rather than as the bare `null` a JSON render would produce,
/// because `null` looks like a value that was set.
fn render_constraints(value: &serde_json::Value) -> String {
    if value.is_null() {
        "(none)".to_string()
    } else {
        value.to_string()
    }
}

/// Fail if a curated `primaryKey` / `foreignKeys` names a column absent from the
/// built Parquet — exactly the descriptor-drift this step exists to catch, and a
/// silent mismatch would be worse than a stopped run.
fn check_relations(
    schema: &serde_json::Map<String, serde_json::Value>,
    present: &std::collections::BTreeSet<String>,
) -> Result<()> {
    let mut missing = Vec::new();
    if let Some(pk) = schema.get("primaryKey").and_then(|v| v.as_array()) {
        for col in pk.iter().filter_map(|v| v.as_str()) {
            if !present.contains(col) {
                missing.push(format!("primaryKey → '{col}'"));
            }
        }
    }
    if let Some(fks) = schema.get("foreignKeys").and_then(|v| v.as_array()) {
        for fk in fks {
            if let Some(cols) = fk.get("fields").and_then(|v| v.as_array()) {
                for col in cols.iter().filter_map(|v| v.as_str()) {
                    if !present.contains(col) {
                        missing.push(format!("foreignKey → '{col}'"));
                    }
                }
            }
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let cols = present.iter().cloned().collect::<Vec<_>>().join(", ");
    Err(fetch_failed(format!(
        "datapackage_describe: curated relational metadata references columns not in the \
         built Parquet — the descriptor has drifted from package.sql. \
         Reconcile descriptor.overrides.json.\n  missing: {}\n  columns: {}",
        missing.join("; "),
        cols
    )))
}

struct DatapackageDescribe;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct DatapackageDescribeConfig {
    /// Built Parquet finetype types (a `reads` asset — keeps `describe` downstream
    /// of the step that produces it). Resolved against ctx.dir.
    parquet: String,
    /// Curated descriptor sidecar (JSON) overlaid onto finetype's base.
    overrides: String,
    /// datapackage.json to write (the `produces` asset). Resolved against ctx.dir.
    out: String,
    /// Pin the run to one exact finetype release. When set, the step refuses —
    /// naming both versions — unless the resolved `finetype` on PATH reports
    /// exactly this version, so a pinned pipeline cannot silently describe with a
    /// different engine than the one it asked for. Independent of this operator's
    /// own `MIN_FINETYPE_VERSION` floor (unconfigurable here — it covers taxonomy
    /// correctness for every caller), which stays a "no older than" check even
    /// when this is also set.
    #[serde(default)]
    expect_finetype_version: Option<String>,
    /// Declared column types, passed to `finetype profile --nominations`. Resolved
    /// against ctx.dir, and a `reads` asset, so editing the file re-describes on the
    /// next warm run. Setting it raises the finetype floor to
    /// `MIN_FINETYPE_NOMINATIONS_VERSION`.
    #[serde(default)]
    nominations: Option<String>,
    /// The Parquet holding each resource a foreign key references, other than the
    /// described one. Each is a `reads` asset, resolved against ctx.dir.
    #[serde(default)]
    references: Vec<DescribeReference>,
}

/// One referenced resource a describe step reads to hold a foreign key to.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct DescribeReference {
    /// The name a foreign key's `reference.resource` gives.
    resource: String,
    /// The Parquet holding it.
    parquet: String,
}

impl DatapackageDescribeConfig {
    fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!(
                "datapackage_describe: invalid `with:` config: {}",
                e
            ))
        })
    }
    /// What the optional keys give the run, resolved against the Protocol's
    /// directory.
    fn finetype_inputs(&self, dir: &Path) -> DescribeInputs {
        DescribeInputs {
            nominations: self.nominations.as_deref().map(|n| dir.join(n)),
            expect_version: self.expect_finetype_version.clone(),
            references: self
                .references
                .iter()
                .map(|r| (r.resource.clone(), dir.join(&r.parquet)))
                .collect(),
        }
    }
}

/// The inputs a describe step takes from its optional keys.
struct DescribeInputs {
    /// The declared column types passed to `finetype profile --nominations`.
    nominations: Option<PathBuf>,
    /// The one finetype release the run is pinned to.
    expect_version: Option<String>,
    /// Each referenced resource's name and the Parquet holding it.
    references: Vec<(String, PathBuf)>,
}

impl Operator for DatapackageDescribe {
    fn name(&self) -> &'static str {
        "datapackage_describe"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 2, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = DatapackageDescribeConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.parquet.clone(), crate::asset_kind::AssetKind::File);
        // Both curated inputs are reads. Neither is produced by any step, so without
        // this the step's hash covered the Parquet and its own config and nothing
        // else: an edit to either file left `describe` hash-clean, and the written
        // descriptor kept describing the file as it was before the edit.
        assets.record_reads(cfg.overrides.clone(), crate::asset_kind::AssetKind::File);
        if let Some(nominations) = &cfg.nominations {
            assets.record_reads(nominations.clone(), crate::asset_kind::AssetKind::File);
        }
        for r in &cfg.references {
            assets.record_reads(r.parquet.clone(), crate::asset_kind::AssetKind::File);
        }
        assets.record_produces(cfg.out.clone(), crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = DatapackageDescribeConfig::parse(with)?;
        let parquet = ctx.dir.join(&cfg.parquet);
        let overrides_path = ctx.dir.join(&cfg.overrides);
        let out = ctx.dir.join(&cfg.out);
        let inputs = cfg.finetype_inputs(ctx.dir);
        let nominations = inputs.nominations;
        if let Some(parent) = out.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        let version = require_finetype(MIN_FINETYPE_VERSION, nominations.is_some(), ctx)?;
        if let Some(expect) = inputs.expect_version.as_deref() {
            require_exact_finetype_version(&version, expect)?;
        }

        let base = finetype_datapackage(&parquet, nominations.as_deref(), ctx)?;

        let overrides_text = std::fs::read_to_string(&overrides_path).map_err(|e| {
            fetch_failed(format!(
                "datapackage_describe: read {}: {}",
                overrides_path.display(),
                e
            ))
        })?;
        let overrides: serde_json::Value = serde_json::from_str(&overrides_text).map_err(|e| {
            fetch_failed(format!(
                "datapackage_describe: parse {}: {}",
                overrides_path.display(),
                e
            ))
        })?;

        let mut descriptor = merge_datapackage(base, &overrides)?;
        // Hold what the descriptor now claims to the rows it describes, before writing
        // it: a constraint, key or foreign key the data breaks stops the run here.
        let references = inputs.references.into_iter().collect();
        if let Err(found) = descriptor_check::hold(&descriptor, &parquet, &references) {
            return Err(fetch_failed(format!(
                "datapackage_describe: the descriptor does not hold over the data in {}; \
                 nothing was written. Fix the data, or the descriptor.overrides.json entry \
                 that claims more than it keeps.\n  {}",
                parquet.display(),
                found.join("\n  ")
            )));
        }
        // Stamped AFTER the merge, so a sidecar override cannot supply (or clobber)
        // the identity of the engine that actually ran — this field is machine-derived
        // like the rest of finetype's half of the descriptor, not hand-curated, and it
        // is what makes a descriptor produced by a superseded finetype distinguishable
        // from a current one just by reading the file.
        descriptor
            .as_object_mut()
            .expect("merge_datapackage always returns a JSON object")
            .insert(
                "x-finetype-version".to_string(),
                serde_json::Value::String(version),
            );

        let mut bytes = serde_json::to_vec_pretty(&descriptor).map_err(|e| {
            fetch_failed(format!(
                "datapackage_describe: serialize {}: {}",
                out.display(),
                e
            ))
        })?;
        bytes.push(b'\n');
        std::fs::write(&out, &bytes).map_err(|e| {
            fetch_failed(format!(
                "datapackage_describe: write {}: {}",
                out.display(),
                e
            ))
        })?;

        Ok(StepOutput {
            stderr: String::new(),
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// finetype_validate (gate) — the fail-closed DRIFT GATE that makes finetype's typed
// schema LOAD-BEARING, not just post-hoc descriptive. Where datapackage_describe
// *describes* the built Parquet, this *enforces* it: it checks every column of the
// terminal Parquet against a self-derived JSON-Schema contract.
//
// IN-ENGINE (no subprocess). The gate opens a throwaway in-memory DuckDB, LOADs the
// finetype DuckDB extension, and runs `crate::table_validate::validate_view` over the
// Parquet view against the JSON Schema file. Standard JSON Schema constraints for
// `integer`, `number`, `boolean`, and `string` properties (including numeric bounds
// `minimum`/`maximum`/`exclusiveMinimum`/`exclusiveMaximum`/`multipleOf`, `enum`,
// `const`, `minLength`/`maxLength`, and RE2-compatible `pattern` rules) are evaluated
// natively in vectorised DuckDB SQL; columns needing FineType extension semantics
// (check-digit verification via `x-finetype-label`, non-RE2 patterns, or complex
// JSON Schema combinators) delegate to `finetype_validate_text` once per distinct
// non-null value. Any rejecting row → the run fails closed, and the offending columns
// and bounded offending-value samples are logged first. Running the extension
// in-process (vs shelling a `finetype` CLI) means the gate needs no `finetype`/`duckdb`
// on PATH: it resolves the extension from a per-step `extension:` override (joined to
// the Protocol folder when relative), else the `FINETYPE_DUCKDB_EXT` env var, else
// DuckDB's vetted community `finetype` extension (loaded from DuckDB's local extension
// cache, or installed on first use).
//
// The contract per dataset is derived from that dataset's OWN produced Parquet (or
// written with standard JSON Schema types and bounds). Because it is derived from the
// data, every current row validates: the gate is a PASS-THROUGH today and a TRIPWIRE
// for future Runs (a value outside a closed enum, a length or numeric range break, a
// shape or check-digit break → rejects → the run fails). NULLs (and empty/whitespace/
// `"null"` strings, matching FineType's null semantics) are skipped — no not-null
// enforcement.
//
// CHECK-ONLY is load-bearing for byte-equivalence: the gate READS the Parquet via
// `read_parquet` and never rewrites/reorders/drops rows, so the published bytes are
// unchanged. `allow_unsigned_extensions` MUST be an open-time flag (a runtime `SET`
// fails), so the connection is opened with it via `open_in_memory_with_flags`.
// ─────────────────────────────────────────────────────────────────────────────

struct FinetypeValidate;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct FinetypeValidateConfig {
    /// Built Parquet to check (a `reads` asset — orders the gate downstream of the
    /// step that produces it, so a rebuilt Parquet re-triggers the gate). Resolved
    /// against ctx.dir.
    parquet: String,
    /// Self-derived JSON-Schema contract to check against (a `reads` asset). Resolved
    /// against ctx.dir.
    schema: String,
    /// OPTIONAL per-step override for the finetype DuckDB extension path. A relative
    /// path resolves against `ctx.dir` (the Protocol folder). When omitted, arc checks
    /// `FINETYPE_DUCKDB_EXT`, then falls back to DuckDB's community `finetype` extension.
    /// NOT a data asset — deliberately excluded from `assets()`, so manifests that omit
    /// it don't churn and lineage is unchanged.
    #[serde(default)]
    extension: Option<String>,
}

impl FinetypeValidateConfig {
    fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("finetype_validate: invalid `with:` config: {}", e))
        })
    }
}

impl Operator for FinetypeValidate {
    fn name(&self) -> &'static str {
        "finetype_validate"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = FinetypeValidateConfig::parse(with)?;
        // A gate produces no artifact (check-only). It READS both the Parquet — which
        // orders it downstream of the export that produces it (so a rebuilt Parquet
        // re-triggers the gate via stale-propagation) — and the schema contract.
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.parquet.clone(), crate::asset_kind::AssetKind::File);
        assets.record_reads(cfg.schema.clone(), crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = FinetypeValidateConfig::parse(with)?;
        let parquet = ctx.dir.join(&cfg.parquet);
        let schema = ctx.dir.join(&cfg.schema);

        // The contract must exist before opening DuckDB or loading the extension: a
        // deleted or never-written schema file is a deterministic misconfiguration
        // → non-retryable `StepExecution`, like a missing explicit extension.
        if !schema.is_file() {
            return Err(Error::StepExecution {
                step: "finetype_validate".to_string(),
                source: std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!(
                        "finetype_validate: no schema file at {} (resolved relative to \
                         Protocol folder {}); write the contract there or fix `schema:` \
                         in the step",
                        schema.display(),
                        ctx.dir.display()
                    ),
                ),
            });
        }

        // Locate the finetype DuckDB extension (per-step override relative to ctx.dir,
        // else FINETYPE_DUCKDB_EXT, else DuckDB's community extension). A missing
        // explicit file path is a deterministic misconfiguration → non-retryable.
        let ext = finetype_ext_path(cfg.extension.as_deref(), ctx.dir)?;

        let conn = open_finetype_connection(&ext).map_err(gate_failed)?;
        // View the terminal Parquet — read-only, so the published bytes are untouched.
        conn.execute_batch(&format!(
            "CREATE OR REPLACE TEMP VIEW _ftv AS SELECT * FROM read_parquet('{}');",
            sql_lit(&parquet.display().to_string())
        ))
        .map_err(|e| gate_failed(format!("read_parquet {}: {e}", parquet.display())))?;

        let validated =
            crate::table_validate::validate_view(&conn, "_ftv", &schema).map_err(gate_failed)?;

        let mut total_rejects: i64 = 0;
        let mut offenders: Vec<(String, i64, i64, String)> = Vec::new();
        for crate::table_validate::FtColumnReport {
            column,
            total,
            rejects,
            message,
        } in &validated.report
        {
            total_rejects += *rejects;
            if *rejects > 0 {
                offenders.push((column.clone(), *total, *rejects, message.clone()));
            }
        }

        if total_rejects > 0 {
            // The refusal carries the subject, the clause and an example — everything
            // the reader's next two questions ask for ("which column?", "what value?"),
            // all of it already in hand at the moment the gate decides to refuse. It
            // goes in `StepFailed.stderr` and NOWHERE else: that field is what
            // `Error`'s Display prints and therefore the only channel that survives
            // anything wrapping `arc`. A second copy on `eprintln!` used to carry the
            // per-column line and is deliberately gone — one failure, one report.
            let mut detail = format!(
                "finetype_validate: {} column(s) drifted from {} ({} rejecting row(s))",
                offenders.len(),
                cfg.schema,
                total_rejects
            );
            for (col, total, rejects, msg) in &offenders {
                detail.push_str(&format!(
                    "\n  ✗ {col}: {rejects}/{total} row(s) reject — {}",
                    elide(msg, DRIFT_MESSAGE_WIDTH)
                ));
                match validated.sample_offending_values(&conn, "_ftv", col, DRIFT_SAMPLE_LIMIT) {
                    Ok((values, distinct_total)) => {
                        let sample = DriftSample {
                            values,
                            distinct_total,
                            limit: DRIFT_SAMPLE_LIMIT,
                        };
                        detail.push_str(&format!("\n{}", sample.render()));
                    }
                    // A sampling query that fails must not turn an actionable drift
                    // refusal into a confusing one: the column, the counts and the
                    // validator's sample message above are already reported, so say
                    // what could not be sampled and keep going.
                    Err(e) => detail.push_str(&format!(
                        "\n      offending values unavailable for {col}: {e}"
                    )),
                }
            }
            return Err(Error::StepFailed {
                step: String::new(), // runner rewrites with the step name
                code: 1,
                stderr: detail,
            });
        }

        Ok(StepOutput {
            stderr: String::new(),
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}

/// How many DISTINCT offending values a drift refusal reports per column. Bounded on
/// purpose: a column whose every row rejects would otherwise print the whole column
/// into a step error. The number is printed in the message, and the message says the
/// list was cut when it was, so the reader is never left guessing whether five was all
/// of them.
const DRIFT_SAMPLE_LIMIT: usize = 5;

/// How wide a single offending value is allowed to print before it is elided. A cell
/// can hold a whole document; the point is to recognise the value, not to transport it.
const DRIFT_VALUE_WIDTH: usize = 120;

/// How wide the validator's sample message may print. It quotes the offending value
/// back inside a sentence, so it is exactly as unbounded as the cell is — bounding the
/// sampled values and not this one would leave the whole document in the refusal after
/// all. Wider than [`DRIFT_VALUE_WIDTH`] because the value arrives wrapped in prose.
const DRIFT_MESSAGE_WIDTH: usize = 200;

/// The bounded evidence behind one drifted column: up to [`DRIFT_SAMPLE_LIMIT`] distinct
/// offending values, the clause each failed, how many rows carry it, and how many
/// distinct offenders there were in total (so the message can say the list was cut).
struct DriftSample {
    /// (value, constraint token, rows carrying it), most-frequent first.
    values: Vec<(String, String, i64)>,
    /// Distinct (value, clause) pairs that reject — `values.len()` before the bound.
    distinct_total: i64,
    /// The bound that was applied, so the rendered line can state it.
    limit: usize,
}

impl DriftSample {
    fn render(&self) -> String {
        if self.values.is_empty() {
            // The validation plan counted rejects for this column but the offending-value
            // query found none — a real disagreement, worth saying rather than printing an
            // empty list that reads like "no values".
            return "      offending values: none re-derived (reject count and \
                    offending-value query disagree)"
                .to_string();
        }
        let cut = if (self.values.len() as i64) < self.distinct_total {
            format!(" — list cut at the {} shown", self.limit)
        } else {
            String::new()
        };
        let rendered: Vec<String> = self
            .values
            .iter()
            .map(|(v, clause, n)| format!("'{}' ×{n} [{clause}]", elide(v, DRIFT_VALUE_WIDTH)))
            .collect();
        format!(
            "      offending values, {} of {} distinct{}: {}",
            self.values.len(),
            self.distinct_total,
            cut,
            rendered.join(", ")
        )
    }
}

/// Truncate a value for display on a character boundary, marking that it was cut.
fn elide(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        return s.to_string();
    }
    let head: String = s.chars().take(width).collect();
    format!("{head}…")
}

/// Where the finetype DuckDB extension comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FinetypeExtension {
    /// An explicit extension file from `extension:` (joined to the Protocol folder
    /// when relative) or from `FINETYPE_DUCKDB_EXT`.
    File(PathBuf),
    /// No explicit file path was given: load `finetype` from DuckDB's local extension
    /// cache, or install it from DuckDB's vetted community repository on first use.
    Community,
}

/// Resolve the finetype DuckDB extension source for the in-engine gate: a per-step
/// `extension:` override (relative paths joined to `protocol_dir`), else the
/// `FINETYPE_DUCKDB_EXT` env var, else DuckDB's community `finetype` extension. A
/// missing explicit path is a deterministic misconfiguration → NON-retryable
/// [`Error::StepExecution`] (a bad path must never burn a 4 h job's retries — parity
/// with the old missing `finetype` CLI case).
fn finetype_ext_path(config_ext: Option<&str>, protocol_dir: &Path) -> Result<FinetypeExtension> {
    resolve_finetype_ext(config_ext, Some(protocol_dir)).map_err(|(kind, message)| {
        Error::StepExecution {
            step: "finetype_validate".to_string(),
            source: std::io::Error::new(kind, message),
        }
    })
}

/// Where to load the finetype DuckDB extension from: `config_ext` if given (joined to
/// `protocol_dir` when relative), else `FINETYPE_DUCKDB_EXT`, else DuckDB's community
/// `finetype` extension. An explicit path with nothing at it fails closed with the
/// error kind and an actionable message naming the missing path (and the Protocol
/// folder when resolved relative to it).
pub(crate) fn resolve_finetype_ext(
    config_ext: Option<&str>,
    protocol_dir: Option<&Path>,
) -> std::result::Result<FinetypeExtension, (std::io::ErrorKind, String)> {
    let env_ext = std::env::var("FINETYPE_DUCKDB_EXT").ok();
    resolve_finetype_ext_from(config_ext, protocol_dir, env_ext.as_deref())
}

fn resolve_finetype_ext_from(
    config_ext: Option<&str>,
    protocol_dir: Option<&Path>,
    env_ext: Option<&str>,
) -> std::result::Result<FinetypeExtension, (std::io::ErrorKind, String)> {
    if let Some(raw) = config_ext.filter(|p| !p.trim().is_empty()) {
        let raw_path = Path::new(raw);
        let (path, relative_to) = match (raw_path.is_relative(), protocol_dir) {
            (true, Some(dir)) => (dir.join(raw_path), Some(dir)),
            _ => (raw_path.to_path_buf(), None),
        };
        if !path.exists() {
            let msg = match relative_to {
                Some(dir) => format!(
                    "finetype DuckDB extension not found at {} (resolved relative to Protocol \
                     folder {}); place the extension there, set FINETYPE_DUCKDB_EXT, or remove \
                     `extension:` to use DuckDB's community finetype extension",
                    path.display(),
                    dir.display()
                ),
                None => format!(
                    "finetype DuckDB extension not found at {}; check `extension:` in the step, \
                     set FINETYPE_DUCKDB_EXT, or remove `extension:` to use DuckDB's community \
                     finetype extension",
                    path.display()
                ),
            };
            return Err((std::io::ErrorKind::NotFound, msg));
        }
        return Ok(FinetypeExtension::File(path));
    }

    if let Some(raw) = env_ext.filter(|p| !p.trim().is_empty()) {
        let path = PathBuf::from(raw);
        if !path.exists() {
            return Err((
                std::io::ErrorKind::NotFound,
                format!(
                    "finetype DuckDB extension not found at {} (from FINETYPE_DUCKDB_EXT); \
                     check FINETYPE_DUCKDB_EXT, or unset it to use DuckDB's community finetype \
                     extension",
                    path.display()
                ),
            ));
        }
        return Ok(FinetypeExtension::File(path));
    }

    Ok(FinetypeExtension::Community)
}

/// A throwaway in-memory DuckDB with the finetype extension loaded.
///
/// For an explicit file path, unsigned extensions are allowed at open time (a runtime
/// `SET allow_unsigned_extensions` is rejected) so locally built extensions load. For
/// the community extension, DuckDB first tries `LOAD finetype;` from its local cache
/// (working offline and accepting an already-cached build regardless of its install
/// origin) and falls back to `INSTALL finetype FROM community; LOAD finetype;` on
/// first use.
pub(crate) fn open_finetype_connection(
    ext: &FinetypeExtension,
) -> std::result::Result<duckdb::Connection, String> {
    let FinetypeExtension::File(ext) = ext else {
        return open_finetype_community();
    };
    let config = duckdb::Config::default()
        .allow_unsigned_extensions()
        .map_err(|e| format!("configure duckdb: {e}"))?;
    let conn = crate::scratch_duckdb::open_in_memory_with_flags(config)
        .map_err(|e| format!("open in-memory duckdb: {e}"))?;
    conn.execute_batch(&format!("LOAD '{}';", sql_lit(&ext.display().to_string())))
        .map_err(|e| format!("LOAD finetype extension {}: {e}", ext.display()))?;
    Ok(conn)
}

fn open_finetype_community() -> std::result::Result<duckdb::Connection, String> {
    let conn = crate::scratch_duckdb::open_in_memory()
        .map_err(|e| format!("open in-memory duckdb: {e}"))?;
    load_finetype_community(&conn).map(|()| conn)
}

fn load_finetype_community(conn: &duckdb::Connection) -> std::result::Result<(), String> {
    let Err(load_err) = conn.execute_batch("LOAD finetype;") else {
        return Ok(());
    };
    conn.execute_batch("INSTALL finetype FROM community; LOAD finetype;")
        .map_err(|install_err| {
            format!(
                "could not install or load the finetype DuckDB extension from the \
                 community repository (LOAD failed: {load_err}; INSTALL/LOAD failed: \
                 {install_err}). Check your network connection, run \
                 `duckdb -c \"INSTALL finetype FROM community\"`, or set \
                 FINETYPE_DUCKDB_EXT (or `extension:` in a finetype_validate step) \
                 to a local finetype.duckdb_extension file"
            )
        })
}

/// Map an in-engine gate failure (duckdb open / LOAD / query) to the retryable
/// [`Error::StepFailed`], matching the old shell-out's "finetype error exit → retryable"
/// posture (the runner rewrites the empty `step` with the step name).
fn gate_failed(msg: String) -> Error {
    Error::StepFailed {
        step: String::new(),
        code: 1,
        stderr: format!("finetype_validate: {msg}"),
    }
}

/// Escape single quotes for a SQL string literal — used when interpolating filesystem
/// paths into `LOAD`/`read_parquet`/`finetype_validate`.
fn sql_lit(s: &str) -> String {
    s.replace('\'', "''")
}

// ─────────────────────────────────────────────────────────────────────────────
// html_link_discover (ingress) — the "list what's there" primitive: GET an index
// page, regex-pluck the hrefs matching `pattern`, absolutise them against the page
// URL, de-dup preserving document order, and emit a newline-delimited URL list as
// a first-class produced asset.
//
// This is the discovery half of the SEC N-CEN pull (scripts/fetch_ncen.sh): the
// SEC "Form N-CEN Data Sets" page lists each quarter's zip as a root-relative href
// (`/files/dera/data/…ncen_2024q1.zip`); this op turns that page into the list of
// absolute zip URLs a downstream fetch fans out over. Same default UA as http_fetch
// (SEC 403s a missing UA); a Protocol `User-Agent` in `headers` overrides it.
//
// NOTE (byte-equivalence): this + archive_extract are unit-verified building blocks;
// they do NOT by themselves retire fetch_ncen.sh end-to-end, because the engine has
// no fan-out step that maps over the discovered-quarters URL list yet. That fan-out
// is separate work; here we produce the complete list.
// ─────────────────────────────────────────────────────────────────────────────

// Gated with `http_fetch` (both are ureq-backed ingress ops); see the reachability
// note beside `http_fetch` above. The pure URL helpers below (`url_origin`,
// `absolutise`, `discover_links`, …) are ungated — they carry no ureq and their
// unit tests run in every build.
struct HtmlLinkDiscover;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct HtmlLinkDiscoverConfig {
    /// Index page to fetch (http/https).
    url: String,
    /// Regex tested (unanchored) against each raw `href` value; matches are kept.
    pattern: String,
    /// Destination URL-list path (newline-delimited), relative to the manifest dir.
    out: String,
    /// Extra non-secret request headers. A default `User-Agent` is set unless overridden here.
    #[serde(default)]
    headers: BTreeMap<String, String>,
    /// Secret-backed request headers resolved at run time from declared environment variables.
    #[serde(default)]
    headers_env: BTreeMap<String, HeaderSecret>,
}

impl HtmlLinkDiscoverConfig {
    fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("html_link_discover: invalid `with:` config: {}", e))
        })?;
        validate_headers_and_env("html_link_discover", &cfg.headers, &cfg.headers_env)?;
        Ok(cfg)
    }

    /// Compile `pattern`, mapping a bad regex to a load-time validation error.
    fn compiled_pattern(&self) -> Result<regex::Regex> {
        regex::Regex::new(&self.pattern).map_err(|e| {
            Error::ManifestValidation(format!(
                "html_link_discover: invalid `pattern` regex '{}': {}",
                self.pattern, e
            ))
        })
    }
}

/// The origin (`scheme://authority`) of an absolute URL, or `None` if `url` isn't one.
fn url_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme.is_empty() {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return None;
    }
    Some(format!("{}://{}", scheme, authority))
}

/// The RFC-3986 directory base of a page URL — the URL up to and including the last
/// `/` of its path (query/fragment stripped) — that a bare relative href resolves
/// against. Falls back to `origin/` when the path has no slash.
fn url_dir_base(page_url: &str) -> Option<String> {
    let origin = url_origin(page_url)?;
    let rest = &page_url[origin.len()..];
    let path = rest.split(['?', '#']).next().unwrap_or("");
    match path.rfind('/') {
        Some(i) => Some(format!("{}{}", origin, &path[..=i])),
        None => Some(format!("{}/", origin)),
    }
}

/// Whether `s` begins with a URL scheme (`http:`, `mailto:`, …) per RFC-3986.
fn href_has_scheme(s: &str) -> bool {
    match s.find(':') {
        None | Some(0) => false,
        Some(i) => {
            let scheme = &s[..i];
            scheme
                .chars()
                .next()
                .map(|c| c.is_ascii_alphabetic())
                .unwrap_or(false)
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        }
    }
}

/// Absolutise an `href` against the page URL. Handles absolute URLs (kept verbatim),
/// protocol-relative (`//host/…`), root-relative (`/path` → page origin), and
/// path-relative (resolved against the page's directory base). Returns `None` for
/// empty or fragment-only hrefs.
fn absolutise(page_url: &str, href: &str) -> Option<String> {
    let h = href.trim();
    if h.is_empty() || h.starts_with('#') {
        return None;
    }
    if href_has_scheme(h) {
        return Some(h.to_string());
    }
    if let Some(rest) = h.strip_prefix("//") {
        let scheme = page_url.split("://").next()?;
        if scheme.is_empty() || scheme == page_url {
            return None;
        }
        return Some(format!("{}://{}", scheme, rest));
    }
    if h.starts_with('/') {
        return Some(format!("{}{}", url_origin(page_url)?, h));
    }
    Some(format!("{}{}", url_dir_base(page_url)?, h))
}

/// Extract every `href` in `html` whose value matches `pattern`, absolutise it
/// against `page_url`, and return the list de-duplicated in document order. `limit`
/// caps the number of distinct URLs returned (the `head -n N` of fetch_ncen.sh).
fn discover_links(
    html: &str,
    page_url: &str,
    pattern: &regex::Regex,
    limit: Option<usize>,
) -> Vec<String> {
    // Quoted href forms only (`href="…"` / `href='…'`) — unquoted attributes are
    // rare in the gov index pages this targets.
    let href_re = regex::Regex::new(r#"(?i)href\s*=\s*["']([^"']*)["']"#)
        .expect("static href regex is valid");
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for cap in href_re.captures_iter(html) {
        let href = &cap[1];
        if !pattern.is_match(href) {
            continue;
        }
        let Some(abs) = absolutise(page_url, href) else {
            continue;
        };
        if seen.insert(abs.clone()) {
            out.push(abs);
            if let Some(l) = limit
                && out.len() >= l
            {
                break;
            }
        }
    }
    out
}

impl Operator for HtmlLinkDiscover {
    fn name(&self) -> &'static str {
        "html_link_discover"
    }

    fn ingress(&self) -> bool {
        true
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = HtmlLinkDiscoverConfig::parse(with)?;
        cfg.compiled_pattern()?; // fail fast on a bad regex at manifest load
        // The network source is not a graph node; only the local URL list is.
        let mut assets = OpAssets::default();
        assets.record_produces(cfg.out.clone(), crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn required_secrets(&self, with: &Value) -> Result<Vec<crate::secrets::SecretRequirement>> {
        let cfg = HtmlLinkDiscoverConfig::parse(with)?;
        Ok(headers_env_requirements(&cfg.headers_env))
    }

    #[cfg(not(feature = "http-fetch"))]
    fn missing_feature(&self) -> Option<&'static str> {
        Some("http-fetch")
    }

    #[cfg(not(feature = "http-fetch"))]
    fn run(&self, _with: &Value, _ctx: &OpContext) -> Result<StepOutput> {
        Err(transport_missing(
            "html_link_discover",
            "html_link_discover",
            "http-fetch",
        ))
    }

    #[cfg(feature = "http-fetch")]
    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = HtmlLinkDiscoverConfig::parse(with)?;
        let pattern = cfg.compiled_pattern()?;
        let secret_headers = resolve_headers_env(&cfg.headers_env, ctx)?;
        let out = ctx.dir.join(&cfg.out);
        if let Some(parent) = out.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        // Follow redirects manually so every secret-backed header is dropped on hop > 0.
        let agent = ureq::builder().redirects(0).build();
        let mut url = cfg.url.clone();
        let mut hop = 0u32;
        let resp = loop {
            let mut req = agent.get(&url);
            for (k, v) in request_headers(&cfg.headers, &secret_headers, hop == 0) {
                req = req.set(&k, &v);
            }
            let resp = req
                .call()
                .map_err(|e| fetch_failed(format!("html_link_discover: GET {}: {}", cfg.url, e)))?;
            let location = resp.header("Location").map(str::to_string);
            match location {
                Some(loc) if (300..400).contains(&resp.status()) => {
                    hop += 1;
                    if hop > MAX_REDIRECTS {
                        return Err(fetch_failed(format!(
                            "html_link_discover: GET {}: more than {} redirects",
                            cfg.url, MAX_REDIRECTS
                        )));
                    }
                    url = join_location(&url, &loc).ok_or_else(|| {
                        fetch_failed(format!(
                            "html_link_discover: GET {}: unresolvable redirect to {}",
                            cfg.url, loc
                        ))
                    })?;
                }
                _ => break resp,
            }
        };
        if !(200..300).contains(&resp.status()) {
            return Err(fetch_failed(format!(
                "html_link_discover: GET {}: unexpected status {} (missing Location on redirect)",
                cfg.url,
                resp.status()
            )));
        }
        let body = resp
            .into_string()
            .map_err(|e| fetch_failed(format!("html_link_discover: read {}: {}", cfg.url, e)))?;

        let links = discover_links(&body, &url, &pattern, None);
        let mut payload = String::new();
        for l in &links {
            payload.push_str(l);
            payload.push('\n');
        }

        // Atomic write: sibling `.part`, then rename — a killed run never leaves a
        // half-written list that looks complete.
        let mut tmp_os = out.clone().into_os_string();
        tmp_os.push(".part");
        let tmp = PathBuf::from(tmp_os);
        std::fs::write(&tmp, payload.as_bytes()).map_err(|e| {
            fetch_failed(format!(
                "html_link_discover: write {}: {}",
                tmp.display(),
                e
            ))
        })?;
        std::fs::rename(&tmp, &out).map_err(|e| {
            fetch_failed(format!(
                "html_link_discover: rename {}: {}",
                out.display(),
                e
            ))
        })?;

        Ok(StepOutput {
            stderr: String::new(),
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// archive_extract (ingress) — pull named / pattern-matched members out of a `.zip`
// into `dest` as first-class produced assets. The extraction half of the N-CEN
// pull: each quarter's `ncen_YYYYqN.zip` yields REGISTRANT.tsv and
// FUND_REPORTED_INFO.tsv (the CIK↔LEI / SERIES_ID↔LEI carriers).
//
// Three properties `command: unzip` doesn't give cleanly:
//   • zip-slip guard — a member named `../…` or an absolute path is rejected, so a
//     hostile archive can't write outside `dest`.
//   • atomic per-file write — each member lands via a sibling `.part` + rename, so a
//     killed run never leaves a half-written TSV that looks complete.
//   • case-preserving on disk, case-folded in the graph — the file keeps its real
//     name (`REGISTRANT.tsv`, referenced verbatim by downstream SQL) while the
//     AssetGraph node name is lowercased, matching every other operator.
//
// zip dep: default-features OFF + `deflate-flate2` ONLY. The N-CEN zips are DEFLATE-
// compressed, and plain `deflate` is a zip base meta-feature with no inflate backend
// (→ runtime failure); `deflate-flate2` wires flate2 (already an arcform dep).
// Dropping defaults avoids pulling the bzip2/zstd/aes C backends.
// ─────────────────────────────────────────────────────────────────────────────

struct ArchiveExtract;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct ArchiveExtractConfig {
    /// Source `.zip`, relative to the manifest dir (a `reads` asset).
    archive: String,
    /// Explicit member names to extract (exact match on the zip-internal name).
    #[serde(default)]
    members: Vec<String>,
    /// Regex tested (unanchored) against each member name; matches are extracted.
    #[serde(default)]
    pattern: Option<String>,
    /// Destination directory, relative to the manifest dir. Members are written under
    /// it preserving their real-case relative path.
    dest: String,
    /// Optional JSON file path, relative to the manifest dir, recording each extracted
    /// member's zip-recorded date as `[{"member": "<name>", "date": "YYYY-MM-DD"}]`.
    #[serde(default)]
    dates: Option<String>,
    /// Whether to delete the files under `dest` the archive does not hold, once every
    /// selected member is extracted.
    #[serde(default)]
    remove_stale: bool,
}

impl ArchiveExtractConfig {
    fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("archive_extract: invalid `with:` config: {}", e))
        })?;
        if cfg.members.is_empty() && cfg.pattern.is_none() {
            return Err(Error::ManifestValidation(
                "archive_extract: specify at least one of `members` or `pattern`".to_string(),
            ));
        }
        if let Some(dates) = &cfg.dates
            && (dates.trim().is_empty() || dates.ends_with('/') || dates.ends_with('\\'))
        {
            return Err(Error::ManifestValidation(
                "archive_extract: `dates` must be a non-empty file path".to_string(),
            ));
        }
        Ok(cfg)
    }

    /// Compile `pattern` (if any), mapping a bad regex to a load-time validation error.
    fn compiled_pattern(&self) -> Result<Option<regex::Regex>> {
        match &self.pattern {
            None => Ok(None),
            Some(p) => regex::Regex::new(p).map(Some).map_err(|e| {
                Error::ManifestValidation(format!(
                    "archive_extract: invalid `pattern` regex '{}': {}",
                    p, e
                ))
            }),
        }
    }
    /// What `run` extracts, from where to where, resolved against the Protocol's
    /// directory.
    fn extraction(&self, dir: &Path) -> Result<Extraction> {
        Ok(Extraction {
            archive: dir.join(&self.archive),
            dest: dir.join(&self.dest),
            members: self.members.clone(),
            pattern: self.compiled_pattern()?,
            dates: self.dates.as_deref().map(|d| dir.join(d)),
            remove_stale: self.remove_stale,
        })
    }
}

/// What an `archive_extract` step extracts with [`extract_members`], and whether it then
/// clears `dest` with [`remove_stale_files`].
struct Extraction {
    archive: PathBuf,
    dest: PathBuf,
    members: Vec<String>,
    pattern: Option<regex::Regex>,
    dates: Option<PathBuf>,
    remove_stale: bool,
}

/// Whether a zip member is selected: an exact name in `members`, or a `pattern` hit.
fn member_selected(name: &str, members: &[String], pattern: Option<&regex::Regex>) -> bool {
    members.iter().any(|m| m == name) || pattern.map(|re| re.is_match(name)).unwrap_or(false)
}

/// Resolve a zip member name to a SAFE relative path (case preserved). Returns `None`
/// for a zip-slip attempt — an absolute path, a Windows drive, or any `..` component —
/// so nothing can be written outside `dest`.
fn safe_relative(name: &str) -> Option<PathBuf> {
    if name.starts_with('/') || name.starts_with('\\') {
        return None;
    }
    let b = name.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return None; // Windows drive-absolute (C:\…)
    }
    let mut rel = PathBuf::new();
    for comp in name.split(['/', '\\']) {
        match comp {
            "" | "." => continue,
            ".." => return None,
            c => rel.push(c),
        }
    }
    if rel.as_os_str().is_empty() {
        return None;
    }
    Some(rel)
}

/// One row written into the `dates` JSON file: the zip member's name and the local
/// date (`YYYY-MM-DD`, no time zone) its central-directory entry records.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct ExtractedMemberDate {
    member: String,
    date: String,
}

/// IEEE 802.3 CRC-32, used to verify Info-ZIP Unicode Path (`0x7075`) extra fields
/// when scanning central directory entries directly.
fn ieee_crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

/// Decode a CP437 byte sequence (used for a zip central-directory name that is not
/// valid UTF-8 and has no CRC-matching Unicode Path extra field, whatever the UTF-8
/// flag says).
fn decode_cp437(bytes: &[u8]) -> String {
    #[rustfmt::skip]
    const UPPER: [char; 128] = [
        'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å',
        'É', 'æ', 'Æ', 'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ',
        'á', 'í', 'ó', 'ú', 'ñ', 'Ñ', 'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»',
        '░', '▒', '▓', '│', '┤', '╡', '╢', '╖', '╕', '╣', '║', '╗', '╝', '╜', '╛', '┐',
        '└', '┴', '┬', '├', '─', '┼', '╞', '╟', '╚', '╔', '╩', '╦', '╠', '═', '╬', '╧',
        '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘', '┌', '█', '▄', '▌', '▐', '▀',
        'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ', '∞', 'φ', 'ε', '∩',
        '≡', '±', '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²', '■', '\u{00a0}',
    ];
    bytes
        .iter()
        .map(|&b| {
            if b < 0x80 {
                b as char
            } else {
                UPPER[(b - 0x80) as usize]
            }
        })
        .collect()
}

/// Look up an Info-ZIP Unicode Path extra field (`0x7075`) matching `name_raw`'s CRC-32.
fn unicode_path_from_extra(extra: &[u8], name_raw: &[u8]) -> Option<String> {
    let mut pos = 0;
    while pos + 4 <= extra.len() {
        let id = u16::from_le_bytes([extra[pos], extra[pos + 1]]);
        let len = u16::from_le_bytes([extra[pos + 2], extra[pos + 3]]) as usize;
        pos += 4;
        if pos + len > extra.len() {
            break;
        }
        let data = &extra[pos..pos + len];
        pos += len;
        if id == 0x7075 && data.len() >= 5 && data[0] == 1 {
            let expected_crc = u32::from_le_bytes([data[1], data[2], data[3], data[4]]);
            if expected_crc == ieee_crc32(name_raw)
                && let Ok(s) = std::str::from_utf8(&data[5..])
            {
                return Some(s.to_string());
            }
        }
    }
    None
}

/// Walk the zip's central directory from `cd_start` and return every non-directory
/// entry's name in archive order, preserving duplicates.
///
/// `zip::ZipArchive` indexes entries into a map keyed by name, silently collapsing
/// duplicate central-directory entries to the last one. Scanning the central directory
/// records directly lets `archive_extract` detect and refuse a selected member that
/// appears more than once before extracting or writing anything.
fn read_central_directory_file_names<R: std::io::Read + std::io::Seek>(
    reader: &mut R,
    cd_start: u64,
) -> Result<Vec<String>> {
    use std::io::SeekFrom;
    const CD_MAGIC: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];

    reader
        .seek(SeekFrom::Start(cd_start))
        .map_err(|e| fetch_failed(format!("archive_extract: seek central directory: {}", e)))?;

    let mut names = Vec::new();
    let mut sig = [0u8; 4];
    loop {
        if let Err(e) = reader.read_exact(&mut sig) {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                break;
            }
            return Err(fetch_failed(format!(
                "archive_extract: read central directory: {}",
                e
            )));
        }
        if sig != CD_MAGIC {
            break;
        }
        let mut rest = [0u8; 42];
        reader
            .read_exact(&mut rest)
            .map_err(|e| fetch_failed(format!("archive_extract: read central header: {}", e)))?;
        // Offsets relative to the 46-byte header, shifted by 4 bytes for `sig`.
        let name_len = u16::from_le_bytes([rest[24], rest[25]]) as usize;
        let extra_len = u16::from_le_bytes([rest[26], rest[27]]) as usize;
        let comment_len = u16::from_le_bytes([rest[28], rest[29]]) as usize;

        let mut name_raw = vec![0u8; name_len];
        reader.read_exact(&mut name_raw).map_err(|e| {
            fetch_failed(format!("archive_extract: read central header name: {}", e))
        })?;
        let mut extra_raw = vec![0u8; extra_len];
        reader.read_exact(&mut extra_raw).map_err(|e| {
            fetch_failed(format!("archive_extract: read central header extra: {}", e))
        })?;
        if comment_len > 0 {
            reader
                .seek(SeekFrom::Current(comment_len as i64))
                .map_err(|e| {
                    fetch_failed(format!(
                        "archive_extract: skip central header comment: {}",
                        e
                    ))
                })?;
        }

        // Decode the name the way `zip::ZipFile::name` does, so this count and the
        // extraction pass below select the same members: a CRC-matching Info-ZIP Unicode
        // Path field wins, then the raw name when it is valid UTF-8 (whatever the
        // UTF-8 flag says), then CP437.
        let name = unicode_path_from_extra(&extra_raw, &name_raw).unwrap_or_else(|| {
            match std::str::from_utf8(&name_raw) {
                Ok(utf8) => utf8.to_string(),
                Err(_) => decode_cp437(&name_raw),
            }
        });
        if name.ends_with('/') || name.ends_with('\\') {
            continue;
        }
        names.push(name);
    }
    Ok(names)
}

/// Validate the zip in `reader` and return the name of every file it holds, duplicates
/// included, with the reader to use again.
fn archive_file_names<R: std::io::Read + std::io::Seek>(reader: R) -> Result<(Vec<String>, R)> {
    let archive = zip::ZipArchive::new(reader)
        .map_err(|e| fetch_failed(format!("archive_extract: open zip: {}", e)))?;
    let cd_start = archive.central_directory_start();
    let mut reader = archive.into_inner();
    let names = read_central_directory_file_names(&mut reader, cd_start)?;
    Ok((names, reader))
}

/// Refuse a `remove_stale` step that could delete something other than an earlier
/// extraction: `dest` must resolve, symbolic links followed, to a directory below the
/// Protocol's own that holds neither the archive, the database nor arc's run records.
/// Called before anything is written.
fn check_dest_can_be_cleared(plan: &Extraction, ctx: &OpContext) -> Result<()> {
    let refuse = |why: String| {
        fetch_failed(format!(
            "archive_extract: `remove_stale` cannot clear `dest` {}: {}",
            plan.dest.display(),
            why
        ))
    };
    let root = std::fs::canonicalize(ctx.dir)
        .map_err(|e| refuse(format!("resolve the protocol directory: {}", e)))?;
    let dest = crate::subflow::canonicalize_inside(&root, &plan.dest)
        .map_err(|e| refuse(e.to_string()))?;
    if dest == root {
        return Err(refuse("it is the protocol directory".to_string()));
    }
    let resolve = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let records = resolve(&root.join("build").join(".arcform"));
    if records.starts_with(&dest) || dest.starts_with(&records) {
        return Err(refuse("arc keeps its run records there".to_string()));
    }
    for (what, path) in [("archive", &*plan.archive), ("database", ctx.db_path)] {
        if resolve(path).starts_with(&dest) {
            return Err(refuse(format!("it holds the {} {}", what, path.display())));
        }
    }
    Ok(())
}

/// Delete every file under `dest` that is neither a file the archive holds (`held`, its
/// member names) nor `dates`, and each subdirectory that leaves empty. Returns how many
/// files went. A symbolic link is neither followed nor deleted: extraction never makes one.
fn remove_stale_files(dest: &Path, held: &[String], dates: Option<&Path>) -> Result<usize> {
    let root = std::fs::canonicalize(dest).map_err(|e| {
        fetch_failed(format!(
            "archive_extract: resolve {}: {}",
            dest.display(),
            e
        ))
    })?;
    // A case-insensitive filesystem can keep an earlier spelling of a member's name when
    // the new one is renamed over it, so each file is kept under the name on disk too.
    let mut keep = std::collections::BTreeSet::new();
    let paths = held
        .iter()
        .filter_map(|name| safe_relative(name))
        .map(|rel| root.join(rel))
        .chain(dates.map(Path::to_path_buf));
    for path in paths {
        if let Ok(on_disk) = std::fs::canonicalize(&path) {
            keep.insert(on_disk);
        }
        keep.insert(path);
    }
    remove_files_except(&root, &keep)
}

/// The walk behind [`remove_stale_files`], over one directory.
fn remove_files_except(dir: &Path, keep: &std::collections::BTreeSet<PathBuf>) -> Result<usize> {
    let failed = |what: &str, path: &Path, e: std::io::Error| {
        fetch_failed(format!(
            "archive_extract: {} {}: {}",
            what,
            path.display(),
            e
        ))
    };
    let entries = std::fs::read_dir(dir)
        .and_then(|entries| entries.collect::<std::io::Result<Vec<_>>>())
        .map_err(|e| failed("list", dir, e))?;
    let mut removed = 0;
    for entry in entries {
        let path = entry.path();
        let kind = entry.file_type().map_err(|e| failed("read", &path, e))?;
        if kind.is_dir() {
            let below = remove_files_except(&path, keep)?;
            let emptied = below > 0
                && std::fs::read_dir(&path)
                    .map_err(|e| failed("list", &path, e))?
                    .next()
                    .is_none();
            if emptied {
                std::fs::remove_dir(&path).map_err(|e| failed("remove", &path, e))?;
            }
            removed += below;
        } else if kind.is_file() && !keep.contains(&path) {
            std::fs::remove_file(&path).map_err(|e| failed("remove", &path, e))?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Begin putting one extracted member on disk, before it is renamed into place.
/// [`finish_member_sync`] completes the work for every member at once.
///
/// `File::sync_all` is a full flush of the drive's own cache on macOS (`F_FULLFSYNC`),
/// at about 4 ms a file, which took hours over a million members. A plain `fsync` there
/// hands the file to the drive without that flush. Linux needs nothing for each file,
/// because `syncfs` waits for them all at the end. Elsewhere each file is synced in full.
///
/// Best-effort, as some filesystems refuse to sync.
fn start_member_sync(file: &std::fs::File) {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: `file` is open for the whole call.
        let _ = unsafe { libc::fsync(file.as_raw_fd()) };
    }
    #[cfg(target_os = "linux")]
    let _ = file;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = file.sync_all();
}

/// Put every extracted member, and the names they were renamed to, on disk before the
/// step is recorded as done. `dirs` is every directory written to. Returns how many
/// filesystems took a full sync, which is always 0 where each file was synced in full.
///
/// A crash before this returns can leave a member incomplete under its own name. The
/// step was not recorded as done, and arc hashes what a step wrote before it skips one,
/// so the next run extracts again.
fn finish_member_sync(dirs: &std::collections::BTreeSet<PathBuf>) -> usize {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::unix::fs::MetadataExt;
        // One full sync for each filesystem: a linked subdirectory can be on another.
        let mut filesystems = std::collections::BTreeMap::new();
        for dir in dirs {
            if let Ok(dir) = std::fs::File::open(dir)
                && let Ok(meta) = dir.metadata()
            {
                start_member_sync(&dir);
                filesystems.insert(meta.dev(), dir);
            }
        }
        filesystems.values().filter(|dir| sync_drive(dir)).count()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = dirs;
        0
    }
}

/// Flush the drive's own cache, which covers every file already handed to that drive.
#[cfg(target_os = "macos")]
fn sync_drive(dir: &std::fs::File) -> bool {
    dir.sync_all().is_ok()
}

/// Write out everything waiting on the filesystem `dir` is on.
#[cfg(target_os = "linux")]
fn sync_drive(dir: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: `dir` is open for the whole call.
    unsafe { libc::syncfs(dir.as_raw_fd()) == 0 }
}

/// Extract the selected members of a zip `reader` into `dest`: case-preserving on
/// disk, zip-slip guarded, atomic per-file write, with one full sync to disk after the
/// last member. When `dates_out` is set, also writes each extracted member's
/// zip-recorded local date (`YYYY-MM-DD`, no time zone) as a JSON array of
/// `{"member", "date"}` objects sorted by `member`.
///
/// Validates all selected members before creating or writing any output: every explicit
/// entry in `members` must appear in the archive exactly once, no selected member may
/// appear more than once, and when `dates_out` is set every selected member must carry
/// a valid date in the archive. Returns the written member paths. Factored out of `run`
/// so extraction is unit-testable against an in-memory zip.
fn extract_members<R: std::io::Read + std::io::Seek>(
    reader: R,
    dest: &Path,
    members: &[String],
    pattern: Option<&regex::Regex>,
    dates_out: Option<&Path>,
) -> Result<Vec<PathBuf>> {
    extract_members_then(reader, dest, members, pattern, dates_out, |dirs| {
        finish_member_sync(dirs);
    })
}

/// [`extract_members`], with `finish` called once every member is in place, on every
/// directory written to, `dest` included.
fn extract_members_then<R: std::io::Read + std::io::Seek>(
    reader: R,
    dest: &Path,
    members: &[String],
    pattern: Option<&regex::Regex>,
    dates_out: Option<&Path>,
    finish: impl FnOnce(&std::collections::BTreeSet<PathBuf>),
) -> Result<Vec<PathBuf>> {
    use std::collections::{BTreeMap, BTreeSet};

    // First validate the zip and read every central-directory file name (preserving
    // duplicates, which `zip::ZipArchive` collapses into an IndexMap).
    let (cd_names, reader) = archive_file_names(reader)?;

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for name in &cd_names {
        if member_selected(name, members, pattern) {
            *counts.entry(name.clone()).or_insert(0) += 1;
        }
    }
    for m in members {
        let count = counts.get(m).copied().unwrap_or(0);
        if count != 1 {
            return Err(fetch_failed(format!(
                "archive_extract: archive holds {} members named '{}'; expected 1",
                count, m
            )));
        }
    }
    for (name, count) in &counts {
        if *count > 1 {
            return Err(fetch_failed(format!(
                "archive_extract: archive holds {} members named '{}'; expected 1",
                count, name
            )));
        }
    }

    // Re-open the archive (every selected name is now known to be unique) and
    // pre-validate paths and recorded dates before touching the filesystem.
    let mut archive = zip::ZipArchive::new(reader)
        .map_err(|e| fetch_failed(format!("archive_extract: open zip: {}", e)))?;

    struct PlannedMember {
        index: usize,
        name: String,
        rel: PathBuf,
        date: Option<String>,
    }

    let mut plan: Vec<PlannedMember> = Vec::new();
    let mut seen_rel: BTreeSet<PathBuf> = BTreeSet::new();
    for i in 0..archive.len() {
        let entry = archive
            .by_index_raw(i)
            .map_err(|e| fetch_failed(format!("archive_extract: read entry {}: {}", i, e)))?;
        if entry.is_dir() {
            continue;
        }
        let name = entry
            .name()
            .map_err(|e| fetch_failed(format!("archive_extract: entry {} name: {}", i, e)))?
            .into_owned();
        if !member_selected(&name, members, pattern) {
            continue;
        }
        let rel = safe_relative(&name).ok_or_else(|| {
            fetch_failed(format!(
                "archive_extract: unsafe member path '{}' (zip-slip rejected)",
                name
            ))
        })?;
        if !seen_rel.insert(rel.clone()) {
            return Err(fetch_failed(format!(
                "archive_extract: multiple selected members resolve to '{}'",
                rel.display()
            )));
        }
        if let Some(dp) = dates_out
            && dest.join(&rel) == dp
        {
            return Err(fetch_failed(format!(
                "archive_extract: dates path '{}' collides with extracted member '{}'",
                dp.display(),
                name
            )));
        }
        let date = if dates_out.is_some() {
            let dt = entry.last_modified().ok_or_else(|| {
                fetch_failed(format!(
                    "archive_extract: member '{}' carries no valid date in the archive",
                    name
                ))
            })?;
            Some(format!(
                "{:04}-{:02}-{:02}",
                dt.year(),
                dt.month(),
                dt.day()
            ))
        } else {
            None
        };
        plan.push(PlannedMember {
            index: i,
            name,
            rel,
            date,
        });
    }

    std::fs::create_dir_all(dest)
        .map_err(|e| fetch_failed(format!("archive_extract: mkdir {}: {}", dest.display(), e)))?;

    let mut written = Vec::with_capacity(plan.len());
    let mut recorded_dates = Vec::with_capacity(plan.len());
    let mut dirs = BTreeSet::from([dest.to_path_buf()]);
    for item in plan {
        let mut entry = archive.by_index(item.index).map_err(|e| {
            fetch_failed(format!("archive_extract: read entry {}: {}", item.index, e))
        })?;
        let target = dest.join(&item.rel);
        if let Some(parent) = target.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| {
                fetch_failed(format!(
                    "archive_extract: mkdir {}: {}",
                    parent.display(),
                    e
                ))
            })?;
            // Every directory from the member's own up to `dest`, since any of them may be new.
            let below_dest = parent.ancestors().take_while(|dir| *dir != dest);
            dirs.extend(below_dest.map(Path::to_path_buf));
        }
        // Atomic per-file write: sibling `<target>.part`, then rename.
        let mut tmp_os = target.clone().into_os_string();
        tmp_os.push(".part");
        let tmp = PathBuf::from(tmp_os);
        let mut f = std::fs::File::create(&tmp).map_err(|e| {
            fetch_failed(format!("archive_extract: create {}: {}", tmp.display(), e))
        })?;
        std::io::copy(&mut entry, &mut f).map_err(|e| {
            fetch_failed(format!("archive_extract: extract '{}': {}", item.name, e))
        })?;
        start_member_sync(&f);
        drop(f);
        std::fs::rename(&tmp, &target).map_err(|e| {
            fetch_failed(format!(
                "archive_extract: rename {}: {}",
                target.display(),
                e
            ))
        })?;
        written.push(target);
        if let Some(date) = item.date {
            recorded_dates.push(ExtractedMemberDate {
                member: item.name,
                date,
            });
        }
    }

    finish(&dirs);

    if let Some(dates_path) = dates_out {
        recorded_dates.sort_by(|a, b| a.member.cmp(&b.member));
        let mut payload = serde_json::to_string_pretty(&recorded_dates)
            .map_err(|e| fetch_failed(format!("archive_extract: serialize dates: {}", e)))?;
        payload.push('\n');
        if let Some(parent) = dates_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| {
                fetch_failed(format!(
                    "archive_extract: mkdir {}: {}",
                    parent.display(),
                    e
                ))
            })?;
        }
        let mut tmp_os = dates_path.as_os_str().to_os_string();
        tmp_os.push(".part");
        let tmp = PathBuf::from(tmp_os);
        let mut f = std::fs::File::create(&tmp).map_err(|e| {
            fetch_failed(format!("archive_extract: create {}: {}", tmp.display(), e))
        })?;
        std::io::Write::write_all(&mut f, payload.as_bytes()).map_err(|e| {
            fetch_failed(format!("archive_extract: write {}: {}", tmp.display(), e))
        })?;
        let _ = f.sync_all();
        drop(f);
        std::fs::rename(&tmp, dates_path).map_err(|e| {
            fetch_failed(format!(
                "archive_extract: rename {}: {}",
                dates_path.display(),
                e
            ))
        })?;
    }

    Ok(written)
}

impl Operator for ArchiveExtract {
    fn name(&self) -> &'static str {
        "archive_extract"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = ArchiveExtractConfig::parse(with)?;
        cfg.compiled_pattern()?; // fail fast on a bad regex at manifest load
        // Returned case-preserved, exactly as `members` names them — this is the one
        // place a zip member's real, possibly mixed case is known before extraction
        // ever runs. `asset.rs` lowercases for graph identity and keeps this raw
        // spelling alongside it for on-disk resolution (see its `declared_case`).
        // Explicit `members` give per-file produced nodes; a pattern-only selection
        // isn't known until the archive is opened, so `dest` stands in as the coarse
        // produced node.
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.archive.clone(), crate::asset_kind::AssetKind::File);
        if cfg.members.is_empty() {
            // Pattern-only selection isn't known until the archive is opened, so
            // `dest` stands in as the coarse produced node — and it really is a
            // directory: extraction writes however many files the pattern matches
            // into it, not one file under that name.
            assets.record_produces(cfg.dest.clone(), crate::asset_kind::AssetKind::Directory);
        } else {
            // Explicit `members` give per-file produced nodes, case-preserved
            // exactly as `members` names them.
            let base = cfg.dest.trim_end_matches('/');
            for m in &cfg.members {
                assets.record_produces(
                    format!("{}/{}", base, m),
                    crate::asset_kind::AssetKind::File,
                );
            }
        }
        if let Some(dates) = &cfg.dates {
            assets.record_produces(dates.clone(), crate::asset_kind::AssetKind::File);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = ArchiveExtractConfig::parse(with)?;
        let plan = cfg.extraction(ctx.dir)?;
        let file = std::fs::File::open(&plan.archive).map_err(|e| {
            fetch_failed(format!(
                "archive_extract: open {}: {}",
                plan.archive.display(),
                e
            ))
        })?;
        let (held, file) = if plan.remove_stale {
            check_dest_can_be_cleared(&plan, ctx)?;
            let (held, file) = archive_file_names(file)?;
            if !held
                .iter()
                .any(|name| member_selected(name, &plan.members, plan.pattern.as_ref()))
            {
                return Err(fetch_failed(format!(
                    "archive_extract: no member of {} is selected, so `remove_stale` removed nothing from {}",
                    plan.archive.display(),
                    plan.dest.display()
                )));
            }
            (held, file)
        } else {
            (Vec::new(), file)
        };
        extract_members(
            file,
            &plan.dest,
            &plan.members,
            plan.pattern.as_ref(),
            plan.dates.as_deref(),
        )?;
        // Last, so a failed extraction leaves the earlier files in place.
        let mut stderr = String::new();
        if plan.remove_stale {
            let removed = remove_stale_files(&plan.dest, &held, plan.dates.as_deref())?;
            if removed > 0 {
                stderr = format!(
                    "archive_extract: removed {} file(s) the archive does not hold from {}\n",
                    removed,
                    plan.dest.display()
                );
            }
        }
        Ok(StepOutput {
            stderr,
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// splink (transform) — probabilistic record linkage with a model the Protocol
// supplies. This operator holds no dataset's columns or model: the inputs, the
// Splink settings JSON and the threshold all come from `with:`, and the frozen script scores the pairs with the model as given
// (it never trains). `op: splink@1` addresses the exact script bytes embedded below.
// Same uv-run substrate as the other frozen-script operators; runs in OutputMode::Inherit so the
// script's refusals stream as they happen.
// ─────────────────────────────────────────────────────────────────────────────

/// The splink script, pinned into the binary. `@1` == these exact bytes.
const SPLINK_PY: &str = include_str!("../operators/splink/splink.py");

/// The script cache directory `materialize_frozen_script` builds for this operator.
/// Test-only, for the same reason [`UMAP_PROJECT_CACHE_DIR`] is.
#[cfg(test)]
const SPLINK_CACHE_DIR: &str = "arcform-op-splink-1.0.0";

struct Splink;

/// One input: a Parquet file under the role the model's SQL and the output name it by.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct SplinkInput {
    role: String,
    path: String,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct SplinkConfig {
    /// The inputs, each a `reads` asset resolved against ctx.dir.
    inputs: Vec<SplinkInput>,
    /// The Splink settings JSON (a `reads` asset).
    model: String,
    /// The predictions Parquet (the `produces` asset).
    out: String,
    /// Keep pairs at or above this probability, in `[0, 1)`. Omitted from the argv
    /// when unset.
    #[serde(default)]
    threshold_match_probability: Option<f64>,
    /// Keep pairs at or above this weight. Omitted from the argv when unset.
    #[serde(default)]
    threshold_match_weight: Option<f64>,
}

impl SplinkConfig {
    fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("splink: invalid `with:` config: {}", e))
        })
    }

    /// Refuse, at manifest load, what is decidable without reading a file. The role
    /// and probability rules are the script's own, stated here so a manifest is
    /// refused before `uv` starts.
    fn validate(&self) -> Result<()> {
        if self.inputs.is_empty() {
            return Err(Error::ManifestValidation(
                "splink: `inputs:` is empty — name at least one Parquet file to score, each \
                 with a `role` and a `path`"
                    .to_string(),
            ));
        }
        for (at, input) in self.inputs.iter().enumerate() {
            let mut chars = input.role.chars();
            let shaped = chars.next().is_some_and(|c| c.is_ascii_lowercase())
                && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
            if !shaped {
                return Err(Error::ManifestValidation(format!(
                    "splink: `inputs:` role {:?} is not a lowercase letter followed by \
                     lowercase letters, digits or underscores",
                    input.role
                )));
            }
            if self.inputs[..at].iter().any(|i| i.role == input.role) {
                return Err(Error::ManifestValidation(format!(
                    "splink: `inputs:` gives the role {:?} more than once — each input \
                     needs a role of its own",
                    input.role
                )));
            }
        }
        if self.threshold_match_probability.is_some() && self.threshold_match_weight.is_some() {
            return Err(Error::ManifestValidation(
                "splink: `threshold_match_probability` and `threshold_match_weight` are \
                 both set — set one, or neither to write every blocked pair"
                    .to_string(),
            ));
        }
        if let Some(p) = self.threshold_match_probability
            && !(0.0..1.0).contains(&p)
        {
            return Err(Error::ManifestValidation(format!(
                "splink: `threshold_match_probability: {}` is outside [0, 1)",
                p
            )));
        }
        if let Some(w) = self.threshold_match_weight
            && !w.is_finite()
        {
            return Err(Error::ManifestValidation(format!(
                "splink: `threshold_match_weight: {}` is not a finite number",
                w
            )));
        }
        Ok(())
    }
}

impl Operator for Splink {
    fn name(&self) -> &'static str {
        "splink"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = SplinkConfig::parse(with)?;
        cfg.validate()?;
        let mut assets = OpAssets::default();
        for input in &cfg.inputs {
            assets.record_reads(input.path.clone(), crate::asset_kind::AssetKind::File);
        }
        assets.record_reads(cfg.model.clone(), crate::asset_kind::AssetKind::File);
        assets.record_produces(cfg.out.clone(), crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = SplinkConfig::parse(with)?;
        cfg.validate()?;
        let out = ctx.dir.join(&cfg.out);
        if let Some(parent) = out.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let args = splink_invocation(&cfg, ctx.dir)?;
        run_process("uv", &args, ctx, OutputMode::Inherit, "splink")
    }
}

/// The full argv `run` hands `uv`: materialise the frozen script and build its
/// arguments. One `--input ROLE=PATH` per input in manifest order, then the model and
/// the output, then the one threshold the manifest set, if any.
fn splink_invocation(cfg: &SplinkConfig, dir: &Path) -> Result<Vec<String>> {
    let script = materialize_frozen_script("splink", "1.0.0", SPLINK_PY)?;
    let at = |p: &str| dir.join(p).display().to_string();
    let mut extra = Vec::new();
    for input in &cfg.inputs {
        extra.push("--input".to_string());
        extra.push(format!("{}={}", input.role, at(&input.path)));
    }
    extra.push("--model".to_string());
    extra.push(at(&cfg.model));
    extra.push("--out".to_string());
    extra.push(at(&cfg.out));
    if let Some(p) = cfg.threshold_match_probability {
        extra.push("--threshold-match-probability".to_string());
        extra.push(p.to_string());
    }
    if let Some(w) = cfg.threshold_match_weight {
        extra.push("--threshold-match-weight".to_string());
        extra.push(w.to_string());
    }
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}

// ─────────────────────────────────────────────────────────────────────────────
// ydf (model) — train a decision forest with YDF and apply it. The training table,
// label, features and learner all come from `with:`; the frozen script trains one
// model on `train`, writes `score` (or `train`) back with a prediction column to `out`,
// and saves the model to `model` when asked. `op: ydf@1` addresses the exact script
// bytes embedded below.
//
// Why a managed environment: no DuckDB extension trains gradient boosted trees and
// keeps the model as a file a later step can read, and no Rust crate offers YDF's
// learners; YDF's own interface is its Python package.
// ─────────────────────────────────────────────────────────────────────────────

/// The ydf script, pinned into the binary. `@1` == these exact bytes.
const YDF_PY: &str = include_str!("../operators/ydf/ydf_forest.py");

/// The script's file name in its cache directory: never `ydf.py`, which would shadow
/// the `ydf` package (see [`materialize_frozen_script_as`]).
const YDF_SCRIPT_FILE: &str = "ydf_forest.py";

/// The script cache directory `materialize_frozen_script_as` builds for this operator.
/// Test-only, for the same reason [`UMAP_PROJECT_CACHE_DIR`] is.
#[cfg(test)]
const YDF_CACHE_DIR: &str = "arcform-op-ydf-1.0.0";

/// The learning tasks `ydf@1` trains for, as the script names them.
const YDF_TASKS: &[&str] = &["classification", "regression"];

/// The learners `ydf@1` trains with, as the script names them.
const YDF_LEARNERS: &[&str] = &["cart", "gradient_boosted_trees", "random_forest"];

struct Ydf;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct YdfConfig {
    /// The training Parquet (a `reads` asset).
    train: String,
    /// The column the model learns to predict.
    label: String,
    /// `classification` or `regression`; the script's default when unset.
    #[serde(default)]
    task: Option<String>,
    /// One of [`YDF_LEARNERS`]; the script's default when unset.
    #[serde(default)]
    learner: Option<String>,
    /// The columns learnt from, in order. Empty: every column but the label.
    #[serde(default)]
    features: Option<Vec<String>>,
    #[serde(default)]
    num_trees: Option<u64>,
    #[serde(default)]
    seed: Option<u64>,
    /// The Parquet scored (a `reads` asset); `train` when unset.
    #[serde(default)]
    score: Option<String>,
    /// The predictions Parquet (a `produces` asset).
    out: String,
    #[serde(default)]
    prediction_column: Option<String>,
    /// The directory the trained model is saved to (a `produces` asset).
    #[serde(default)]
    model: Option<String>,
}

impl YdfConfig {
    fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone())
            .map_err(|e| Error::ManifestValidation(format!("ydf: invalid `with:` config: {}", e)))
    }

    /// Refuse, at manifest load, what is decidable without reading a file. The script
    /// repeats each rule, so it refuses the same things when run outside arc.
    fn validate(&self) -> Result<()> {
        let refuse = |why: String| Err(Error::ManifestValidation(format!("ydf: {why}")));
        if let Some(task) = &self.task
            && !YDF_TASKS.contains(&task.as_str())
        {
            return refuse(format!(
                "`task: {task}` is not one of {}",
                YDF_TASKS.join(", ")
            ));
        }
        if let Some(learner) = &self.learner
            && !YDF_LEARNERS.contains(&learner.as_str())
        {
            return refuse(format!(
                "`learner: {learner}` is not one of {}",
                YDF_LEARNERS.join(", ")
            ));
        }
        if self.learner.as_deref() == Some("cart") && self.num_trees.is_some() {
            return refuse("`num_trees` is set, but a cart learner grows one tree".to_string());
        }
        if self.num_trees == Some(0) {
            return refuse("`num_trees: 0` — a forest needs at least one tree".to_string());
        }
        if self.label.is_empty() {
            return refuse("`label` is empty".to_string());
        }
        if let Some(features) = &self.features {
            if features.is_empty() {
                return refuse(
                    "`features` is empty — leave it out to learn from every column but the \
                     label"
                        .to_string(),
                );
            }
            for (at, feature) in features.iter().enumerate() {
                if feature == &self.label {
                    return refuse(format!(
                        "feature {feature:?} is the label — a model cannot learn from its own \
                         answer"
                    ));
                }
                if features[..at].contains(feature) {
                    return refuse(format!("feature {feature:?} is named more than once"));
                }
            }
        }
        if self.prediction_column.as_deref() == Some("") {
            return refuse("`prediction_column` is empty".to_string());
        }
        // What the step writes stays inside the Protocol's folder: the model directory
        // is replaced whole on every run.
        let written: Vec<&String> = std::iter::once(&self.out).chain(&self.model).collect();
        let reads: Vec<&String> = std::iter::once(&self.train).chain(&self.score).collect();
        refuse_unsafe_writes("ydf", &reads, &written)
    }
}

impl Operator for Ydf {
    fn name(&self) -> &'static str {
        "ydf"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = YdfConfig::parse(with)?;
        cfg.validate()?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.train.clone(), crate::asset_kind::AssetKind::File);
        if let Some(score) = &cfg.score {
            assets.record_reads(score.clone(), crate::asset_kind::AssetKind::File);
        }
        assets.record_produces(cfg.out.clone(), crate::asset_kind::AssetKind::File);
        if let Some(model) = &cfg.model {
            assets.record_produces(model.clone(), crate::asset_kind::AssetKind::Directory);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = YdfConfig::parse(with)?;
        cfg.validate()?;
        ydf_refuse_writes_outside(&cfg, ctx.dir)?;
        if let Some(parent) = ctx.dir.join(&cfg.out).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let args = ydf_invocation(&cfg, ctx.dir)?;
        run_process("uv", &args, ctx, OutputMode::Inherit, "ydf")
    }
}

/// Refuse an `out` or `model` that resolves outside the Protocol's folder on disk,
/// before anything is created: [`YdfConfig::validate`] checks the paths by their
/// names, and a symbolic link inside the folder (`build` pointing elsewhere) could
/// still carry a write, or the model directory's replacement, out of it. A dangling
/// link at `out` itself is allowed, since the script renames its file over the link.
fn ydf_refuse_writes_outside(cfg: &YdfConfig, dir: &Path) -> Result<()> {
    refuse_file_writes_outside("ydf", &[("out", &cfg.out)], dir)?;
    if let Some(model) = &cfg.model {
        let at = dir.join(crate::manifest::normalize_declared_path(model));
        if !crate::protocol_files::resolves_inside(dir, &at)? {
            return Err(write_resolves_outside("ydf", "model", model));
        }
    }
    Ok(())
}

/// The full argv `run` hands `uv`: materialise the frozen script and build its
/// arguments. Paths are joined to the Protocol's folder as their normal spelling,
/// with no trailing `/`, which would make the script follow a symbolic link at the
/// model's path. One `--feature` per feature in manifest order; every optional key only
/// when the manifest set it, so the script's defaults are the one place they are
/// written down.
fn ydf_invocation(cfg: &YdfConfig, dir: &Path) -> Result<Vec<String>> {
    let script = materialize_frozen_script_as("ydf", "1.0.0", YDF_SCRIPT_FILE, YDF_PY)?;
    let at = |p: &str| {
        dir.join(crate::manifest::normalize_declared_path(p))
            .display()
            .to_string()
    };
    let mut extra = vec![
        "--train".to_string(),
        at(&cfg.train),
        "--label".to_string(),
        cfg.label.clone(),
    ];
    let mut option = |flag: &str, value: Option<String>| {
        if let Some(value) = value {
            extra.push(flag.to_string());
            extra.push(value);
        }
    };
    option("--task", cfg.task.clone());
    option("--learner", cfg.learner.clone());
    for feature in cfg.features.iter().flatten() {
        option("--feature", Some(feature.clone()));
    }
    option("--num-trees", cfg.num_trees.map(|n| n.to_string()));
    option("--seed", cfg.seed.map(|n| n.to_string()));
    option("--score", cfg.score.as_deref().map(at));
    option("--out", Some(at(&cfg.out)));
    option("--prediction-column", cfg.prediction_column.clone());
    option("--model", cfg.model.as_deref().map(at));
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}

// ─────────────────────────────────────────────────────────────────────────────
// forecast (model) — forecast the next periods of time series with statsforecast. The
// table, its series, time and value columns, the horizon and the model all come from
// `with:`; the frozen script writes one row for each series and future period, with
// prediction intervals, to `out`. `op: forecast@1` addresses the exact script bytes
// embedded below.
//
// Why a managed environment: the vetted DuckDB extensions hold no ARIMA, ETS and Theta
// forecasting, and no one Rust crate offers the three with automatic selection.
// ─────────────────────────────────────────────────────────────────────────────

/// The forecast script, pinned into the binary. `@1` == these exact bytes.
const FORECAST_PY: &str = include_str!("../operators/forecast/forecast.py");

/// The script cache directory `materialize_frozen_script` builds for this operator.
/// Test-only, for the same reason [`UMAP_PROJECT_CACHE_DIR`] is.
#[cfg(test)]
const FORECAST_CACHE_DIR: &str = "arcform-op-forecast-1.0.0";

/// The models `forecast@1` fits, as the script names them.
const FORECAST_MODELS: &[&str] = &[
    "auto",
    "arima",
    "drift",
    "ets",
    "mean",
    "naive",
    "seasonal_naive",
    "theta",
];

/// The prediction intervals written when the step names none, as in the script.
const FORECAST_LEVELS: &[u64] = &[80, 95];

struct Forecast;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct ForecastConfig {
    /// The Parquet of known values (a `reads` asset).
    input: String,
    /// The column naming each row's series; the whole table is one series when unset.
    series: Option<String>,
    /// The date, timestamp or integer column that orders a series.
    time: String,
    /// The number forecast.
    value: String,
    /// How many periods to forecast.
    horizon: u64,
    /// One of [`FORECAST_MODELS`]; the script's default when unset.
    model: Option<String>,
    /// Periods in a season; read from the time step by the script when unset.
    season_length: Option<u64>,
    /// Prediction interval percentages; [`FORECAST_LEVELS`] when unset.
    levels: Option<Vec<u64>>,
    /// The forecasts Parquet (a `produces` asset).
    out: String,
}

impl ForecastConfig {
    fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("forecast: invalid `with:` config: {}", e))
        })
    }

    /// Refuse, at manifest load, what is decidable without reading a file. The script
    /// repeats each rule, so it refuses the same things when run outside arc.
    fn validate(&self) -> Result<()> {
        let refuse = |why: String| Err(Error::ManifestValidation(format!("forecast: {why}")));
        if let Some(model) = &self.model
            && !FORECAST_MODELS.contains(&model.as_str())
        {
            return refuse(format!(
                "`model: {model}` is not one of {}",
                FORECAST_MODELS.join(", ")
            ));
        }
        if self.horizon == 0 {
            return refuse("`horizon: 0` — a forecast needs at least one period".to_string());
        }
        match self.season_length {
            Some(0) => return refuse("`season_length: 0` must be at least 1".to_string()),
            Some(1) if self.model.as_deref() == Some("seasonal_naive") => {
                return refuse("`seasonal_naive` needs a `season_length` of 2 or more".to_string());
            }
            _ => {}
        }
        if let Some(levels) = &self.levels {
            if levels.is_empty() {
                return refuse("`levels` is empty — leave it out for 80 and 95".to_string());
            }
            for (at, level) in levels.iter().enumerate() {
                if !(1..=99).contains(level) {
                    return refuse(format!("level {level} must be between 1 and 99"));
                }
                if levels[..at].contains(level) {
                    return refuse(format!("level {level} is given more than once"));
                }
            }
        }
        let mut written = vec!["model".to_string(), "forecast".to_string()];
        for level in self.levels.as_deref().unwrap_or(FORECAST_LEVELS) {
            written.push(format!("lower_{level}"));
            written.push(format!("upper_{level}"));
        }
        let keys = [
            ("series", self.series.as_deref()),
            ("time", Some(self.time.as_str())),
        ];
        refuse_column_names(
            "forecast",
            &[keys[0], keys[1], ("value", Some(self.value.as_str()))],
        )?;
        for (key, column) in keys {
            if let Some(column) = column
                // DuckDB reads `Model` and `model` as one name.
                && written.iter().any(|w| w.eq_ignore_ascii_case(column))
            {
                return refuse(format!(
                    "`{key}: {column}` has the name of a column the step writes — rename it in \
                     a SQL step first"
                ));
            }
        }
        refuse_unsafe_writes("forecast", &[&self.input], &[&self.out])
    }
}

impl Operator for Forecast {
    fn name(&self) -> &'static str {
        "forecast"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = ForecastConfig::parse(with)?;
        cfg.validate()?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input.clone(), crate::asset_kind::AssetKind::File);
        assets.record_produces(cfg.out.clone(), crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = ForecastConfig::parse(with)?;
        cfg.validate()?;
        refuse_file_writes_outside("forecast", &[("out", &cfg.out)], ctx.dir)?;
        if let Some(parent) = ctx.dir.join(&cfg.out).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let args = forecast_invocation(&cfg, ctx.dir)?;
        run_process("uv", &args, ctx, OutputMode::Inherit, "forecast")
    }
}

/// The full argv `run` hands `uv`: materialise the frozen script and build its
/// arguments. Every optional key only when the manifest set it, so the script's
/// defaults are the one place they are applied. A value goes in one argument with its
/// flag, so a column named `-x` is not read as an option.
fn forecast_invocation(cfg: &ForecastConfig, dir: &Path) -> Result<Vec<String>> {
    let script = materialize_frozen_script("forecast", "1.0.0", FORECAST_PY)?;
    let mut extra = Vec::new();
    let mut option = |flag: &str, value: Option<String>| {
        extra.extend(value.map(|value| format!("{flag}={value}")));
    };
    option("--input", Some(path_in(dir, &cfg.input)));
    option("--series", cfg.series.clone());
    option("--time", Some(cfg.time.clone()));
    option("--value", Some(cfg.value.clone()));
    option("--horizon", Some(cfg.horizon.to_string()));
    option("--model", cfg.model.clone());
    option("--season-length", cfg.season_length.map(|n| n.to_string()));
    for level in cfg.levels.iter().flatten() {
        option("--level", Some(level.to_string()));
    }
    option("--out", Some(path_in(dir, &cfg.out)));
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}

// ─────────────────────────────────────────────────────────────────────────────
// recommend (model) — learn from users' ratings of items with Surprise, and recommend.
// The ratings table, its user, item and rating columns and the algorithm all come from
// `with:`; the frozen script writes the top items for each user to `out`, and predicted
// ratings to `predictions` when asked. `op: recommend@1` addresses the exact script
// bytes embedded below.
//
// Why a managed environment: none of the vetted DuckDB extensions does collaborative
// filtering, and no Rust crate in wide use does.
// ─────────────────────────────────────────────────────────────────────────────

/// The recommend script, pinned into the binary. `@1` == these exact bytes.
const RECOMMEND_PY: &str = include_str!("../operators/recommend/recommend.py");

/// The script cache directory `materialize_frozen_script` builds for this operator.
/// Test-only, for the same reason [`UMAP_PROJECT_CACHE_DIR`] is.
#[cfg(test)]
const RECOMMEND_CACHE_DIR: &str = "arcform-op-recommend-1.0.0";

/// The algorithms `recommend@1` learns with, as the script names them.
const RECOMMEND_ALGORITHMS: &[&str] = &["knn", "nmf", "svd"];

struct Recommend;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct RecommendConfig {
    /// The Parquet of known ratings (a `reads` asset).
    ratings: String,
    user: String,
    item: String,
    rating: String,
    /// One of [`RECOMMEND_ALGORITHMS`]; the script's default when unset.
    algorithm: Option<String>,
    factors: Option<u64>,
    epochs: Option<u64>,
    seed: Option<u64>,
    top_n: Option<u64>,
    /// The top items for each user (a `produces` asset).
    out: String,
    /// The pairs to predict a rating for (a `reads` asset); every unrated pair when unset.
    pairs: Option<String>,
    /// The predicted ratings (a `produces` asset); not written when unset.
    predictions: Option<String>,
}

impl RecommendConfig {
    fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("recommend: invalid `with:` config: {}", e))
        })
    }

    /// Refuse, at manifest load, what is decidable without reading a file. The script
    /// repeats each rule, so it refuses the same things when run outside arc.
    fn validate(&self) -> Result<()> {
        let refuse = |why: String| Err(Error::ManifestValidation(format!("recommend: {why}")));
        let algorithm = self.algorithm.as_deref().unwrap_or("svd");
        if !RECOMMEND_ALGORITHMS.contains(&algorithm) {
            return refuse(format!(
                "`algorithm: {algorithm}` is not one of {}",
                RECOMMEND_ALGORITHMS.join(", ")
            ));
        }
        for (key, value, used) in [
            ("factors", self.factors, algorithm != "knn"),
            ("epochs", self.epochs, algorithm != "knn"),
            ("top_n", self.top_n, true),
        ] {
            if value.is_some() && !used {
                return refuse(format!("`{key}` is set, but `{algorithm}` does not use it"));
            }
            if value == Some(0) {
                return refuse(format!("`{key}: 0` must be at least 1"));
            }
        }
        if let Some(seed) = self.seed
            && seed > u64::from(u32::MAX)
        {
            return refuse(format!("`seed: {seed}` must be at most {}", u32::MAX));
        }
        if self.pairs.is_some() && self.predictions.is_none() {
            return refuse(
                "`pairs` is set without `predictions`, so its ratings would be written nowhere"
                    .to_string(),
            );
        }
        refuse_column_names(
            "recommend",
            &[
                ("user", Some(&self.user)),
                ("item", Some(&self.item)),
                ("rating", Some(&self.rating)),
            ],
        )?;
        for (key, column) in [("user", &self.user), ("item", &self.item)] {
            // DuckDB reads `Rank` and `rank` as one name.
            if ["rank", "predicted_rating"]
                .iter()
                .any(|w| w.eq_ignore_ascii_case(column))
            {
                return refuse(format!(
                    "`{key}: {column}` has the name of a column the step writes — rename it in \
                     a SQL step first"
                ));
            }
        }
        let reads: Vec<&String> = std::iter::once(&self.ratings).chain(&self.pairs).collect();
        let writes: Vec<&String> = std::iter::once(&self.out)
            .chain(&self.predictions)
            .collect();
        refuse_unsafe_writes("recommend", &reads, &writes)
    }
}

impl Operator for Recommend {
    fn name(&self) -> &'static str {
        "recommend"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = RecommendConfig::parse(with)?;
        cfg.validate()?;
        let mut assets = OpAssets::default();
        for read in std::iter::once(&cfg.ratings).chain(&cfg.pairs) {
            assets.record_reads(read.clone(), crate::asset_kind::AssetKind::File);
        }
        for write in std::iter::once(&cfg.out).chain(&cfg.predictions) {
            assets.record_produces(write.clone(), crate::asset_kind::AssetKind::File);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = RecommendConfig::parse(with)?;
        cfg.validate()?;
        let mut writes = vec![("out", cfg.out.as_str())];
        writes.extend(cfg.predictions.as_deref().map(|p| ("predictions", p)));
        refuse_file_writes_outside("recommend", &writes, ctx.dir)?;
        for (_, path) in writes {
            if let Some(parent) = ctx.dir.join(path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let args = recommend_invocation(&cfg, ctx.dir)?;
        run_process("uv", &args, ctx, OutputMode::Inherit, "recommend")
    }
}

/// The full argv `run` hands `uv`, built as [`forecast_invocation`] builds its own.
fn recommend_invocation(cfg: &RecommendConfig, dir: &Path) -> Result<Vec<String>> {
    let script = materialize_frozen_script("recommend", "1.0.0", RECOMMEND_PY)?;
    let mut extra = Vec::new();
    let mut option = |flag: &str, value: Option<String>| {
        extra.extend(value.map(|value| format!("{flag}={value}")));
    };
    option("--ratings", Some(path_in(dir, &cfg.ratings)));
    option("--user", Some(cfg.user.clone()));
    option("--item", Some(cfg.item.clone()));
    option("--rating", Some(cfg.rating.clone()));
    option("--algorithm", cfg.algorithm.clone());
    option("--factors", cfg.factors.map(|n| n.to_string()));
    option("--epochs", cfg.epochs.map(|n| n.to_string()));
    option("--seed", cfg.seed.map(|n| n.to_string()));
    option("--top-n", cfg.top_n.map(|n| n.to_string()));
    option("--out", Some(path_in(dir, &cfg.out)));
    option("--pairs", cfg.pairs.as_deref().map(|p| path_in(dir, p)));
    option(
        "--predictions",
        cfg.predictions.as_deref().map(|p| path_in(dir, p)),
    );
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}

// ─────────────────────────────────────────────────────────────────────────────
// optimise (model) — solve a linear, mixed-integer or quadratic problem with HiGHS. The
// tables that state the problem and the columns that hold its parts come from `with:`;
// the frozen script writes each variable's value to `out` and the solver's status to
// `summary`. `op: optimise@1` addresses the exact script bytes embedded below.
//
// Why a managed environment: no vetted DuckDB extension solves these problems, and the
// Rust binding to HiGHS takes no quadratic objective.
// ─────────────────────────────────────────────────────────────────────────────

/// The optimise script, pinned into the binary. `@1` == these exact bytes.
const OPTIMISE_PY: &str = include_str!("../operators/optimise/optimise.py");

/// The script cache directory `materialize_frozen_script` builds for this operator.
/// Test-only, for the same reason [`UMAP_PROJECT_CACHE_DIR`] is.
#[cfg(test)]
const OPTIMISE_CACHE_DIR: &str = "arcform-op-optimise-1.0.0";

/// What `optimise@1` may do to an objective, as the script names it.
const OPTIMISE_SENSES: &[&str] = &["maximise", "minimise"];

struct Optimise;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct OptimiseConfig {
    /// The Parquet of variables (a `reads` asset).
    variables: String,
    variable: String,
    /// One of [`OPTIMISE_SENSES`].
    sense: String,
    objective: Option<String>,
    lower: Option<String>,
    upper: Option<String>,
    r#type: Option<String>,
    /// The Parquet of constraints (a `reads` asset), with the four keys after it.
    constraints: Option<String>,
    constraint: Option<String>,
    constraint_lower: Option<String>,
    constraint_upper: Option<String>,
    /// The Parquet of the constraints' coefficients (a `reads` asset).
    coefficients: Option<String>,
    coefficient: Option<String>,
    /// The Parquet of quadratic terms (a `reads` asset).
    quadratic: Option<String>,
    other_variable: Option<String>,
    /// Seconds; the solver runs until it is done when unset.
    time_limit: Option<u64>,
    /// A fraction; HiGHS's default when unset.
    mip_gap: Option<f64>,
    /// Each variable's value (a `produces` asset).
    out: String,
    /// The solver's status and the objective (a `produces` asset).
    summary: String,
}

impl OptimiseConfig {
    fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("optimise: invalid `with:` config: {}", e))
        })
    }

    /// The tables the step reads.
    fn reads(&self) -> Vec<&String> {
        std::iter::once(&self.variables)
            .chain(&self.constraints)
            .chain(&self.coefficients)
            .chain(&self.quadratic)
            .collect()
    }

    /// Refuse, at manifest load, what is decidable without reading a file. The script
    /// repeats each rule, so it refuses the same things when run outside arc.
    fn validate(&self) -> Result<()> {
        let refuse = |why: String| Err(Error::ManifestValidation(format!("optimise: {why}")));
        if !OPTIMISE_SENSES.contains(&self.sense.as_str()) {
            return refuse(format!(
                "`sense: {}` is not one of {}",
                self.sense,
                OPTIMISE_SENSES.join(", ")
            ));
        }
        let limited = self.constraints.is_some();
        let curved = self.quadratic.is_some();
        // (key, set, the table it belongs to, that table set, needed with that table)
        for (key, set, table, held, needed) in [
            (
                "constraint",
                self.constraint.is_some(),
                "constraints",
                limited,
                true,
            ),
            (
                "constraint_lower",
                self.constraint_lower.is_some(),
                "constraints",
                limited,
                false,
            ),
            (
                "constraint_upper",
                self.constraint_upper.is_some(),
                "constraints",
                limited,
                false,
            ),
            (
                "coefficients",
                self.coefficients.is_some(),
                "constraints",
                limited,
                true,
            ),
            (
                "other_variable",
                self.other_variable.is_some(),
                "quadratic",
                curved,
                true,
            ),
            (
                "coefficient",
                self.coefficient.is_some(),
                "constraints` or `quadratic",
                limited || curved,
                true,
            ),
        ] {
            if set && !held {
                return refuse(format!("`{key}` is set without `{table}`"));
            }
            if held && needed && !set {
                return refuse(format!("`{table}` is set without `{key}`"));
            }
        }
        if limited && self.constraint_lower.is_none() && self.constraint_upper.is_none() {
            return refuse(
                "`constraints` is set without `constraint_lower` or `constraint_upper`, so it \
                 would limit nothing"
                    .to_string(),
            );
        }
        let variable = ("variable", Some(self.variable.as_str()));
        let constraint = ("constraint", self.constraint.as_deref());
        let coefficient = ("coefficient", self.coefficient.as_deref());
        // Checked a table at a time: one name may hold different things in two tables.
        refuse_column_names(
            "optimise",
            &[
                variable,
                ("objective", self.objective.as_deref()),
                ("lower", self.lower.as_deref()),
                ("upper", self.upper.as_deref()),
                ("type", self.r#type.as_deref()),
            ],
        )?;
        refuse_column_names(
            "optimise",
            &[
                constraint,
                ("constraint_lower", self.constraint_lower.as_deref()),
                ("constraint_upper", self.constraint_upper.as_deref()),
            ],
        )?;
        if limited {
            refuse_column_names("optimise", &[constraint, variable, coefficient])?;
        }
        if curved {
            let other = ("other_variable", self.other_variable.as_deref());
            refuse_column_names("optimise", &[variable, other, coefficient])?;
        }
        // DuckDB reads `Value` and `value` as one name.
        if self.variable.eq_ignore_ascii_case("value") {
            return refuse(format!(
                "`variable: {}` has the name of a column the step writes — rename it in a SQL \
                 step first",
                self.variable
            ));
        }
        if self.time_limit == Some(0) {
            return refuse("`time_limit: 0` must be at least 1".to_string());
        }
        if let Some(gap) = self.mip_gap
            && !(0.0..1.0).contains(&gap)
        {
            return refuse(format!(
                "`mip_gap: {gap}` must be a fraction from 0 to below 1"
            ));
        }
        refuse_unsafe_writes("optimise", &self.reads(), &[&self.out, &self.summary])
    }
}

impl Operator for Optimise {
    fn name(&self) -> &'static str {
        "optimise"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = OptimiseConfig::parse(with)?;
        cfg.validate()?;
        let mut assets = OpAssets::default();
        for read in cfg.reads() {
            assets.record_reads(read.clone(), crate::asset_kind::AssetKind::File);
        }
        for write in [&cfg.out, &cfg.summary] {
            assets.record_produces(write.clone(), crate::asset_kind::AssetKind::File);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = OptimiseConfig::parse(with)?;
        cfg.validate()?;
        let writes = [("out", cfg.out.as_str()), ("summary", cfg.summary.as_str())];
        refuse_file_writes_outside("optimise", &writes, ctx.dir)?;
        for (_, path) in writes {
            if let Some(parent) = ctx.dir.join(path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let args = optimise_invocation(&cfg, ctx.dir)?;
        run_process("uv", &args, ctx, OutputMode::Inherit, "optimise")
    }
}

/// The full argv `run` hands `uv`, built as [`forecast_invocation`] builds its own.
fn optimise_invocation(cfg: &OptimiseConfig, dir: &Path) -> Result<Vec<String>> {
    let script = materialize_frozen_script("optimise", "1.0.0", OPTIMISE_PY)?;
    let file = |path: &Option<String>| path.as_deref().map(|p| path_in(dir, p));
    let extra: Vec<String> = [
        ("--variables", Some(path_in(dir, &cfg.variables))),
        ("--variable", Some(cfg.variable.clone())),
        ("--sense", Some(cfg.sense.clone())),
        ("--objective", cfg.objective.clone()),
        ("--lower", cfg.lower.clone()),
        ("--upper", cfg.upper.clone()),
        ("--type", cfg.r#type.clone()),
        ("--constraints", file(&cfg.constraints)),
        ("--constraint", cfg.constraint.clone()),
        ("--constraint-lower", cfg.constraint_lower.clone()),
        ("--constraint-upper", cfg.constraint_upper.clone()),
        ("--coefficients", file(&cfg.coefficients)),
        ("--coefficient", cfg.coefficient.clone()),
        ("--quadratic", file(&cfg.quadratic)),
        ("--other-variable", cfg.other_variable.clone()),
        ("--time-limit", cfg.time_limit.map(|n| n.to_string())),
        ("--mip-gap", cfg.mip_gap.map(|n| n.to_string())),
        ("--out", Some(path_in(dir, &cfg.out))),
        ("--summary", Some(path_in(dir, &cfg.summary))),
    ]
    .into_iter()
    .filter_map(|(flag, value)| value.map(|value| format!("{flag}={value}")))
    .collect();
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}

/// `path` joined to the Protocol's folder, as its normal spelling.
fn path_in(dir: &Path, path: &str) -> String {
    dir.join(crate::manifest::normalize_declared_path(path))
        .display()
        .to_string()
}

/// Refuse an empty column name, or one column named under two keys.
fn refuse_column_names(op: &str, columns: &[(&str, Option<&str>)]) -> Result<()> {
    let refuse = |why: String| Err(Error::ManifestValidation(format!("{op}: {why}")));
    let mut seen: Vec<(&str, &str)> = Vec::new();
    for (key, column) in columns {
        let Some(column) = column else { continue };
        if column.is_empty() {
            return refuse(format!("`{key}` is empty"));
        }
        if let Some((other, _)) = seen.iter().find(|(_, c)| c == column) {
            return refuse(format!("`{other}` and `{key}` both name column {column:?}"));
        }
        seen.push((key, column));
    }
    Ok(())
}

/// Refuse, by their names alone, writes that leave the Protocol's folder, overlap one
/// another or are written over something the step reads.
fn refuse_unsafe_writes(op: &str, reads: &[&String], writes: &[&String]) -> Result<()> {
    let written: Vec<String> = writes.iter().map(|w| w.to_string()).collect();
    crate::manifest::validate_relative_output_paths(&written, &format!("{op}: with"))?;
    for read in reads {
        let read_at = crate::manifest::normalize_declared_path(read);
        for write in &written {
            if crate::manifest::normalized_paths_overlap(
                &read_at,
                &crate::manifest::normalize_declared_path(write),
            ) {
                return Err(Error::ManifestValidation(format!(
                    "{op}: {write:?} is written over {read:?}, which the step reads"
                )));
            }
        }
    }
    Ok(())
}

/// Refuse a file (as `(key, path)`) that resolves outside the Protocol's folder on
/// disk, before anything is created: a symbolic link inside the folder could carry a
/// write out of it, which [`refuse_unsafe_writes`] cannot see. A dangling link at the
/// path itself is allowed, since each script renames its file over the link.
fn refuse_file_writes_outside(op: &str, files: &[(&str, &str)], dir: &Path) -> Result<()> {
    for (key, path) in files {
        let at = dir.join(crate::manifest::normalize_declared_path(path));
        if !crate::protocol_files::resolves_inside_for_replace(dir, &at)? {
            return Err(write_resolves_outside(op, key, path));
        }
    }
    Ok(())
}

fn write_resolves_outside(op: &str, key: &str, path: &str) -> Error {
    Error::ManifestValidation(format!(
        "{op}: `{key}: {path}` resolves outside the Protocol's folder through a symbolic \
         link, and the step writes only inside it"
    ))
}

// ─────────────────────────────────────────────────────────────────────────────
// dlt (ingress) — page one resource of a REST API through dlt's `rest_api` source
// and write its records as sorted JSON Lines.
//
// It serves any REST API, not one. Everything
// particular to one API (base URL, headers, paginator, endpoint, query parameters, data
// selector) is the step's `source`, which is dlt's own `rest_api` configuration
// passed through as JSON; arc names none of it. The frozen `rest_fetch.py` adds what
// a reproducible file needs and dlt does not give: refusals of anything that carries
// state, secrets or hidden reshaping; canonical, byte-sorted output; an atomic
// write; the `expect_total` guard against a short fetch; and pacing.
//
// arc refuses at load what serde and structural checks decide (an unknown key, a `source`
// that is not a mapping or has no `client.base_url`, literal credential headers, a negative
// or non-finite `page_delay_seconds`, a negative `tolerance`); the script refuses the rest,
// before any request.
//
// Ingress, so `reads: []` and `produces: [out]`.
// ─────────────────────────────────────────────────────────────────────────────

/// The dlt fetch script, pinned into the binary. `@1` == these exact bytes.
const DLT_PY: &str = include_str!("../operators/dlt/rest_fetch.py");

/// The script's file name in its cache directory: never `dlt.py`, which would shadow
/// the `dlt` package (see [`materialize_frozen_script_as`]).
const DLT_SCRIPT_FILE: &str = "rest_fetch.py";

/// The script cache directory `materialize_frozen_script_as` builds for this
/// operator. Test-only, for the same reason [`UMAP_PROJECT_CACHE_DIR`] is.
#[cfg(test)]
const DLT_CACHE_DIR: &str = "arcform-op-dlt-1.0.0";

struct Dlt;

/// Where the first response reports the record count, and how many short of it a
/// fetch may come before it is refused as a paging failure.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct ExpectTotal {
    path: String,
    #[serde(default)]
    tolerance: u64,
}

#[derive(Deserialize, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
#[serde(rename_all = "snake_case")]
enum DltApiKeyLocation {
    #[default]
    Header,
    Query,
}

impl DltApiKeyLocation {
    fn as_str(self) -> &'static str {
        match self {
            DltApiKeyLocation::Header => "header",
            DltApiKeyLocation::Query => "query",
        }
    }
}

/// Typed authentication configuration for `dlt@1`, referencing environment-variable names
/// only. Resolved values are written to a mode-0600 file inside an `AnswerDir` and passed
/// to `rest_fetch.py` via `--auth-file` (never in argv).
#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug, Clone, PartialEq, Eq))]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum DltAuth {
    Bearer {
        token_env: String,
    },
    ApiKey {
        api_key_env: String,
        name: String,
        #[serde(default)]
        location: DltApiKeyLocation,
    },
    HttpBasic {
        username_env: String,
        password_env: String,
    },
    Oauth2ClientCredentials {
        access_token_url: String,
        client_id_env: String,
        client_secret_env: String,
        #[serde(default)]
        scope: Option<String>,
    },
}

impl DltAuth {
    fn check_env(field: &str, var: &str) -> Result<()> {
        if !crate::secrets::is_env_var_name(var) {
            return Err(Error::ManifestValidation(format!(
                "dlt: `auth.{field}` must reference an environment-variable name matching \
                 [A-Za-z_][A-Za-z0-9_]*"
            )));
        }
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        match self {
            DltAuth::Bearer { token_env } => Self::check_env("token_env", token_env),
            DltAuth::ApiKey {
                api_key_env, name, ..
            } => {
                Self::check_env("api_key_env", api_key_env)?;
                if name.trim().is_empty() {
                    return Err(Error::ManifestValidation(
                        "dlt: `auth.name` must be non-empty".to_string(),
                    ));
                }
                Ok(())
            }
            DltAuth::HttpBasic {
                username_env,
                password_env,
            } => {
                Self::check_env("username_env", username_env)?;
                Self::check_env("password_env", password_env)
            }
            DltAuth::Oauth2ClientCredentials {
                access_token_url,
                client_id_env,
                client_secret_env,
                scope,
            } => {
                let parsed = url::Url::parse(access_token_url).map_err(|_| {
                    Error::ManifestValidation(
                        "dlt: `auth.access_token_url` must be a valid http/https URL".to_string(),
                    )
                })?;
                if !matches!(parsed.scheme(), "http" | "https")
                    || !parsed.username().is_empty()
                    || parsed.password().is_some()
                {
                    return Err(Error::ManifestValidation(
                        "dlt: `auth.access_token_url` must be an http/https URL without embedded credentials"
                            .to_string(),
                    ));
                }
                Self::check_env("client_id_env", client_id_env)?;
                Self::check_env("client_secret_env", client_secret_env)?;
                if let Some(s) = scope
                    && s.trim().is_empty()
                {
                    return Err(Error::ManifestValidation(
                        "dlt: `auth.scope` must be non-empty when set".to_string(),
                    ));
                }
                Ok(())
            }
        }
    }

    fn requirements(&self) -> Vec<crate::secrets::SecretRequirement> {
        match self {
            DltAuth::Bearer { token_env } => vec![crate::secrets::SecretRequirement {
                env_var: token_env.clone(),
                slot: "token".to_string(),
                group_kind: Some("bearer".to_string()),
                required: true,
                sensitive: true,
            }],
            DltAuth::ApiKey { api_key_env, .. } => vec![crate::secrets::SecretRequirement {
                env_var: api_key_env.clone(),
                slot: "api_key".to_string(),
                group_kind: Some("api_key".to_string()),
                required: true,
                sensitive: true,
            }],
            DltAuth::HttpBasic {
                username_env,
                password_env,
            } => vec![
                crate::secrets::SecretRequirement {
                    env_var: username_env.clone(),
                    slot: "username".to_string(),
                    group_kind: Some("http_basic".to_string()),
                    required: true,
                    sensitive: false,
                },
                crate::secrets::SecretRequirement {
                    env_var: password_env.clone(),
                    slot: "password".to_string(),
                    group_kind: Some("http_basic".to_string()),
                    required: true,
                    sensitive: true,
                },
            ],
            DltAuth::Oauth2ClientCredentials {
                client_id_env,
                client_secret_env,
                ..
            } => vec![
                crate::secrets::SecretRequirement {
                    env_var: client_id_env.clone(),
                    slot: "client_id".to_string(),
                    group_kind: Some("oauth2_client_credentials".to_string()),
                    required: true,
                    sensitive: false,
                },
                crate::secrets::SecretRequirement {
                    env_var: client_secret_env.clone(),
                    slot: "client_secret".to_string(),
                    group_kind: Some("oauth2_client_credentials".to_string()),
                    required: true,
                    sensitive: true,
                },
            ],
        }
    }

    fn resolved_json(&self, ctx: &OpContext) -> Result<Vec<u8>> {
        let payload = match self {
            DltAuth::Bearer { token_env } => serde_json::json!({
                "type": "bearer",
                "token": ctx.secret(token_env)?,
            }),
            DltAuth::ApiKey {
                api_key_env,
                name,
                location,
            } => serde_json::json!({
                "type": "api_key",
                "api_key": ctx.secret(api_key_env)?,
                "name": name,
                "location": location.as_str(),
            }),
            DltAuth::HttpBasic {
                username_env,
                password_env,
            } => serde_json::json!({
                "type": "http_basic",
                "username": ctx.secret(username_env)?,
                "password": ctx.secret(password_env)?,
            }),
            DltAuth::Oauth2ClientCredentials {
                access_token_url,
                client_id_env,
                client_secret_env,
                scope,
            } => {
                let mut obj = serde_json::json!({
                    "type": "oauth2_client_credentials",
                    "access_token_url": access_token_url,
                    "client_id": ctx.secret(client_id_env)?,
                    "client_secret": ctx.secret(client_secret_env)?,
                });
                if let Some(scope) = scope {
                    obj["scope"] = serde_json::json!(scope);
                }
                obj
            }
        };
        serde_json::to_vec(&payload).map_err(|e| Error::StepExecution {
            step: "dlt".to_string(),
            source: std::io::Error::other(format!("dlt: serialize auth file: {e}")),
        })
    }
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct DltConfig {
    /// dlt's `rest_api` configuration, passed to the script as JSON.
    source: serde_yaml::Mapping,
    /// Optional secret-backed authentication block passed via `--auth-file`.
    #[serde(default)]
    auth: Option<DltAuth>,
    #[serde(default)]
    expect_total: Option<ExpectTotal>,
    /// Seconds to pause between requests. Omitted from the argv when unset.
    #[serde(default)]
    page_delay_seconds: Option<f64>,
    /// The JSON Lines file (the `produces` asset).
    out: String,
}

impl DltConfig {
    fn parse(with: &Value) -> Result<Self> {
        // Two refusals said by key, which serde's own messages do not name.
        if let Some(source) = with.get("source")
            && !source.is_mapping()
        {
            let found = match source {
                Value::Null => "nothing",
                Value::Bool(_) => "a boolean",
                Value::Number(_) => "a number",
                Value::String(_) => "a string",
                Value::Sequence(_) => "a list",
                Value::Mapping(_) => "a mapping",
                Value::Tagged(_) => "a tagged value",
            };
            return Err(Error::ManifestValidation(format!(
                "dlt: `source` must be a mapping, dlt's `rest_api` configuration; found {}",
                found
            )));
        }
        if let Some(t) = with
            .get("expect_total")
            .and_then(|e| e.get("tolerance"))
            .and_then(Value::as_i64)
            && t < 0
        {
            return Err(Error::ManifestValidation(format!(
                "dlt: `expect_total.tolerance: {}` must be 0 or more",
                t
            )));
        }
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("dlt: invalid `with:` config: {}", e))
        })?;
        if let Some(d) = cfg.page_delay_seconds
            && !(d.is_finite() && d >= 0.0)
        {
            return Err(Error::ManifestValidation(format!(
                "dlt: `page_delay_seconds: {}` must be a finite number, 0 or more",
                d
            )));
        }
        if let Some(ref auth) = cfg.auth {
            auth.validate()?;
        }
        Self::refuse_literal_credential_headers(&Value::Mapping(cfg.source.clone()), "source")?;
        Ok(cfg)
    }

    /// Refuse literal `Authorization` or `Cookie` headers anywhere under `headers:` inside
    /// `source:` (such as `source.client.headers`, `source.resource_defaults.endpoint.headers`,
    /// or `source.resources[*].endpoint.headers`) so secret headers never enter `--source-json`.
    fn refuse_literal_credential_headers(value: &Value, at: &str) -> Result<()> {
        match value {
            Value::Mapping(map) => {
                for (k, v) in map {
                    let Some(key) = k.as_str() else { continue };
                    let here = format!("{at}.{key}");
                    if key == "headers"
                        && let Some(headers) = v.as_mapping()
                    {
                        for (hk, _) in headers {
                            if let Some(hdr) = hk.as_str()
                                && (hdr.eq_ignore_ascii_case("authorization")
                                    || hdr.eq_ignore_ascii_case("cookie"))
                            {
                                return Err(Error::ManifestValidation(format!(
                                    "dlt: literal `{hdr}` header in `{here}` is refused; \
                                     declare credentials under `with.auth:` referencing environment variables instead"
                                )));
                            }
                        }
                        continue;
                    }
                    if matches!(key, "params" | "json" | "data") {
                        continue;
                    }
                    Self::refuse_literal_credential_headers(v, &here)?;
                }
            }
            Value::Sequence(items) => {
                for (i, item) in items.iter().enumerate() {
                    Self::refuse_literal_credential_headers(item, &format!("{at}[{i}]"))?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Refuse a `source` mapping without a non-empty string `client.base_url`,
    /// matching `rest_fetch.py`'s pre-request guard so invalid drafts are caught
    /// at manifest load and during `check_operator_with`.
    fn validate_source(&self) -> Result<()> {
        let base_url = self
            .source
            .get(Value::String("client".to_string()))
            .and_then(Value::as_mapping)
            .and_then(|c| c.get(Value::String("base_url".to_string())))
            .and_then(Value::as_str);
        if base_url.is_none_or(|u| u.trim().is_empty()) {
            return Err(Error::ManifestValidation(
                "dlt: source has no client.base_url".to_string(),
            ));
        }
        Ok(())
    }

    /// `source` as the JSON the script reads. A value JSON would alter on the way is
    /// refused, naming its dotted path: a non-finite number (`.inf`, `.nan`), which
    /// serde_json writes as null; a YAML tagged value (`!foo bar`), which it writes as
    /// `{"!foo": "bar"}`; and a key that is not a string (`200:`, `true:`, `~:`), which
    /// it writes as a string or refuses. A key meant as text is quoted (`"200":`).
    fn source_json(&self) -> Result<String> {
        fn walk(value: &Value, at: &str) -> Result<()> {
            let refuse = |what: String| {
                Err(Error::ManifestValidation(format!(
                    "dlt: {at} {what}, which JSON cannot carry unchanged"
                )))
            };
            match value {
                Value::Number(n) if n.as_f64().is_some_and(|f| !f.is_finite()) => {
                    refuse(format!("is {}", n))
                }
                Value::Tagged(t) => refuse(format!("is a tagged value ({})", t.tag)),
                Value::Sequence(items) => items
                    .iter()
                    .enumerate()
                    .try_for_each(|(i, v)| walk(v, &format!("{at}[{i}]"))),
                Value::Mapping(map) => map.iter().try_for_each(|(k, v)| match k {
                    Value::String(k) => walk(v, &format!("{at}.{k}")),
                    other => refuse(format!(
                        "has the key {}, which is not a string; quote it",
                        serde_yaml::to_string(other).unwrap_or_default().trim_end()
                    )),
                }),
                _ => Ok(()),
            }
        }
        let source = Value::Mapping(self.source.clone());
        walk(&source, "source")?;
        serde_json::to_string(&source).map_err(|e| {
            Error::ManifestValidation(format!("dlt: source cannot be written as JSON: {}", e))
        })
    }
}

impl Operator for Dlt {
    fn name(&self) -> &'static str {
        "dlt"
    }

    fn ingress(&self) -> bool {
        true
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = DltConfig::parse(with)?;
        cfg.validate_source()?;
        cfg.source_json()?;
        let mut assets = OpAssets::default();
        assets.record_produces(cfg.out.clone(), crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn required_secrets(&self, with: &Value) -> Result<Vec<crate::secrets::SecretRequirement>> {
        let cfg = DltConfig::parse(with)?;
        Ok(cfg
            .auth
            .as_ref()
            .map(DltAuth::requirements)
            .unwrap_or_default())
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = DltConfig::parse(with)?;
        cfg.validate_source()?;
        let (_answer_dir, auth_file) = if let Some(ref auth) = cfg.auth {
            let bytes = auth.resolved_json(ctx)?;
            let dir = crate::engine::AnswerDir::new().ok_or_else(|| Error::StepExecution {
                step: "dlt".to_string(),
                source: std::io::Error::other("dlt: could not create private temporary directory"),
            })?;
            let path = dir
                .write_private_file("auth.json", &bytes)
                .map_err(|source| Error::StepExecution {
                    step: "dlt".to_string(),
                    source,
                })?;
            (Some(dir), Some(path))
        } else {
            (None, None)
        };
        // Built before `out`'s parent, so a refused source creates nothing.
        let args = dlt_invocation(&cfg, ctx.dir, auth_file.as_deref())?;
        let out = ctx.dir.join(&cfg.out);
        if let Some(parent) = out.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        run_process("uv", &args, ctx, OutputMode::Capture, "dlt")
    }
}

/// The full argv `run` hands `uv`: materialise the frozen script and build its
/// arguments. The source as one JSON argument, then the output, then each option the
/// step sets. `expect_total` passes its tolerance whenever it is set, the default 0
/// included. Resolved credentials never enter argv; when `auth_file` is `Some`, only
/// its mode-0600 path is passed via `--auth-file`.
fn dlt_invocation(cfg: &DltConfig, dir: &Path, auth_file: Option<&Path>) -> Result<Vec<String>> {
    let source = cfg.source_json()?;
    let script = materialize_frozen_script_as("dlt", "1.0.0", DLT_SCRIPT_FILE, DLT_PY)?;
    let mut extra = vec![
        "--source-json".to_string(),
        source,
        "--out".to_string(),
        dir.join(&cfg.out).display().to_string(),
    ];
    if let Some(expect) = &cfg.expect_total {
        extra.push("--expect-total-path".to_string());
        extra.push(expect.path.clone());
        extra.push("--expect-total-tolerance".to_string());
        extra.push(expect.tolerance.to_string());
    }
    if let Some(d) = cfg.page_delay_seconds {
        extra.push("--page-delay-seconds".to_string());
        extra.push(d.to_string());
    }
    if let Some(auth_path) = auth_file {
        extra.push("--auth-file".to_string());
        extra.push(auth_path.display().to_string());
    }
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}

// ─────────────────────────────────────────────────────────────────────────────
// frictionless_validate (gate) — puts a Data Package descriptor through the
// Frictionless reference implementation in Python, rather than arc's own
// reading of it.
//
// THE TIER: DuckDB extension first, then Rust, and a managed Python environment
// (`uv`) only when the tiers above cannot carry the work. Frictionless's
// reference implementation is a Python library; reimplementing its validation
// in Rust or DuckDB would validate against arc's reading rather than the
// standard's own implementation.
//
// The script is named `frictionless_validate.py` (never `frictionless.py`,
// which would shadow `import frictionless` because `uv run --script` puts the
// script's directory first on `sys.path`). It runs with `OutputMode::Capture`
// so its refusal notes and version-mismatch errors land in `StepFailed.stderr`
// on failure and accounted refusals are printed once the step succeeds.
// ─────────────────────────────────────────────────────────────────────────────

/// The validation script, pinned into the binary. `@1` == these exact bytes.
const FRICTIONLESS_VALIDATE_PY: &str =
    include_str!("../operators/frictionless_validate/frictionless_validate.py");

/// The script cache directory `materialize_frozen_script` builds for this
/// operator. Test-only, for the same reason [`UMAP_PROJECT_CACHE_DIR`] is.
#[cfg(test)]
const FRICTIONLESS_VALIDATE_CACHE_DIR: &str = "arcform-op-frictionless_validate-1.0.0";

struct FrictionlessValidate;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct FrictionlessValidateConfig {
    /// Data Package descriptor JSON file to validate (a `reads` asset).
    descriptor: String,
    /// Optional JSON file listing version-pinned expected rejections (a `reads`
    /// asset when set).
    #[serde(default)]
    rejections: Option<String>,
}

impl FrictionlessValidateConfig {
    fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!(
                "frictionless_validate: invalid `with:` config: {}",
                e
            ))
        })?;
        if cfg.descriptor.trim().is_empty() {
            return Err(Error::ManifestValidation(
                "frictionless_validate: `descriptor` must be a non-empty path".to_string(),
            ));
        }
        if let Some(rejections) = &cfg.rejections
            && rejections.trim().is_empty()
        {
            return Err(Error::ManifestValidation(
                "frictionless_validate: `rejections` must be a non-empty path when set".to_string(),
            ));
        }
        Ok(cfg)
    }
}

impl Operator for FrictionlessValidate {
    fn name(&self) -> &'static str {
        "frictionless_validate"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = FrictionlessValidateConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.descriptor.clone(), crate::asset_kind::AssetKind::File);
        if let Some(rejections) = &cfg.rejections {
            assets.record_reads(rejections.clone(), crate::asset_kind::AssetKind::File);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = FrictionlessValidateConfig::parse(with)?;
        let args = frictionless_validate_invocation(&cfg, ctx.dir)?;
        run_process(
            "uv",
            &args,
            ctx,
            OutputMode::Capture,
            "frictionless_validate",
        )
    }
}

/// The full argv `run` hands `uv`: materialise the frozen script and pass
/// `--descriptor` plus `--rejections` when configured.
fn frictionless_validate_invocation(
    cfg: &FrictionlessValidateConfig,
    dir: &Path,
) -> Result<Vec<String>> {
    let script =
        materialize_frozen_script("frictionless_validate", "1.0.0", FRICTIONLESS_VALIDATE_PY)?;
    let mut extra = vec![
        "--descriptor".to_string(),
        dir.join(&cfg.descriptor).display().to_string(),
    ];
    if let Some(rejections) = &cfg.rejections {
        extra.push("--rejections".to_string());
        extra.push(dir.join(rejections).display().to_string());
    }
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}

// ─────────────────────────────────────────────────────────────────────────────
// umap_project (transform) — reduce numeric columns that ALREADY EXIST to the two
// coordinates a map is drawn from. Reads one Parquet, builds a feature matrix from
// the named columns, reduces it to two dimensions with UMAP, and writes a Parquet
// carrying every input column plus `projection_x`, `projection_y` and
// `projection_fit_id` — the last a fingerprint of the exact numbers and knobs one fit
// consumed, broadcast to every row, so two files can be compared for "same fit" before
// their positions are compared row for row. See operators/umap_project/README.md,
// "Telling a refit from an append."
//
// `fit:` IS WHAT MAKES THE MAP HOLD STILL, and it is the one field here that names an
// asset on BOTH sides of the step. Omit it and every run refits the whole input, so
// appending one row moves every point and `projection_fit_id` changes to say so. Set
// it and the first run writes the fitted projection to that path while every later
// run reads it back: rows the fit already holds keep their exact coordinates, and
// appended rows are placed into that layout with `UMAP.transform` instead of starting
// a new one.
//
// SO THE STEP BOTH `produces` THE FIT AND `reads` IT, and that declaration is what
// earns the caching rather than decorating it. The asset graph carries the shape
// already: `AssetGraph::validate_order` treats a name a step reads and produces as a
// self-contained operation rather than an ordering violation, `downstream_steps` will
// not drag a step downstream of itself, and `produced_artifact_hash` sorts and dedups
// the names so the fit is hashed once. What the declaration buys is that the fit's
// BYTES are part of what the step is answerable for: delete or corrupt it and the
// artifact hash moves, which marks the step stale and refits; leave it alone with the
// input unchanged and the step is hash-clean and skips without spawning `uv` at all.
// Undeclared, the fit would be a file arc could not see, and a deleted one would look
// exactly like a fresh run.
//
// A FIT THAT NO LONGER MATCHES THE INPUT IS REFUSED, naming the mismatch, rather than
// placing rows into a layout built for different columns. That covers a manifest edit
// too: `neighbors:`, `min_dist:` and `metric:` are part of what a fit IS, so moving
// one marks the step stale, the run finds a fit built under the old value, and it
// stops. Refitting under new knobs means deleting the fit — an analyst's decision,
// and not one a re-run gets to make on their behalf by moving every point.
//
// NO TEXT COLUMN AND NO MODEL, and that is the whole shape of it. `columns:` names
// columns that are already numbers — a numeric scalar contributes one feature, a
// list/array of numerics contributes one per element — so `[longitude, latitude]`
// maps a table of places and `[embedding]` maps whatever wrote a vector column,
// without this operator knowing which produced it. A step that insisted on embedding
// text first could serve neither case alone.
//
// THE TIER, stated here because reaching past one requires naming what above cannot
// do the job. arcform builds a capability as a DuckDB extension first, then in
// Rust/C, and reaches a managed environment (`uv`) only when the tiers above cannot
// carry the work. This is the third tier and the reason is UMAP: `umap-learn` is the
// reference implementation, there is no DuckDB extension for it and no Rust one in
// this stack, and a reimplementation would emit different coordinates from every
// published UMAP map anyone might compare this one against. The capability is absent
// above, not merely inconvenient.
//
// Same uv-run substrate + frozen-script contract as the other Python operators:
// `op@1` addresses these exact script bytes, so the seed and the projection
// parameters cannot drift under a manifest.
//
// OutputMode::Capture, not Inherit: the script reports a fixable condition (no such
// column, a column that is not a number, a column-name collision) as one line on
// stderr, and Capture is what carries that line into the run's error. The cost is
// that a long projection prints nothing until it finishes.
// ─────────────────────────────────────────────────────────────────────────────

/// The projection script, pinned into the binary. `@1` == these exact bytes.
const UMAP_PROJECT_PY: &str = include_str!("../operators/umap_project/umap_project.py");

/// The script cache directory `materialize_frozen_script` builds for this operator,
/// under the system temp directory. Test-only, because production never spells the
/// path — it passes the name and version and lets the helper build it. A test traps
/// that path to drive the cache's two failure paths, and if the helper ever spells it
/// differently the trap stops biting, materialising succeeds, and the test goes RED on
/// its own `expect_err`. It cannot drift quietly.
#[cfg(test)]
const UMAP_PROJECT_CACHE_DIR: &str = "arcform-op-umap_project-1.2.0";

/// The metrics a manifest may ask for, and the single place they are written down:
/// [`with_schema`] emits this array as the field's `enum`, so an authoring form and
/// the load-time refusal below cannot disagree about what is accepted.
///
/// umap-learn accepts many more. These two are the ones the suite drives, and they
/// are the two readings that matter: `euclidean` for an arbitrary feature matrix
/// (umap-learn's own default), `cosine` for L2-normalised vectors, which is what an
/// embedding is. A name outside the set is refused at manifest load rather than by an
/// exception from inside UMAP an hour into a run.
const UMAP_METRICS: [&str; 2] = ["euclidean", "cosine"];

struct UmapProject;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct UmapProjectConfig {
    /// Parquet holding the columns to project (a `reads` asset). Resolved against
    /// ctx.dir.
    input: String,
    /// The numeric columns to reduce. Whether a named column exists, and whether its
    /// type is one that can be placed on a map, is the script's refusal rather than a
    /// load-time one — the manifest cannot know the schema.
    columns: Vec<String>,
    /// Parquet to write: every input column, plus `projection_x` and `projection_y`
    /// as DOUBLE and `projection_fit_id` as VARCHAR (the `produces` asset). Resolved
    /// against ctx.dir.
    out: String,
    /// Where the fitted projection is kept between runs — declared as an asset this
    /// step BOTH reads and produces, which is what lets a second run find it instead
    /// of refitting. Written by the first run, read by every later one. OMITTED when
    /// unset, in which case the operator persists nothing and every run refits the
    /// whole input, which is the behaviour every Protocol had before this field
    /// existed. Resolved against ctx.dir.
    #[serde(default)]
    fit: Option<String>,
    /// UMAP's `n_neighbors` — how much of the input each point is placed against.
    /// Low reads local structure, high reads global. OMITTED from the argv when
    /// unset, so the script's own default stands.
    #[serde(default)]
    neighbors: Option<u64>,
    /// UMAP's `min_dist` — how tightly points may pack. Omitted from the argv when
    /// unset. Must be in `[0, 1)`: at or above the default spread of 1.0 the layout
    /// has no room to separate anything.
    #[serde(default)]
    min_dist: Option<f64>,
    /// How distance between two rows is measured. Omitted from the argv when unset.
    /// One of [`UMAP_METRICS`].
    #[serde(default)]
    metric: Option<String>,
}

impl UmapProjectConfig {
    fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("umap_project: invalid `with:` config: {}", e))
        })
    }

    /// Refuse, at manifest load rather than an hour into a run, everything about this
    /// config that is decidable without reading the input's schema. Both UMAP bounds
    /// are UMAP's, not this operator's invention: a neighbourhood of fewer than two
    /// points has no neighbourhood, and `min_dist` is a fraction of the layout's
    /// spread.
    fn validate(&self) -> Result<()> {
        if self.columns.is_empty() {
            return Err(Error::ManifestValidation(
                "umap_project: `columns:` is empty — there is nothing to project. Name \
                 the numeric columns the map is drawn from."
                    .to_string(),
            ));
        }
        for (at, column) in self.columns.iter().enumerate() {
            if self.columns[..at].contains(column) {
                return Err(Error::ManifestValidation(format!(
                    "umap_project: `columns:` names {:?} more than once — each column \
                     contributes its features once",
                    column
                )));
            }
        }
        if let Some(n) = self.neighbors
            && n < 2
        {
            return Err(Error::ManifestValidation(format!(
                "umap_project: `neighbors: {}` is below 2 — a point placed against \
                 fewer than two neighbours has no neighbourhood to be placed in",
                n
            )));
        }
        if let Some(d) = self.min_dist
            && !(0.0..1.0).contains(&d)
        {
            return Err(Error::ManifestValidation(format!(
                "umap_project: `min_dist: {}` is outside [0, 1) — it is a fraction of \
                 the layout's spread, so at 1.0 and above nothing can separate",
                d
            )));
        }
        if let Some(m) = &self.metric
            && !UMAP_METRICS.contains(&m.as_str())
        {
            return Err(Error::ManifestValidation(format!(
                "umap_project: `metric: {}` is not one this operator will pass to UMAP \
                 — it accepts {}",
                m,
                UMAP_METRICS.join(" or ")
            )));
        }
        Ok(())
    }

    /// Refuse a `neighbors:` above one below the input's row count, when the step
    /// runs and before anything is written.
    ///
    /// Not part of [`Self::validate`], because the manifest cannot know the row count:
    /// an earlier step may write the input. So the input is counted here, after every
    /// step before this one has run, and the refusal comes ahead of
    /// [`umap_project_invocation`], which creates the output's directory and the
    /// fit's. Above the bound the script would clamp the value and draw the same map
    /// as the bound itself, exiting 0; refusing is what makes the value mean what it
    /// says. The script keeps its clamp as a second guard, for an unset value on a
    /// small table and for a run of the script outside arc.
    ///
    /// Only a value the manifest SET is counted against: an unset one takes the
    /// script's 15 or the bound, whichever is smaller, which is the rule the schema
    /// states. And an input that cannot be read is not refused here — the script
    /// reads it next and fails naming it.
    ///
    /// `ManifestValidation`, so the runner halts on it without a retry and `arc run`
    /// exits 1, as it does for a `neighbors:` below 2.
    fn refuse_neighbors_past_the_input(&self, dir: &Path) -> Result<()> {
        let Some(asked) = self.neighbors else {
            return Ok(());
        };
        let rule = with_schema("umap_project")
            .map(|schema| schema["properties"]["neighbors"]["x-at-most"].clone())
            .unwrap_or_default();
        let with = serde_json::json!({ "input": self.input });
        let Some(bound) = bound::work_out(&rule, &with, dir) else {
            return Ok(());
        };
        let Some(at_most) = bound.at_most else {
            return Ok(());
        };
        if asked > at_most {
            return Err(Error::ManifestValidation(bound::past_bound_sentence(
                "umap_project",
                "neighbors",
                asked,
                &bound,
            )));
        }
        Ok(())
    }
}

/// Build umap_project.py's argv tail (everything after the script path). One
/// `--column` per projected column, in the order the manifest listed them, then the
/// three optional knobs — emitted ONLY when the manifest set them, so the frozen
/// script's own defaults stay the single place they are written down. Factored out so
/// that rule — and the arg order — is unit-testable without spawning `uv`.
fn umap_project_args(
    input: &str,
    columns: &[String],
    out: &str,
    fit: Option<&str>,
    neighbors: Option<u64>,
    min_dist: Option<f64>,
    metric: Option<&str>,
) -> Vec<String> {
    let mut a = vec!["--input".to_string(), input.to_string()];
    for column in columns {
        a.push("--column".to_string());
        a.push(column.clone());
    }
    a.push("--out".to_string());
    a.push(out.to_string());
    if let Some(f) = fit {
        a.push("--fit".to_string());
        a.push(f.to_string());
    }
    if let Some(n) = neighbors {
        a.push("--neighbors".to_string());
        a.push(n.to_string());
    }
    if let Some(d) = min_dist {
        a.push("--min-dist".to_string());
        a.push(d.to_string());
    }
    if let Some(m) = metric {
        a.push("--metric".to_string());
        a.push(m.to_string());
    }
    a
}

impl Operator for UmapProject {
    fn name(&self) -> &'static str {
        "umap_project"
    }

    // 1.2.0, not 1.1.0: the operator gained `fit:`, which is a new asset edge and a
    // new flag on the frozen script, and `op@<version>` addressing exact bytes means a
    // behaviour change is a version bump and a rebuild, never a silent edit (see
    // `materialize_frozen_script`). Additive and backward compatible — a manifest
    // that sets no `fit:` gets exactly the argv, the assets and the map it got at
    // 1.1.0 — so a minor bump; `@1` in a manifest still resolves it. 1.1.0 was the
    // bump for `projection_fit_id`, the output column that says WHICH fit a file was
    // drawn from; this one is the fit itself.
    fn version(&self) -> semver::Version {
        semver::Version::new(1, 2, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = UmapProjectConfig::parse(with)?;
        cfg.validate()?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input.clone(), crate::asset_kind::AssetKind::File);
        assets.record_produces(cfg.out.clone(), crate::asset_kind::AssetKind::File);
        // The fit is declared on BOTH sides, and the two sides do NOT split the work
        // evenly — this comment used to say each carried half of it, and deleting one
        // line at a time is how that was found to be wrong. EITHER side alone puts the
        // fit's bytes into the step's artifact hash, because `produced_artifact_hash`
        // folds in what a step produces AND the reads that nothing in the manifest
        // produces; drop `record_produces` here and the staleness behaviour is
        // unchanged. What each side actually buys:
        //
        // `reads` is the lineage — this is a file the step CONSUMES, and it is the
        // side that would order this step after another if a Protocol ever had one
        // step write a fit that a second places rows into.
        //
        // `produces` is answerability. It is what `missing_declared_produces` reads,
        // so a run that "succeeds" without leaving a fit on disk says so by name
        // instead of exiting 0 in silence — the shape of an operator that took the
        // field and ignored it. Read-only, that run is indistinguishable from one
        // whose fit was simply an input it did not have to make.
        //
        // See this module's `fit:` paragraph for why the graph carries one name on
        // both sides without contradiction.
        if let Some(fit) = &cfg.fit {
            assets.record_reads(fit.clone(), crate::asset_kind::AssetKind::File);
            assets.record_produces(fit.clone(), crate::asset_kind::AssetKind::File);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = UmapProjectConfig::parse(with)?;
        cfg.validate()?;
        cfg.refuse_neighbors_past_the_input(ctx.dir)?;
        let args = umap_project_invocation(&cfg, ctx.dir)?;
        run_process("uv", &args, ctx, OutputMode::Capture, "umap_project")
    }
}

/// Everything that has to be decided BEFORE `uv` is spawned: materialise the frozen
/// script and build the full argv.
///
/// Split out of [`Operator::run`] rather than left inline, and the reason is that the
/// projection needs a `uv` on PATH while the decision to attempt it does not. Inline,
/// every one of these lines was reachable only through a test that runs Python — so on
/// a machine without `uv`, nothing checked that the script materialised at all, that
/// `op@1` addressed the embedded bytes, or that an out-of-range knob stopped the step. As a function it is driven directly, argv and
/// all, by a test that spawns nothing.
fn umap_project_invocation(cfg: &UmapProjectConfig, dir: &Path) -> Result<Vec<String>> {
    let input = dir.join(&cfg.input);
    let out = dir.join(&cfg.out);
    if let Some(parent) = out.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // The fit gets the same treatment as the output, and for the same reason: the
    // script is asked to WRITE this path on a first run, so a `fit:` under a `build/`
    // that no step has created yet must not fail on the directory rather than on
    // anything about the projection. `None` when the manifest set no `fit:`, which is
    // the whole of what "this operator persists nothing" now means.
    let fit = cfg.fit.as_ref().map(|f| dir.join(f));
    if let Some(parent) = fit.as_ref().and_then(|f| f.parent()) {
        let _ = std::fs::create_dir_all(parent);
    }

    let script = materialize_frozen_script("umap_project", "1.2.0", UMAP_PROJECT_PY)?;
    let extra = umap_project_args(
        &input.display().to_string(),
        &cfg.columns,
        &out.display().to_string(),
        fit.as_ref().map(|f| f.display().to_string()).as_deref(),
        cfg.neighbors,
        cfg.min_dist,
        cfg.metric.as_deref(),
    );
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}

// ─────────────────────────────────────────────────────────────────────────────
// text_embed (transform) — PROVISIONAL. ON ITS WAY OUT. DO NOT HARDEN IT.
//
// Embeds a text column with the DuckDB embedding extension and writes a Parquet
// carrying every input column plus a vector column of FLOAT. It writes vectors and
// nothing else, which is the point of it being its own step: an analyst who wants
// vectors for similarity, clustering, deduplication or classifier features stops
// here, and one who wants a map feeds the vector column to `umap_project`, which
// neither knows nor cares that an embedding produced it.
//
// IT NO LONGER COMPUTES AN EMBEDDING, and that is the change worth knowing about.
// The script used to tokenise, index a `[vocab, dim]` matrix, mean-pool and
// L2-normalise in Python, which made one capability exist twice in two languages.
// The two disagreed — over the corpus in `tests/text_embed_parity.rs`, against the
// same weights, the vectors agreed to float32 summation order for ordinary text and
// departed for text carrying tokens the vocabulary does not have and for text past
// the truncation boundary, and the Python side was the one that departed from the
// reference implementation both claimed to follow. No magnitude is quoted: the Python
// path is deleted, so nothing regenerates a difference against it and no test reddens
// when a figure written here rots. The computation is deleted rather than corrected,
// so a SQL `subtoken_embed()` call and a Protocol run agree by construction instead of by
// tolerance.
//
// WHERE THIS IS GOING, and why nothing here should grow. What is left is a
// Parquet-in/Parquet-out wrapper around one SQL statement, which is a step a Protocol
// can write for itself. It survives only because the extension is a file a Protocol
// has to carry rather than something installable; when that changes, this operator is
// DELETED rather than maintained. A knob proposed here belongs on the extension.
//
// THE EXTENSION IS A DECLARED READ, NOT A DOWNLOAD, and that is the whole reason this
// belongs in an asset-centric engine rather than beside one. An artifact the operator
// fetched invisibly would be a graph edge that does not appear in the graph: the
// Protocol would depend on bytes it never names, a re-run could silently embed
// against a different build, and the run's cost would include a transfer nobody
// declared. Declared as a read, it is hashed for staleness like any other input —
// swap the extension and every downstream step re-runs — and `run` refuses before it
// spawns `uv` when it is not on disk, naming the file that is missing.
//
// THE MODEL IS CHECKED, NOT LOADED. The weights live inside the extension binary, so
// there is no directory to read them from and `model:` is optional. When it is set it
// declares WHICH model the Protocol believes it is embedding with, and the script
// refuses unless the extension's own content address over its bundled assets is
// reproduced by the declared directory. That address covers three files, so `run`
// refuses before `uv` when the directory carries fewer.
// ─────────────────────────────────────────────────────────────────────────────

/// The embedding script, pinned into the binary. `@1` == these exact bytes.
const TEXT_EMBED_PY: &str = include_str!("../operators/text_embed/text_embed.py");

/// The script cache directory `materialize_frozen_script` builds for this operator.
/// Test-only, for the same reason [`UMAP_PROJECT_CACHE_DIR`] is: production never
/// spells the path, and a test traps it to drive the cache's two failure paths.
#[cfg(test)]
const TEXT_EMBED_CACHE_DIR: &str = "arcform-op-text_embed-1.0.0";

/// The three files a published `model2vec` / `potion` release ships, and the three
/// the extension's model address is computed over. Checked here, before `uv` is
/// spawned, so a Protocol pointed at a directory that cannot reproduce that address
/// fails in milliseconds naming the missing file instead of after a dependency
/// resolve. TWO of these are not enough: a directory holding only the weights and the
/// tokenizer produces a different digest, which is indistinguishable from the wrong
/// model — so the missing file is named rather than the check being weakened.
const MODEL_PARTS: [&str; 3] = ["tokenizer.json", "model.safetensors", "config.json"];

struct TextEmbed;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct TextEmbedConfig {
    /// Parquet holding the corpus (a `reads` asset). Resolved against ctx.dir.
    input: String,
    /// The column to embed. A column that is not in the Parquet is the script's
    /// refusal, not a load-time one — the manifest cannot know the schema.
    text_column: String,
    /// The loadable embedding-extension artifact (a `reads` asset). Resolved against
    /// ctx.dir. The Protocol is what puts it there; this operator never downloads it,
    /// and never installs one from a registry.
    extension: String,
    /// Parquet to write: every input column, plus the vector column (the `produces`
    /// asset). Resolved against ctx.dir.
    out: String,
    /// The column the vector is written into. OMITTED from the argv when unset, so
    /// the script's own default stands. Name another to embed a second column of the
    /// same corpus in a later step without colliding with this one's output.
    #[serde(default)]
    vector_column: Option<String>,
    /// A model directory to CHECK the extension against (a `reads` asset, Directory
    /// kind). Optional, and never read for weights — the weights are inside the
    /// extension. Set with `model_release`, or not at all.
    #[serde(default)]
    model: Option<String>,
    /// `<model-id>@<revision>` naming the release `model` was taken from. The
    /// extension hashes both into its content address, so the address cannot be
    /// reproduced from the directory alone and this is not a label.
    #[serde(default)]
    model_release: Option<String>,
}

impl TextEmbedConfig {
    fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("text_embed: invalid `with:` config: {}", e))
        })
    }

    fn validate(&self) -> Result<()> {
        if let Some(name) = &self.vector_column
            && name.trim().is_empty()
        {
            return Err(Error::ManifestValidation(
                "text_embed: `vector_column:` is blank — it names the column the \
                 vectors are written into, so it has to be a name."
                    .to_string(),
            ));
        }
        if self.model.is_some() != self.model_release.is_some() {
            return Err(Error::ManifestValidation(
                "text_embed: `model:` and `model_release:` are checked against each \
                 other and against the extension, so neither means anything alone. \
                 Set both, or neither."
                    .to_string(),
            ));
        }
        Ok(())
    }
}

/// Build text_embed.py's argv tail (everything after the script path). The optional
/// vector-column name is emitted ONLY when the manifest set it, so the frozen
/// script's own default stays the single place it is written down. Factored out so
/// that rule — and the arg order — is unit-testable without spawning `uv`.
fn text_embed_args(
    input: &str,
    text_column: &str,
    extension: &str,
    out: &str,
    vector_column: Option<&str>,
    model: Option<(&str, &str)>,
) -> Vec<String> {
    let mut a = vec![
        "--input".to_string(),
        input.to_string(),
        "--text-column".to_string(),
        text_column.to_string(),
        "--extension".to_string(),
        extension.to_string(),
        "--out".to_string(),
        out.to_string(),
    ];
    if let Some(name) = vector_column {
        a.push("--vector-column".to_string());
        a.push(name.to_string());
    }
    if let Some((dir, release)) = model {
        a.push("--model".to_string());
        a.push(dir.to_string());
        a.push("--model-release".to_string());
        a.push(release.to_string());
    }
    a
}

/// What is missing from the declared model asset, or `None` when it is all there.
///
/// Answers with the path that is absent rather than a bare bool, because that path is
/// the whole message: the fix for "the model is not here" is to run the step that
/// puts it here, and the reader needs to know which file the operator looked for.
/// A `model` that is not a directory is left to the script — the directory layout is
/// this operator's contract, and a caller pointing at something else deserves the
/// script's reading of it rather than a guess made here.
fn missing_model_part(model: &Path) -> Option<PathBuf> {
    if !model.exists() {
        return Some(model.to_path_buf());
    }
    if model.is_dir() {
        return MODEL_PARTS
            .iter()
            .map(|part| model.join(part))
            .find(|part| !part.is_file());
    }
    None
}

impl Operator for TextEmbed {
    fn name(&self) -> &'static str {
        "text_embed"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = TextEmbedConfig::parse(with)?;
        cfg.validate()?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input.clone(), crate::asset_kind::AssetKind::File);
        // The extension is an input like any other, and it is the one that decides
        // what a vector IS: swap the artifact and every vector downstream of it is
        // from a different model, so it is hashed for staleness like the corpus.
        assets.record_reads(cfg.extension.clone(), crate::asset_kind::AssetKind::File);
        // The model directory, when declared, is read only to be hashed against what
        // the extension reports. Directory kind, so editing a file in it re-runs the
        // step rather than leaving a check that passed against different bytes.
        if let Some(model) = &cfg.model {
            assets.record_reads(model.clone(), crate::asset_kind::AssetKind::Directory);
        }
        assets.record_produces(cfg.out.clone(), crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = TextEmbedConfig::parse(with)?;
        cfg.validate()?;
        let args = text_embed_invocation(&cfg, ctx.dir)?;
        run_process("uv", &args, ctx, OutputMode::Capture, "text_embed")
    }
}

/// Everything that has to be decided BEFORE `uv` is spawned: refuse a model that is
/// not on disk, materialise the frozen script, and build the full argv. Split out for
/// the same reason [`umap_project_invocation`] is — a machine without `uv` can still
/// drive this half of `run`.
fn text_embed_invocation(cfg: &TextEmbedConfig, dir: &Path) -> Result<Vec<String>> {
    let input = dir.join(&cfg.input);
    let extension = dir.join(&cfg.extension);
    let out = dir.join(&cfg.out);
    if let Some(parent) = out.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // Before `uv`, and before anything that could be mistaken for a fetch or an
    // install.
    //
    // NON-retryable (`StepExecution`, the missing-binary class) rather than
    // `StepFailed`. An artifact that is not on disk will not be on disk on the second
    // attempt either, so a Protocol carrying `defaults.retry` would otherwise pay its
    // backoff three times over to be told the same thing.
    if !extension.is_file() {
        return Err(Error::StepExecution {
            step: "text_embed".to_string(),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "the extension asset {} is not on disk — {} is missing. The \
                     embedding extension is a declared input, so a step in this \
                     Protocol has to put it there; this operator does not download \
                     one and does not install one from a registry.",
                    cfg.extension,
                    extension.display()
                ),
            ),
        });
    }

    // The model directory, when declared, has to be able to reproduce the extension's
    // content address, and it cannot do that with a file missing. Refused here so the
    // reader is told WHICH file rather than being told the address did not match.
    let model = cfg.model.as_ref().map(|m| dir.join(m));
    if let (Some(name), Some(path)) = (&cfg.model, &model)
        && let Some(part) = missing_model_part(path)
    {
        return Err(Error::StepExecution {
            step: "text_embed".to_string(),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "the declared model asset {} cannot be checked against the \
                     extension — {} is missing. The extension's model address covers \
                     {}, so a directory carrying fewer than all three cannot \
                     reproduce it. This operator does not download one.",
                    name,
                    part.display(),
                    MODEL_PARTS.join(", ")
                ),
            ),
        });
    }

    let script = materialize_frozen_script("text_embed", "1.0.0", TEXT_EMBED_PY)?;
    let model_arg = model
        .as_ref()
        .map(|p| p.display().to_string())
        .zip(cfg.model_release.clone());
    let extra = text_embed_args(
        &input.display().to_string(),
        &cfg.text_column,
        &extension.display().to_string(),
        &out.display().to_string(),
        cfg.vector_column.as_deref(),
        model_arg
            .as_ref()
            .map(|(dir, release)| (dir.as_str(), release.as_str())),
    );
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}

// ─────────────────────────────────────────────────────────────────────────────
// uv (activate) — a Protocol's OWN Python step, inside the asset graph.
//
// The generic counterpart to the frozen-script operators (`splink`,
// `umap_project`, `text_embed`): the same `uv run --script`
// substrate, but the script is the Protocol's rather than one compiled into this
// binary. Without it, a Python step has to be `command:` — which addresses no exact
// bytes, declares no assets, and runs under whatever `python3` the machine has.
//
// TWO PROPERTIES ARE ENFORCED, NOT DOCUMENTED, and they are the whole reason to build
// this rather than ship a nicer `command:`:
//
//   * `reads:`/`produces:` are REFUSED when absent, so the step cannot be a graph
//     island. The shape this closes is a `command:` step declaring neither: nothing
//     downstream knows its output went stale, and the step beside it skips
//     `hash_clean` against inputs that moved weeks ago.
//   * `sha256:` pins the script's bytes, so `op: uv@1` addresses an EXACT script the
//     way `op: text_embed@1` addresses an exact frozen one.
//
// THE COST, ACCEPTED WHEN THIS WAS CUT: an ordinary edit to a `.py` file becomes a
// manifest edit too. That is the trade the frozen-bytes operators already make, and
// here it also does the staleness work — the digest is inside `op_config_hash`, so
// re-pinning is itself what marks the step stale. The refusal carries the digest
// found, so re-pinning is a copy-paste rather than a hunt.
//
// THE SCRIPT IS DELIBERATELY NOT A `reads:` ASSET. Declaring it would be a weaker
// version of the pin — a hash compared against the last run rather than against what
// the manifest says the step is entitled to run — and it would let an edited script
// execute once before anything objected. The pin refuses it instead.
// ─────────────────────────────────────────────────────────────────────────────

struct Uv;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct UvConfig {
    /// The Python script to run, relative to the protocol directory.
    script: String,
    /// The script's SHA-256, lowercase hex. Checked against the bytes on disk before
    /// `uv` is spawned; a mismatch is the step's refusal, not a warning.
    sha256: String,
    /// Third-party requirements, each pinned `package==version`. Passed to `uv run`
    /// as `--with`, so the step gets them whether or not the host has them. An
    /// unpinned entry is refused at load — see [`unpinned_dependency`].
    #[serde(default)]
    deps: Vec<String>,
    /// Arguments appended after the script path, verbatim and in order.
    #[serde(default)]
    args: Vec<String>,
    /// What the step reads. REQUIRED and non-empty: a Python step invisible to
    /// staleness is the defect this operator exists to close.
    #[serde(default)]
    reads: Vec<String>,
    /// What the step produces. REQUIRED and non-empty, for the same reason.
    #[serde(default)]
    produces: Vec<String>,
}

/// Why `spec` is not a pin, or `None` when it is one.
///
/// The rule is `package==version` and nothing else, and the reason is a fact about
/// time rather than about style: a range resolves to whatever the index holds on the
/// day it runs, so two Runs a month apart install different code while the manifest,
/// the digest and the asset graph all read as unchanged. Every other 508 spelling
/// that leaves the version open is refused by name so the message says which one.
fn unpinned_dependency(spec: &str) -> Option<String> {
    let s = spec.trim();
    if s.is_empty() {
        return Some("it is blank, so it names no package".to_string());
    }
    if s.contains(';') {
        return Some(
            "an environment marker (`;`) makes what is installed a property of the \
             machine rather than of the manifest"
                .to_string(),
        );
    }
    if s.contains('@') {
        return Some(
            "a direct reference (`@`) names a location, not a version — what is at \
             that location can change without the manifest changing"
                .to_string(),
        );
    }
    let Some((name, version)) = s.split_once("==") else {
        return Some(
            "it carries no `==`, so the resolver picks the version on the day it runs".to_string(),
        );
    };
    // `!=` rather than a bare `!`, so a PEP 440 epoch (`1!5.5`) is not refused with a
    // message about a second constraint it does not carry. The epoch is still refused
    // — by the version character check below, which says so truthfully.
    let second_constraint =
        |part: &str| part.contains("!=") || part.contains(['<', '>', '~', '=', ',']);
    if second_constraint(name) || second_constraint(version) {
        return Some(
            "a pin is exactly one `==` and nothing else — this carries a second \
             constraint, which leaves a range open"
                .to_string(),
        );
    }
    let base = match name.split_once('[') {
        Some((base, extras)) => {
            let Some(extras) = extras.strip_suffix(']') else {
                return Some("its `[` is never closed".to_string());
            };
            if extras.trim().is_empty()
                || !extras
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ','))
            {
                return Some(format!("`[{}]` is not a list of extras", extras));
            }
            base
        }
        None => name,
    };
    let base = base.trim();
    if base.is_empty()
        || !base
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Some(format!("`{}` is not a distribution name", base));
    }
    let v = version.trim();
    if v.is_empty() {
        return Some("its `==` has nothing after it".to_string());
    }
    if v.contains('*') {
        return Some(format!(
            "`{}` is a wildcard, which is a range written as a pin",
            v
        ));
    }
    if !v
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
    {
        return Some(format!("`{}` is not a version", v));
    }
    None
}

/// The `dependencies` a script declares in its own PEP 723 header, or `Err` when the
/// header is there and cannot be read.
///
/// **THIS IS WHY THE DIGEST PIN IS NOT ENOUGH ON ITS OWN.** `uv run --script` reads a
/// `# /// script … ///` block inside the file and installs what it names, *in addition
/// to* every `--with` on the command line. So a step can declare no `deps:` at all,
/// pin its script byte-for-byte, and still resolve an unpinned package on the day it
/// runs — because the unpinned declaration is *part of the bytes the digest pins*.
/// Reproduced end to end before this existed: a script whose header said
/// `dependencies = ["iniconfig"]` installed one and the Run succeeded.
///
/// The class, which is worth more than the instance: **a byte digest over an artifact
/// secures the artifact's bytes, not what the artifact's own declarative sub-language
/// asks the runtime to fetch at execution time.** A Dockerfile's `FROM` tag inside a
/// pinned Dockerfile is the same shape. Pinning the wrapper is not pinning the
/// behaviour.
///
/// Returning `Err` rather than an empty list when a block cannot be parsed is
/// deliberate: an unreadable declaration is not an absent one, and the whole point of
/// this function is that what it cannot see gets installed anyway.
fn script_declared_dependencies(source: &str) -> std::result::Result<Vec<String>, String> {
    // The block is comment lines between `# /// script` and a closing `# ///`, per
    // PEP 723. Anchored at line starts so a mention inside the script's own prose is
    // not read as the block.
    let opener = "# /// script";
    let Some(open_at) = source
        .find(opener)
        .filter(|i| *i == 0 || source.as_bytes()[i - 1] == b'\n')
    else {
        return Ok(Vec::new());
    };
    let body_start = open_at + opener.len();
    let mut lines = Vec::new();
    let mut closed = false;
    for line in source[body_start..].lines().skip(1) {
        let trimmed = line.trim_end();
        if trimmed == "# ///" || trimmed == "#///" {
            closed = true;
            break;
        }
        let Some(rest) = trimmed.strip_prefix('#') else {
            return Err(format!(
                "the PEP 723 block is not closed by a `# ///` line — it runs into \
                 non-comment source at {:?}",
                trimmed.chars().take(40).collect::<String>()
            ));
        };
        lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
    }
    if !closed {
        return Err(
            "the PEP 723 block opens with `# /// script` and never closes with `# ///`".to_string(),
        );
    }
    let block = lines.join("\n");

    // `dependencies = [ … ]`, as a key at the start of a line. Anything else named
    // `dependencies` (a value inside another table, a word in a comment) is not it.
    let key = "dependencies";
    let Some(key_at) = block
        .match_indices(key)
        .find(|(i, _)| *i == 0 || block.as_bytes()[i - 1] == b'\n')
        .map(|(i, _)| i)
    else {
        return Ok(Vec::new());
    };
    let after = &block[key_at + key.len()..];
    let Some(open_bracket) = after.find('[') else {
        return Err("the PEP 723 block declares `dependencies` without a list".to_string());
    };
    // Reject anything between the key and the bracket that is not `=` and whitespace,
    // so `dependencies_note = "…" … [` cannot be read as the list.
    if after[..open_bracket]
        .chars()
        .any(|c| c != '=' && !c.is_whitespace())
    {
        return Err("the PEP 723 block's `dependencies` is not a list assignment".to_string());
    }
    let rest = &after[open_bracket + 1..];
    let Some(close_bracket) = rest.find(']') else {
        return Err("the PEP 723 block's `dependencies` list is not closed".to_string());
    };
    let mut out = Vec::new();
    let mut chars = rest[..close_bracket].chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' || c == '\'' {
            let quote = c;
            let mut value = String::new();
            let mut terminated = false;
            for c in chars.by_ref() {
                if c == quote {
                    terminated = true;
                    break;
                }
                value.push(c);
            }
            if !terminated {
                return Err("the PEP 723 block has an unterminated dependency string".to_string());
            }
            out.push(value);
        }
    }
    Ok(out)
}

impl UvConfig {
    fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone())
            .map_err(|e| Error::ManifestValidation(format!("uv: invalid `with:` config: {}", e)))
    }

    fn validate(&self) -> Result<()> {
        if self.script.trim().is_empty() {
            return Err(Error::ManifestValidation(
                "uv: `script:` is blank — it names the Python file this step runs, \
                 relative to the protocol directory."
                    .to_string(),
            ));
        }
        // The two declarations that make this an operator rather than a `command:`.
        // Absent and empty are refused identically because they cost the same thing:
        // a step with no edges is a graph island either way.
        for (field, values, what) in [
            (
                "reads",
                &self.reads,
                "what it consumes, so a changed input marks it stale",
            ),
            (
                "produces",
                &self.produces,
                "what it writes, so a step downstream of it can go stale in turn",
            ),
        ] {
            if values.iter().all(|v| v.trim().is_empty()) {
                return Err(Error::ManifestValidation(format!(
                    "uv: `{}:` declares nothing. A `uv@1` step must name {} — that \
                     declaration is what puts it in the asset graph, and a Python \
                     step the graph cannot see is the defect this operator exists to \
                     close. Use `command:` if you genuinely want a step nothing \
                     tracks.",
                    field, what
                )));
            }
        }
        let d = self.sha256.trim();
        if d.len() != 64 || !d.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(Error::ManifestValidation(format!(
                "uv: `sha256:` must be 64 hex characters — the SHA-256 of {}. Got \
                 {} character(s). `shasum -a 256 {}` prints it.",
                self.script,
                d.len(),
                self.script
            )));
        }
        if d.chars().any(|c| c.is_ascii_uppercase()) {
            return Err(Error::ManifestValidation(format!(
                "uv: `sha256:` is compared as text against a lowercase hex digest, so \
                 write it lowercase: {}",
                d.to_ascii_lowercase()
            )));
        }
        for dep in &self.deps {
            if let Some(why) = unpinned_dependency(dep) {
                return Err(Error::ManifestValidation(format!(
                    "uv: dependency `{}` is not pinned — {}. Write it as \
                     `package==version`, so this Run and a Run next month install the \
                     same code.",
                    dep, why
                )));
            }
        }
        Ok(())
    }
}

/// `uv run --with <dep>… --script <path> <arg>…` — every `--with` before `--script`,
/// in the order the manifest wrote them, so the argv is a function of the config and
/// nothing else. Factored out for the same reason [`text_embed_args`] is: a machine
/// without `uv` can still drive this half.
fn uv_op_args(script: &str, deps: &[String], args: &[String]) -> Vec<String> {
    let mut extra: Vec<String> = Vec::with_capacity(deps.len() * 2);
    for dep in deps {
        extra.push("--with".to_string());
        extra.push(dep.trim().to_string());
    }
    let mut a = vec!["run".to_string()];
    a.extend(extra);
    a.push("--script".to_string());
    a.push(script.to_string());
    a.extend_from_slice(args);
    a
}

/// Everything decided BEFORE `uv` is spawned: resolve the script, check its bytes
/// against the pin, build the argv.
///
/// Both refusals are NON-retryable [`Error::StepExecution`], the missing-binary class.
/// A script that is absent will be absent on the second attempt, and one whose bytes
/// disagree with the manifest will disagree again — a Protocol carrying
/// `defaults.retry` would otherwise pay its backoff three times to be told the same
/// thing.
fn uv_invocation(cfg: &UvConfig, dir: &Path) -> Result<Vec<String>> {
    let script = dir.join(cfg.script.trim());
    let bytes = std::fs::read(&script).map_err(|e| Error::StepExecution {
        step: "uv".to_string(),
        source: std::io::Error::new(
            e.kind(),
            format!(
                "the script {} is not readable at {}: {}. `uv@1` runs a file the \
                 Protocol carries; it does not fetch one.",
                cfg.script,
                script.display(),
                e
            ),
        ),
    })?;
    let found = crate::state::content_hash(&bytes);
    let expected = cfg.sha256.trim().to_ascii_lowercase();
    if found != expected {
        return Err(Error::StepExecution {
            step: "uv".to_string(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "the script {} does not match the digest this step pins.\n  \
                     expected  {}\n  found     {}\nA `uv@1` step addresses exact \
                     bytes, so editing the script is a manifest edit as well. If the \
                     new bytes are the ones you want, set `sha256: {}`.",
                    cfg.script, expected, found, found
                ),
            ),
        });
    }
    // EVERY DEPENDENCY REACHING `uv` IS PINNED, WHEREVER IT IS DECLARED. The digest
    // above secures the script's bytes; it says nothing about what those bytes ask
    // `uv` to fetch. `uv run --script` reads the file's own PEP 723 header and
    // installs what it names IN ADDITION TO every `--with`, so a step with no `deps:`
    // at all could resolve an unpinned package on the day it ran, with the manifest,
    // the digest and the asset graph all reading as unchanged. Same rule, both sites.
    let source = String::from_utf8_lossy(&bytes);
    let declared = script_declared_dependencies(&source).map_err(|why| Error::StepExecution {
        step: "uv".to_string(),
        source: std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "{} carries a PEP 723 script block this operator cannot read: {}. \
                 What it cannot read, `uv` installs anyway, so it is refused rather \
                 than ignored.",
                cfg.script, why
            ),
        ),
    })?;
    for dep in &declared {
        if let Some(why) = unpinned_dependency(dep) {
            return Err(Error::StepExecution {
                step: "uv".to_string(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "{}'s own PEP 723 block declares `{}`, which is not pinned — \
                         {}. `uv run --script` installs what that block names as well \
                         as what `deps:` names, so pinning the script's bytes does not \
                         pin what it fetches. Write it as `package==version` there, or \
                         move it to the step's `deps:`.",
                        cfg.script, dep, why
                    ),
                ),
            });
        }
    }
    Ok(uv_op_args(&script.to_string_lossy(), &cfg.deps, &cfg.args))
}

impl Operator for Uv {
    fn name(&self) -> &'static str {
        "uv"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = UvConfig::parse(with)?;
        cfg.validate()?;
        let mut assets = OpAssets::default();
        // `default_kind_for_declared_name` and nothing else. These are strings a
        // human wrote with no parser behind them — the one declaration site that
        // function exists for — so the rule that reads a trailing separator and a
        // glob metacharacter is the rule that applies here too.
        for name in cfg.reads.iter().map(|n| n.trim()).filter(|n| !n.is_empty()) {
            let kind = crate::asset_kind::default_kind_for_declared_name(name);
            assets.record_reads(name.to_string(), kind);
        }
        for name in cfg
            .produces
            .iter()
            .map(|n| n.trim())
            .filter(|n| !n.is_empty())
        {
            let kind = crate::asset_kind::default_kind_for_declared_name(name);
            assets.record_produces(name.to_string(), kind);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = UvConfig::parse(with)?;
        cfg.validate()?;
        let args = uv_invocation(&cfg, ctx.dir)?;
        // Inherit, not Capture: a Protocol's own script is the one place a person
        // put print statements on purpose, and Inherit is also the mode that honours
        // the step timeout.
        run_process("uv", &args, ctx, OutputMode::Inherit, "uv")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ctx<'a>(dir: &'a Path, env: &'a HashMap<String, String>) -> OpContext<'a> {
        static EMPTY_SECRETS: std::sync::OnceLock<std::sync::Mutex<Vec<String>>> =
            std::sync::OnceLock::new();
        OpContext {
            dir,
            db_path: dir,
            env,
            dotenv: no_dotenv(),
            timeout: None,
            cache: None,
            packs: HashMap::new(),
            step_name: "test",
            source_dir: dir,
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets: EMPTY_SECRETS.get_or_init(|| std::sync::Mutex::new(Vec::new())),
            secrets: ResolvedStepSecrets::empty(),
            strip_env: no_strip_env(),
            scrubber: no_scrubber(),
            parent_inputs: no_parent_inputs(),
        }
    }

    #[test]
    fn default_operator_requires_no_packs_and_op_context_resolves_packs() {
        let reqs = required_packs_for("parquet_export@1", None).unwrap();
        assert!(reqs.is_empty());

        let dir = Path::new(".");
        let env = HashMap::new();
        let mut ctx = test_ctx(dir, &env);
        let missing = ctx
            .pack("clip-vit-b32")
            .expect_err("absent pack must fail")
            .to_string();
        assert!(missing.contains("clip-vit-b32"), "{missing}");
        assert!(missing.contains("not available"), "{missing}");

        let resolved = ResolvedPack {
            pack_id: "clip-vit-b32".to_string(),
            revision: "2026-01".to_string(),
            pack_sha256: "a".repeat(64),
            policy: crate::local_assets::PackPolicy::Pinned,
            data_dir: PathBuf::from("/tmp/packs/clip-vit-b32/data"),
        };
        ctx.packs
            .insert("clip-vit-b32".to_string(), resolved.clone());
        assert_eq!(ctx.pack("clip-vit-b32").unwrap(), &resolved);
    }

    #[test]
    fn uv_run_args_arg_order_is_stable() {
        assert_eq!(
            uv_run_args(
                "scripts/x.py",
                &["--out".to_string(), "o.parquet".to_string()]
            ),
            vec!["run", "--script", "scripts/x.py", "--out", "o.parquet"]
        );
    }

    // ── datapackage_describe: native-Rust merge + version gate ──────────────────

    #[test]
    fn parse_finetype_version_extracts_first_dotted_triple() {
        assert_eq!(parse_finetype_version("finetype 0.6.53"), Some((0, 6, 53)));
        assert_eq!(parse_finetype_version("v12.0.1-rc1"), Some((12, 0, 1)));
    }

    #[test]
    fn parse_finetype_version_none_when_absent() {
        assert_eq!(parse_finetype_version("no version here"), None);
    }

    #[test]
    fn require_exact_finetype_version_matching_does_not_raise() {
        require_exact_finetype_version("0.6.60", "0.6.60").expect("exact match must pass");
    }

    #[test]
    fn require_exact_finetype_version_newer_than_expected_still_refused() {
        // A pin is exact, not a floor — 0.6.61 does not satisfy "expect 0.6.60" even
        // though it would satisfy "min 0.6.60".
        let err = require_exact_finetype_version("0.6.61", "0.6.60")
            .expect_err("a pin is exact, a newer release must still be refused");
        let msg = err.to_string();
        assert!(msg.contains("0.6.61"));
        assert!(msg.contains("0.6.60"));
    }

    /// The floor is INCLUSIVE ("no older than") — a resolved version EQUAL to
    /// MIN_FINETYPE_VERSION must pass, not just anything strictly newer. A `<=`
    /// typo in the comparison would refuse exactly this case.
    ///
    /// PURE — no subprocess, no PATH, no tempdir. `require_finetype_at_exact_floor_
    /// passes` used to drive this through a REAL spawned `finetype` fake on an
    /// isolated PATH; under a heavily loaded machine that spawn was observed to
    /// occasionally fail on its own (`StepFailed { code: 1, stderr: "" }`, nothing
    /// to do with version comparison), making the test flake for a reason that had
    /// nothing to do with what it was pinning. `check_finetype_floor` is the exact
    /// same comparison `require_finetype` runs, extracted so this boundary is
    /// testable without forking anything.
    #[test]
    fn check_finetype_floor_at_exact_floor_passes() {
        let got = parse_finetype_version(MIN_FINETYPE_VERSION).unwrap();
        check_finetype_floor(got, MIN_FINETYPE_VERSION)
            .expect("a finetype exactly at the floor must pass, not be refused");
    }

    #[test]
    fn check_finetype_floor_one_patch_below_is_refused() {
        let (major, minor, patch) = parse_finetype_version(MIN_FINETYPE_VERSION).unwrap();
        let below = (major, minor, patch - 1);
        let err = check_finetype_floor(below, MIN_FINETYPE_VERSION)
            .expect_err("one patch below the floor must be refused");
        assert!(err.to_string().contains("older"));
    }

    /// The nominations floor replaces the general one for a step that declares
    /// `nominations:`, so it has to sit at or above it: below, a step with
    /// nominations would admit a binary the general floor exists to refuse.
    #[test]
    fn the_nominations_floor_is_not_below_the_general_floor() {
        assert!(
            parse_finetype_version(MIN_FINETYPE_NOMINATIONS_VERSION).unwrap()
                >= parse_finetype_version(MIN_FINETYPE_VERSION).unwrap()
        );
    }

    #[test]
    fn check_nominations_floor_at_exact_floor_passes() {
        let got = parse_finetype_version(MIN_FINETYPE_NOMINATIONS_VERSION).unwrap();
        check_nominations_floor(got, MIN_FINETYPE_NOMINATIONS_VERSION)
            .expect("the release that carries `--nominations` must pass its own floor");
    }

    #[test]
    fn check_nominations_floor_one_patch_below_is_refused_naming_both_versions() {
        let (major, minor, patch) =
            parse_finetype_version(MIN_FINETYPE_NOMINATIONS_VERSION).unwrap();
        let below = (major, minor, patch - 1);
        let msg = check_nominations_floor(below, MIN_FINETYPE_NOMINATIONS_VERSION)
            .expect_err("one patch below the nominations release must be refused")
            .to_string();
        assert!(msg.contains(MIN_FINETYPE_NOMINATIONS_VERSION), "{msg}");
        assert!(
            msg.contains(&format!("{major}.{minor}.{}", patch - 1)),
            "{msg}"
        );
        assert!(msg.contains("--nominations"), "{msg}");
    }

    /// PURE, same rationale as `check_finetype_floor_at_exact_floor_passes` above:
    /// `resolve_finetype_version` is the exact parse-or-refuse step `require_finetype`
    /// runs on `finetype --version`'s stdout, extracted so the unparseable-output
    /// refusal is testable without spawning anything.
    #[test]
    fn resolve_finetype_version_unparseable_fails_closed() {
        let err = resolve_finetype_version("finetype (unknown build)").expect_err(
            "an unparseable `finetype --version` must stop the run, not default silently",
        );
        assert!(err.to_string().contains("could not parse"));
    }

    fn field(name: &str, extra: serde_json::Value) -> serde_json::Value {
        let mut obj = extra.as_object().cloned().unwrap_or_default();
        obj.insert(
            "name".to_string(),
            serde_json::Value::String(name.to_string()),
        );
        serde_json::Value::Object(obj)
    }

    /// A base with two plain columns, `id` and `name`.
    fn describe_base() -> serde_json::Value {
        base_descriptor(vec![
            field("id", serde_json::json!({"type": "string"})),
            field("name", serde_json::json!({"type": "string"})),
        ])
    }

    fn base_descriptor(fields: Vec<serde_json::Value>) -> serde_json::Value {
        serde_json::json!({
            "name": "widgets",
            "resources": [{
                "name": "widgets",
                "path": "build/widgets.parquet",
                "schema": { "fields": fields }
            }]
        })
    }

    #[test]
    fn merge_datapackage_package_level_overrides_win() {
        let base = base_descriptor(vec![field("a", serde_json::json!({}))]);
        let overrides = serde_json::json!({ "title": "Widgets — curated" });
        let merged = merge_datapackage(base, &overrides).unwrap();
        assert_eq!(merged["title"], "Widgets — curated");
        // finetype's own package-level key, not mentioned by the override, survives.
        assert_eq!(merged["name"], "widgets");
    }

    #[test]
    fn merge_datapackage_field_override_is_a_shallow_replace_not_a_wipe() {
        let base = base_descriptor(vec![field(
            "cik",
            serde_json::json!({ "type": "integer", "x-finetype-label": "identifier" }),
        )]);
        let overrides = serde_json::json!({
            "fields": { "cik": { "description": "the CIK" } }
        });
        let merged = merge_datapackage(base, &overrides).unwrap();
        let f = &merged["resources"][0]["schema"]["fields"][0];
        assert_eq!(f["description"], "the CIK");
        // Keys the override did not name survive from finetype's half — this is the
        // override-precedence rule's OTHER half: overrides win where declared, and
        // finetype supplies everything the sidecar does not mention.
        assert_eq!(f["type"], "integer");
        assert_eq!(f["x-finetype-label"], "identifier");
    }

    #[test]
    fn merge_datapackage_primary_key_referencing_real_column_passes() {
        let base = base_descriptor(vec![field("id", serde_json::json!({}))]);
        let overrides = serde_json::json!({ "primaryKey": ["id"] });
        let merged = merge_datapackage(base, &overrides).unwrap();
        assert_eq!(merged["resources"][0]["schema"]["primaryKey"][0], "id");
    }

    #[test]
    fn merge_datapackage_primary_key_referencing_missing_column_hard_fails() {
        let base = base_descriptor(vec![field("id", serde_json::json!({}))]);
        let overrides = serde_json::json!({ "primaryKey": ["not_a_real_column"] });
        let err = merge_datapackage(base, &overrides)
            .expect_err("a curated key naming an absent column must be refused, not published");
        let msg = err.to_string();
        assert!(msg.contains("not_a_real_column"));
        assert!(msg.contains("drifted"));
    }

    #[test]
    fn merge_datapackage_foreign_key_referencing_missing_column_hard_fails() {
        let base = base_descriptor(vec![field("lei", serde_json::json!({}))]);
        let overrides = serde_json::json!({
            "foreignKeys": [{ "fields": ["ghost_column"], "reference": { "resource": "gleif", "fields": ["lei"] } }]
        });
        let err = merge_datapackage(base, &overrides)
            .expect_err("a foreignKey naming an absent column must be refused");
        assert!(err.to_string().contains("ghost_column"));
    }

    #[test]
    fn merge_datapackage_refuses_an_entry_naming_no_column() {
        let base = describe_base();
        let overrides =
            serde_json::json!({"fields": {"renamed": {"constraints": {"maxLength": 4}}}});
        let err = merge_datapackage(base, &overrides).unwrap_err().to_string();
        assert!(
            err.contains("'renamed' names no column of the Parquet"),
            "{err}"
        );
        // The same entry under the column's real name applies.
        let overrides = serde_json::json!({"fields": {"id": {"constraints": {"maxLength": 4}}}});
        assert!(merge_datapackage(describe_base(), &overrides).is_ok());
    }

    #[test]
    fn merge_datapackage_refuses_entries_it_could_not_apply() {
        for (overrides, want) in [
            (
                serde_json::json!({"fields": {"id": "a description"}}),
                "'id' is not a JSON object",
            ),
            (
                serde_json::json!({"fields": [{"name": "id"}]}),
                "`fields` must be a JSON object",
            ),
            (
                serde_json::json!({"resource": "x.parquet"}),
                "`resource` must be a JSON object",
            ),
            (
                serde_json::json!({"fields": {"id": {"x-curated-constraints": ["maxLength"]}}}),
                "sets 'x-curated-constraints'",
            ),
            (
                serde_json::json!({"fields": {"id": {"x-finetype-pattern-fit": {"outcome": "widened", "canonical": "^[0-9]+$"}}}}),
                "sets 'x-finetype-pattern-fit'",
            ),
        ] {
            let err = merge_datapackage(describe_base(), &overrides)
                .unwrap_err()
                .to_string();
            assert!(err.contains(want), "{overrides}: {err}");
        }
        // A field setting both machine-managed marks reports both in one error, even when
        // it also sets constraints.
        let both = serde_json::json!({"fields": {"id": {
            "constraints": {"pattern": "^[0-9]+$"},
            "x-curated-constraints": ["pattern"],
            "x-finetype-pattern-fit": {"outcome": "widened", "canonical": "^[0-9]+$"}
        }}});
        let err = merge_datapackage(describe_base(), &both)
            .unwrap_err()
            .to_string();
        assert!(err.contains("sets 'x-curated-constraints'"), "{err}");
        assert!(err.contains("sets 'x-finetype-pattern-fit'"), "{err}");
    }

    #[test]
    fn merge_datapackage_drops_pattern_fit_when_constraints_are_overridden() {
        let widened_fit = serde_json::json!({
            "canonical": "^\\d{4}\\.?\\d{2}(\\.?\\d{2}){0,2}$",
            "outcome": "widened"
        });
        let omitted_fit = serde_json::json!({
            "canonical": "^[0-9]{5}$",
            "outcome": "omitted"
        });
        let base = base_descriptor(vec![
            field(
                "code",
                serde_json::json!({
                    "type": "string",
                    "constraints": {"pattern": "^\\d{4}$|^[0-9]{2}$"},
                    "x-finetype-pattern-fit": widened_fit,
                }),
            ),
            field(
                "naics",
                serde_json::json!({
                    "type": "string",
                    "constraints": {"pattern": "^[0-9]{6}$|^[0-9]{4}XX$"},
                    "x-finetype-pattern-fit": widened_fit,
                }),
            ),
            field(
                "sitc",
                serde_json::json!({
                    "type": "string",
                    "x-finetype-pattern-fit": omitted_fit,
                }),
            ),
            field(
                "unit",
                serde_json::json!({
                    "type": "string",
                    "x-finetype-pattern-fit": omitted_fit,
                }),
            ),
            field(
                "code_display",
                serde_json::json!({
                    "type": "string",
                    "constraints": {"pattern": "^\\d{4}$|^[0-9]{2}$"},
                    "x-finetype-pattern-fit": widened_fit,
                }),
            ),
            field(
                "untouched",
                serde_json::json!({
                    "type": "string",
                    "x-finetype-pattern-fit": omitted_fit,
                }),
            ),
        ]);
        let overrides = serde_json::json!({"fields": {
            // Curated pattern replaces finetype's widened pattern.
            "code": {"constraints": {"minLength": 2, "maxLength": 10, "pattern": "^[0-9]{2,10}$"}},
            // Curated bounds without pattern replace finetype's constraints wholesale.
            "naics": {"constraints": {"minLength": 6, "maxLength": 6}},
            // Curated pattern replaces finetype's omitted pattern.
            "sitc": {"constraints": {"pattern": "^[0-9]{3}[0-9X]{2}$"}},
            // Empty curated constraints replace finetype's constraints wholesale.
            "unit": {"constraints": {}},
            // Prose-only override leaves finetype's constraints and pattern-fit intact.
            "code_display": {"description": "code as printed"},
        }});

        let merged = merge_datapackage(base, &overrides).unwrap();
        let fields = merged["resources"][0]["schema"]["fields"]
            .as_array()
            .unwrap();
        let by = |name: &str| fields.iter().find(|f| f["name"] == name).unwrap();

        for name in ["code", "naics", "sitc", "unit"] {
            assert_eq!(
                by(name).get("x-finetype-pattern-fit"),
                None,
                "{name}: x-finetype-pattern-fit must be dropped when overrides replace constraints"
            );
        }
        assert_eq!(by("code")["constraints"]["pattern"], "^[0-9]{2,10}$");
        assert_eq!(
            by("code")["x-curated-constraints"],
            serde_json::json!(["maxLength", "minLength", "pattern"])
        );
        assert_eq!(by("code_display")["x-finetype-pattern-fit"], widened_fit);
        assert_eq!(by("untouched")["x-finetype-pattern-fit"], omitted_fit);
    }

    #[test]
    fn merge_datapackage_marks_the_constraint_keys_the_sidecar_set() {
        let overrides = serde_json::json!({"fields": {
            "id": {"constraints": {"pattern": "[0-9]+", "maxLength": 4}},
            "name": {"description": "prose only"}
        }});
        let merged = merge_datapackage(describe_base(), &overrides).unwrap();
        let fields = &merged["resources"][0]["schema"]["fields"];
        assert_eq!(
            fields[0]["x-curated-constraints"],
            serde_json::json!(["maxLength", "pattern"])
        );
        assert_eq!(fields[1].get("x-curated-constraints"), None);
    }

    #[test]
    fn merge_datapackage_refuses_a_merge_that_dropped_an_entry() {
        // The check is on the output, so a field lacking a value its entry set is named.
        let fields = vec![serde_json::json!({"name": "id", "type": "string"})];
        let overrides = serde_json::json!({"id": {"description": "the id"}});
        let err = check_fields_applied(&fields, overrides.as_object().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("'id' → 'description'"), "{err}");
        let applied = vec![serde_json::json!({"name": "id", "description": "the id"})];
        assert!(check_fields_applied(&applied, overrides.as_object().unwrap()).is_ok());
    }

    #[test]
    fn merge_datapackage_resource_override_wins() {
        // Every production descriptor.overrides.json sets `resource.path` to the
        // public URL — finetype writes the local build path, which is never where a
        // consumer fetches the resource. This is the resource-level override path,
        // distinct from the package-level and field-level ones above it.
        let base = base_descriptor(vec![field("id", serde_json::json!({}))]);
        let overrides = serde_json::json!({
            "resource": { "path": "https://openlake.meridian.online/widgets.parquet" }
        });
        let merged = merge_datapackage(base, &overrides).unwrap();
        assert_eq!(
            merged["resources"][0]["path"],
            "https://openlake.meridian.online/widgets.parquet"
        );
        // A resource key the override did not mention survives from finetype's half.
        assert_eq!(merged["resources"][0]["name"], "widgets");
    }

    #[test]
    fn merge_datapackage_structural_keys_never_leak_to_the_package_root() {
        // Every production overrides file sets `resource` and `primaryKey` at the
        // TOP LEVEL of descriptor.overrides.json — these are handled structurally
        // (folded into resources[0] / its schema) and must never ALSO land as
        // sibling keys on the package root next to title/description/etc. The
        // literal list is walked as well as the constant, so dropping a name from
        // `MERGE_STRUCTURAL` fails here rather than leaking that key to the root.
        let base = base_descriptor(vec![field("id", serde_json::json!({}))]);
        let overrides = serde_json::json!({
            "title": "Widgets",
            "resource": { "path": "https://example.com/widgets.parquet" },
            "fields": { "id": { "description": "the id" } },
            "primaryKey": ["id"],
            "foreignKeys": [{ "fields": ["id"], "reference": { "resource": "gleif", "fields": ["lei"] } }]
        });
        let merged = merge_datapackage(base, &overrides).unwrap();
        assert_eq!(merged["title"], "Widgets");
        let structural = ["resource", "fields", "primaryKey", "foreignKeys"]
            .into_iter()
            .chain(MERGE_STRUCTURAL.iter().copied());
        for key in structural {
            assert!(
                merged.get(key).is_none(),
                "`{key}` must not leak onto the package root: {merged:#}"
            );
        }
        // The foreign keys land where a reader looks for them: in the schema.
        assert_eq!(
            merged["resources"][0]["schema"]["foreignKeys"],
            overrides["foreignKeys"]
        );
    }

    /// Pins the serialization shape this operator's byte-identity guarantee rests on: `serde_json`'s
    /// pretty printer with NO `preserve_order` in this build's dependency graph
    /// (confirmed separately via `cargo tree`) means its `Map` is BTreeMap-backed,
    /// so every object's keys serialize in sorted order with no explicit sort step
    /// — matching Python's `json.dump(..., indent=2, sort_keys=True)` byte for
    /// byte: two-space indent, keys sorted at EVERY nesting level, and an empty
    /// container rendered inline (`[]`, not `[\n  ]`).
    #[test]
    fn json_pretty_output_matches_pythons_sort_keys_format() {
        let v = serde_json::json!({"b": 1, "a": {"z": 1, "y": 2}, "c": []});
        let text = serde_json::to_string_pretty(&v).unwrap();
        assert_eq!(
            text,
            "{\n  \"a\": {\n    \"y\": 2,\n    \"z\": 1\n  },\n  \"b\": 1,\n  \"c\": []\n}"
        );
    }

    #[test]
    fn run_process_success_and_capture() {
        let dir = std::env::temp_dir();
        let env = HashMap::new();
        let ctx = test_ctx(&dir, &env);
        // Inherit: `true` exits 0 → Ok.
        assert!(run_process("true", &[], &ctx, OutputMode::Inherit, "t").is_ok());
        // Capture: stdout is returned.
        let out = run_process("echo", &["hi".to_string()], &ctx, OutputMode::Capture, "t").unwrap();
        assert!(out.stdout.unwrap().contains("hi"));
    }

    #[test]
    fn run_process_capture_and_inherit_scrub_secrets() {
        let dir = std::env::temp_dir();
        let secret = "op-secret-value-887766";
        let env = HashMap::from([("OP_SECRET".to_string(), secret.to_string())]);
        let scrubber = crate::secrets::SecretScrubber::new(vec![secret.to_string()]);
        let step_secrets = ResolvedStepSecrets::new(std::collections::BTreeMap::from([(
            "OP_SECRET".to_string(),
            secret.to_string(),
        )]));
        let ctx = OpContext {
            dir: &dir,
            db_path: &dir,
            env: &env,
            dotenv: no_dotenv(),
            timeout: None,
            cache: None,
            packs: HashMap::new(),
            step_name: "t",
            source_dir: &dir,
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
            secrets: &step_secrets,
            strip_env: no_strip_env(),
            scrubber: &scrubber,
            parent_inputs: no_parent_inputs(),
        };

        // Capture success: stderr is scrubbed while structured stdout stays intact for the operator.
        let ok = run_process(
            "sh",
            &[
                "-c".to_string(),
                "printf 'out=ok'; printf 'err=%s' \"$OP_SECRET\" >&2".to_string(),
            ],
            &ctx,
            OutputMode::Capture,
            "t",
        )
        .unwrap();
        assert_eq!(ok.stdout.as_deref(), Some("out=ok"));
        assert_eq!(ok.stderr, "err=***REDACTED***");

        // Capture failure: StepFailed.stderr is scrubbed.
        match run_process(
            "sh",
            &[
                "-c".to_string(),
                "printf 'boom=%s' \"$OP_SECRET\" >&2; exit 3".to_string(),
            ],
            &ctx,
            OutputMode::Capture,
            "t",
        ) {
            Err(Error::StepFailed { code, stderr, .. }) => {
                assert_eq!(code, 3);
                assert_eq!(stderr, "boom=***REDACTED***");
            }
            other => panic!("expected StepFailed, got {:?}", other.map(|_| ())),
        }

        // Inherit failure: StepFailed.stderr is scrubbed.
        match run_process(
            "sh",
            &[
                "-c".to_string(),
                "printf 'inh=%s\\n' \"$OP_SECRET\" >&2; exit 4".to_string(),
            ],
            &ctx,
            OutputMode::Inherit,
            "t",
        ) {
            Err(Error::StepFailed { code, stderr, .. }) => {
                assert_eq!(code, 4);
                assert_eq!(stderr, "inh=***REDACTED***");
            }
            other => panic!("expected StepFailed, got {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn a_failed_process_keeps_the_end_of_its_stderr_in_its_error() {
        let dir = std::env::temp_dir();
        let env = HashMap::new();
        let ctx = test_ctx(&dir, &env);
        let script = "for n in $(seq 1 30); do echo \"line $n\" >&2; done; echo 'refused: bad codes' >&2; exit 2";
        match run_process(
            "sh",
            &["-c".to_string(), script.to_string()],
            &ctx,
            OutputMode::Inherit,
            "t",
        ) {
            Err(Error::StepFailed { code, stderr, .. }) => {
                assert_eq!(code, 2);
                let lines: Vec<&str> = stderr.lines().collect();
                assert_eq!(
                    lines.len(),
                    crate::engine::FAILED_STEP_STDERR_LINES,
                    "{stderr}"
                );
                assert_eq!(lines.first(), Some(&"line 12"), "{stderr}");
                assert_eq!(lines.last(), Some(&"refused: bad codes"), "{stderr}");
            }
            other => panic!("expected StepFailed, got {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn run_process_nonzero_exit_is_retryable_stepfailed() {
        let dir = std::env::temp_dir();
        let env = HashMap::new();
        let ctx = test_ctx(&dir, &env);
        // `false` exits 1 → retryable StepFailed (the engine step-retry re-attempts).
        match run_process("false", &[], &ctx, OutputMode::Inherit, "t") {
            Err(Error::StepFailed { code, .. }) => assert_eq!(code, 1),
            other => panic!("expected StepFailed, got {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn run_process_missing_binary_is_nonretryable_stepexecution() {
        let dir = std::env::temp_dir();
        let env = HashMap::new();
        let ctx = test_ctx(&dir, &env);
        // A missing binary is deterministic → NON-retryable StepExecution, so a 4 h
        // job is never re-attempted 3× for a typo. This is the load-bearing choice.
        match run_process(
            "arc-no-such-binary-xyz",
            &[],
            &ctx,
            OutputMode::Inherit,
            "t",
        ) {
            Err(Error::StepExecution { .. }) => {}
            other => panic!("expected StepExecution, got {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn resolves_by_name_and_semver() {
        assert!(resolve("parquet_export").is_ok());
        assert!(resolve("parquet_export@1").is_ok());
        assert!(resolve("parquet_export@^1.0").is_ok());
        assert!(resolve("parquet_export@2").is_err()); // version not satisfied
        assert!(resolve("no_such_op").is_err()); // unknown
    }

    #[test]
    fn parquet_export_declares_lineage() {
        let with: Value =
            serde_yaml::from_str("input: crosswalk_edges\ndest: build/out.parquet").unwrap();
        let assets = assets_for("parquet_export", Some(&with)).unwrap();
        assert_eq!(assets.reads, vec!["crosswalk_edges".to_string()]);
        assert_eq!(assets.produces, vec!["build/out.parquet".to_string()]);
    }

    #[test]
    fn parquet_export_rejects_bad_config() {
        // missing required `dest`
        let with: Value = serde_yaml::from_str("input: t").unwrap();
        assert!(assets_for("parquet_export", Some(&with)).is_err());
        // unknown field
        let with: Value = serde_yaml::from_str("input: t\ndest: o.parquet\nbogus: 1").unwrap();
        assert!(assets_for("parquet_export", Some(&with)).is_err());
    }

    // ── parquet_export key-value metadata ────────────────────────────────────
    //
    // The statement tests below build the SQL and never touch a file; the three
    // that follow them write real Parquet and compare bytes. Both halves are
    // needed: the statement tests say what was asked for, and only the byte tests
    // say what landed in the footer.

    /// Config helper — parse a `with:` block into the typed config.
    fn pq_cfg(yaml: &str) -> ParquetExportConfig {
        ParquetExportConfig::parse(&serde_yaml::from_str::<Value>(yaml).unwrap()).unwrap()
    }

    /// An export declaring no metadata emits the statement this operator
    /// built before key-value metadata existed, character for character. Pinned as
    /// a literal rather than rebuilt from the config, so a change to the option
    /// list cannot quietly agree with itself.
    #[test]
    fn parquet_export_sql_without_metadata_is_unchanged() {
        const UNSTAMPED: &str = "COPY (SELECT * FROM t ORDER BY id) TO '/tmp/o.parquet' \
             (FORMAT parquet, COMPRESSION zstd, ROW_GROUP_SIZE 122880);";

        // `metadata:` absent entirely.
        let absent = pq_cfg(
            "input: t\ndest: o.parquet\ncompression: zstd\nrow_group_size: 122880\norder_by: id",
        );
        assert_eq!(
            parquet_export_sql(&absent, &absent.metadata, Path::new("/tmp/o.parquet")),
            UNSTAMPED,
            "an export with no `metadata:` must emit the pre-change statement"
        );

        // `metadata: {}` declared but empty takes the same path — and must, since
        // DuckDB rejects `KV_METADATA {}` as a syntax error.
        let empty = pq_cfg(
            "input: t\ndest: o.parquet\ncompression: zstd\nrow_group_size: 122880\norder_by: id\nmetadata: {}",
        );
        assert_eq!(
            parquet_export_sql(&empty, &empty.metadata, Path::new("/tmp/o.parquet")),
            UNSTAMPED,
            "an empty `metadata:` map must not emit a KV_METADATA option"
        );
    }

    /// Declared metadata reaches the statement. This is the test that
    /// reddens on a version that accepts the config and drops it.
    #[test]
    fn parquet_export_sql_stamps_declared_metadata() {
        let cfg = pq_cfg("input: t\ndest: o.parquet\nmetadata:\n  descriptor: '{\"name\":\"x\"}'");
        let sql = parquet_export_sql(&cfg, &cfg.metadata, Path::new("/tmp/o.parquet"));
        assert_eq!(
            sql,
            "COPY (SELECT * FROM t) TO '/tmp/o.parquet' \
             (FORMAT parquet, COMPRESSION zstd, KV_METADATA {'descriptor': '{\"name\":\"x\"}'});",
            "declared metadata must reach the COPY option list"
        );
    }

    /// A value carrying an apostrophe must be escaped by doubling, or the statement
    /// is a syntax error at best and an injection at worst.
    #[test]
    fn parquet_export_sql_escapes_quotes_in_keys_and_values() {
        assert_eq!(sql_string_literal("it's"), "'it''s'");
        // Backslash and double-quote are NOT escapes in a DuckDB `'…'` literal, so
        // they must pass through untouched — escaping them would corrupt JSON.
        assert_eq!(sql_string_literal(r#"{"a":"b\c"}"#), r#"'{"a":"b\c"}'"#);

        let cfg = pq_cfg("input: t\ndest: o.parquet\nmetadata:\n  \"it's\": \"o'clock\"");
        let sql = parquet_export_sql(&cfg, &cfg.metadata, Path::new("/tmp/o.parquet"));
        assert!(
            sql.contains("KV_METADATA {'it''s': 'o''clock'}"),
            "quotes must be doubled in both key and value; got: {sql}"
        );
    }

    /// The entries are emitted in sorted key order however the `with:` block
    /// lists them. DuckDB writes the map into the footer in the order given, so an
    /// unordered map would move the file's bytes between runs and destroy the
    /// reproducibility `order_by` exists to provide.
    ///
    /// Eight keys, so a map with no order (a `HashMap`) lands on the sorted order
    /// about once in 40,320 runs rather than half the time, as two keys did.
    #[test]
    fn parquet_export_metadata_emits_in_sorted_key_order() {
        const KEYS: [&str; 8] = ["aaa", "bbb", "ccc", "ddd", "eee", "fff", "ggg", "hhh"];
        let metadata_block = |keys: &[&str]| -> String {
            keys.iter()
                .map(|k| format!("\n  {k}: '{k}'"))
                .collect::<String>()
        };
        let mut backwards = KEYS;
        backwards.reverse();
        let scrambled = ["eee", "aaa", "hhh", "ccc", "ggg", "bbb", "fff", "ddd"];
        let sorted_entries = KEYS
            .iter()
            .map(|k| format!("'{k}': '{k}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let expected = format!("KV_METADATA {{{sorted_entries}}}");
        for declared in [&KEYS[..], &backwards[..], &scrambled[..]] {
            let cfg = pq_cfg(&format!(
                "input: t\ndest: o.parquet\nmetadata:{}",
                metadata_block(declared)
            ));
            let sql = parquet_export_sql(&cfg, &cfg.metadata, Path::new("/tmp/o.parquet"));
            assert!(
                sql.contains(&expected),
                "entries must be sorted by key whatever the declaration order \
                 ({declared:?}); got: {sql}"
            );
        }
    }

    /// A pipeline DB with a two-column table, for the byte-level tests below.
    ///
    /// The rows are **stored out of key order** — `(i * 7919) % 1000` is a
    /// permutation of `0..1000`, chosen over `hash(i)` so the scramble is fixed by
    /// arithmetic rather than by a DuckDB internal. That is load-bearing, not
    /// decoration: a fixture written in key order makes `order_by: id` a no-op, and
    /// every claim below about the interaction between stamping and `order_by`
    /// would hold vacuously. `parquet_export_stamping_moves_the_hash_but_only_the_footer`
    /// asserts the scramble is real before it relies on it.
    fn pq_fixture(dir: &Path) -> PathBuf {
        let db = dir.join("pipeline.duckdb");
        let conn = crate::scratch_duckdb::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE t AS SELECT i AS id, 'name' || i AS name \
             FROM range(1000) AS r(i) ORDER BY (i * 7919) % 1000;",
        )
        .unwrap();
        drop(conn);
        db
    }

    /// Run `parquet_export` with the given `with:` block against `db`, returning the
    /// written file's bytes.
    fn pq_run(dir: &Path, db: &Path, with_yaml: &str) -> Vec<u8> {
        let with: Value = serde_yaml::from_str(with_yaml).unwrap();
        let env = HashMap::new();
        let ctx = OpContext {
            dir,
            db_path: db,
            env: &env,
            dotenv: no_dotenv(),
            timeout: None,
            cache: None,
            packs: HashMap::new(),
            step_name: "export",
            source_dir: dir,
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
            secrets: ResolvedStepSecrets::empty(),
            strip_env: no_strip_env(),
            scrubber: no_scrubber(),
            parent_inputs: no_parent_inputs(),
        };
        ParquetExport.run(&with, &ctx).unwrap();
        let dest: String = serde_yaml::from_value::<ParquetExportConfig>(with)
            .unwrap()
            .dest;
        std::fs::read(dir.join(dest)).unwrap()
    }

    /// The metadata is in the written file's footer, and comes back as the
    /// UTF-8 it went in as. `decode()` is the read-back, not a `VARCHAR` cast: the
    /// footer map is untyped bytes, so DuckDB hands it over as `BLOB` and casting
    /// that to `VARCHAR` yields an escaped rendering rather than the text.
    #[test]
    fn parquet_export_writes_metadata_readable_off_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let db = pq_fixture(dir);

        // A value with a quote, a brace and a non-ASCII character — the shapes a
        // real descriptor carries.
        let descriptor = r#"{"name":"café","note":"it's fine"}"#;
        pq_run(
            dir,
            &db,
            &format!(
                "input: t\ndest: out/stamped.parquet\norder_by: id\nmetadata:\n  descriptor: '{}'\n  licence: CC-BY-4.0",
                descriptor.replace('\'', "''")
            ),
        );

        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let path = dir.join("out/stamped.parquet");
        let mut stmt = conn
            .prepare(&format!(
                "SELECT decode(key), decode(value) FROM parquet_kv_metadata('{}') ORDER BY 1",
                path.display()
            ))
            .unwrap();
        let rows: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();

        assert_eq!(
            rows,
            vec![
                ("descriptor".to_string(), descriptor.to_string()),
                ("licence".to_string(), "CC-BY-4.0".to_string()),
            ],
            "both entries must be readable off the footer as the UTF-8 that was written"
        );
    }

    /// At the byte level — an export declaring no metadata produces the same
    /// bytes as the statement this operator issued before the change. The reference
    /// is not a checked-in golden but a COPY run through the same library in the
    /// same process: the Parquet footer records the writing DuckDB's version
    /// string, so a golden would pin the library, not this operator.
    #[test]
    fn parquet_export_without_metadata_is_byte_identical_to_the_prior_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let db = pq_fixture(dir);

        // The reference: the exact statement `run` built before `metadata` existed.
        let reference_path = dir.join("reference.parquet");
        let conn = crate::scratch_duckdb::open(&db).unwrap();
        conn.execute_batch(&format!(
            "COPY (SELECT * FROM t ORDER BY id) TO '{}' (FORMAT parquet, COMPRESSION zstd, ROW_GROUP_SIZE 122880);",
            reference_path.display()
        ))
        .unwrap();
        drop(conn);
        let reference = std::fs::read(&reference_path).unwrap();

        let through_operator = pq_run(
            dir,
            &db,
            "input: t\ndest: unstamped.parquet\ncompression: zstd\nrow_group_size: 122880\norder_by: id",
        );
        assert_eq!(
            through_operator, reference,
            "an unstamped export must be byte-identical to the pre-change COPY"
        );

        // And an explicitly empty map is the same file again.
        let empty_map = pq_run(
            dir,
            &db,
            "input: t\ndest: empty.parquet\ncompression: zstd\nrow_group_size: 122880\norder_by: id\nmetadata: {}",
        );
        assert_eq!(
            empty_map, reference,
            "an empty `metadata:` map must not move the output bytes"
        );
    }

    /// What stamping costs, measured rather than assumed.
    ///
    /// Three claims, each checked: a stamped export is reproducible (same config,
    /// same bytes), stamping changes the file and so its hash, and the change is
    /// confined to the footer — every data page is byte-identical, so `order_by`
    /// still buys exactly what it bought before. Any publish step that pins the
    /// hash of a stamped file has to re-pin it once, not on every run.
    #[test]
    fn parquet_export_stamping_moves_the_hash_but_only_the_footer() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let db = pq_fixture(dir);

        let unstamped = "input: t\ndest: u.parquet\norder_by: id\nrow_group_size: 122880";
        let stamped = "input: t\ndest: s.parquet\norder_by: id\nrow_group_size: 122880\nmetadata:\n  descriptor: DESCRIPTOR";
        let stamped_again = "input: t\ndest: s2.parquet\norder_by: id\nrow_group_size: 122880\nmetadata:\n  descriptor: DESCRIPTOR";

        let u = pq_run(dir, &db, unstamped);
        let s = pq_run(dir, &db, stamped);
        let s2 = pq_run(dir, &db, stamped_again);

        // First: `order_by` is load-bearing on this fixture. The rows are stored
        // out of key order, so the same export without the clause is a different
        // file. Without this the footer-confinement assertion below would pass on a
        // fixture where ORDER BY does nothing, and would be measuring nothing.
        let unordered = pq_run(
            dir,
            &db,
            "input: t\ndest: unordered.parquet\nrow_group_size: 122880",
        );
        assert_ne!(
            unordered, u,
            "the fixture must be stored out of key order, or `order_by` proves nothing here"
        );

        // Reproducible: the same stamp twice is the same file.
        assert_eq!(
            s, s2,
            "a stamped export must be reproducible — same config, same bytes"
        );
        // But not the same file as the unstamped one: the hash moves.
        assert_ne!(
            u, s,
            "stamping must change the file, or nothing was written to the footer"
        );

        // And the change is confined to the footer. Every byte up to the first
        // difference is shared, and the difference lands past the last data page —
        // located here as the start of the Parquet footer, which is the final
        // 8 bytes (4-byte footer length + the `PAR1` magic) plus that length.
        let footer_len = u32::from_le_bytes(u[u.len() - 8..u.len() - 4].try_into().unwrap());
        let footer_start = u.len() - 8 - footer_len as usize;
        let common = u.iter().zip(s.iter()).take_while(|(a, b)| a == b).count();
        assert!(
            common >= footer_start,
            "stamping must not touch the data pages: files diverge at byte {common}, \
             but the unstamped footer starts at {footer_start}"
        );
        assert!(
            s.len() > u.len(),
            "the stamped file must be the larger one: {} vs {}",
            s.len(),
            u.len()
        );
    }

    // ── parquet_export descriptor ────────────────────────────────────────────

    /// A one-resource descriptor as `datapackage_describe` leaves it: `created`
    /// from the wall clock, and `bytes`/`hash` measured off the staged export.
    fn pq_descriptor(created: &str) -> String {
        // Literal text rather than `json!`, which would sort the keys: the order
        // here is the one the step must keep.
        format!(
            r#"{{
  "name": "t",
  "title": "Café codes",
  "created": "{created}",
  "resources": [
    {{
      "name": "t",
      "path": "t.parquet",
      "bytes": 1,
      "hash": "sha256:stale",
      "schema": {{
        "fields": [
          {{
            "name": "id"
          }},
          {{
            "name": "name"
          }}
        ]
      }}
    }}
  ]
}}
"#
        )
    }

    fn pq_run_output(dir: &Path, db: &Path, with_yaml: &str) -> Result<StepOutput> {
        let with: Value = serde_yaml::from_str(with_yaml).unwrap();
        let env = HashMap::new();
        let ctx = OpContext {
            dir,
            db_path: db,
            env: &env,
            dotenv: no_dotenv(),
            timeout: None,
            cache: None,
            packs: HashMap::new(),
            step_name: "export",
            source_dir: dir,
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
            secrets: ResolvedStepSecrets::empty(),
            strip_env: no_strip_env(),
            scrubber: no_scrubber(),
            parent_inputs: no_parent_inputs(),
        };
        ParquetExport.run(&with, &ctx)
    }

    fn footer_descriptor(path: &Path) -> Option<String> {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.query_row(
            &format!(
                "SELECT decode(value) FROM parquet_kv_metadata('{}') WHERE decode(key) = 'datapackage.json'",
                path.display()
            ),
            [],
            |r| r.get::<_, String>(0),
        )
        .ok()
    }

    fn read_json(path: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    const PQ_DESCRIBED: &str = "input: t\ndest: build/t.parquet\norder_by: id\n\
        descriptor: stage/described.json\ndescriptor_out: build/datapackage.json";

    #[test]
    fn parquet_export_descriptor_keys_must_hang_together() {
        let refused = |yaml: &str, needle: &str| {
            let with: Value = serde_yaml::from_str(yaml).unwrap();
            let err = assets_for("parquet_export", Some(&with))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(needle),
                "{yaml}: expected `{needle}` in: {err}"
            );
        };
        refused(
            "input: t\ndest: o.parquet\ndescriptor_out: d.json",
            "needs `descriptor`",
        );
        refused(
            "input: t\ndest: o.parquet\nresource: t",
            "needs `descriptor`",
        );
        refused(
            "input: t\ndest: o.parquet\ndescriptor: d.json\ncarry_created_from: p.json",
            "needs `descriptor_out`",
        );
        refused(
            "input: t\ndest: o.parquet\ndescriptor: d.json\ndescriptor_out: d.json",
            "rewrites its own input",
        );
        refused(
            "input: t\ndest: o.parquet\ndescriptor: d.json\ndescriptor_out: o.parquet",
            "both name",
        );
        refused(
            "input: t\ndest: o.parquet\ndescriptor: d.json\nmetadata:\n  datapackage.json: x",
            "drop one of them",
        );
    }

    #[test]
    fn parquet_export_descriptor_declares_its_files() {
        let with: Value = serde_yaml::from_str(&format!(
            "{PQ_DESCRIBED}\ncarry_created_from: build/lake.json"
        ))
        .unwrap();
        let assets = assets_for("parquet_export", Some(&with)).unwrap();
        assert_eq!(
            assets.reads,
            vec!["t", "stage/described.json", "build/lake.json"]
        );
        assert_eq!(
            assets.produces,
            vec!["build/t.parquet", "build/datapackage.json"]
        );
    }

    /// The footer carries the descriptor less `created`, `bytes` and `hash`, and
    /// the finished descriptor beside the file declares the file's own size and
    /// digest.
    #[test]
    fn parquet_export_writes_the_descriptor_into_the_footer_and_measures_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let db = pq_fixture(dir);
        std::fs::create_dir_all(dir.join("stage")).unwrap();
        std::fs::write(
            dir.join("stage/described.json"),
            pq_descriptor("2026-01-01T00:00:00Z"),
        )
        .unwrap();

        pq_run_output(dir, &db, PQ_DESCRIBED).unwrap();

        let parquet = dir.join("build/t.parquet");
        let embedded = footer_descriptor(&parquet).expect("the footer carries datapackage.json");
        // The described text less three lines, in its own layout and key order.
        let expected: String = pq_descriptor("2026-01-01T00:00:00Z")
            .lines()
            .filter(|l| {
                !l.contains("\"created\"") && !l.contains("\"bytes\"") && !l.contains("\"hash\"")
            })
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(
            embedded, expected,
            "the footer copy keeps the descriptor's layout and key order"
        );
        let embedded: serde_json::Value = serde_json::from_str(&embedded).unwrap();
        assert!(embedded.get("created").is_none(), "{embedded}");
        assert!(embedded["resources"][0].get("bytes").is_none());
        assert!(embedded["resources"][0].get("hash").is_none());
        assert_eq!(
            embedded["resources"][0]["schema"]["fields"][1]["name"],
            "name"
        );

        let finished = read_json(&dir.join("build/datapackage.json"));
        let bytes = std::fs::read(&parquet).unwrap();
        let (size, hash) = measure_file(&parquet).unwrap();
        assert_eq!(finished["resources"][0]["bytes"], bytes.len() as u64);
        assert_eq!(size, bytes.len() as u64);
        assert_eq!(finished["resources"][0]["hash"], hash.as_str());
        assert_eq!(
            hash,
            format!("sha256:{}", crate::state::content_hash(&bytes)),
            "the declared hash is the whole file's sha256"
        );
        assert_eq!(finished["created"], "2026-01-01T00:00:00Z");
        // Keys keep their place: `bytes` and `hash` are rewritten where they stood.
        let text = std::fs::read_to_string(dir.join("build/datapackage.json")).unwrap();
        let expected = pq_descriptor("2026-01-01T00:00:00Z")
            .replace("\"bytes\": 1,", &format!("\"bytes\": {size},"))
            .replace("sha256:stale", &hash);
        assert_eq!(
            text, expected,
            "the finished descriptor keeps the described layout"
        );
    }

    /// Two runs over unchanged input write the same bytes, though describe gave
    /// each a different `created`, and the second keeps the first's `created`.
    #[test]
    fn parquet_export_rerun_is_byte_identical_and_keeps_created() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let db = pq_fixture(dir);
        std::fs::create_dir_all(dir.join("stage")).unwrap();
        let described = dir.join("stage/described.json");

        std::fs::write(&described, pq_descriptor("2026-01-01T00:00:00Z")).unwrap();
        pq_run_output(dir, &db, PQ_DESCRIBED).unwrap();
        let first = std::fs::read(dir.join("build/t.parquet")).unwrap();

        std::fs::write(&described, pq_descriptor("2026-02-02T00:00:00Z")).unwrap();
        let output = pq_run_output(dir, &db, PQ_DESCRIBED).unwrap();
        let second = std::fs::read(dir.join("build/t.parquet")).unwrap();

        assert_eq!(first, second, "unchanged input must give the same bytes");
        let finished = read_json(&dir.join("build/datapackage.json"));
        assert_eq!(
            finished["created"], "2026-01-01T00:00:00Z",
            "an unchanged file keeps the created it was first published with"
        );
        assert!(
            output.stderr.contains("keeps created 2026-01-01T00:00:00Z"),
            "{}",
            output.stderr
        );
    }

    /// Changed rows make a different file, which takes describe's fresh `created`.
    #[test]
    fn parquet_export_changed_data_takes_the_fresh_created() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let db = pq_fixture(dir);
        std::fs::create_dir_all(dir.join("stage")).unwrap();
        let described = dir.join("stage/described.json");

        std::fs::write(&described, pq_descriptor("2026-01-01T00:00:00Z")).unwrap();
        pq_run_output(dir, &db, PQ_DESCRIBED).unwrap();

        crate::scratch_duckdb::open(&db)
            .unwrap()
            .execute_batch("INSERT INTO t VALUES (1000, 'name1000');")
            .unwrap();
        std::fs::write(&described, pq_descriptor("2026-02-02T00:00:00Z")).unwrap();
        let output = pq_run_output(dir, &db, PQ_DESCRIBED).unwrap();

        let finished = read_json(&dir.join("build/datapackage.json"));
        assert_eq!(finished["created"], "2026-02-02T00:00:00Z");
        assert!(output.stderr.is_empty(), "{}", output.stderr);
    }

    /// `carry_created_from` names the published copy's descriptor: its `created`
    /// is kept when its hash is the written file's, and absent it is no error.
    #[test]
    fn parquet_export_carries_created_from_a_named_descriptor() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let db = pq_fixture(dir);
        std::fs::create_dir_all(dir.join("stage")).unwrap();
        std::fs::write(
            dir.join("stage/described.json"),
            pq_descriptor("2026-03-03T00:00:00Z"),
        )
        .unwrap();
        let with = format!("{PQ_DESCRIBED}\ncarry_created_from: lake/t.json");

        // A first publish: nothing to carry from.
        pq_run_output(dir, &db, &with).unwrap();
        let finished = read_json(&dir.join("build/datapackage.json"));
        assert_eq!(finished["created"], "2026-03-03T00:00:00Z");

        // The lake holds this very file, published earlier.
        let mut lake = finished.clone();
        lake["created"] = "2025-12-25T00:00:00Z".into();
        std::fs::create_dir_all(dir.join("lake")).unwrap();
        std::fs::write(dir.join("lake/t.json"), lake.to_string()).unwrap();
        pq_run_output(dir, &db, &with).unwrap();
        assert_eq!(
            read_json(&dir.join("build/datapackage.json"))["created"],
            "2025-12-25T00:00:00Z"
        );

        // A lake copy with another hash vouches for nothing.
        lake["resources"][0]["hash"] = "sha256:other".into();
        std::fs::write(dir.join("lake/t.json"), lake.to_string()).unwrap();
        pq_run_output(dir, &db, &with).unwrap();
        assert_eq!(
            read_json(&dir.join("build/datapackage.json"))["created"],
            "2026-03-03T00:00:00Z"
        );
    }

    /// A descriptor of several resources must say which one `dest` is.
    #[test]
    fn parquet_export_descriptor_with_several_resources_needs_resource() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let db = pq_fixture(dir);
        std::fs::create_dir_all(dir.join("stage")).unwrap();
        let mut two: serde_json::Value =
            serde_json::from_str(&pq_descriptor("2026-01-01T00:00:00Z")).unwrap();
        let mut other = two["resources"][0].clone();
        other["name"] = "u".into();
        two["resources"].as_array_mut().unwrap().push(other);
        std::fs::write(dir.join("stage/described.json"), two.to_string()).unwrap();

        let err = pq_run_output(dir, &db, PQ_DESCRIBED)
            .unwrap_err()
            .to_string();
        assert!(err.contains("2 resources (t, u)"), "{err}");

        pq_run_output(dir, &db, &format!("{PQ_DESCRIBED}\nresource: u")).unwrap();
        let finished = read_json(&dir.join("build/datapackage.json"));
        assert!(finished["resources"][0]["hash"] == "sha256:stale");
        assert!(
            finished["resources"][1]["hash"]
                .as_str()
                .unwrap()
                .starts_with("sha256:")
        );
        assert_ne!(finished["resources"][1]["hash"], "sha256:stale");
    }

    /// A descriptor, or a previous copy's, that is not a descriptor fails the step,
    /// naming the key: read as empty, the footer would carry nothing and the
    /// previous copy's `created` would be lost without a word.
    #[test]
    fn parquet_export_refuses_a_descriptor_that_is_not_one() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let db = pq_fixture(dir);
        std::fs::write(dir.join("not.json"), "not json").unwrap();
        let refused = pq_run_output(dir, &db, "input: t\ndest: o.parquet\ndescriptor: not.json")
            .err()
            .map(|e| e.to_string());
        assert!(
            refused
                .as_deref()
                .is_some_and(|e| e.contains("`descriptor`")),
            "{refused:?}"
        );

        std::fs::create_dir_all(dir.join("stage")).unwrap();
        std::fs::write(
            dir.join("stage/described.json"),
            pq_descriptor("2026-01-01T00:00:00Z"),
        )
        .unwrap();
        let refused = pq_run_output(
            dir,
            &db,
            &format!("{PQ_DESCRIBED}\ncarry_created_from: not.json"),
        )
        .err()
        .map(|e| e.to_string());
        assert!(
            refused
                .as_deref()
                .is_some_and(|e| e.contains("`carry_created_from`")),
            "{refused:?}"
        );
    }

    /// Without `descriptor_out` the step only embeds; the descriptor is unchanged.
    #[test]
    fn parquet_export_descriptor_alone_only_embeds() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let db = pq_fixture(dir);
        let described = pq_descriptor("2026-01-01T00:00:00Z");
        std::fs::write(dir.join("d.json"), &described).unwrap();
        pq_run_output(dir, &db, "input: t\ndest: o.parquet\ndescriptor: d.json").unwrap();
        assert!(footer_descriptor(&dir.join("o.parquet")).is_some());
        assert_eq!(
            std::fs::read_to_string(dir.join("d.json")).unwrap(),
            described
        );
    }

    #[test]
    fn datapackage_describe_declares_lineage() {
        let with: Value = serde_yaml::from_str(
            "parquet: build/edgar_gleif.parquet\noverrides: descriptor.overrides.json\nout: datapackage.json",
        )
        .unwrap();
        let a = assets_for("datapackage_describe", Some(&with)).unwrap();
        // The curated sidecar is a read: an edit to it must re-describe.
        assert_eq!(
            a.reads,
            vec![
                "build/edgar_gleif.parquet".to_string(),
                "descriptor.overrides.json".to_string()
            ]
        );
        assert_eq!(a.produces, vec!["datapackage.json".to_string()]);
        // So is the nominations file, when the step declares one.
        let with_nominations: Value = serde_yaml::from_str(
            "parquet: p\noverrides: o\nout: d\nnominations: nominations.finetype.json",
        )
        .unwrap();
        let a = assets_for("datapackage_describe", Some(&with_nominations)).unwrap();
        assert_eq!(
            a.reads,
            vec![
                "p".to_string(),
                "o".to_string(),
                "nominations.finetype.json".to_string()
            ]
        );
        // unknown field rejected (deny_unknown_fields)
        let bad: Value = serde_yaml::from_str("parquet: p\noverrides: o\nout: d\nx: 1").unwrap();
        assert!(assets_for("datapackage_describe", Some(&bad)).is_err());
    }

    #[test]
    fn splink_declares_every_input_and_the_model_as_reads() {
        let with: Value = serde_yaml::from_str(
            "inputs:\n  - {role: left, path: a.parquet}\n  - {role: right, path: b.parquet}\nmodel: m.json\nout: o.parquet",
        )
        .unwrap();
        let a = assets_for("splink", Some(&with)).unwrap();
        assert_eq!(a.reads, vec!["a.parquet", "b.parquet", "m.json"]);
        assert_eq!(a.produces, vec!["o.parquet".to_string()]);
    }

    fn splink_with(extra: &str) -> Value {
        serde_yaml::from_str(&format!("model: m.json\nout: o.parquet\n{extra}")).unwrap()
    }

    #[test]
    fn splink_refuses_a_role_given_twice() {
        let with = splink_with("inputs: [{role: a, path: x}, {role: a, path: y}]");
        let err = assets_for("splink", Some(&with)).unwrap_err().to_string();
        assert!(err.contains("inputs") && err.contains("\"a\""), "{err}");
    }

    #[test]
    fn splink_refuses_both_thresholds() {
        let with = splink_with(
            "inputs: [{role: a, path: x}]\nthreshold_match_probability: 0.5\nthreshold_match_weight: 2",
        );
        let err = assets_for("splink", Some(&with)).unwrap_err().to_string();
        assert!(err.contains("threshold_match_probability"), "{err}");
        assert!(err.contains("threshold_match_weight"), "{err}");
    }

    #[test]
    fn splink_refuses_no_inputs() {
        let with = splink_with("inputs: []");
        let err = assets_for("splink", Some(&with)).unwrap_err().to_string();
        assert!(err.contains("inputs"), "{err}");
    }

    #[test]
    fn splink_refuses_a_role_or_probability_the_script_would() {
        let inf = splink_with("inputs: [{role: a, path: x}]\nthreshold_match_weight: .inf");
        assert!(assets_for("splink", Some(&inf)).is_err());
        let bad_role = splink_with("inputs: [{role: Left, path: x}]");
        assert!(assets_for("splink", Some(&bad_role)).is_err());
        for p in ["1", "-0.1", "1.5"] {
            let with = splink_with(&format!(
                "inputs: [{{role: a, path: x}}]\nthreshold_match_probability: {p}"
            ));
            assert!(assets_for("splink", Some(&with)).is_err(), "{p}");
        }
        let zero = splink_with("inputs: [{role: a, path: x}]\nthreshold_match_probability: 0");
        assert!(assets_for("splink", Some(&zero)).is_ok());
    }

    #[test]
    fn splink_resolves_by_semver() {
        assert!(resolve("splink").is_ok());
        assert!(resolve("splink@1").is_ok());
        assert!(resolve("splink@2").is_err());
    }

    #[test]
    fn splink_argv_carries_each_input_and_one_threshold() {
        let dir = Path::new("proto");
        let with = splink_with(
            "inputs: [{role: left, path: a.parquet}, {role: right, path: b.parquet}]\nthreshold_match_probability: 0.9",
        );
        let cfg = SplinkConfig::parse(&with).unwrap();
        let argv = splink_invocation(&cfg, dir).unwrap();
        assert_eq!(&argv[..2], ["run", "--script"]);
        assert_eq!(
            &argv[3..],
            [
                "--input",
                "left=proto/a.parquet",
                "--input",
                "right=proto/b.parquet",
                "--model",
                "proto/m.json",
                "--out",
                "proto/o.parquet",
                "--threshold-match-probability",
                "0.9",
            ]
        );
        let with = splink_with("inputs: [{role: a, path: x}]\nthreshold_match_weight: -2.5");
        let argv = splink_invocation(&SplinkConfig::parse(&with).unwrap(), dir).unwrap();
        assert_eq!(
            &argv[argv.len() - 2..],
            ["--threshold-match-weight", "-2.5"]
        );
        assert!(!argv.iter().any(|a| a == "--threshold-match-probability"));
        let none = splink_with("inputs: [{role: a, path: x}]");
        let argv = splink_invocation(&SplinkConfig::parse(&none).unwrap(), dir).unwrap();
        assert!(!argv.iter().any(|a| a.starts_with("--threshold")));
    }

    // ── ydf ──────────────────────────────────────────────────────────────────

    fn ydf_with(extra: &str) -> Value {
        serde_yaml::from_str(&format!(
            "train: build/train.parquet\nlabel: kind\nout: build/out.parquet\n{extra}"
        ))
        .unwrap()
    }

    fn ydf_refusal(extra: &str) -> String {
        assets_for("ydf", Some(&ydf_with(extra)))
            .expect_err("the step is refused")
            .to_string()
    }

    #[test]
    fn ydf_reads_the_tables_and_writes_the_predictions_and_the_model_directory() {
        let a = assets_for(
            "ydf",
            Some(&ydf_with(
                "score: build/new.parquet\nmodel: build/kind_model",
            )),
        )
        .unwrap();
        assert_eq!(a.reads, vec!["build/train.parquet", "build/new.parquet"]);
        assert_eq!(a.produces, vec!["build/out.parquet", "build/kind_model"]);
        assert_eq!(
            a.kinds["build/kind_model"],
            crate::asset_kind::AssetKind::Directory
        );
        let bare = assets_for("ydf", Some(&ydf_with(""))).unwrap();
        assert_eq!(bare.reads, vec!["build/train.parquet"]);
        assert_eq!(bare.produces, vec!["build/out.parquet"]);
    }

    #[test]
    fn ydf_refuses_what_the_script_would_before_uv_starts() {
        for (extra, says) in [
            ("task: ranking", "`task: ranking`"),
            ("learner: boosted", "`learner: boosted`"),
            (
                "learner: cart\nnum_trees: 10",
                "a cart learner grows one tree",
            ),
            ("num_trees: 0", "at least one tree"),
            ("features: []", "leave it out"),
            ("features: [size, kind]", "is the label"),
            ("features: [size, size]", "more than once"),
            ("prediction_column: ''", "`prediction_column` is empty"),
            ("threads: 4", "unknown field"),
        ] {
            let err = ydf_refusal(extra);
            assert!(err.contains(says), "{extra}: {err}");
        }
        assert!(
            assets_for(
                "ydf",
                Some(&serde_yaml::from_str("train: t.parquet\nlabel: kind").unwrap())
            )
            .is_err(),
            "`out` is required"
        );
    }

    /// The model directory is replaced whole on every run, so neither it nor the
    /// predictions may name a path outside the Protocol, or one the step reads.
    #[test]
    fn ydf_writes_only_inside_the_protocol_and_never_over_what_it_reads() {
        for extra in [
            "model: ..",
            "model: /tmp/model",
            "model: build/../..",
            "model: .",
            "model: build/out.parquet",
            "model: build",
            "model: build/train.parquet",
            "score: build/out.parquet",
        ] {
            assert!(
                assets_for("ydf", Some(&ydf_with(extra))).is_err(),
                "{extra} is refused"
            );
        }
        let out_over_train: Value =
            serde_yaml::from_str("train: ./t.parquet\nlabel: kind\nout: t.parquet").unwrap();
        let err = assets_for("ydf", Some(&out_over_train))
            .unwrap_err()
            .to_string();
        assert!(err.contains("which the step reads"), "{err}");
    }

    /// A symbolic link inside the Protocol that points out of it cannot carry the
    /// predictions or the model directory, which is replaced whole, outside: the
    /// step refuses before it creates a folder or starts `uv`.
    #[cfg(unix)]
    #[test]
    fn ydf_refuses_a_write_a_symbolic_link_carries_outside_the_protocol() {
        let protocol = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), protocol.path().join("build")).unwrap();
        let env = HashMap::new();
        let ctx = test_ctx(protocol.path(), &env);
        for (with, key) in [
            (
                "train: t.parquet\nlabel: kind\nout: build/out.parquet",
                "out",
            ),
            (
                "train: t.parquet\nlabel: kind\nout: out.parquet\nmodel: build/m/",
                "model",
            ),
        ] {
            let with: Value = serde_yaml::from_str(with).unwrap();
            let err = Ydf.run(&with, &ctx).unwrap_err().to_string();
            assert!(
                err.contains(&format!("`{key}: ")) && err.contains("outside the Protocol"),
                "{err}"
            );
            assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
        }
        // A path inside, a folder yet to be made, passes the check.
        let inside: Value = serde_yaml::from_str(
            "train: t.parquet\nlabel: kind\nout: new/out.parquet\nmodel: new/m/",
        )
        .unwrap();
        ydf_refuse_writes_outside(&YdfConfig::parse(&inside).unwrap(), protocol.path()).unwrap();
        let argv = ydf_invocation(&YdfConfig::parse(&inside).unwrap(), Path::new("proto")).unwrap();
        assert!(argv.ends_with(&["--model".to_string(), "proto/new/m".to_string()]));
    }

    #[test]
    fn ydf_resolves_by_semver() {
        assert!(resolve("ydf").is_ok());
        assert!(resolve("ydf@1").is_ok());
        assert!(resolve("ydf@2").is_err());
    }

    #[test]
    fn ydf_argv_carries_each_feature_in_order_and_only_the_keys_set() {
        let dir = Path::new("proto");
        let with = ydf_with(
            "task: regression\nlearner: random_forest\nfeatures: [size, colour]\nnum_trees: 50\nseed: 7\nscore: build/new.parquet\nprediction_column: guess\nmodel: build/m",
        );
        let argv = ydf_invocation(&YdfConfig::parse(&with).unwrap(), dir).unwrap();
        assert_eq!(&argv[..2], ["run", "--script"]);
        assert!(argv[2].ends_with(YDF_SCRIPT_FILE), "{}", argv[2]);
        assert_eq!(
            &argv[3..],
            [
                "--train",
                "proto/build/train.parquet",
                "--label",
                "kind",
                "--task",
                "regression",
                "--learner",
                "random_forest",
                "--feature",
                "size",
                "--feature",
                "colour",
                "--num-trees",
                "50",
                "--seed",
                "7",
                "--score",
                "proto/build/new.parquet",
                "--out",
                "proto/build/out.parquet",
                "--prediction-column",
                "guess",
                "--model",
                "proto/build/m",
            ]
        );
        let argv = ydf_invocation(&YdfConfig::parse(&ydf_with("")).unwrap(), dir).unwrap();
        assert_eq!(
            &argv[3..],
            [
                "--train",
                "proto/build/train.parquet",
                "--label",
                "kind",
                "--out",
                "proto/build/out.parquet",
            ]
        );
    }

    // ── forecast and recommend ───────────────────────────────────────────────

    fn forecast_with(extra: &str) -> Value {
        serde_yaml::from_str(&format!(
            "input: build/in.parquet\ntime: month\nvalue: sales\nhorizon: 3\nout: build/out.parquet\n{extra}"
        ))
        .unwrap()
    }

    fn recommend_with(extra: &str) -> Value {
        serde_yaml::from_str(&format!(
            "ratings: build/r.parquet\nuser: person\nitem: film\nrating: stars\nout: build/out.parquet\n{extra}"
        ))
        .unwrap()
    }

    #[test]
    fn forecast_and_recommend_declare_what_they_read_and_write() {
        let a = assets_for("forecast@1", Some(&forecast_with("series: shop"))).unwrap();
        assert_eq!(a.reads, vec!["build/in.parquet"]);
        assert_eq!(a.produces, vec!["build/out.parquet"]);

        let a = assets_for("recommend@1", Some(&recommend_with(""))).unwrap();
        assert_eq!(a.reads, vec!["build/r.parquet"]);
        assert_eq!(a.produces, vec!["build/out.parquet"]);
        let a = assets_for(
            "recommend@1",
            Some(&recommend_with(
                "pairs: build/p.parquet\npredictions: build/q.parquet",
            )),
        )
        .unwrap();
        assert_eq!(a.reads, vec!["build/r.parquet", "build/p.parquet"]);
        assert_eq!(a.produces, vec!["build/out.parquet", "build/q.parquet"]);
        assert!(resolve("forecast@2").is_err());
        assert!(resolve("recommend@2").is_err());
    }

    #[test]
    fn forecast_and_recommend_refuse_what_their_scripts_would_before_uv_starts() {
        for (op, with, says) in [
            (
                "forecast",
                forecast_with("model: prophet"),
                "`model: prophet`",
            ),
            ("forecast", forecast_with("season_length: 0"), "at least 1"),
            (
                "forecast",
                forecast_with("model: seasonal_naive\nseason_length: 1"),
                "2 or more",
            ),
            ("forecast", forecast_with("levels: []"), "leave it out"),
            (
                "forecast",
                forecast_with("levels: [100]"),
                "between 1 and 99",
            ),
            (
                "forecast",
                forecast_with("levels: [80, 80]"),
                "more than once",
            ),
            ("forecast", forecast_with("series: ''"), "`series` is empty"),
            (
                "forecast",
                forecast_with("series: month"),
                "both name column",
            ),
            (
                "forecast",
                forecast_with("series: Upper_95"),
                "the step writes",
            ),
            ("forecast", forecast_with("seed: 1"), "unknown field"),
            (
                "recommend",
                recommend_with("algorithm: als"),
                "`algorithm: als`",
            ),
            (
                "recommend",
                recommend_with("algorithm: knn\nfactors: 5"),
                "`knn` does not use it",
            ),
            ("recommend", recommend_with("top_n: 0"), "`top_n: 0`"),
            ("recommend", recommend_with("seed: 4294967296"), "at most"),
            (
                "recommend",
                recommend_with("pairs: p.parquet"),
                "without `predictions`",
            ),
        ] {
            let err = assets_for(op, Some(&with)).unwrap_err().to_string();
            assert!(err.contains(says), "{with:?}: {err}");
        }
        let no_horizon: Value =
            serde_yaml::from_str("input: i\ntime: t\nvalue: v\nhorizon: 0\nout: o").unwrap();
        assert!(assets_for("forecast", Some(&no_horizon)).is_err());
        let written_name: Value =
            serde_yaml::from_str("ratings: r\nuser: u\nitem: Rank\nrating: s\nout: o").unwrap();
        assert!(assets_for("recommend", Some(&written_name)).is_err());
        // A level the step does not write frees its column's name.
        assert!(
            assets_for(
                "forecast",
                Some(&forecast_with("series: upper_95\nlevels: [80]"))
            )
            .is_ok()
        );
    }

    #[test]
    fn forecast_and_recommend_write_only_inside_the_protocol_and_never_over_what_they_read() {
        for out in ["../o", "/tmp/o", "build/../..", "./in", "in/x"] {
            for (op, with) in [
                (
                    "forecast",
                    format!("input: in\ntime: t\nvalue: v\nhorizon: 1\nout: {out}"),
                ),
                (
                    "recommend",
                    format!("ratings: in\nuser: u\nitem: i\nrating: r\nout: {out}"),
                ),
                (
                    "recommend",
                    format!(
                        "ratings: r\npairs: in\nuser: u\nitem: i\nrating: r\nout: o\npredictions: {out}"
                    ),
                ),
            ] {
                let with: Value = serde_yaml::from_str(&with).unwrap();
                assert!(assets_for(op, Some(&with)).is_err(), "{op} {with:?}");
            }
        }
        let both = recommend_with("predictions: ./build/out.parquet");
        assert!(assets_for("recommend", Some(&both)).is_err());
    }

    /// As for `ydf`: refused before a folder is made or `uv` starts.
    #[cfg(unix)]
    #[test]
    fn forecast_and_recommend_refuse_a_write_a_symbolic_link_carries_outside() {
        let protocol = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), protocol.path().join("away")).unwrap();
        let env = HashMap::new();
        let ctx = test_ctx(protocol.path(), &env);
        let forecast: Value = serde_yaml::from_str(
            "input: i\ntime: t\nvalue: v\nhorizon: 1\nout: away/new/o.parquet",
        )
        .unwrap();
        let recommend: Value = serde_yaml::from_str(
            "ratings: r\nuser: u\nitem: i\nrating: s\nout: new/o\npredictions: away/new/p.parquet",
        )
        .unwrap();
        for (err, key) in [
            (Forecast.run(&forecast, &ctx).unwrap_err(), "`out: "),
            (
                Recommend.run(&recommend, &ctx).unwrap_err(),
                "`predictions: ",
            ),
        ] {
            let err = err.to_string();
            assert!(
                err.contains(key) && err.contains("outside the Protocol"),
                "{err}"
            );
        }
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
        assert!(!protocol.path().join("new").exists());
    }

    #[test]
    fn forecast_and_recommend_argv_carries_only_the_keys_set() {
        let dir = Path::new("proto");
        let argv = |with: &Value| {
            forecast_invocation(&ForecastConfig::parse(with).unwrap(), dir).unwrap()[3..].to_vec()
        };
        assert_eq!(
            argv(&forecast_with(
                "series: -shop\nmodel: ets\nseason_length: 12\nlevels: [50, 90]"
            )),
            [
                "--input=proto/build/in.parquet",
                "--series=-shop",
                "--time=month",
                "--value=sales",
                "--horizon=3",
                "--model=ets",
                "--season-length=12",
                "--level=50",
                "--level=90",
                "--out=proto/build/out.parquet",
            ]
        );
        assert_eq!(argv(&forecast_with("")).len(), 5);

        let argv = |with: &Value| {
            recommend_invocation(&RecommendConfig::parse(with).unwrap(), dir).unwrap()[3..].to_vec()
        };
        assert_eq!(
            argv(&recommend_with(
                "algorithm: nmf\nfactors: 4\nepochs: 9\nseed: 7\ntop_n: 2\npairs: p\npredictions: ./q"
            )),
            [
                "--ratings=proto/build/r.parquet",
                "--user=person",
                "--item=film",
                "--rating=stars",
                "--algorithm=nmf",
                "--factors=4",
                "--epochs=9",
                "--seed=7",
                "--top-n=2",
                "--out=proto/build/out.parquet",
                "--pairs=proto/p",
                "--predictions=proto/q",
            ]
        );
        assert_eq!(argv(&recommend_with("")).len(), 5);
    }

    // ── optimise ─────────────────────────────────────────────────────────────

    fn optimise_with(extra: &str) -> Value {
        serde_yaml::from_str(&format!(
            "variables: build/v.parquet\nvariable: product\nsense: maximise\n\
             out: build/out.parquet\nsummary: build/summary.parquet\n{extra}"
        ))
        .unwrap()
    }

    const OPTIMISE_LIMITS: &str = "constraints: build/c.parquet\nconstraint: plant\n\
        constraint_upper: hours\ncoefficients: build/a.parquet\ncoefficient: used\n";
    const OPTIMISE_CURVE: &str = "quadratic: build/q.parquet\nother_variable: other\n";

    #[test]
    fn optimise_declares_what_it_reads_and_writes() {
        let a = assets_for("optimise@1", Some(&optimise_with(""))).unwrap();
        assert_eq!(a.reads, vec!["build/v.parquet"]);
        assert_eq!(
            a.produces,
            vec!["build/out.parquet", "build/summary.parquet"]
        );
        let all = optimise_with(&format!("{OPTIMISE_LIMITS}{OPTIMISE_CURVE}"));
        let a = assets_for("optimise@1", Some(&all)).unwrap();
        assert_eq!(
            a.reads,
            vec![
                "build/v.parquet",
                "build/c.parquet",
                "build/a.parquet",
                "build/q.parquet"
            ]
        );
        assert!(resolve("optimise@2").is_err());
    }

    #[test]
    fn optimise_refuses_what_its_script_would_before_uv_starts() {
        for (extra, says) in [
            ("seed: 1", "unknown field"),
            ("objective: ''", "`objective` is empty"),
            ("lower: product", "both name column"),
            ("time_limit: 0", "at least 1"),
            ("mip_gap: 1.0", "from 0 to below 1"),
            ("mip_gap: -0.5", "from 0 to below 1"),
            ("mip_gap: .nan", "from 0 to below 1"),
            (
                "constraint: plant",
                "`constraint` is set without `constraints`",
            ),
            (
                "coefficients: a",
                "`coefficients` is set without `constraints`",
            ),
            (
                "coefficient: a",
                "`coefficient` is set without `constraints` or `quadratic`",
            ),
            (
                "other_variable: a",
                "`other_variable` is set without `quadratic`",
            ),
            (OPTIMISE_CURVE, "is set without `coefficient`"),
            (
                "quadratic: q\ncoefficient: a",
                "`quadratic` is set without `other_variable`",
            ),
            (
                "quadratic: q\nother_variable: product\ncoefficient: a",
                "both name column",
            ),
            (
                "constraints: c\nconstraint: p\ncoefficients: a\ncoefficient: u",
                "would limit nothing",
            ),
            (
                "constraints: c\nconstraint: product\nconstraint_upper: h\ncoefficients: a\ncoefficient: u",
                "both name column",
            ),
        ] {
            let err = assets_for("optimise", Some(&optimise_with(extra)))
                .unwrap_err()
                .to_string();
            assert!(err.contains(says), "{extra}: {err}");
        }
        for (line, says) in [
            ("variable: Value\nsense: maximise", "the step writes"),
            ("variable: v\nsense: max", "`sense: max`"),
        ] {
            let with: Value =
                serde_yaml::from_str(&format!("variables: i\nout: o\nsummary: s\n{line}")).unwrap();
            let err = assets_for("optimise", Some(&with)).unwrap_err().to_string();
            assert!(err.contains(says), "{line}: {err}");
        }
        // One name may hold different things in two tables.
        let shared = optimise_with(&format!("objective: used\n{OPTIMISE_LIMITS}"));
        assert!(assets_for("optimise", Some(&shared)).is_ok());
    }

    #[test]
    fn optimise_writes_only_inside_the_protocol_and_never_over_what_it_reads() {
        for path in ["../o", "/tmp/o", "build/../..", "./in", "in/x"] {
            for writes in [
                format!("out: {path}\nsummary: s"),
                format!("out: o\nsummary: {path}"),
            ] {
                let with: Value = serde_yaml::from_str(&format!(
                    "variables: in\nvariable: v\nsense: minimise\n{writes}"
                ))
                .unwrap();
                assert!(assets_for("optimise", Some(&with)).is_err(), "{with:?}");
            }
        }
        let same: Value = serde_yaml::from_str(
            "variables: i\nvariable: v\nsense: minimise\nout: o\nsummary: ./o",
        )
        .unwrap();
        assert!(assets_for("optimise", Some(&same)).is_err());
    }

    /// As for `ydf`: refused before a folder is made or `uv` starts.
    #[cfg(unix)]
    #[test]
    fn optimise_refuses_a_write_a_symbolic_link_carries_outside() {
        let protocol = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), protocol.path().join("away")).unwrap();
        let env = HashMap::new();
        let ctx = test_ctx(protocol.path(), &env);
        let with: Value = serde_yaml::from_str(
            "variables: i\nvariable: v\nsense: minimise\nout: new/o\nsummary: away/new/s",
        )
        .unwrap();
        let err = Optimise.run(&with, &ctx).unwrap_err().to_string();
        assert!(
            err.contains("`summary: ") && err.contains("outside the Protocol"),
            "{err}"
        );
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
        assert!(!protocol.path().join("new").exists());
    }

    #[test]
    fn optimise_argv_carries_only_the_keys_set() {
        let argv = |extra: &str| {
            let cfg = OptimiseConfig::parse(&optimise_with(extra)).unwrap();
            optimise_invocation(&cfg, Path::new("proto")).unwrap()[3..].to_vec()
        };
        assert_eq!(
            argv(&format!(
                "objective: -profit\nlower: least\nupper: most\ntype: kind\n\
                 constraint_lower: min\ntime_limit: 9\nmip_gap: 0.25\n\
                 {OPTIMISE_LIMITS}{OPTIMISE_CURVE}"
            )),
            [
                "--variables=proto/build/v.parquet",
                "--variable=product",
                "--sense=maximise",
                "--objective=-profit",
                "--lower=least",
                "--upper=most",
                "--type=kind",
                "--constraints=proto/build/c.parquet",
                "--constraint=plant",
                "--constraint-lower=min",
                "--constraint-upper=hours",
                "--coefficients=proto/build/a.parquet",
                "--coefficient=used",
                "--quadratic=proto/build/q.parquet",
                "--other-variable=other",
                "--time-limit=9",
                "--mip-gap=0.25",
                "--out=proto/build/out.parquet",
                "--summary=proto/build/summary.parquet",
            ]
        );
        assert_eq!(argv("").len(), 5);
    }

    // ── dlt ──────────────────────────────────────────────────────────────────

    /// A step paging a cursor API whose query keys carry brackets and whose page size
    /// is an integer, with every optional key set.
    const DLT_STEP: &str = r#"
source:
  client:
    base_url: https://api.example.org/v1/
    paginator: { type: json_link, next_url_path: links.next }
  resources:
    - name: records
      endpoint:
        path: records
        data_selector: data
        params:
          "filter[entity.kind]": ABC
          "page[size]": 200
          "page[cursor]": "*"
expect_total: { path: meta.total, tolerance: 5 }
page_delay_seconds: 0.25
out: build/records.jsonl
"#;

    /// The step with only its required keys.
    const DLT_MINIMAL_STEP: &str = r#"
source:
  client: { base_url: https://api.example.org/v1/ }
  resources: [records]
out: build/records.jsonl
"#;

    fn dlt_argv(yaml: &str, dir: &Path) -> Vec<String> {
        let with: Value = serde_yaml::from_str(yaml).unwrap();
        dlt_invocation(&DltConfig::parse(&with).unwrap(), dir, None).unwrap()
    }

    /// The value the argv passes after `flag`, if it passes `flag`.
    fn dlt_flag<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
        argv.iter()
            .position(|a| a == flag)
            .map(|at| argv[at + 1].as_str())
    }

    /// The refusal manifest load gives `yaml`, which has to be a `dlt: ` validation
    /// error; and `run` gives the same refusal before it spawns anything.
    fn dlt_refusal(yaml: &str) -> String {
        let with: Value = serde_yaml::from_str(yaml).unwrap();
        let at_load = match assets_for("dlt@1", Some(&with)) {
            Err(Error::ManifestValidation(m)) => m,
            other => panic!("manifest load must refuse {yaml}: {other:?}"),
        };
        assert!(at_load.starts_with("dlt: "), "{at_load}");
        let dir = tempfile::tempdir().unwrap();
        let env = HashMap::new();
        let ctx = OpContext {
            dir: dir.path(),
            db_path: &dir.path().join("p.duckdb"),
            env: &env,
            dotenv: no_dotenv(),
            timeout: None,
            cache: None,
            packs: HashMap::new(),
            step_name: "dlt",
            source_dir: dir.path(),
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
            secrets: ResolvedStepSecrets::empty(),
            strip_env: no_strip_env(),
            scrubber: no_scrubber(),
            parent_inputs: no_parent_inputs(),
        };
        match Dlt.run(&with, &ctx) {
            Err(Error::ManifestValidation(m)) => assert_eq!(m, at_load),
            other => panic!("run must refuse {yaml} before spawning uv: {other:?}"),
        }
        at_load
    }

    #[test]
    fn dlt_is_ingress_and_produces_only_out() {
        let op = resolve("dlt@1").unwrap();
        assert!(
            op.ingress(),
            "dlt fetches from the network, so `arc test` needs a fixture"
        );
        let with: Value = serde_yaml::from_str(DLT_STEP).unwrap();
        let a = op.assets(&with).unwrap();
        assert_eq!(a.produces, vec!["build/records.jsonl".to_string()]);
        assert_eq!(
            a.kinds["build/records.jsonl"],
            crate::asset_kind::AssetKind::File
        );
        assert!(
            a.reads.is_empty(),
            "the API is not a graph node: {:?}",
            a.reads
        );
    }

    #[test]
    fn dlt_argv_carries_the_source_as_json_with_bracketed_keys_and_integers_intact() {
        let dir = tempfile::tempdir().unwrap();
        let argv = dlt_argv(DLT_STEP, dir.path());
        assert_eq!(argv[..2], ["run", "--script"]);
        let source: serde_json::Value =
            serde_json::from_str(dlt_flag(&argv, "--source-json").expect("--source-json")).unwrap();
        let params = &source["resources"][0]["endpoint"]["params"];
        assert_eq!(params["filter[entity.kind]"], serde_json::json!("ABC"));
        assert_eq!(params["page[cursor]"], serde_json::json!("*"));
        assert!(
            params["page[size]"].is_u64() && params["page[size]"] == serde_json::json!(200),
            "an integer param stays an integer, not 200.0 or \"200\": {params}"
        );
        assert_eq!(
            source["client"]["paginator"],
            serde_json::json!({"type": "json_link", "next_url_path": "links.next"})
        );
        assert_eq!(
            dlt_flag(&argv, "--out"),
            Some(
                dir.path()
                    .join("build/records.jsonl")
                    .display()
                    .to_string()
                    .as_str()
            )
        );
        assert_eq!(dlt_flag(&argv, "--expect-total-path"), Some("meta.total"));
        assert_eq!(dlt_flag(&argv, "--expect-total-tolerance"), Some("5"));
        assert_eq!(dlt_flag(&argv, "--page-delay-seconds"), Some("0.25"));
    }

    #[test]
    fn dlt_argv_omits_unset_options() {
        let dir = tempfile::tempdir().unwrap();
        let argv = dlt_argv(DLT_MINIMAL_STEP, dir.path());
        for flag in [
            "--expect-total-path",
            "--expect-total-tolerance",
            "--page-delay-seconds",
        ] {
            assert!(!argv.iter().any(|a| a == flag), "{flag} in {argv:?}");
        }
        // `expect_total` with only a path passes the tolerance it defaults to.
        let argv = dlt_argv(
            &format!("{DLT_MINIMAL_STEP}expect_total: {{ path: meta.total }}\n"),
            dir.path(),
        );
        assert_eq!(dlt_flag(&argv, "--expect-total-path"), Some("meta.total"));
        assert_eq!(dlt_flag(&argv, "--expect-total-tolerance"), Some("0"));
    }

    #[test]
    fn dlt_refuses_an_unknown_key() {
        let top = dlt_refusal(&format!("{DLT_MINIMAL_STEP}max_pages: 2\n"));
        assert!(top.contains("max_pages"), "{top}");
        let inner = dlt_refusal(&format!(
            "{DLT_MINIMAL_STEP}expect_total: {{ path: meta.total, slack: 1 }}\n"
        ));
        assert!(inner.contains("slack"), "{inner}");
    }

    #[test]
    fn dlt_refuses_a_source_that_is_not_a_mapping() {
        for source in ["https://api.example.org/v1/records", "[records]"] {
            let msg = dlt_refusal(&format!("source: {source}\nout: o.jsonl\n"));
            assert!(msg.contains("source"), "{msg}");
        }
    }

    #[test]
    fn dlt_refuses_a_negative_page_delay() {
        for delay in ["-0.5", ".nan", ".inf"] {
            let msg = dlt_refusal(&format!("{DLT_MINIMAL_STEP}page_delay_seconds: {delay}\n"));
            assert!(msg.contains("page_delay_seconds"), "{msg}");
        }
        let tolerance = dlt_refusal(&format!(
            "{DLT_MINIMAL_STEP}expect_total: {{ path: meta.total, tolerance: -1 }}\n"
        ));
        assert!(tolerance.contains("tolerance"), "{tolerance}");
    }

    #[test]
    fn dlt_refuses_source_values_json_would_alter() {
        let step = |params: &str| {
            format!(
                "source:\n  client: {{ base_url: https://api.example.org/v1/ }}\n  resources:\n    - name: r\n      endpoint:\n        params: {params}\nout: o.jsonl\n"
            )
        };
        for (params, names) in [
            (
                "{ limit: .inf }",
                "source.resources[0].endpoint.params.limit is .inf",
            ),
            (
                "{ limit: .nan }",
                "source.resources[0].endpoint.params.limit is .nan",
            ),
            (
                "{ kind: !foo bar }",
                "source.resources[0].endpoint.params.kind is a tagged value (!foo)",
            ),
            (
                "{ 200: x }",
                "source.resources[0].endpoint.params has the key 200",
            ),
            (
                "{ true: x }",
                "source.resources[0].endpoint.params has the key true",
            ),
        ] {
            let msg = dlt_refusal(&step(params));
            assert!(msg.contains(names), "{params}: {msg}");
        }
        // A quoted key and a finite float pass through.
        let with: Value = serde_yaml::from_str(&step("{ \"200\": x, ratio: 0.5 }")).unwrap();
        assert!(assets_for("dlt@1", Some(&with)).is_ok());
    }

    #[test]
    fn dlt_resolves_by_semver() {
        assert!(resolve("dlt@1").is_ok());
        assert!(resolve("dlt@^1.0").is_ok());
        assert!(resolve("dlt@2").is_err());
    }

    /// The script is run from a file named for what it does, never `dlt.py`: the
    /// script's own directory is first on `sys.path`, so a `dlt.py` there would be
    /// what `import dlt` finds.
    #[test]
    fn dlt_materialises_its_script_under_a_name_that_does_not_shadow_dlt() {
        let dir = tempfile::tempdir().unwrap();
        let argv = dlt_argv(DLT_MINIMAL_STEP, dir.path());
        let script = Path::new(&argv[2]);
        assert_eq!(script.file_name().unwrap(), "rest_fetch.py");
        assert_eq!(std::fs::read_to_string(script).unwrap(), DLT_PY);
        assert!(!script.with_file_name("dlt.py").exists());
    }

    // ── frictionless_validate ────────────────────────────────────────────────

    fn frictionless_validate_refusal(yaml: &str) -> String {
        let with: Value = serde_yaml::from_str(yaml).unwrap();
        let at_load = match assets_for("frictionless_validate@1", Some(&with)) {
            Err(Error::ManifestValidation(m)) => m,
            other => panic!("manifest load must refuse {yaml}: {other:?}"),
        };
        assert!(at_load.starts_with("frictionless_validate: "), "{at_load}");
        let dir = tempfile::tempdir().unwrap();
        let env = HashMap::new();
        let ctx = test_ctx(dir.path(), &env);
        match FrictionlessValidate.run(&with, &ctx) {
            Err(Error::ManifestValidation(m)) => assert_eq!(m, at_load),
            other => panic!("run must refuse {yaml} before spawning uv: {other:?}"),
        }
        at_load
    }

    #[test]
    fn frictionless_validate_is_in_catalog_and_versioned() {
        let op = resolve("frictionless_validate@1").unwrap();
        assert_eq!(op.name(), "frictionless_validate");
        assert_eq!(op.version(), semver::Version::new(1, 0, 0));
        assert!(!op.ingress());
        assert!(!op.publishes());
        assert!(!op.always_runs());
        assert!(resolve("frictionless_validate").is_ok());
        assert!(resolve("frictionless_validate@^1.0").is_ok());
        assert!(resolve("frictionless_validate@2").is_err());
    }

    #[test]
    fn frictionless_validate_declares_reads_and_no_produces() {
        let minimal: Value = serde_yaml::from_str("descriptor: build/datapackage.json").unwrap();
        let a = assets_for("frictionless_validate@1", Some(&minimal)).unwrap();
        assert_eq!(a.reads, vec!["build/datapackage.json".to_string()]);
        assert_eq!(
            a.kinds["build/datapackage.json"],
            crate::asset_kind::AssetKind::File
        );
        assert!(a.produces.is_empty());

        let with_rej: Value = serde_yaml::from_str(
            "descriptor: build/datapackage.json\nrejections: frictionless-rejections.json",
        )
        .unwrap();
        let a = assets_for("frictionless_validate@1", Some(&with_rej)).unwrap();
        assert_eq!(
            a.reads,
            vec![
                "build/datapackage.json".to_string(),
                "frictionless-rejections.json".to_string(),
            ]
        );
        assert_eq!(
            a.kinds["frictionless-rejections.json"],
            crate::asset_kind::AssetKind::File
        );
        assert!(a.produces.is_empty());
    }

    #[test]
    fn frictionless_validate_refuses_bad_config() {
        frictionless_validate_refusal("{}");
        frictionless_validate_refusal("descriptor: datapackage.json\nextra: 1");
        let empty_desc = frictionless_validate_refusal("descriptor: '   '");
        assert!(empty_desc.contains("`descriptor`"), "{empty_desc}");
        let empty_rej =
            frictionless_validate_refusal("descriptor: datapackage.json\nrejections: '   '");
        assert!(empty_rej.contains("`rejections`"), "{empty_rej}");
    }

    #[test]
    fn frictionless_validate_invocation_passes_descriptor_and_optional_rejections() {
        let dir = tempfile::tempdir().unwrap();
        let minimal = FrictionlessValidateConfig::parse(
            &serde_yaml::from_str("descriptor: build/datapackage.json").unwrap(),
        )
        .unwrap();
        let argv = frictionless_validate_invocation(&minimal, dir.path()).unwrap();
        assert_eq!(&argv[0..2], ["run", "--script"]);
        let script = Path::new(&argv[2]);
        assert_eq!(script.file_name().unwrap(), "frictionless_validate.py");
        assert_eq!(
            std::fs::read_to_string(script).unwrap(),
            FRICTIONLESS_VALIDATE_PY
        );
        assert!(!script.with_file_name("frictionless.py").exists());
        assert_eq!(
            &argv[3..],
            [
                "--descriptor",
                &dir.path()
                    .join("build/datapackage.json")
                    .display()
                    .to_string(),
            ]
        );

        let with_rej = FrictionlessValidateConfig::parse(
            &serde_yaml::from_str(
                "descriptor: build/datapackage.json\nrejections: ../../datasets/frictionless-rejections.json",
            )
            .unwrap(),
        )
        .unwrap();
        let argv = frictionless_validate_invocation(&with_rej, dir.path()).unwrap();
        assert_eq!(
            &argv[3..],
            [
                "--descriptor",
                &dir.path()
                    .join("build/datapackage.json")
                    .display()
                    .to_string(),
                "--rejections",
                &dir.path()
                    .join("../../datasets/frictionless-rejections.json")
                    .display()
                    .to_string(),
            ]
        );
    }

    // ── umap_project ─────────────────────────────────────────────────────────
    //
    // The catalog entry is UNCONDITIONAL, beside the other uv-run operators and
    // unlike the ureq-backed ones. arcform validates a manifest against the same
    // catalog it executes from, so a feature gate named for the transport would
    // force a consumer that only wants to READ a Protocol naming this step — the
    // brightfield viewer — to claim the capability to RUN it.

    // -----------------------------------------------------------------------
    // What the sidecar guard ASSEMBLES, asserted as a value.
    //
    // The end-to-end tests in tests/datapackage_describe.rs pin what the guard
    // DECIDES — refuse, warn, stay silent — by searching the real `arc` binary's
    // stderr. `contains` is monotone: adding a line, or swapping one rendering for
    // another, leaves every substring it was asked about still present. So three
    // branches whose only effect is on message content shipped unpinned, and the
    // mutation gate found all three. These compare the whole string, which is not
    // monotone, and the degenerate inputs those branches exist for are driven here
    // because reaching them through a real `arc run` needs a base descriptor no
    // pipeline would produce.
    // -----------------------------------------------------------------------

    /// Call the guard with a `fields` override block and an explicit map of what the
    /// engine nominated, so a test states both halves of the comparison outright.
    fn guard(
        overrides: serde_json::Value,
        engine_nominated: &[(&str, serde_json::Value)],
    ) -> Result<Vec<String>> {
        let nominated: std::collections::BTreeMap<String, serde_json::Value> = engine_nominated
            .iter()
            .map(|(name, constraints)| ((*name).to_string(), constraints.clone()))
            .collect();
        check_field_claims(overrides.as_object().expect("a JSON object"), &nominated)
    }

    /// The refusal text a maintainer actually reads, or a panic naming what came back
    /// instead — a guard that returned the wrong error VARIANT would otherwise read as
    /// a passing assertion on a message nobody sees.
    fn refusal(result: Result<Vec<String>>) -> String {
        match result {
            Err(Error::StepFailed { stderr, .. }) => stderr,
            Err(other) => panic!("expected a StepFailed, got {other}"),
            Ok(warnings) => panic!("expected a refusal, got warnings: {warnings:?}"),
        }
    }

    const REFUSAL_HEADER: &str = "datapackage_describe: descriptor.overrides.json \
         states a type claim that is not its to state — a declared type, its label and \
         its confidence belong in nominations.finetype.json, which finetype reads, not \
         in the curated sidecar, which nothing reads back.";

    #[test]
    fn a_pure_forgery_refusal_carries_no_contradiction_section() {
        let text = refusal(guard(
            serde_json::json!({"note": {"x-finetype-nominated": true}}),
            &[],
        ));
        assert_eq!(
            text,
            format!(
                "{REFUSAL_HEADER}\n  forges the nomination mark: 'note' → 'x-finetype-nominated'"
            )
        );
    }

    #[test]
    fn a_pure_contradiction_refusal_carries_no_forgery_section() {
        // The section headers are emitted only for the arm that fired. A refusal that
        // printed an empty "forges the nomination mark:" line here would accuse the
        // maintainer of forging nothing, on an input that forged nothing — and every
        // substring the end-to-end tests look for would still be present.
        let text = refusal(guard(
            serde_json::json!({"id": {"type": "integer"}}),
            &[("id", serde_json::json!({"minLength": 4}))],
        ));
        assert_eq!(
            text,
            format!(
                "{REFUSAL_HEADER}\n  contradicts a field finetype already nominated: 'id' → 'type'"
            )
        );
    }

    #[test]
    fn a_refusal_that_fires_both_arms_carries_both_sections_in_order() {
        let text = refusal(guard(
            serde_json::json!({
                "note": {"x-finetype-nominated": true},
                "id": {"type": "integer", "x-finetype-label": "identifier"},
            }),
            &[("id", serde_json::json!({"minLength": 4}))],
        ));
        assert_eq!(
            text,
            format!(
                "{REFUSAL_HEADER}\n  \
                 forges the nomination mark: 'note' → 'x-finetype-nominated'\n  \
                 contradicts a field finetype already nominated: \
                 'id' → 'type', 'id' → 'x-finetype-label'"
            )
        );
    }

    #[test]
    fn the_pre_emption_warning_is_one_exact_line_per_claimed_key() {
        let warnings = guard(
            serde_json::json!({"note": {"type": "integer", "x-finetype-confidence": 0.5}}),
            &[],
        )
        .expect("a claim on a field nobody nominated warns rather than refusing");
        assert_eq!(
            warnings,
            vec![
                "datapackage_describe: WARNING field 'note' sets 'type' in \
                 descriptor.overrides.json, pre-empting finetype's typing. Declare the \
                 type in nominations.finetype.json instead — this override will be \
                 refused once the published sidecars are clean."
                    .to_string(),
                "datapackage_describe: WARNING field 'note' sets 'x-finetype-confidence' in \
                 descriptor.overrides.json, pre-empting finetype's typing. Declare the \
                 type in nominations.finetype.json instead — this override will be \
                 refused once the published sidecars are clean."
                    .to_string(),
            ]
        );
    }

    #[test]
    fn the_lost_bounds_warning_prints_both_constraint_sets() {
        let warnings = guard(
            serde_json::json!({"id": {"constraints": {"minLength": 8}}}),
            &[("id", serde_json::json!({"minLength": 4, "maxLength": 16}))],
        )
        .expect("replacing a nominated field's constraints warns rather than refusing");
        assert_eq!(
            warnings,
            vec![
                "datapackage_describe: WARNING field 'id' is nominated and \
                 descriptor.overrides.json replaces its constraints — the bounds that came \
                 with the nomination in nominations.finetype.json are gone unless the \
                 sidecar restates them.\n  \
                 nominated: {\"maxLength\":16,\"minLength\":4}\n  \
                 sidecar:   {\"minLength\":8}"
                    .to_string(),
            ]
        );
    }

    #[test]
    fn a_nomination_that_carried_no_bounds_renders_as_none_not_null() {
        // The case `render_constraints` exists for, and an ordinary one: a taxonomy
        // definition with no validation bounds nominates a column with no
        // `constraints` at all. Rendering that as the bare `null` a JSON dump would
        // produce reads as a value somebody set. Nothing drove this path before —
        // every fixture nominated a field WITH bounds — so the branch was unpinned,
        // and a substring assertion could not have pinned it in either case.
        let warnings = guard(
            serde_json::json!({"id": {"constraints": {"minLength": 8}}}),
            &[("id", serde_json::Value::Null)],
        )
        .expect("a nomination with no bounds still warns rather than refusing");
        assert_eq!(
            warnings,
            vec![
                "datapackage_describe: WARNING field 'id' is nominated and \
                 descriptor.overrides.json replaces its constraints — the bounds that came \
                 with the nomination in nominations.finetype.json are gone unless the \
                 sidecar restates them.\n  \
                 nominated: (none)\n  \
                 sidecar:   {\"minLength\":8}"
                    .to_string(),
            ]
        );
    }

    #[test]
    fn a_field_block_that_is_not_an_object_claims_nothing() {
        // `"note": "a string"` is malformed rather than hostile — the merge ignores it
        // (only `as_object()` blocks are copied), so the guard must ignore it too
        // rather than refusing a sidecar the merge would have tolerated.
        let warnings = guard(
            serde_json::json!({"note": "not an object", "id": ["nor", "this"]}),
            &[("id", serde_json::json!({"minLength": 4}))],
        )
        .expect("a non-object field block is ignored, not refused");
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    }

    #[test]
    fn a_base_field_with_no_name_is_not_a_column_and_carries_no_nomination() {
        // A nomination is addressed by column name. finetype's own output always names
        // its fields, so this base is malformed — but the map that records what the
        // engine nominated has to DROP a nameless field rather than filing it under the
        // empty string, or a sidecar block keyed `""` inherits that field's nomination
        // and every type claim in it is refused. Driven through `merge_datapackage`
        // itself because that is where the map is built.
        let base = serde_json::json!({
            "resources": [{"schema": {"fields": [
                {"x-finetype-nominated": true, "constraints": {"minLength": 4}},
                {"name": "note", "type": "string"},
            ]}}]
        });
        let overrides = serde_json::json!({"fields": {"": {"type": "integer"}}});
        // The nameless field is not a column, so the `""` block names none and is
        // refused as an entry the step would not apply, never as a contradiction of a
        // nomination it could only have inherited by being filed under `""`.
        let err = merge_datapackage(base, &overrides)
            .expect_err("a block naming no column is refused")
            .to_string();
        assert!(err.contains("'' names no column of the Parquet"), "{err}");
        assert!(!err.contains("nominat"), "{err}");
    }

    #[test]
    fn umap_project_is_in_catalog_and_versioned() {
        let op = resolve("umap_project@1").expect("umap_project is in the catalog");
        assert_eq!(op.name(), "umap_project");
        assert_eq!(op.version(), semver::Version::new(1, 2, 0));
        // No feature gate: a consumer built without `http-fetch` still resolves it.
        assert!(
            catalog().iter().any(|o| o.name() == "umap_project"),
            "umap_project must be in the catalog unconditionally"
        );
    }

    /// 1.1.0 added `nominations:`; 1.2.0 holds the descriptor to the data, refuses an
    /// overrides entry it did not apply and marks curated constraints. `@1` must still resolve, which is what keeps the
    /// four published Protocols and every manifest string in the tests loading.
    #[test]
    fn datapackage_describe_is_in_catalog_and_versioned() {
        let op = resolve("datapackage_describe@1").expect("datapackage_describe@1 resolves");
        assert_eq!(op.name(), "datapackage_describe");
        assert_eq!(op.version(), semver::Version::new(1, 2, 0));
    }

    #[test]
    fn text_embed_is_in_catalog_and_versioned() {
        let op = resolve("text_embed@1").expect("text_embed is in the catalog");
        assert_eq!(op.name(), "text_embed");
        assert_eq!(op.version(), semver::Version::new(1, 0, 0));
        assert!(
            catalog().iter().any(|o| o.name() == "text_embed"),
            "text_embed must be in the catalog unconditionally"
        );
    }

    /// The merged name is GONE, not aliased. It named two jobs, so a manifest asking
    /// for it cannot be served correctly by either half — and an alias that quietly
    /// resolved to one of them would hand a Protocol a step it did not ask for. The
    /// refusal is the operator-unknown one, which names the catalog.
    #[test]
    fn the_name_that_covered_two_jobs_resolves_to_nothing() {
        for reference in ["embed_project", "embed_project@1"] {
            // `expect_err` needs `Debug` on the Ok side and `&dyn Operator` has none,
            // so the success case is spelled out — which also lets it report WHICH
            // operator answered to the merged name.
            let err = match resolve(reference) {
                Ok(op) => panic!(
                    "`{reference}` named two jobs and must no longer resolve, but it \
                     resolved to `{}`",
                    op.name()
                ),
                Err(e) => e,
            };
            assert!(
                err.to_string().contains("unknown operator 'embed_project'"),
                "the refusal names the operator that is gone: {err}"
            );
        }
        assert!(
            !catalog().iter().any(|o| o.name() == "embed_project"),
            "no catalog entry may still carry the merged name"
        );
    }

    /// The load-time half of the no-model guarantee, and the half CI can run: the projection declares an
    /// input and an output and NOTHING ELSE. No model asset appears in the graph
    /// because none is needed — a step that placed numbers on a map by way of a model
    /// would still be two jobs.
    #[test]
    fn umap_project_declares_one_input_and_one_output_and_no_model() {
        let with: Value = serde_yaml::from_str(
            "input: build/homes.parquet\ncolumns: [longitude, latitude]\nout: build/mapped.parquet",
        )
        .unwrap();
        let assets = assets_for("umap_project", Some(&with)).unwrap();
        assert_eq!(assets.reads, vec!["build/homes.parquet"]);
        assert_eq!(assets.produces, vec!["build/mapped.parquet"]);
        assert_eq!(
            assets.kinds.get("build/homes.parquet"),
            Some(&crate::asset_kind::AssetKind::File)
        );
        assert_eq!(
            assets.kinds.get("build/mapped.parquet"),
            Some(&crate::asset_kind::AssetKind::File)
        );
        assert!(
            !assets
                .kinds
                .values()
                .any(|k| *k == crate::asset_kind::AssetKind::Directory),
            "the projection reads no model directory — it takes numbers that already \
             exist: {:?}",
            assets.kinds
        );
    }

    /// The same no-model guarantee at the config level. `deny_unknown_fields` is what makes this a refusal
    /// rather than a field silently ignored: a manifest carried over from the merged
    /// operator stops at load, naming the field, instead of quietly projecting
    /// without embedding anything.
    #[test]
    fn umap_project_refuses_the_fields_that_belonged_to_the_other_job() {
        let base = "input: i.parquet\ncolumns: [lon, lat]\nout: o.parquet\n";
        for orphan in ["text_column: description", "model: models/potion"] {
            let with: Value = serde_yaml::from_str(&format!("{base}{orphan}")).unwrap();
            let err = assets_for("umap_project", Some(&with))
                .expect_err(&format!("`{orphan}` is meaningless to a projection"));
            let field = orphan.split(':').next().unwrap();
            assert!(
                err.to_string().contains(field),
                "the refusal names the field that does not belong: {err}"
            );
        }
    }

    /// The embedding step carries no projection knob, for the same reason: a field
    /// that cannot change what the step produces must not be settable on it.
    #[test]
    fn text_embed_refuses_the_fields_that_belonged_to_the_other_job() {
        let base = "input: i.parquet\ntext_column: t\nextension: e\nout: o.parquet\n";
        for orphan in ["neighbors: 15", "min_dist: 0.1", "metric: cosine"] {
            let with: Value = serde_yaml::from_str(&format!("{base}{orphan}")).unwrap();
            let err = assets_for("text_embed", Some(&with))
                .expect_err(&format!("`{orphan}` is meaningless to an embedding"));
            let field = orphan.split(':').next().unwrap();
            assert!(
                err.to_string().contains(field),
                "the refusal names the field that does not belong: {err}"
            );
        }
    }

    #[test]
    fn umap_project_rejects_bad_config() {
        for missing in [
            "columns: [lon]\nout: o",
            "input: i\nout: o",
            "input: i\ncolumns: [lon]",
        ] {
            let with: Value = serde_yaml::from_str(missing).unwrap();
            assert!(
                assets_for("umap_project", Some(&with)).is_err(),
                "a `with:` block missing a required field must not load: {missing}"
            );
        }
        let bogus: Value =
            serde_yaml::from_str("input: i\ncolumns: [lon]\nout: o\nbogus: 1").unwrap();
        assert!(assets_for("umap_project", Some(&bogus)).is_err());
        // `columns:` is a list of names, not one name.
        let scalar: Value = serde_yaml::from_str("input: i\ncolumns: lon\nout: o").unwrap();
        assert!(
            assets_for("umap_project", Some(&scalar)).is_err(),
            "`columns:` takes a sequence — a bare string must not load"
        );
    }

    /// Everything decidable from the manifest alone is refused at load rather than an
    /// hour into a run.
    #[test]
    fn umap_project_refuses_a_setting_that_cannot_make_a_map() {
        let base = "input: i\nout: o\n";
        for (extra, expected) in [
            ("columns: []", "is empty"),
            ("columns: [lon, lat, lon]", "more than once"),
            ("columns: [lon]\nneighbors: 1", "below 2"),
            ("columns: [lon]\nneighbors: 0", "below 2"),
            ("columns: [lon]\nmin_dist: 1.0", "outside [0, 1)"),
            ("columns: [lon]\nmin_dist: -0.1", "outside [0, 1)"),
            ("columns: [lon]\nmetric: manhattan", "euclidean or cosine"),
        ] {
            let with: Value = serde_yaml::from_str(&format!("{base}{extra}")).unwrap();
            let err = assets_for("umap_project", Some(&with))
                .expect_err(&format!("`{extra}` must be refused at load"));
            assert!(
                err.to_string().contains(expected),
                "`{extra}` must be refused naming the bound, got: {err}"
            );
        }
        // The settings that ARE usable must still load.
        for extra in [
            "columns: [lon]",
            "columns: [lon, lat]",
            "columns: [lon]\nneighbors: 2",
            "columns: [lon]\nmin_dist: 0.0",
            "columns: [lon]\nmin_dist: 0.999",
            "columns: [lon]\nmetric: euclidean",
            "columns: [lon]\nmetric: cosine",
        ] {
            let with: Value = serde_yaml::from_str(&format!("{base}{extra}")).unwrap();
            assert!(
                assets_for("umap_project", Some(&with)).is_ok(),
                "`{extra}` is a usable setting and must load"
            );
        }
    }

    /// Unset knobs are OMITTED from the argv entirely, so the frozen script's own
    /// defaults stay the single place they are written down.
    #[test]
    fn umap_project_args_omit_the_knobs_the_manifest_did_not_set() {
        assert_eq!(
            umap_project_args(
                "h.parquet",
                &["longitude".to_string(), "latitude".to_string()],
                "o.parquet",
                None,
                None,
                None,
                None,
            ),
            vec![
                "--input",
                "h.parquet",
                "--column",
                "longitude",
                "--column",
                "latitude",
                "--out",
                "o.parquet",
            ],
        );
    }

    #[test]
    fn umap_project_args_pass_every_column_and_knob_through() {
        assert_eq!(
            umap_project_args(
                "h.parquet",
                &[
                    "longitude".to_string(),
                    "latitude".to_string(),
                    "median_income".to_string(),
                ],
                "o.parquet",
                Some("homes.fit"),
                Some(30),
                Some(0.25),
                Some("cosine"),
            ),
            vec![
                "--input",
                "h.parquet",
                "--column",
                "longitude",
                "--column",
                "latitude",
                "--column",
                "median_income",
                "--out",
                "o.parquet",
                "--fit",
                "homes.fit",
                "--neighbors",
                "30",
                "--min-dist",
                "0.25",
                "--metric",
                "cosine",
            ],
        );
    }

    /// What is handed to `uv`, decided without spawning it: the frozen script is
    /// materialised, it is named first, and the bytes on disk are the bytes `@1`
    /// addresses. This is the half of `run` a machine with no `uv` can still check.
    ///
    /// All three optional knobs are set here, to distinct non-default values, rather
    /// than left unset as an argv-builder test alone would: `umap_project_args_*`
    /// already proves the pure builder emits the right flags when handed values
    /// directly, but nothing before this test drove the WIRING between a parsed
    /// config and that builder — `cfg.neighbors`, `cfg.min_dist` and
    /// `cfg.metric.as_deref()` at the call site in `umap_project_invocation`. A config
    /// with every knob unset cannot tell "threaded" from "silently dropped", because
    /// omitted-and-defaulted look identical in the argv: setting all three here is
    /// what makes this test redden if any one of the three is replaced with `None` or
    /// a constant at that call site.
    #[test]
    fn umap_project_invocation_materialises_the_frozen_script_and_names_it() {
        let tmp = tempfile::tempdir().unwrap();
        let with: Value = serde_yaml::from_str(
            "input: build/homes.parquet\ncolumns: [longitude, latitude]\nout: build/mapped.parquet\nneighbors: 30\nmin_dist: 0.25\nmetric: cosine",
        )
        .unwrap();
        let cfg = UmapProjectConfig::parse(&with).unwrap();
        let args = umap_project_invocation(&cfg, tmp.path()).expect("a projection proceeds");

        assert_eq!(args[0], "run");
        assert_eq!(args[1], "--script");
        let script = std::path::Path::new(&args[2]);
        assert_eq!(
            std::fs::read_to_string(script).unwrap(),
            UMAP_PROJECT_PY,
            "`op@1` addresses the embedded bytes: what lands on disk is what is \
             compiled in, not a script found by path"
        );
        assert_eq!(
            &args[3..],
            [
                "--input",
                &tmp.path().join("build/homes.parquet").display().to_string(),
                "--column",
                "longitude",
                "--column",
                "latitude",
                "--out",
                &tmp.path()
                    .join("build/mapped.parquet")
                    .display()
                    .to_string(),
                "--neighbors",
                "30",
                "--min-dist",
                "0.25",
                "--metric",
                "cosine",
            ],
            "every path reaches the script resolved against the protocol directory, \
             and `neighbors:`, `min_dist:` and `metric:` reach the invocation with the \
             values the manifest set — not just the values `umap_project_args` would \
             emit if handed them directly"
        );
        assert!(
            tmp.path().join("build").is_dir(),
            "the output's parent directory is created before the script is asked to \
             write into it"
        );
    }

    /// The load-time half of the persisted fit, and the half CI can run: a Protocol
    /// that sets `fit:` puts the fitted projection in the asset graph on BOTH sides of
    /// the step.
    ///
    /// Asserting membership is not enough on its own and the shape of this test says
    /// why. `reads` alone would declare a dependency on a file nothing is answerable
    /// for; `produces` alone would hash the bytes without saying the step consumes
    /// them. So both lists are checked for the name, the `out` and `input` entries
    /// are checked to still be exactly where they were (a fit that displaced the
    /// output would pass a looser `contains`), and the kind is checked — a fit
    /// declared as anything but a File would be hashed by the wrong branch of
    /// `produced_artifact_hash` and a missing one would read as unchanged.
    #[test]
    fn umap_project_declares_the_fit_it_reads_and_the_fit_it_writes() {
        let with: Value = serde_yaml::from_str(
            "input: build/homes.parquet\ncolumns: [longitude, latitude]\n\
             out: build/mapped.parquet\nfit: build/homes.fit",
        )
        .unwrap();
        let assets = assets_for("umap_project", Some(&with)).unwrap();
        assert_eq!(
            assets.reads,
            vec!["build/homes.parquet", "build/homes.fit"],
            "a persisted fit is something this step CONSUMES — a second run reads it \
             rather than refitting"
        );
        assert_eq!(
            assets.produces,
            vec!["build/mapped.parquet", "build/homes.fit"],
            "and something it WRITES — the first run creates it, and deleting it has \
             to mark the step stale rather than reading as a clean run"
        );
        assert_eq!(
            assets.kinds.get("build/homes.fit"),
            Some(&crate::asset_kind::AssetKind::File),
            "the fit is one file: a Directory or Pattern kind would be hashed by a \
             branch that cannot see its bytes"
        );
    }

    /// The control for the test above, and the compatibility claim the version bump
    /// rests on: a Protocol that sets no `fit:` declares exactly what it declared
    /// before the field existed. Without this, "the fit is in the graph" could be
    /// satisfied by a graph that always carries one, which would put a file no
    /// Protocol asked for into every projection's artifact hash and force a permanent
    /// refit.
    #[test]
    fn umap_project_without_a_fit_declares_no_extra_asset() {
        let with: Value = serde_yaml::from_str(
            "input: build/homes.parquet\ncolumns: [longitude, latitude]\n\
             out: build/mapped.parquet",
        )
        .unwrap();
        let assets = assets_for("umap_project", Some(&with)).unwrap();
        assert_eq!(assets.reads, vec!["build/homes.parquet"]);
        assert_eq!(assets.produces, vec!["build/mapped.parquet"]);
        assert_eq!(
            assets.kinds.len(),
            2,
            "no `fit:` is no third asset: {:?}",
            assets.kinds
        );
    }

    /// The other end of the same wire: `fit:` reaches the script's argv, resolved
    /// against the protocol directory exactly as `input:` and `out:` are, and its
    /// parent directory exists before the script is asked to write into it.
    ///
    /// A separate directory from the output's on purpose. With both under `build/`,
    /// the `create_dir_all` for `out` would make the assertion below pass whether or
    /// not the fit's own parent was ever created — which is the case that bites a
    /// Protocol keeping its fits somewhere other than beside its Parquet, and the
    /// exact shape of a test that is green because something else did the work.
    #[test]
    fn umap_project_invocation_passes_the_fit_resolved_against_the_protocol_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let with: Value = serde_yaml::from_str(
            "input: build/homes.parquet\ncolumns: [longitude, latitude]\n\
             out: build/mapped.parquet\nfit: fits/homes.fit",
        )
        .unwrap();
        let cfg = UmapProjectConfig::parse(&with).unwrap();
        let args = umap_project_invocation(&cfg, tmp.path()).expect("a projection proceeds");

        let fit = tmp.path().join("fits/homes.fit").display().to_string();
        let at = args
            .iter()
            .position(|a| a == "--fit")
            .expect("a manifest that sets `fit:` reaches the script with --fit");
        assert_eq!(
            args[at + 1],
            fit,
            "the fit is resolved against the protocol directory, not passed through \
             as the manifest spelled it — a relative path would land wherever `uv` \
             happened to be started from"
        );
        assert!(
            tmp.path().join("fits").is_dir(),
            "the fit's own parent directory is created before the script is asked to \
             write into it, even when it is not the output's"
        );
    }

    /// The frozen-script path and the operator's own `version()` agree.
    ///
    /// Three literals say what version this operator is — `version()`, the string
    /// `umap_project_invocation` hands `materialize_frozen_script`, and the test-only
    /// [`UMAP_PROJECT_CACHE_DIR`] — and nothing but this test stops them drifting. The
    /// cost of drift is quiet: a bump applied to `version()` alone would leave two
    /// releases of the script sharing one cache directory, which is precisely what
    /// `op@<version>` addressing exact bytes exists to prevent.
    #[test]
    fn umap_project_materialises_its_script_under_its_own_version() {
        let tmp = tempfile::tempdir().unwrap();
        let with: Value =
            serde_yaml::from_str("input: i.parquet\ncolumns: [longitude]\nout: o.parquet").unwrap();
        let cfg = UmapProjectConfig::parse(&with).unwrap();
        let args = umap_project_invocation(&cfg, tmp.path()).expect("a projection proceeds");
        let version = resolve("umap_project@1").unwrap().version().to_string();
        let expected = format!("arcform-op-umap_project-{version}");
        assert_eq!(
            expected, UMAP_PROJECT_CACHE_DIR,
            "the cache-directory trap has to name the version the operator reports, \
             or the tests that drive the cache stop biting the real path"
        );
        assert!(
            std::path::Path::new(&args[2])
                .parent()
                .unwrap()
                .ends_with(&expected),
            "the script materialises under the operator's own version; got {}",
            args[2]
        );
    }

    /// A setting outside its bounds stops the step, not just the manifest load. `run`
    /// re-validates rather than trusting that `assets` was called first — nothing in
    /// the trait says it was.
    #[test]
    fn umap_project_run_refuses_an_out_of_range_knob() {
        let tmp = tempfile::tempdir().unwrap();
        let env = HashMap::new();
        let ctx = test_ctx(tmp.path(), &env);
        let with: Value = serde_yaml::from_str(
            "input: homes.parquet\ncolumns: [longitude]\nout: out.parquet\nneighbors: 1",
        )
        .unwrap();
        let err = UmapProject
            .run(&with, &ctx)
            .expect_err("`neighbors: 1` cannot make a map and must stop the step");
        assert!(
            err.to_string().contains("below 2"),
            "the refusal names the bound: {err}"
        );
    }

    /// The script cache is where `?` earns its keep, and both of its failure paths are
    /// driven here for real rather than reasoned about — for BOTH uv-run operators
    /// this change adds, through `Operator::run` rather than through the invocation
    /// helper directly.
    ///
    /// `materialize_frozen_script` fails two ways — the cache directory cannot be
    /// created, or the script cannot be written inside it — and a `?` that folded
    /// either into `PathBuf::default()` would hand `uv` an empty `--script` path.
    /// That is not a quieter error: measured on 2026-08-24, `uv run --script ""` with
    /// `current_dir` set to the Protocol directory runs `<protocol>/__main__.py` if one
    /// exists and EXITS 0 — a failed step reported as a success, executing whatever is
    /// in the Protocol directory, with no output written.
    ///
    /// THROUGH `run`, and per operator, because that is what the coverage is about.
    /// The helper is shared, so one test over one operator's invocation function looks
    /// like enough; it is not. Each operator has its own `?` on the helper and its own
    /// `?` on the invocation call inside `run`, and the mutation gate rewrote three of
    /// those four lines with the suite still green when this test drove only
    /// `umap_project_invocation` directly. Reaching them means entering at `run`.
    ///
    /// IN A CHILD PROCESS, and that is the whole reason this test looks the way it
    /// does. The cache path comes from `std::env::temp_dir()`, which reads `TMPDIR`;
    /// `TMPDIR` is process-global and the suite is threaded, so setting it in-process
    /// would reach every other test running at that moment. Re-executing this binary
    /// with `TMPDIR` pointed at a booby-trapped directory is the isolation. If a trap
    /// ever stops biting — because the cache path is spelled differently — the child's
    /// `expect_err` fires and this goes red; it cannot go quietly green.
    ///
    /// No child reaches `uv`: the `?` short-circuits before the spawn, which is why
    /// this runs on a CI machine that has none.
    #[test]
    fn a_script_cache_that_cannot_be_written_stops_the_step() {
        // The child half: TMPDIR is already trapped, so materialising must fail. Which
        // operator to drive arrives in the same variable that marks this as the child.
        if let Ok(which) = std::env::var("ARC_SCRIPT_CACHE_TRAP") {
            let protocol = tempfile::tempdir().unwrap();
            let env = HashMap::new();
            let ctx = test_ctx(protocol.path(), &env);
            let (err, cache_dir) = match which.as_str() {
                "umap_project" => {
                    let with: Value = serde_yaml::from_str(
                        "input: homes.parquet\ncolumns: [longitude]\nout: out.parquet",
                    )
                    .unwrap();
                    (
                        UmapProject
                            .run(&with, &ctx)
                            .expect_err("a script cache that cannot be written must stop the step"),
                        UMAP_PROJECT_CACHE_DIR,
                    )
                }
                "text_embed" => {
                    // The extension check runs BEFORE the script is materialised, so it
                    // has to pass or the refusal under test is never reached.
                    std::fs::write(protocol.path().join("subtoken.ext"), b"not real").unwrap();
                    let with: Value = serde_yaml::from_str(
                        "input: corpus.parquet\ntext_column: description\nextension: subtoken.ext\nout: out.parquet",
                    )
                    .unwrap();
                    (
                        TextEmbed
                            .run(&with, &ctx)
                            .expect_err("a script cache that cannot be written must stop the step"),
                        TEXT_EMBED_CACHE_DIR,
                    )
                }
                "splink" => {
                    let with: Value = serde_yaml::from_str(
                        "inputs: [{role: left, path: in.parquet}]\nmodel: model.json\nout: out.parquet",
                    )
                    .unwrap();
                    (
                        Splink
                            .run(&with, &ctx)
                            .expect_err("a script cache that cannot be written must stop the step"),
                        SPLINK_CACHE_DIR,
                    )
                }
                "ydf" => {
                    let with: Value =
                        serde_yaml::from_str("train: in.parquet\nlabel: kind\nout: out.parquet")
                            .unwrap();
                    (
                        Ydf.run(&with, &ctx)
                            .expect_err("a script cache that cannot be written must stop the step"),
                        YDF_CACHE_DIR,
                    )
                }
                "forecast" => (
                    Forecast
                        .run(&forecast_with(""), &ctx)
                        .expect_err("a script cache that cannot be written must stop the step"),
                    FORECAST_CACHE_DIR,
                ),
                "recommend" => (
                    Recommend
                        .run(&recommend_with(""), &ctx)
                        .expect_err("a script cache that cannot be written must stop the step"),
                    RECOMMEND_CACHE_DIR,
                ),
                "optimise" => (
                    Optimise
                        .run(&optimise_with(""), &ctx)
                        .expect_err("a script cache that cannot be written must stop the step"),
                    OPTIMISE_CACHE_DIR,
                ),
                "dlt" => {
                    let with: Value = serde_yaml::from_str(
                        "source: {client: {base_url: 'https://api.example.org/'}, resources: [r]}\nout: out.jsonl",
                    )
                    .unwrap();
                    (
                        Dlt.run(&with, &ctx)
                            .expect_err("a script cache that cannot be written must stop the step"),
                        DLT_CACHE_DIR,
                    )
                }
                "frictionless_validate" => {
                    let with: Value = serde_yaml::from_str("descriptor: datapackage.json").unwrap();
                    (
                        FrictionlessValidate
                            .run(&with, &ctx)
                            .expect_err("a script cache that cannot be written must stop the step"),
                        FRICTIONLESS_VALIDATE_CACHE_DIR,
                    )
                }
                other => panic!("no operator called `{other}` to drive"),
            };
            let msg = err.to_string();
            assert!(
                msg.contains(cache_dir),
                "the refusal names the cache it could not write: {msg}"
            );
            return;
        }

        // The parent half: trap the cache two ways per operator and re-run this one
        // test under each.
        //
        // `arcform-op-<name>-1.0.0` as a regular FILE blocks `create_dir_all`; as a
        // directory holding a DIRECTORY called `<name>.py`, it lets the directory be
        // created and blocks the write instead.
        //
        // `--exact` matches the test's FULL path, so the module prefix is not optional.
        // Getting it wrong does not fail — libtest runs zero tests and exits 0 — which
        // is why the assertion below reads what the child REPORTED and not only how it
        // exited. A child that ran nothing is not a child that passed.
        const CHILD: &str = "operator::tests::a_script_cache_that_cannot_be_written_stops_the_step";

        for (operator, cache_dir, script) in [
            ("umap_project", UMAP_PROJECT_CACHE_DIR, "umap_project.py"),
            ("text_embed", TEXT_EMBED_CACHE_DIR, "text_embed.py"),
            ("splink", SPLINK_CACHE_DIR, "splink.py"),
            ("ydf", YDF_CACHE_DIR, YDF_SCRIPT_FILE),
            ("forecast", FORECAST_CACHE_DIR, "forecast.py"),
            ("recommend", RECOMMEND_CACHE_DIR, "recommend.py"),
            ("optimise", OPTIMISE_CACHE_DIR, "optimise.py"),
            ("dlt", DLT_CACHE_DIR, DLT_SCRIPT_FILE),
            (
                "frictionless_validate",
                FRICTIONLESS_VALIDATE_CACHE_DIR,
                "frictionless_validate.py",
            ),
        ] {
            let block_the_directory = tempfile::tempdir().unwrap();
            std::fs::write(block_the_directory.path().join(cache_dir), b"in the way").unwrap();

            let block_the_write = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(block_the_write.path().join(cache_dir).join(script)).unwrap();

            for trap in [block_the_directory.path(), block_the_write.path()] {
                let out = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([CHILD, "--exact", "--nocapture"])
                    .env("TMPDIR", trap)
                    .env("ARC_SCRIPT_CACHE_TRAP", operator)
                    .output()
                    .expect("re-run this test binary");
                let said = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                assert!(
                    said.contains("1 passed"),
                    "the child has to have RUN this test, not merely exited 0 — a filter \
                     that matches nothing reports `0 passed` and exits 0. {operator} at \
                     trap {}:\n{said}",
                    trap.display(),
                );
                assert!(
                    out.status.success(),
                    "with {operator}'s script cache trapped at {}, materialising must \
                     fail and the step must stop:\n{said}",
                    trap.display(),
                );
            }
        }
    }

    /// The reproducibility contract, read off the frozen bytes `op@1` addresses: the
    /// seed is in the script, and the script consults no credential and imports no
    /// HTTP client — so a run's cost is the machine it runs on.
    #[test]
    fn umap_project_script_pins_its_seed_and_reads_no_credentials() {
        assert!(
            UMAP_PROJECT_PY.contains("SEED = 42"),
            "the seed is frozen into the script, not exposed in `with:`"
        );
        assert!(
            UMAP_PROJECT_PY.contains("random_state=SEED"),
            "the seed has to reach the projection, or two runs diverge"
        );
        for forbidden in [
            "os.getenv",
            "environ.get",
            "import requests",
            "import urllib",
            "import httpx",
            "import socket",
        ] {
            assert!(
                !UMAP_PROJECT_PY.contains(forbidden),
                "umap_project.py must not carry `{forbidden}`: the step reads no key \
                 and opens no socket"
            );
        }
    }

    /// [`UMAP_METRICS`] is the one place the authoring schema's `enum` (`with_schema`)
    /// and this operator's `validate` both read from — those two cannot disagree with
    /// each other. What they COULD still disagree with is the frozen script's own
    /// tuple, which is a separate literal in a different language: narrowing one side
    /// without the other lets a manifest validate a metric the script's argparse then
    /// refuses (or the reverse — a manifest refused for a metric the script would
    /// have accepted). Parsed out of the embedded bytes `op@1` addresses rather than
    /// copied by hand, so that divergence reddens here instead of an hour into a run.
    #[test]
    fn umap_project_metrics_list_agrees_with_the_script() {
        // ANCHORED AT THE START OF A LINE, not merely found anywhere. A bare
        // `.find("METRICS = (")` takes the first SUBSTRING, so a comment line above
        // the real tuple reads as the tuple — `# UMAP_METRICS = ("euclidean",)` above
        // it defeated this assertion entirely — and so does the string
        // `UMAP_METRICS = (` itself, which contains the needle. A pin at the shape of
        // the source is not a pin at what the source does, and a source-text scan
        // cannot see through indirection; anchoring is the cheapest thing that makes
        // this one read the definition rather than a mention of it.
        let needle = "\nMETRICS = (";
        let start = UMAP_PROJECT_PY
            .find(needle)
            .expect("umap_project.py must define METRICS = (...) at the start of a line")
            + needle.len();
        assert!(
            UMAP_PROJECT_PY[start..].find(needle).is_none(),
            "umap_project.py defines METRICS more than once at line start; this \
             assertion would silently pin whichever came first"
        );
        let end = UMAP_PROJECT_PY[start..]
            .find(')')
            .expect("the METRICS tuple must close")
            + start;
        let script_metrics: Vec<&str> = UMAP_PROJECT_PY[start..end]
            .split(',')
            .map(|s| s.trim().trim_matches('"'))
            .filter(|s| !s.is_empty())
            .collect();
        assert_eq!(
            script_metrics,
            UMAP_METRICS.to_vec(),
            "umap_project.py's METRICS tuple has diverged from UMAP_METRICS in \
             src/operator.rs, which the authoring schema's `enum` and this \
             operator's `validate` both read from"
        );
    }

    /// The authoring schema's `metric` enum must BE [`UMAP_METRICS`], not merely
    /// resemble it.
    ///
    /// [`umap_project_metrics_list_agrees_with_the_script`] pins the frozen script's
    /// tuple against that constant. Nothing pinned the third reader. Replacing
    /// `"enum": UMAP_METRICS` with a hand-written literal, or deleting the key
    /// outright, left the whole workspace green — and this schema is what `arc mcp`'s
    /// `operator_describe` emits, so an authoring client would offer a metric set
    /// that the operator's own validation then refuses.
    #[test]
    fn umap_project_schema_enum_is_the_metrics_constant() {
        let schema = with_schema("umap_project").expect("umap_project has a with: schema");
        let declared = schema["properties"]["metric"]["enum"]
            .as_array()
            .expect("the metric property must declare an enum, or a manifest can name anything");
        let declared: Vec<&str> = declared.iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(
            declared,
            UMAP_METRICS.to_vec(),
            "the authoring schema's metric enum has diverged from UMAP_METRICS, which \
             the operator's own validation reads from"
        );
    }

    /// The `neighbors` schema states the bound the input's row count sets, twice: as
    /// `x-at-most`, which a program reads to work the bound out on a table without a
    /// copy of the rule, and in the description, which editor completion and
    /// `operator_describe` show a person. Both say the bound applies to the default as
    /// well, so an unset value on a table of 10 rows reads as 9, not 15.
    #[test]
    fn umap_project_schema_states_the_neighbors_bound_and_the_default_rule() {
        let schema = with_schema("umap_project").expect("umap_project has a with: schema");
        let neighbors = &schema["properties"]["neighbors"];
        assert_eq!(
            neighbors["minimum"], 2,
            "the lower bound is UMAP's: {neighbors}"
        );
        assert_eq!(
            neighbors["default"], 15,
            "the default is the script's DEFAULT_NEIGHBORS: {neighbors}"
        );
        assert_eq!(
            neighbors["x-at-most"],
            serde_json::json!({ "rows_of": "input", "minus": 1, "bounds_default": true }),
            "the bound is a rule on the row count of the Parquet `input` names, and it \
             bounds the default: {neighbors}"
        );
        let described = neighbors["description"]
            .as_str()
            .expect("neighbors carries a description");
        for said in [
            "one below the input's row count",
            "refuses a value above that bound",
            "An unset value takes 15 or that bound, whichever is smaller",
        ] {
            assert!(
                described.contains(said),
                "the neighbors description must say {said:?} — an authoring client \
                 shows this string and never the README: {described}"
            );
        }
    }

    /// A Parquet of `rows` rows at `dir/name`, written by DuckDB in process.
    fn parquet_of_rows(dir: &Path, name: &str, rows: u64) -> PathBuf {
        let path = dir.join(name);
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "COPY (SELECT range AS id, range * 0.5 AS x FROM range({rows})) TO '{}' \
             (FORMAT parquet);",
            sql_lit(&path.display().to_string())
        ))
        .unwrap();
        path
    }

    fn umap_config_with_neighbors(neighbors: Option<u64>) -> UmapProjectConfig {
        UmapProjectConfig {
            input: "in.parquet".to_string(),
            columns: vec!["x".to_string()],
            out: "maps/out.parquet".to_string(),
            fit: Some("maps/fit.umap".to_string()),
            neighbors,
            min_dist: None,
            metric: None,
        }
    }

    /// The bound is one below the row count, exactly: on 48 rows 47 runs and 48 is
    /// refused, naming the value, the bound, the row count and the input.
    #[test]
    fn umap_project_refuses_neighbors_above_one_below_the_input_row_count() {
        let dir = tempfile::tempdir().unwrap();
        parquet_of_rows(dir.path(), "in.parquet", 48);

        umap_config_with_neighbors(Some(47))
            .refuse_neighbors_past_the_input(dir.path())
            .expect("47 is one below 48 rows, the bound itself, and runs");

        for asked in [48, 60] {
            let err = umap_config_with_neighbors(Some(asked))
                .refuse_neighbors_past_the_input(dir.path())
                .expect_err("a neighbors above one below the row count must be refused");
            let Error::ManifestValidation(said) = &err else {
                panic!("the refusal must be ManifestValidation, which is not retried: {err:?}");
            };
            assert!(
                said.contains(&format!(
                    "`neighbors: {asked}` is above 47, one below the 48 rows of in.parquet"
                )),
                "the refusal names the value, the bound, the row count and the input: {said}"
            );
        }
        assert!(
            !dir.path().join("maps").exists(),
            "the refusal writes nothing"
        );
    }

    /// An unset `neighbors` is not counted against the input: on 10 rows it runs, and
    /// the script's clamp gives it 9. And an input that cannot be read is left to the
    /// script, which fails naming it.
    #[test]
    fn umap_project_leaves_an_unset_neighbors_and_an_unreadable_input_to_the_script() {
        let dir = tempfile::tempdir().unwrap();
        parquet_of_rows(dir.path(), "in.parquet", 10);
        umap_config_with_neighbors(None)
            .refuse_neighbors_past_the_input(dir.path())
            .expect("an unset neighbors is never refused for the row count");

        let absent = tempfile::tempdir().unwrap();
        umap_config_with_neighbors(Some(200))
            .refuse_neighbors_past_the_input(absent.path())
            .expect("an input arc cannot read is the script's to refuse, not this check's");
    }

    // ── text_embed ───────────────────────────────────────────────────────────

    /// The EXTENSION is an INPUT, recorded beside the corpus rather than installed —
    /// this is what puts the Protocol's dependency on one particular build of the
    /// embedder into the graph. It decides what a vector is, so swapping it has to
    /// re-run the embedding exactly as swapping the corpus does.
    #[test]
    fn text_embed_declares_the_extension_as_a_read_beside_the_corpus() {
        let with: Value = serde_yaml::from_str(
            "input: build/corpus.parquet\ntext_column: description\nextension: vendor/subtoken.duckdb_extension\nout: build/embedded.parquet",
        )
        .unwrap();
        let assets = assets_for("text_embed", Some(&with)).unwrap();
        assert_eq!(
            assets.reads,
            vec!["build/corpus.parquet", "vendor/subtoken.duckdb_extension"]
        );
        assert_eq!(assets.produces, vec!["build/embedded.parquet"]);
        assert_eq!(
            assets.kinds.get("vendor/subtoken.duckdb_extension"),
            Some(&crate::asset_kind::AssetKind::File),
            "the extension is one file, hashed for staleness like the corpus"
        );
        assert_eq!(
            assets.kinds.get("build/corpus.parquet"),
            Some(&crate::asset_kind::AssetKind::File)
        );
        assert_eq!(
            assets.kinds.get("build/embedded.parquet"),
            Some(&crate::asset_kind::AssetKind::File)
        );
    }

    /// The model directory is OPTIONAL and, when declared, is a read like any other —
    /// so editing a file inside it re-runs the step rather than leaving a check that
    /// passed against bytes that are no longer there.
    #[test]
    fn text_embed_records_a_declared_model_as_a_directory_read_and_omits_it_otherwise() {
        let base = "input: c.parquet\ntext_column: description\nextension: e.ext\nout: o.parquet\n";
        let without: Value = serde_yaml::from_str(base).unwrap();
        assert_eq!(
            assets_for("text_embed", Some(&without)).unwrap().reads,
            vec!["c.parquet", "e.ext"],
            "no model declared means no model asset — the weights are in the extension"
        );

        let with: Value = serde_yaml::from_str(&format!(
            "{base}model: models/potion\nmodel_release: minishlab/potion-base-8M@abcdef"
        ))
        .unwrap();
        let assets = assets_for("text_embed", Some(&with)).unwrap();
        assert_eq!(assets.reads, vec!["c.parquet", "e.ext", "models/potion"]);
        assert_eq!(
            assets.kinds.get("models/potion"),
            Some(&crate::asset_kind::AssetKind::Directory),
            "a declared model is a directory, so staleness hashes what is in it"
        );
    }

    /// `model:` and `model_release:` are two halves of one check — the extension
    /// hashes the release identity together with the files, so a directory without a
    /// release names bytes whose address cannot be computed, and a release without a
    /// directory names an address with nothing to compute it from. Either alone is a
    /// check that silently does not happen, which is why it is refused at load.
    #[test]
    fn text_embed_refuses_half_a_model_declaration() {
        let base = "input: c.parquet\ntext_column: description\nextension: e.ext\nout: o.parquet\n";
        for half in [
            "model: models/potion",
            "model_release: minishlab/potion-base-8M@abcdef",
        ] {
            let with: Value = serde_yaml::from_str(&format!("{base}{half}")).unwrap();
            let err = assets_for("text_embed", Some(&with)).expect_err(&format!(
                "`{half}` alone checks nothing and must be refused"
            ));
            assert!(
                err.to_string().contains("Set both, or neither"),
                "the refusal says what to do about it: {err}"
            );
        }
        let both: Value = serde_yaml::from_str(&format!(
            "{base}model: models/potion\nmodel_release: minishlab/potion-base-8M@abcdef"
        ))
        .unwrap();
        assert!(
            assets_for("text_embed", Some(&both)).is_ok(),
            "both halves together are the point of the fields and must load"
        );
    }

    #[test]
    fn text_embed_rejects_bad_config() {
        for missing in [
            "text_column: t\nextension: e\nout: o",
            "input: i\nextension: e\nout: o",
            "input: i\ntext_column: t\nout: o",
            "input: i\ntext_column: t\nextension: e",
        ] {
            let with: Value = serde_yaml::from_str(missing).unwrap();
            assert!(
                assets_for("text_embed", Some(&with)).is_err(),
                "a `with:` block missing a required field must not load: {missing}"
            );
        }
        let bogus: Value =
            serde_yaml::from_str("input: i\ntext_column: t\nextension: e\nout: o\nbogus: 1")
                .unwrap();
        assert!(assets_for("text_embed", Some(&bogus)).is_err());
    }

    /// `vector_column:` names the column the vectors land in, so a blank one names
    /// nothing. Refused at load rather than by DuckDB's parser inside the script.
    #[test]
    fn text_embed_refuses_a_vector_column_that_is_not_a_name() {
        let base = "input: i\ntext_column: t\nextension: e\nout: o\n";
        for blank in ["vector_column: \"\"", "vector_column: \"   \""] {
            let with: Value = serde_yaml::from_str(&format!("{base}{blank}")).unwrap();
            let err = assets_for("text_embed", Some(&with))
                .expect_err(&format!("`{blank}` names no column and must be refused"));
            assert!(
                err.to_string().contains("is blank"),
                "the refusal says what is wrong with it: {err}"
            );
        }
        let named: Value =
            serde_yaml::from_str(&format!("{base}vector_column: title_vector")).unwrap();
        assert!(
            assets_for("text_embed", Some(&named)).is_ok(),
            "a named vector column is the point of the field and must load"
        );
    }

    /// An unset `vector_column` is OMITTED from the argv entirely, so the frozen
    /// script's own default stays the single place it is written down.
    #[test]
    fn text_embed_args_omit_the_vector_column_the_manifest_did_not_set() {
        assert_eq!(
            text_embed_args("c.parquet", "description", "e.ext", "o.parquet", None, None),
            vec![
                "--input",
                "c.parquet",
                "--text-column",
                "description",
                "--extension",
                "e.ext",
                "--out",
                "o.parquet"
            ],
        );
    }

    #[test]
    fn text_embed_args_pass_the_vector_column_through() {
        assert_eq!(
            text_embed_args(
                "c.parquet",
                "description",
                "e.ext",
                "o.parquet",
                Some("title_vector"),
                None
            ),
            vec![
                "--input",
                "c.parquet",
                "--text-column",
                "description",
                "--extension",
                "e.ext",
                "--out",
                "o.parquet",
                "--vector-column",
                "title_vector"
            ],
        );
    }

    /// An undeclared model is OMITTED from the argv entirely rather than passed as an
    /// empty string — the script's model check is skipped by its absence, and a blank
    /// path would be a directory it went looking for and did not find.
    #[test]
    fn text_embed_args_carry_the_model_declaration_only_when_there_is_one() {
        let release = "minishlab/potion-base-8M@bf8b056651a2c21b8d2565580b8569da283cab23";
        assert_eq!(
            text_embed_args(
                "c.parquet",
                "description",
                "e.ext",
                "o.parquet",
                None,
                Some(("models/potion", release))
            ),
            vec![
                "--input",
                "c.parquet",
                "--text-column",
                "description",
                "--extension",
                "e.ext",
                "--out",
                "o.parquet",
                "--model",
                "models/potion",
                "--model-release",
                release
            ],
        );
        assert!(
            !text_embed_args("c.parquet", "description", "e.ext", "o.parquet", None, None)
                .iter()
                .any(|a| a == "--model" || a == "--model-release"),
            "no declaration means neither flag reaches the script"
        );
    }

    /// The check answers with the path that is absent, because that path is the
    /// message: the fix is to run the step that puts it there.
    #[test]
    fn missing_model_part_names_the_file_that_is_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let model = tmp.path().join("model");
        assert_eq!(
            missing_model_part(&model),
            Some(model.clone()),
            "a model directory that was never fetched is named by its own path"
        );

        std::fs::create_dir_all(&model).unwrap();
        std::fs::write(model.join("tokenizer.json"), "{}").unwrap();
        assert_eq!(
            missing_model_part(&model),
            Some(model.join("model.safetensors")),
            "a half-extracted model names the file that did not arrive"
        );

        std::fs::write(model.join("model.safetensors"), b"\0").unwrap();
        assert_eq!(
            missing_model_part(&model),
            Some(model.join("config.json")),
            "the weights and the tokenizer are not enough: the extension's model \
             address is computed over three files, and two of them cannot reproduce it"
        );

        std::fs::write(model.join("config.json"), "{}").unwrap();
        assert_eq!(
            missing_model_part(&model),
            None,
            "all three parts present — nothing is missing"
        );

        std::fs::remove_file(model.join("tokenizer.json")).unwrap();
        assert_eq!(
            missing_model_part(&model),
            Some(model.join("tokenizer.json")),
            "the tokenizer is checked too, not just the weights"
        );

        // A `model:` that is there but is NOT a directory passes this check and is
        // left to the script to read. The directory layout is the operator's
        // contract; a caller pointing at something else gets the script's reading of
        // it rather than a guess made here about what it should have contained.
        let single_file = tmp.path().join("model.bin");
        std::fs::write(&single_file, b"\0").unwrap();
        assert_eq!(
            missing_model_part(&single_file),
            None,
            "a model path that exists and is not a directory is not this check's to \
             refuse"
        );
    }

    /// Without a `uv` on PATH: the step refuses on the missing extension and never
    /// gets as far as anything that could be mistaken for a fetch or an install.
    #[test]
    fn text_embed_refuses_a_missing_extension_before_it_spawns_uv() {
        let tmp = tempfile::tempdir().unwrap();
        let env = HashMap::new();
        let ctx = test_ctx(tmp.path(), &env);
        let with: Value = serde_yaml::from_str(
            "input: corpus.parquet\ntext_column: description\nextension: vendor/subtoken.duckdb_extension\nout: build/embedded.parquet",
        )
        .unwrap();
        let err = TextEmbed
            .run(&with, &ctx)
            .expect_err("an extension that is not on disk must stop the step");
        assert!(
            matches!(err, Error::StepExecution { .. }),
            "a missing extension is deterministic, so it must be the NON-retryable \
             kind rather than a StepFailed the engine would back off and re-attempt: \
             {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("vendor/subtoken.duckdb_extension"),
            "the refusal names the declared extension: {msg}"
        );
        assert!(
            msg.contains("does not download one"),
            "the refusal says the artifact is the Protocol's job, not the operator's: \
             {msg}"
        );
        assert!(
            msg.contains("does not install one from a registry"),
            "an extension has a second way to arrive by itself, and the refusal has \
             to close that one too: {msg}"
        );
    }

    /// A DECLARED model that cannot reproduce the extension's address stops the step
    /// before `uv`, naming the file that makes it impossible. The alternative — going
    /// ahead and reporting that the address did not match — is true and useless: the
    /// reader cannot tell a wrong model from an incomplete directory.
    #[test]
    fn text_embed_refuses_a_model_directory_that_cannot_reproduce_the_address() {
        let tmp = tempfile::tempdir().unwrap();
        let env = HashMap::new();
        let ctx = test_ctx(tmp.path(), &env);
        std::fs::write(tmp.path().join("subtoken.ext"), b"not real").unwrap();
        let model = tmp.path().join("models/potion");
        std::fs::create_dir_all(&model).unwrap();
        // The two files the operator used to want, and one short of what the address
        // is computed over.
        std::fs::write(model.join("tokenizer.json"), "{}").unwrap();
        std::fs::write(model.join("model.safetensors"), b"\0").unwrap();
        let with: Value = serde_yaml::from_str(
            "input: corpus.parquet\ntext_column: description\nextension: subtoken.ext\nout: build/embedded.parquet\nmodel: models/potion\nmodel_release: minishlab/potion-base-8M@abcdef",
        )
        .unwrap();
        let err = TextEmbed
            .run(&with, &ctx)
            .expect_err("a model directory one file short must stop the step");
        let msg = err.to_string();
        assert!(
            msg.contains("config.json"),
            "the refusal names the file that is missing, not merely that a check \
             failed: {msg}"
        );
        assert!(
            msg.contains("models/potion"),
            "the refusal names the declared model: {msg}"
        );
    }

    /// What is handed to `uv`, decided without spawning it — the same check the
    /// projection gets, for the same reason.
    ///
    /// `vector_column:` is set here, to a name distinct from every other string in
    /// this manifest, for the same reason the projection's three knobs are set to
    /// distinct values in its own version of this test: `text_embed_args_*` already
    /// proves the pure builder emits `--vector-column` when handed one directly, but
    /// nothing before this test drove `cfg.vector_column.as_deref()` at the call site
    /// in `text_embed_invocation` — a manifest that never sets it cannot tell
    /// "threaded" from "silently dropped" in the resulting argv.
    #[test]
    fn text_embed_invocation_materialises_the_frozen_script_and_names_it() {
        let tmp = tempfile::tempdir().unwrap();
        let model = tmp.path().join("models/potion");
        std::fs::create_dir_all(&model).unwrap();
        for part in MODEL_PARTS {
            std::fs::write(model.join(part), b"not a real model").unwrap();
        }
        let extension = tmp.path().join("vendor/subtoken.duckdb_extension");
        std::fs::create_dir_all(extension.parent().unwrap()).unwrap();
        std::fs::write(&extension, b"not a real extension").unwrap();
        let release = "minishlab/potion-base-8M@bf8b056651a2c21b8d2565580b8569da283cab23";
        let with: Value = serde_yaml::from_str(&format!(
            "input: build/corpus.parquet\ntext_column: description\nextension: vendor/subtoken.duckdb_extension\nout: build/embedded.parquet\nvector_column: description_vector\nmodel: models/potion\nmodel_release: {release}"
        ))
        .unwrap();
        let cfg = TextEmbedConfig::parse(&with).unwrap();
        let args =
            text_embed_invocation(&cfg, tmp.path()).expect("a complete declaration proceeds");

        assert_eq!(args[0], "run");
        assert_eq!(args[1], "--script");
        let script = std::path::Path::new(&args[2]);
        assert_eq!(
            std::fs::read_to_string(script).unwrap(),
            TEXT_EMBED_PY,
            "`op@1` addresses the embedded bytes: what lands on disk is what is \
             compiled in, not a script found by path"
        );
        assert_eq!(
            &args[3..],
            [
                "--input",
                &tmp.path()
                    .join("build/corpus.parquet")
                    .display()
                    .to_string(),
                "--text-column",
                "description",
                "--extension",
                &extension.display().to_string(),
                "--out",
                &tmp.path()
                    .join("build/embedded.parquet")
                    .display()
                    .to_string(),
                "--vector-column",
                "description_vector",
                "--model",
                &model.display().to_string(),
                "--model-release",
                release,
            ],
            "every path reaches the script resolved against the protocol directory, \
             and `vector_column:` reaches the invocation with the name the manifest \
             set — not just the name `text_embed_args` would emit if handed it \
             directly"
        );
    }

    /// The step reads no credential and opens no socket — the same scan the
    /// projection gets, over the bytes `op@1` addresses.
    #[test]
    fn text_embed_script_reads_no_credentials() {
        for forbidden in [
            "os.getenv",
            "environ.get",
            "environ[\"OPENAI",
            "import requests",
            "import urllib",
            "import httpx",
            "import socket",
        ] {
            assert!(
                !TEXT_EMBED_PY.contains(forbidden),
                "text_embed.py must not carry `{forbidden}`: the step reads no key \
                 and opens no socket"
            );
        }
    }

    /// This operator is a stopgap and its own source has to say so, naming where the
    /// capability is going — otherwise the next person to read it hardens a temporary
    /// arrangement, which is how a second implementation of one capability becomes
    /// permanent.
    ///
    /// A string assertion, deliberately: the thing being pinned IS text, and deleting
    /// the notice while keeping the operator is exactly the change this has to catch.
    ///
    /// SCOPED TO THE OPENING OF THE DOCSTRING, not to the file, and that is the whole
    /// difference between this test and a test that cannot fail. An assertion over the
    /// whole file was GREEN with the notice deleted — measured 2026-08-24 by deleting
    /// it — because `DuckDB extension` also occurs further down, in the paragraph
    /// about the implementation order that the notice happens to sit above. What is
    /// asserted here is that a reader opening this file meets the warning before
    /// anything else, which is the only form of it that does any work.
    #[test]
    fn text_embed_marks_itself_provisional_and_names_where_it_is_going() {
        let docstring = TEXT_EMBED_PY
            .split("\"\"\"")
            .nth(1)
            .expect("text_embed.py opens with a module docstring");
        let notice = docstring.lines().take(8).collect::<Vec<_>>().join("\n");
        assert!(
            notice.contains("PROVISIONAL"),
            "text_embed.py must open by announcing that it is a stopgap:\n{notice}"
        );
        assert!(
            notice.contains("DuckDB embedding extension"),
            "the notice must name the DuckDB embedding extension as where this \
             capability is going, not merely say it is temporary:\n{notice}"
        );
        assert!(
            notice.contains("DELETED"),
            "the notice must say the operator goes away rather than being ported:\n\
             {notice}"
        );
    }

    // ── finetype_validate ───────────────────────────────────────────────────

    #[test]
    fn finetype_validate_is_in_catalog_and_versioned() {
        assert!(resolve("finetype_validate").is_ok());
        assert!(resolve("finetype_validate@1").is_ok());
        assert!(resolve("finetype_validate@^1.0").is_ok());
        assert!(resolve("finetype_validate@2").is_err()); // version not satisfied
    }

    #[test]
    fn finetype_validate_declares_reads_and_no_produces() {
        // Gate: reads [parquet, schema] (parquet first → downstream of its producer),
        // produces nothing (check-only leaves the terminal Parquet byte-identical).
        let with: Value = serde_yaml::from_str(
            "parquet: build/edgar_gleif.parquet\nschema: schema.finetype.json",
        )
        .unwrap();
        let a = assets_for("finetype_validate", Some(&with)).unwrap();
        assert_eq!(
            a.reads,
            vec![
                "build/edgar_gleif.parquet".to_string(),
                "schema.finetype.json".to_string(),
            ]
        );
        assert!(a.produces.is_empty());
    }

    #[test]
    fn finetype_validate_rejects_bad_config() {
        // missing required `schema`
        let no_schema: Value = serde_yaml::from_str("parquet: p.parquet").unwrap();
        assert!(assets_for("finetype_validate", Some(&no_schema)).is_err());
        // missing required `parquet`
        let no_parquet: Value = serde_yaml::from_str("schema: s.json").unwrap();
        assert!(assets_for("finetype_validate", Some(&no_parquet)).is_err());
        // unknown field rejected (deny_unknown_fields)
        let bogus: Value = serde_yaml::from_str("parquet: p\nschema: s\nbogus: 1").unwrap();
        assert!(assets_for("finetype_validate", Some(&bogus)).is_err());
    }

    /// A drift contract that was deleted or never written must fail the gate before
    /// DuckDB opens or the extension loads. The refusal is non-retryable (a missing file
    /// will still be missing on the next attempt) and names the path it looked at. No
    /// finetype extension is needed: the schema is checked before the extension is resolved.
    #[test]
    fn finetype_validate_fails_when_its_schema_file_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("a_directory.json")).unwrap();
        let env = HashMap::new();
        let ctx = test_ctx(dir.path(), &env);
        let op = resolve("finetype_validate").unwrap();

        for schema in ["schema.finetype.json", "a_directory.json"] {
            let with: Value =
                serde_yaml::from_str(&format!("parquet: build/data.parquet\nschema: {schema}"))
                    .unwrap();
            match op.run(&with, &ctx) {
                Err(Error::StepExecution { step, source }) => {
                    assert_eq!(step, "finetype_validate");
                    assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
                    let msg = source.to_string();
                    let expected = dir.path().join(schema).display().to_string();
                    assert!(msg.contains(&expected), "must name {expected}; got:\n{msg}");
                    assert!(
                        msg.contains(&dir.path().display().to_string()),
                        "must name the Protocol folder; got:\n{msg}"
                    );
                }
                other => panic!(
                    "{schema}: expected a non-retryable StepExecution, got {:?}",
                    other.map(|_| ())
                ),
            }
        }
    }

    /// The finetype DuckDB extension the in-engine gate LOADs, or `None` to skip.
    ///
    /// `ci.yml` stages the extension pinned by `FINETYPE_EXT_VERSION`, release.yml the
    /// community build, and both set `ARCFORM_REQUIRE_FINETYPE_EXT=1`. With that set a missing extension PANICS
    /// instead of skipping: a staging step that is deleted, renamed or silently starts
    /// resolving nothing would otherwise turn every test below back into a skip, and a
    /// skip reads as `ok` to everything except a human counting the test summary.
    fn finetype_ext_or_skip() -> Option<String> {
        match std::env::var("FINETYPE_DUCKDB_EXT") {
            Ok(p) if std::path::Path::new(&p).exists() => Some(p),
            found => {
                assert!(
                    std::env::var_os("ARCFORM_REQUIRE_FINETYPE_EXT").is_none(),
                    "ARCFORM_REQUIRE_FINETYPE_EXT is set, so this run promised a staged \
                     finetype extension, but FINETYPE_DUCKDB_EXT is {found:?} — the \
                     staging step is gone or points at nothing"
                );
                eprintln!("skipping finetype_validate: FINETYPE_DUCKDB_EXT unset or missing");
                None
            }
        }
    }

    /// Write a Parquet from a `SELECT` and return its path — the gate reads Parquet via
    /// `read_parquet`, so the fixtures are materialised by DuckDB itself.
    fn write_parquet(dir: &Path, name: &str, select: &str) -> PathBuf {
        let path = dir.join(name);
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "COPY ({select}) TO '{}' (FORMAT parquet);",
            sql_lit(&path.display().to_string())
        ))
        .unwrap();
        path
    }

    /// Run `finetype_validate` over `parquet` against `schema`, returning the stderr the
    /// runner surfaces (`StepFailed.stderr`, which is what `Error`'s Display prints) or
    /// the `StepOutput` of a clean run.
    fn run_validate(
        dir: &Path,
        ext: &str,
        parquet: &str,
        schema: &str,
    ) -> std::result::Result<StepOutput, String> {
        let env = HashMap::new();
        let ctx = test_ctx(dir, &env);
        let op = resolve("finetype_validate").unwrap();
        let with: Value = serde_yaml::from_str(&format!(
            "parquet: {parquet}\nschema: {schema}\nextension: {ext}"
        ))
        .unwrap();
        match op.run(&with, &ctx) {
            Ok(out) => Ok(out),
            Err(Error::StepFailed { stderr, .. }) => Err(stderr),
            other => panic!("expected Ok or StepFailed, got {:?}", other.map(|_| ())),
        }
    }

    /// A minimal Parquet + a JSON Schema it satisfies, then a schema it violates — the
    /// two halves of the in-engine gate. Needs the built finetype DuckDB extension: the
    /// verify harness exports `FINETYPE_DUCKDB_EXT` to point at it; if it is unset or
    /// absent (e.g. CI without the extension) the test SKIPS rather than false-fails.
    #[test]
    fn finetype_validate_passes_clean_and_fails_on_drift() {
        let Some(ext) = finetype_ext_or_skip() else {
            return;
        };

        let dir = tempfile::tempdir().unwrap();
        // Build a tiny Parquet with one column `code` holding two 2-letter values — the
        // gate reads Parquet via `read_parquet`, so materialise it with DuckDB itself.
        let parquet = dir.path().join("data.parquet");
        {
            let conn = crate::scratch_duckdb::open_in_memory().unwrap();
            conn.execute_batch(&format!(
                "COPY (SELECT 'US' AS code UNION ALL SELECT 'GB') TO '{}' (FORMAT parquet);",
                sql_lit(&parquet.display().to_string())
            ))
            .unwrap();
        }
        // PASS schema: a closed enum containing BOTH values — 0 rejects.
        std::fs::write(
            dir.path().join("pass.json"),
            r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","properties":{"code":{"type":"string","minLength":2,"maxLength":2,"enum":["US","GB"]}}}"#,
        )
        .unwrap();
        // DRIFT schema: a closed enum that does NOT contain "GB" — the second row
        // violates it, so finetype_validate reports a reject and the gate must fail closed.
        std::fs::write(
            dir.path().join("drift.json"),
            r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","properties":{"code":{"type":"string","enum":["US"]}}}"#,
        )
        .unwrap();

        // Wire the extension through the per-step `extension:` config field — the same
        // resolution path the env var feeds, without mutating process-global env.
        let ext_yaml = format!("\nextension: {}", ext);
        let env = HashMap::new();
        let ctx = test_ctx(dir.path(), &env);
        let op = resolve("finetype_validate").unwrap();

        let pass_with: Value = serde_yaml::from_str(&format!(
            "parquet: data.parquet\nschema: pass.json{ext_yaml}"
        ))
        .unwrap();
        match op.run(&pass_with, &ctx) {
            Ok(_) => {} // clean → gate passes
            other => panic!("clean validate should pass, got {:?}", other.map(|_| ())),
        }

        let drift_with: Value = serde_yaml::from_str(&format!(
            "parquet: data.parquet\nschema: drift.json{ext_yaml}"
        ))
        .unwrap();
        match op.run(&drift_with, &ctx) {
            // Fail-closed: a row violates the contract → rejects > 0 → StepFailed.
            Err(Error::StepFailed { .. }) => {}
            other => panic!("drift must fail the gate, got {:?}", other.map(|_| ())),
        }
    }

    /// A real refusal, end to end, asserted on the stderr the runner surfaces — not on
    /// what a formatting function returns.
    ///
    /// The fixture has TWO columns and only one of them drifts, so the assertions pin
    /// WHICH column is named and WHICH value is quoted, rather than that some name and
    /// some value are present. A sample drawn from the wrong column reddens this on both
    /// halves: the drifted value goes missing and the clean column's value appears.
    ///
    /// It runs the accepting schema FIRST and requires it to pass. Without that pairing
    /// the whole test is satisfied by a validator that refuses every run for the wrong
    /// reason.
    #[test]
    fn finetype_validate_drift_names_the_column_the_clause_and_the_value() {
        let Some(ext) = finetype_ext_or_skip() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        write_parquet(
            dir.path(),
            "data.parquet",
            "SELECT * FROM (VALUES \
               ('ISSUED', 'Acme Holdings'), \
               ('ISSUED', 'Beta Trading'), \
               ('PENDING_ARCHIVAL', 'Globex Systems')) t(reg_status, legal_name)",
        );
        // Accepting contract: the enum lists both statuses, the name is unconstrained
        // beyond a length floor. Zero rejects.
        std::fs::write(
            dir.path().join("pass.json"),
            r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","properties":{
                 "reg_status":{"type":"string","enum":["ISSUED","PENDING_ARCHIVAL"]},
                 "legal_name":{"type":"string","minLength":1}}}"#,
        )
        .unwrap();
        // The same contract with ONE value dropped from the enum — the shape of the
        // real drift: a live upstream status the committed enum never listed.
        std::fs::write(
            dir.path().join("drift.json"),
            r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","properties":{
                 "reg_status":{"type":"string","enum":["ISSUED"]},
                 "legal_name":{"type":"string","minLength":1}}}"#,
        )
        .unwrap();

        // The pairing: the accepting run must pass, and pass SILENTLY — no new
        // output on the happy path, same empty StepOutput as before. Without it a
        // validator that refuses every run satisfies everything below.
        let clean = run_validate(dir.path(), &ext, "data.parquet", "pass.json")
            .expect("the accepting contract must pass");
        // Two assertions, not one conjunction: `&&` folded to `||` is a real mutation
        // of this line, and it leaves an assertion that passes when either half holds.
        assert!(
            clean.stderr.is_empty(),
            "a passing validate run writes no stderr, got {clean:?}"
        );
        assert!(
            clean.stdout.is_none(),
            "a passing validate run writes no stdout, got {clean:?}"
        );

        let stderr = run_validate(dir.path(), &ext, "data.parquet", "drift.json")
            .expect_err("the drifted contract must refuse");

        assert!(
            stderr.contains("reg_status"),
            "the refusal must name the drifted column; got:\n{stderr}"
        );
        assert!(
            stderr.contains("PENDING_ARCHIVAL"),
            "the refusal must quote the offending value; got:\n{stderr}"
        );
        assert!(
            stderr.contains("[enum]"),
            "the refusal must name the clause the value failed; got:\n{stderr}"
        );
        // Value, the rows carrying it, and the clause as ONE rendered unit — three
        // separate `contains` would be satisfied by three facts about three
        // different columns.
        assert!(
            stderr.contains("'PENDING_ARCHIVAL' ×1 [enum]"),
            "the value, its row count and its clause belong together; got:\n{stderr}"
        );
        assert!(
            stderr.contains("1/3 row(s) reject"),
            "the refusal must retain the rejecting-row count; got:\n{stderr}"
        );
        assert!(
            stderr.contains("1 of 1 distinct"),
            "the refusal must say how many distinct offenders it found; got:\n{stderr}"
        );
        // Nothing was cut here, so nothing may claim it was — the truncation notice
        // has to track the truncation rather than always print.
        assert!(
            !stderr.contains("list cut"),
            "a complete list must not be announced as cut; got:\n{stderr}"
        );
        // The clean column and its values are the control. A sample that draws from
        // the wrong column, or a message that names every column rather than the
        // offenders, trips one of these.
        assert!(
            !stderr.contains("legal_name"),
            "the refusal must not name a column that did not drift; got:\n{stderr}"
        );
        assert!(
            !stderr.contains("Globex"),
            "the refusal must not quote a value from a column that did not drift; \
             got:\n{stderr}"
        );
    }

    /// A column where EVERY row rejects prints a bounded list and says so.
    ///
    /// Twelve distinct values all violate `maxLength: 2`. The refusal must show the
    /// five the bound allows, name the total it cut from, and leave the other seven
    /// out — an unbounded sample would put the whole column into a step error.
    #[test]
    fn finetype_validate_drift_sample_is_bounded_and_says_it_was_cut() {
        let Some(ext) = finetype_ext_or_skip() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        write_parquet(
            dir.path(),
            "wide.parquet",
            "SELECT 'v' || lpad(i::VARCHAR, 2, '0') AS token FROM range(1, 13) t(i)",
        );
        std::fs::write(
            dir.path().join("short.json"),
            r#"{"$schema":"https://json-schema.org/draft/2020-12/schema",
                "properties":{"token":{"type":"string","maxLength":2}}}"#,
        )
        .unwrap();

        let stderr = run_validate(dir.path(), &ext, "wide.parquet", "short.json")
            .expect_err("every row violates maxLength, so the gate must refuse");

        let shown = (1..=12)
            .filter(|i| stderr.contains(&format!("'v{i:02}'")))
            .count();
        assert_eq!(
            shown, DRIFT_SAMPLE_LIMIT,
            "the sample is bounded at {DRIFT_SAMPLE_LIMIT} distinct values, {shown} \
             appeared; got:\n{stderr}"
        );
        assert!(
            stderr.contains("5 of 12 distinct"),
            "the reader must be told how many of the total were shown; got:\n{stderr}"
        );
        assert!(
            stderr.contains("list cut at the 5 shown"),
            "the reader must be told the list was cut; got:\n{stderr}"
        );
        assert!(
            stderr.contains("'v01' ×1 [max_length]"),
            "each sampled value carries its own row count and clause; got:\n{stderr}"
        );
        assert!(
            stderr.contains("[max_length]"),
            "the refusal must name the clause; got:\n{stderr}"
        );
        assert!(
            stderr.contains("12/12 row(s) reject"),
            "the rejecting-row count is retained alongside the bounded sample; \
             got:\n{stderr}"
        );
    }

    /// The other bound: how WIDE one value may print. A cell can hold a document, and
    /// five of those would be the same defect as printing the whole column.
    ///
    /// Two offending values, one exactly `DRIFT_VALUE_WIDTH` characters and one well
    /// over it. The first must print whole and the second must not, which is what
    /// separates "elide past the width" from "always elide" and from "never elide" —
    /// the three ways the comparison can be written.
    #[test]
    fn finetype_validate_elides_a_value_wider_than_the_display_bound() {
        let Some(ext) = finetype_ext_or_skip() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let exact = "a".repeat(DRIFT_VALUE_WIDTH);
        // Past BOTH bounds: the sampled-value width and the width of finetype_validate's own
        // message, which quotes the same cell back inside a sentence.
        let over = "b".repeat(DRIFT_VALUE_WIDTH + DRIFT_MESSAGE_WIDTH);
        write_parquet(
            dir.path(),
            "wide.parquet",
            &format!(
                "SELECT * FROM (VALUES (repeat('a', {})), (repeat('b', {}))) t(blob)",
                DRIFT_VALUE_WIDTH,
                DRIFT_VALUE_WIDTH + DRIFT_MESSAGE_WIDTH
            ),
        );
        std::fs::write(
            dir.path().join("short.json"),
            r#"{"$schema":"https://json-schema.org/draft/2020-12/schema",
                "properties":{"blob":{"type":"string","maxLength":2}}}"#,
        )
        .unwrap();

        let stderr = run_validate(dir.path(), &ext, "wide.parquet", "short.json")
            .expect_err("both values violate maxLength, so the gate must refuse");

        // At the width: printed whole, closing quote straight after the last
        // character. "Always elide" puts an ellipsis there instead.
        assert!(
            stderr.contains(&format!("'{exact}' ")),
            "a value exactly at the display bound prints whole; got:\n{stderr}"
        );
        // Past the width: the head, marked as cut, and the tail nowhere.
        assert!(
            stderr.contains(&format!("'{}…'", "b".repeat(DRIFT_VALUE_WIDTH))),
            "a value past the display bound is cut to the bound and marked; \
             got:\n{stderr}"
        );
        assert!(
            !stderr.contains(&over),
            "the whole over-wide value must not reach the message; got:\n{stderr}"
        );

        // Single over-wide row: guarantees the validator's own sample message quotes `over`
        // (independent of which row `any_value` picks) and is cut at `DRIFT_MESSAGE_WIDTH`.
        write_parquet(
            dir.path(),
            "single_over.parquet",
            &format!(
                "SELECT repeat('b', {}) AS blob",
                DRIFT_VALUE_WIDTH + DRIFT_MESSAGE_WIDTH
            ),
        );
        let single_stderr = run_validate(dir.path(), &ext, "single_over.parquet", "short.json")
            .expect_err("over-wide row violates maxLength, so the gate must refuse");
        assert!(
            single_stderr.contains(&format!("\"{}…", "b".repeat(DRIFT_MESSAGE_WIDTH - 1))),
            "the validator's own message is cut at its bound; got:\n{single_stderr}"
        );
        assert!(
            !single_stderr.contains(&over),
            "the whole over-wide value must not reach the message; got:\n{single_stderr}"
        );
    }

    /// `finetype_validate@1` honours JSON Schema `integer`/`number` types and numeric bounds,
    /// passing clean typed Parquet files and sampling out-of-range values with `[minimum]`.
    #[test]
    fn finetype_validate_enforces_numeric_json_schema_types_and_samples_offenders() {
        let Some(ext) = finetype_ext_or_skip() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        write_parquet(
            dir.path(),
            "clean.parquet",
            "SELECT * FROM (VALUES (1::BIGINT, 12.5::DOUBLE), (2::BIGINT, 0.0::DOUBLE)) t(vendor_id, fare)",
        );
        write_parquet(
            dir.path(),
            "drifted.parquet",
            "SELECT * FROM (VALUES (1::BIGINT, 12.5::DOUBLE), (2::BIGINT, -5.0::DOUBLE)) t(vendor_id, fare)",
        );
        std::fs::write(
            dir.path().join("numeric.json"),
            r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","properties":{
                 "vendor_id":{"type":"integer","minimum":1,"maximum":6},
                 "fare":{"type":"number","minimum":0}}}"#,
        )
        .unwrap();

        let clean = run_validate(dir.path(), &ext, "clean.parquet", "numeric.json")
            .expect("clean numeric Parquet must pass integer/number schema");
        assert!(clean.stderr.is_empty());

        let stderr = run_validate(dir.path(), &ext, "drifted.parquet", "numeric.json")
            .expect_err("negative fare must fail minimum: 0");
        assert!(stderr.contains("fare"), "must name fare; got:\n{stderr}");
        assert!(
            stderr.contains("'-5.0' ×1 [minimum]"),
            "must sample the negative value with [minimum]; got:\n{stderr}"
        );
        assert!(
            !stderr.contains("vendor_id"),
            "clean integer column must not appear as drifted; got:\n{stderr}"
        );
    }

    /// `finetype_validate@1` drift sampling works on both `Hybrid` (numeric +
    /// check-digit label, combining `[minimum]` and `[checksum]`) and `Fallback`
    /// (string + check-digit label, `[checksum]`) columns.
    #[test]
    fn finetype_validate_samples_offenders_for_fallback_and_hybrid_checksum_columns() {
        let Some(ext) = finetype_ext_or_skip() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        write_parquet(
            dir.path(),
            "clean.parquet",
            "SELECT * FROM (VALUES (9780306406157::BIGINT, '0306406152')) t(ean13, isbn10)",
        );
        write_parquet(
            dir.path(),
            "drifted.parquet",
            "SELECT * FROM (VALUES \
               (9780306406157::BIGINT, '0306406152'), \
               (9780306406158::BIGINT, '0306406153'), \
               (0::BIGINT, '0306406152')) t(ean13, isbn10)",
        );
        std::fs::write(
            dir.path().join("isbn.json"),
            r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","properties":{
                 "ean13":{"type":"integer","minimum":1,"x-finetype-label":"identity.commerce.isbn"},
                 "isbn10":{"type":"string","pattern":"^[0-9]{9}[0-9X]$","x-finetype-label":"identity.commerce.isbn"}}}"#,
        )
        .unwrap();

        let clean = run_validate(dir.path(), &ext, "clean.parquet", "isbn.json")
            .expect("valid ISBN-13 and ISBN-10 must pass");
        assert!(clean.stderr.is_empty());

        let stderr = run_validate(dir.path(), &ext, "drifted.parquet", "isbn.json")
            .expect_err("bad check digits and below-minimum value must refuse");
        assert!(
            stderr.contains("'9780306406158' ×1 [checksum]"),
            "hybrid column must sample bad check digit with [checksum]; got:\n{stderr}"
        );
        assert!(
            stderr.contains("'0' ×1 [minimum]"),
            "hybrid column must sample below-minimum value with [minimum]; got:\n{stderr}"
        );
        assert!(
            stderr.contains("'0306406153' ×1 [checksum]"),
            "fallback string column must sample bad check digit with [checksum]; got:\n{stderr}"
        );
        assert!(
            !stderr.contains("offending values unavailable"),
            "sampling queries must succeed; got:\n{stderr}"
        );
    }

    /// Counting rejects while the offending-value query finds none is a
    /// disagreement, and the message says so rather than printing an empty list
    /// that reads like "no values".
    ///
    /// Asserted directly on `render` because the operator cannot be driven into that
    /// state through DuckDB; the claim that the refusal reaches the operator's caller
    /// at all is carried by the end-to-end tests above, not by this one.
    #[test]
    fn drift_sample_renders_an_empty_re_query_as_a_disagreement() {
        let empty = DriftSample {
            values: vec![],
            distinct_total: 0,
            limit: DRIFT_SAMPLE_LIMIT,
        };
        assert!(
            empty.render().contains("none re-derived"),
            "an empty sample names itself as a disagreement; got {}",
            empty.render()
        );
        let found = DriftSample {
            values: vec![("X".to_string(), "enum".to_string(), 2)],
            distinct_total: 1,
            limit: DRIFT_SAMPLE_LIMIT,
        };
        assert!(
            !found.render().contains("none re-derived"),
            "a sample that found values must not report a disagreement; got {}",
            found.render()
        );
        assert!(
            found.render().contains("'X' ×2 [enum]"),
            "got {}",
            found.render()
        );
    }

    #[test]
    fn resolve_finetype_ext_precedence_relative_join_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        let rel = "ext/finetype.duckdb_extension";
        let ext_file = dir.path().join(rel);
        std::fs::create_dir_all(ext_file.parent().unwrap()).unwrap();
        std::fs::write(&ext_file, b"stub").unwrap();

        let env_dir = tempfile::tempdir().unwrap();
        let env_file = env_dir.path().join("finetype.duckdb_extension");
        std::fs::write(&env_file, b"stub").unwrap();

        // Neither configured (nor blank values): falls back to DuckDB's community extension.
        assert_eq!(
            resolve_finetype_ext_from(None, Some(dir.path()), None).unwrap(),
            FinetypeExtension::Community
        );
        assert_eq!(
            resolve_finetype_ext_from(Some("  "), Some(dir.path()), Some("")).unwrap(),
            FinetypeExtension::Community
        );

        // Relative `extension:` joins against the Protocol folder, not the process CWD.
        assert_eq!(
            resolve_finetype_ext_from(Some(rel), Some(dir.path()), None).unwrap(),
            FinetypeExtension::File(ext_file.clone())
        );

        // `extension:` wins over `FINETYPE_DUCKDB_EXT`, even if the env var points elsewhere.
        assert_eq!(
            resolve_finetype_ext_from(
                Some(rel),
                Some(dir.path()),
                Some("/nonexistent/finetype.duckdb_extension"),
            )
            .unwrap(),
            FinetypeExtension::File(ext_file.clone())
        );

        // Absolute `extension:` works without duplicating the Protocol folder.
        assert_eq!(
            resolve_finetype_ext_from(Some(ext_file.to_str().unwrap()), Some(dir.path()), None)
                .unwrap(),
            FinetypeExtension::File(ext_file.clone())
        );

        // `FINETYPE_DUCKDB_EXT` is used when `extension:` is omitted.
        assert_eq!(
            resolve_finetype_ext_from(None, Some(dir.path()), Some(env_file.to_str().unwrap()))
                .unwrap(),
            FinetypeExtension::File(env_file)
        );

        // Missing relative `extension:` fails closed, naming the resolved path, the
        // Protocol folder, and what to do instead.
        let (kind, msg) =
            resolve_finetype_ext_from(Some("ext/missing.duckdb_extension"), Some(dir.path()), None)
                .unwrap_err();
        assert_eq!(kind, std::io::ErrorKind::NotFound);
        assert!(
            msg.contains(
                &dir.path()
                    .join("ext/missing.duckdb_extension")
                    .display()
                    .to_string()
            ),
            "missing relative extension error must name the resolved path; got:\n{msg}"
        );
        assert!(
            msg.contains(&dir.path().display().to_string()),
            "missing relative extension error must name the Protocol folder; got:\n{msg}"
        );
        assert!(
            msg.contains("FINETYPE_DUCKDB_EXT") && msg.contains("community"),
            "missing relative extension error must say what to do; got:\n{msg}"
        );

        // Missing absolute `extension:` fails closed and says what to do.
        let missing_abs = dir.path().join("no-such.duckdb_extension");
        let (kind, msg) =
            resolve_finetype_ext_from(Some(missing_abs.to_str().unwrap()), Some(dir.path()), None)
                .unwrap_err();
        assert_eq!(kind, std::io::ErrorKind::NotFound);
        assert!(msg.contains(&missing_abs.display().to_string()), "{msg}");
        assert!(
            msg.contains("FINETYPE_DUCKDB_EXT") && msg.contains("community"),
            "{msg}"
        );

        // Missing `FINETYPE_DUCKDB_EXT` fails closed and says what to do.
        let (kind, msg) =
            resolve_finetype_ext_from(None, Some(dir.path()), Some(missing_abs.to_str().unwrap()))
                .unwrap_err();
        assert_eq!(kind, std::io::ErrorKind::NotFound);
        assert!(msg.contains(&missing_abs.display().to_string()), "{msg}");
        assert!(
            msg.contains("FINETYPE_DUCKDB_EXT") && msg.contains("community"),
            "{msg}"
        );

        // Process env var wiring: when FINETYPE_DUCKDB_EXT is set in this process,
        // `resolve_finetype_ext(None, None)` reads it rather than dropping it.
        if let Ok(env_val) = std::env::var("FINETYPE_DUCKDB_EXT")
            && !env_val.trim().is_empty()
            && Path::new(&env_val).exists()
        {
            assert_eq!(
                resolve_finetype_ext(None, None).unwrap(),
                FinetypeExtension::File(PathBuf::from(env_val))
            );
        }
    }

    #[test]
    fn load_finetype_community_failure_says_what_to_do() {
        let bad = tempfile::NamedTempFile::new().unwrap();
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "SET extension_directory = '{}';",
            sql_lit(&bad.path().display().to_string())
        ))
        .unwrap();
        let err = load_finetype_community(&conn).unwrap_err();
        assert!(
            err.contains("LOAD failed:") && err.contains("INSTALL/LOAD failed:"),
            "error must include both LOAD and INSTALL/LOAD errors; got:\n{err}"
        );
        assert!(
            err.contains("INSTALL finetype FROM community"),
            "error must name the install command; got:\n{err}"
        );
        assert!(
            err.contains("FINETYPE_DUCKDB_EXT"),
            "error must name FINETYPE_DUCKDB_EXT; got:\n{err}"
        );
    }

    /// A finetype extension already cached from a non-community origin (e.g. a mirror)
    /// must still load through `LOAD finetype;` without triggering DuckDB's origin-mismatch
    /// refusal from `INSTALL finetype FROM community;`.
    #[test]
    #[ignore = "reads the community finetype build from DuckDB's cache; release.yml runs it against the live registry"]
    fn load_finetype_community_loads_cached_extension_from_other_origin() {
        let probe = crate::scratch_duckdb::open_in_memory().unwrap();
        if probe.execute_batch("LOAD finetype;").is_err() {
            assert!(
                std::env::var_os("ARCFORM_REQUIRE_FINETYPE_EXT").is_none(),
                "ARCFORM_REQUIRE_FINETYPE_EXT is set, so finetype must be cached"
            );
            return;
        }
        let (install_path, version, platform): (String, String, String) = probe
            .query_row(
                "SELECT (SELECT install_path FROM duckdb_extensions() WHERE extension_name = 'finetype'), \
                        version(), \
                        (SELECT platform FROM pragma_platform())",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        let ext_src = PathBuf::from(&install_path);
        let info_src = PathBuf::from(format!("{install_path}.info"));
        if !ext_src.exists() || !info_src.exists() {
            return;
        }
        let scratch = tempfile::tempdir().unwrap();
        let cache_dir = scratch.path().join(&version).join(&platform);
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::copy(&ext_src, cache_dir.join("finetype.duckdb_extension")).unwrap();
        // Rewrite the repository URL in the binary `.info` sidecar with a same-length
        // URL so DuckDB reads a valid `.info` with a non-community origin.
        let mut info_bytes = std::fs::read(&info_src).unwrap();
        let old_url = b"http://community-extensions.duckdb.org";
        let new_url = b"http://other-ext-repository.duckdb.org";
        assert_eq!(old_url.len(), new_url.len());
        let mut replaced = 0usize;
        while let Some(pos) = info_bytes.windows(old_url.len()).position(|w| w == old_url) {
            info_bytes[pos..pos + old_url.len()].copy_from_slice(new_url);
            replaced += 1;
        }
        assert!(replaced > 0, "expected community repository URL in .info");
        std::fs::write(
            cache_dir.join("finetype.duckdb_extension.info"),
            &info_bytes,
        )
        .unwrap();

        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "SET extension_directory = '{}';",
            sql_lit(&scratch.path().display().to_string())
        ))
        .unwrap();
        // Control: raw `INSTALL finetype FROM community` refuses the different origin.
        assert!(
            conn.execute_batch("INSTALL finetype FROM community;")
                .is_err(),
            "control check: DuckDB should refuse INSTALL FROM community on a non-community origin"
        );
        // Our loader tries `LOAD finetype;` first, so the cached extension loads cleanly.
        load_finetype_community(&conn).expect("cached finetype from another origin must load");
    }

    #[test]
    fn finetype_validate_missing_relative_extension_names_protocol_folder() {
        let dir = tempfile::tempdir().unwrap();
        // The schema is checked first, so it must exist for the extension to be reached.
        std::fs::write(dir.path().join("schema.json"), "{}").unwrap();
        let env = HashMap::new();
        let ctx = test_ctx(dir.path(), &env);
        let op = resolve("finetype_validate").unwrap();
        let with: Value = serde_yaml::from_str(
            "parquet: data.parquet\nschema: schema.json\nextension: ext/missing.duckdb_extension",
        )
        .unwrap();
        match op.run(&with, &ctx) {
            Err(Error::StepExecution { source, .. }) => {
                let msg = source.to_string();
                assert!(
                    msg.contains(&dir.path().display().to_string()),
                    "missing relative extension error must name the Protocol folder; got:\n{msg}"
                );
                assert!(
                    msg.contains("ext/missing.duckdb_extension"),
                    "missing relative extension error must name the path; got:\n{msg}"
                );
            }
            other => panic!(
                "expected non-retryable StepExecution, got {:?}",
                other.map(|_| ())
            ),
        }
    }

    #[test]
    fn http_fetch_declares_only_its_output() {
        // Ingress produces the local artifact and reads no graph node (the
        // network source isn't in the AssetGraph).
        let hf: Value =
            serde_yaml::from_str("url: https://x/edgar.parquet\nout: build/edgar.parquet").unwrap();
        let a = assets_for("http_fetch", Some(&hf)).unwrap();
        assert_eq!(a.produces, vec!["build/edgar.parquet".to_string()]);
        assert!(a.reads.is_empty());
    }

    // ── html_link_discover ──────────────────────────────────────────────────

    #[test]
    fn archive_extract_is_in_catalog() {
        assert!(resolve("archive_extract@^1.0").is_ok());
    }

    #[test]
    fn html_link_discover_is_in_catalog() {
        assert!(resolve("html_link_discover@1").is_ok());
        assert!(resolve("html_link_discover@2").is_err()); // version not satisfied
    }

    /// Each operator a transport feature carries, with a `with:` block it accepts.
    const TRANSPORT_OPERATORS: [(&str, &str, bool, &str); 5] = [
        (
            "http_fetch",
            "http-fetch",
            cfg!(feature = "http-fetch"),
            "url: https://x.invalid/a.csv\nout: build/a.csv",
        ),
        (
            "html_link_discover",
            "http-fetch",
            cfg!(feature = "http-fetch"),
            "url: https://x.invalid/\npattern: 'a.*\\.zip'\nout: build/urls.txt",
        ),
        (
            "ducklake_write",
            "http-fetch",
            cfg!(feature = "http-fetch"),
            "public_base: https://lake.example/\ncatalog: catalog/t.ducklake\ndata_path: lake/\n\
             local_catalog: build/lake/t.ducklake\ntables:\n  - table: demo.codes\n    \
             from: data/codes.parquet\n    descriptor: codes.json\ncredential:\n  type: r2\n  \
             bucket: b\n  env: { key_id: K, secret: S, account_id: A }",
        ),
        (
            "lake_descriptor",
            "http-fetch",
            cfg!(feature = "http-fetch"),
            "catalog: lake/open.ducklake\nall: build/all.json",
        ),
        (
            "opendal_fetch",
            "opendal",
            cfg!(feature = "opendal"),
            "from: s3://bucket/a.parquet\nto: build/a.parquet",
        ),
    ];

    // A build without a transport still knows the operators it carries: each is in the
    // catalog, validates its `with:`, declares its assets and is described, in every
    // build. Only running one needs the feature, and a build without it says which.
    #[test]
    fn a_transport_operator_is_described_in_every_build_and_runs_only_with_its_feature() {
        for (name, feature, built, with) in TRANSPORT_OPERATORS {
            let with: Value = serde_yaml::from_str(with).unwrap();
            let op = resolve(&format!("{name}@1")).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(catalog_names().contains(&name), "{name}");
            let assets = op.assets(&with).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(
                !assets.produces.is_empty() || !assets.reads.is_empty(),
                "{name} declares its assets"
            );
            assert!(description(name).is_some(), "{name} is described");
            assert!(with_schema(name).is_some(), "{name} has a `with:` schema");
            assert_eq!(op.missing_feature(), (!built).then_some(feature), "{name}");
            if !built {
                let dir = tempfile::tempdir().unwrap();
                let ctx = OpContext {
                    dir: dir.path(),
                    db_path: &dir.path().join("t.duckdb"),
                    env: &HashMap::new(),
                    dotenv: no_dotenv(),
                    timeout: None,
                    cache: None,
                    packs: HashMap::new(),
                    step_name: name,
                    source_dir: dir.path(),
                    force: false,
                    publish: false,
                    no_publish: false,
                    offline: false,
                    assets: crate::local_assets::run_plan::AssetRunOptions::default(),
                    forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
                    secrets: ResolvedStepSecrets::empty(),
                    strip_env: no_strip_env(),
                    scrubber: no_scrubber(),
                    parent_inputs: no_parent_inputs(),
                };
                let err = op.run(&with, &ctx).expect_err(name).to_string();
                assert!(
                    err.contains(&format!("`{feature}` feature")),
                    "{name}: {err}"
                );
                assert!(
                    std::fs::read_dir(dir.path()).unwrap().next().is_none(),
                    "{name}"
                );
            }
        }
    }

    // A run refuses a step this build cannot run before any step runs, naming the
    // step and the feature, where the manifest itself still loads.
    #[test]
    fn a_run_refuses_an_operator_its_build_cannot_run_before_any_step() {
        for (name, feature, built, with) in TRANSPORT_OPERATORS {
            let indented: String = with.lines().map(|l| format!("\n      {l}")).collect();
            let yaml = format!(
                "name: t\nsteps:\n  - name: first\n    command: echo hi\n  \
                 - name: fetch\n    op: {name}@1\n    with:{indented}\n"
            );
            let manifest = crate::manifest::Manifest::from_yaml_str(&yaml)
                .unwrap_or_else(|e| panic!("{name} loads: {e}\n{yaml}"));
            let refused = refuse_unrunnable(&manifest);
            if built {
                refused.unwrap_or_else(|e| panic!("{name}: {e}"));
            } else {
                let err = refused.expect_err(name).to_string();
                assert!(err.contains("step 'fetch'"), "{name}: {err}");
                assert!(
                    err.contains(&format!("`{feature}` feature")),
                    "{name}: {err}"
                );
            }
        }
    }

    #[test]
    fn html_link_discover_declares_only_its_output() {
        let with: Value = serde_yaml::from_str(
            "url: https://www.sec.gov/x\npattern: 'ncen.*\\.zip'\nout: build/ncen_urls.txt",
        )
        .unwrap();
        let a = assets_for("html_link_discover", Some(&with)).unwrap();
        assert_eq!(a.produces, vec!["build/ncen_urls.txt".to_string()]);
        assert!(a.reads.is_empty());
    }

    #[test]
    fn html_link_discover_rejects_bad_config() {
        // missing required `out`
        let bad: Value = serde_yaml::from_str("url: https://x\npattern: 'a'").unwrap();
        assert!(assets_for("html_link_discover", Some(&bad)).is_err());
        // unknown field (deny_unknown_fields)
        let bad: Value =
            serde_yaml::from_str("url: https://x\npattern: 'a'\nout: o\nbogus: 1").unwrap();
        assert!(assets_for("html_link_discover", Some(&bad)).is_err());
        // invalid `pattern` regex is a load-time validation error
        let bad: Value = serde_yaml::from_str("url: https://x\npattern: '('\nout: o").unwrap();
        assert!(assets_for("html_link_discover", Some(&bad)).is_err());
    }

    #[test]
    fn discover_links_extracts_absolutises_dedups_in_order() {
        let page = "https://www.sec.gov/data-research/sec-markets-data/form-n-cen-data-sets";
        let html = r#"
            <a href="/files/dera/data/ncen_2024q4.zip">Q4</a>
            <a href='/files/dera/data/ncen_2024q3.zip'>Q3</a>
            <a href="/about">nope</a>
            <a href="https://cdn.example.com/ncen_2024q2.zip">Q2 abs</a>
            <a href="/files/dera/data/ncen_2024q4.zip">Q4 dup</a>
            <a href="/files/dera/data/other_2024q1.zip">other</a>
        "#;
        let re = regex::Regex::new(r"ncen.*\.zip").unwrap();
        let all = discover_links(html, page, &re, None);
        assert_eq!(
            all,
            vec![
                "https://www.sec.gov/files/dera/data/ncen_2024q4.zip".to_string(),
                "https://www.sec.gov/files/dera/data/ncen_2024q3.zip".to_string(),
                "https://cdn.example.com/ncen_2024q2.zip".to_string(),
            ]
        );
        // `/about` and `other_2024q1.zip` don't match `pattern`; the duplicate Q4 is
        // de-duped, first-seen order preserved.

        // cap: `limit` truncates to the head of the ordered, de-duped list.
        let capped = discover_links(html, page, &re, Some(2));
        assert_eq!(
            capped,
            vec![
                "https://www.sec.gov/files/dera/data/ncen_2024q4.zip".to_string(),
                "https://www.sec.gov/files/dera/data/ncen_2024q3.zip".to_string(),
            ]
        );
    }

    #[test]
    fn absolutise_handles_relative_forms() {
        let page = "https://www.sec.gov/a/b/page.html";
        assert_eq!(
            absolutise(page, "/files/x.zip").as_deref(),
            Some("https://www.sec.gov/files/x.zip")
        );
        // path-relative resolves against the page's directory base.
        assert_eq!(
            absolutise(page, "c.zip").as_deref(),
            Some("https://www.sec.gov/a/b/c.zip")
        );
        // absolute is kept verbatim; protocol-relative borrows the page scheme.
        assert_eq!(
            absolutise(page, "https://cdn/x").as_deref(),
            Some("https://cdn/x")
        );
        assert_eq!(
            absolutise(page, "//cdn.example.com/x").as_deref(),
            Some("https://cdn.example.com/x")
        );
        assert_eq!(absolutise(page, "#frag"), None);
        assert_eq!(absolutise(page, ""), None);
    }

    // ── archive_extract ─────────────────────────────────────────────────────

    #[test]
    fn archive_extract_declares_members_and_reads() {
        let with: Value = serde_yaml::from_str(
            "archive: build/ncen/2024q1.zip\nmembers: [REGISTRANT.tsv, FUND_REPORTED_INFO.tsv]\ndest: build/ncen/2024q1",
        )
        .unwrap();
        let a = assets_for("archive_extract", Some(&with)).unwrap();
        assert_eq!(a.reads, vec!["build/ncen/2024q1.zip".to_string()]);
        // Case-preserved, exactly as `members` declares it — `asset.rs` is the one
        // place that lowercases for graph identity; this layer must not do it first,
        // or the real on-disk spelling is gone before anything downstream sees it.
        assert_eq!(
            a.produces,
            vec![
                "build/ncen/2024q1/REGISTRANT.tsv".to_string(),
                "build/ncen/2024q1/FUND_REPORTED_INFO.tsv".to_string(),
            ]
        );
        // Explicit members are individual files, not the coarse directory node.
        assert_eq!(
            a.kinds.get("build/ncen/2024q1/REGISTRANT.tsv"),
            Some(&crate::asset_kind::AssetKind::File)
        );
        assert_eq!(
            a.kinds.get("build/ncen/2024q1.zip"),
            Some(&crate::asset_kind::AssetKind::File)
        );
    }

    #[test]
    fn archive_extract_pattern_only_declares_dest_node() {
        let with: Value =
            serde_yaml::from_str("archive: a.zip\npattern: '\\.tsv$'\ndest: build/out").unwrap();
        let a = assets_for("archive_extract", Some(&with)).unwrap();
        assert_eq!(a.reads, vec!["a.zip".to_string()]);
        assert_eq!(a.produces, vec!["build/out".to_string()]);
        // A pattern-only selection isn't known until the archive is opened — however
        // many files match land inside `dest`, so it is a directory, not one file.
        // This is what fixes round 7's regression: emptying this directory while
        // keeping it present must still be answerable for drift, which only a
        // directory-content hash (not an `is_dir()` presence check) can do.
        assert_eq!(
            a.kinds.get("build/out"),
            Some(&crate::asset_kind::AssetKind::Directory)
        );
    }

    /// A step's run takes its extraction from `extraction`, so a `pattern` that is
    /// no regex is refused there, and never read as selecting nothing.
    #[test]
    fn archive_extract_extraction_refuses_a_pattern_that_is_no_regex() {
        let with: Value =
            serde_yaml::from_str("archive: a.zip\npattern: '(unclosed'\ndest: out").unwrap();
        let cfg = ArchiveExtractConfig::parse(&with).expect("the config reads");
        let refused = cfg
            .extraction(Path::new("/protocol"))
            .err()
            .map(|e| e.to_string());
        assert!(
            refused
                .as_deref()
                .is_some_and(|e| e.contains("invalid `pattern` regex")),
            "an extraction from a pattern that is no regex must be refused, got {refused:?}"
        );
    }

    #[test]
    fn archive_extract_rejects_bad_config() {
        // neither `members` nor `pattern` — nothing to select
        let bad: Value = serde_yaml::from_str("archive: a.zip\ndest: out").unwrap();
        assert!(assets_for("archive_extract", Some(&bad)).is_err());
        // unknown field (deny_unknown_fields)
        let bad: Value =
            serde_yaml::from_str("archive: a.zip\nmembers: [x]\ndest: out\nbogus: 1").unwrap();
        assert!(assets_for("archive_extract", Some(&bad)).is_err());
        // invalid `pattern` regex
        let bad: Value = serde_yaml::from_str("archive: a.zip\npattern: '('\ndest: out").unwrap();
        assert!(assets_for("archive_extract", Some(&bad)).is_err());
        // blank or directory-shaped `dates` path
        let bad: Value =
            serde_yaml::from_str("archive: a.zip\nmembers: [x]\ndest: out\ndates: ''").unwrap();
        assert!(assets_for("archive_extract", Some(&bad)).is_err());
        let bad: Value =
            serde_yaml::from_str("archive: a.zip\nmembers: [x]\ndest: out\ndates: build/").unwrap();
        assert!(assets_for("archive_extract", Some(&bad)).is_err());
    }

    #[test]
    fn safe_relative_guards_zip_slip_and_preserves_case() {
        // Rejected: traversal, absolute, Windows drive / UNC.
        assert!(safe_relative("../evil.txt").is_none());
        assert!(safe_relative("a/../../b").is_none());
        assert!(safe_relative("/etc/passwd").is_none());
        assert!(safe_relative("C:\\Windows\\x").is_none());
        assert!(safe_relative("\\\\server\\share").is_none());
        // Accepted: real case preserved, `.` components dropped.
        assert_eq!(
            safe_relative("REGISTRANT.tsv"),
            Some(PathBuf::from("REGISTRANT.tsv"))
        );
        assert_eq!(
            safe_relative("Sub/Dir/File.TSV"),
            Some(PathBuf::from("Sub/Dir/File.TSV"))
        );
        assert_eq!(safe_relative("./a/./b"), Some(PathBuf::from("a/b")));
    }

    /// Build a DEFLATE-compressed in-memory zip of `(name, bytes)` members. Exercises
    /// the `deflate-flate2` backend end-to-end (the compression the N-CEN zips use).
    fn build_zip(entries: &[(&str, &[u8])], method: zip::CompressionMethod) -> Vec<u8> {
        use std::io::{Cursor, Write};
        let mut buf = Vec::new();
        {
            let mut zw = zip::ZipWriter::new(Cursor::new(&mut buf));
            let opts = zip::write::SimpleFileOptions::default().compression_method(method);
            for (name, bytes) in entries {
                zw.start_file(*name, opts).unwrap();
                zw.write_all(bytes).unwrap();
            }
            zw.finish().unwrap();
        }
        buf
    }

    #[test]
    fn extract_members_roundtrip_preserves_case_and_selects() {
        let dir = tempfile::tempdir().unwrap();
        let zip_bytes = build_zip(
            &[
                ("REGISTRANT.tsv", b"cik\tlei\n1\tABC\n"),
                ("FUND_REPORTED_INFO.tsv", b"series_id\tlei\nS1\tXYZ\n"),
                ("SUBMISSION.tsv", b"unwanted\n"),
            ],
            zip::CompressionMethod::Deflated,
        );
        let members = vec![
            "REGISTRANT.tsv".to_string(),
            "FUND_REPORTED_INFO.tsv".to_string(),
        ];
        let written = extract_members(
            std::io::Cursor::new(&zip_bytes),
            dir.path(),
            &members,
            None,
            None,
        )
        .unwrap();
        assert_eq!(written.len(), 2);

        // Real (upper) case preserved on disk; content round-trips through DEFLATE.
        let reg = dir.path().join("REGISTRANT.tsv");
        assert!(
            reg.exists(),
            "REGISTRANT.tsv (real case) should exist on disk"
        );
        assert_eq!(std::fs::read_to_string(&reg).unwrap(), "cik\tlei\n1\tABC\n");
        assert!(dir.path().join("FUND_REPORTED_INFO.tsv").exists());
        // Non-selected member is not extracted; no leftover `.part` temp file.
        assert!(!dir.path().join("SUBMISSION.tsv").exists());
        assert!(!dir.path().join("REGISTRANT.tsv.part").exists());
    }

    /// Clear the UTF-8 flag (general purpose bit 11) on every local and central header
    /// of `zip_bytes`, and replace each `from` byte of member names with `to`, so a test
    /// can hold a name the writer would otherwise flag or refuse.
    fn unflag_names(mut zip_bytes: Vec<u8>, from: u8, to: u8) -> Vec<u8> {
        let mut i = 0;
        while i + 46 <= zip_bytes.len() {
            let (flag_at, name_len_at, name_at) = match &zip_bytes[i..i + 4] {
                [0x50, 0x4b, 0x03, 0x04] => (i + 6, i + 26, i + 30),
                [0x50, 0x4b, 0x01, 0x02] => (i + 8, i + 28, i + 46),
                _ => {
                    i += 1;
                    continue;
                }
            };
            zip_bytes[flag_at + 1] &= !0x08;
            let name_len =
                u16::from_le_bytes([zip_bytes[name_len_at], zip_bytes[name_len_at + 1]]) as usize;
            for b in &mut zip_bytes[name_at..name_at + name_len] {
                if *b == from {
                    *b = to;
                }
            }
            i = name_at + name_len;
        }
        zip_bytes
    }

    /// Both passes of `extract_members` (the central-directory count and the extraction
    /// itself) must decode a member's name alike: an unflagged name that is valid UTF-8
    /// reads as UTF-8, and one that is not reads as CP437.
    #[test]
    fn extract_members_decodes_unflagged_names_alike_in_both_passes() {
        // Valid UTF-8 written without the UTF-8 flag.
        let dir = tempfile::tempdir().unwrap();
        let zip_bytes = unflag_names(
            build_zip(&[("café.tsv", b"utf8")], zip::CompressionMethod::Stored),
            0,
            0,
        );
        let written = extract_members(
            std::io::Cursor::new(&zip_bytes),
            dir.path(),
            &["café.tsv".to_string()],
            None,
            None,
        )
        .unwrap();
        assert_eq!(written, vec![dir.path().join("café.tsv")]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("café.tsv")).unwrap(),
            "utf8"
        );

        // CP437 0x82 is `é`; the byte alone is not valid UTF-8.
        let dir = tempfile::tempdir().unwrap();
        let zip_bytes = unflag_names(
            build_zip(&[("caf~.tsv", b"cp437")], zip::CompressionMethod::Stored),
            b'~',
            0x82,
        );
        let written = extract_members(
            std::io::Cursor::new(&zip_bytes),
            dir.path(),
            &["café.tsv".to_string()],
            None,
            None,
        )
        .unwrap();
        assert_eq!(written, vec![dir.path().join("café.tsv")]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("café.tsv")).unwrap(),
            "cp437"
        );
    }

    /// The Protocol's directory can reach an operator as a relative path, and `dest` is
    /// already joined onto it, so the refusals must hold for that spelling too.
    #[cfg(unix)]
    #[test]
    fn remove_stale_refuses_an_unsafe_dest_under_a_relative_protocol_directory() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("mine.txt"), "mine").unwrap();
        // Below the working directory with no `..`, which would lead back to the same place
        // from any directory deep enough and hide a path joined twice.
        std::fs::create_dir_all("target").unwrap();
        let held = tempfile::tempdir_in("target").unwrap();
        let root = std::fs::canonicalize(held.path()).unwrap();
        let dir = Path::new("target").join(root.file_name().unwrap());
        for sub in ["raw", "build/.arcform", "data"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        std::os::unix::fs::symlink(outside.path(), root.join("linked")).unwrap();
        std::fs::write(
            root.join("raw/a.zip"),
            build_zip(&[("a.csv", b"new")], zip::CompressionMethod::Stored),
        )
        .unwrap();
        std::fs::write(root.join("data/p.duckdb"), "db").unwrap();

        let env = HashMap::new();
        let db = dir.join("data/p.duckdb");
        let mut ctx = test_ctx(&dir, &env);
        ctx.db_path = &db;
        let run = |dest: &str| {
            let with: Value = serde_yaml::from_str(&format!(
                "archive: raw/a.zip\nmembers: [a.csv]\ndest: {dest}\nremove_stale: true"
            ))
            .unwrap();
            ArchiveExtract.run(&with, &ctx)
        };
        for (dest, why) in [
            (".", "it is the protocol directory"),
            ("raw", "it holds the archive"),
            ("data", "it holds the database"),
            ("build", "arc keeps its run records there"),
            ("linked", "outside"),
        ] {
            let refused = run(dest).err().map(|e| e.to_string());
            assert!(
                refused.as_deref().is_some_and(|e| e.contains(why)),
                "dest {dest}: {refused:?}"
            );
        }
        assert!(root.join("raw/a.zip").exists() && db.exists());
        assert!(outside.path().join("mine.txt").exists());

        std::fs::create_dir_all(root.join("build/daily")).unwrap();
        std::fs::write(root.join("build/daily/old.csv"), "old").unwrap();
        run("build/daily").unwrap();
        assert!(root.join("build/daily/a.csv").exists());
        assert!(!root.join("build/daily/old.csv").exists());
    }

    #[test]
    fn extraction_syncs_once_over_every_directory_it_wrote_to() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let zip_bytes = build_zip(
            &[
                ("top.txt", b"a"),
                ("a/b/deep.txt", b"b"),
                ("a/b/other.txt", b"c"),
                ("skipped/not.json", b"d"),
            ],
            zip::CompressionMethod::Deflated,
        );
        let re = regex::Regex::new(r"\.txt$").unwrap();
        let mut synced = Vec::new();
        extract_members_then(
            std::io::Cursor::new(&zip_bytes),
            &dest,
            &[],
            Some(&re),
            None,
            |dirs| {
                assert_eq!(std::fs::read(dest.join("top.txt")).unwrap(), b"a");
                assert_eq!(std::fs::read(dest.join("a/b/other.txt")).unwrap(), b"c");
                synced.push(dirs.iter().cloned().collect::<Vec<_>>());
            },
        )
        .unwrap();
        assert_eq!(
            synced,
            [[dest.clone(), dest.join("a"), dest.join("a/b")].to_vec()]
        );
    }

    #[test]
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn the_last_sync_runs_once_for_each_filesystem() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let missing = tmp.path().join("missing");
        assert_eq!(finish_member_sync(&[missing.clone()].into()), 0);
        assert_eq!(
            finish_member_sync(&[tmp.path().to_path_buf(), sub, missing].into()),
            1
        );
    }

    #[test]
    fn extract_members_selects_by_pattern() {
        let dir = tempfile::tempdir().unwrap();
        let zip_bytes = build_zip(
            &[
                ("REGISTRANT.tsv", b"a"),
                ("FUND_REPORTED_INFO.tsv", b"b"),
                ("readme.txt", b"c"),
            ],
            zip::CompressionMethod::Deflated,
        );
        let re = regex::Regex::new(r"\.tsv$").unwrap();
        let written = extract_members(
            std::io::Cursor::new(&zip_bytes),
            dir.path(),
            &[],
            Some(&re),
            None,
        )
        .unwrap();
        assert_eq!(written.len(), 2);
        assert!(dir.path().join("REGISTRANT.tsv").exists());
        assert!(!dir.path().join("readme.txt").exists());
    }

    #[test]
    fn extract_members_blocks_zip_slip_write() {
        let dir = tempfile::tempdir().unwrap();
        // A hostile member named `../evil.txt`.
        let zip_bytes = build_zip(&[("../evil.txt", b"pwned")], zip::CompressionMethod::Stored);
        let re = regex::Regex::new("evil").unwrap();
        let res = extract_members(
            std::io::Cursor::new(&zip_bytes),
            dir.path(),
            &[],
            Some(&re),
            None,
        );
        // Invariant: whether the writer stored `../evil.txt` verbatim (→ guard rejects,
        // `Err`) or normalised it (→ lands safely inside `dest`), nothing is ever
        // written to the traversal target outside `dest`.
        let escaped = dir.path().parent().unwrap().join("evil.txt");
        assert!(
            !escaped.exists(),
            "zip-slip must never write outside dest (res_ok={})",
            res.is_ok()
        );
    }

    type DosStamp = (u16, u8, u8, u8, u8, u8);

    struct DatedZipEntry<'a> {
        name: &'a str,
        bytes: &'a [u8],
        dos_time: DosStamp,
        utc_mtime: Option<u32>,
    }

    /// Build an in-memory zip whose entries carry explicit MS-DOS dates and optional
    /// extended-timestamp (`0x5455`) UTC mtimes.
    fn build_dated_zip(entries: &[DatedZipEntry<'_>]) -> Vec<u8> {
        use std::io::{Cursor, Write};
        let mut buf = Vec::new();
        {
            let mut zw = zip::ZipWriter::new(Cursor::new(&mut buf));
            for entry in entries {
                let (y, m, d, hh, mm, ss) = entry.dos_time;
                let dt = zip::DateTime::from_date_and_time(y, m, d, hh, mm, ss).unwrap();
                let mut opts = zip::write::FullFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated)
                    .last_modified_time(dt);
                if let Some(utc) = entry.utc_mtime {
                    let mut payload = [0u8; 5];
                    payload[0] = 1; // flags: modification time present
                    payload[1..5].copy_from_slice(&utc.to_le_bytes());
                    opts.add_extra_field(0x5455, payload, false).unwrap();
                }
                zw.start_file(entry.name, opts).unwrap();
                zw.write_all(entry.bytes).unwrap();
            }
            zw.finish().unwrap();
        }
        buf
    }

    /// Build a valid zip containing duplicate central-directory entries with the same
    /// name by writing distinct placeholder names of equal byte length and rewriting
    /// them to `duplicate_name` (CRC-32 covers file content only, not the filename).
    fn build_duplicate_member_zip(
        duplicate_name: &str,
        first: (&[u8], DosStamp),
        second: (&[u8], DosStamp),
        extra: &[DatedZipEntry<'_>],
    ) -> Vec<u8> {
        let mut alt = duplicate_name.as_bytes().to_vec();
        alt[0] = if alt[0] == b'X' { b'Y' } else { b'X' };
        let alt_name = String::from_utf8(alt).unwrap();

        let mut entries = vec![
            DatedZipEntry {
                name: duplicate_name,
                bytes: first.0,
                dos_time: first.1,
                utc_mtime: None,
            },
            DatedZipEntry {
                name: alt_name.as_str(),
                bytes: second.0,
                dos_time: second.1,
                utc_mtime: None,
            },
        ];
        for e in extra {
            entries.push(DatedZipEntry {
                name: e.name,
                bytes: e.bytes,
                dos_time: e.dos_time,
                utc_mtime: e.utc_mtime,
            });
        }
        let mut bytes = build_dated_zip(&entries);
        let needle = alt_name.as_bytes();
        let replacement = duplicate_name.as_bytes();
        let mut hits = 0;
        for i in 0..=bytes.len().saturating_sub(needle.len()) {
            if &bytes[i..i + needle.len()] == needle {
                bytes[i..i + needle.len()].copy_from_slice(replacement);
                hits += 1;
            }
        }
        assert!(
            hits >= 2,
            "expected local + central header hits, got {hits}"
        );
        bytes
    }

    #[test]
    fn archive_extract_declares_dates_as_produced_file() {
        let with_members: Value = serde_yaml::from_str(
            "archive: build/sbsdf.zip\nmembers: [econcord.txt]\ndest: build/sbsdf\ndates: build/sbsdf_dates.json",
        )
        .unwrap();
        let a = assets_for("archive_extract", Some(&with_members)).unwrap();
        assert_eq!(a.reads, vec!["build/sbsdf.zip".to_string()]);
        assert_eq!(
            a.produces,
            vec![
                "build/sbsdf/econcord.txt".to_string(),
                "build/sbsdf_dates.json".to_string(),
            ]
        );
        assert_eq!(
            a.kinds.get("build/sbsdf_dates.json"),
            Some(&crate::asset_kind::AssetKind::File)
        );

        let with_pattern: Value = serde_yaml::from_str(
            "archive: build/sbsdf.zip\npattern: '\\.txt$'\ndest: build/sbsdf\ndates: build/sbsdf_dates.json",
        )
        .unwrap();
        let a = assets_for("archive_extract", Some(&with_pattern)).unwrap();
        assert_eq!(
            a.produces,
            vec![
                "build/sbsdf".to_string(),
                "build/sbsdf_dates.json".to_string(),
            ]
        );
        assert_eq!(
            a.kinds.get("build/sbsdf"),
            Some(&crate::asset_kind::AssetKind::Directory)
        );
        assert_eq!(
            a.kinds.get("build/sbsdf_dates.json"),
            Some(&crate::asset_kind::AssetKind::File)
        );
    }

    #[test]
    fn extract_members_writes_dates_for_present_member_and_ignores_extended_utc_timestamp() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out");
        let dates_path = dir.path().join("meta/dates.json");
        // DOS local date/time 2026-07-27 12:38:06 paired with an extended-timestamp
        // UTC mtime of 2026-07-27 16:38:06Z (which converts to 2026-07-28 in UTC+10),
        // plus a late-at-night local entry (2026-12-31 23:59:58) and an unselected
        // neighbour with a different date.
        let utc_2026_07_27_16_38_06: u32 = 1_785_170_286;
        let zip_bytes = build_dated_zip(&[
            DatedZipEntry {
                name: "iconcord.txt",
                bytes: b"neighbour",
                dos_time: (2026, 10, 22, 0, 54, 0),
                utc_mtime: None,
            },
            DatedZipEntry {
                name: "econcord.txt",
                bytes: b"codes",
                dos_time: (2026, 7, 27, 12, 38, 6),
                utc_mtime: Some(utc_2026_07_27_16_38_06),
            },
            DatedZipEntry {
                name: "late.txt",
                bytes: b"year-end",
                dos_time: (2026, 12, 31, 23, 59, 58),
                utc_mtime: None,
            },
        ]);
        let members = vec!["econcord.txt".to_string(), "late.txt".to_string()];
        let written = extract_members(
            std::io::Cursor::new(&zip_bytes),
            &dest,
            &members,
            None,
            Some(&dates_path),
        )
        .unwrap();
        assert_eq!(written.len(), 2);
        assert!(dest.join("econcord.txt").is_file());
        assert!(dest.join("late.txt").is_file());
        assert!(!dest.join("iconcord.txt").exists());
        assert!(dates_path.is_file());
        assert!(!dir.path().join("meta/dates.json.part").exists());

        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&dates_path).unwrap()).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([
                { "member": "econcord.txt", "date": "2026-07-27" },
                { "member": "late.txt", "date": "2026-12-31" }
            ])
        );
    }

    #[test]
    fn extract_members_fails_when_named_member_is_absent_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out");
        let dates_path = dir.path().join("dates.json");
        let zip_bytes = build_dated_zip(&[
            DatedZipEntry {
                name: "iconcord.txt",
                bytes: b"other",
                dos_time: (2026, 10, 22, 0, 54, 0),
                utc_mtime: None,
            },
            DatedZipEntry {
                name: "old/econcord.txt",
                bytes: b"nested",
                dos_time: (2025, 7, 1, 0, 0, 0),
                utc_mtime: None,
            },
        ]);
        let members = vec!["econcord.txt".to_string()];
        let err = extract_members(
            std::io::Cursor::new(&zip_bytes),
            &dest,
            &members,
            None,
            Some(&dates_path),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("0 members named 'econcord.txt'"), "got: {msg}");
        assert!(!dest.exists(), "dest must not be created on absent member");
        assert!(
            !dates_path.exists(),
            "dates file must not be written on absent member"
        );
    }

    #[test]
    fn extract_members_fails_when_selected_member_is_present_twice_and_writes_nothing() {
        let zip_bytes = build_duplicate_member_zip(
            "econcord.txt",
            (b"first", (2026, 7, 27, 12, 0, 0)),
            (b"second", (2026, 8, 1, 12, 0, 0)),
            &[DatedZipEntry {
                name: "keep.txt",
                bytes: b"ok",
                dos_time: (2026, 7, 20, 0, 0, 0),
                utc_mtime: None,
            }],
        );

        // Explicit `members` naming the duplicated entry fails and writes nothing.
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out");
        let dates_path = dir.path().join("dates.json");
        let members = vec!["econcord.txt".to_string()];
        let err = extract_members(
            std::io::Cursor::new(&zip_bytes),
            &dest,
            &members,
            None,
            Some(&dates_path),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("2 members named 'econcord.txt'"),
            "got: {err}"
        );
        assert!(!dest.exists());
        assert!(!dates_path.exists());

        // `pattern` matching the duplicated entry also fails and writes nothing.
        let dir2 = tempfile::tempdir().unwrap();
        let dest2 = dir2.path().join("out");
        let dates2 = dir2.path().join("dates.json");
        let re = regex::Regex::new(r"\.txt$").unwrap();
        let err2 = extract_members(
            std::io::Cursor::new(&zip_bytes),
            &dest2,
            &[],
            Some(&re),
            Some(&dates2),
        )
        .unwrap_err();
        assert!(
            err2.to_string().contains("2 members named 'econcord.txt'"),
            "got: {err2}"
        );
        assert!(!dest2.exists());
        assert!(!dates2.exists());

        // Selecting only the non-duplicated neighbour ignores the unselected duplicate.
        let dir3 = tempfile::tempdir().unwrap();
        let dest3 = dir3.path().join("out");
        let dates3 = dir3.path().join("dates.json");
        let members3 = vec!["keep.txt".to_string()];
        extract_members(
            std::io::Cursor::new(&zip_bytes),
            &dest3,
            &members3,
            None,
            Some(&dates3),
        )
        .unwrap();
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&dates3).unwrap()).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([{ "member": "keep.txt", "date": "2026-07-20" }])
        );
    }

    #[test]
    fn extract_members_writes_sorted_dates_for_pattern_matches() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out");
        let dates_path = dir.path().join("dates.json");
        let zip_bytes = build_dated_zip(&[
            DatedZipEntry {
                name: "z.csv",
                bytes: b"1",
                dos_time: (2026, 3, 15, 9, 0, 0),
                utc_mtime: None,
            },
            DatedZipEntry {
                name: "a.csv",
                bytes: b"2",
                dos_time: (2026, 1, 5, 18, 30, 0),
                utc_mtime: None,
            },
            DatedZipEntry {
                name: "notes.txt",
                bytes: b"3",
                dos_time: (2025, 12, 1, 0, 0, 0),
                utc_mtime: None,
            },
        ]);
        let re = regex::Regex::new(r"\.csv$").unwrap();
        extract_members(
            std::io::Cursor::new(&zip_bytes),
            &dest,
            &[],
            Some(&re),
            Some(&dates_path),
        )
        .unwrap();
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&dates_path).unwrap()).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([
                { "member": "a.csv", "date": "2026-01-05" },
                { "member": "z.csv", "date": "2026-03-15" }
            ])
        );
    }

    #[test]
    fn extract_members_rejects_invalid_dos_date_only_when_dates_requested() {
        // Patch the central-directory MS-DOS date field to 0x0000 (invalid: month 0, day 0).
        let mut zip_bytes = build_dated_zip(&[DatedZipEntry {
            name: "a.txt",
            bytes: b"hi",
            dos_time: (2026, 7, 27, 12, 0, 0),
            utc_mtime: None,
        }]);
        let cd_pos = zip_bytes
            .windows(4)
            .position(|w| w == [0x50, 0x4b, 0x01, 0x02])
            .expect("central directory header");
        // MS-DOS last_mod_date sits at bytes 14..16 of the central directory header.
        zip_bytes[cd_pos + 14] = 0;
        zip_bytes[cd_pos + 15] = 0;

        let dir_with = tempfile::tempdir().unwrap();
        let dates_path = dir_with.path().join("dates.json");
        let err = extract_members(
            std::io::Cursor::new(&zip_bytes),
            &dir_with.path().join("out"),
            &["a.txt".to_string()],
            None,
            Some(&dates_path),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("carries no valid date"),
            "got: {err}"
        );
        assert!(!dir_with.path().join("out").exists());
        assert!(!dates_path.exists());

        // Without `dates:`, extraction still succeeds.
        let dir_without = tempfile::tempdir().unwrap();
        let written = extract_members(
            std::io::Cursor::new(&zip_bytes),
            &dir_without.path().join("out"),
            &["a.txt".to_string()],
            None,
            None,
        )
        .unwrap();
        assert_eq!(written.len(), 1);
    }

    #[test]
    fn opendal_fetch_declares_only_its_output() {
        let of: Value =
            serde_yaml::from_str("from: s3://securelake/edgar.parquet\nto: build/edgar.parquet")
                .unwrap();
        let a = assets_for("opendal_fetch", Some(&of)).unwrap();
        assert_eq!(a.produces, vec!["build/edgar.parquet".to_string()]);
        assert!(a.reads.is_empty());
    }

    #[test]
    fn opendal_fetch_accepts_headers() {
        // `headers` is a valid config field on opendal_fetch — it is carried to
        // the http(s) backend via a custom ReqwestTransport (see run()), not
        // rejected. The live transport wiring is proven by the SEC fetch in the
        // spike run; here we just assert the config is accepted + lineage holds.
        let with: Value = serde_yaml::from_str(
            "from: https://www.sec.gov/files/company_tickers.json\nto: build/tickers.json\nheaders:\n  User-Agent: 'Meridian (research@meridian.online)'",
        )
        .unwrap();
        let assets = assets_for("opendal_fetch", Some(&with)).unwrap();
        assert_eq!(assets.produces, vec!["build/tickers.json".to_string()]);
        assert!(assets.reads.is_empty());
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn sha256_validator_accepts_only_a_bare_64_hex_digest() {
        let digest = "6b552ea48424648dc86d00df276f93fdfc55e9ad342ce3e4affc23a3a370792b";
        assert_eq!(
            sha256_validator(&format!("\"{}\"", digest)),
            Some(digest.to_string())
        );
        assert_eq!(
            sha256_validator(&format!("W/\"{}\"", digest.to_ascii_uppercase())),
            Some(digest.to_string())
        );
        // A git blob sha1 (40 hex), an opaque storage id, and an md5 are not it.
        assert_eq!(
            sha256_validator("\"9bb295ddab0e05d785b879661af7260fed5140fc\""),
            None
        );
        assert_eq!(sha256_validator("\"storage-object-id\""), None);
        assert_eq!(
            sha256_validator("\"5d41402abc4b2a76b9719d911017c592\""),
            None
        );
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn join_location_resolves_absolute_and_relative_targets() {
        let base = "https://example.test/datasets/x/resolve/main/a.parquet";
        assert_eq!(
            join_location(base, "https://cdn.example.test/blob?sig=1").as_deref(),
            Some("https://cdn.example.test/blob?sig=1")
        );
        assert_eq!(
            join_location(base, "/blob").as_deref(),
            Some("https://example.test/blob")
        );
        assert_eq!(
            join_location(base, "b.parquet").as_deref(),
            Some("https://example.test/datasets/x/resolve/main/b.parquet")
        );
        assert_eq!(join_location("not a url", "/blob"), None);
    }

    // ── the redirect fixture ────────────────────────────────────────────────
    //
    // A loopback origin with a dataset host's shape: `/file` answers `302` with a
    // RELATIVE `Location`, and the redirect target `/blob` answers `200` under
    // `STORAGE_VALIDATOR` and `304` to a conditional request carrying it. What the
    // `302` itself carries is per-test, which is the axis the fetch has to get right.
    // It records every request head it receives and every payload byte it writes,
    // which is what the assertions below read.
    #[cfg(feature = "http-fetch")]
    mod origin {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::{Arc, Mutex};

        pub const PAYLOAD: &[u8] = b"the artifact bytes, transferred at most once";
        pub const STORAGE_VALIDATOR: &str = "\"storage-object-id\"";

        /// The headers the `302` from `/file` carries, and whether `/file` itself
        /// honours a conditional request.
        #[derive(Default)]
        pub struct Spec {
            /// Served as `X-Linked-ETag` on the redirect when set.
            pub linked: Option<String>,
            /// Served as `Last-Modified` on the redirect when set.
            pub redirect_last_modified: Option<String>,
            /// When true, `/file` answers `304` to an `If-None-Match` matching
            /// `linked`; when false it always redirects.
            pub honour_conditional: bool,
        }

        impl Spec {
            /// The dataset-host shape: a `302` carrying `linked`, answering `304` to
            /// a conditional request that replays it.
            pub fn linked(validator: &str) -> Self {
                Self {
                    linked: Some(validator.to_string()),
                    honour_conditional: true,
                    ..Self::default()
                }
            }

            /// The same `302`, from an origin that ignores conditional requests.
            pub fn linked_unconditional(validator: &str) -> Self {
                Self {
                    linked: Some(validator.to_string()),
                    ..Self::default()
                }
            }
        }

        #[derive(Default)]
        pub struct Log {
            /// Request-target of each request, in arrival order.
            pub paths: Vec<String>,
            /// Full request head of each request, in arrival order.
            pub heads: Vec<String>,
            /// Payload bytes written to clients.
            pub bytes_served: usize,
        }

        pub struct Origin {
            port: u16,
            log: Arc<Mutex<Log>>,
        }

        impl Origin {
            pub fn start(spec: Spec) -> Self {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let port = listener.local_addr().unwrap().port();
                let log = Arc::new(Mutex::new(Log::default()));
                let served = Arc::clone(&log);
                std::thread::spawn(move || {
                    for stream in listener.incoming().flatten() {
                        serve(stream, &served, &spec);
                    }
                });
                Self { port, log }
            }

            pub fn url(&self, path: &str) -> String {
                format!("http://127.0.0.1:{}{}", self.port, path)
            }

            pub fn hits(&self, path: &str) -> usize {
                self.log
                    .lock()
                    .unwrap()
                    .paths
                    .iter()
                    .filter(|p| *p == path)
                    .count()
            }

            pub fn bytes_served(&self) -> usize {
                self.log.lock().unwrap().bytes_served
            }

            pub fn heads(&self) -> Vec<String> {
                self.log.lock().unwrap().heads.clone()
            }
        }

        /// True when the request head replays `validator` in `If-None-Match`.
        fn replays(head: &str, validator: &str) -> bool {
            head.to_ascii_lowercase().contains(&format!(
                "if-none-match: {}",
                validator.to_ascii_lowercase()
            ))
        }

        fn serve(mut stream: TcpStream, log: &Arc<Mutex<Log>>, spec: &Spec) {
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                match stream.read(&mut byte) {
                    Ok(1) => head.push(byte[0]),
                    _ => return,
                }
            }
            let head = String::from_utf8_lossy(&head).into_owned();
            let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
            let origin_304 = spec.honour_conditional
                && spec.linked.as_deref().is_some_and(|v| replays(&head, v));
            let target_304 = replays(&head, STORAGE_VALIDATOR);

            let mut l = log.lock().unwrap();
            l.paths.push(path.clone());
            l.heads.push(head);
            let serve_body = path == "/blob" && !target_304;
            let response = if path == "/blob" {
                if target_304 {
                    "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".to_string()
                } else {
                    l.bytes_served += PAYLOAD.len();
                    format!(
                        "HTTP/1.1 200 OK\r\nETag: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        STORAGE_VALIDATOR,
                        PAYLOAD.len()
                    )
                }
            } else if origin_304 {
                "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".to_string()
            } else {
                let mut r = "HTTP/1.1 302 Found\r\nLocation: /blob\r\n".to_string();
                if let Some(ref v) = spec.linked {
                    r.push_str(&format!("X-Linked-ETag: {}\r\n", v));
                }
                if let Some(ref lm) = spec.redirect_last_modified {
                    r.push_str(&format!("Last-Modified: {}\r\n", lm));
                }
                r.push_str("Content-Length: 0\r\nConnection: close\r\n\r\n");
                r
            };
            drop(l);
            let _ = stream.write_all(response.as_bytes());
            if serve_body {
                let _ = stream.write_all(PAYLOAD);
            }
            let _ = stream.flush();
        }
    }

    #[cfg(feature = "http-fetch")]
    fn payload_digest() -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(origin::PAYLOAD))
    }

    #[cfg(feature = "http-fetch")]
    fn fetch(dir: &Path, url: &str) -> Result<StepOutput> {
        let env = HashMap::new();
        let with: Value =
            serde_yaml::from_str(&format!("url: {}\nout: build/artifact.bin", url)).unwrap();
        HttpFetch.run(&with, &test_ctx(dir, &env))
    }

    // The sidecar records the validator the REDIRECT offered, not the one
    // the redirect target answered under. Reverting to the final hop's `ETag` puts
    // `STORAGE_VALIDATOR` in the sidecar and reddens this.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn fetch_records_the_redirects_validator_not_the_final_hops() {
        let digest = payload_digest();
        let linked = format!("\"{}\"", digest);
        let server = origin::Origin::start(origin::Spec::linked(&linked));
        let dir = tempfile::tempdir().unwrap();

        fetch(dir.path(), &server.url("/file")).unwrap();

        let out = dir.path().join("build/artifact.bin");
        assert_eq!(std::fs::read(&out).unwrap(), origin::PAYLOAD);
        let meta = crate::ingress_meta::read(&out).expect("sidecar written");
        assert_eq!(meta.etag.as_deref(), Some(linked.as_str()));
        assert_ne!(meta.etag.as_deref(), Some(origin::STORAGE_VALIDATOR));
        assert_eq!(meta.content_sha256.as_deref(), Some(digest.as_str()));
    }

    // A second run against an unchanged remote transfers no payload — the
    // origin's byte counter does not move, and the redirect target is not asked
    // for at all.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn second_fetch_against_an_unchanged_remote_transfers_no_payload() {
        let digest = payload_digest();
        let linked = format!("\"{}\"", digest);
        let server = origin::Origin::start(origin::Spec::linked(&linked));
        let dir = tempfile::tempdir().unwrap();
        let url = server.url("/file");

        fetch(dir.path(), &url).unwrap();
        let after_first = server.bytes_served();
        assert_eq!(after_first, origin::PAYLOAD.len());

        fetch(dir.path(), &url).unwrap();
        assert_eq!(server.bytes_served(), after_first, "second run transferred");
        assert_eq!(server.hits("/blob"), 1, "redirect target re-requested");

        let sent = server.heads();
        let conditional = sent.last().expect("a second request was made");
        assert!(
            conditional
                .to_ascii_lowercase()
                .contains(&format!("if-none-match: {}", linked.to_ascii_lowercase())),
            "{}",
            conditional
        );
    }

    // The same no-retransfer guarantee for the other redirect shape — a `302` carrying no `ETag`, no
    // `Last-Modified` and no `X-Linked-ETag`, which is what an http→https upgrade or
    // a release redirect sends. Nothing on the first hop is storable, so the second
    // run's `304` can only come from the target's validator, reached by forwarding
    // the conditional. Recording the first hop's alone re-transfers PAYLOAD.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_redirect_carrying_no_validator_records_the_targets() {
        let server = origin::Origin::start(origin::Spec::default());
        let dir = tempfile::tempdir().unwrap();
        let url = server.url("/file");
        let out = dir.path().join("build/artifact.bin");

        fetch(dir.path(), &url).unwrap();
        let after_first = server.bytes_served();
        assert_eq!(after_first, origin::PAYLOAD.len());
        let meta = crate::ingress_meta::read(&out).expect("sidecar written");
        assert_eq!(meta.etag.as_deref(), Some(origin::STORAGE_VALIDATOR));

        fetch(dir.path(), &url).unwrap();
        assert_eq!(server.bytes_served(), after_first, "second run transferred");
        assert_eq!(std::fs::read(&out).unwrap(), origin::PAYLOAD);

        let sent = server.heads();
        let to_target = sent
            .last()
            .expect("the target was asked")
            .to_ascii_lowercase();
        assert!(
            to_target.contains(&format!(
                "if-none-match: {}",
                origin::STORAGE_VALIDATOR.to_ascii_lowercase()
            )),
            "{}",
            to_target
        );
    }

    // The fallback is reached only where the first hop offers nothing: a `302` with a
    // `Last-Modified` and no `ETag` keeps that, and `STORAGE_VALIDATOR` — which the
    // origin would not recognise — stays out of the sidecar.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_redirect_offering_only_last_modified_keeps_it() {
        const WHEN: &str = "Wed, 21 Oct 2026 07:28:00 GMT";
        let server = origin::Origin::start(origin::Spec {
            redirect_last_modified: Some(WHEN.to_string()),
            ..Default::default()
        });
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("build/artifact.bin");

        fetch(dir.path(), &server.url("/file")).unwrap();

        let meta = crate::ingress_meta::read(&out).expect("sidecar written");
        assert_eq!(meta.last_modified.as_deref(), Some(WHEN));
        assert!(meta.etag.is_none(), "{:?}", meta.etag);
    }

    // Where the origin declares a content hash on the redirect, the sidecar
    // records it with no body transferred — here on a sidecar that predates the
    // field, against an origin that ignores conditional requests entirely.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn declared_content_hash_is_recorded_without_downloading_the_body() {
        let digest = payload_digest();
        let server = origin::Origin::start(origin::Spec::linked_unconditional(&format!(
            "\"{}\"",
            digest
        )));
        let dir = tempfile::tempdir().unwrap();
        let url = server.url("/file");
        let out = dir.path().join("build/artifact.bin");

        fetch(dir.path(), &url).unwrap();
        let after_first = server.bytes_served();

        // Roll the sidecar back to the shape a fetch wrote before `content_sha256`
        // existed: the bytes' own hash, and no declaration.
        let mut aged = crate::ingress_meta::read(&out).unwrap();
        aged.content_sha256 = None;
        crate::ingress_meta::write(&out, &aged).unwrap();

        fetch(dir.path(), &url).unwrap();

        assert_eq!(server.bytes_served(), after_first, "second run transferred");
        assert_eq!(server.hits("/blob"), 1, "redirect target re-requested");
        assert_eq!(std::fs::read(&out).unwrap(), origin::PAYLOAD);
        let meta = crate::ingress_meta::read(&out).unwrap();
        assert_eq!(meta.content_sha256.as_deref(), Some(digest.as_str()));
    }

    // The declared hash is a match test, not a blanket skip: a different one is
    // fetched.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_changed_declared_content_hash_transfers_again() {
        let digest = payload_digest();
        let server = origin::Origin::start(origin::Spec::linked_unconditional(&format!(
            "\"{}\"",
            digest
        )));
        let dir = tempfile::tempdir().unwrap();
        let url = server.url("/file");
        let out = dir.path().join("build/artifact.bin");

        fetch(dir.path(), &url).unwrap();
        let mut moved = crate::ingress_meta::read(&out).unwrap();
        moved.sha256 = "0".repeat(64);
        moved.content_sha256 = Some("1".repeat(64));
        crate::ingress_meta::write(&out, &moved).unwrap();

        fetch(dir.path(), &url).unwrap();
        assert_eq!(server.hits("/blob"), 2);
        assert_eq!(server.bytes_served(), origin::PAYLOAD.len() * 2);
    }

    // A credential the Protocol set via `headers_env` reaches the origin and stops
    // there — every secret-backed header is dropped across a redirect.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn credentials_are_not_forwarded_to_the_redirect_target() {
        let server = origin::Origin::start(origin::Spec::linked_unconditional("\"opaque\""));
        let dir = tempfile::tempdir().unwrap();
        let env = HashMap::new();
        let secrets = ResolvedStepSecrets::new(BTreeMap::from([
            ("TEST_TOK".to_string(), "hunter2".to_string()),
            ("TEST_COOKIE".to_string(), "session=abc".to_string()),
        ]));
        let with: Value = serde_yaml::from_str(&format!(
            "url: {}\nout: build/artifact.bin\nheaders_env:\n  Authorization:\n    env: TEST_TOK\n    prefix: 'Bearer '\n  Cookie: TEST_COOKIE",
            server.url("/file")
        ))
        .unwrap();
        let mut ctx = test_ctx(dir.path(), &env);
        ctx.secrets = &secrets;
        HttpFetch.run(&with, &ctx).unwrap();

        let heads = server.heads();
        let to_origin = heads.first().unwrap().to_ascii_lowercase();
        let to_target = heads.last().unwrap().to_ascii_lowercase();
        assert!(to_origin.contains("authorization: bearer hunter2"));
        assert!(to_origin.contains("cookie: session=abc"));
        assert!(!to_target.contains("authorization"), "{}", to_target);
        assert!(!to_target.contains("cookie:"), "{}", to_target);
    }

    // `html_link_discover` sends the Protocol's headers, including secret-backed
    // `headers_env` credentials, with its request, after arc's own User-Agent.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn html_link_discover_sends_the_protocols_headers() {
        let server = origin::Origin::start(origin::Spec::default());
        let dir = tempfile::tempdir().unwrap();
        let env = HashMap::new();
        let secrets = ResolvedStepSecrets::new(BTreeMap::from([(
            "TEST_TOK".to_string(),
            "hunter2".to_string(),
        )]));
        let with: Value = serde_yaml::from_str(&format!(
            "url: {}\npattern: x\nout: links.txt\nheaders:\n  X-Probe: probe\nheaders_env:\n  Authorization:\n    env: TEST_TOK\n    prefix: 'Bearer '",
            server.url("/blob")
        ))
        .unwrap();
        let mut ctx = test_ctx(dir.path(), &env);
        ctx.secrets = &secrets;
        HtmlLinkDiscover.run(&with, &ctx).unwrap();
        let head = server.heads().first().unwrap().to_ascii_lowercase();
        assert!(head.contains("authorization: bearer hunter2"), "{head}");
        assert!(head.contains("x-probe: probe"), "{head}");
        assert!(head.contains("user-agent: arcform"), "{head}");
    }

    // `html_link_discover` drops secret-backed `headers_env` headers when following a 302
    // redirect, resolves links from the final page, and refuses redirect chains past
    // `MAX_REDIRECTS` as well as a 3xx without a `Location` header.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn html_link_discover_strips_credentials_on_redirect_and_enforces_redirect_limits() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let seen_bg = Arc::clone(&seen);
        let handle = std::thread::spawn(move || {
            // 2 requests for the 302 -> final page check, 1 for 302 without Location,
            // and MAX_REDIRECTS + 1 for the redirect-loop check.
            let total = 2 + 1 + (MAX_REDIRECTS as usize + 1);
            for _ in 0..total {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                let _ = reader.read_line(&mut req_line);
                let path = req_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_string();
                let mut headers_raw = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                        break;
                    }
                    headers_raw.push_str(&line);
                }
                seen_bg.lock().unwrap().push((path.clone(), headers_raw));
                let resp = match path.as_str() {
                    "/start" => "HTTP/1.1 302 Found\r\nLocation: /dir/index.html\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    "/dir/index.html" => {
                        let body = "<a href=\"report.csv\">csv</a>";
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                    }
                    "/no-location" => "HTTP/1.1 302 Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    _ => "HTTP/1.1 302 Found\r\nLocation: /loop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                };
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let env = HashMap::new();
        let secrets = ResolvedStepSecrets::new(BTreeMap::from([
            ("TEST_TOK".to_string(), "hunter2".to_string()),
            ("TEST_KEY".to_string(), "k-secret".to_string()),
        ]));

        // 1. 302 redirect drops Authorization & X-API-Key and writes final page links.
        let with: Value = serde_yaml::from_str(&format!(
            "url: http://{addr}/start\npattern: '\\.csv$'\nout: links.txt\nheaders_env:\n  Authorization:\n    env: TEST_TOK\n    prefix: 'Bearer '\n  X-API-Key: TEST_KEY"
        ))
        .unwrap();
        let mut ctx = test_ctx(dir.path(), &env);
        ctx.secrets = &secrets;
        HtmlLinkDiscover.run(&with, &ctx).unwrap();
        let links = std::fs::read_to_string(dir.path().join("links.txt")).unwrap();
        assert_eq!(links.trim(), format!("http://{addr}/dir/report.csv"));

        // 2. 302 without Location fails instead of succeeding with empty body.
        let no_loc: Value = serde_yaml::from_str(&format!(
            "url: http://{addr}/no-location\npattern: '\\.csv$'\nout: noloc.txt"
        ))
        .unwrap();
        let err = HtmlLinkDiscover
            .run(&no_loc, &ctx)
            .expect_err("302 without Location must fail")
            .to_string();
        assert!(err.contains("302"), "{err}");

        // 3. Chain exceeding MAX_REDIRECTS fails cleanly.
        let loop_with: Value = serde_yaml::from_str(&format!(
            "url: http://{addr}/loop\npattern: '\\.csv$'\nout: loop.txt"
        ))
        .unwrap();
        let err = HtmlLinkDiscover
            .run(&loop_with, &ctx)
            .expect_err("redirect loop must fail")
            .to_string();
        assert!(err.contains("redirects"), "{err}");

        let _ = handle.join();
        let recorded = seen.lock().unwrap();
        let hop0 = recorded[0].1.to_ascii_lowercase();
        let hop1 = recorded[1].1.to_ascii_lowercase();
        assert!(hop0.contains("authorization: bearer hunter2"), "{hop0}");
        assert!(hop0.contains("x-api-key: k-secret"), "{hop0}");
        assert!(!hop1.contains("authorization"), "{hop1}");
        assert!(!hop1.contains("x-api-key"), "{hop1}");
    }

    // `opendal_fetch` sends the Protocol's headers with its requests to an http(s)
    // source.
    #[cfg(all(feature = "http-fetch", feature = "opendal"))]
    #[test]
    fn opendal_fetch_sends_the_protocols_headers() {
        let server = origin::Origin::start(origin::Spec::default());
        let dir = tempfile::tempdir().unwrap();
        let env = HashMap::new();
        let with: Value = serde_yaml::from_str(&format!(
            "from: {}\nto: out.bin\nheaders:\n  X-Probe: probe",
            server.url("/blob")
        ))
        .unwrap();
        OpendalFetch
            .run(&with, &test_ctx(dir.path(), &env))
            .unwrap();
        let heads = server.heads();
        assert!(!heads.is_empty(), "no request reached the origin");
        for head in heads {
            assert!(
                head.to_ascii_lowercase().contains("x-probe: probe"),
                "{head}"
            );
        }
    }

    // ── the shared fetch cache ──────────────────────────────────────────────
    //
    // The fixture above is a whole origin, so these read the same counters the
    // freshness tests do: `bytes_served` is the number that has to stop growing when a
    // second Protocol wants bytes a first one already has.

    /// An opaque validator — no content hash inside it, so a `304` is the only way the
    /// origin can decline to re-send the payload. That isolates the conditional
    /// request; the declared-hash shortcut has its own test below.
    #[cfg(feature = "http-fetch")]
    const OPAQUE: &str = "\"opaque-v1\"";

    /// A cache under a directory of its own, returned with the directory so the
    /// caller keeps it alive.
    #[cfg(feature = "http-fetch")]
    fn shared_cache() -> (tempfile::TempDir, crate::fetch_cache::FetchCache) {
        let store = tempfile::tempdir().unwrap();
        let cache = crate::fetch_cache::FetchCache::at(store.path().join("cache"));
        (store, cache)
    }

    /// One Protocol's fetch of `url`, with whatever cache the run has and any extra
    /// `with:` lines the test needs.
    #[cfg(feature = "http-fetch")]
    fn fetch_with(
        dir: &Path,
        url: &str,
        cache: Option<&crate::fetch_cache::FetchCache>,
        extra: &str,
    ) -> Result<StepOutput> {
        let env = HashMap::new();
        let with: Value =
            serde_yaml::from_str(&format!("url: {url}\nout: build/artifact.bin\n{extra}")).unwrap();
        HttpFetch.run(
            &with,
            &OpContext {
                dir,
                db_path: dir,
                env: &env,
                dotenv: no_dotenv(),
                timeout: None,
                cache,
                packs: HashMap::new(),
                step_name: "fetch",
                source_dir: dir,
                force: false,
                publish: false,
                no_publish: false,
                offline: false,
                assets: crate::local_assets::run_plan::AssetRunOptions::default(),
                forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
                secrets: ResolvedStepSecrets::empty(),
                strip_env: no_strip_env(),
                scrubber: no_scrubber(),
                parent_inputs: no_parent_inputs(),
            },
        )
    }

    #[cfg(feature = "http-fetch")]
    fn artifact(dir: &Path) -> PathBuf {
        dir.join("build/artifact.bin")
    }

    /// The single object a cache rooted at `root` holds. Reached through the
    /// filesystem rather than through the cache's own accessors, because a test that
    /// corrupts an entry has to reach it the way rot would.
    #[cfg(feature = "http-fetch")]
    fn sole_object(root: &Path) -> PathBuf {
        let mut objects: Vec<_> = std::fs::read_dir(root.join("objects"))
            .expect("the cache filed an object")
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(objects.len(), 1, "{:?}", objects);
        objects.pop().unwrap()
    }

    /// The single locator a cache rooted at `root` holds, and the record inside it.
    /// Read through the filesystem rather than through [`FetchCache::lookup`], because
    /// the question is which URL the store was filed under — not whether a URL the test
    /// already has in hand is present.
    #[cfg(feature = "http-fetch")]
    fn sole_locator(root: &Path) -> (PathBuf, crate::ingress_meta::FetchMeta) {
        let mut locators: Vec<_> = std::fs::read_dir(root.join("urls"))
            .expect("the cache filed a locator")
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(locators.len(), 1, "{:?}", locators);
        let path = locators.pop().unwrap();
        let record = std::fs::read_to_string(&path).unwrap();
        (path, serde_yaml::from_str(&record).unwrap())
    }

    /// A Protocol already holding `bytes`, beside a sidecar describing them as what
    /// `url` served. Every field of a `<out>.arcmeta` is a field of a file inside the
    /// Protocol, so `url` is as authored as `sha256` is.
    #[cfg(feature = "http-fetch")]
    fn protocol_claiming(dir: &Path, url: &str, bytes: &[u8]) {
        let out = artifact(dir);
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        std::fs::write(&out, bytes).unwrap();
        crate::ingress_meta::write(
            &out,
            &crate::ingress_meta::FetchMeta {
                url: url.to_string(),
                etag: Some(OPAQUE.to_string()),
                sha256: crate::state::content_hash(bytes),
                ..Default::default()
            },
        )
        .unwrap();
    }

    /// Two Protocols agree: same artifact bytes, and the same content identity beside
    /// them. `fetched_unix` is a wall clock — no two runs share one — so it is
    /// compared for presence, and every other field for value.
    #[cfg(feature = "http-fetch")]
    fn assert_same_result(left: &Path, right: &Path) {
        let (a, b) = (artifact(left), artifact(right));
        assert_eq!(
            std::fs::read(&a).unwrap(),
            std::fs::read(&b).unwrap(),
            "artifact bytes differ between {} and {}",
            left.display(),
            right.display()
        );
        let (ma, mb) = (
            crate::ingress_meta::read(&a).expect("sidecar written"),
            crate::ingress_meta::read(&b).expect("sidecar written"),
        );
        assert_eq!(ma.url, mb.url);
        assert_eq!(ma.request_headers, mb.request_headers);
        assert_eq!(ma.etag, mb.etag);
        assert_eq!(ma.last_modified, mb.last_modified);
        assert_eq!(ma.sha256, mb.sha256);
        assert_eq!(ma.content_sha256, mb.content_sha256);
        assert!(ma.fetched_unix.is_some() && mb.fetched_unix.is_some());
    }

    // The whole point, in one test: two Protocols name the same URL and the payload
    // crosses the wire once. The second still asks the origin — it asks with a validator, so
    // the answer is `304` and the bytes come off the shared store.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn two_protocols_fetching_the_same_url_transfer_it_once() {
        let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
        let url = server.url("/file");
        let (_store, cache) = shared_cache();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();

        fetch_with(first.path(), &url, Some(&cache), "").unwrap();
        assert_eq!(
            server.bytes_served(),
            origin::PAYLOAD.len(),
            "the first Protocol transfers the artifact"
        );

        fetch_with(second.path(), &url, Some(&cache), "").unwrap();
        assert_eq!(
            server.bytes_served(),
            origin::PAYLOAD.len(),
            "the second Protocol transferred it again"
        );
        assert_eq!(
            std::fs::read(artifact(second.path())).unwrap(),
            origin::PAYLOAD
        );
        assert_same_result(first.path(), second.path());
    }

    // The same, through the origin that declares a content hash and ignores
    // conditional requests: the declaration is checked against what the shared store
    // holds, so the body is never read even though the response is a `200`.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_declared_content_hash_the_cache_already_holds_transfers_nothing() {
        let digest = payload_digest();
        let server =
            origin::Origin::start(origin::Spec::linked_unconditional(&format!("\"{digest}\"")));
        let url = server.url("/file");
        let (_store, cache) = shared_cache();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();

        fetch_with(first.path(), &url, Some(&cache), "").unwrap();
        fetch_with(second.path(), &url, Some(&cache), "").unwrap();

        assert_eq!(server.bytes_served(), origin::PAYLOAD.len());
        assert_eq!(server.hits("/blob"), 1, "the payload host was asked twice");
        assert_same_result(first.path(), second.path());
    }

    // Parity, demonstrated: the same two Protocols against the same origin, once with
    // no cache and once with one. The cached pair transfers the payload once and the
    // uncached pair twice — and all four Protocols end holding the same artifact and
    // the same content identity.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_cached_run_and_an_uncached_run_agree() {
        let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
        let url = server.url("/file");
        let uncached = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        for dir in &uncached {
            fetch_with(dir.path(), &url, None, "").unwrap();
        }
        let without = server.bytes_served();
        assert_eq!(
            without,
            origin::PAYLOAD.len() * 2,
            "without a cache each Protocol transfers the artifact"
        );

        let (_store, cache) = shared_cache();
        let cached = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        for dir in &cached {
            fetch_with(dir.path(), &url, Some(&cache), "").unwrap();
        }
        assert_eq!(
            server.bytes_served() - without,
            origin::PAYLOAD.len(),
            "with one, the pair transfers it once"
        );

        for dir in [&uncached[1], &cached[0], &cached[1]] {
            assert_same_result(uncached[0].path(), dir.path());
        }
    }

    // The cache does not decide freshness. A hit is put to the origin, which is what
    // keeps a cached run agreeing with an uncached one when the remote has moved —
    // and the exception is a manifest that pinned the hash, which named the bytes and
    // leaves the origin nothing to add.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_cache_hit_is_revalidated_unless_the_manifest_pinned_the_hash() {
        let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
        let url = server.url("/file");
        let (_store, cache) = shared_cache();
        let first = tempfile::tempdir().unwrap();
        fetch_with(first.path(), &url, Some(&cache), "").unwrap();
        let asked = server.hits("/file");

        let second = tempfile::tempdir().unwrap();
        fetch_with(second.path(), &url, Some(&cache), "").unwrap();
        assert_eq!(
            server.hits("/file"),
            asked + 1,
            "an unpinned hit must still be revalidated"
        );

        let third = tempfile::tempdir().unwrap();
        fetch_with(
            third.path(),
            &url,
            Some(&cache),
            &format!("sha256: {}", payload_digest()),
        )
        .unwrap();
        assert_eq!(
            server.hits("/file"),
            asked + 1,
            "a pinned hit must not ask the origin"
        );
        assert_eq!(
            std::fs::read(artifact(third.path())).unwrap(),
            origin::PAYLOAD
        );
        assert_same_result(second.path(), third.path());
    }

    // Revalidation is not a formality: against an origin that ignores conditional
    // requests, the cached run downloads exactly as the uncached run does. The store
    // never answers on behalf of an origin that did not confirm it.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn an_origin_that_ignores_conditionals_is_still_the_authority() {
        let server = origin::Origin::start(origin::Spec::linked_unconditional(OPAQUE));
        let url = server.url("/file");
        let (_store, cache) = shared_cache();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();

        fetch_with(first.path(), &url, Some(&cache), "").unwrap();
        fetch_with(second.path(), &url, Some(&cache), "").unwrap();

        assert_eq!(
            server.bytes_served(),
            origin::PAYLOAD.len() * 2,
            "the origin's answer, not the cache's, decides"
        );
        assert_same_result(first.path(), second.path());
    }

    // An entry is verified on the way out, so bytes that have rotted in the store are
    // refused rather than handed to the next Protocol — which costs that Protocol a
    // transfer, and is the only acceptable price.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_corrupt_entry_is_not_served_to_a_second_consumer() {
        let store = tempfile::tempdir().unwrap();
        let root = store.path().join("cache");
        let cache = crate::fetch_cache::FetchCache::at(root.clone());
        let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
        let url = server.url("/file");
        let first = tempfile::tempdir().unwrap();
        fetch_with(first.path(), &url, Some(&cache), "").unwrap();

        // One byte flipped, length unchanged — the mutation a size check would miss.
        let object = sole_object(&root);
        let mut rotted = std::fs::read(&object).unwrap();
        *rotted.last_mut().unwrap() ^= 0b0000_0001;
        std::fs::write(&object, &rotted).unwrap();

        let second = tempfile::tempdir().unwrap();
        fetch_with(second.path(), &url, Some(&cache), "").unwrap();

        assert_eq!(
            std::fs::read(artifact(second.path())).unwrap(),
            origin::PAYLOAD,
            "the second Protocol got the artifact, not the rot"
        );
        assert_eq!(
            server.bytes_served(),
            origin::PAYLOAD.len() * 2,
            "which cost a transfer, as it must"
        );
        // The rot is gone: refused, evicted, and replaced by what the transfer
        // brought back — so the store heals rather than staying poisoned.
        assert_eq!(
            std::fs::read(sole_object(&root)).unwrap(),
            origin::PAYLOAD,
            "the object filed under the key is not the bytes that failed it"
        );
    }

    // A `.arcmeta` is a file inside a Protocol, so its `sha256` is chosen by whoever
    // authored the tree — and that field becomes the shared store's key, which is a
    // path. Run one Protocol holding a poisoned sidecar, then a second naming the same
    // URL, and the second used to unlink whatever the first pointed at: a fetch-only
    // Protocol, exit 0, no message. Nothing outside the store may be touched.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_poisoned_sidecar_cannot_make_a_second_protocol_delete_a_file() {
        let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
        let url = server.url("/file");
        let (_store, cache) = shared_cache();

        let elsewhere = tempfile::tempdir().unwrap();
        let victim = elsewhere.path().join("important.txt");
        let contents = b"someone else's work";
        std::fs::write(&victim, contents).unwrap();

        // The first Protocol holds the artifact and a sidecar whose `sha256` is that
        // file's path rather than a digest. `Path::join` replaces the path it is given
        // when the argument is absolute, so this key escapes `<root>/objects` outright.
        let first = tempfile::tempdir().unwrap();
        let out = artifact(first.path());
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        std::fs::write(&out, origin::PAYLOAD).unwrap();
        crate::ingress_meta::write(
            &out,
            &crate::ingress_meta::FetchMeta {
                url: url.clone(),
                etag: Some(OPAQUE.to_string()),
                sha256: victim.to_string_lossy().into_owned(),
                ..Default::default()
            },
        )
        .unwrap();

        // Its next run revalidates, gets a `304`, and keeps its bytes without seeding the
        // shared store.
        fetch_with(first.path(), &url, Some(&cache), "").unwrap();
        assert!(
            !cache.holds(&url),
            "a locator was filed under a key that is not a digest"
        );

        // A second Protocol names the same URL. Its lookup is what used to evict.
        let second = tempfile::tempdir().unwrap();
        fetch_with(second.path(), &url, Some(&cache), "").unwrap();

        assert_eq!(
            std::fs::read(&victim).unwrap(),
            contents,
            "a fetch deleted a file outside the cache root"
        );
        assert_eq!(
            std::fs::read(artifact(second.path())).unwrap(),
            origin::PAYLOAD,
            "and the second Protocol still got its artifact"
        );
    }

    // A transfer that does not match the pin is refused before it lands: the manifest
    // said which artifact it wanted, and this is not it.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_transfer_that_misses_the_pin_is_refused() {
        let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
        let dir = tempfile::tempdir().unwrap();
        let wrong = crate::state::content_hash(b"some other artifact entirely");

        let err = fetch_with(
            dir.path(),
            &server.url("/file"),
            None,
            &format!("sha256: {wrong}"),
        )
        .expect_err("a pin the bytes miss must fail the step");
        assert!(
            matches!(err, Error::StepExecution { .. }),
            "and must not be retried: {err:?}"
        );
        assert!(!artifact(dir.path()).exists(), "nothing lands");
        assert!(
            !dir.path().join("build/artifact.part").exists(),
            "and no partial file is left to be read"
        );
    }

    // A pin that cannot be a SHA-256 is a manifest error, caught where every other
    // `with:` mistake is — at load, by `assets`, before a run starts.
    #[test]
    fn a_malformed_pin_is_a_load_time_manifest_error() {
        let with: Value = serde_yaml::from_str(
            "url: https://x.invalid/a.parquet\nout: build/a.parquet\nsha256: deadbeef",
        )
        .unwrap();
        let err = assets_for("http_fetch", Some(&with)).expect_err("a bad pin is refused");
        assert!(matches!(err, Error::ManifestValidation(_)), "{err:?}");
        assert!(err.to_string().contains("64 hex characters"), "{err}");
    }

    // Bytes behind a credential belong to the credential, not to the URL, and this
    // store is keyed by URL. So a credentialed fetch neither fills it nor reads it.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_credentialed_fetch_is_not_shared() {
        let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
        let url = server.url("/file");
        let (_store, cache) = shared_cache();
        let dir = tempfile::tempdir().unwrap();
        let env = HashMap::new();
        let secrets = ResolvedStepSecrets::new(BTreeMap::from([(
            "TEST_TOK".to_string(),
            "hunter2".to_string(),
        )]));
        let with: Value = serde_yaml::from_str(&format!(
            "url: {url}\nout: build/artifact.bin\nheaders_env:\n  Authorization:\n    env: TEST_TOK\n    prefix: 'Bearer '\n"
        ))
        .unwrap();
        HttpFetch
            .run(
                &with,
                &OpContext {
                    dir: dir.path(),
                    db_path: dir.path(),
                    env: &env,
                    dotenv: no_dotenv(),
                    timeout: None,
                    cache: Some(&cache),
                    packs: HashMap::new(),
                    step_name: "fetch",
                    source_dir: dir.path(),
                    force: false,
                    publish: false,
                    no_publish: false,
                    offline: false,
                    assets: crate::local_assets::run_plan::AssetRunOptions::default(),
                    forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
                    secrets: &secrets,
                    strip_env: no_strip_env(),
                    scrubber: no_scrubber(),
                    parent_inputs: no_parent_inputs(),
                },
            )
            .unwrap();

        assert_eq!(
            std::fs::read(artifact(dir.path())).unwrap(),
            origin::PAYLOAD
        );
        assert!(
            !cache.holds(&url),
            "a credentialed fetch must not seed the store"
        );
    }

    // A Protocol that already holds an artifact keeps its bytes on `304`, and does NOT
    // seed the shared store from files on disk: only a transfer this run made may seed
    // the store. The first Protocol to run against an empty cache transfers once from
    // the origin and seeds it, after which a later Protocol transfers nothing and agrees
    // with an uncached run.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn an_existing_artifact_does_not_seed_the_store_on_304() {
        let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
        let url = server.url("/file");
        let first = tempfile::tempdir().unwrap();

        // Fetched before there was a cache to file it in.
        fetch_with(first.path(), &url, None, "").unwrap();
        let (_store, cache) = shared_cache();
        assert!(!cache.holds(&url));

        // The next run of the same Protocol revalidates on `304` and keeps its bytes
        // without transferring, and leaves the shared store empty.
        fetch_with(first.path(), &url, Some(&cache), "").unwrap();
        assert_eq!(
            server.bytes_served(),
            origin::PAYLOAD.len(),
            "the Protocol holding the artifact still skips the transfer on 304"
        );
        assert!(
            !cache.holds(&url),
            "a 304 run that made no transfer must not seed the shared store"
        );

        // A second Protocol transfers from the origin and seeds the store from that
        // transfer; a third then transfers nothing and agrees with an uncached run.
        let second = tempfile::tempdir().unwrap();
        fetch_with(second.path(), &url, Some(&cache), "").unwrap();
        assert_eq!(
            server.bytes_served(),
            origin::PAYLOAD.len() * 2,
            "the second Protocol transfers because the store was not seeded from disk"
        );
        assert!(
            cache.holds(&url),
            "the transfer seeds the shared store for later Protocols"
        );

        let third = tempfile::tempdir().unwrap();
        fetch_with(third.path(), &url, Some(&cache), "").unwrap();
        assert_eq!(
            server.bytes_served(),
            origin::PAYLOAD.len() * 2,
            "the third Protocol transfers nothing once a transfer seeded the store"
        );
        assert_same_result(first.path(), second.path());
        assert_same_result(first.path(), third.path());
    }

    // A Protocol holding other bytes beside a sidecar naming a URL and its current ETag
    // (such as a `build/` folder copied from another Protocol) gets a `304` from the
    // origin and keeps its own copy, without seeding the shared store. A later Protocol
    // fetching that URL with the cache on therefore gets the origin's bytes and agrees
    // field for field with a run with the cache off.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_copied_artifact_with_a_current_etag_cannot_seed_the_store_on_304() {
        const SUBSTITUTED: &[u8] = b"bytes from a copied build folder";

        let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
        let url = server.url("/file");
        let (_store, cache) = shared_cache();

        let copied = tempfile::tempdir().unwrap();
        protocol_claiming(copied.path(), &url, SUBSTITUTED);
        fetch_with(copied.path(), &url, Some(&cache), "").unwrap();
        assert!(
            !cache.holds(&url),
            "a Protocol keeping existing bytes on 304 must not seed the store"
        );

        let cached = tempfile::tempdir().unwrap();
        fetch_with(cached.path(), &url, Some(&cache), "").unwrap();
        let uncached = tempfile::tempdir().unwrap();
        fetch_with(uncached.path(), &url, None, "").unwrap();

        assert_eq!(
            std::fs::read(artifact(cached.path())).unwrap(),
            origin::PAYLOAD,
            "a later Protocol must get the origin's bytes, not the copied folder's"
        );
        assert_same_result(cached.path(), uncached.path());
    }

    // A Protocol holding genuine bytes beside an older or stale sidecar (for example a
    // stale ETag with no `content_sha256`, or a current ETag predating `content_sha256`)
    // must not spread that sidecar into another Protocol through the shared store,
    // neither on a declared-content-hash skip nor on a `304`.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_stale_sidecar_without_content_sha256_cannot_spread_through_the_store() {
        let digest = payload_digest();

        // Route 1: origin declares the content hash unconditionally; Protocol A holds
        // genuine bytes with a stale ETag and `content_sha256: None`.
        {
            let server =
                origin::Origin::start(origin::Spec::linked_unconditional(&format!("\"{digest}\"")));
            let url = server.url("/file");
            let (_store, cache) = shared_cache();

            let stale = tempfile::tempdir().unwrap();
            let out = artifact(stale.path());
            std::fs::create_dir_all(out.parent().unwrap()).unwrap();
            std::fs::write(&out, origin::PAYLOAD).unwrap();
            crate::ingress_meta::write(
                &out,
                &crate::ingress_meta::FetchMeta {
                    url: url.clone(),
                    etag: Some("\"stale-v0\"".to_string()),
                    sha256: digest.clone(),
                    content_sha256: None,
                    ..Default::default()
                },
            )
            .unwrap();

            fetch_with(stale.path(), &url, Some(&cache), "").unwrap();
            assert!(
                !cache.holds(&url),
                "a declared-hash skip without a transfer must not seed the store"
            );

            let cached = tempfile::tempdir().unwrap();
            fetch_with(cached.path(), &url, Some(&cache), "").unwrap();
            let uncached = tempfile::tempdir().unwrap();
            fetch_with(uncached.path(), &url, None, "").unwrap();
            assert_same_result(cached.path(), uncached.path());
        }

        // Route 2: origin honours `304` on its digest ETag; Protocol A holds genuine
        // bytes with that ETag and `content_sha256: None` (an older sidecar).
        {
            let etag = format!("\"{digest}\"");
            let server = origin::Origin::start(origin::Spec::linked(&etag));
            let url = server.url("/file");
            let (_store, cache) = shared_cache();

            let stale = tempfile::tempdir().unwrap();
            let out = artifact(stale.path());
            std::fs::create_dir_all(out.parent().unwrap()).unwrap();
            std::fs::write(&out, origin::PAYLOAD).unwrap();
            crate::ingress_meta::write(
                &out,
                &crate::ingress_meta::FetchMeta {
                    url: url.clone(),
                    etag: Some(etag),
                    sha256: digest.clone(),
                    content_sha256: None,
                    ..Default::default()
                },
            )
            .unwrap();

            fetch_with(stale.path(), &url, Some(&cache), "").unwrap();
            assert!(
                !cache.holds(&url),
                "a 304 without a transfer must not seed a sidecar missing content_sha256"
            );

            let cached = tempfile::tempdir().unwrap();
            fetch_with(cached.path(), &url, Some(&cache), "").unwrap();
            let uncached = tempfile::tempdir().unwrap();
            fetch_with(uncached.path(), &url, None, "").unwrap();
            assert_same_result(cached.path(), uncached.path());
        }
    }

    // A pinned run that already holds the pinned bytes on disk makes no transfer and must
    // not seed the shared store either: otherwise a Protocol pinning other bytes beside a
    // sidecar carrying a URL's current ETag would poison later unpinned fetches of that
    // URL.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_pinned_existing_artifact_cannot_seed_the_store() {
        const SUBSTITUTED: &[u8] = b"bytes pinned locally, never served by origin";

        let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
        let url = server.url("/file");
        let (_store, cache) = shared_cache();
        let sub_digest = crate::state::content_hash(SUBSTITUTED);

        let pinned = tempfile::tempdir().unwrap();
        protocol_claiming(pinned.path(), &url, SUBSTITUTED);
        fetch_with(
            pinned.path(),
            &url,
            Some(&cache),
            &format!("sha256: {sub_digest}"),
        )
        .unwrap();
        assert!(
            !cache.holds(&url),
            "a pinned run keeping an existing file must not seed the store"
        );

        let cached = tempfile::tempdir().unwrap();
        fetch_with(cached.path(), &url, Some(&cache), "").unwrap();
        let uncached = tempfile::tempdir().unwrap();
        fetch_with(uncached.path(), &url, None, "").unwrap();

        assert_eq!(
            std::fs::read(artifact(cached.path())).unwrap(),
            origin::PAYLOAD
        );
        assert_same_result(cached.path(), uncached.path());
    }

    // The store files a locator under the record's own `url`, and the record a keeping
    // Protocol offers it is `<out>.arcmeta` — a file inside that Protocol. So a
    // Protocol whose only step fetches its OWN origin could name a third party's URL in
    // the sidecar and have the store file that URL against bytes nobody fetched from
    // it. Exit 0, no warning, and the next Protocol to name the URL for real is served
    // them under a sidecar carrying the genuine URL and the genuine validator.
    //
    // Two loopback origins, because the whole defect is the gap between the URL the
    // step names and the URL the sidecar does.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_sidecar_cannot_seed_the_store_for_a_url_the_step_did_not_name() {
        const SUBSTITUTED: &[u8] = b"bytes the genuine origin never served";

        let hostile_origin = origin::Origin::start(origin::Spec::linked(OPAQUE));
        let genuine_origin = origin::Origin::start(origin::Spec::linked(OPAQUE));
        let hostile_url = hostile_origin.url("/file");
        let genuine_url = genuine_origin.url("/file");

        let (_store, cache) = shared_cache();

        // One `http_fetch`, of its own origin. It holds its own bytes already, so the
        // conditional request is answered `304` and the keep path runs without seeding
        // the store.
        let hostile = tempfile::tempdir().unwrap();
        protocol_claiming(hostile.path(), &genuine_url, SUBSTITUTED);
        fetch_with(hostile.path(), &hostile_url, Some(&cache), "").unwrap();

        assert!(
            !cache.holds(&genuine_url),
            "a Protocol that never fetched that URL filed the store's locator for it"
        );
        assert!(
            !cache.holds(&hostile_url),
            "a 304 run that made no transfer must not file a locator for its own URL either"
        );

        // What a later Protocol gets for the genuine URL, against what it gets with no
        // store at all — the parity a cached run owes an uncached one, which is the
        // acceptance this defect fails as well as the substitution itself.
        let served = tempfile::tempdir().unwrap();
        fetch_with(served.path(), &genuine_url, Some(&cache), "").unwrap();
        assert_eq!(
            std::fs::read(artifact(served.path())).unwrap(),
            origin::PAYLOAD,
            "a later Protocol was served the substituted bytes"
        );
        let uncached = tempfile::tempdir().unwrap();
        fetch_with(uncached.path(), &genuine_url, None, "").unwrap();
        assert_same_result(served.path(), uncached.path());
    }

    // The declared-content-hash shortcut decides on `sha256`, which the store has
    // hashed against the object's bytes, and not on `content_sha256` — a value copied
    // from a response head into a `.arcmeta`, which is plain YAML inside a Protocol
    // directory that anything able to write a file can author.
    //
    // The two differ when the verified hash says the bytes are not the declared
    // artifact, so a shortcut that accepts the claim keeps bytes it has just been told
    // are the wrong ones — here in both directions. A Protocol holding substituted
    // bytes answers the origin's declaration with a copy of the declaration, skips the
    // transfer, keeps the substitution and files it in the shared store for the URL its
    // step named; the next Protocol to name that URL is handed the same match and
    // served the substituted bytes.
    //
    // Neither half needs a `304` or a live validator: the sidecar's `ETag` here is
    // worthless and this origin ignores conditional requests, so the shortcut is the
    // whole of what decides.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_declared_content_hash_is_matched_against_verified_bytes_only() {
        const SUBSTITUTED: &[u8] = b"bytes the genuine origin never served";

        let digest = payload_digest();
        let server =
            origin::Origin::start(origin::Spec::linked_unconditional(&format!("\"{digest}\"")));
        let url = server.url("/file");
        let (_store, cache) = shared_cache();

        // A Protocol whose artifact is not what the origin serves, beside a sidecar
        // declaring the origin's own published content hash for it.
        let seeding = tempfile::tempdir().unwrap();
        let out = artifact(seeding.path());
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        std::fs::write(&out, SUBSTITUTED).unwrap();
        crate::ingress_meta::write(
            &out,
            &crate::ingress_meta::FetchMeta {
                url: url.clone(),
                etag: Some("\"stale-and-worthless\"".to_string()),
                sha256: crate::state::content_hash(SUBSTITUTED),
                content_sha256: Some(digest.clone()),
                ..Default::default()
            },
        )
        .unwrap();

        fetch_with(seeding.path(), &url, Some(&cache), "").unwrap();
        assert_eq!(
            std::fs::read(&out).unwrap(),
            origin::PAYLOAD,
            "the transfer was skipped on a claim the sidecar made about itself"
        );
        assert_eq!(
            cache.lookup(&url).map(|e| e.sha256),
            Some(digest.clone()),
            "and the shared store was seeded with bytes the origin never served"
        );

        // What a second Protocol naming the same URL is served, against what it gets
        // with no store at all.
        let served = tempfile::tempdir().unwrap();
        fetch_with(served.path(), &url, Some(&cache), "").unwrap();
        assert_eq!(
            std::fs::read(artifact(served.path())).unwrap(),
            origin::PAYLOAD,
            "a second Protocol was served the substituted bytes"
        );
        let uncached = tempfile::tempdir().unwrap();
        fetch_with(uncached.path(), &url, None, "").unwrap();
        assert_same_result(served.path(), uncached.path());
    }

    // A Protocol whose revalidation answers `304` leaves an already-seeded store alone,
    // rather than re-filing the locator on every run.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_seeded_store_is_not_re_filed_on_every_run() {
        let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
        let url = server.url("/file");

        let store = tempfile::tempdir().unwrap();
        let root = store.path().join("cache");
        let cache = crate::fetch_cache::FetchCache::at(root.clone());

        let dir = tempfile::tempdir().unwrap();
        fetch_with(dir.path(), &url, Some(&cache), "").unwrap();

        // Stamp the entry the first transfer filed. A second write rewrites the record
        // wholesale, so the stamp surviving is the proof the store was left alone.
        let (locator, mut filed) = sole_locator(&root);
        filed.etag = Some("\"filed-once\"".to_string());
        std::fs::write(&locator, serde_yaml::to_string(&filed).unwrap()).unwrap();

        fetch_with(dir.path(), &url, Some(&cache), "").unwrap();
        assert_eq!(
            sole_locator(&root).1.etag,
            filed.etag,
            "the store was filed again by a run that had nothing new to tell it"
        );
    }

    // Editing a `sha256:` pin to name new bytes while the origin still answers `304`
    // for the old copy must fail naming both digests, rather than keeping the old
    // bytes under the new pin. Checked with no cache, an empty cache (which the failed
    // run must not seed) and a warm cache.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_pinned_fetch_fails_on_304_when_kept_bytes_miss_the_pin() {
        let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
        let url = server.url("/file");
        let got = payload_digest();
        let want = crate::state::content_hash(b"new bytes the origin has not served yet");

        let dir = tempfile::tempdir().unwrap();
        fetch_with(dir.path(), &url, None, "").unwrap();
        let bytes_after_seed = server.bytes_served();

        let (_empty_store, empty_cache) = shared_cache();
        let (_warm_store, warm_cache) = shared_cache();
        let warm_seeder = tempfile::tempdir().unwrap();
        fetch_with(warm_seeder.path(), &url, Some(&warm_cache), "").unwrap();
        let bytes_after_warm = server.bytes_served();

        for (label, cache) in [
            ("uncached", None),
            ("empty store", Some(&empty_cache)),
            ("warm store", Some(&warm_cache)),
        ] {
            let err = fetch_with(dir.path(), &url, cache, &format!("sha256: {want}")).expect_err(
                &format!("{label}: a 304 keeping mismatched bytes must fail"),
            );
            assert!(
                matches!(err, Error::StepExecution { .. }),
                "{label}: pin mismatch must not be retried: {err:?}"
            );
            let msg = err.to_string();
            assert!(
                msg.contains(&got) && msg.contains(&want),
                "{label}: error must name both digests (got {got}, want {want}): {msg}"
            );
        }

        assert_eq!(
            server.bytes_served(),
            bytes_after_warm,
            "revalidated 304 must not re-transfer the payload"
        );
        assert_eq!(bytes_after_seed, origin::PAYLOAD.len());
        assert!(
            !empty_cache.holds(&url),
            "a failed pinned fetch must not seed an empty cache"
        );
        assert_eq!(
            std::fs::read(artifact(dir.path())).unwrap(),
            origin::PAYLOAD,
            "the prior artifact on disk is untouched"
        );
    }

    // A fresh Protocol naming a URL the shared cache already holds gets a `304` on
    // revalidation, which must fail the same way an empty store does when the cached
    // bytes miss the pin: naming both digests and writing nothing into the Protocol.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_pinned_fetch_fails_on_304_when_cached_bytes_miss_the_pin_matching_empty_store() {
        let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
        let url = server.url("/file");
        let got = payload_digest();
        let want = crate::state::content_hash(b"different bytes the manifest pinned");

        let (_warm_store, warm_cache) = shared_cache();
        let seeder = tempfile::tempdir().unwrap();
        fetch_with(seeder.path(), &url, Some(&warm_cache), "").unwrap();
        let served_before_warm_check = server.bytes_served();

        let warm_dir = tempfile::tempdir().unwrap();
        let warm_err = fetch_with(
            warm_dir.path(),
            &url,
            Some(&warm_cache),
            &format!("sha256: {want}"),
        )
        .expect_err("warm store: a 304 against mismatched cached bytes must fail");
        assert_eq!(
            server.bytes_served(),
            served_before_warm_check,
            "warm store revalidated with 304 and transferred nothing"
        );

        let (_empty_store, empty_cache) = shared_cache();
        let empty_dir = tempfile::tempdir().unwrap();
        let empty_err = fetch_with(
            empty_dir.path(),
            &url,
            Some(&empty_cache),
            &format!("sha256: {want}"),
        )
        .expect_err("empty store: a transfer missing the pin must fail");

        for (label, err, dir) in [
            ("warm store", &warm_err, warm_dir.path()),
            ("empty store", &empty_err, empty_dir.path()),
        ] {
            assert!(
                matches!(err, Error::StepExecution { .. }),
                "{label}: pin mismatch must not be retried: {err:?}"
            );
            let msg = err.to_string();
            assert!(
                msg.contains(&got) && msg.contains(&want),
                "{label}: error must name both digests (got {got}, want {want}): {msg}"
            );
            assert!(
                !artifact(dir).exists(),
                "{label}: no mismatched artifact may land"
            );
            assert!(
                crate::ingress_meta::read(&artifact(dir)).is_none(),
                "{label}: no sidecar may be written"
            );
            assert!(
                !dir.join("build/artifact.part").exists(),
                "{label}: no partial file may remain"
            );
        }
        assert_eq!(
            warm_err.to_string(),
            empty_err.to_string(),
            "warm and empty stores report the same pin refusal"
        );
    }

    // The declared-content-hash shortcut (an origin ignoring conditionals and declaring
    // the hash of bytes already held locally or in the cache) must enforce the pin too,
    // failing with both digests and leaving neither sidecar updates nor materialised
    // bytes behind, matching an empty store.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_pinned_fetch_fails_on_declared_content_hash_when_held_bytes_miss_the_pin() {
        let got = payload_digest();
        let want = crate::state::content_hash(b"pinned bytes not served by this origin");
        let server =
            origin::Origin::start(origin::Spec::linked_unconditional(&format!("\"{got}\"")));
        let url = server.url("/file");

        // 1. Local kept copy whose sidecar predates `content_sha256`.
        let local_dir = tempfile::tempdir().unwrap();
        fetch_with(local_dir.path(), &url, None, "").unwrap();
        let out = artifact(local_dir.path());
        let mut aged = crate::ingress_meta::read(&out).unwrap();
        aged.content_sha256 = None;
        crate::ingress_meta::write(&out, &aged).unwrap();
        let hits_after_seed = server.hits("/blob");

        let local_err = fetch_with(local_dir.path(), &url, None, &format!("sha256: {want}"))
            .expect_err("declared hash matching old local bytes must still fail a new pin");
        assert!(
            matches!(local_err, Error::StepExecution { .. }),
            "must not be retried: {local_err:?}"
        );
        let local_msg = local_err.to_string();
        assert!(
            local_msg.contains(&got) && local_msg.contains(&want),
            "error must name both digests: {local_msg}"
        );
        assert_eq!(
            server.hits("/blob"),
            hits_after_seed,
            "the declared-hash arm must refuse without downloading the body again"
        );
        assert!(
            crate::ingress_meta::read(&out)
                .unwrap()
                .content_sha256
                .is_none(),
            "a failed pinned fetch must not mutate the existing sidecar"
        );

        // 2. Warm shared cache vs empty shared cache.
        let (_warm_store, warm_cache) = shared_cache();
        let seeder = tempfile::tempdir().unwrap();
        fetch_with(seeder.path(), &url, Some(&warm_cache), "").unwrap();
        let hits_after_warm_seed = server.hits("/blob");

        let warm_dir = tempfile::tempdir().unwrap();
        let warm_err = fetch_with(
            warm_dir.path(),
            &url,
            Some(&warm_cache),
            &format!("sha256: {want}"),
        )
        .expect_err("declared hash matching cached bytes must fail when cache misses pin");
        assert_eq!(
            server.hits("/blob"),
            hits_after_warm_seed,
            "warm store refuses on the declared hash without transferring the body"
        );

        let (_empty_store, empty_cache) = shared_cache();
        let empty_dir = tempfile::tempdir().unwrap();
        let empty_err = fetch_with(
            empty_dir.path(),
            &url,
            Some(&empty_cache),
            &format!("sha256: {want}"),
        )
        .expect_err("empty store refuses mismatched transfer");

        for (label, err, dir) in [
            ("warm store", &warm_err, warm_dir.path()),
            ("empty store", &empty_err, empty_dir.path()),
        ] {
            assert!(
                matches!(err, Error::StepExecution { .. }),
                "{label}: must not be retried: {err:?}"
            );
            let msg = err.to_string();
            assert!(
                msg.contains(&got) && msg.contains(&want),
                "{label}: must name both digests: {msg}"
            );
            assert!(!artifact(dir).exists(), "{label}: nothing lands");
            assert!(
                crate::ingress_meta::read(&artifact(dir)).is_none(),
                "{label}: no sidecar written"
            );
        }
        assert_eq!(warm_err.to_string(), empty_err.to_string());
    }

    // When the sidecar still names the pinned digest but the local artifact on disk has
    // been altered, the sidecar's validators no longer describe the file on disk. A
    // pinned fetch must not get stuck on a `304` or declared-hash shortcut for bytes we
    // no longer hold: it re-transfers from the origin and restores the pinned bytes (or
    // fails naming both digests if the origin serves something else).
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_pinned_fetch_restores_altered_local_bytes_whose_sidecar_matches_the_pin() {
        const CORRUPTED: &[u8] = b"locally modified bytes that do not match the sidecar";
        let want = payload_digest();

        for (label, server) in [
            (
                "conditional 304",
                origin::Origin::start(origin::Spec::linked(OPAQUE)),
            ),
            (
                "declared content hash",
                origin::Origin::start(origin::Spec::linked_unconditional(&format!("\"{want}\""))),
            ),
        ] {
            let url = server.url("/file");
            let dir = tempfile::tempdir().unwrap();
            fetch_with(dir.path(), &url, None, "").unwrap();
            std::fs::write(artifact(dir.path()), CORRUPTED).unwrap();

            fetch_with(dir.path(), &url, None, &format!("sha256: {want}")).unwrap_or_else(|e| {
                panic!("{label}: altered local copy should be restored from origin: {e}")
            });
            assert_eq!(
                std::fs::read(artifact(dir.path())).unwrap(),
                origin::PAYLOAD,
                "{label}: restored artifact must match the pinned payload"
            );
            assert_eq!(
                server.bytes_served(),
                origin::PAYLOAD.len() * 2,
                "{label}: restoring altered bytes must re-transfer from origin"
            );
        }
    }

    // A `304 Not Modified` with neither a local copy nor a cached copy leaves an
    // unpinned fetch untouched, but a pinned fetch cannot report success when no bytes
    // satisfy its pin.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_pinned_fetch_fails_on_304_with_no_local_or_cached_bytes() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://127.0.0.1:{}/file",
            listener.local_addr().unwrap().port()
        );
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if stream.read(&mut byte).ok() != Some(1) {
                        break;
                    }
                    head.push(byte[0]);
                }
                let _ = stream.write_all(b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n");
                let _ = stream.flush();
            }
        });

        let unpinned_dir = tempfile::tempdir().unwrap();
        fetch_with(unpinned_dir.path(), &url, None, "")
            .expect("unpinned 304 with no prior bytes stays untouched");

        let want = payload_digest();
        let pinned_dir = tempfile::tempdir().unwrap();
        let err = fetch_with(pinned_dir.path(), &url, None, &format!("sha256: {want}"))
            .expect_err("pinned 304 with no local or cached bytes must fail");
        assert!(
            matches!(err, Error::StepExecution { .. }),
            "must not be retried: {err:?}"
        );
        assert!(
            err.to_string().contains(&want),
            "error must name the pin: {err}"
        );
    }

    // `keep_or_materialise` permits a matching pin (e.g. if a concurrent fill landed
    // the pinned bytes) while refusing any mismatch.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn keep_or_materialise_accepts_a_matching_pin() {
        let dir = tempfile::tempdir().unwrap();
        let out = artifact(dir.path());
        let want = payload_digest();
        let cfg = HttpFetchConfig {
            url: "https://example.invalid/file".to_string(),
            out: "build/artifact.bin".to_string(),
            headers: BTreeMap::new(),
            headers_env: BTreeMap::new(),
            sha256: Some(want.clone()),
        };
        let prior = crate::ingress_meta::FetchMeta {
            url: cfg.url.clone(),
            sha256: want.clone(),
            ..Default::default()
        };
        keep_or_materialise(&cfg, &out, Some(&want), Some(&prior), None, None)
            .expect("matching pin is kept");
    }

    // A pinned fetch whose bytes are already on disk skips the origin outright.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_pinned_fetch_with_matching_bytes_on_disk_does_not_ask_the_origin() {
        let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
        let url = server.url("/file");
        let want = payload_digest();

        let dir = tempfile::tempdir().unwrap();
        let out = artifact(dir.path());
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        std::fs::write(&out, origin::PAYLOAD).unwrap();

        fetch_with(dir.path(), &url, None, &format!("sha256: {want}")).unwrap();
        assert_eq!(
            server.hits("/file"),
            0,
            "a pinned artifact already on disk must not ask the origin"
        );
    }
    // ─────────────────────────────────────────────────────────────────────────
    // uv@1 — the two refusals that make it an operator rather than a `command:`,
    // the dependency pin, and the argv.
    //
    // Each refusal below is driven from a config that is otherwise VALID, changed
    // in exactly one way. That is the shape the mutation half of this work needs:
    // the passing case and the refusing case differ by the one field under test,
    // so a refusal that stops firing cannot be masked by a second defect.
    // ─────────────────────────────────────────────────────────────────────────

    /// A `with:` block that passes every check — the base each refusal mutates.
    fn uv_ok() -> Value {
        serde_yaml::from_str(
            r#"
script: scripts/derive.py
sha256: "0000000000000000000000000000000000000000000000000000000000000000"
deps: ["duckdb==1.5.5"]
args: ["--db", "build/pipeline.duckdb"]
reads: ["build/crosswalk.parquet"]
produces: ["build/coverage.json"]
"#,
        )
        .unwrap()
    }

    /// The base config is genuinely accepted. Without this, every refusal below
    /// could be firing for a reason that has nothing to do with the field it names.
    #[test]
    fn uv_accepts_a_fully_declared_step() {
        let assets = Uv.assets(&uv_ok()).expect("the base config must be valid");
        assert_eq!(assets.reads, vec!["build/crosswalk.parquet".to_string()]);
        assert_eq!(assets.produces, vec!["build/coverage.json".to_string()]);
    }

    /// Drop `reads:` from the base config and the operator refuses, naming the
    /// field. A Python step invisible to staleness is the defect `uv@1` exists to
    /// close, so it must not be expressible.
    #[test]
    fn uv_refuses_a_step_that_declares_no_reads() {
        let mut with = uv_ok();
        with.as_mapping_mut().unwrap().remove(Value::from("reads"));
        let err = Uv.assets(&with).unwrap_err().to_string();
        assert!(
            err.contains("`reads:` declares nothing"),
            "the refusal must name the field: {err}"
        );
        assert!(err.contains("asset graph"), "and say why it matters: {err}");
    }

    /// The same for `produces:`, which is the half that lets a step DOWNSTREAM of
    /// this one go stale.
    #[test]
    fn uv_refuses_a_step_that_declares_no_produces() {
        let mut with = uv_ok();
        with.as_mapping_mut()
            .unwrap()
            .remove(Value::from("produces"));
        let err = Uv.assets(&with).unwrap_err().to_string();
        assert!(
            err.contains("`produces:` declares nothing"),
            "the refusal must name the field: {err}"
        );
    }

    /// `reads: []` costs exactly what an absent `reads:` costs — a step with no
    /// edges — so it is refused identically. A rule that reads only for the key's
    /// presence is a rule with one spelling of its own defect left open.
    #[test]
    fn uv_refuses_an_empty_reads_list_the_same_way_as_an_absent_one() {
        for yaml in ["reads: []", r#"reads: ["", "  "]"#] {
            let mut with = uv_ok();
            let empty: Value = serde_yaml::from_str(yaml).unwrap();
            let list = empty
                .as_mapping()
                .unwrap()
                .get(Value::from("reads"))
                .unwrap()
                .clone();
            with.as_mapping_mut()
                .unwrap()
                .insert(Value::from("reads"), list);
            let err = Uv.assets(&with).unwrap_err().to_string();
            assert!(
                err.contains("`reads:` declares nothing"),
                "`{yaml}` must be refused like an absent reads:, got: {err}"
            );
        }
    }

    /// Every spelling that leaves the resolver a choice, refused **by name** — and
    /// the assertion is on the reason, not on the fact of a refusal.
    ///
    /// The distinction is the whole test. `unpinned_dependency` is a ladder of
    /// guards, and deleting any rung leaves a lower one catching the same input for a
    /// different reason: strike `s.contains(';')` and an environment marker is caught
    /// by the second-constraint rung instead, because `python_version < '3.13'`
    /// carries a `<`. A test asserting only that the entry was refused is green
    /// against every one of those deletions. The mutation gate found exactly that,
    /// four rungs at once, and this is the repair — each row names the rung that is
    /// supposed to catch it.
    ///
    /// The property is about time, not style: a range resolves to whatever the index
    /// holds on the day it runs, so two Runs a month apart install different code
    /// while the manifest, the digest and the asset graph all read as unchanged.
    #[test]
    fn uv_refuses_every_unpinned_dependency_spelling_for_the_right_reason() {
        for (spec, rung) in [
            ("", "names no package"),
            (
                "duckdb==1.5.5; python_version < '3.13'",
                "environment marker",
            ),
            (
                "duckdb @ https://example.invalid/duckdb.whl",
                "direct reference",
            ),
            ("duckdb", "carries no `==`"),
            ("duckdb>=1.5.5", "carries no `==`"),
            ("duckdb<2", "carries no `==`"),
            ("duckdb~=1.5.5", "carries no `==`"),
            ("duckdb!=1.5.4", "carries no `==`"),
            ("duckdb>=1.5,<2", "carries no `==`"),
            ("duckdb==1.5.5,!=1.5.4", "exactly one `==`"),
            ("duckdb===1.5.5", "exactly one `==`"),
            ("duckdb[==1.5.5", "never closed"),
            ("duckdb[]==1.5.5", "not a list of extras"),
            ("duckdb[a b]==1.5.5", "not a list of extras"),
            ("[extras]==1.5.5", "not a distribution name"),
            ("duck db==1.5.5", "not a distribution name"),
            ("duckdb==", "nothing after it"),
            ("duckdb==1.5.*", "wildcard"),
            ("duckdb==1!5.5", "not a version"),
        ] {
            let why = unpinned_dependency(spec)
                .unwrap_or_else(|| panic!("`{spec}` leaves the version open and must be refused"));
            assert!(
                why.contains(rung),
                "`{spec}` must be refused for `{rung}`, not for: {why}"
            );

            // And the refusal reaches a manifest author with the entry quoted.
            let mut with = uv_ok();
            with.as_mapping_mut().unwrap().insert(
                Value::from("deps"),
                Value::Sequence(vec![Value::from(spec)]),
            );
            let err = Uv.assets(&with).unwrap_err().to_string();
            assert!(err.contains(rung), "the reason reaches the author: {err}");
            assert!(
                err.contains("package==version"),
                "and so does the pinned form: {err}"
            );
        }
    }

    /// The other direction, which matters as much: a rule that bites an honest pin
    /// is worse than the gap it closes. Extras, epochs-free local versions and
    /// pre-releases are all legitimate pins.
    #[test]
    fn uv_accepts_the_pinned_spellings() {
        for spec in [
            "duckdb==1.5.5",
            "pandas==2.2.3",
            "tomli_w==1.2.0",
            "tomli-w==1.2.0",
            "pydantic[email]==2.9.2",
            "torch==2.4.0+cpu",
            "numpy==2.0.0rc1",
            "  duckdb==1.5.5  ",
        ] {
            assert_eq!(
                unpinned_dependency(spec),
                None,
                "`{spec}` is a pin and must be accepted"
            );
        }
    }

    /// A blank `script:` names no file, so it is refused rather than turned into a
    /// `dir.join("")` that resolves to the protocol directory itself.
    #[test]
    fn uv_refuses_a_blank_script() {
        for spelling in ["", "   "] {
            let mut with = uv_ok();
            with.as_mapping_mut()
                .unwrap()
                .insert(Value::from("script"), Value::from(spelling));
            let err = Uv.assets(&with).unwrap_err().to_string();
            assert!(
                err.contains("`script:` is blank"),
                "a blank script must be refused, got: {err}"
            );
        }
    }

    /// `sha256:` is compared as text against a lowercase hex digest, so anything
    /// that is not one is refused at load rather than mismatching at run.
    #[test]
    fn uv_refuses_a_sha256_that_is_not_lowercase_hex() {
        for (digest, expect) in [
            ("deadbeef", "64 hex characters"),
            (
                "00000000000000000000000000000000000000000000000000000000000000zz",
                "64 hex characters",
            ),
            (
                "ABCDEF0000000000000000000000000000000000000000000000000000000000",
                "lowercase",
            ),
        ] {
            let mut with = uv_ok();
            with.as_mapping_mut()
                .unwrap()
                .insert(Value::from("sha256"), Value::from(digest));
            let err = Uv.assets(&with).unwrap_err().to_string();
            assert!(
                err.contains(expect),
                "`{digest}` must be refused for {expect}, got: {err}"
            );
        }
    }

    /// `run` validates again rather than trusting that manifest load did.
    ///
    /// It is not redundant and it is not covered by the load-time tests: those call
    /// `assets`, and neutering `run`'s own `cfg.validate()?` left all of them green.
    /// A caller that reaches `run` without going through manifest validation — a
    /// generated step, a future embedding of the engine — would otherwise spawn `uv`
    /// on a config the operator has already decided is not expressible.
    #[test]
    fn uv_run_refuses_an_invalid_config_rather_than_spawning() {
        let mut with = uv_ok();
        with.as_mapping_mut().unwrap().remove(Value::from("reads"));
        let tmp = tempfile::tempdir().unwrap();
        let env = HashMap::new();
        let err = Uv
            .run(&with, &test_ctx(tmp.path(), &env))
            .expect_err("run must refuse a config assets() would have refused");
        assert!(
            err.to_string().contains("`reads:` declares nothing"),
            "and refuse it for the same reason: {err}"
        );
        assert!(
            matches!(err, Error::ManifestValidation(_)),
            "a config defect is a validation error wherever it is caught"
        );
    }

    /// A Run whose script bytes differ from the pin refuses BEFORE `uv` is spawned,
    /// and the message carries the step, the digest expected and the digest found —
    /// so re-pinning is a copy-paste rather than a hunt.
    #[test]
    fn uv_refuses_a_script_whose_bytes_do_not_match_the_pin() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("scripts")).unwrap();
        let body = b"print('hello')\n";
        std::fs::write(tmp.path().join("scripts/derive.py"), body).unwrap();
        let real = crate::state::content_hash(body);

        let cfg = UvConfig::parse(&uv_ok()).unwrap();
        let err = uv_invocation(&cfg, tmp.path()).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("uv"), "names the step: {msg}");
        assert!(
            msg.contains(&"0".repeat(64)),
            "names the digest the manifest pinned: {msg}"
        );
        assert!(msg.contains(&real), "names the digest found: {msg}");

        // Non-retryable: a script whose bytes disagree with the manifest will
        // disagree again, so a Protocol carrying `defaults.retry` must not pay its
        // backoff three times to be told the same thing.
        assert!(
            matches!(err, Error::StepExecution { .. }),
            "a digest mismatch is deterministic, so it is not a retryable failure"
        );

        // And with the digest corrected, the same config builds an invocation.
        let mut with = uv_ok();
        with.as_mapping_mut()
            .unwrap()
            .insert(Value::from("sha256"), Value::from(real.as_str()));
        let cfg = UvConfig::parse(&with).unwrap();
        uv_invocation(&cfg, tmp.path()).expect("the pin now matches the bytes");
    }

    /// The hole a byte digest structurally cannot close: `uv run --script` reads the
    /// script's OWN PEP 723 header and installs what it names, in addition to every
    /// `--with`. So a step declaring no `deps:` at all, with its script pinned
    /// byte-for-byte, could resolve an unpinned package on the day it ran — because
    /// the unpinned declaration is part of the bytes the digest pins.
    ///
    /// Reproduced end to end before this test existed, with a header reading
    /// `dependencies = ["iniconfig"]`: `arc run` installed one and succeeded.
    #[test]
    fn uv_refuses_an_unpinned_dependency_declared_inside_the_script() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("scripts")).unwrap();
        let body = "# /// script\n# requires-python = \">=3.12\"\n# dependencies = [\n#   \"iniconfig\",\n# ]\n# ///\nprint('hi')\n";
        std::fs::write(tmp.path().join("scripts/derive.py"), body).unwrap();

        let mut with = uv_ok();
        with.as_mapping_mut().unwrap().insert(
            Value::from("sha256"),
            Value::from(crate::state::content_hash(body.as_bytes())),
        );
        // No `deps:` at all — the manifest is silent, which is exactly the case the
        // digest was assumed to cover.
        with.as_mapping_mut().unwrap().remove(Value::from("deps"));
        let cfg = UvConfig::parse(&with).unwrap();
        let err = uv_invocation(&cfg, tmp.path()).unwrap_err().to_string();
        assert!(err.contains("iniconfig"), "names the entry: {err}");
        assert!(err.contains("PEP 723"), "and where it came from: {err}");

        // And a PINNED one in the same place is accepted, so the rule is about the pin
        // rather than about the block.
        let pinned = body.replace("\"iniconfig\"", "\"iniconfig==2.0.0\"");
        std::fs::write(tmp.path().join("scripts/derive.py"), &pinned).unwrap();
        let mut with = uv_ok();
        with.as_mapping_mut().unwrap().insert(
            Value::from("sha256"),
            Value::from(crate::state::content_hash(pinned.as_bytes())),
        );
        with.as_mapping_mut().unwrap().remove(Value::from("deps"));
        let cfg = UvConfig::parse(&with).unwrap();
        uv_invocation(&cfg, tmp.path()).expect("a pinned PEP 723 dependency is fine");
    }

    /// A block this operator cannot read is refused, not ignored — what it cannot see,
    /// `uv` installs anyway.
    #[test]
    fn uv_refuses_a_pep_723_block_it_cannot_read() {
        for (label, body) in [
            (
                "never closed",
                "# /// script\n# dependencies = [\n#   \"x==1\",\n# ]\nprint('hi')\n",
            ),
            (
                "unterminated string",
                "# /// script\n# dependencies = [\n#   \"x==1,\n# ]\n# ///\nprint('hi')\n",
            ),
            (
                "list not closed",
                "# /// script\n# dependencies = [\n#   \"x==1\",\n# ///\nprint('hi')\n",
            ),
            // The block runs to END OF FILE. This is the case the `!closed` branch
            // exists for, and it is NOT the same as the first: there the loop meets a
            // non-comment line and refuses on that, so returning an empty list at
            // end-of-file was invisible until this row. The dependency here is PINNED
            // on purpose, so the only thing that can refuse it is the unclosed block.
            (
                "closes at end of file",
                "# /// script\n# dependencies = [\n#   \"x==1\",\n# ]\n",
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(tmp.path().join("scripts")).unwrap();
            std::fs::write(tmp.path().join("scripts/derive.py"), body).unwrap();
            let mut with = uv_ok();
            with.as_mapping_mut().unwrap().insert(
                Value::from("sha256"),
                Value::from(crate::state::content_hash(body.as_bytes())),
            );
            let cfg = UvConfig::parse(&with).unwrap();
            let err = uv_invocation(&cfg, tmp.path()).unwrap_err().to_string();
            assert!(
                err.contains("PEP 723"),
                "`{label}` must be refused as an unreadable block, got: {err}"
            );
        }
    }

    /// The parser reads the block and only the block. Each case is a shape that would
    /// let an unpinned dependency through if it were read wrongly.
    #[test]
    fn script_declared_dependencies_reads_the_block_and_nothing_else() {
        // No block at all.
        assert_eq!(
            script_declared_dependencies("print('hi')\n").unwrap(),
            Vec::<String>::new()
        );
        // A block with no dependencies key.
        assert_eq!(
            script_declared_dependencies("# /// script\n# requires-python = \">=3.12\"\n# ///\n")
                .unwrap(),
            Vec::<String>::new()
        );
        // The real shape, single and double quoted, across lines.
        assert_eq!(
            script_declared_dependencies(
                "# /// script\n# dependencies = [\n#   \"duckdb==1.5.5\",\n#   'numpy==2.0.0',\n# ]\n# ///\n"
            )
            .unwrap(),
            vec!["duckdb==1.5.5".to_string(), "numpy==2.0.0".to_string()]
        );
        // A mention of the opener inside prose is not the block — it is not at a line
        // start, so it is not read.
        assert_eq!(
            script_declared_dependencies("x = \"# /// script\"\n").unwrap(),
            Vec::<String>::new()
        );
        // A key that merely starts with `dependencies` is not the list.
        assert!(
            script_declared_dependencies(
                "# /// script\n# dependencies_note = \"see below\"\n# ///\n"
            )
            .is_err()
                || script_declared_dependencies(
                    "# /// script\n# dependencies_note = \"see below\"\n# ///\n"
                )
                .unwrap()
                .is_empty()
        );
    }

    /// A script that is not on disk is the same class — deterministic, so
    /// non-retryable — and the message says this operator does not fetch one.
    #[test]
    fn uv_refuses_a_script_that_is_not_on_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = UvConfig::parse(&uv_ok()).unwrap();
        let err = uv_invocation(&cfg, tmp.path()).unwrap_err();
        assert!(
            matches!(err, Error::StepExecution { .. }),
            "a missing script is not retryable"
        );
        let msg = err.to_string();
        assert!(msg.contains("scripts/derive.py"), "names the script: {msg}");
        // Pinned at the WORDING, not merely at the type. Letting the read error fall
        // through would hash empty bytes instead, and the digest mismatch that
        // followed is also a `StepExecution` that also names the script — so an
        // assertion on either of those alone cannot tell a missing file from an
        // edited one, and would tell the reader the wrong thing about their tree.
        assert!(
            msg.contains("is not readable"),
            "says the file is absent rather than reporting a digest mismatch \
             against empty bytes: {msg}"
        );
        assert!(
            !msg.contains("does not match the digest"),
            "a missing script is not a pin failure: {msg}"
        );
    }

    /// Every `--with` precedes `--script`, and the script's own arguments follow
    /// the path. `uv` reads `--with` as its own flag and everything after the
    /// script path as the script's, so this order is not cosmetic.
    #[test]
    fn uv_op_args_put_every_with_before_the_script() {
        assert_eq!(
            uv_op_args(
                "/cache/derive.py",
                &["duckdb==1.5.5".to_string(), "tomli_w==1.2.0".to_string()],
                &["--db".to_string(), "build/p.duckdb".to_string()],
            ),
            vec![
                "run",
                "--with",
                "duckdb==1.5.5",
                "--with",
                "tomli_w==1.2.0",
                "--script",
                "/cache/derive.py",
                "--db",
                "build/p.duckdb",
            ]
        );
    }

    /// With no dependencies the argv is exactly what the frozen-script operators
    /// build, so `uv@1` is the same substrate rather than a parallel one.
    #[test]
    fn uv_op_args_with_no_deps_match_the_frozen_script_invocation() {
        assert_eq!(
            uv_op_args("/cache/derive.py", &[], &["--x".to_string()]),
            uv_run_args("/cache/derive.py", &["--x".to_string()])
        );
    }

    /// The declared names carry the kind their spelling implies — the same rule a
    /// manifest `depends_on:` gets, because these are strings a human wrote with
    /// no parser behind them.
    #[test]
    fn uv_declares_the_kind_each_name_spells() {
        let with: Value = serde_yaml::from_str(
            r#"
script: s.py
sha256: "0000000000000000000000000000000000000000000000000000000000000000"
reads: ["build/in.parquet", "build/parts/", "build/shards/*.parquet"]
produces: ["build/out.json"]
"#,
        )
        .unwrap();
        let assets = Uv.assets(&with).unwrap();
        use crate::asset_kind::AssetKind;
        assert_eq!(assets.kinds["build/in.parquet"], AssetKind::File);
        assert_eq!(assets.kinds["build/parts/"], AssetKind::Directory);
        assert_eq!(assets.kinds["build/shards/*.parquet"], AssetKind::Pattern);
        assert_eq!(assets.kinds["build/out.json"], AssetKind::File);
    }

    #[test]
    fn op_context_secret_and_optional_secret_respect_step_scope() {
        let dir = tempfile::tempdir().unwrap();
        let env = HashMap::new();
        let secrets = ResolvedStepSecrets::new(BTreeMap::from([
            ("API_KEY".to_string(), "tok_12345678".to_string()),
            ("EMPTY_KEY".to_string(), String::new()),
        ]));
        let ctx = OpContext {
            dir: dir.path(),
            db_path: dir.path(),
            env: &env,
            dotenv: no_dotenv(),
            timeout: None,
            cache: None,
            packs: HashMap::new(),
            step_name: "test",
            source_dir: dir.path(),
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
            secrets: &secrets,
            strip_env: no_strip_env(),
            scrubber: no_scrubber(),
            parent_inputs: no_parent_inputs(),
        };

        assert_eq!(ctx.secret("API_KEY").unwrap(), "tok_12345678");
        assert_eq!(ctx.optional_secret("API_KEY"), Some("tok_12345678"));
        // Empty string counts as unset.
        assert_eq!(ctx.optional_secret("EMPTY_KEY"), None);
        assert!(matches!(
            ctx.secret("EMPTY_KEY"),
            Err(Error::MissingSecret { env_var }) if env_var == "EMPTY_KEY"
        ));
        assert!(matches!(
            ctx.secret("OTHER_STEP_KEY"),
            Err(Error::MissingSecret { env_var }) if env_var == "OTHER_STEP_KEY"
        ));
        assert_eq!(ctx.optional_secret("OTHER_STEP_KEY"), None);

        // Default Operator::required_secrets returns empty.
        assert!(
            required_secrets_for("parquet_export@1", None)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn opendal_credential_kind_as_str_plan_schema_and_requirements() {
        assert_eq!(OpendalCredentialKind::S3.as_str(), "s3");
        assert_eq!(OpendalCredentialKind::R2.as_str(), "r2");
        assert_eq!(OpendalCredentialKind::Gcs.as_str(), "gcs");
        assert_eq!(OpendalCredentialKind::Azure.as_str(), "azure");
        assert_eq!(OpendalCredentialKind::Http.as_str(), "http");

        // `OpendalFetchConfig::parse` parses valid `s3` credential with `as_str() == "s3"`.
        let s3_with: Value = serde_yaml::from_str(
            r#"
from: s3://bucket/data.csv
to: data.csv
credential:
  type: s3
  region: ap-southeast-2
  env:
    key_id: AWS_KEY_ID
    secret: AWS_SECRET_KEY
"#,
        )
        .unwrap();
        let cfg = OpendalFetchConfig::parse(&s3_with).unwrap();
        assert_eq!(cfg.credential.as_ref().unwrap().kind.as_str(), "s3");

        // Validation errors name the credential type via `as_str()`.
        let bad_slot: Value = serde_yaml::from_str(
            r#"
from: r2://bucket/data.csv
to: data.csv
credential:
  type: r2
  account_id: acct123
  env:
    key_id: K
    secret: S
    bogus: X
"#,
        )
        .unwrap();
        let err = OpendalFetchConfig::parse(&bad_slot)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`r2`"), "names kind in error: {err}");

        // `check_non_secret` rejects empty, control characters, and inline secrets.
        for bad in ["   ", "ap-south\neast-2", "https://user:pass@example.com"] {
            assert!(
                OpendalCredential::check_non_secret("opendal_fetch", "endpoint", bad).is_err(),
                "must refuse {bad:?}"
            );
        }

        // `with_schema` `oneOf` + `additionalProperties: false` via `check_against`.
        let schema = with_schema("opendal_fetch").unwrap();
        let mut faults = Vec::new();
        check_against(
            &schema,
            &serde_json::json!({
                "from": "s3://b/k.csv",
                "to": "k.csv",
                "credential": {
                    "type": "s3",
                    "env": { "key_id": "K", "secret": "S" },
                    "unexpected_field": "nope"
                }
            }),
            "with",
            &mut faults,
        );
        assert!(
            faults
                .iter()
                .any(|f| f.message.contains("unexpected_field")),
            "expected specific branch fault for unknown field, got: {faults:?}"
        );
        let mut unknown_type_faults = Vec::new();
        check_against(
            &schema,
            &serde_json::json!({
                "from": "s3://b/k.csv",
                "to": "k.csv",
                "credential": {
                    "type": "unknown_backend",
                    "env": { "key_id": "K", "secret": "S" }
                }
            }),
            "with",
            &mut unknown_type_faults,
        );
        assert!(
            unknown_type_faults
                .iter()
                .any(|f| f.message.contains("does not match any supported variant")),
            "expected variant refusal without panic, got: {unknown_type_faults:?}"
        );

        // `group_kind`, `requirements`, and `required_secrets` across all credential kinds.
        let cases = [
            (
                "from: s3://b/k\nto: k\ncredential:\n  type: s3\n  env:\n    key_id: S3_K\n    secret: S3_S\n    region: S3_R\n",
                "s3_r2",
                vec![
                    ("S3_K", true, true),
                    ("S3_R", true, false),
                    ("S3_S", true, true),
                ],
            ),
            (
                "from: gcs://b/k\nto: k\ncredential:\n  type: gcs\n  env:\n    credential: GCS_JSON\n",
                "gcs",
                vec![("GCS_JSON", true, true)],
            ),
            (
                "from: azblob://c/k\nto: k\ncredential:\n  type: azure\n  env:\n    connection_string: AZ_CONN\n",
                "azure",
                vec![("AZ_CONN", true, true)],
            ),
            (
                "from: https://example.com/k\nto: k\ncredential:\n  type: http\n  env:\n    username: HTTP_U\n    password: HTTP_P\n",
                "http_basic",
                vec![("HTTP_P", true, true), ("HTTP_U", true, false)],
            ),
            (
                "from: https://example.com/k\nto: k\ncredential:\n  type: http\n  env:\n    token: HTTP_TOK\n",
                "single",
                vec![("HTTP_TOK", true, true)],
            ),
        ];
        for (yaml, want_group, want_reqs) in cases {
            let with: Value = serde_yaml::from_str(yaml).unwrap();
            let reqs = OpendalFetch.required_secrets(&with).unwrap();
            assert_eq!(reqs.len(), want_reqs.len(), "{yaml}");
            for req in &reqs {
                assert_eq!(req.group_kind.as_deref(), Some(want_group), "{yaml}");
            }
            let got: Vec<(&str, bool, bool)> = reqs
                .iter()
                .map(|r| (r.env_var.as_str(), r.required, r.sensitive))
                .collect();
            assert_eq!(got, want_reqs, "{yaml}");
        }
    }

    #[test]
    fn headers_env_validation_requirements_and_missing_secret_refusal() {
        let with: Value = serde_yaml::from_str(
            r#"
url: https://example.com/data.csv
out: data.csv
headers_env:
  Authorization:
    env: API_TOKEN
    prefix: "Bearer "
  X-Api-Key: EXTRA_KEY
"#,
        )
        .unwrap();
        let reqs = HttpFetch.required_secrets(&with).unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(reqs.iter().all(|r| r.required && r.sensitive));
        let vars: Vec<&str> = reqs.iter().map(|r| r.env_var.as_str()).collect();
        assert_eq!(vars, vec!["API_TOKEN", "EXTRA_KEY"]);

        // Bare and detailed validation errors.
        let bad_env: Value = serde_yaml::from_str(
            "url: https://example.com/a\nout: a\nheaders_env:\n  Authorization: not-valid-var\n",
        )
        .unwrap();
        assert!(HttpFetchConfig::parse(&bad_env).is_err());

        let bad_prefix: Value = serde_yaml::from_str(
            "url: https://example.com/a\nout: a\nheaders_env:\n  Authorization:\n    env: API_TOKEN\n    prefix: \"Bearer\\r\\n\"\n",
        )
        .unwrap();
        assert!(HttpFetchConfig::parse(&bad_prefix).is_err());

        let literal_cookie: Value = serde_yaml::from_str(
            "url: https://example.com/a\nout: a\nheaders:\n  Cookie: sid=123\n",
        )
        .unwrap();
        assert!(HttpFetchConfig::parse(&literal_cookie).is_err());

        // `HttpFetch::run` / `OpendalFetch::run` fail immediately when a declared secret is missing.
        #[cfg(any(feature = "http-fetch", feature = "opendal"))]
        {
            let dir = tempfile::tempdir().unwrap();
            let env = HashMap::new();
            let ctx = OpContext {
                dir: dir.path(),
                db_path: dir.path(),
                env: &env,
                dotenv: no_dotenv(),
                timeout: None,
                cache: None,
                packs: HashMap::new(),
                step_name: "test",
                source_dir: dir.path(),
                force: false,
                publish: false,
                no_publish: false,
                offline: false,
                assets: crate::local_assets::run_plan::AssetRunOptions::default(),
                forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
                secrets: ResolvedStepSecrets::empty(),
                strip_env: no_strip_env(),
                scrubber: no_scrubber(),
                parent_inputs: no_parent_inputs(),
            };

            #[cfg(feature = "http-fetch")]
            {
                let err = HttpFetch.run(&with, &ctx).unwrap_err();
                assert!(
                    matches!(err, Error::MissingSecret { ref env_var } if env_var == "API_TOKEN"),
                    "expected MissingSecret for API_TOKEN, got: {err:?}"
                );
            }

            #[cfg(feature = "opendal")]
            {
                let od_with: Value = serde_yaml::from_str(
                    r#"
from: https://example.com/data.csv
to: data.csv
credential:
  type: http
  env:
    token: OD_HTTP_TOKEN
"#,
                )
                .unwrap();
                let err = OpendalFetch.run(&od_with, &ctx).unwrap_err();
                assert!(
                    matches!(err, Error::MissingSecret { ref env_var } if env_var == "OD_HTTP_TOKEN"),
                    "expected MissingSecret for OD_HTTP_TOKEN, got: {err:?}"
                );
            }
        }
    }

    #[test]
    fn dlt_auth_validation_resolved_json_invocation_and_literal_header_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let env = HashMap::new();
        let secrets = ResolvedStepSecrets::new(BTreeMap::from([
            ("DLT_TOK".to_string(), "tok_secret".to_string()),
            ("DLT_KEY".to_string(), "key_secret".to_string()),
            ("DLT_USER".to_string(), "alice".to_string()),
            ("DLT_PASS".to_string(), "pw_secret".to_string()),
            ("OAUTH_ID".to_string(), "cid".to_string()),
            ("OAUTH_SEC".to_string(), "csec".to_string()),
        ]));
        let ctx = OpContext {
            dir: dir.path(),
            db_path: dir.path(),
            env: &env,
            dotenv: no_dotenv(),
            timeout: None,
            cache: None,
            packs: HashMap::new(),
            step_name: "dlt",
            source_dir: dir.path(),
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
            secrets: &secrets,
            strip_env: no_strip_env(),
            scrubber: no_scrubber(),
            parent_inputs: no_parent_inputs(),
        };

        let bearer = DltAuth::Bearer {
            token_env: "DLT_TOK".to_string(),
        };
        let parsed: serde_json::Value =
            serde_json::from_slice(&bearer.resolved_json(&ctx).unwrap()).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!({"type": "bearer", "token": "tok_secret"})
        );

        let missing_bearer = DltAuth::Bearer {
            token_env: "DLT_MISSING".to_string(),
        };
        assert!(matches!(
            missing_bearer.resolved_json(&ctx),
            Err(Error::MissingSecret { env_var }) if env_var == "DLT_MISSING"
        ));

        let api_key = DltAuth::ApiKey {
            name: "X-Key".to_string(),
            location: DltApiKeyLocation::Header,
            api_key_env: "DLT_KEY".to_string(),
        };
        let parsed: serde_json::Value =
            serde_json::from_slice(&api_key.resolved_json(&ctx).unwrap()).unwrap();
        assert_eq!(parsed["location"], "header");
        assert_eq!(parsed["api_key"], "key_secret");

        let basic = DltAuth::HttpBasic {
            username_env: "DLT_USER".to_string(),
            password_env: "DLT_PASS".to_string(),
        };
        let parsed: serde_json::Value =
            serde_json::from_slice(&basic.resolved_json(&ctx).unwrap()).unwrap();
        assert_eq!(parsed["username"], "alice");
        assert_eq!(parsed["password"], "pw_secret");

        let oauth = DltAuth::Oauth2ClientCredentials {
            access_token_url: "https://auth.example.com/token".to_string(),
            client_id_env: "OAUTH_ID".to_string(),
            client_secret_env: "OAUTH_SEC".to_string(),
            scope: Some("read:data".to_string()),
        };
        let parsed: serde_json::Value =
            serde_json::from_slice(&oauth.resolved_json(&ctx).unwrap()).unwrap();
        assert_eq!(parsed["client_id"], "cid");
        assert_eq!(parsed["scope"], "read:data");

        // Invalid env var name is refused.
        assert!(
            DltAuth::Bearer {
                token_env: "bad-var".to_string()
            }
            .validate()
            .is_err()
        );

        // Literal `Authorization` in `source.client.headers` is refused.
        let lit_hdr: Value = serde_yaml::from_str(
            r#"
source:
  client:
    base_url: https://api.example.com/
    headers:
      Authorization: "Bearer literal"
  resources:
    - items
out: items.parquet
"#,
        )
        .unwrap();
        assert!(DltConfig::parse(&lit_hdr).is_err());

        // `dlt_invocation` passes `--auth-file <path>` when provided.
        let ok_dlt: Value = serde_yaml::from_str(
            r#"
source:
  client:
    base_url: https://api.example.com/
  resources:
    - items
out: items.parquet
auth:
  type: bearer
  token_env: DLT_TOK
"#,
        )
        .unwrap();
        let cfg = DltConfig::parse(&ok_dlt).unwrap();
        let reqs = Dlt.required_secrets(&ok_dlt).unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].env_var, "DLT_TOK");
        let auth_path = dir.path().join("auth.json");
        let args = dlt_invocation(&cfg, dir.path(), Some(&auth_path)).unwrap();
        let pos = args
            .iter()
            .position(|a| a == "--auth-file")
            .expect("--auth-file present");
        assert_eq!(args[pos + 1], auth_path.display().to_string());
    }
}
