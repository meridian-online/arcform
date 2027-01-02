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

use serde_yaml::Value;

use crate::engine::StepOutput;
use crate::error::{Answer, Error, Result};

mod analyse_text;
mod archive_create;
mod archive_extract;
mod archive_stream;
pub(crate) mod bound;
mod column_transform;
mod convert_charset;
pub(crate) mod database_write;
mod datapackage_describe;
mod describe_write;
pub(crate) mod descriptor_check;
mod dlt;
mod ducklake_publish;
mod ducklake_write;
mod encrypt_column;
mod evtx_read;
mod find_topics;
mod finetype_validate;
mod frictionless_validate;
mod google_sheets_write;
mod headers_env;
mod highs;
mod hmmlearn;
mod html_link_discover;
mod http_fetch;
mod image_embed;
mod lake_descriptor;
pub(crate) use lake_descriptor::is_url as is_lake_descriptor_url;
mod model_store;
pub(crate) mod mongodb_read;
mod opendal_fetch;
mod opendal_list;
mod opendal_put;
#[cfg(debug_assertions)]
mod pack_probe;
pub(crate) mod packaged_script;
mod parquet_export;
mod parse_international_address;
mod pdf_read;
pub(crate) mod pinned_script;
mod process;
mod reconcile;
mod reduce_columns;
mod sklearn_linear;
mod sklearn_mlp;
// Only its test reads it: the generated README sections are checked, not built.
#[cfg(test)]
mod reference;
mod rules;
mod run_protocol;
mod splink;
mod standardise_contact;
mod stata_write;
mod statistics_read;
mod statsforecast;
mod store;
mod surprise;
mod table_cells;
pub(crate) use database_write::{canonical as canonical_path, same_file_within};
pub(crate) use table_cells::preview_table;
mod table_load;
mod umap_project;
mod uv;
mod wait_address;
pub(crate) use wait_address::ask_address;
mod ydf;
mod ydf_analyze;
mod ydf_apply;

use archive_extract::ArchiveExtract;
use datapackage_describe::DatapackageDescribe;
use dlt::Dlt;
use find_topics::{FIND_TOPICS_STOP_WORDS, FindTopics};
use finetype_validate::FinetypeValidate;
pub(crate) use finetype_validate::{open_finetype_connection, resolve_finetype_ext};
use frictionless_validate::FrictionlessValidate;
pub(crate) use headers_env::{validate_wait_headers_env, wait_headers_env_requirements};
use html_link_discover::HtmlLinkDiscover;
use http_fetch::HttpFetch;
use opendal_fetch::OpendalFetch;
pub(crate) use parquet_export::DESCRIPTOR_KEY;
use parquet_export::ParquetExport;
pub(crate) use run_protocol::RunProtocolConfig;
#[cfg(test)]
pub(crate) use run_protocol::test_run_hook;
use splink::Splink;
use statsforecast::{STATSFORECAST_MODELS, Statsforecast};
use surprise::{SURPRISE_ALGORITHMS, Surprise};
use umap_project::{UMAP_METRICS, UmapProject};
use uv::Uv;
use ydf::{YDF_LEARNERS, YDF_SELECT_METHODS, YDF_SELECT_METRICS, YDF_TASKS, YDF_TUNE_METRICS, Ydf};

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

    /// Overlay rotated secret values onto keys this step already declared, never adding
    /// undeclared variables.
    pub(crate) fn overlay_existing(&mut self, updates: &BTreeMap<String, String>) {
        for (k, v) in updates {
            if self.values.contains_key(k) {
                self.values.insert(k.clone(), v.clone());
            }
        }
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
    /// Step timeout, if any — enforced by `run_process`, in both output modes.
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
    /// Per-item workspace key when running inside a `for_each` block (secret-safe), used by
    /// `run_protocol` to isolate each item's workspace and DuckDB file while keeping
    /// `step_name` plain for diagnostics. `None` outside list blocks.
    pub workspace_key: Option<&'a str>,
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
    /// Rotated secret updates (`env_var -> new_value`) reported back by a `run_protocol`
    /// child run so the parent updates its cache, lookup, scrubber and `--secret-updates`.
    pub(crate) rotated_secrets: Option<&'a std::sync::Mutex<BTreeMap<String, String>>>,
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
    /// The declared connection the step's operator named ([`Operator::connection`]), or
    /// `None` for an operator that names none.
    pub connection: Option<OpConnection>,
}

/// The declared connection an operator step reaches, as [`Operator::connection`] reads
/// it from the step's `with:`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionUse<'a> {
    /// The connection's name under `connections:`.
    pub name: &'a str,
    /// Whether the step writes to it.
    pub writes: bool,
    /// The table or view of the Protocol the step reads, where it reads one: a view
    /// may itself read other connections, which the step then needs attached too.
    pub reads: Option<&'a str>,
}

/// The connection an operator step named, as the run hands it over: what attaches it,
/// and what arc remembers the step to have made there.
pub struct OpConnection {
    /// The connection's name under `connections:`.
    pub name: String,
    /// Its entry, with any `--read-only` of the run applied.
    pub connection: crate::connection::Connection,
    /// What a DuckDB process runs first to attach this connection and no other.
    pub prelude: crate::connection::ConnectionPrelude,
    /// What attaches, read-only, the other connections the table the step reads is
    /// made from, where it is a view over one. Empty for most steps.
    pub sources: crate::connection::ConnectionPrelude,
    /// The table this step is remembered to have made, if any.
    pub made: Option<crate::state::MadeTable>,
    /// The table the step made or changed the shape of in this run. The operator sets it
    /// once its write has committed, and the run remembers it whatever happens after.
    pub(crate) made_now: std::sync::Mutex<Option<crate::state::MadeTable>>,
    /// Where the connection's credentials are read from. Handed to nothing but the
    /// database the connection names.
    pub(crate) env: HashMap<String, String>,
    /// Every credential the prelude hands DuckDB, scrubbed from what DuckDB says back.
    pub(crate) scrub: Vec<String>,
    /// Extension pins from the Protocol's manifest.
    pub(crate) extensions: crate::engine::ExtensionPins,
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

    /// Whether a step whose hashes all match has to run again for what `inputs` arc linked
    /// into the run's folder `dir`, which neither its `with:` nor its reads show.
    fn stale_for_inputs(
        &self,
        _with: &Value,
        _dir: &Path,
        _inputs: &indexmap::IndexMap<String, crate::manifest::InputSpec>,
    ) -> bool {
        false
    }

    /// Additional staleness digest beyond `op` and serialized `with:`, resolved against `source_dir`.
    fn extra_config_hash(&self, _with: &Value, _source_dir: &Path) -> ExtraConfigHash {
        ExtraConfigHash::None
    }

    /// One read-only `SELECT` giving what the step would write, for an operator that
    /// writes a file or to another service, or `None` for one with no such query. It
    /// reads only the step's own input tables, so it can run on a connection shut off
    /// from files and the network; whatever it needs from the Protocol's folder `dir`
    /// is read here and written into it.
    fn preview_sql(&self, _with: &Value, _dir: &Path) -> Result<Option<String>> {
        Ok(None)
    }

    /// Whether the step publishes what it reads to somewhere other people read it, so a
    /// check on that data has to come before it. See `check::refuse_publish_before_error_check`.
    fn publishes(&self) -> bool {
        false
    }

    /// Whether asking for the headers of a URL the step writes says if that output has
    /// changed since. `false` for an address in a web app, whose headers say nothing
    /// of the data behind it: the step then runs again on its inputs alone, the URLs it
    /// reads included.
    fn outputs_have_validators(&self) -> bool {
        true
    }

    /// Whether the step leaves out the hidden files `pattern`, one of its own reads,
    /// matches (see `drop_hidden_matches` in `src/runner/staleness.rs`), so a change to one of them
    /// does not make the step stale. `pattern` is spelled as the asset graph names it,
    /// in lower case.
    fn skips_hidden_matches(&self, _with: &Value, _pattern: &str) -> bool {
        false
    }

    /// Whether the step fetches data from the network, so `arc test` must give it a
    /// fixture in its place. See `protocol_test::plan_test`.
    fn ingress(&self) -> bool {
        false
    }

    /// Whether a run of the step has to ask its source to know that what it holds is still
    /// right. `false` for a fetch whose `with:` pins the bytes, which are then right or
    /// wrong whatever the source says.
    fn asks_source(&self, _with: &Value) -> bool {
        self.ingress()
    }

    /// Whether the operator says what its source answered when that was a refusal, as an
    /// [`Error::SourceAnswered`]. A list's `not_found` needs a step whose operator does.
    fn reports_answer(&self) -> bool {
        false
    }

    /// Whether the operator writes (or removes) a `<path>.arcmeta` sidecar beside its
    /// primary file output. Used by list preflight and ownership checks so an implicit
    /// sidecar cannot collide with another item's or outside step's declared file.
    fn writes_sidecar(&self) -> bool {
        false
    }

    /// Execute the operator and report whether it actually contacted its remote source
    /// (`false` for local pin or cache hits that made no network request). Used by
    /// `for_each` blocks to populate `asked_at`.
    fn run_tracking_contact(&self, with: &Value, ctx: &OpContext) -> Result<(StepOutput, bool)> {
        let out = self.run(with, ctx)?;
        Ok((out, self.reports_answer()))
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

    /// The declared connection the step reaches, read from its `with:`, or `None` for
    /// an operator that reaches none. The run attaches it for the step alone, checks
    /// its credentials before the first step, and hands it over as
    /// [`OpContext::connection`].
    fn connection<'a>(&self, _with: &'a Value) -> Option<ConnectionUse<'a>> {
        None
    }
}

/// The declared connection the operator step `step` reaches, if its operator names one.
pub(crate) fn step_connection(step: &crate::manifest::Step) -> Option<ConnectionUse<'_>> {
    let op = resolve(step.op.as_deref()?).ok()?;
    op.connection(step.with.as_ref()?)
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
static STATSFORECAST: Statsforecast = Statsforecast;
static SURPRISE: Surprise = Surprise;
static HMMLEARN: hmmlearn::Hmmlearn = hmmlearn::Hmmlearn;
static HIGHS: highs::Highs = highs::Highs;
static SKLEARN_MLP: sklearn_mlp::SklearnMlp = sklearn_mlp::SklearnMlp;
static RULES: rules::Rules = rules::Rules;
static YDF_ANALYZE: ydf_analyze::YdfAnalyze = ydf_analyze::YdfAnalyze;
static YDF_APPLY: ydf_apply::YdfApply = ydf_apply::YdfApply;
static SKLEARN_LINEAR: sklearn_linear::SklearnLinear = sklearn_linear::SklearnLinear;
static MODEL_STORE: model_store::ModelStore = model_store::ModelStore;
static DLT: Dlt = Dlt;
static UMAP_PROJECT: UmapProject = UmapProject;
static UV: Uv = Uv;
static BUN: pinned_script::Bun = pinned_script::Bun;
static UVR: pinned_script::Uvr = pinned_script::Uvr;
static DUCKLAKE_PUBLISH: ducklake_publish::DucklakePublish = ducklake_publish::DucklakePublish;
static DUCKLAKE_WRITE: ducklake_write::DucklakeWrite = ducklake_write::DucklakeWrite;
static LAKE_DESCRIPTOR: lake_descriptor::LakeDescriptor = lake_descriptor::LakeDescriptor;
static OPENDAL_FETCH: OpendalFetch = OpendalFetch;
static OPENDAL_LIST: opendal_list::OpendalList = opendal_list::OpendalList;
static OPENDAL_PUT: opendal_put::OpendalPut = opendal_put::OpendalPut;
static RUN_PROTOCOL: run_protocol::RunProtocol = run_protocol::RunProtocol;
static CONVERT_CHARSET: convert_charset::ConvertCharset = convert_charset::ConvertCharset;
static ENCRYPT_COLUMN: encrypt_column::EncryptColumn = encrypt_column::EncryptColumn;
static DESCRIBE_WRITE: describe_write::DescribeWrite = describe_write::DescribeWrite;
static STATISTICS_READ: statistics_read::StatisticsRead = statistics_read::StatisticsRead;
static PDF_READ: pdf_read::PdfRead = pdf_read::PdfRead;
static EVTX_READ: evtx_read::EvtxRead = evtx_read::EvtxRead;
static STANDARDISE_CONTACT: standardise_contact::StandardiseContact =
    standardise_contact::StandardiseContact;
static PARSE_INTERNATIONAL_ADDRESS: parse_international_address::ParseInternationalAddress =
    parse_international_address::ParseInternationalAddress;
static RECONCILE: reconcile::Reconcile = reconcile::Reconcile;
static ARCHIVE_CREATE: archive_create::ArchiveCreate = archive_create::ArchiveCreate;
static STATA_WRITE: stata_write::StataWrite = stata_write::StataWrite;
static GOOGLE_SHEETS_WRITE: google_sheets_write::GoogleSheetsWrite =
    google_sheets_write::GoogleSheetsWrite;
static DATABASE_WRITE: database_write::DatabaseWrite = database_write::DatabaseWrite;
static MONGODB_READ: mongodb_read::MongodbRead = mongodb_read::MongodbRead;
static IMAGE_EMBED: image_embed::ImageEmbed = image_embed::ImageEmbed;
static ANALYSE_TEXT: analyse_text::AnalyseText = analyse_text::AnalyseText;
static FIND_TOPICS: FindTopics = FindTopics;
static REDUCE_COLUMNS: reduce_columns::ReduceColumns = reduce_columns::ReduceColumns;

/// The built-in operator catalog: every operator, in every build.
///
/// A cargo feature gates only an operator's `run`, never its name, version,
/// `with:` config or the assets it declares, so a build without the feature still
/// validates and describes a manifest that names the operator. Each operator that
/// needs a feature names it in [`Operator::missing_feature`], and a run without that
/// feature is refused, naming it (see [`refuse_unrunnable`]).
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
        &YDF_ANALYZE,
        &YDF_APPLY,
        &SKLEARN_LINEAR,
        &MODEL_STORE,
        &STATSFORECAST,
        &SURPRISE,
        &HMMLEARN,
        &HIGHS,
        &SKLEARN_MLP,
        &RULES,
        &DLT,
        &UMAP_PROJECT,
        &UV,
        &BUN,
        &UVR,
        &DUCKLAKE_PUBLISH,
        &HTTP_FETCH,
        &HTML_LINK_DISCOVER,
        &DUCKLAKE_WRITE,
        &LAKE_DESCRIPTOR,
        &OPENDAL_FETCH,
        &OPENDAL_LIST,
        &OPENDAL_PUT,
        &RUN_PROTOCOL,
        &CONVERT_CHARSET,
        &ENCRYPT_COLUMN,
        &DESCRIBE_WRITE,
        &STATISTICS_READ,
        &PDF_READ,
        &EVTX_READ,
        &STANDARDISE_CONTACT,
        &PARSE_INTERNATIONAL_ADDRESS,
        &RECONCILE,
        &ARCHIVE_CREATE,
        &STATA_WRITE,
        &GOOGLE_SHEETS_WRITE,
        &DATABASE_WRITE,
        &MONGODB_READ,
        &IMAGE_EMBED,
        &ANALYSE_TEXT,
        &FIND_TOPICS,
        &REDUCE_COLUMNS,
    ];
    // A test-only operator that requires the packs its `with:` names, so the run's pack
    // handling can be tested end to end with small packs a test makes. Present only in a debug build, and only when the tests ask for it.
    #[cfg(debug_assertions)]
    if pack_probe::enabled() {
        ops.push(&pack_probe::PACK_PROBE);
    }
    ops
}

/// The JSON Schema of the `credential:` block the `opendal_*` operators take; `http` adds
/// the type only `opendal_fetch` can use.
fn store_credential_schema(http: bool) -> serde_json::Value {
    use serde_json::json;

    let text = |names: &[&str]| -> serde_json::Map<String, serde_json::Value> {
        names
            .iter()
            .map(|name| (name.to_string(), json!({ "type": "string" })))
            .collect()
    };
    let kind = |name: &str, settings: &[&str], env: &[&str], required: &[&str]| {
        let mut properties = text(settings);
        properties.insert(
            "type".to_string(),
            json!({ "type": "string", "enum": [name] }),
        );
        let mut slots = json!({
            "type": "object",
            "additionalProperties": false,
            "properties": text(env)
        });
        if !required.is_empty() {
            slots["required"] = json!(required);
        }
        properties.insert("env".to_string(), slots);
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": properties,
            "required": ["type", "env"]
        })
    };
    let keys = ["key_id", "secret"];
    let mut kinds = vec![
        kind(
            "s3",
            &["region", "endpoint"],
            &["key_id", "secret", "session_token", "region", "endpoint"],
            &keys,
        ),
        kind(
            "r2",
            &["region", "endpoint", "account_id"],
            &["key_id", "secret", "account_id", "endpoint", "region"],
            &keys,
        ),
        kind(
            "gcs",
            &["endpoint"],
            &[
                "key_id",
                "secret",
                "credential",
                "credential_path",
                "token",
                "endpoint",
            ],
            &[],
        ),
        kind(
            "azure",
            &["endpoint", "account_name"],
            &[
                "connection_string",
                "account_name",
                "account_key",
                "sas_token",
                "endpoint",
            ],
            &[],
        ),
        kind(
            "ftp",
            &[],
            &["username", "password"],
            &["username", "password"],
        ),
        kind(
            "sftp",
            &["host_key"],
            &[
                "username",
                "password",
                "private_key",
                "private_key_path",
                "passphrase",
            ],
            &["username"],
        ),
        kind("webhdfs", &[], &["username", "token"], &[]),
    ];
    let mut description = "Explicit credential, naming the environment variables that hold it. Required for `r2://`, `azblob://` / `az://` / `azure://` and `sftp://` URLs. Optional elsewhere: `s3://` then uses the ambient AWS environment, and `ftp://` signs in as `anonymous`. Type `sftp` needs a username and one of a password, a private key's text (`private_key`) or the path of its file (`private_key_path`), and trusts a server whose key is in `~/.ssh/known_hosts` or is the `host_key` given, a fingerprint as `ssh-keygen -l` prints it (`SHA256:…`). Type `webhdfs` takes a username or a delegation `token`. FTP and `webhdfs://` send what they carry unencrypted.".to_string();
    if http {
        kinds.push(kind(
            "http",
            &["endpoint"],
            &["token", "username", "password"],
            &[],
        ));
        description.push_str(
            " Credentialed http/https fetches refuse redirects and fail on 3xx responses.",
        );
    }
    json!({ "type": "object", "description": description, "oneOf": kinds })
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
    for step in manifest.leaves() {
        if cfg!(not(feature = "http-fetch"))
            && step.wait.as_ref().is_some_and(|w| w.r#for.url.is_some())
        {
            return Err(transport_missing(&step.name, "wait", "http-fetch"));
        }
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
        "http_fetch" | "opendal_fetch" | "opendal_list" | "html_link_discover" | "dlt"
        | "statistics_read" | "pdf_read" | "evtx_read" | "mongodb_read" => Some("acquire"),
        "archive_extract"
        | "uv"
        | "bun"
        | "uvr"
        | "convert_charset"
        | "encrypt_column"
        | "standardise_contact"
        | "parse_international_address" => Some("shape"),
        "splink" | "ydf" | "ydf_analyze" | "ydf_apply" | "sklearn_linear" | "model_store"
        | "statsforecast" | "surprise" | "hmmlearn" | "highs" | "sklearn_mlp" | "rules"
        | "umap_project" | "reconcile" | "image_embed" | "analyse_text" | "find_topics"
        | "reduce_columns" => Some("model"),
        "parquet_export"
        | "datapackage_describe"
        | "describe_write"
        | "finetype_validate"
        | "frictionless_validate"
        | "ducklake_write"
        | "ducklake_publish"
        | "opendal_put"
        | "lake_descriptor"
        | "archive_create"
        | "stata_write"
        | "google_sheets_write"
        | "database_write" => Some("publish"),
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
    let str_headers_opendal = json!({
        "type": "object",
        "description": "Extra non-secret request headers (http/https only). Literal Authorization and Cookie headers are refused; use `headers_env` instead.",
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
        "http_fetch" => {
            let mut schema = object(
                json!({
                    "url": { "type": "string", "description": "Source URL (http/https)." },
                    "out": { "type": "string", "description": "Destination path, relative to the protocol directory. Written atomically." },
                    "headers": str_headers,
                    "headers_env": header_env_secrets_http_fetch,
                    "sha256": { "type": "string", "pattern": "^[0-9a-fA-F]{64}$", "description": "Pin the artefact's SHA-256. Pinned bytes are taken from the shared fetch cache without asking the origin, and a transfer that does not match is refused. The reply to any other method is checked against it too, but the request is always sent." },
                    "method": { "type": "string", "enum": ["GET", "POST", "PUT", "PATCH"], "default": "GET", "description": "The request method. Any but `GET` sends the body, keeps the reply in `out` without the shared fetch cache, and fails if it is redirected." },
                    "body": { "type": "string", "description": "The request body, sent as written: a JSON document, a form, or a SOAP or XML-RPC envelope. Say what it is with a `Content-Type` in `headers`. It is part of the Protocol, so keep secrets out of it; send them with `headers_env`. Not with `GET` or `body_file`." },
                    "body_file": { "type": "string", "description": "A file whose bytes are the request body, relative to the protocol directory. Not with `GET` or `body`." }
                }),
                &["url", "out"],
            );
            schema["x-at-most-one-of"] = json!(["body", "body_file"]);
            schema
        }
        "opendal_fetch" => object(
            json!({
                "from": { "type": "string", "description": "Scheme-dispatched source: https://host/key, s3://bucket/key, r2://bucket/key, gcs://bucket/key, azblob://container/key, ftp://host/path, sftp://host/path, webhdfs://host/path (HDFS over HTTP) or swebhdfs://host/path (over HTTPS). A host may give a port. The path on a file server or HDFS is from its root folder, not the folder the user signs in to." },
                "to": { "type": "string", "description": "Destination path, relative to the protocol directory. Written atomically." },
                "headers": str_headers_opendal,
                "headers_env": header_env_secrets_opendal,
                "credential": store_credential_schema(true),
            }),
            &["from", "to"],
        ),
        "opendal_list" => object(
            json!({
                "from": { "type": "string", "examples": ["s3://example-bucket/raw/2026-"], "description": "Where to look, as `opendal_fetch` addresses a store. In a bucket, the path is the start of a key: `s3://bucket/raw/2026-` lists every key starting so, and a folder ends in `/`. On a file server or HDFS it is a folder. `http://` and `https://` have no listing." },
                "to": { "type": "string", "description": "The Parquet file to write, relative to the protocol directory: one row per file, with its `uri`, `path`, `name`, `size` in bytes, `last_modified` and `etag`. A column the store does not report is null." },
                "recursive": { "type": "boolean", "default": true, "description": "Whether to list the files in the folders below too." },
                "credential": store_credential_schema(false)
            }),
            &["from", "to"],
        ),
        "opendal_put" => object(
            json!({
                "from": { "type": "string", "description": "The file to copy, relative to the protocol directory. It is sent byte for byte." },
                "to": { "type": "string", "examples": ["s3://example-bucket/published/breweries.parquet"], "description": "Where to put it, as `opendal_fetch` addresses a store: a file, not a folder. A file already there is replaced, and missing folders are made. `http://` and `https://` cannot be written to." },
                "credential": store_credential_schema(false)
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
                "archive": { "type": "string", "description": "Source archive, relative to the protocol dir: zip, tar, gzipped tar or a single gzipped file, told apart by content." },
                "members": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Explicit member names to extract (exact match). Supply this or `pattern`. A gzipped file's one member is the archive's name without `.gz`."
                },
                "pattern": { "type": "string", "description": "Regex tested (unanchored) against each member name; matches are extracted. Supply this or `members`." },
                "dest": { "type": "string", "description": "Destination directory, relative to the protocol dir." },
                "dates": { "type": "string", "description": "Optional JSON file path, relative to the protocol dir, recording each extracted member's date in the archive (YYYY-MM-DD: local with no time zone in a zip, UTC in a tar or gzip) as `{\"member\", \"date\"}` rows." },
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
        "ydf" => {
            let mut schema = object(
                json!({
                    "train": { "type": "string", "description": "The Parquet file the model is trained on, relative to the protocol directory." },
                    "label": { "type": "string", "description": "The column the model learns to predict. A training row with a NULL label is refused: filter it out in a SQL step first." },
                    "task": { "type": "string", "enum": YDF_TASKS, "default": "classification", "description": "What the label is. `classification`: a class, held as text, an integer or a boolean (a floating-point label is refused), and the prediction is the most probable class. `regression`: a number, and the prediction is a number." },
                    "learner": { "type": "string", "enum": YDF_LEARNERS, "default": "gradient_boosted_trees", "description": "The decision-forest learner: a single CART tree, gradient boosted trees, or a random forest." },
                    "features": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "The columns the model learns from, in order. Leave it out to learn from every column of `train` but the label, which includes an id column if the table has one; name the features to leave such a column out." },
                    "num_trees": { "type": "integer", "minimum": 1, "description": "How many trees to grow. Unset, YDF's default for the learner (300). Refused with `learner: cart`, which grows one tree, or when `tune` sets `num_trees`." },
                    "seed": { "type": "integer", "minimum": 0, "default": 123456, "description": "The random seed. The same seed and data train the same model: training runs on one thread, because YDF's training is the same for a seed only at the same thread count." },
                    "score": { "type": "string", "description": "The Parquet file the model is applied to, relative to the protocol directory. Unset, the training table is scored. It needs every feature, with the same types; it need not hold the label." },
                    "out": { "type": "string", "description": "The Parquet file predictions are written to: every row and column of the scored table, in the file's order, plus the prediction column, and for classification `<prediction column>_probability`, the probability of the predicted class. Two runs on the same inputs and seed write the same bytes." },
                    "prediction_column": { "type": "string", "default": "prediction", "description": "The name of the prediction column in `out`. The prediction has the label's type for classification and is DOUBLE for regression. Refused when the scored table already has the column, or when `out_of_fold` is set and the name is `fold` (in any letter case)." },
                    "model": { "type": "string", "description": "A directory the trained model is saved to, in YDF's own format, which YDF's tools read. Replaced on every run, so it must be absent, empty or a YDF model already; the step refuses to replace any other directory. YDF's saved files differ in their bytes from run to run even when the model is the same, so a step reading the directory re-runs after every training." },
                    "tune": {
                        "type": "object",
                        "minProperties": 1,
                        "additionalProperties": {
                            "type": "array",
                            "minItems": 1,
                            "items": {
                                "oneOf": [
                                    { "type": "string" },
                                    { "type": "number" },
                                    { "type": "boolean" }
                                ]
                            }
                        },
                        "description": "Random-search hyperparameter space: each key names a YDF learner parameter and holds a non-empty list of candidate values to try."
                    },
                    "tune_trials": { "type": "integer", "minimum": 1, "description": "How many random-search trials `tune` evaluates. Unset, 20 when `tune` is set. Refused without `tune`." },
                    "tune_folds": { "type": "integer", "minimum": 2, "description": "When set, evaluates each `tune` trial by cross-validation over this many folds instead of the learner's own hold-out split. Refused without `tune`." },
                    "tune_metric": { "type": "string", "enum": YDF_TUNE_METRICS, "description": "Metric `tune` maximises (or minimises for losses and errors): `accuracy`, `auc`, `pr-auc` or (for `gradient_boosted_trees` only) `loss` for classification (`auc` and `pr-auc` require exactly two classes); `rmse`, `mae`, `mse` or (for `gradient_boosted_trees` only) `loss` for regression. Unset, YDF's default for the task. Refused without `tune`." },
                    "tune_log": { "type": "string", "description": "Optional Parquet file recording every `tune` trial: `trial`, `score`, `is_best`, `params_json` and one column per tuned parameter. Refused without `tune`." },
                    "select_features": { "type": "string", "enum": YDF_SELECT_METHODS, "description": "When set to `backward`, runs backward feature selection to keep the most useful subset of inputs. Needs at least two features." },
                    "select_metric": { "type": "string", "enum": YDF_SELECT_METRICS, "description": "Objective metric for `select_features`: `loss` or `accuracy` for classification; `rmse` or (for `gradient_boosted_trees` only) `loss` for regression. Unset, YDF's default. Refused without `select_features`." },
                    "select_removal_ratio": { "type": "number", "exclusiveMinimum": 0, "exclusiveMaximum": 1, "description": "Fraction of remaining features removed per backward-selection round. Refused with `select_removal_count` or without `select_features`." },
                    "select_removal_count": { "type": "integer", "minimum": 1, "description": "Number of features removed per backward-selection round. Refused with `select_removal_ratio` or without `select_features`." },
                    "feature_selection_log": { "type": "string", "description": "Optional Parquet file recording each round of `select_features`: `round`, `num_features`, `features`, `score`, `is_best` and `metrics_json`. Refused without `select_features`." },
                    "out_of_fold": { "type": "string", "description": "Optional Parquet file holding out-of-fold predictions for every row of `train`, in original row order, with `fold` and the prediction columns so models can be stacked. Classification splits are stratified by label." },
                    "folds": { "type": "integer", "minimum": 2, "description": "Number of folds for `out_of_fold`. Unset, 5 when `out_of_fold` is set. Refused without `out_of_fold`." }
                }),
                &["train", "label", "out"],
            );
            schema["x-at-most-one-of"] = json!(["select_removal_ratio", "select_removal_count"]);
            schema
        }
        "ydf_analyze" => object(
            json!({
                "model": { "type": "string", "description": "The directory holding the saved YDF model, as the `model` of a `ydf@1` step names it, relative to the protocol directory." },
                "mode": { "type": "string", "enum": ydf_analyze::MODES, "description": "What to write: `importance` (variable importances from the model, plus permutation importances when `data` is given), `partial_dependence` (mean predictions across a grid of values for each feature), `shap` (TreeSHAP contributions per row of `data`), or `structure` (tree nodes and readable text diagrams)." },
                "out": { "type": "string", "description": "The Parquet file the explanation table is written to. Two runs on the same model and data write the same bytes." },
                "data": { "type": "string", "description": "The Parquet file of rows to analyse, relative to the protocol directory. Required for `partial_dependence` and `shap` (label not needed); optional for `importance` (adds permutation importances and requires the label column); refused for `structure`." },
                "features": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "Optional subset of the model's features to compute partial dependence for, in order. Leave out for every input feature. Used in `partial_dependence`; ignored in other modes." },
                "num_bins": { "type": "integer", "minimum": 2, "description": "How many quantile grid points to evaluate for each numerical feature in `partial_dependence`. Unset, 20. Used in `partial_dependence`; ignored in other modes." },
                "permutation_rounds": { "type": "integer", "minimum": 1, "description": "How many permutation rounds to average for permutation variable importance when `data` is supplied in `importance`. Unset, 1. Ignored in other modes." },
                "max_trees": { "type": "integer", "minimum": 1, "description": "At most this many trees from the forest, starting from tree 0. Unset, every tree. Used in `structure`; ignored in other modes." },
                "max_depth": { "type": "integer", "minimum": 1, "description": "At most this depth from each tree's root. Unset, full depth. Used in `structure`; ignored in other modes." }
            }),
            &["model", "mode", "out"],
        ),
        "ydf_apply" => object(
            json!({
                "model": { "type": "string", "description": "The directory holding the saved model, as the `model` of a `ydf@1` step names it, relative to the protocol directory." },
                "score": { "type": "string", "description": "The Parquet file the model is applied to, relative to the protocol directory. It needs every feature the model learned from, with a type the model can read, and need not hold the label." },
                "out": { "type": "string", "description": "The Parquet file predictions are written to: every row and column of `score`, in the file's order, plus the prediction column, and for a classification model `<prediction column>_probability`, the probability of the predicted class." },
                "prediction_column": { "type": "string", "default": "prediction", "description": "The name of the prediction column in `out`. A class comes back as text, because a YDF model does not keep its label's type; a regression model's prediction is DOUBLE. Refused when the scored table already has the column." }
            }),
            &["model", "score", "out"],
        ),
        "sklearn_linear" => object(
            json!({
                "table": { "type": "string", "description": "The table of rows to learn from. A row missing the target or a feature is left out." },
                "target_column": { "type": "string", "description": "The column holding the class the model learns to predict, of two or more." },
                "features": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "The numeric columns the model learns from. Turn a category into numbers with `encode-column` first. The step scales them for training itself." },
                "algorithm": { "type": "string", "enum": sklearn_linear::ALGORITHMS, "description": "`softmax_regression` gives each class a probability. `linear_svm` separates each class from the rest by the widest margin and gives no probability, so `apply-model` refuses `probability_column` for it." },
                "regularisation": { "type": "number", "exclusiveMinimum": 0, "default": 1.0, "description": "How strongly large coefficients are held back: the inverse of scikit-learn's `C`. Raise it when the model does well on its own rows and badly on new ones." },
                "model": { "type": "string", "description": "The table the model is written to, one row per parameter, as `train-linear-model` writes one. `apply-model` scores with it and `model_store` saves it." }
            }),
            &["table", "target_column", "features", "algorithm", "model"],
        ),
        "model_store" => object(
            json!({
                "table": { "type": "string", "description": "The model table to save, as `train-linear-model` or `sklearn_linear` made it. Set it with `store`." },
                "store": { "type": "string", "description": "The folder the model is saved to, relative to the protocol directory. It is replaced on every run, so it must be absent, empty or a saved model already; the step refuses to replace any other folder." },
                "from": { "type": "string", "description": "The folder of a saved model to load. Set it with `into`, `library` and `library_version`." },
                "into": { "type": "string", "description": "The table the saved model is loaded into, which `apply-model` reads." },
                "library": { "type": "string", "description": "The library the loaded model must have been trained with, as the model table's `library` column names it: `duckdb`, `scikit-learn` or `stats_duck`. The step refuses a model of another." },
                "library_version": { "type": "string", "description": "The version of `library` the loaded model must have been trained with, as the model table's `library_version` column holds it. The step refuses a model of another version." }
            }),
            &[],
        ),
        "statsforecast" => object(
            json!({
                "input": { "type": "string", "description": "The Parquet file of known values, one row for each series and period, relative to the protocol directory. The periods of a series must be evenly spaced, with none missing or repeated, and every series must have the same step." },
                "series": { "type": "string", "description": "The column that says which series a row belongs to: text, an integer or another type that is not a floating-point number. Leave it out when the whole table is one series." },
                "time": { "type": "string", "description": "The column that orders a series: a date, a timestamp or an integer. The step between periods is read from it, by calendar months where every date falls on the same day of the month (or on its last day), and otherwise as a fixed length." },
                "value": { "type": "string", "description": "The numeric column to forecast. A NULL, NaN or infinite value is refused: filter or fill it in a SQL step first." },
                "horizon": { "type": "integer", "minimum": 1, "description": "How many periods to forecast after each series' last one." },
                "model": { "type": "string", "enum": STATSFORECAST_MODELS, "default": "auto", "description": "The model. `arima`, `ets` and `theta` each select their own form for a series. `naive` repeats the last value, `seasonal_naive` the last season, `mean` the average, and `drift` carries on the line from the first value to the last. `auto` chooses for each series between `arima` (with a season of 12 or less, since it is slow on a longer one), `ets`, `theta`, `seasonal_naive` (with a season) and `naive`, by the smallest mean absolute error over up to three of the series' own last horizons; a series too short to test on gets `seasonal_naive`, or `naive` when it has no season or too few rows for one." },
                "season_length": { "type": "integer", "minimum": 1, "description": "How many periods make a season; 1 is no season. Unset, it follows the time step: 12 for months, 4 for quarters, 7 for days, 24 for hours, and 1 for any other step or an integer time." },
                "levels": { "type": "array", "items": { "type": "integer", "minimum": 1, "exclusiveMaximum": 100 }, "minItems": 1, "description": "The prediction intervals to write, as percentages. Unset, 80 and 95. `95` writes `lower_95` and `upper_95`, the range the model expects to hold the value 95 times in 100." },
                "out": { "type": "string", "description": "The Parquet file forecasts are written to: one row for each series and future period, sorted by both, with the series and time columns under their own names and types, `model` (the model used), `forecast`, and `lower_<level>` and `upper_<level>` for each level. Two runs on the same input write the same bytes; no model draws on a random seed the step could set." }
            }),
            &["input", "time", "value", "horizon", "out"],
        ),
        "surprise" => object(
            json!({
                "ratings": { "type": "string", "description": "The Parquet file of known ratings, one row for each user and item, relative to the protocol directory. A NULL, or a second rating of one item by one user, is refused: filter or aggregate it in a SQL step first." },
                "user": { "type": "string", "description": "The column that names the user: text, an integer or another type that is not a floating-point number." },
                "item": { "type": "string", "description": "The column that names the item, of a type `user` could have." },
                "rating": { "type": "string", "description": "The numeric column holding the rating. Predicted ratings are held between the lowest and highest rating in the table." },
                "algorithm": { "type": "string", "enum": SURPRISE_ALGORITHMS, "default": "svd", "description": "How to learn from the ratings. `svd`: matrix factorisation with a bias for each user and item. `nmf`: matrix factorisation with factors that are never negative, which refuses a negative rating. `knn`: a weighted average of the user's ratings of the 40 most similar items, the slowest of the three on a large table." },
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
        "hmmlearn" => object(
            json!({
                "input": { "type": "string", "description": "The Parquet file of observations, one row for each step of a sequence, relative to the protocol directory. A NULL in a column the step uses is refused: filter or fill it in a SQL step first." },
                "sequence": { "type": "string", "description": "The column that says which sequence a row belongs to: text, an integer or another type that is not a floating-point number. Sequences may differ in length, and one model is fitted to them all. Leave it out when the whole table is one sequence." },
                "order_by": { "type": "string", "description": "The column that orders the rows of a sequence: a number, a date or a time. Only the order counts, not the gap between two rows. Two rows of a sequence at the same place are refused." },
                "values": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "The observed columns: one or more numeric columns for `gaussian`, one or more columns of whole numbers of 0 or more for `poisson`, and exactly one column of text, integers or booleans for `categorical`. A column holding one value throughout is refused." },
                "states": { "type": "integer", "minimum": 1, "description": "How many hidden states the model has." },
                "emissions": { "type": "string", "enum": hmmlearn::EMISSIONS, "default": "gaussian", "description": "What a state gives off. `gaussian`: numbers around a mean, with a covariance. `poisson`: counts at a rate. `categorical`: symbols, each with a probability." },
                "covariance": { "type": "string", "enum": hmmlearn::COVARIANCES, "description": "How `gaussian` columns vary together. `diag`, used when unset: each state has a variance for each column. `full`: each state has a whole covariance matrix. `tied`: every state shares one. Refused with other emissions." },
                "restarts": { "type": "integer", "minimum": 1, "default": 10, "description": "How many starting points to fit from. Fitting finds the best model near where it starts, so the one with the highest log-likelihood of them all is kept." },
                "iterations": { "type": "integer", "minimum": 1, "default": 1000, "description": "The most passes one fit makes. A fit stops sooner once a pass raises the log-likelihood by less than 0.0001; the step says so when the best fit never did." },
                "seed": { "type": "integer", "minimum": 0, "exclusiveMaximum": 4294967296u64, "default": 123456, "description": "The random seed of the first restart; each later one takes the next number. The same seed and data write the same bytes, whatever order the rows are in." },
                "out": { "type": "string", "description": "The Parquet file states are written to: every row and column of `input`, sorted by `sequence` and `order_by`, plus `state`, the row's state on the most likely path through its sequence. States count from 0, in order of the mean or rate of the first of `values`, or, for `categorical`, from the state likeliest to give the first symbol." },
                "parameters": { "type": "string", "description": "A Parquet file to write the model to, one number to a row, as `parameter`, `state`, `to_state`, `value_column`, `other_column`, `symbol` and `value`. `parameter` is `initial` (the chance a sequence starts in the state), `transition` (the chance of moving on to `to_state`), and `mean` and `covariance`, `rate` or `emission` (the chance of `symbol`). A state no row was ever seen to follow has even odds of every next state." },
                "log_likelihoods": { "type": "string", "description": "A Parquet file to write each sequence's log-likelihood under the model to: the sequence column, `rows` and `log_likelihood`. A sequence unlike the others has a low one for its length." }
            }),
            &["input", "order_by", "values", "states", "out"],
        ),
        "highs" => object(
            json!({
                "variables": { "type": "string", "description": "The Parquet file of the problem's variables, the quantities to decide, one row for each, relative to the protocol directory." },
                "variable": { "type": "string", "description": "The column that names a variable, text or an integer. `coefficients` and `quadratic` name variables in a column of the same name." },
                "sense": { "type": "string", "enum": highs::SENSES, "description": "Whether to `maximise` or `minimise` the objective." },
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
        "sklearn_mlp" => object(
            json!({
                "train": { "type": "string", "description": "The Parquet file the network is trained on, relative to the protocol directory." },
                "label": { "type": "string", "description": "The column the network learns to predict. A training row with a NULL label is refused: filter it out in a SQL step first." },
                "model": { "type": "string", "description": "The directory the trained network is saved to, as `model.skops` (the fitted scikit-learn pipeline, which `skops.io.load` reads back without running code from the file) and `model.json` (the library and version that trained it, the SHA-256 of `model.skops`, the features, and how training went). Replaced on every run, so it must be absent, empty or a model this step saved already; the step refuses to replace any other directory. The saved files differ in their bytes from run to run even when the network is the same, so a step reading the directory re-runs after every training." },
                "task": { "type": "string", "enum": sklearn_mlp::TASKS, "default": "classification", "description": "What the label is. `classification`: a class, held as text, an integer or a boolean, and the prediction is the most probable class. `regression`: a number, and the prediction is a number." },
                "features": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "The columns the network learns from. Leave it out to learn from every column of `train` but the label, which includes an id column if the table has one; name the features to leave such a column out. Each is a number, a boolean or text. Numbers are scaled to mean 0 and variance 1, and each value of a text column becomes an input of its own, up to 1,000 values. A NULL is refused: fill or filter it in a SQL step first." },
                "hidden_layers": { "type": "array", "items": { "type": "integer", "minimum": 1 }, "minItems": 1, "description": "How many units each hidden layer has, from the input side: `[64, 32]` is a layer of 64, then one of 32. Unset, one layer of 100." },
                "activation": { "type": "string", "enum": sklearn_mlp::ACTIVATIONS, "default": "relu", "description": "How a hidden unit responds to its input." },
                "solver": { "type": "string", "enum": sklearn_mlp::SOLVERS, "default": "adam", "description": "How the weights are found. `adam`: gradient descent that sets its own step sizes. `sgd`: plain stochastic gradient descent. `lbfgs`: a method that uses every row at once, often the best on a small table and slow on a large one." },
                "max_iter": { "type": "integer", "minimum": 1, "default": 200, "description": "The most passes training makes over the rows, or, for `lbfgs`, the most iterations. Training that uses them all prints a line saying so." },
                "validation_fraction": { "type": "number", "exclusiveMinimum": 0, "exclusiveMaximum": 1, "description": "The share of the training rows held back to decide when to stop: training ends once the score on them stops improving, and the best network is kept. `model.json` records that score: the share classified correctly, or R squared for a regression. Unset, every row is trained on. Refused with `lbfgs`." },
                "seed": { "type": "integer", "minimum": 0, "exclusiveMaximum": 4294967296u64, "default": 123456, "description": "The random seed for the starting weights, the order rows are visited in and the rows held back. The same seed and the same rows in the same order train the same network: training runs on one thread." },
                "score": { "type": "string", "description": "The Parquet file the network is applied to, relative to the protocol directory. Unset, the training table is scored. It needs every feature, with the same types; it need not hold the label. Needs `out`." },
                "out": { "type": "string", "description": "The Parquet file predictions are written to: every row and column of the scored table, in the file's order, plus the prediction column, and for classification `<prediction column>_probability`, the probability of the predicted class. Unset, the step only trains and saves. Two runs on the same inputs and seed write the same bytes." },
                "prediction_column": { "type": "string", "default": "prediction", "description": "The name of the prediction column in `out`. The prediction has the label's type for classification and is DOUBLE for regression. Refused when the scored table already has the column. Needs `out`." }
            }),
            &["train", "label", "model"],
        ),
        "rules" => object(
            json!({
                "input": { "type": "string", "description": "The Parquet file the rules describe, relative to the protocol directory." },
                "label": { "type": "string", "description": "The column that marks the group: text, an integer or a boolean. A row with a NULL label is refused: filter it out in a SQL step first." },
                "positive": { "type": "string", "description": "The value of `label` that rows in the group hold, as text: quote a number or a boolean (`\"1\"`, `\"true\"`)." },
                "method": { "type": "string", "enum": rules::METHODS, "default": "ripper", "description": "How rules are found. `ripper`: a short set of rules that together pick out the group, by RIPPER rule induction. `subgroups`: the single descriptions under which the group is most over-represented, each ranked by itself, by an exhaustive subgroup search." },
                "features": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "The columns a rule may test. Leave it out for every column of `input` but the label. Each is a number, a boolean, or text with at most 100 different values. `ripper` refuses a NULL; `subgroups` can test for one." },
                "max_rules": { "type": "integer", "minimum": 1, "description": "The most rules to write. Unset, `ripper` stops when another rule would not help, and `subgroups` writes 10." },
                "max_conditions": { "type": "integer", "minimum": 1, "description": "The most columns one rule tests. Unset, `ripper` has no limit and `subgroups` takes 3. The subgroup search grows steeply with it." },
                "bins": { "type": "integer", "minimum": 2, "default": 10, "description": "How many ranges a number is cut into, each holding about as many rows as its repeated values allow. A column with no more different values than this is tested value by value." },
                "seed": { "type": "integer", "minimum": 0, "default": 123456, "description": "The random seed for the rows `ripper` holds back to prune its rules. The same seed and the same rows in the same order find the same rules. `subgroups` draws nothing at random, so the seed does not change it." },
                "out": { "type": "string", "description": "The Parquet file rules are written to, one row for each: `rule` (its number, from 1), `condition` (the rule as a DuckDB SQL condition over the columns of `input`), `rows` (how many it covers), `positives` (how many of those are in the group), `support` (`rows` as a share of the table), `precision` (`positives` as a share of `rows`), `recall` (`positives` as a share of the group), `lift` (`precision` over the group's share of the table) and `quality` (weighted relative accuracy: `support` times `precision` less the group's share). `ripper`'s rules are in the order it learned them and `subgroups`' best first. No rule found writes no rows." }
            }),
            &["input", "label", "positive", "out"],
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
                "columns": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "The numeric columns to reduce, in order. A numeric scalar contributes one feature; a list/array of numerics (a vector column) contributes one per element. There is no text column and no model: to map text, write a vector column from it first (the `embed-text` operation, or `image_embed` for images)." },
                "out": { "type": "string", "description": "Parquet to write: every input column plus projection_x and projection_y as DOUBLE, and projection_fit_id (VARCHAR, same value on every row) fingerprinting the exact numbers and knobs this fit consumed." },
                "fit": { "type": "string", "description": "Where the fitted projection is kept between runs, and the field that makes the map hold still when rows are appended. Declared as an asset this step both READS and PRODUCES: the first run writes it, every later run reads it back, and rows the fit already holds come back with the same coordinates while appended rows are placed into that layout instead of starting a new one. Omit it and every run refits the whole input, so appending one row moves every point. Two consequences worth knowing before you set it: deleting the file marks the step stale and refits, which is how you ask for a new layout on purpose; and moving neighbors, min_dist or metric while a fit exists is REFUSED naming the mismatch, because those knobs are part of what the fit is." },
                "neighbors": { "type": "integer", "minimum": 2, "default": 15, "x-at-most": { "rows_of": "input", "minus": 1, "bounds_default": true }, "x-ends": ["local", "global"], "description": "UMAP n_neighbors: low reads local structure, high reads global. At most one below the input's row count: arc run counts the rows of the Parquet `input` names when the step runs, and refuses a value above that bound before the script starts, naming the value and the row count. An unset value takes 15 or that bound, whichever is smaller. x-at-most states the bound for a program: rows_of names the with: key whose Parquet is counted, minus what is taken off its row count, and bounds_default that the bound applies to the default as well. The bound is arcform's, not umap-learn's, so umap-learn's documentation for n_neighbors does not describe it." },
                "min_dist": { "type": "number", "minimum": 0, "exclusiveMaximum": 1, "default": 0.1, "x-ends": ["packed", "spread"], "description": "UMAP min_dist: how tightly points may pack." },
                "metric": { "type": "string", "enum": UMAP_METRICS, "default": "euclidean", "description": "How the distance between two rows is measured. The default is the reading an arbitrary feature matrix wants; cosine is the reading an L2-normalised vector column wants. Nothing here scales your columns: under euclidean a wider-spread column dominates the layout, which is a decision for the SQL step that selects them." }
            }),
            &["input", "columns", "out"],
        ),
        "reduce_columns" => {
            let mut schema = object(
                json!({
                    "input": { "type": "string", "description": "The Parquet file holding the columns to reduce, relative to the protocol directory." },
                    "columns": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "The numeric columns to reduce, in order. A column of numbers gives one feature; a list or array of numbers, such as a vector column, gives one for each element, and every row's list must be the same length. A NULL, a NaN or an infinity is refused. Nothing here scales a column, so one with a wider spread counts for more: scale them in a SQL step first if they should count alike." },
                    "method": { "type": "string", "enum": reduce_columns::METHODS, "description": "How to reduce them. `pca` takes the mean off each column and finds the directions the rows vary most in. `svd` does the same without taking the mean off, which suits counts and other columns where 0 means none. `tsne` lays the rows out so that similar ones sit together: distances between far groups mean little, and a new row cannot be placed in an earlier layout. It compares every row with every other, so it is slow past some tens of thousands of rows." },
                    "out": { "type": "string", "description": "The Parquet file to write, relative to the protocol directory: every input column in the input's row order, then `component_1`, `component_2` and so on as DOUBLE, and `component_fit_id`, the same text on every row, which names the fit (or, for `tsne`, the data and settings) the components came from." },
                    "components": { "type": "integer", "minimum": 1, "default": 2, "description": "How many columns to reduce to. `pca` and `svd` take up to the number of features or of rows, whichever is smaller; `tsne` takes 2 or 3." },
                    "fit": { "type": "string", "description": "For `pca` and `svd`: the file the fit is kept in, as JSON. The first run writes it and every later one reads it, so rows added later are placed in the same space and earlier rows keep their components. A step that changes `method`, `columns` or `components` while the file exists is refused; delete the file to fit again. Leave it out and every run fits the rows it is given. Refused with `tsne`." },
                    "perplexity": { "type": "number", "minimum": 1, "description": "For `tsne`: roughly how many neighbours each row is kept near. Low draws small groups, high the overall shape. At most a third of the other rows. Unset, 30 or that bound, whichever is smaller. Refused with `pca` and `svd`." },
                    "seed": { "type": "integer", "minimum": 0, "default": 0, "description": "Where `tsne` starts its layout. The same seed, data and settings give the same layout on the same machine. `pca` and `svd` are worked out exactly, with nothing random, so they give the same answer whatever the seed." }
                }),
                &["input", "columns", "method", "out"],
            );
            schema["x-at-most-one-of"] = json!(["fit", "perplexity"]);
            schema
        }
        "uv" => object(
            json!({
                "script": { "type": "string", "description": "The Python script to run, relative to the protocol directory. The Protocol carries it; this operator never fetches one." },
                "sha256": { "type": "string", "pattern": "^[0-9a-f]{64}$", "description": "The script's SHA-256, lowercase hex. Checked against the bytes on disk before uv is spawned, so `op: uv@1` addresses exact bytes the way a frozen-script operator does. Editing the script is therefore a manifest edit too; the refusal prints the digest it found." },
                "deps": { "type": "array", "items": { "type": "string", "pattern": "^[A-Za-z0-9._-]+(\\[[A-Za-z0-9._,-]+\\])?==[A-Za-z0-9._+-]+$" }, "description": "Third-party requirements, each pinned `package==version`, passed to uv as --with. A range, a wildcard, an environment marker or a direct reference is refused at manifest load: any of them lets two Runs a month apart install different code while the manifest reads as unchanged." },
                "args": { "type": "array", "items": { "type": "string" }, "description": "Arguments appended after the script path, verbatim and in order." },
                "reads": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "What the step consumes. Required and non-empty: this is what puts the step in the asset graph, so a changed input marks it stale instead of being silently skipped. Names follow the same rule as a manifest `depends_on:`: a trailing separator is a directory, a glob metacharacter is a pattern." },
                "produces": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "What the step writes. Required and non-empty, so a step downstream of this one can go stale in turn." }
            }),
            &["script", "sha256", "reads", "produces"],
        ),
        "bun" => object(
            json!({
                "script": { "type": "string", "pattern": "\\.(js|mjs|cjs|jsx|ts|mts|cts|tsx)$", "description": "The JavaScript or TypeScript file to run, relative to the protocol directory. The Protocol carries it; this operator never fetches one. Bun runs a copy of this one file, in a temporary directory, so an import of another file beside it is not found: bundle such a script into one file first." },
                "sha256": { "type": "string", "pattern": "^[0-9a-f]{64}$", "description": "The script's SHA-256, lowercase hex. Checked against the bytes on disk before Bun is started. Editing the script is therefore a manifest edit too; the refusal prints the digest it found." },
                "deps": { "type": "array", "items": { "type": "string", "pattern": "^(@[A-Za-z0-9][A-Za-z0-9._-]*/)?[A-Za-z0-9][A-Za-z0-9._-]*@[0-9]+\\.[0-9]+\\.[0-9]+(-[0-9A-Za-z.-]+)?$" }, "description": "npm packages, each pinned `name@version`. A range, a tag or an address is refused at manifest load, since any of them can install different code later. The packages these need in turn are not pinned: list one here to fix the version the script imports. A package the script imports and this leaves out is not installed." },
                "args": { "type": "array", "items": { "type": "string" }, "description": "Arguments passed to the script, verbatim and in order." },
                "reads": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "What the step consumes. Required and non-empty: this is what puts the step in the asset graph, so a changed input marks it stale instead of being silently skipped. Names follow the same rule as a manifest `depends_on:`: a trailing separator is a directory, a glob metacharacter is a pattern." },
                "produces": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "What the step writes. Required and non-empty, so a step downstream of this one can go stale in turn." }
            }),
            &["script", "sha256", "reads", "produces"],
        ),
        "uvr" => object(
            json!({
                "script": { "type": "string", "description": "The R script to run, relative to the protocol directory. The Protocol carries it; this operator never fetches one. It is UTF-8 text with no `# /// script` header of its own, since `r` and `deps` take that header's place. R runs a copy of this one file, in a temporary directory, with the protocol directory as its working directory." },
                "sha256": { "type": "string", "pattern": "^[0-9a-f]{64}$", "description": "The script's SHA-256, lowercase hex. Checked against the bytes on disk before uvr is started. Editing the script is therefore a manifest edit too; the refusal prints the digest it found." },
                "r": { "type": "string", "pattern": "^[0-9]+\\.[0-9]+\\.[0-9]+$", "description": "The exact R version to run, such as `4.5.1`. uvr downloads it the first time, unless UVR_R_DOWNLOADS is `never`." },
                "deps": { "type": "array", "items": { "type": "string", "pattern": "^[A-Za-z][A-Za-z0-9.]*[A-Za-z0-9]==[0-9]+([.-][0-9]+)+$" }, "description": "CRAN packages, each pinned `package==version`. A range, a Bioconductor package or a git address is refused at manifest load. The packages these need in turn are not pinned: list one here to pin it. A package the script loads and this leaves out is not found, even when the machine has it. An older version may have to be compiled, which needs the machine's build tools." },
                "args": { "type": "array", "items": { "type": "string" }, "description": "Arguments passed to the script, verbatim and in order; `commandArgs(trailingOnly = TRUE)` reads them." },
                "reads": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "What the step consumes. Required and non-empty: this is what puts the step in the asset graph, so a changed input marks it stale instead of being silently skipped. Names follow the same rule as a manifest `depends_on:`: a trailing separator is a directory, a glob metacharacter is a pattern." },
                "produces": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "What the step writes. Required and non-empty, so a step downstream of this one can go stale in turn." }
            }),
            &["script", "sha256", "r", "reads", "produces"],
        ),
        "ducklake_publish" => object(
            json!({
                "file": { "type": "string", "description": "The built Parquet to publish, relative to the protocol directory. Declared as a read, so the step runs after whatever produces it and re-runs only when it was rebuilt. A byte-for-byte copy is registered, never the file itself: a build rewrites its output in place, and a registered file must never change." },
                "catalog": { "type": "string", "description": "The DuckLake catalogue: a local catalogue file, relative to the protocol directory, or a DuckLake connection string such as `postgres:dbname=lake`. A leading `ducklake:` is accepted." },
                "data_path": { "type": "string", "description": "Optional DATA_PATH for the attach. Omitted, DuckLake uses the path the catalogue records, or `<catalog>.files/` for a new file catalogue. Must be local in this version." },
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
                "reference_index": {
                    "type": "object",
                    "additionalProperties": false,
                    "description": "When set, a live publish rebuilds the lake's compact ReferenceIndex v1 (`reference-index.json.gz`) from the updated catalogue and uploads it with `Content-Type: application/gzip`, `Cache-Control: public, max-age=60` and signed `x-amz-meta-sha256` (skipping the write when unchanged). Skipped on a local fallback publish, though `config` is still validated.",
                    "properties": {
                        "key": { "type": "string", "description": "Object key in the bucket. Omitted: `reference-index.json.gz` beside `catalog` (for example `catalog/reference-index.json.gz`). Relative, without leading/trailing `/`, empty segments, `.` or `..`." },
                        "config": { "type": "string", "description": "Optional YAML or JSON policy file (exclusions, shared filters, prefix rules, normalisations, name hints, extra keys), relative to the protocol directory." },
                        "no_bypass_edge": { "type": "boolean", "default": false, "description": "Read Parquet copies and lengths through the edge cache instead of appending cache-busting query parameters." },
                        "force": { "type": "boolean", "default": false, "description": "Upload the index even when the remote object's SHA-256 and cache policy already match." }
                    }
                },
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
                    "description": "Allow publish steps inside the child Protocol unless the parent runs with `--no-publish` (forwarding `--publish` when the parent runs with it). When false, the child runs with `--no-publish`. Setting true makes the step run every time."
                }
            }),
            &["protocol"],
        ),
        "statistics_read" => object(
            json!({
                "path": { "type": "string", "description": "The data file, relative to the protocol dir. Its extension names its format: `.sas7bdat` or `.xpt` (SAS), `.sav`, `.zsav` or `.por` (SPSS), or `.dta` (Stata)." },
                "output": { "type": "string", "description": "Destination table created or replaced in the pipeline database (`table` or `schema.table`)." },
                "variables": { "type": "string", "description": "Optional second table with a row for each variable: its position, column name, label, format and value labels." },
                "values": {
                    "type": "string",
                    "enum": ["codes", "labels"],
                    "default": "codes",
                    "description": "What a value with a label is loaded as: `codes` keeps the stored value and the column's type; `labels` loads the label, which makes the column text (`.sav`, `.zsav` and `.dta` only)."
                }
            }),
            &["path", "output"],
        ),
        "pdf_read" => object(
            json!({
                "path": { "type": "string", "description": "The PDF, relative to the protocol dir." },
                "output": { "type": "string", "description": "Destination table created or replaced in the pipeline database (`table` or `schema.table`)." },
                "words": { "type": "string", "description": "Optional table of positioned words: one row per word (`page`, `line`, `word`, `text`, `x0`, `x1`, `top`, `bottom`, `font_size`, `page_width`, `page_height`), ordered by page, printed line and left-to-right position." },
                "lines": { "type": "string", "description": "Optional table of printed lines: one row per line (`page`, `line`, `text`, `x0`, `x1`, `top`, `bottom`, `word_count`, `page_width`, `page_height`), ordered top to bottom on each page." },
                "line_tolerance": {
                    "type": "number",
                    "minimum": 0.0,
                    "default": 2.0,
                    "description": "Vertical distance in points within which words are grouped onto the same printed line when `words` or `lines` is set."
                },
                "on_error": {
                    "type": "string",
                    "enum": ["fail", "skip"],
                    "default": "fail",
                    "description": "What to do with a page whose text cannot be read: `fail` the step, or `skip` it, leaving its `text` NULL (and omitting its rows from `words` and `lines`) and naming the page in the step's output."
                }
            }),
            &["path", "output"],
        ),
        "evtx_read" => object(
            json!({
                "path": { "type": "string", "description": "The `.evtx` event log, relative to the protocol dir." },
                "output": { "type": "string", "description": "Destination table created or replaced in the pipeline database (`table` or `schema.table`)." },
                "on_error": {
                    "type": "string",
                    "enum": ["fail", "skip"],
                    "default": "fail",
                    "description": "What to do with a part of the log that cannot be read: `fail` the step, or `skip` it, counting the parts left out in the step's output."
                }
            }),
            &["path", "output"],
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
        "describe_write" => object(
            json!({
                "input": { "type": "string", "description": "The table or view `dictionary` and `schema` describe: a bare name, or schema.table. Needed with either." },
                "dictionary": { "type": "string", "pattern": "\\.(csv|json|md)$", "description": "The data dictionary to write: each column's name, storage type, FineType label and description. The file's ending picks CSV (`.csv`), JSON (`.json`) or a Markdown table (`.md`)." },
                "schema": { "type": "string", "pattern": "\\.json$", "description": "The JSON Schema to write, from FineType's profile of the table. The step checks it against every row; where a column's values break the rules of the type FineType gave it, those rules are left out and the step warns." },
                "lineage": { "type": "string", "pattern": "\\.json$", "description": "The Protocol's lineage to write, in JSON: the tables and files each step reads and makes, as `arc protocol read` reports them." },
                "descriptions": { "type": "object", "additionalProperties": { "type": "string" }, "description": "The dictionary's description of each column named. A column left out takes the comment set on it in the database, else FineType's description of its type." }
            }),
            &[],
        ),
        "image_embed" => object(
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
                    "description": "Column of `input` holding the path of each image: a PNG, JPEG, GIF, WebP, BMP or TIFF file, relative to the Protocol's folder or absolute. A NULL path has a NULL vector."
                },
                "as": {
                    "type": "string",
                    "default": "embedding",
                    "description": "Name of the new vector column, a `FLOAT[]` of 512 numbers scaled to length one."
                },
                "on_error": {
                    "type": "string",
                    "enum": ["fail", "skip"],
                    "default": "fail",
                    "description": "What to do with an image that is missing or cannot be read: `fail` stops the step naming the first; `skip` leaves its vector NULL and says how many were skipped."
                }
            }),
            &["input", "output", "column"],
        ),
        "analyse_text" => object(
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
                    "description": "Column of `input` holding text to score or detect the language of. NULL and blank cells produce NULL across the added columns."
                },
                "sentiment": {
                    "type": "boolean",
                    "default": true,
                    "description": "Add VADER sentiment columns (`sentiment_compound`, `sentiment_positive`, `sentiment_negative`, `sentiment_neutral` and `sentiment_label`). Scored against VADER's English lexicon."
                },
                "language": {
                    "type": "boolean",
                    "default": true,
                    "description": "Add detected language columns (`language_code` as ISO 639-3, `language_name`, `language_script`, `language_confidence` and `language_reliable`)."
                },
                "prefix": {
                    "type": "string",
                    "default": "",
                    "description": "Optional text prepended to every added column name, for avoiding a clash with an existing column or analysing two text columns in separate steps."
                }
            }),
            &["input", "output", "column"],
        ),
        "find_topics" => object(
            json!({
                "input": {
                    "type": "string",
                    "description": "Parquet file holding the texts to group into topics, relative to the protocol directory."
                },
                "column": {
                    "type": "string",
                    "description": "Text column of `input` to model. Rows with a NULL value are refused: filter or fill them in a SQL step first."
                },
                "id": {
                    "type": "string",
                    "description": "Optional document identifier column carried into `weights`. Must be non-NULL, unique and not floating-point; when set, rows are sorted by `id` before fitting so input order does not move the output. Omitted, `weights` carries a 0-based `row_index` in input file order."
                },
                "topics": {
                    "type": "integer",
                    "minimum": 2,
                    "description": "Number of topics to discover across the corpus."
                },
                "top_words": {
                    "type": "integer",
                    "minimum": 1,
                    "default": 10,
                    "description": "Number of top-weighted terms written for each topic in `out`."
                },
                "max_features": {
                    "type": "integer",
                    "minimum": 1,
                    "default": 5000,
                    "description": "Maximum vocabulary size kept by term frequency."
                },
                "min_df": {
                    "type": "integer",
                    "minimum": 1,
                    "default": 2,
                    "description": "Minimum number of documents a term must appear in to enter the vocabulary."
                },
                "max_df": {
                    "type": "number",
                    "exclusiveMinimum": 0,
                    "maximum": 1,
                    "default": 0.95,
                    "description": "Ignore terms that appear in more than this fraction of documents, in (0, 1]."
                },
                "stop_words": {
                    "type": "string",
                    "enum": FIND_TOPICS_STOP_WORDS,
                    "default": "english",
                    "description": "Stop-word list removed before fitting: `english` uses scikit-learn's English list, `none` keeps all tokens (for non-English corpora)."
                },
                "max_iter": {
                    "type": "integer",
                    "minimum": 1,
                    "default": 20,
                    "description": "Maximum number of passes latent Dirichlet allocation makes over the corpus."
                },
                "seed": {
                    "type": "integer",
                    "minimum": 0,
                    "exclusiveMaximum": 4294967296u64,
                    "default": 123456,
                    "description": "Random seed for latent Dirichlet allocation so repeated runs on the same input write the same bytes."
                },
                "out": {
                    "type": "string",
                    "description": "Parquet file for the discovered topics, relative to the protocol directory: one row per (topic, rank), with `topic` (1 to `topics`, most prevalent first), `rank`, `term` and `weight`."
                },
                "weights": {
                    "type": "string",
                    "description": "Parquet file for each document's topic weights, relative to the protocol directory: one row per (document, topic), with the `id` column (or `row_index`), `topic` and `weight` summing to 1 per document."
                }
            }),
            &["input", "column", "topics", "out", "weights"],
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
                    "description": "Optional table (`table` or `schema.table`) the best `limit` candidates for each value are written to: `value`, `rank`, `id`, `name`, `description`, `types`, `score` and `service_match`."
                },
                "type": {
                    "type": "string",
                    "description": "Optional id of the entity type to limit candidates to, as the service names it (`Q43229` is an organisation in Wikidata)."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "default": 5,
                    "description": "Most candidates kept for each value. At least two are asked for, so that a tie for the best is seen."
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
        "archive_create" => object(
            json!({
                "files": {
                    "type": "array",
                    "minItems": 1,
                    "items": { "type": "string" },
                    "description": "Files to pack, each a path or a pattern (`*`, `?`, `[a-z]`, and `**` for any depth of folders), relative to the protocol dir. A pattern passes over hidden files and folders, whose names start with `.`, unless it names one itself, and one that matches no file fails the step."
                },
                "dest": { "type": "string", "x-kind": "output_path", "pattern": "\\.(zip|tar|tar\\.gz|tgz)$", "description": "Archive to write, relative to the protocol dir. Its ending picks the format: `.zip`, `.tar`, `.tar.gz` or `.tgz`." },
                "relative_to": { "type": "string", "description": "Folder the names inside the archive start from, which every file must be under. Omit for the protocol dir, so `build/a.csv` is packed as `build/a.csv`." }
            }),
            &["files", "dest"],
        ),
        "stata_write" => object(
            json!({
                "input": { "type": "string", "description": "Table or view in the pipeline database (`table` or `schema.table`). Column names must be ones Stata allows: up to 32 letters, digits and `_`, not starting with a digit." },
                "dest": { "type": "string", "x-kind": "output_path", "pattern": "\\.dta$", "description": "Stata file to write, ending in `.dta`, relative to the protocol dir." }
            }),
            &["input", "dest"],
        ),
        "google_sheets_write" => object(
            json!({
                "input": { "type": "string", "description": "Table or view in the pipeline database (`table` or `schema.table`)." },
                "spreadsheet": { "type": "string", "description": "The spreadsheet's id, or its address in the browser. It must exist, and be shared with the service account when the credential is a service account's key." },
                "sheet": { "type": "string", "description": "Name of the sheet (tab) to write. Everything it holds is replaced; its formatting is kept, apart from date columns, which are set to show dates. It is added when the spreadsheet has none of that name." },
                "credentials_env": {
                    "type": "string",
                    "pattern": "^[A-Za-z_][A-Za-z0-9_]*$",
                    "description": "Environment variable holding the credential, supplied through local secrets management and never stored in `arcform.yaml`: a Google service account's JSON key, or an OAuth access token for the Sheets API, which lasts about an hour."
                }
            }),
            &["input", "spreadsheet", "sheet", "credentials_env"],
        ),
        "database_write" => object(
            json!({
                "table": { "type": "string", "description": "Table or view in the pipeline database (`table` or `schema.table`) whose rows are written." },
                "connection": { "type": "string", "pattern": "^[a-z][a-z0-9_]*$", "description": "The connection to write to, declared under `connections:` with `read_only: false`: a `postgres`, `mysql`, `mssql`, `sqlite`, `duckdb`, `bigquery`, `databricks`, `snowflake` or `mongodb` one." },
                "into": { "type": "string", "description": "The table or collection to write, as `name` or `schema.name`; a part that holds anything but letters, digits and `_` goes in double quotes. With no schema it is the connection's own: its `schema:`, else `public` in PostgreSQL, `dbo` in SQL Server, `default` in Databricks, `PUBLIC` in Snowflake, the connection's `database:` in MySQL, `main` in a file, or the collection name in MongoDB. A table or collection that is not there is created." },
                "mode": { "type": "string", "enum": ["replace", "add_new"], "description": "`replace` makes the destination hold exactly the step's rows: SQL rows are deleted and inserted in one transaction without dropping the table; a MongoDB collection this step made is loaded to a staging collection with the same indexes and swapped, and one made elsewhere is replaced in a replica-set transaction. `add_new` inserts the rows whose `key` is not there yet and leaves every row already there as it is." },
                "key": { "type": "array", "items": { "type": "string" }, "x-required-for": "add_new", "description": "With `mode: add_new` only, and required there: the columns that say whether a row is already in the table. No row of the step may hold NULL in one, and no two rows may share a key." },
                "existing": { "type": "boolean", "default": false, "description": "Set `true` to write to a table or collection that was there before this step: one someone else made, or one this step made on another computer. Left `false`, the step writes only to one it created itself, as arc's record of its runs on this computer shows." }
            }),
            &["table", "connection", "into", "mode"],
        ),
        "mongodb_read" => {
            let mut schema = object(
                json!({
                    "connection": { "type": "string", "pattern": "^[a-z][a-z0-9_]*$", "description": "The `type: mongodb` connection declared under `connections:` to read from." },
                    "collection": { "type": "string", "description": "Name of the MongoDB collection or view in that connection's database." },
                    "output": { "type": "string", "description": "Destination table created or replaced in the pipeline database (`table` or `schema.table`)." },
                    "fields": { "type": "array", "minItems": 1, "items": { "type": "string" }, "description": "Optional list of field names to read (leaving `_id` out unless listed). Mutually exclusive with `pipeline`." },
                    "pipeline": {
                        "type": "string",
                        "examples": ["[{\"$match\": {}}]"],
                        "description": "Optional read-only MongoDB aggregation pipeline as a JSON array of stage objects. `$out` and `$merge` are refused anywhere inside it. Mutually exclusive with `fields`."
                    }
                }),
                &["connection", "collection", "output"],
            );
            schema["x-at-most-one-of"] = json!(["fields", "pipeline"]);
            schema
        }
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
/// `integer`, `number`, `boolean`), `enum`, `properties`, `required`,
/// `additionalProperties` (`false` or a schema), `items`, `minItems`, `minProperties`,
/// `minimum`, `exclusiveMinimum`, `maximum`, `exclusiveMaximum`, `pattern` and
/// `oneOf`. A keyword it does not read (`default`,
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

/// The query [`Operator::preview_sql`] gives for a step of `op_ref`, whose `with`
/// must pass [`check_with_full`].
pub(crate) fn preview_sql(op_ref: &str, with: &Json, dir: &Path) -> Result<Option<String>> {
    let checked = check_with_full(op_ref, with)?;
    if !checked.valid {
        let faults: Vec<String> = checked.faults.into_iter().map(|f| f.message).collect();
        return Err(Error::ManifestValidation(faults.join("; ")));
    }
    resolve(op_ref)?.preview_sql(&serde_yaml::to_value(with)?, dir)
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
    "exclusiveMinimum",
    "maximum",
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
    "examples",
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
        if let Some(bound) = schema.get("exclusiveMinimum").and_then(Json::as_f64)
            && number <= bound
        {
            push_fault(
                faults,
                at.to_string(),
                format!("`{at}` is {value}, which must be above {bound}"),
            );
        }
        if let Some(most) = schema.get("maximum").and_then(Json::as_f64)
            && number > most
        {
            push_fault(
                faults,
                at.to_string(),
                format!("`{at}` is {value}, above the most, {most}"),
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

/// What the `opendal_*` operators reach a store through.
const OPENDAL: Wraps = Wraps {
    id: "opendal",
    name: "Apache OpenDAL",
    url: "https://opendal.apache.org",
    use_: "Reaches the storage service its address names, such as S3, Azure or HDFS.",
};
const RUSSH: Wraps = Wraps {
    id: "russh",
    name: "russh",
    url: "https://github.com/Eugeny/russh",
    use_: "The SSH client that carries SFTP.",
};
const SUPPAFTP: Wraps = Wraps {
    id: "suppaftp",
    name: "suppaftp",
    url: "https://github.com/veeso/suppaftp",
    use_: "The FTP client that sends a file to an FTP server or fetches one.",
};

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
        summary: "Downloads the file at one HTTP or HTTPS address, or sends a request with a body and keeps the reply.",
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
        reads: &[role(
            "body_file",
            "file",
            "The file sent as the request body, relative to the protocol directory.",
        )],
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
        summary: "Copies one file from a storage service, a file server, HDFS or an HTTPS address.",
        wraps: &[OPENDAL, RUSSH, SUPPAFTP],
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
        name: "opendal_list",
        stage: crate::words::Stage::Connect,
        explorer_facing: true,
        summary: "Lists the files a storage service, file server or HDFS holds, one row each, with their size and date.",
        wraps: &[OPENDAL, RUSSH],
        example: r#"- name: list_deliveries
  op: opendal_list@1
  with:
    from: s3://example-bucket/raw/
    to: raw/deliveries.parquet
"#,
        reads: &[],
        writes: &[role(
            "to",
            "file",
            "The Parquet file with a row per stored file, relative to the protocol directory, whose columns are `uri`, `path`, `name`, `size` in bytes, `last_modified` and `etag`, the last three null where the store does not give them.",
        )],
        sources: &["from"],
    },
    Described {
        name: "opendal_put",
        stage: crate::words::Stage::Publish,
        explorer_facing: true,
        summary: "Copies a file, as it is, to a storage service, a file server or HDFS.",
        wraps: &[OPENDAL, RUSSH, SUPPAFTP],
        example: r#"- name: send_breweries
  op: opendal_put@1
  with:
    from: build/breweries.parquet
    to: s3://example-bucket/published/breweries.parquet
"#,
        reads: &[role(
            "from",
            "file",
            "The file to copy, relative to the protocol directory.",
        )],
        writes: &[],
        sources: &[],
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
        summary: "Extracts members of a zip, tar or gzip archive into a directory.",
        wraps: &[
            Wraps {
                id: "zip",
                name: "zip",
                url: "https://github.com/zip-rs/zip2",
                use_: "Reads a zip archive and inflates the members the step names or matches.",
            },
            Wraps {
                id: "tar",
                name: "tar",
                url: "https://github.com/alexcrichton/tar-rs",
                use_: "Reads a tar archive's files; its links and devices are passed over.",
            },
            Wraps {
                id: "flate2",
                name: "flate2",
                url: "https://github.com/rust-lang/flate2-rs",
                use_: "Inflates a gzipped tar or a single gzipped file.",
            },
        ],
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
            "The archive to extract, relative to the protocol directory.",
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
                "Optional JSON file recording each extracted member's date in the archive (`YYYY-MM-DD`: local with no time zone in a zip, UTC in a tar or gzip) as `{\"member\", \"date\"}` rows for a `sql:` step to read.",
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
            role(
                "tune_log",
                "file",
                "The Parquet log of random-search tuning trials.",
            ),
            role(
                "feature_selection_log",
                "file",
                "The Parquet log of backward feature-selection rounds.",
            ),
            role(
                "out_of_fold",
                "file",
                "The Parquet file of out-of-fold predictions for stacking (adds `fold` and the prediction columns).",
            ),
        ],
        sources: &[],
    },
    Described {
        name: "ydf_analyze",
        stage: crate::words::Stage::Model,
        explorer_facing: true,
        summary: "Explains a saved decision forest with variable importance, partial dependence, per-row SHAP values, or a readable tree structure.",
        wraps: &[
            Wraps {
                id: "ydf",
                name: "YDF (Yggdrasil Decision Forests)",
                url: "https://ydf.readthedocs.io",
                use_: "Loads the saved model and computes variable importances, partial dependence, TreeSHAP values and tree structure.",
            },
            Wraps {
                id: "pyarrow",
                name: "Apache Arrow (pyarrow)",
                url: "https://arrow.apache.org/docs/python/",
                use_: "Reads the Parquet data input and writes the explanation table.",
            },
        ],
        example: r#"- name: explain_churn
  op: ydf_analyze@1
  with:
    model: build/churn_model
    mode: shap
    data: build/customers_current.parquet
    out: build/churn_shap.parquet
"#,
        reads: &[
            role(
                "model",
                "directory",
                "The directory holding the saved YDF model.",
            ),
            role(
                "data",
                "file",
                "The Parquet file of rows to explain (required for `partial_dependence` and `shap`, optional for `importance`).",
            ),
            column_of(
                "features",
                "data",
                "Optional subset of model features for `partial_dependence`.",
            ),
        ],
        writes: &[role(
            "out",
            "file",
            "The Parquet file holding the explanation table for the chosen mode.",
        )],
        sources: &[],
    },
    Described {
        name: "ydf_apply",
        stage: crate::words::Stage::Model,
        explorer_facing: true,
        summary: "Scores a Parquet file with a decision forest that `ydf` saved, without its training data.",
        wraps: &[
            Wraps {
                id: "ydf",
                name: "YDF (Yggdrasil Decision Forests)",
                url: "https://ydf.readthedocs.io",
                use_: "Loads the saved model and applies it.",
            },
            Wraps {
                id: "pyarrow",
                name: "Apache Arrow (pyarrow)",
                url: "https://arrow.apache.org/docs/python/",
                use_: "Reads the Parquet input and writes the predictions.",
            },
        ],
        example: r#"- name: score_new_customers
  op: ydf_apply@1
  with:
    model: build/churn_model
    score: build/customers_new.parquet
    out: build/churn_new.parquet
"#,
        reads: &[
            role(
                "model",
                "directory",
                "The directory holding the saved model.",
            ),
            role("score", "file", "The Parquet file the model is applied to."),
        ],
        writes: &[role(
            "out",
            "file",
            "The Parquet file of predictions: the scored rows plus the prediction column.",
        )],
        sources: &[],
    },
    Described {
        name: "sklearn_linear",
        stage: crate::words::Stage::Model,
        explorer_facing: true,
        summary: "Trains a softmax regression or a linear SVM on a table with scikit-learn, and keeps the model as a table.",
        wraps: &[
            Wraps {
                id: "scikit-learn",
                name: "scikit-learn",
                url: "https://scikit-learn.org",
                use_: "Scales the features and trains the model.",
            },
            Wraps {
                id: "pyarrow",
                name: "Apache Arrow (pyarrow)",
                url: "https://arrow.apache.org/docs/python/",
                use_: "Hands the rows to scikit-learn and the model's parameters back.",
            },
        ],
        example: r#"- name: train_species_model
  op: sklearn_linear@1
  with:
    table: iris
    target_column: species
    features: [petal_length, petal_width]
    algorithm: softmax_regression
    model: species_model
"#,
        reads: &[
            role("table", "table", "The table of rows to learn from."),
            column_of(
                "target_column",
                "table",
                "The column holding the class to predict.",
            ),
            column_of("features", "table", "The columns the model learns from."),
        ],
        writes: &[role("model", "table", "The model, one row per parameter.")],
        sources: &[],
    },
    Described {
        name: "model_store",
        stage: crate::words::Stage::Model,
        explorer_facing: true,
        summary: "Saves a trained model table to a folder, or loads one back, refusing a model of another library or version.",
        wraps: &[Wraps {
            id: "duckdb",
            name: "DuckDB",
            url: "https://duckdb.org",
            use_: "Writes the model table to a Parquet file and reads it back.",
        }],
        example: r#"- name: load_churn_model
  op: model_store@1
  with:
    from: models/churn
    into: churn_model
    library: stats_duck
    library_version: v0.9.1
"#,
        reads: &[
            role("table", "table", "The model table to save."),
            role("from", "directory", "The folder of a saved model to load."),
        ],
        writes: &[
            role("store", "directory", "The folder the model is saved to."),
            role("into", "table", "The table the saved model is loaded into."),
        ],
        sources: &[],
    },
    Described {
        name: "statsforecast",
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
  op: statsforecast@1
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
        name: "surprise",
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
  op: surprise@1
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
        name: "hmmlearn",
        stage: crate::words::Stage::Model,
        explorer_facing: true,
        summary: "Fits a hidden Markov model to the sequences in a Parquet file with hmmlearn and writes the most likely state of each row, and the model's parameters and each sequence's log-likelihood when asked.",
        wraps: &[
            Wraps {
                id: "hmmlearn",
                name: "hmmlearn",
                url: "https://hmmlearn.readthedocs.io",
                use_: "Fits the model, finds the most likely path of states and scores each sequence.",
            },
            Wraps {
                id: "pyarrow",
                name: "Apache Arrow (pyarrow)",
                url: "https://arrow.apache.org/docs/python/",
                use_: "Reads the Parquet input and writes the states, parameters and log-likelihoods.",
            },
        ],
        example: r#"- name: find_machine_states
  op: hmmlearn@1
  with:
    input: build/readings.parquet
    sequence: machine
    order_by: read_at
    values: [temperature, vibration]
    states: 3
    out: build/machine_states.parquet
    parameters: build/machine_model.parquet
    log_likelihoods: build/machine_fit.parquet
"#,
        reads: &[
            role("input", "file", "The Parquet file of observations."),
            column_of(
                "sequence",
                "input",
                "The column that says which sequence a row belongs to.",
            ),
            column_of(
                "order_by",
                "input",
                "The column that orders the rows of a sequence.",
            ),
            column_of("values", "input", "The observed columns."),
        ],
        writes: &[
            role(
                "out",
                "file",
                "The Parquet file of the input's rows, each with its state.",
            ),
            role(
                "parameters",
                "file",
                "The Parquet file of the model's parameters.",
            ),
            role(
                "log_likelihoods",
                "file",
                "The Parquet file of each sequence's log-likelihood.",
            ),
        ],
        sources: &[],
    },
    Described {
        name: "highs",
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
  op: highs@1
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
        name: "sklearn_mlp",
        stage: crate::words::Stage::Model,
        explorer_facing: true,
        summary: "Trains a small neural network with scikit-learn on a Parquet file, saves it, and writes its predictions when asked.",
        wraps: &[
            Wraps {
                id: "scikit-learn",
                name: "scikit-learn",
                url: "https://scikit-learn.org",
                use_: "Scales the features, trains the multilayer perceptron and applies it.",
            },
            Wraps {
                id: "skops",
                name: "skops",
                url: "https://skops.readthedocs.io",
                use_: "Saves the trained network in a format that loads without running code from the file.",
            },
            Wraps {
                id: "pyarrow",
                name: "Apache Arrow (pyarrow)",
                url: "https://arrow.apache.org/docs/python/",
                use_: "Reads the Parquet inputs and writes the predictions.",
            },
        ],
        example: r#"- name: predict_demand
  op: sklearn_mlp@1
  with:
    train: build/orders_past.parquet
    label: units_sold
    task: regression
    features: [price, weekday, temperature]
    hidden_layers: [64, 32]
    validation_fraction: 0.1
    model: build/demand_network
    score: build/orders_next.parquet
    out: build/demand_predictions.parquet
"#,
        reads: &[
            role(
                "train",
                "file",
                "The Parquet file the network is trained on.",
            ),
            column_of(
                "label",
                "train",
                "The column the network learns to predict.",
            ),
            column_of("features", "train", "The columns the network learns from."),
            role(
                "score",
                "file",
                "The Parquet file the network is applied to; the training table when unset.",
            ),
        ],
        writes: &[
            role(
                "model",
                "directory",
                "The trained network, and a record of what trained it.",
            ),
            role(
                "out",
                "file",
                "The Parquet file of predictions: the scored rows plus the prediction column.",
            ),
        ],
        sources: &[],
    },
    Described {
        name: "rules",
        stage: crate::words::Stage::Model,
        explorer_facing: true,
        summary: "Finds rules that describe a labelled group in a Parquet file, by RIPPER or subgroup discovery, and writes one row per rule.",
        wraps: &[
            Wraps {
                id: "wittgenstein",
                name: "wittgenstein",
                url: "https://github.com/imoscovitz/wittgenstein",
                use_: "Learns the set of rules for `ripper`.",
            },
            Wraps {
                id: "pysubgroup",
                name: "pysubgroup",
                url: "https://github.com/flemmerich/pysubgroup",
                use_: "Searches for the best descriptions for `subgroups`.",
            },
            Wraps {
                id: "pyarrow",
                name: "Apache Arrow (pyarrow)",
                url: "https://arrow.apache.org/docs/python/",
                use_: "Reads the Parquet input and writes the rules.",
            },
        ],
        example: r#"- name: describe_churn
  op: rules@1
  with:
    input: build/customers.parquet
    label: churned
    positive: "true"
    method: subgroups
    features: [plan, tenure_months, support_calls]
    max_conditions: 2
    out: build/churn_rules.parquet
"#,
        reads: &[
            role("input", "file", "The Parquet file the rules describe."),
            column_of("label", "input", "The column that marks the group."),
            column_of("features", "input", "The columns a rule may test."),
        ],
        writes: &[role(
            "out",
            "file",
            "The Parquet file of rules, one row for each.",
        )],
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
        name: "reduce_columns",
        stage: crate::words::Stage::Model,
        explorer_facing: true,
        summary: "Reduces the numeric columns of a Parquet file to a few with PCA, truncated SVD or t-SNE.",
        wraps: &[
            Wraps {
                id: "linfa",
                name: "linfa",
                url: "https://github.com/rust-ml/linfa",
                use_: "Its linear algebra crate, `linfa-linalg`, works out the decompositions PCA and SVD are read from.",
            },
            Wraps {
                id: "bhtsne",
                name: "bhtsne",
                url: "https://github.com/frjnn/bhtsne",
                use_: "Lays the rows out with Barnes-Hut t-SNE, from a start and neighbours arc works out.",
            },
            Wraps {
                id: "duckdb",
                name: "DuckDB",
                url: "https://duckdb.org",
                use_: "Reads the input Parquet and writes the output.",
            },
        ],
        example: r#"- name: reduce
  op: reduce_columns@1
  with:
    input: build/measurements.parquet
    columns: [height, weight, age, income]
    method: pca
    components: 2
    fit: build/measurements.pca.json
    out: build/measurements_reduced.parquet
"#,
        reads: &[
            role(
                "input",
                "file",
                "The Parquet file holding the columns to reduce.",
            ),
            column_of(
                "columns",
                "input",
                "The numeric columns of `input` to reduce, in order.",
            ),
            role(
                "fit",
                "file",
                "The PCA or SVD fit an earlier run kept, read back so new rows are placed in the same space.",
            ),
        ],
        writes: &[
            role(
                "out",
                "file",
                "The Parquet file written, every input column plus each row's components.",
            ),
            role(
                "fit",
                "file",
                "The PCA or SVD fit this run keeps, so a later run places new rows in the same space.",
            ),
        ],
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
        name: "bun",
        stage: crate::words::Stage::Shape,
        explorer_facing: true,
        summary: "Runs a JavaScript or TypeScript file pinned by its digest with Bun.",
        wraps: &[Wraps {
            id: "bun",
            name: "Bun",
            url: "https://bun.com/docs",
            use_: "Installs the pinned npm packages and runs the script with them.",
        }],
        example: r#"- name: summarise
  op: bun@1
  with:
    script: scripts/summarise.ts
    sha256: 9f2c4e8b1a7d3f6e0c5b8a2d4f1e7c9b3a6d0f8e2c5b7a1d4f9e3c6b0a8d2f5e
    deps: ["d3-array@3.2.4"]
    reads: [build/breweries.json]
    produces: [build/summary.json]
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
        name: "uvr",
        stage: crate::words::Stage::Shape,
        explorer_facing: true,
        summary: "Runs an R script pinned by its digest with uvr.",
        wraps: &[Wraps {
            id: "uvr",
            name: "uvr",
            url: "https://github.com/nbafrank/uvr",
            use_: "Installs the pinned R and CRAN packages, and runs the script with them as a separate program.",
        }],
        example: r#"- name: summarise
  op: uvr@1
  with:
    script: scripts/summarise.R
    sha256: 9f2c4e8b1a7d3f6e0c5b8a2d4f1e7c9b3a6d0f8e2c5b7a1d4f9e3c6b0a8d2f5e
    r: "4.5.1"
    deps: ["jsonlite==2.0.0"]
    reads: [build/breweries.json]
    produces: [build/summary.json]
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
        summary: "Publishes a Parquet file as the rows of a table in a DuckLake catalogue, as one snapshot.",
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
                use_: "Attaches the DuckLake catalogue through its `ducklake` extension.",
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
            role(
                "reference_index.config",
                "file",
                "Optional YAML or JSON reference-index policy file.",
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
        name: "describe_write",
        stage: crate::words::Stage::Publish,
        explorer_facing: true,
        summary: "Writes a table's data dictionary and JSON Schema, its columns typed by FineType, and the Protocol's lineage.",
        wraps: &[Wraps {
            id: "finetype",
            name: "FineType",
            url: "https://github.com/meridian-online/finetype",
            use_: "Its `finetype profile` command types each column and writes the schema, its taxonomy describes each type, and its DuckDB extension checks the schema against the table.",
        }],
        example: r#"- name: describe
  op: describe_write@1
  with:
    input: breweries
    dictionary: docs/breweries.md
    schema: schemas/breweries.json
    lineage: docs/lineage.json
"#,
        reads: &[role(
            "input",
            "table",
            "The table or view the dictionary and the schema describe.",
        )],
        writes: &[
            role(
                "dictionary",
                "file",
                "The data dictionary, as CSV, JSON or Markdown by the file's ending.",
            ),
            role(
                "schema",
                "file",
                "The JSON Schema every row of the table passes.",
            ),
            role(
                "lineage",
                "file",
                "The tables and files each step of the Protocol reads and makes, in JSON.",
            ),
        ],
        sources: &[],
    },
    Described {
        name: "statistics_read",
        stage: crate::words::Stage::Connect,
        explorer_facing: true,
        summary: "Reads a SAS, SPSS or Stata data file into a table, with its variables' labels and formats as a second table when asked.",
        wraps: &[
            Wraps {
                id: "polars-readstat-rs",
                name: "polars-readstat-rs",
                url: "https://github.com/jrothbaum/polars_readstat",
                use_: "Reads the rows, labels and formats of `.sas7bdat`, `.xpt`, `.sav`, `.zsav`, `.por` and `.dta` files.",
            },
            Wraps {
                id: "duckdb",
                name: "DuckDB",
                url: "https://duckdb.org",
                use_: "Holds the tables written, all of them replaced in one transaction.",
            },
        ],
        example: r#"- name: load_survey
  op: statistics_read@1
  with:
    path: raw/survey.sav
    output: survey
    variables: survey_variables
    values: labels
"#,
        reads: &[role(
            "path",
            "file",
            "The SAS, SPSS or Stata data file, its format told by its extension.",
        )],
        writes: &[
            role(
                "output",
                "table",
                "The table written in the pipeline's database, a row for each case and a column for each variable.",
            ),
            role(
                "variables",
                "table",
                "Optional table with a row for each variable: `position`, `column_name`, `label`, `format` and `value_labels`, a JSON object from each code to its label.",
            ),
        ],
        sources: &[],
    },
    Described {
        name: "pdf_read",
        stage: crate::words::Stage::Connect,
        explorer_facing: true,
        summary: "Reads the text of a PDF into a table, a row for each page with the document's title, author and dates beside it, and optionally its positioned words and printed lines as separate tables.",
        wraps: &[
            Wraps {
                id: "pdf-extract",
                name: "pdf-extract",
                url: "https://github.com/jrmuizel/pdf-extract",
                use_: "Turns each page's drawing instructions into plain text, positioned words and printed lines.",
            },
            Wraps {
                id: "lopdf",
                name: "lopdf",
                url: "https://github.com/J-F-Liu/lopdf",
                use_: "Opens the document and reads its pages, rotation and metadata.",
            },
            Wraps {
                id: "duckdb",
                name: "DuckDB",
                url: "https://duckdb.org",
                use_: "Holds the tables written, all of them replaced in one transaction.",
            },
        ],
        example: r#"- name: report_pages
  op: pdf_read@1
  with:
    path: raw/annual-report.pdf
    output: report_pages
    words: report_words
    lines: report_lines
"#,
        reads: &[role(
            "path",
            "file",
            "The PDF, which must open without a password.",
        )],
        writes: &[
            role(
                "output",
                "table",
                "The table written in the pipeline's database: `page` (from 1), `text`, `page_count`, `title`, `author`, `subject`, `keywords`, `creator`, `producer`, `created_at` and `modified_at` (UTC), with empty `text` for a page with no text layer, such as a scan.",
            ),
            role(
                "words",
                "table",
                "Optional table with a row for each positioned word: `page`, `line`, `word`, `text`, `x0`, `x1`, `top`, `bottom`, `font_size`, `page_width` and `page_height` (all coordinates in points from the page's visual top-left corner).",
            ),
            role(
                "lines",
                "table",
                "Optional table with a row for each printed line: `page`, `line`, `text`, `x0`, `x1`, `top`, `bottom`, `word_count`, `page_width` and `page_height`.",
            ),
        ],
        sources: &[],
    },
    Described {
        name: "evtx_read",
        stage: crate::words::Stage::Connect,
        explorer_facing: true,
        summary: "Reads a Windows event log into a table, a row for each event.",
        wraps: &[
            Wraps {
                id: "evtx",
                name: "evtx",
                url: "https://github.com/omerbenamram/evtx",
                use_: "Parses the log's binary records.",
            },
            Wraps {
                id: "duckdb",
                name: "DuckDB",
                url: "https://duckdb.org",
                use_: "Holds the table written, replaced in one transaction.",
            },
        ],
        example: r#"- name: security_events
  op: evtx_read@1
  with:
    path: raw/Security.evtx
    output: security_events
"#,
        reads: &[role("path", "file", "The Windows event log.")],
        writes: &[role(
            "output",
            "table",
            "The table written in the pipeline's database: `record_id`, `logged_at` (UTC), `event_id`, `level`, `provider`, `channel`, `computer` and `event`, the whole event as JSON.",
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
                "The table the best `limit` candidates for each value are written to, ranked.",
            ),
        ],
        sources: &["service"],
    },
    Described {
        name: "archive_create",
        stage: crate::words::Stage::Publish,
        explorer_facing: true,
        summary: "Packs named or matched files into a zip, tar or gzipped tar archive.",
        wraps: &[
            Wraps {
                id: "zip",
                name: "zip",
                url: "https://github.com/zip-rs/zip2",
                use_: "Writes a zip archive, each file deflated.",
            },
            Wraps {
                id: "tar",
                name: "tar",
                url: "https://github.com/alexcrichton/tar-rs",
                use_: "Writes a tar archive.",
            },
            Wraps {
                id: "flate2",
                name: "flate2",
                url: "https://github.com/rust-lang/flate2-rs",
                use_: "Gzips a tar archive.",
            },
        ],
        example: r#"- name: pack_extracts
  op: archive_create@1
  with:
    files:
      - build/extracts/*.csv
      - README.md
    dest: build/extracts.zip
"#,
        reads: &[role(
            "files",
            "file",
            "The files to pack, each named or matched by a pattern, relative to the protocol directory.",
        )],
        writes: &[role(
            "dest",
            "file",
            "The archive written, byte for byte the same whenever the files are.",
        )],
        sources: &[],
    },
    Described {
        name: "stata_write",
        stage: crate::words::Stage::Publish,
        explorer_facing: true,
        summary: "Writes a table to a Stata data file.",
        wraps: &[
            Wraps {
                id: "polars-readstat-rs",
                name: "polars-readstat-rs",
                url: "https://github.com/jrothbaum/polars_readstat",
                use_: "Writes the file, in the format Stata 14 and later read.",
            },
            Wraps {
                id: "duckdb",
                name: "DuckDB",
                url: "https://duckdb.org",
                use_: "Reads the table.",
            },
        ],
        example: r#"- name: export_survey
  op: stata_write@1
  with:
    input: survey_clean
    dest: build/survey.dta
"#,
        reads: &[role(
            "input",
            "table",
            "The table or view in the pipeline's database to write, each of whose columns must have a name and type Stata can hold.",
        )],
        writes: &[role(
            "dest",
            "file",
            "The Stata file, where missing text becomes empty text, a boolean 0 or 1, and a timestamp is kept to the millisecond, in UTC when it has a time zone.",
        )],
        sources: &[],
    },
    Described {
        name: "google_sheets_write",
        stage: crate::words::Stage::Publish,
        explorer_facing: true,
        summary: "Replaces what a sheet of a Google Sheets spreadsheet holds with a table.",
        wraps: &[
            Wraps {
                id: "google-sheets",
                name: "Google Sheets API",
                url: "https://developers.google.com/workspace/sheets/api",
                use_: "Holds the spreadsheet, and takes the table's cells.",
            },
            Wraps {
                id: "ureq",
                name: "ureq",
                url: "https://github.com/algesten/ureq",
                use_: "The HTTP client that sends the cells.",
            },
            Wraps {
                id: "ring",
                name: "ring",
                url: "https://github.com/briansmith/ring",
                use_: "Signs a service account's request for an access token.",
            },
        ],
        example: r#"- name: share_totals
  op: google_sheets_write@1
  with:
    input: monthly_totals
    spreadsheet: https://docs.google.com/spreadsheets/d/1AbCdEfGhIjKlMnOpQrStUvWxYz/edit
    sheet: Totals
    credentials_env: GOOGLE_SHEETS_KEY
"#,
        reads: &[role(
            "input",
            "table",
            "The table or view in the pipeline's database to write.",
        )],
        writes: &[role(
            "spreadsheet",
            "remote",
            "The spreadsheet holding the sheet that is replaced, as its id or its address in the browser.",
        )],
        sources: &[],
    },
    Described {
        name: "database_write",
        stage: crate::words::Stage::Publish,
        explorer_facing: true,
        summary: "Writes a table to a table in a database: replaces its rows, or adds the rows it does not hold yet.",
        wraps: &[
            Wraps {
                id: "duckdb",
                name: "DuckDB",
                url: "https://duckdb.org",
                use_: "Reads the table and, through its postgres, mysql, mssql, sqlite, bigquery and databricks extensions, writes it to SQL databases in one transaction.",
            },
            Wraps {
                id: "pymongo",
                name: "PyMongo",
                url: "https://pymongo.readthedocs.io/",
                use_: "Writes collections to MongoDB under uv: staging and swap for collections this step made, replica-set transactions for others, and `$setOnInsert` upserts for `add_new`.",
            },
            Wraps {
                id: "snowflake-connector-python",
                name: "Snowflake Connector for Python",
                url: "https://docs.snowflake.com/en/developer-guide/python-connector/python-connector",
                use_: "Writes Parquet exports to Snowflake under uv via a session-scoped temporary table and one transaction, because DuckDB's Snowflake extension attaches read-only.",
            },
        ],
        example: r#"- name: send_region_summary
  op: database_write@1
  with:
    table: region_summary
    connection: app_db
    into: public.region_summary
    mode: replace
"#,
        reads: &[role(
            "table",
            "table",
            "The table or view in the pipeline's database whose rows are written.",
        )],
        writes: &[role(
            "into",
            "remote",
            "The table or collection in the connection's database that is created, replaced or added to.",
        )],
        sources: &[],
    },
    Described {
        name: "mongodb_read",
        stage: crate::words::Stage::Connect,
        explorer_facing: true,
        summary: "Reads a MongoDB collection or read-only aggregation pipeline into a table, keeping embedded documents as structs, arrays as lists and mixed-type fields as JSON.",
        wraps: &[Wraps {
            id: "pymongo",
            name: "PyMongo",
            url: "https://pymongo.readthedocs.io/",
            use_: "Connects to MongoDB under uv (pinned to pymongo==4.20.3) and streams documents as JSON Lines for DuckDB to load.",
        }],
        example: r#"- name: raw_orders
  op: mongodb_read@1
  with:
    connection: docs
    collection: orders
    output: raw_orders
"#,
        reads: &[role(
            "collection",
            "remote",
            "The MongoDB collection or view read through the declared connection.",
        )],
        writes: &[role(
            "output",
            "table",
            "The table created or replaced in the pipeline's DuckDB database.",
        )],
        sources: &[],
    },
    Described {
        name: "image_embed",
        stage: crate::words::Stage::Model,
        explorer_facing: true,
        summary: "Writes a vector for each image file a table column names, for similarity, clustering or a map, with a model that runs on this machine.",
        wraps: &[
            Wraps {
                id: "clip",
                name: "CLIP ViT-B/32",
                url: "https://huggingface.co/Qdrant/clip-ViT-B-32-vision",
                use_: "The image encoder that gives each vector, downloaded once as the asset pack `clip-vit-b32` and pinned under `packs:`.",
            },
            Wraps {
                id: "tract",
                name: "tract",
                url: "https://github.com/sonos/tract",
                use_: "Runs the encoder inside arc, with no Python and no other library to install.",
            },
            Wraps {
                id: "image",
                name: "image",
                url: "https://github.com/image-rs/image",
                use_: "Decodes and resizes each image file.",
            },
        ],
        example: r#"- name: photo_vectors
  op: image_embed@1
  with:
    input: photos
    output: photo_vectors
    column: path
    as: embedding
"#,
        reads: &[
            role(
                "input",
                "table",
                "The table or view in the pipeline's database holding the images' paths.",
            ),
            column_of(
                "column",
                "input",
                "The column of `input` naming each image file.",
            ),
        ],
        writes: &[role(
            "output",
            "table",
            "The table written in the pipeline's database: every input column and the vector column.",
        )],
        sources: &[],
    },
    Described {
        name: "analyse_text",
        stage: crate::words::Stage::Model,
        explorer_facing: true,
        summary: "Adds VADER sentiment scores and detected language columns for each row of a text column.",
        wraps: &[
            Wraps {
                id: "vader-sentimental",
                name: "vader-sentimental",
                url: "https://github.com/bosun-ai/vader-sentimental",
                use_: "Scores English text sentiment with the VADER lexicon and intensity rules.",
            },
            Wraps {
                id: "whatlang",
                name: "whatlang",
                url: "https://github.com/greyblake/whatlang-rs",
                use_: "Detects each row's natural language, writing script and confidence from trigram profiles.",
            },
            Wraps {
                id: "duckdb",
                name: "DuckDB",
                url: "https://duckdb.org",
                use_: "Reads the source table and writes it with the new columns inside a single transaction.",
            },
        ],
        example: r#"- name: score_reviews
  op: analyse_text@1
  with:
    input: reviews
    output: reviews_analysed
    column: body
"#,
        reads: &[
            role(
                "input",
                "table",
                "The table or view in the pipeline's database holding the text column.",
            ),
            column_of(
                "column",
                "input",
                "The column of `input` holding text to score or detect the language of.",
            ),
        ],
        writes: &[role(
            "output",
            "table",
            "The table written in the pipeline's database: every input column followed by the sentiment and language columns.",
        )],
        sources: &[],
    },
    Described {
        name: "find_topics",
        stage: crate::words::Stage::Model,
        explorer_facing: true,
        summary: "Discovers topics across a Parquet file's text column with latent Dirichlet allocation, writing the topics and each document's topic weights.",
        wraps: &[
            Wraps {
                id: "scikit-learn",
                name: "scikit-learn",
                url: "https://scikit-learn.org",
                use_: "Builds the term-document matrix and fits latent Dirichlet allocation.",
            },
            Wraps {
                id: "pyarrow",
                name: "PyArrow",
                url: "https://arrow.apache.org/docs/python/",
                use_: "Reads the input Parquet file and writes both output Parquet files.",
            },
            Wraps {
                id: "uv",
                name: "uv",
                url: "https://docs.astral.sh/uv/",
                use_: "Runs the frozen script in an isolated Python environment with its pinned packages.",
            },
        ],
        example: r#"- name: document_topics
  op: find_topics@1
  with:
    input: build/articles.parquet
    column: body
    id: article_id
    topics: 5
    out: build/topics.parquet
    weights: build/article_topics.parquet
"#,
        reads: &[
            role("input", "file", "The Parquet file holding the documents."),
            column_of(
                "column",
                "input",
                "The text column of `input` to discover topics in.",
            ),
            column_of(
                "id",
                "input",
                "Optional document identifier column carried into `weights`.",
            ),
        ],
        writes: &[
            role(
                "out",
                "file",
                "The Parquet file of topics and their top-weighted terms (`topic`, `rank`, `term`, `weight`).",
            ),
            role(
                "weights",
                "file",
                "The Parquet file of each document's topic mixture weights (`id` or `row_index`, `topic`, `weight`).",
            ),
        ],
        sources: &[],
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

/// A DuckDB single-quoted string literal: wrap in `'` and double any interior `'`.
///
/// That is the whole escape — a plain `'…'` literal in DuckDB processes no backslash
/// escapes (unlike `E'…'`), so a backslash, a newline and a `"` all pass through as
/// themselves. Verified against DuckDB 1.5.4 for `\`, LF and `"`.
pub(crate) fn sql_string_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// The failure of a fetch whose source answered `answer` and sent no file.
fn source_answered(answer: Answer, message: String) -> Error {
    Error::SourceAnswered {
        step: String::new(), // runner overwrites with the step name
        answer,
        message,
    }
}

/// Best-effort wall-clock stamp on a sidecar: when bytes were fetched, for the record,
/// and when a source was asked, for `modified_after`.
#[cfg(any(feature = "http-fetch", feature = "opendal"))]
fn now_unix() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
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

#[cfg(test)]
mod tests;
#[cfg(test)]
mod with_schema_tests;
